//! Phase-1 ingest workers driving `MorselScheduler` and `vortex_scan`
//! prepared lanes into bounded `T1` -> `BlockStore` partitions for
//! [`super::execution::EngineAggPlan`].

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use arrow::array::ArrayRef;
use arrow::datatypes::DataType;
use datafusion::common::DataFusionError;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::{MemoryPool, MemoryReservation};
use datafusion::physical_plan::metrics::{Count, ExecutionPlanMetricsSet, MetricBuilder};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::runend::RunEndArraySlotsExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Constant, Dict, DictArray, Filter, PrimitiveArray, RunEnd, Slice};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, Nullability, PType};
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
use vortex::mask::Mask;
use vortex::scalar::Scalar;
use vortex::session::VortexSession;
use vortex_datafusion::{VortexAccessPlan, VortexScanBatch};

use crate::aggregate_exec::VortexAggregateSpec;
use crate::aggregate_exec::key_layout::KeyLayout;
use crate::diagnostics::work_diagnostics_enabled;
use crate::diagnostics::{
    BYTES_READ_METRIC, DICT_SLICES_MATERIALIZED_METRIC, FILES_OPENED_METRIC,
    FULL_STRING_FALLBACK_ROWS_METRIC, GENERIC_DECODE_SPANS_METRIC, HASHES_COMPUTED_METRIC,
    INGEST_NS_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
};
use crate::engine::front_light::detect_host_machine_facts;
use crate::engine::t1::{
    PARTITION_MIN_BITS, T1, T1CancelRegistration, T1PhasePlan, T1Plan, T1State,
};
use crate::fused::distinct_exec::ingest::peel_single_field_span;
use crate::fused::distinct_exec::plan::{TextPart, WorkerTextRegistry};
use crate::fused::memory::{FusedReservation, abort_and_drain_join_set};
use crate::resources::memory::{RegionDepot, TrackedReservation};
use crate::vortex_scan::column_dict::{ColumnDictAttempts, ColumnDictLanes};
use crate::vortex_scan::dict_eval::{
    DictEvalCache, DictEvalCtx, DictValueLane, SharedDictEvalRegistry, admit_lane_validity,
    canonical_primitive_bytes, materialize_computed_cols,
};
use crate::vortex_scan::morsel::{MorselScheduler, file_scanned_bytes};
use crate::vortex_scan::prepared_lanes::dict::{
    PreparedDictLane, open_prepared_dict_lane_and_part,
};
use crate::vortex_scan::prepared_lanes::{
    PreparedLaneStorage, PreparedPrimitiveAny, PreparedPrimitiveTile, TILE_ROWS, df_vortex_err,
    peel_scan_batch_with_prepared_lanes,
};
use crate::vortex_scan::vector::arrow::{
    vortex_array_decode_payload_bound, vortex_col_decode_payload_bound, vortex_col_to_arrow_raw,
};
use crate::vortex_scan::vector::{
    DecodedSegment, DictValuesCache, VortexColumn, peel_chunked_and_slice, unwrap_prim_extension,
    unwrap_shared,
};
use crate::vortex_scan::worker_session::create_worker_execution_session;
use crate::vortex_scan::{PreparedDecodeLane, WorkerScanCursor, partitionable_file_rows};

use super::execution::{EngineAggPlan, arrow_type_for_proj_col};
use super::tile_ingest::composite::CompositeScratch;
use super::tile_ingest::{
    CarryKey, DenseTileBuf, TileCol, TileIngestBuffers, TileSink, decode_run_end_tile,
    push_decoded_tile_fast,
};
use crate::engine::resident::{T1StorageGuard, WorkerPartitions};

/// Minimum `T1` allocation accepted during OOM backoff (`32 KiB`).
const MIN_T1_STORAGE_BYTES: usize = 32 * 1024;

/// Smallest `T1` storage a worker of `spec` opens, before or after pool
/// backoff: [`MIN_T1_STORAGE_BYTES`] for a keyless aggregate, `128 KiB` when a
/// pushed predicate admits a short first batch, else `512 KiB`. The phase's
/// partition bits are fitted to this floor so every opening keeps
/// multi-record partition blocks.
fn t1_open_floor_bytes(spec: &VortexAggregateSpec) -> usize {
    if matches!(spec.layout, KeyLayout::Empty) {
        MIN_T1_STORAGE_BYTES
    } else if spec.vortex_source.predicate().is_some() {
        128 << 10
    } else {
        512 << 10
    }
}

/// Maximum number of decoded `RunEnd` parent arrays retained per worker.
const MAX_WORKER_RUN_END_CACHE_ENTRIES: usize = 16;

/// Maximum retained bytes for per-worker decoded `RunEnd` cache entries (`4 MiB`).
const MAX_WORKER_RUN_END_CACHE_BYTES: usize = 4 << 20;

/// Completed Phase-1 ingest output retained by `VortexAggregateExec` until
/// all output partitions finish merging.
pub(crate) struct EngineIngestOutput {
    /// Compiled engine record and sort descriptors.
    pub(crate) plan: Arc<EngineAggPlan>,
    /// Per-worker spilled `BlockStore` blocks plus resident `T1` chains and live slots.
    pub(crate) stores: Vec<WorkerPartitions>,
    /// Per-worker deferred text dictionaries indexed by `(worker_idx, local_part_id)`.
    pub(crate) worker_parts: Vec<Vec<TextPart>>,
    /// Total partition count (`1 << pbits`).
    pub(crate) num_parts: usize,
    /// Retained text arena reservations plus the charge for these retained
    /// vectors, released on drop (each worker's store and resident `T1`
    /// charges live in [`Self::stores`]).
    pub(crate) _reservations: Vec<FusedReservation>,
}

/// Per-execution count of tiles gathered through dictionary value lanes
/// ([`SpanCol::DictValues`]), one per lane per tile.
pub(super) const DICT_VALUE_GATHERS_METRIC: &str = "aggregate_exec_dict_value_gathers";

/// Per-execution count of projected span columns skipped unread
/// ([`SpanCol::Unread`]) because only computed columns consume them.
pub(super) const UNREAD_SPAN_COLS_METRIC: &str = "aggregate_exec_unread_span_cols";

/// Counts rows whose group key the composite tile producer encoded natively.
pub(super) const COMPOSITE_KEY_ROWS_METRIC: &str = "aggregate_exec_composite_key_rows";

/// Metrics updated by Phase-1 ingest workers.
#[derive(Clone)]
pub(super) struct EngineIngestMetrics {
    files_opened: Count,
    scans_built: Count,
    segments_scanned: Count,
    bytes_read: Count,
    hashes_computed: Count,
    dict_slices: Count,
    full_string_fallback_rows: Count,
    generic_decode_spans: Count,
    dict_value_gathers: Count,
    unread_span_cols: Count,
    composite_key_rows: Count,
    run_end_cache_hits: Option<Count>,
    run_end_decodes: Option<Count>,
    /// Records (chains and live slots) workers left resident in their `T1` for owners to read
    /// in place (work diagnostics only).
    t1_resident_records: Option<Count>,
    ingest_ns: Option<Count>,
}

impl EngineIngestMetrics {
    /// Registers the ingest counters as global metrics.
    ///
    /// One ingest serves every output partition, so these counters belong to
    /// no partition; a partition-scoped registration would make the profile
    /// read the other partitions as missing work evidence.
    pub(super) fn new(metrics: &ExecutionPlanMetricsSet, diag_timings: bool) -> Self {
        Self {
            files_opened: MetricBuilder::new(metrics).global_counter(FILES_OPENED_METRIC),
            scans_built: MetricBuilder::new(metrics).global_counter(SCANS_BUILT_METRIC),
            segments_scanned: MetricBuilder::new(metrics).global_counter(SEGMENTS_SCANNED_METRIC),
            bytes_read: MetricBuilder::new(metrics).global_counter(BYTES_READ_METRIC),
            hashes_computed: MetricBuilder::new(metrics).global_counter(HASHES_COMPUTED_METRIC),
            dict_slices: MetricBuilder::new(metrics)
                .global_counter(DICT_SLICES_MATERIALIZED_METRIC),
            full_string_fallback_rows: MetricBuilder::new(metrics)
                .global_counter(FULL_STRING_FALLBACK_ROWS_METRIC),
            generic_decode_spans: MetricBuilder::new(metrics)
                .global_counter(GENERIC_DECODE_SPANS_METRIC),
            dict_value_gathers: MetricBuilder::new(metrics)
                .global_counter(DICT_VALUE_GATHERS_METRIC),
            unread_span_cols: MetricBuilder::new(metrics).global_counter(UNREAD_SPAN_COLS_METRIC),
            composite_key_rows: MetricBuilder::new(metrics)
                .global_counter(COMPOSITE_KEY_ROWS_METRIC),
            run_end_cache_hits: diag_timings.then(|| {
                MetricBuilder::new(metrics).global_counter("aggregate_exec_run_end_cache_hits")
            }),
            run_end_decodes: diag_timings.then(|| {
                MetricBuilder::new(metrics).global_counter("aggregate_exec_run_end_decodes")
            }),
            t1_resident_records: diag_timings.then(|| {
                MetricBuilder::new(metrics).global_counter("aggregate_exec_t1_resident_records")
            }),
            ingest_ns: diag_timings
                .then(|| MetricBuilder::new(metrics).global_counter(INGEST_NS_METRIC)),
        }
    }
}

/// Per-worker result returned to the Phase-1 coordinator.
struct WorkerOutput {
    worker_idx: usize,
    store: Option<WorkerPartitions>,
    parts: Vec<TextPart>,
    text_res: FusedReservation,
    segments: usize,
    hashes: usize,
    dict_slices: usize,
    fallback_rows: usize,
    arrow_fallback_spans: usize,
    dict_value_gathers: usize,
    unread_span_cols: usize,
    /// Rows keyed by the composite tile producer.
    composite_key_rows: usize,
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
    /// Prepared primitive or FastLanes-packed lane decoded tile by tile.
    Primitive(PreparedPrimitiveAny),
    /// Decoded run-end ends and values, with the span's offset into the runs.
    RunEnd {
        ends: PrimitiveArray,
        values: PrimitiveArray,
        values_validity: Mask,
        offset: usize,
    },
    /// One scalar repeated over every span row.
    Constant { scalar: Scalar },
    /// String/binary key or byte-extrema dictionary codes with registered text part.
    DictCodes {
        lane: PreparedDictLane,
        part_id: u32,
        extrema_part_id: Option<u32>,
    },
    /// Primitive dictionary whose entries are gathered through prepared codes.
    DictValues(DictValueLane),
    /// Generic Arrow array (the materializing fallback).
    Arrow(ArrayRef),
    /// Projected column no tile consumer reads (a source column used only by
    /// completed computed columns); keeps projection indices without decoding.
    Unread,
}

/// Executes Phase-1 parallel scan ingest once for `spec` onto `T1` + `BlockStore`.
///
/// Spawns one worker task per scan lane; each claims morsels, opens its `T1`
/// lazily on its first non-empty batch, and returns its spilled store and
/// text parts. The result is all-or-nothing: partial progress lives only in
/// worker-owned stores and reservations, never in the returned output, so a
/// failed or cancelled run publishes nothing.
///
/// Cancellation is cooperative. `cancel` (or the first worker failure, which
/// cancels it) stops workers at their next batch, segment, or tile-group
/// check and wakes workers awaiting a shared dictionary evaluation; the
/// remaining workers are then aborted and drained, so every worker's storage
/// and reservations are released before this returns. Dropping the returned
/// future aborts the workers the same way. If `aborted` is set by the time
/// the workers finish, the run fails instead of publishing their output.
///
/// A run is not resumable: retry by calling again, which rescans `spec`'s
/// files from the start with fresh workers and reservations. A refused memory
/// admission leaves the pool exactly as before the call.
///
/// # Errors
///
/// Returns [`DataFusionError`] on scan, decoding, cancellation, abort, worker
/// join, or memory admission failure; the first failing worker's error wins.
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
    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;
    let mut scheduler_res = FusedReservation::new("VortexAggregateExec[scheduler]", &pool);
    let scheduler = Arc::new(MorselScheduler::try_new_row_partitioned_reserved(
        &spec.file_scan_config,
        worker_count,
        0,
        &mut scheduler_res,
        |file| partitionable_file_rows(&spec.vortex_source, &object_store, file),
    )?);
    let per_worker_grant = T1Plan::per_worker_grant(&pool, worker_count);
    let est_groups = estimate_groups(&spec.layout, est_rows);
    let mut phase_plan = T1Plan::plan_phase(
        &plan.record,
        est_rows,
        est_groups,
        u16::try_from(worker_count).unwrap_or(u16::MAX),
        per_worker_grant,
        detect_host_machine_facts(),
    )?;
    phase_plan.fit_backoff_floor(&plan.record, t1_open_floor_bytes(spec));
    let num_parts = 1_usize << phase_plan.common_pbits;
    let shared_eval = Arc::new(
        SharedDictEvalRegistry::new(&pool)
            .with_cancellation(cancel.clone())
            .with_async_waiters()
            .with_full_string_fallback_rows(ingest_metrics.full_string_fallback_rows.clone()),
    );
    let column_dicts = Arc::new(ColumnDictAttempts::new(&pool));
    let vx_session = spec.vortex_source.vortex_session().clone();
    let _hash_only_guard = crate::vortex_scan::scoped_hash_only_guard_from_session(&vx_session);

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
            disk_manager: Arc::clone(&context.runtime_env().disk_manager),
            cancel: cancel.clone(),
            shared_eval: Arc::clone(&shared_eval),
            column_dicts: Arc::clone(&column_dicts),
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

    finalize_ingest_outputs(plan, outputs, num_parts, (&pool, &ingest_metrics), start)
}

/// Rounds `bytes` down to a whole number of depot regions
/// ([`crate::resources::memory::REGION_MIN`]), never below one region.
///
/// Worker `T1` openings are charged at
/// [`crate::resources::memory::RegionDepot::region_bytes`], which rounds up to
/// whole regions. Capping phase storage at a region multiple keeps every
/// opening's charge inside the worker's half-grant, so all workers opening at
/// once never exceed the phase allowance.
#[cfg(test)]
const fn region_floor_bytes(bytes: usize) -> usize {
    use crate::resources::memory::REGION_MIN;
    if bytes < REGION_MIN {
        REGION_MIN
    } else {
        bytes / REGION_MIN * REGION_MIN
    }
}

/// Estimates the groups `layout` forms over `est_rows` input rows for `T1`
/// partition fanout and table sizing.
///
/// A keyless aggregate forms one group and unknown rows (`0`) stay unknown.
/// Otherwise the estimate is a quarter of the rows (at least `16`), capped by
/// the packed key domain of a string-free fixed layout (`2^total_bits`, plus
/// the side `NULL` group), so a small-domain key such as an `Int16` never
/// plans fanout for more groups than it can form.
pub(crate) fn estimate_groups(layout: &KeyLayout, est_rows: u64) -> u64 {
    let domain = match layout {
        KeyLayout::Empty => return 1,
        _ if est_rows == 0 => return 0,
        KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => 1_u64
            .checked_shl(u32::from(s.total_bits))
            .map_or(u64::MAX, |d| {
                d.saturating_add(u64::from(s.single_col_null_side))
            }),
        KeyLayout::FixedPlusStr(_) | KeyLayout::SingleString(_) | KeyLayout::Composite(_) => {
            u64::MAX
        }
    };
    (est_rows / 4).max(16).min(domain)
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
///
/// The retained per-worker vectors are admitted against `pool` before they
/// grow; their charge rides in [`EngineIngestOutput::_reservations`] until
/// the output drops.
///
/// # Errors
///
/// Returns the pool's refusal when the retained vectors cannot be admitted.
fn finalize_ingest_outputs(
    plan: &Arc<EngineAggPlan>,
    workers: Vec<WorkerOutput>,
    num_parts: usize,
    (pool, metrics): (&Arc<dyn MemoryPool>, &EngineIngestMetrics),
    start: Option<std::time::Instant>,
) -> DataFusionResult<Arc<EngineIngestOutput>> {
    let mut retained = FusedReservation::new("VortexAggregateExec[ingest_output]", pool);
    let (mut stores, mut worker_parts, mut reservations) = (Vec::new(), Vec::new(), Vec::new());
    retained.reserve_list(&mut stores, workers.len())?;
    retained.reserve_list(&mut worker_parts, workers.len())?;
    retained.reserve_list(&mut reservations, workers.len() + 1)?;
    for w in workers {
        metrics.files_opened.add(w.files_opened);
        metrics.scans_built.add(w.scans_built);
        metrics.segments_scanned.add(w.segments);
        metrics.bytes_read.add(w.bytes_read);
        metrics.hashes_computed.add(w.hashes);
        metrics.dict_slices.add(w.dict_slices);
        metrics.full_string_fallback_rows.add(w.fallback_rows);
        metrics.generic_decode_spans.add(w.arrow_fallback_spans);
        metrics.dict_value_gathers.add(w.dict_value_gathers);
        metrics.unread_span_cols.add(w.unread_span_cols);
        metrics.composite_key_rows.add(w.composite_key_rows);
        if let Some(counter) = &metrics.run_end_cache_hits {
            counter.add(w.run_end_cache_hits);
        }
        if let Some(counter) = &metrics.run_end_decodes {
            counter.add(w.run_end_decodes);
        }
        if let Some(store) = w.store {
            if let Some(counter) = &metrics.t1_resident_records {
                counter.add(usize::try_from(store.resident_records()).unwrap_or(usize::MAX));
            }
            stores.push(store);
        }
        worker_parts.push(w.parts);
        reservations.push(w.text_res);
    }
    if let (Some(t0), Some(counter)) = (start, &metrics.ingest_ns) {
        counter.add(usize::try_from(t0.elapsed().as_nanos()).unwrap_or(usize::MAX));
    }
    reservations.push(retained);
    Ok(Arc::new(EngineIngestOutput {
        plan: Arc::clone(plan),
        stores,
        worker_parts,
        num_parts,
        _reservations: reservations,
    }))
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
    disk_manager: Arc<datafusion::execution::disk_manager::DiskManager>,
    cancel: CancellationToken,
    shared_eval: Arc<SharedDictEvalRegistry>,
    /// Whole-column code tables this query has tried to build.
    column_dicts: Arc<ColumnDictAttempts>,
}

/// Lazily initialized worker `T1` allocation and backing `BlockStore`.
struct LazyT1Runtime {
    t1_buf: T1StorageGuard,
    t1_state: Option<T1State>,
    store: crate::engine::block_store::BlockStore,
}

/// Mutable `T1` + `BlockStore` sink passed into per-batch ingest.
struct WorkerT1Sink<'a> {
    t1_state: &'a mut Option<T1State>,
    t1_storage: &'a mut [u64],
    store: &'a mut crate::engine::block_store::BlockStore,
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
            cancel_reg: T1CancelRegistration::new(self.cancel.clone()),
            vx_session: worker_session,
            shared_eval: Arc::clone(&self.shared_eval),
            eval_cache: DictEvalCache::default(),
            run_end_cache: WorkerRunEndCache::new(&self.pool),
            dense_bufs: (0..col_count).map(|_| None).collect(),
            prepared_lanes: (0..self.spec.needed_scan_cols.len())
                .map(|_| PreparedDecodeLane::new())
                .collect(),
            span_window: FusedReservation::new("VortexAggregateExec[span_window]", &self.pool),
            col_storages: (0..col_count).map(|_| None).collect(),
            bufs: TileIngestBuffers {
                dict_cache: DictValuesCache::new(&self.pool),
                text_reg: WorkerTextRegistry::new(u32::try_from(self.worker_idx).unwrap_or(0)),
                text_res: FusedReservation::new("VortexAggregateExec[text]", &self.pool),
                carry_rec: Vec::new(),
                carry_key: CarryKey::default(),
                carry_open: false,
                scratch_fixed: Vec::new(),
                scratch_valid: Vec::new(),
                agg_ops: Vec::new(),
                hashes: 0,
                fallback_rows: 0,
                short_runs: false,
                composite: CompositeScratch::default(),
            },
            tile_cols: Vec::new(),
            span_cols: Vec::new(),
            scratch_res: FusedReservation::new("VortexAggregateExec[tile_scratch]", &self.pool),
            rows: 0,
            segments: 0,
            dict_slices: 0,
            arrow_fallback_spans: 0,
            dict_value_gathers: 0,
            unread_span_cols: 0,
            run_end_cache_hits: 0,
            run_end_decodes: 0,
        };
        (pco_scratch_res, worker_ctx, worker)
    }

    /// Lazily allocates `T1`, `BlockStore`, and the worker's tile scratch
    /// ([`EngineWorkerState::admit_tile_scratch`]) upon first non-empty batch,
    /// preserving `t1_plan` partition bits.
    ///
    /// Initial `T1` storage opens at `worker_storage_bytes` for unfiltered or
    /// large-batch keyed work (matching `distinct_exec` and sizing partition
    /// blocks to the planned fanout), keeps short filtered batches row-sized,
    /// and backs off by halving on refusal down to
    /// [`T1PhasePlan::min_open_bytes`]. Every candidate, initial or backoff,
    /// passes through [`T1PhasePlan::admit_open_bytes`], so every worker keeps
    /// the phase's partition routing with multi-record blocks even where a
    /// hash-table doubling shrinks the block pool.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the pool refuses
    /// even [`T1PhasePlan::min_open_bytes`] (nothing stays charged, so a
    /// later attempt may succeed) or when no opening within the phase's
    /// worker storage gives multi-record blocks
    /// ([`T1PhasePlan::admit_open_bytes`] returns `None`), or when the pool
    /// refuses the tile scratch, and propagates allocation, `T1` open, and
    /// `BlockStore` construction errors. A refusal releases every charge.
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
            let max_bytes = self.phase_plan.worker_storage_bytes;
            let min_bytes = t1_open_floor_bytes(&self.spec).min(max_bytes);
            est_first_batch.clamp(min_bytes, max_bytes)
        } else {
            self.phase_plan.worker_storage_bytes
        };
        let floor = self.phase_plan.min_open_bytes.max(MIN_T1_STORAGE_BYTES);
        let admit = |bytes: usize| {
            self.phase_plan
                .admit_open_bytes(&self.plan.record, bytes.max(floor))
                .ok_or_else(|| {
                    DataFusionError::ResourcesExhausted(format!(
                        "no T1 opening of {floor}..={} B gives multi-record partition blocks",
                        self.phase_plan.worker_storage_bytes
                    ))
                })
        };
        let mut t1_bytes = admit(target)?;
        let mut t1_res = TrackedReservation::new("VortexAggregateExec[T1]", &self.pool);
        let region = RegionDepot::governing(&self.pool);
        let (words, mut t1_storage) = loop {
            let words = t1_bytes / 8;
            let max_bytes = RegionDepot::region_bytes(t1_bytes);
            match t1_res.sync_exact(max_bytes) {
                Ok(()) => {
                    let v = region.try_take_initialized_u64_bounded(words, max_bytes)?;
                    break (words, v);
                }
                Err(DataFusionError::ResourcesExhausted(_)) if t1_bytes > floor => {
                    t1_bytes = admit(t1_bytes / 2)?;
                }
                Err(err) => return Err(err),
            }
        };
        t1_storage.truncate(words);
        let t1 = T1::try_open(&mut t1_storage, &self.plan.record, self.phase_plan.t1_plan)?;
        let t1_state = t1.suspend();
        let store = crate::engine::block_store::BlockStore::with_region_depot(
            1_usize << self.phase_plan.common_pbits,
            self.plan.record.words(),
            TrackedReservation::new("VortexAggregateExec[store]", &self.pool),
            Arc::clone(&region),
        )?
        .with_spill_manager(
            Arc::clone(&self.disk_manager),
            Arc::clone(&self.pool),
            Some(self.cancel.clone()),
        );
        worker.admit_tile_scratch()?;
        Ok(LazyT1Runtime {
            t1_buf: T1StorageGuard {
                buf: t1_storage,
                res: t1_res,
                region,
            },
            t1_state: Some(t1_state),
            store,
        })
    }

    /// Pushes the worker's single open carry record into `T1`, then suspends
    /// it with its pool chains and live table slots in place beside the
    /// spilled store, so the owner merge reads both without a drain or spill.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when the runtime lost its `T1`
    /// state, and propagates `T1` resume, push, and cancellation errors.
    fn retain_partitions(
        &self,
        mut rt: LazyT1Runtime,
        worker: &mut EngineWorkerState,
    ) -> DataFusionResult<WorkerPartitions> {
        let state = rt
            .t1_state
            .take()
            .ok_or_else(|| DataFusionError::Internal("missing T1 state".to_owned()))?;
        let mut t1 = T1::resume(&mut rt.t1_buf.buf, &self.plan.record, state)?;
        worker.close_open_carry(&mut t1, &mut rt.store)?;
        rt.store.seal_spill()?;
        let state = t1.suspend();
        WorkerPartitions::retain(rt.store, rt.t1_buf, state, &self.plan.record, &self.cancel)
    }

    /// Drains every claim this worker wins through one [`WorkerScanCursor`]
    /// built before the first claim: each granted window advances the
    /// retained reader in place when it continues the previous one, so
    /// contiguous work reuses one source, reader, and the worker's prepared
    /// lanes, and only a gap, steal, or file change rebuilds. Cancellation
    /// is checked before each claim and morsel is taken, so a cancelled
    /// worker leaves unstarted work with the scheduler. Folds every batch
    /// into the worker's lazily opened `T1`, then retains its partitions for
    /// the owner merge.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation and propagates
    /// scan, decode, memory admission, and `T1` errors; every error releases
    /// the cursor's source and reader.
    async fn run(&mut self) -> DataFusionResult<WorkerOutput> {
        let (pco_scratch_res, mut worker_ctx, mut worker) = self.open_light_state();
        let mut t1_runtime: Option<LazyT1Runtime> = None;
        let spec = Arc::clone(&self.spec);
        let mut cursor = WorkerScanCursor::new(
            &spec.vortex_source,
            Arc::clone(&self.object_store),
            &spec.file_scan_config,
        );
        let is_text = |&col: &usize| self.plan.is_str_key_col(col) || spec.is_byte_extrema(col);
        let mut column_dicts = ColumnDictLanes::try_new(
            (&spec.vortex_source, &spec.file_scan_config),
            (0..spec.needed_scan_cols.len())
                .filter(is_text)
                .map(|col| spec.needed_scan_cols[col]),
            (&self.object_store, &self.pool),
            &self.cancel,
            &self.column_dicts,
        );
        let mut bytes_read = 0_usize;
        let allow_coalesce = self.spec.file_scan_config.limit.is_none();

        while let Some(mut claim) = {
            cursor.check_cancel(&self.cancel)?;
            MorselScheduler::claim_for_worker(&self.scheduler, self.worker_idx)
        } {
            while let Some(morsel) = {
                cursor.check_cancel(&self.cancel)?;
                claim.next_scan_morsel(allow_coalesce)
            } {
                let units = morsel.units;
                bytes_read = bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
                let file = column_dicts.is_some().then(|| morsel.file.clone());
                cursor.advance(morsel, &self.cancel).await?;
                if let (Some(lanes), Some(file)) = (column_dicts.as_mut(), file) {
                    lanes.start_window(file, cursor.reads_in_row_order());
                }
                let mut morsel_batches = 0_usize;
                while let Some(mut batch) = cursor.next_batch(&self.cancel).await? {
                    morsel_batches = morsel_batches.saturating_add(1);
                    let batch_rows = batch_row_count(&batch);
                    if batch_rows == 0 {
                        continue;
                    }
                    if let Some(lanes) = column_dicts.as_mut() {
                        batch = lanes.encode(batch, &mut worker_ctx).await?;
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
                    worker
                        .ingest_scan_batch(batch, &mut worker_ctx, &mut sink)
                        .await?;
                }
                if morsel_batches == 0 && units > 0 {
                    claim.record_skipped(units);
                }
            }
        }
        cursor.release();
        let (files_opened, scans_built) = cursor.stats().plan_metrics();

        let store = t1_runtime
            .map(|rt| self.retain_partitions(rt, &mut worker))
            .transpose()?;

        Ok(worker.finish_output(
            self.worker_idx,
            store,
            (files_opened, scans_built, bytes_read),
            worker_ctx,
            pco_scratch_res,
        ))
    }
}

impl WorkerT1Sink<'_> {
    /// Resumes the worker's suspended `T1` over its storage for `f`, then
    /// suspends it again whether or not `f` succeeds, so no borrowed `T1`
    /// state is held across an await.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when no suspended state is
    /// present, propagates `T1` resume errors, and returns `f`'s error.
    fn with_t1<R>(
        &mut self,
        record: &crate::engine::RecordDesc,
        f: impl FnOnce(&mut T1<'_>, &mut crate::engine::block_store::BlockStore) -> DataFusionResult<R>,
    ) -> DataFusionResult<R> {
        let state = self
            .t1_state
            .take()
            .ok_or_else(|| DataFusionError::Internal("missing T1 state".to_owned()))?;
        let mut t1 = T1::resume(self.t1_storage, record, state)?;
        let res = f(&mut t1, self.store);
        *self.t1_state = Some(t1.suspend());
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
    cancel_reg: T1CancelRegistration,
    vx_session: VortexSession,
    shared_eval: Arc<SharedDictEvalRegistry>,
    eval_cache: DictEvalCache,
    run_end_cache: WorkerRunEndCache,
    dense_bufs: Vec<Option<DenseTileBuf>>,
    prepared_lanes: Vec<PreparedDecodeLane>,
    /// Reused per-span prepared columns, empty between spans, so a span
    /// allocates no column vector of its own. Declared before `span_window`
    /// so a failed worker drops any columns before releasing their charge.
    span_cols: Vec<SpanCol>,
    /// The worker's one span materialization charge, reused by every span:
    /// filtered windows, decoded dictionary entries, lane validity masks, and
    /// Arrow fallback decodes are admitted here before they decode, held
    /// while the span's tiles are ingested, and released once `span_cols`
    /// has been cleared.
    span_window: FusedReservation,
    /// One lazily admitted prepared-lane decode storage per projected column,
    /// taken by each tile ingest and restored afterwards for reuse.
    col_storages: Vec<Option<PreparedLaneStorage>>,
    bufs: TileIngestBuffers,
    /// Reused per-tile column descriptors (empty between tiles).
    tile_cols: Vec<TileCol<'static>>,
    rows: u64,
    segments: usize,
    dict_slices: usize,
    arrow_fallback_spans: usize,
    /// Tiles gathered through dictionary value lanes, one per lane per tile.
    dict_value_gathers: usize,
    /// Projected span columns skipped unread.
    unread_span_cols: usize,
    run_end_cache_hits: usize,
    run_end_decodes: usize,
    /// Charge for the reusable tile scratch in `bufs` and `tile_cols`,
    /// admitted by [`Self::admit_tile_scratch`]. Declared last so it releases
    /// only after the scratch it covers has dropped.
    scratch_res: FusedReservation,
}

impl EngineWorkerState {
    /// Admits, then allocates, the worker-owned scratch every tile reuses:
    /// the carry record, [`TILE_ROWS`] packed fixed keys and validity bytes
    /// for fixed-key layouts, one column descriptor and one span column per
    /// projected or computed column, and one prepared operation per
    /// aggregate. Wide projections and many aggregates therefore cost one
    /// admitted allocation per worker, not one per tile or span. The charge lives in `scratch_res` until the worker drops.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the pool refuses
    /// the scratch; nothing is allocated or left charged.
    fn admit_tile_scratch(&mut self) -> DataFusionResult<()> {
        /// Bytes of `n` elements of `v`'s element type.
        const fn elems_bytes<T>(_: &Vec<T>, n: usize) -> usize {
            n.saturating_mul(size_of::<T>())
        }
        let words = self.plan.record.words();
        let key_rows = if self.plan.fixed_schema().is_some() {
            TILE_ROWS
        } else {
            0
        };
        let (cols, aggs) = (self.dense_bufs.len(), self.spec.aggs.len());
        let bufs = &mut self.bufs;
        let bytes = elems_bytes(&bufs.carry_rec, words)
            + elems_bytes(&bufs.scratch_fixed, key_rows)
            + elems_bytes(&bufs.scratch_valid, key_rows)
            + elems_bytes(&bufs.agg_ops, aggs)
            + elems_bytes(&self.tile_cols, cols)
            + elems_bytes(&self.span_cols, cols)
            + CompositeScratch::bytes(&self.plan);
        self.scratch_res.sync_exact(bytes)?;
        bufs.composite = CompositeScratch::for_plan(&self.plan);
        bufs.carry_rec = vec![0_u64; words];
        bufs.scratch_fixed = Vec::with_capacity(key_rows);
        bufs.scratch_valid = Vec::with_capacity(key_rows);
        bufs.agg_ops = Vec::with_capacity(aggs);
        self.tile_cols = Vec::with_capacity(cols);
        self.span_cols = Vec::with_capacity(cols);
        Ok(())
    }

    /// Consumes the worker into its [`WorkerOutput`], handing the text parts
    /// and the reservation that already admits them to the coordinator.
    fn finish_output(
        self,
        worker_idx: usize,
        store: Option<WorkerPartitions>,
        scan_stats: (usize, usize, usize),
        worker_ctx: ExecutionCtx,
        pco_scratch_res: Option<MemoryReservation>,
    ) -> WorkerOutput {
        let (files_opened, scans_built, bytes_read) = scan_stats;
        let composite_key_rows = self.bufs.composite.rows;
        let text_res = self.bufs.text_res;
        let parts = self.bufs.text_reg.into_parts();
        let segments = self.segments;
        let hashes = self.bufs.hashes;
        let dict_slices = self.dict_slices;
        let fallback_rows = self.bufs.fallback_rows;
        let arrow_fallback_spans = self.arrow_fallback_spans;
        let (dict_value_gathers, unread_span_cols) =
            (self.dict_value_gathers, self.unread_span_cols);
        let run_end_cache_hits = self.run_end_cache_hits;
        let run_end_decodes = self.run_end_decodes;
        drop(self.run_end_cache);
        drop(worker_ctx);
        drop(self.vx_session);
        drop(pco_scratch_res);
        WorkerOutput {
            worker_idx,
            store,
            parts,
            text_res,
            segments,
            hashes,
            dict_slices,
            fallback_rows,
            arrow_fallback_spans,
            dict_value_gathers,
            unread_span_cols,
            composite_key_rows,
            run_end_cache_hits,
            run_end_decodes,
            files_opened,
            scans_built,
            bytes_read,
        }
    }

    /// Folds one scan batch into the worker's `T1` through `sink`.
    ///
    /// # Errors
    ///
    /// Propagates decoding, computed-column evaluation, cancellation, memory
    /// admission, and `T1` spill errors.
    async fn ingest_scan_batch(
        &mut self,
        batch: VortexScanBatch,
        ctx: &mut ExecutionCtx,
        sink: &mut WorkerT1Sink<'_>,
    ) -> DataFusionResult<()> {
        if !self.spec.computed_cols.is_empty() {
            return self.ingest_with_computed_cols(batch, ctx, sink).await;
        }
        let plan = Arc::clone(&self.plan);
        sink.with_t1(&plan.record, |t1, store| match batch {
            VortexScanBatch::Arrow(rb) => self.ingest_arrow_batch(&rb, ctx, t1, store),
            VortexScanBatch::Vortex(arr) => self.ingest_vortex_array(arr, ctx, t1, store),
        })
    }

    /// Peels `batch` into decoded segments and, per segment, materializes the
    /// computed columns before folding the segment into `T1`.
    ///
    /// Materialization runs under
    /// [`SharedDictEvalRegistry::run_awaiting_flights`]: when a peer worker
    /// leads a needed dictionary evaluation, this task awaits that flight
    /// (or cancellation) instead of parking its Tokio thread, and `T1` is
    /// resumed only after the segment's columns are complete.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when the worker is cancelled
    /// while awaiting a flight, and propagates decoding, evaluation, memory
    /// admission, and `T1` spill errors. Segments folded before an error
    /// stay in `T1` for the caller to drop with the worker.
    async fn ingest_with_computed_cols(
        &mut self,
        batch: VortexScanBatch,
        ctx: &mut ExecutionCtx,
        sink: &mut WorkerT1Sink<'_>,
    ) -> DataFusionResult<()> {
        let segs = peel_scan_batch_with_prepared_lanes(
            batch,
            &self.spec.needed_scan_cols,
            None,
            &mut self.prepared_lanes,
            ctx,
        )?;
        let (shared_eval, cancel) = (Arc::clone(&self.shared_eval), self.cancel.clone());
        let plan = Arc::clone(&self.plan);
        for mut seg in segs {
            self.segments += 1;
            self.rows = self.rows.saturating_add(seg.len as u64);
            shared_eval
                .run_awaiting_flights(&cancel, || {
                    let mut eval_ctx = DictEvalCtx {
                        cache: &mut self.eval_cache,
                        shared_eval: &shared_eval,
                        session: &self.vx_session,
                        ctx,
                    };
                    materialize_computed_cols(&mut seg, &self.spec.computed_cols, &mut eval_ctx)
                })
                .await?;
            sink.with_t1(&plan.record, |t1, store| {
                self.ingest_decoded_segment(&seg, ctx, t1, store)
            })?;
            self.eval_cache.release_segment_reservations();
        }
        Ok(())
    }

    /// Folds one Arrow scan batch into `t1` as a single span: every projected
    /// column is aliased as a [`SpanCol::Arrow`] (no decode, no charge) and
    /// ingested through [`Self::ingest_retained_span`], spilling to `store`.
    /// An empty batch is a no-op; otherwise it counts one segment and its rows.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::ingest_retained_span`] errors: tile decode or
    /// scratch admission, aggregate evaluation, cancellation, and `T1` spill.
    ///
    /// # Panics
    ///
    /// Panics when a `needed_scan_cols` index is outside `rb`'s columns; the
    /// spec derives those indices from the scan's projected schema, so this is
    /// an internal invariant.
    fn ingest_arrow_batch(
        &mut self,
        rb: &arrow::record_batch::RecordBatch,
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        if rb.num_rows() == 0 {
            return Ok(());
        }
        self.segments += 1;
        self.rows = self.rows.saturating_add(rb.num_rows() as u64);
        let cols = self.spec.needed_scan_cols.iter();
        let cols = cols.map(|&idx| SpanCol::Arrow(Arc::clone(rb.column(idx))));
        self.span_cols.extend(cols);
        self.ingest_retained_span(rb.num_rows(), None, ctx, t1, store)
    }

    /// Ingests one Vortex scan batch: peels its `Chunked`/`Slice` layers into
    /// struct leaves, opens each projected column over the leaf as the
    /// cheapest [`SpanCol`] its encoding admits (charging any materialized
    /// window to `window_res` while the span is live), and pushes the
    /// leaf's rows through [`Self::ingest_span_cols`] into `t1`, spilling to
    /// `store`. Counts every non-empty leaf in `segments` and its rows in
    /// `rows`; cancellation is checked once per leaf, so a cancelled scan
    /// leaves earlier leaves' records in `t1`/`store` for the caller to drop.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or a non-struct
    /// leaf, and propagates validity slicing, column-window preparation, and
    /// span ingest (tile decode, aggregate, `T1` spill) errors.
    fn ingest_vortex_array(
        &mut self,
        arr: vortex::array::ArrayRef,
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::engine::block_store::BlockStore,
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

            for proj_col in 0..self.spec.needed_scan_cols.len() {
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
                self.span_cols.push(col);
            }
            self.ingest_retained_span(leaf_len, Some(&leaf_valid), ctx, t1, store)?;
        }
        Ok(())
    }

    /// Opens projected column `proj_col` over `span` of `field_arr` as the
    /// cheapest [`SpanCol`] its encoding admits under `ancestors`, falling
    /// back to Arrow. A materialized filtered window, decoded dictionary
    /// entries, conjoined lane validity masks, and an Arrow fallback decode
    /// are charged to the worker's `span_window` before they are built; the
    /// charge is held until the span is ingested.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] when `span_window` refuses a materialization, or
    /// when slicing, prepared-lane opening, text part registration, run-end
    /// decoding, or Arrow execution fails.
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
        if let Some(filtered) =
            materialize_filtered_window(&cur, (cur_off, len), &mut self.span_window, ctx)?
        {
            (cur, cur_off) = (filtered, 0);
        }
        let slice_if_needed = |base| narrow_window(base, (cur_off, len));
        let is_str_key = self.plan.is_str_key_col(proj_col);
        let is_byte_extrema = self.spec.is_byte_extrema(proj_col);
        if is_str_key || is_byte_extrema {
            let narrowed = slice_if_needed(cur.clone())?;
            if let Some(col) = self.open_dict_codes(&narrowed, ancestors, proj_col, ctx)? {
                return Ok(col);
            }
        }
        let window = &mut self.span_window;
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
            && let Some(dict) = unwrapped.as_opt::<Dict>()
            && let Some(lane) = DictValueLane::try_open(
                slice_if_needed(dict.codes().clone())?,
                ancestors,
                &unwrap_prim_extension(unwrap_shared(dict.values().clone())),
                window,
                ctx,
            )?
        {
            return Ok(SpanCol::DictValues(lane));
        }
        if !is_str_key && matches!(unwrapped.dtype(), DType::Primitive(_, _)) {
            let narrowed = slice_if_needed(unwrapped)?;
            let transient = admit_lane_validity(window, &narrowed, ancestors)?;
            let prim = PreparedPrimitiveAny::try_open_admitted(narrowed, ancestors, window, ctx);
            window.shrink_up_to(transient);
            if let Some(prim) = prim? {
                return Ok(SpanCol::Primitive(prim));
            }
        }
        self.arrow_fallback_spans += 1;
        tracing::debug!(
            proj_col,
            str_key = is_str_key,
            encoding = cur.encoding_id().as_ref(),
            dtype = %cur.dtype(),
            "engine generic decode span: no prepared lane admitted the leaf"
        );
        let arr =
            vortex_array_to_arrow_admitted(&slice_if_needed(cur)?, (window, &self.pool), ctx)?;
        Ok(SpanCol::Arrow(arr))
    }

    /// Opens string key or string extremum column `proj_col` as dictionary
    /// codes, registering its dictionary for each of those uses. Returns
    /// `None` if `array` is not a dictionary a prepared lane admits.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if opening the lane or registering the
    /// dictionary fails, including on memory-pool refusal.
    fn open_dict_codes(
        &mut self,
        array: &vortex::array::ArrayRef,
        ancestors: &[Validity],
        proj_col: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<SpanCol>> {
        let Some((lane, text_part, _)) = open_prepared_dict_lane_and_part(
            array,
            ancestors,
            self.plan.fp_keys,
            &self.pool,
            &self.cancel,
            ctx,
        )?
        else {
            return Ok(None);
        };
        self.dict_slices += 1;
        let extrema_part_id = match self.plan.record.byte_extrema.as_ref() {
            Some(reg) if self.spec.is_byte_extrema(proj_col) => {
                Some(reg.register_part(text_part.clone())?)
            }
            _ => None,
        };
        let part_id = if self.plan.is_str_key_col(proj_col) {
            let bufs = &mut self.bufs;
            bufs.text_reg
                .push_part_admitted(text_part, &mut bufs.text_res)?
        } else {
            0
        };
        Ok(Some(SpanCol::DictCodes {
            lane,
            part_id,
            extrema_part_id,
        }))
    }

    /// Ingests one segment carrying materialized computed columns. A source
    /// column only computed columns read (e.g. the raw string behind a
    /// completed dictionary length) is never opened or converted.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] when opening a span column or tile ingest fails.
    fn ingest_decoded_segment(
        &mut self,
        seg: &DecodedSegment,
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        if seg.len == 0 {
            return Ok(());
        }
        for (col_idx, col) in seg.columns.iter().enumerate() {
            if !tile_reads_proj_col(&self.spec, col_idx) {
                self.span_cols.push(SpanCol::Unread);
                continue;
            }
            let is_str_key = self.plan.is_str_key_col(col_idx);
            let span_col = self.vortex_col_to_span_col(col, col_idx, is_str_key, ctx)?;
            self.span_cols.push(span_col);
        }
        self.ingest_retained_span(seg.len, None, ctx, t1, store)
    }

    /// Ingests the span opened into `span_cols`, closes any open carry run at
    /// this source-window boundary, then clears `span_cols` and releases the
    /// span's `span_window` charge, keeping both (and the vector's capacity)
    /// for the worker's next span whether or not ingest succeeds. A span whose
    /// opening fails leaves its columns for the failing worker to drop.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::ingest_span_cols`] and [`Self::close_open_carry`] errors.
    fn ingest_retained_span(
        &mut self,
        len: usize,
        ancestors: Option<&[Validity]>,
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        let mut cols = std::mem::take(&mut self.span_cols);
        let ingested = self
            .ingest_span_cols(&cols, len, ancestors, ctx, t1, store)
            .and_then(|()| self.close_open_carry(t1, store));
        cols.clear();
        self.span_cols = cols;
        let held = self.span_window.reserved();
        self.span_window.shrink_up_to(held);
        ingested
    }

    /// Closes any open carry run at a source-window or finalization boundary,
    /// incrementing `bufs.hashes` only after `T1` accepts the record.
    ///
    /// Admitted `CountSumAvg` carries (`6` or `7` words) route through a
    /// cancellation-aware [`crate::engine::t1::T1Writer::push_lifted`] so
    /// constant-key windows emit straight through `push_fixed`.
    ///
    /// # Errors
    ///
    /// Propagates cancellation or `T1` push/flush errors without clearing `carry_open`.
    fn close_open_carry(
        &mut self,
        t1: &mut T1<'_>,
        store: &mut crate::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        super::tile_ingest::close_open_carry(
            &self.plan,
            &mut self.bufs,
            Some(self.cancel_reg.flag()),
            t1,
            store,
        )
    }

    /// Adapts decoded segment column `col` (projected column `proj_col`) to a
    /// [`SpanCol`], preferring prepared lanes over Arrow materialization.
    /// Decoded dictionary entries and any Arrow fallback decode or cast are
    /// charged to the worker's `span_window` (an Arrow fallback alias charges
    /// nothing), held until the span is ingested.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] when `span_window` refuses decoded entries, or
    /// when slicing, prepared-lane opening, text part registration, or Arrow
    /// conversion fails.
    fn vortex_col_to_span_col(
        &mut self,
        col: &VortexColumn,
        proj_col: usize,
        is_str_key: bool,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<SpanCol> {
        let is_byte_extrema = self.spec.is_byte_extrema(proj_col);
        if (is_str_key || is_byte_extrema)
            && let VortexColumn::Dict {
                codes,
                values,
                compacted: None,
                offset,
                len: d_len,
                ..
            } = col
        {
            let sliced_codes = narrow_window(codes.to_array_ref(), (*offset, *d_len))?;
            if let Ok(dict_arr) =
                vortex::array::arrays::DictArray::try_new(sliced_codes, values.clone())
                && let Some(span_col) =
                    self.open_dict_codes(&dict_arr.into_array(), &[], proj_col, ctx)?
            {
                return Ok(span_col);
            }
        }
        let window = &mut self.span_window;
        if !is_str_key && let Some(span_col) = try_vortex_non_str_col_to_span(col, window, ctx)? {
            return Ok(span_col);
        }
        self.arrow_fallback_spans += 1;
        tracing::debug!(
            proj_col,
            str_key = is_str_key,
            "engine generic decode span: no prepared lane admitted the decoded column"
        );
        let target_dt = arrow_type_for_proj_col(&self.spec, proj_col);
        let arr = vortex_col_to_arrow_slice_admitted(col, &target_dt, (window, &self.pool), ctx)?;
        Ok(SpanCol::Arrow(arr))
    }

    fn ingest_span_cols(
        &mut self,
        cols: &[SpanCol],
        len: usize,
        ancestors: Option<&[Validity]>,
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        let mut ancestor_valid = [true; TILE_ROWS];
        let has_nullable_ancestors = ancestors.is_some_and(|ancs| {
            ancs.iter()
                .any(|v| !matches!(v, Validity::NonNullable | Validity::AllValid))
        });
        let count = |want: fn(&SpanCol) -> bool| cols.iter().filter(|c| want(c)).count();
        let dict_lanes = count(|c| matches!(c, SpanCol::DictValues(_)));
        self.unread_span_cols += count(|c| matches!(c, SpanCol::Unread));
        let mut tile_off = 0_usize;
        while tile_off < len {
            if tile_off > 0
                && tile_off.is_multiple_of(8 * TILE_ROWS)
                && self.cancel_reg.flag().load(AtomicOrdering::Acquire)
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
            self.dict_value_gathers += dict_lanes;
            tile_off = tile_end;
        }
        Ok(())
    }

    /// Decodes `rows` (at most one tile) of every projected column in `cols`
    /// under `ancestor_valid` into borrowed [`TileCol`]s over the worker's
    /// reusable lane storages and dense buffers, then folds the tile into
    /// `t1` through a tile-scoped [`T1`] writer that spills to `store`. The
    /// storages and the admitted column descriptor buffer are taken for the
    /// call and always restored, including on error, so the next tile reuses
    /// them without allocating.
    ///
    /// # Errors
    ///
    /// Returns the first column's decode or scratch-admission error (no row
    /// of the tile is folded), and propagates aggregate evaluation and `T1`
    /// spill errors from the fold.
    fn ingest_tile(
        &mut self,
        cols: &[SpanCol],
        rows: std::ops::Range<usize>,
        ancestor_valid: &[bool],
        ctx: &mut ExecutionCtx,
        t1: &mut T1<'_>,
        store: &mut crate::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        const DUMMY_TILE_COL: TileCol<'static> = TileCol::RunEnd {
            bits: &[],
            valid: &[],
            ptype: PType::U64,
        };
        let tile_len = rows.len();
        let mut storages_vec = std::mem::take(&mut self.col_storages);
        let mut dense_bufs_vec = std::mem::take(&mut self.dense_bufs);
        let mut tile_cols_buf: Vec<TileCol<'_>> = std::mem::take(&mut self.tile_cols);
        tile_cols_buf.resize(cols.len(), DUMMY_TILE_COL);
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
                &tile_cols_buf,
                tile_len,
                &mut self.bufs,
                ctx,
                TileSink {
                    t1: t1.writer(Some(self.cancel_reg.flag())),
                    store,
                },
            ),
            Err(e) => Err(e),
        };
        self.tile_cols = recycle_vec(tile_cols_buf);
        self.col_storages = storages_vec;
        self.dense_bufs = dense_bufs_vec;
        res
    }
}

/// Empties `buf` and returns its allocation retyped as `Vec<U>`, so a
/// per-tile buffer of borrowed views (`U` is the same type with a longer
/// lifetime) is kept between tiles without reallocating.
///
/// The standard library collects a mapped `vec::IntoIter` in place when the
/// element layouts match, so no allocation occurs for same-layout types.
pub(super) fn recycle_vec<T, U>(mut buf: Vec<T>) -> Vec<U> {
    buf.clear();
    buf.into_iter().filter_map(|_| None).collect()
}

/// Decodes one [`SpanCol`] range into a borrowed [`TileCol`], lazily admitting
/// and allocating `storage_opt` or `re_buf_opt` on demand against `pool`.
///
/// # Errors
///
/// Returns [`DataFusionError`] when `pool` refuses scratch admission or tile
/// decoding fails (including a dictionary code past its entries).
///
/// # Panics
///
/// Panics if a run-end or dictionary-values tile reads its bit buffer before
/// initializing it; each arm decodes or ensures the bits first, so this is an
/// internal invariant.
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
            let storage = lane_storage(storage_opt, pool);
            prim.decode_tile(rows, storage)
                .map(TileCol::Primitive)
                .map_err(df_vortex_err)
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
        SpanCol::DictValues(lane) => {
            let storage = lane_storage(storage_opt, pool);
            let re_buf = match re_buf_opt {
                Some(b) => b,
                None => re_buf_opt.insert(DenseTileBuf::try_new_valid(pool)?),
            };
            re_buf.try_ensure_bits()?;
            let bits = re_buf.bits.as_deref_mut().expect("bits initialized");
            let out = (&mut bits[..tile_len], &mut re_buf.valid[..tile_len]);
            lane.gather_tile(rows, ancestor_valid, storage, out)?;
            let bits = re_buf.bits.as_deref().expect("DictValues bits initialized");
            Ok(TileCol::RunEnd {
                bits: &bits[..tile_len],
                valid: &re_buf.valid[..tile_len],
                ptype: lane.ptype(),
            })
        }
        SpanCol::Constant { scalar } => Ok(TileCol::Constant {
            scalar,
            ancestor_valid,
        }),
        SpanCol::Unread => Ok(TileCol::RunEnd {
            bits: &[],
            valid: &[],
            ptype: PType::U64,
        }),
        SpanCol::DictCodes {
            lane,
            part_id,
            extrema_part_id,
        } => {
            let storage = lane_storage(storage_opt, pool);
            lane.decode_codes_tile(rows, storage)
                .map(|tile| TileCol::Dict {
                    tile,
                    lane,
                    part_id: *part_id,
                    extrema_part_id: *extrema_part_id,
                })
                .map_err(df_vortex_err)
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

/// Returns `true` when a group key or aggregate input of `spec` reads
/// projected column `proj_col`; a column only computed columns read is unread.
fn tile_reads_proj_col(spec: &VortexAggregateSpec, proj_col: usize) -> bool {
    let fixed = |cols: &[crate::aggregate_exec::key_layout::FixedKeyCol]| {
        cols.iter().any(|c| c.proj_col == proj_col)
    };
    let key = match &spec.layout {
        KeyLayout::Empty => false,
        KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => fixed(&s.cols),
        KeyLayout::SingleString(s) => s.proj_col == proj_col,
        KeyLayout::FixedPlusStr(s) => s.str_col.proj_col == proj_col || fixed(&s.fixed_schema.cols),
        KeyLayout::Composite(s) => {
            s.fixed_schema.cols.iter().any(|c| c.proj_col == proj_col)
                || s.str_cols.iter().any(|c| c.proj_col == proj_col)
                || s.predicate_type(proj_col).is_some()
        }
    };
    key || spec.aggs.iter().any(|agg| agg.proj_col() == Some(proj_col))
}

/// Returns the worker's reusable prepared lane storage, creating it on first
/// use with a reservation against `pool` (when given) that each lane buffer
/// charges on its own first decode.
fn lane_storage<'s>(
    storage_opt: &'s mut Option<PreparedLaneStorage>,
    pool: Option<&Arc<dyn MemoryPool>>,
) -> &'s mut PreparedLaneStorage {
    storage_opt.get_or_insert_with(|| {
        PreparedLaneStorage::new(
            pool.map(|p| FusedReservation::new("EngineExec[prepared_lane]", p)),
        )
    })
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
/// without Arrow materialization, charging decoded dictionary entries to
/// `window`.
///
/// # Errors
///
/// Returns [`DataFusionError`] when `window` refuses decoded entries, or when
/// slicing or opening a prepared lane fails.
fn try_vortex_non_str_col_to_span(
    col: &VortexColumn,
    window: &mut FusedReservation,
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
            window,
            ctx,
        ),
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            len,
        } if matches!(array.dtype(), DType::Primitive(_, _)) => {
            open_prepared_primitive_window(array.clone(), validity, (*offset, *len), window, ctx)
        }
        VortexColumn::Dict {
            codes,
            values,
            compacted: None,
            offset,
            len,
            ..
        } => {
            let codes = narrow_window(codes.to_array_ref(), (*offset, *len))?;
            Ok(DictValueLane::try_open(codes, &[], values, window, ctx)?.map(SpanCol::DictValues))
        }
        _ => Ok(None),
    }
}

/// Materializes window `span` of a lazily filtered primitive span, or of a
/// dictionary whose codes are lazily filtered (keeping its entries), into
/// canonical primitive storage, so a filtered scan still opens prepared
/// primitive and dictionary-value lanes instead of the Arrow fallback. Only
/// the window's rows are decoded, after their canonical values and validity
/// are charged to `window`; the caller holds `window` until the window's last
/// consumer finishes. A compressed filter child decodes every physical row
/// between the window's first and last survivor, so that transient decode is
/// charged too and released once the window is canonical. Returns `None` for
/// any other array.
///
/// # Errors
///
/// Returns [`DataFusionError`] when `window` refuses the materialization or
/// slicing or executing the window fails.
fn materialize_filtered_window(
    cur: &VortexArrayRef,
    span: (usize, usize),
    window: &mut FusedReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexArrayRef>> {
    let ext = |e| DataFusionError::External(Box::new(e));
    let is_filter = |a: &VortexArrayRef| unwrap_shared(a.clone()).as_opt::<Filter>().is_some();
    if is_filter(cur) && matches!(cur.dtype(), DType::Primitive(_, _)) {
        let rows = narrow_window(cur.clone(), span)?;
        let transient = admit_filtered_primitive(window, &rows)?;
        let rows = rows.execute::<PrimitiveArray>(ctx).map_err(ext);
        window.shrink_up_to(transient);
        return Ok(Some(rows?.into_array()));
    }
    let Some(dict) = cur.as_opt::<Dict>() else {
        return Ok(None);
    };
    if !is_filter(dict.codes()) {
        return Ok(None);
    }
    let codes = narrow_window(dict.codes().clone(), span)?;
    let transient = admit_filtered_primitive(window, &codes)?;
    let codes = codes.execute::<PrimitiveArray>(ctx).map_err(ext);
    window.shrink_up_to(transient);
    let dict = DictArray::try_new(codes?.into_array(), dict.values().clone()).map_err(ext)?;
    Ok(Some(dict.into_array()))
}

/// Governed [`vortex_col_to_arrow_slice`](crate::vortex_scan::vector::arrow::vortex_col_to_arrow_slice) for engine ingest: charges
/// `window` for every buffer the conversion allocates before it runs and
/// leaves those charges held for the caller to release with the returned
/// array. An Arrow fallback slice is an alias of the scan's batch and charges
/// nothing to decode; every other column charges `target_type`'s fixed-width
/// buffers (16-byte views for variable-width types) plus validity, and an
/// `OnPair` column its decoded payload, whose staged lengths stay
/// charged to `pool` until decoding finishes. A dictionary column's decode
/// gathers views over its entries' buffers and adds no payload. A cast to
/// `target_type` charges its output again before casting, plus the raw
/// payload when `target_type` is variable-width.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] when `window` or `pool`
/// refuses a charge, and propagates decode-bound, Arrow conversion, and cast
/// failures.
fn vortex_col_to_arrow_slice_admitted(
    col: &VortexColumn,
    target_type: &DataType,
    (window, pool): (&mut TrackedReservation, &Arc<dyn MemoryPool>),
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<ArrayRef> {
    let rows = match col {
        VortexColumn::ArrowFallback { len, .. }
        | VortexColumn::OnPair { len, .. }
        | VortexColumn::Primitive { len, .. }
        | VortexColumn::PackedPrimitive { len, .. }
        | VortexColumn::RunEnd { len, .. }
        | VortexColumn::Constant { len, .. }
        | VortexColumn::Dict { len, .. } => *len,
    };
    let fixed = target_type
        .primitive_width()
        .unwrap_or(16)
        .saturating_mul(rows)
        .saturating_add(rows.div_ceil(8));
    let staged =
        datafusion::execution::memory_pool::MemoryConsumer::new("vortex_col_decode_lengths")
            .register(pool);
    match col {
        VortexColumn::ArrowFallback { .. } => {}
        VortexColumn::Dict { .. } => window.try_grow(fixed)?,
        _ => {
            let payload = vortex_col_decode_payload_bound(col, &staged, ctx)?;
            window.try_grow(fixed.saturating_add(payload))?;
        }
    }
    let raw = vortex_col_to_arrow_raw(col, ctx)?;
    drop(staged);
    if raw.data_type() == target_type {
        return Ok(raw);
    }
    let payload = if target_type.primitive_width().is_some() {
        0
    } else {
        raw.get_buffer_memory_size()
    };
    window.try_grow(fixed.saturating_add(payload))?;
    arrow::compute::cast(&raw, target_type)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Governed `execute_arrow` of Vortex `array` for engine ingest: a canonical
/// primitive array converts zero-copy and charges nothing; any other array
/// charges `window` its physical width per row (16-byte views for
/// non-primitive types) plus validity, and a compressed string array its
/// decoded payload, before converting. The window charge stays held for the
/// caller to release with the returned array; staged lengths stay charged to
/// `pool` until conversion finishes.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] when `window` or `pool`
/// refuses a charge, and propagates decode-bound and Arrow conversion failures.
fn vortex_array_to_arrow_admitted(
    array: &vortex::array::ArrayRef,
    (window, pool): (&mut TrackedReservation, &Arc<dyn MemoryPool>),
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<ArrayRef> {
    use vortex::array::dtype::DType;
    let rows = array.len();
    let staged =
        datafusion::execution::memory_pool::MemoryConsumer::new("vortex_array_decode_lengths")
            .register(pool);
    if array.as_opt::<vortex::array::arrays::Primitive>().is_none() {
        let width = match array.dtype() {
            DType::Primitive(ptype, _) => ptype.byte_width(),
            DType::Bool(_) => 1,
            _ => 16,
        };
        let payload = vortex_array_decode_payload_bound(array, 0..rows, &staged, ctx)?;
        let fixed = rows.saturating_mul(width).saturating_add(rows.div_ceil(8));
        window.try_grow(fixed.saturating_add(payload.unwrap_or(0)))?;
    }
    let arrow = array
        .clone()
        .execute_arrow(None, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)));
    drop(staged);
    arrow
}

/// Charges `window` for executing filtered primitive `rows`: its canonical
/// output and, when `rows` is a lazy filter over a child that is not
/// canonical, the child's canonical decode across the physical rows its
/// survivors span. Returns the transient child bytes, which the caller
/// releases once execution finishes; the output charge stays.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] when `window` refuses
/// either charge, leaving nothing of this call reserved.
fn admit_filtered_primitive(
    window: &mut FusedReservation,
    rows: &VortexArrayRef,
) -> DataFusionResult<usize> {
    use vortex::array::arrays::filter::FilterArraySlotsExt as _;
    let output = canonical_primitive_bytes(rows);
    let rows = unwrap_shared(rows.clone());
    let transient = rows
        .as_opt::<Filter>()
        .map(|f| unwrap_shared(f.child().clone()))
        .filter(|child| child.as_opt::<vortex::array::arrays::Primitive>().is_none())
        .map_or(0, |child| canonical_primitive_bytes(&child));
    window.try_grow(output.saturating_add(transient))?;
    Ok(transient)
}

/// Narrows `array` to the `(offset, len)` window, returning it unchanged when
/// the window covers the whole array.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] when Vortex slicing fails.
fn narrow_window(
    array: VortexArrayRef,
    (offset, len): (usize, usize),
) -> DataFusionResult<VortexArrayRef> {
    if offset == 0 && len == array.len() {
        return Ok(array);
    }
    array
        .slice(offset..offset + len)
        .map_err(|e| DataFusionError::External(Box::new(e)))
}

/// Opens a [`PreparedPrimitiveAny`] window from an already-peeled primitive
/// or FastLanes-packed source array and aligned validity mask, decoding an
/// encoding no prepared lane reads through
/// [`PreparedPrimitiveAny::try_open_admitted`].
///
/// # Errors
///
/// Returns [`DataFusionError`] when `window` refuses a canonical decode, or
/// when slicing, decoding, or opening the lane fails.
fn open_prepared_primitive_window(
    array: VortexArrayRef,
    validity: &Mask,
    span: (usize, usize),
    window: &mut FusedReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<SpanCol>> {
    let (offset, len) = span;
    let narrowed = narrow_window(array, span)?;
    let anc = (!validity.all_true()).then(|| {
        [Validity::from_mask(
            validity.slice(offset..(offset + len)),
            Nullability::Nullable,
        )]
    });
    let anc_slice = anc.as_ref().map_or(&[][..], |a| &a[..]);
    Ok(
        PreparedPrimitiveAny::try_open_admitted(narrowed, anc_slice, window, ctx)?
            .map(SpanCol::Primitive),
    )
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
pub(super) mod t1_phase_tests;

/// Production SQL ingest tests: filtered dictionary-length averages and
/// dictionary-encoded integer aggregates over two fixed keys.
#[cfg(test)]
mod prepared_sql_tests;

/// Pins source-window carry closure at `EngineWorkerState::ingest_retained_span`
/// and `EngineWorkerState::close_open_carry`.
#[cfg(test)]
mod source_window_close_tests {
    use super::*;
    use crate::aggregate_exec::key_layout::{FixedKeySchema, KeyLayout};
    use crate::engine::t1::{T1, T1BypassPolicy, T1Plan};

    /// Builds a minimal single-column `COUNT(*)` worker over `pool` and `cancel`.
    pub(super) fn test_worker(
        pool: &Arc<dyn MemoryPool>,
        cancel: &CancellationToken,
    ) -> (EngineWorkerState, crate::engine::RecordDesc) {
        use crate::aggregate_exec::state::AggKind;
        use datafusion::datasource::object_store::ObjectStoreUrl;
        use datafusion::datasource::physical_plan::{FileScanConfigBuilder, FileSource};
        use datafusion::datasource::table_schema::TableSchema;

        let schema =
            FixedKeySchema::try_new(&[(0, DataType::Int32, false)], 64, false).expect("schema");
        let arrow_schema = Arc::new(arrow::datatypes::Schema::new(vec![
            arrow::datatypes::Field::new("k", DataType::Int32, false),
        ]));
        let aggs = vec![AggKind::CountStar];
        let record = crate::engine::RecordDesc::try_new(
            1,
            1,
            &[crate::engine::SlotKind::Count],
            Some(0),
            false,
        )
        .expect("desc");
        let layout = KeyLayout::FixedU64(schema);
        let plan = Arc::new(EngineAggPlan {
            layout: layout.clone(),
            fp_keys: crate::storage::dictionary::key::FingerprintKeys::process(),
            fixed_words: 1,
            packed_str_null_bit: None,
            str_proj_col: None,
            str_rep_slot_idx: None,
            composite_rep_slots: Vec::new(),
            agg_slot_indices: vec![0],
            record: record.clone(),
        });
        let vx_session = crate::vortex_scan::oracle_vortex_session();
        let source = Arc::new(vortex_datafusion::VortexSource::new(
            TableSchema::from(Arc::clone(&arrow_schema)),
            vx_session.clone(),
        ));
        let source_dyn: Arc<dyn FileSource> = Arc::clone(&source) as Arc<dyn FileSource>;
        let spec = Arc::new(VortexAggregateSpec {
            file_scan_config: FileScanConfigBuilder::new(
                ObjectStoreUrl::local_filesystem(),
                source_dyn,
            )
            .build(),
            vortex_source: source,
            needed_scan_cols: vec![0],
            computed_cols: Vec::new(),
            layout,
            aggs,
            output_mode: crate::aggregate_exec::state::AggregateOutputMode::Partial,
            having: Vec::new(),
            top_k: None,
            output_partitions: 1,
            output_schema: arrow_schema,
        });
        let worker = EngineWorkerState {
            spec,
            plan,
            pool: Arc::clone(pool),
            cancel: cancel.clone(),
            cancel_reg: T1CancelRegistration::new(cancel.clone()),
            vx_session,
            shared_eval: Arc::new(SharedDictEvalRegistry::new(pool)),
            eval_cache: DictEvalCache::default(),
            run_end_cache: WorkerRunEndCache::new(pool),
            dense_bufs: vec![None],
            prepared_lanes: vec![PreparedDecodeLane::new()],
            span_cols: Vec::new(),
            span_window: FusedReservation::new("test[span]", pool),
            col_storages: vec![None],
            bufs: TileIngestBuffers {
                dict_cache: DictValuesCache::new(pool),
                text_reg: WorkerTextRegistry::new(0),
                text_res: FusedReservation::new("test[text]", pool),
                carry_rec: vec![0_u64; record.words()],
                carry_key: CarryKey::default(),
                carry_open: false,
                scratch_fixed: Vec::new(),
                scratch_valid: Vec::new(),
                agg_ops: Vec::new(),
                hashes: 0,
                fallback_rows: 0,
                short_runs: false,
                composite: CompositeScratch::default(),
            },
            tile_cols: Vec::new(),
            rows: 0,
            segments: 0,
            dict_slices: 0,
            arrow_fallback_spans: 0,
            dict_value_gathers: 0,
            unread_span_cols: 0,
            run_end_cache_hits: 0,
            run_end_decodes: 0,
            scratch_res: FusedReservation::new("test[scratch]", pool),
        };
        (worker, record)
    }

    /// Two equal-key tiles inside one source window close once, two equal-key
    /// windows close twice, and refusal during `close_open_carry` propagates
    /// without clearing `carry_open` or counting the refused record.
    #[test]
    fn equal_keys_merge_across_tiles_but_close_at_window_boundary() {
        use arrow::array::Array as _;
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        use vortex::array::VortexSessionExecute as _;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let cancel = CancellationToken::new();
        let (mut worker, record) = test_worker(&pool, &cancel);
        let mut ctx = worker.vx_session.create_execution_ctx();
        let mut storage = vec![0_u64; (64 << 10) / 8];
        let t1_plan = T1Plan {
            pinned_partition_bits: Some(3),
            policy: T1BypassPolicy {
                declared_bypass: true,
                ..T1BypassPolicy::default()
            },
            ..T1Plan::default()
        };
        let mut t1 = T1::try_open(&mut storage, &record, t1_plan).expect("t1");
        let res = crate::resources::memory::TrackedReservation::new("win", &pool);
        let mut store =
            crate::engine::block_store::BlockStore::new(8, record.words(), res).expect("store");

        let one_win = Arc::new(arrow::array::Int32Array::from_iter_values(vec![
            7_i32;
            TILE_ROWS
                + 16
        ])) as arrow::array::ArrayRef;
        worker.span_cols.push(SpanCol::Arrow(Arc::clone(&one_win)));
        worker
            .ingest_retained_span(one_win.len(), None, &mut ctx, &mut t1, &mut store)
            .expect("window 1");
        assert!(!worker.bufs.carry_open, "window 1 closed open carry");
        assert_eq!(worker.bufs.hashes, 1, "two tiles in one window => 1 record");

        worker.span_cols.push(SpanCol::Arrow(Arc::clone(&one_win)));
        worker
            .ingest_retained_span(one_win.len(), None, &mut ctx, &mut t1, &mut store)
            .expect("window 2");
        assert!(!worker.bufs.carry_open, "window 2 closed open carry");
        assert_eq!(worker.bufs.hashes, 2, "two equal-key windows => 2 records");

        // Refusal driven directly through `ingest_retained_span` (cancelled rollover
        // on an empty partition block) leaves carry_open true and hashes exact.
        let p7 = crate::storage::dictionary::key::KeyHash::of(&[7]).partition(3);
        let other = (8_i32..1_024)
            .find(|&k| {
                crate::storage::dictionary::key::KeyHash::of(&[i64::from(k).cast_unsigned()])
                    .partition(3)
                    != p7
            })
            .expect("distinct partition");
        let other_win = Arc::new(arrow::array::Int32Array::from_iter_values(vec![other; 4]))
            as arrow::array::ArrayRef;
        worker.span_cols.push(SpanCol::Arrow(other_win));
        worker.cancel.cancel();
        let err = worker.ingest_retained_span(4, None, &mut ctx, &mut t1, &mut store);
        assert!(err.is_err(), "cancelled ingest_retained_span must fail");
        assert!(worker.bufs.carry_open, "refusal preserves carry_open");
        assert_eq!(worker.bufs.hashes, 2, "refusal must not count record");
    }
}
