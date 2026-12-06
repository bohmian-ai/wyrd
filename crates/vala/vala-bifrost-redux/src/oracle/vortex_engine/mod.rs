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
//! - [`phase1`] & [`phase2`]: 2-level cache-aware radix aggregation (`16 -> 64/32`
//!   L2-resident sub-buckets) with stream-freeing and end-to-end `MemoryPool`
//!   accounting across both phases.

pub(crate) mod agg_state;
pub(crate) mod count_distinct;
pub(crate) mod dict_eval;
pub(crate) mod german_str;
pub(crate) mod key_layout;
pub(crate) mod morsel;
pub(crate) mod phase1;
pub(crate) mod phase2;
pub(crate) mod planner;
#[cfg(test)]
mod tests;
pub(crate) mod top_k;
pub(crate) mod unordered_limit;
pub(crate) mod vector;

use std::fmt::{self, Debug, Formatter};
use std::sync::{Arc, Mutex};

use arrow::datatypes::SchemaRef;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::common::runtime::SpawnedTask;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::metrics::{BaselineMetrics, ExecutionPlanMetricsSet, MetricsSet};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use futures_util::StreamExt as _;
use tokio::sync::OnceCell;
use vortex::array::VortexSessionExecute as _;
use vortex_datafusion::{VortexScanBatch, VortexSource};

use self::agg_state::{AccSlot, AggKind, AggregateOutputMode, ScatterSpec};
use self::count_distinct::{
    DistinctChunkAny, DistinctPartitionChunks, GroupKey, redecode_hashed_german_str,
};
use self::dict_eval::{ComputedColSpec, DictEvalCache, materialize_computed_cols};
use self::german_str::{
    BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena, StrOutputDecoder, StrStore,
};
use self::key_layout::KeyLayout;
use self::morsel::MorselScheduler;
use self::phase1::{
    NUM_PARTITIONS, PartitionInput, PartitionSlot, Phase1Data, Phase1Output, Phase1ReservationPool,
    SegmentScratchBufs, TrackedReservation, WorkerKeyState, WorkerState,
};
use self::phase2::{Phase2RunRequest, run_phase2_for_output_partition};
use self::top_k::TopKSpec;
use self::unordered_limit::{PilotContext, run_unordered_limit_pilot};
use self::vector::{DictValuesCache, WorkerScratch, peel_scan_batch};

pub(crate) use self::planner::fuse_vortex_plans;

/// Cloneable error wrapper for sharing Phase 1 failures across output partitions
/// through [`tokio::sync::OnceCell`].
#[derive(Clone, Debug)]
enum Phase1Error {
    ResourcesExhausted(String),
    Execution(String),
}

impl Phase1Error {
    /// Converts a [`DataFusionError`] into a cloneable [`Phase1Error`].
    fn from_df(err: DataFusionError) -> Self {
        match err {
            DataFusionError::ResourcesExhausted(msg) => Self::ResourcesExhausted(msg),
            other => Self::Execution(other.to_string()),
        }
    }

    /// Converts this [`Phase1Error`] back into a [`DataFusionError`].
    fn into_df(self) -> DataFusionError {
        match self {
            Self::ResourcesExhausted(msg) => DataFusionError::ResourcesExhausted(msg),
            Self::Execution(msg) => DataFusionError::Execution(msg),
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
    /// Optional local Top-K specification pushed from `SortExec(fetch=K)`.
    pub(crate) top_k: Option<TopKSpec>,
    /// Optional unordered `LIMIT K` semi-join target.
    pub(crate) unordered_limit: Option<usize>,
    /// Number of output partitions.
    pub(crate) output_partitions: usize,
    /// Output `RecordBatch` schema.
    pub(crate) output_schema: SchemaRef,
}

/// Fused orthogonal physical aggregation operator over [`VortexSource`].
///
/// Supports both [`AggregateOutputMode::Final`] (local coordinator) and
/// [`AggregateOutputMode::Partial`] (distributed follower pods).
pub(crate) struct VortexAggregateExec {
    spec: Arc<VortexAggregateSpec>,
    properties: Arc<PlanProperties>,
    metrics: ExecutionPlanMetricsSet,
    phase1: Arc<OnceCell<Result<Arc<Phase1Output>, Phase1Error>>>,
}

impl VortexAggregateExec {
    /// Constructs a new [`VortexAggregateExec`] from `spec`.
    #[must_use]
    pub(crate) fn from_spec(spec: VortexAggregateSpec) -> Self {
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
            phase1: Arc::new(OnceCell::new()),
        }
    }

    /// Returns the underlying [`FileScanConfig`] for [`super::exec::OracleQueryScanStats`].
    #[inline]
    pub(crate) fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Executes Phase 1 once across `W = target_partitions` work-stealing workers.
    async fn run_phase1(
        spec: Arc<VortexAggregateSpec>,
        context: Arc<TaskContext>,
    ) -> Result<Arc<Phase1Output>, Phase1Error> {
        let pool = context.memory_pool();
        let object_store = context
            .runtime_env()
            .object_store(&spec.file_scan_config.object_store_url)
            .map_err(Phase1Error::from_df)?;
        let worker_count = context.session_config().target_partitions().max(1);
        let scheduler = Arc::new(MorselScheduler::new(&spec.file_scan_config, worker_count));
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
        let shared_dicts = Arc::new(SharedBorrowedDictRegistry::new(
            pool,
            allow_compressed_onpair,
        ));
        let vx_session = spec.vortex_source.vortex_session().clone();

        // Optional Morsel-0 semi-join pilot for unordered LIMIT K.
        let (locked_keys, pilot_batches, pilot_res) = if let Some(limit) = spec.unordered_limit {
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
                session: &vx_session,
                memory_pool: pool,
            })
            .await
            .map_err(Phase1Error::from_df)?;
            (
                pilot.locked,
                pilot.replayed_batches,
                Some(pilot.replayed_reservation),
            )
        } else {
            (None, Vec::new(), None)
        };

        // Short-circuit `LIMIT 0` without spawning any scan workers.
        if let Some(locked) = &locked_keys
            && matches!(locked.as_ref(), unordered_limit::LockedKeys::Empty)
        {
            drop(pilot_res);
            let registry = Arc::try_unwrap(shared_dicts).map_err(|_| {
                Phase1Error::Execution(
                    "SharedBorrowedDictRegistry still has active references".into(),
                )
            })?;
            let frozen_dicts = registry.freeze().map_err(Phase1Error::from_df)?;
            return Ok(Arc::new(Phase1Output {
                borrowed_dicts: frozen_dicts,
                worker_arenas: Vec::new(),
                data: Phase1Data::Locked {
                    locked: Arc::clone(locked),
                    accs: Vec::new(),
                    seen: Vec::new(),
                },
                total_rows: 0,
                phase1_reservations: Phase1ReservationPool::new(Vec::new()),
            }));
        }

        // Distribute any replayed pilot batches round-robin to workers.
        let mut pilot_per_worker: Vec<Vec<VortexScanBatch>> =
            (0..worker_count).map(|_| Vec::new()).collect();
        for (idx, b) in pilot_batches.into_iter().enumerate() {
            pilot_per_worker[idx % worker_count].push(b);
        }

        // Spawn exactly `W` work-stealing workers (NO 32-task MPMC channel!).
        let mut handles = Vec::with_capacity(worker_count);
        for (worker_idx, replayed) in pilot_per_worker.into_iter().enumerate() {
            let sched = Arc::clone(&scheduler);
            let spec_w = Arc::clone(&spec);
            let store = Arc::clone(&object_store);
            let sdicts = Arc::clone(&shared_dicts);
            let locked_c = locked_keys.clone();
            let pool_c = Arc::clone(pool);
            let sess = vx_session.clone();

            handles.push(SpawnedTask::spawn(async move {
                let mut state =
                    WorkerState::new(&spec_w.layout, &spec_w.aggs, &spec_w.scatter_spec, locked_c);
                let mut dict_cache = DictValuesCache::default();
                let mut eval_cache = DictEvalCache::default();
                let mut local_dicts = sdicts.snapshot();
                let mut arena = StrArena::new();
                let mut bufs = SegmentScratchBufs::default();
                let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                let mut ctx = sess.create_execution_ctx();
                let mut tracked = TrackedReservation::new(
                    format!("VortexAggregateExec[p1:{worker_idx}]"),
                    &pool_c,
                );
                let mut worker_rows = 0u64;

                // 1. Replay any pilot batches assigned to this worker.
                for batch in replayed {
                    let mut segs = peel_scan_batch(batch, &spec_w.needed_scan_cols, &mut ctx)
                        .map_err(Phase1Error::from_df)?;
                    for seg in &mut segs {
                        materialize_computed_cols(
                            seg,
                            &spec_w.computed_cols,
                            &mut eval_cache,
                            &sess,
                            &mut ctx,
                        )
                        .map_err(Phase1Error::from_df)?;
                        let mut scratch = WorkerScratch {
                            dict_cache: &mut dict_cache,
                            shared_dicts: &sdicts,
                            local_dicts: &mut local_dicts,
                            arena: &mut arena,
                            hasher: &hasher,
                            ctx: &mut ctx,
                        };
                        worker_rows = worker_rows.saturating_add(seg.len as u64);
                        state
                            .ingest_segment(
                                &spec_w.layout,
                                seg,
                                &spec_w.aggs,
                                &spec_w.scatter_spec,
                                &mut scratch,
                                &mut bufs,
                            )
                            .map_err(Phase1Error::from_df)?;
                    }
                    let bytes = state
                        .allocated_bytes()
                        .saturating_add(arena.allocated_bytes())
                        .saturating_add(dict_cache.allocated_bytes())
                        .saturating_add(eval_cache.allocated_bytes())
                        .saturating_add(bufs.allocated_bytes());
                    tracked.sync(bytes).map_err(Phase1Error::from_df)?;
                }

                // 2. Pull contiguous morsels from own deque, stealing on drain.
                while let Some(morsel) = sched.next_for_worker(worker_idx) {
                    let open_fut = spec_w
                        .vortex_source
                        .open_scan_batches(
                            Arc::clone(&store),
                            &spec_w.file_scan_config,
                            morsel.group_idx,
                            morsel.file,
                        )
                        .map_err(Phase1Error::from_df)?;
                    let mut stream = open_fut.await.map_err(Phase1Error::from_df)?;
                    while let Some(item) = stream.next().await {
                        let batch = item.map_err(Phase1Error::from_df)?;
                        let mut segs = peel_scan_batch(batch, &spec_w.needed_scan_cols, &mut ctx)
                            .map_err(Phase1Error::from_df)?;
                        for seg in &mut segs {
                            materialize_computed_cols(
                                seg,
                                &spec_w.computed_cols,
                                &mut eval_cache,
                                &sess,
                                &mut ctx,
                            )
                            .map_err(Phase1Error::from_df)?;
                            let mut scratch = WorkerScratch {
                                dict_cache: &mut dict_cache,
                                shared_dicts: &sdicts,
                                local_dicts: &mut local_dicts,
                                arena: &mut arena,
                                hasher: &hasher,
                                ctx: &mut ctx,
                            };
                            worker_rows = worker_rows.saturating_add(seg.len as u64);
                            state
                                .ingest_segment(
                                    &spec_w.layout,
                                    seg,
                                    &spec_w.aggs,
                                    &spec_w.scatter_spec,
                                    &mut scratch,
                                    &mut bufs,
                                )
                                .map_err(Phase1Error::from_df)?;
                        }
                        let bytes = state
                            .allocated_bytes()
                            .saturating_add(arena.allocated_bytes())
                            .saturating_add(dict_cache.allocated_bytes())
                            .saturating_add(eval_cache.allocated_bytes())
                            .saturating_add(bufs.allocated_bytes());
                        tracked.sync(bytes).map_err(Phase1Error::from_df)?;
                    }
                }

                dict_cache.clear();
                eval_cache.clear();
                state.drain_l2_caches();
                let final_bytes = state
                    .allocated_bytes()
                    .saturating_add(arena.allocated_bytes());
                tracked
                    .sync_exact(final_bytes)
                    .map_err(Phase1Error::from_df)?;
                Ok::<(WorkerState, StrArena, u64, TrackedReservation), Phase1Error>((
                    state,
                    arena,
                    worker_rows,
                    tracked,
                ))
            }));
        }

        // Collect all workers' states, arenas, row counts, and reservations.
        let mut worker_states = Vec::with_capacity(worker_count);
        let mut arenas = Vec::with_capacity(worker_count);
        let mut worker_reservations = Vec::with_capacity(worker_count);
        let mut total_rows = 0u64;
        for handle in handles {
            let (st, arena, wrows, res) = handle
                .await
                .map_err(|e| Phase1Error::Execution(format!("worker task join error: {e}")))??;
            worker_states.push(st);
            arenas.push(arena.into_vec());
            worker_reservations.push(res);
            total_rows = total_rows.saturating_add(wrows);
        }
        // All replayed pilot batches have now been consumed and dropped by workers.
        drop(pilot_res);

        // Freeze shared borrowed dictionaries (single MemoryReservation for Phase 2).
        let registry = Arc::try_unwrap(shared_dicts).map_err(|_| {
            Phase1Error::Execution("SharedBorrowedDictRegistry still has active references".into())
        })?;
        let frozen_dicts = registry.freeze().map_err(Phase1Error::from_df)?;
        let store = StrStore::new(frozen_dicts.as_slice(), &arenas);

        let mut data = if let Some(locked) = locked_keys {
            assemble_locked_data(locked, worker_states, &spec.aggs, &store)
        } else {
            assemble_phase1_data(worker_states, &spec.layout, &spec.aggs, &store)
        };

        if frozen_dicts.has_mixed_compressed() {
            let redecoded_arena_id = u16::try_from(arenas.len())
                .map_err(|_| Phase1Error::Execution("redecoded arena index exceeds u16".into()))?;
            let mut redecoded_arena = StrArena::new();
            let mut res = TrackedReservation::new("VortexAggregateExec[redecode]".to_owned(), pool);
            redecode_mixed_compressed_phase1(
                &mut data,
                spec.aggs.len(),
                &store,
                &mut redecoded_arena,
                redecoded_arena_id,
                &mut res,
            )
            .map_err(Phase1Error::from_df)?;
            arenas.push(redecoded_arena.into_vec());
            worker_reservations.push(res);
        }

        Ok(Arc::new(Phase1Output {
            borrowed_dicts: frozen_dicts,
            worker_arenas: arenas,
            data,
            total_rows,
            phase1_reservations: Phase1ReservationPool::new(worker_reservations),
        }))
    }
}

/// Merges per-worker locked-key accumulators into [`Phase1Data::Locked`].
fn assemble_locked_data(
    locked: Arc<unordered_limit::LockedKeys>,
    worker_states: Vec<WorkerState>,
    aggs: &[AggKind],
    store: &StrStore<'_>,
) -> Phase1Data {
    let k = locked.len();
    let num_aggs = aggs.len();
    let mut merged_accs = Vec::with_capacity(k * num_aggs);
    for _ in 0..k {
        for kind in aggs {
            merged_accs.push(AccSlot::init(kind));
        }
    }
    let mut merged_seen = vec![false; k];
    for (w_idx, st) in worker_states.into_iter().enumerate() {
        if let WorkerState::Locked { mut accs, seen, .. } = st {
            let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
            for slot_idx in 0..k {
                if seen[slot_idx] {
                    merged_seen[slot_idx] = true;
                    let base = slot_idx * num_aggs;
                    for (ai, kind) in aggs.iter().enumerate() {
                        accs[base + ai].tag_arena_id(kind, w16);
                        merged_accs[base + ai].merge(kind, accs[base + ai], store);
                    }
                }
            }
        }
    }
    Phase1Data::Locked {
        locked,
        accs: merged_accs,
        seen: merged_seen,
    }
}

/// Finishes one worker's [`WorkerKeyState`] into the 16-partition accumulator array.
fn finish_into_parts<K: GroupKey>(
    state: WorkerKeyState<K>,
    worker_idx: u16,
    aggs: &[AggKind],
    parts: &mut [PartitionInput<K>; NUM_PARTITIONS],
) {
    let (flushed, scattered, distinct) = state.finish(worker_idx, aggs);
    for (p, fl_vec) in flushed.into_iter().enumerate() {
        parts[p].flushed.extend(fl_vec);
    }
    for (p, sp) in scattered.into_iter().enumerate() {
        if !sp.keys.is_empty() {
            parts[p].scattered.push(sp);
        }
    }
    for (agg_idx, d_parts) in distinct {
        for (p, chunk) in d_parts.into_iter().enumerate() {
            if !chunk.is_empty() {
                if let Some((_, existing)) = parts[p]
                    .distinct
                    .iter_mut()
                    .find(|(idx, _)| *idx == agg_idx)
                {
                    existing.push_chunk(chunk);
                } else {
                    parts[p]
                        .distinct
                        .push((agg_idx, DistinctPartitionChunks::from_chunk(chunk)));
                }
            }
        }
    }
}

/// Generic Phase 1 partition assembly helper deduplicating all fixed/string layouts.
fn assemble_parts<K: GroupKey>(
    worker_states: Vec<WorkerState>,
    aggs: &[AggKind],
    extract: impl Fn(WorkerState) -> Option<WorkerKeyState<K>>,
) -> [PartitionSlot<K>; NUM_PARTITIONS] {
    let mut parts: [PartitionInput<K>; NUM_PARTITIONS] =
        std::array::from_fn(|_| PartitionInput::default());
    for (w_idx, st) in worker_states.into_iter().enumerate() {
        if let Some(ks) = extract(st) {
            let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
            finish_into_parts(ks, w16, aggs, &mut parts);
        }
    }
    parts.map(|p| Mutex::new(Some(p)))
}

/// Collates all workers' Phase 1 states into the 16-partition [`Phase1Data`].
fn assemble_phase1_data(
    worker_states: Vec<WorkerState>,
    layout: &KeyLayout,
    aggs: &[AggKind],
    store: &StrStore<'_>,
) -> Phase1Data {
    match layout {
        KeyLayout::Empty => {
            let mut merged_accs: Vec<AccSlot> = aggs.iter().map(AccSlot::init).collect();
            let mut distinct_parts: [Vec<(usize, DistinctPartitionChunks<()>)>; NUM_PARTITIONS] =
                std::array::from_fn(|_| Vec::new());
            for (w_idx, st) in worker_states.into_iter().enumerate() {
                if let WorkerState::Empty { mut accs, distinct } = st {
                    let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
                    for (ai, kind) in aggs.iter().enumerate() {
                        accs[ai].tag_arena_id(kind, w16);
                        merged_accs[ai].merge(kind, accs[ai], store);
                    }
                    for ds in distinct {
                        let (agg_idx, d_parts) = ds.finish(w16);
                        for (p, chunk) in d_parts.into_iter().enumerate() {
                            if !chunk.is_empty() {
                                if let Some((_, existing)) = distinct_parts[p]
                                    .iter_mut()
                                    .find(|(idx, _)| *idx == agg_idx)
                                {
                                    existing.push_chunk(chunk);
                                } else {
                                    distinct_parts[p].push((
                                        agg_idx,
                                        DistinctPartitionChunks::from_chunk(chunk),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            Phase1Data::Empty {
                accs: merged_accs,
                distinct_parts: distinct_parts.map(|v| Mutex::new(Some(v))),
            }
        }
        KeyLayout::FixedU32(_) => {
            Phase1Data::FixedU32(assemble_parts(worker_states, aggs, |st| match st {
                WorkerState::FixedU32(s) => Some(s),
                _ => None,
            }))
        }
        KeyLayout::FixedU64(_) => {
            Phase1Data::FixedU64(assemble_parts(worker_states, aggs, |st| match st {
                WorkerState::FixedU64(s) => Some(s),
                _ => None,
            }))
        }
        KeyLayout::FixedU128(_) => {
            Phase1Data::FixedU128(assemble_parts(worker_states, aggs, |st| match st {
                WorkerState::FixedU128(s) => Some(s),
                _ => None,
            }))
        }
        KeyLayout::GermanStr(_) | KeyLayout::RowBytes(_) => {
            Phase1Data::GermanStr(assemble_parts(worker_states, aggs, |st| match st {
                WorkerState::GermanStr(s) => Some(s),
                _ => None,
            }))
        }
        KeyLayout::FixedPlusStr(_) => {
            let mut main_parts: [PartitionInput<(u128, german_str::HashedGermanStr)>;
                NUM_PARTITIONS] = std::array::from_fn(|_| PartitionInput::default());
            let mut empty_parts: [PartitionInput<u128>; NUM_PARTITIONS] =
                std::array::from_fn(|_| PartitionInput::default());
            for (w_idx, st) in worker_states.into_iter().enumerate() {
                if let WorkerState::FixedPlusStr { main, empty_str } = st {
                    let w16 = u16::try_from(w_idx).expect("worker_idx fits in u16");
                    finish_into_parts(main, w16, aggs, &mut main_parts);
                    if let Some(es) = empty_str {
                        finish_into_parts(*es, w16, aggs, &mut empty_parts);
                    }
                }
            }
            Phase1Data::FixedPlusStr {
                main: main_parts.map(|p| Mutex::new(Some(p))),
                empty_str: Box::new(empty_parts.map(|p| Mutex::new(Some(p)))),
            }
        }
    }
}

/// Reconciles mixed compressed `OnPair` dictionaries in [`Phase1Data`] by
/// decoding any compressed [`GermanStr`] keys or distinct values into canonical
/// UTF-8 inside `redecoded_arena` and re-routing moved rows to their true UTF-8
/// radix partition `0..16`.
///
/// Only invoked when Phase 1 observed multiple distinct `OnPair` dictionaries
/// (or a mix of `OnPair` and decoded/arena strings).
fn redecode_mixed_compressed_phase1(
    data: &mut Phase1Data,
    num_aggs: usize,
    store: &StrStore<'_>,
    redecoded_arena: &mut StrArena,
    arena_id: u16,
    tracked: &mut TrackedReservation,
) -> DataFusionResult<()> {
    let mut decoder = StrOutputDecoder::new(store.num_dicts());
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    match data {
        Phase1Data::Empty { distinct_parts, .. } => {
            redecode_global_distinct(
                distinct_parts,
                store,
                &mut decoder,
                redecoded_arena,
                arena_id,
                &hasher,
                tracked,
            )?;
        }
        Phase1Data::FixedU32(slots) => {
            redecode_partition_slots(
                slots,
                num_aggs,
                store,
                &mut decoder,
                redecoded_arena,
                arena_id,
                &hasher,
                tracked,
            )?;
        }
        Phase1Data::FixedU64(slots) => {
            redecode_partition_slots(
                slots,
                num_aggs,
                store,
                &mut decoder,
                redecoded_arena,
                arena_id,
                &hasher,
                tracked,
            )?;
        }
        Phase1Data::FixedU128(slots) => {
            redecode_partition_slots(
                slots,
                num_aggs,
                store,
                &mut decoder,
                redecoded_arena,
                arena_id,
                &hasher,
                tracked,
            )?;
        }
        Phase1Data::GermanStr(slots) => {
            redecode_partition_slots(
                slots,
                num_aggs,
                store,
                &mut decoder,
                redecoded_arena,
                arena_id,
                &hasher,
                tracked,
            )?;
        }
        Phase1Data::FixedPlusStr { main, .. } => {
            redecode_partition_slots(
                main,
                num_aggs,
                store,
                &mut decoder,
                redecoded_arena,
                arena_id,
                &hasher,
                tracked,
            )?;
        }
        Phase1Data::Locked { .. } => {}
    }
    Ok(())
}

/// Decodes and re-routes global `COUNT(DISTINCT str)` partitions when mixed
/// compressed `OnPair` dictionaries were observed, charging growth incrementally
/// against `tracked`.
fn redecode_global_distinct<'a>(
    slots: &mut [phase1::GlobalDistinctSlot; NUM_PARTITIONS],
    store: &StrStore<'a>,
    decoder: &mut StrOutputDecoder<'a>,
    arena: &mut StrArena,
    arena_id: u16,
    hasher: &LocalByteHasher,
    tracked: &mut TrackedReservation,
) -> DataFusionResult<()> {
    let mut moved: [Vec<(usize, DistinctChunkAny<()>)>; NUM_PARTITIONS] =
        std::array::from_fn(|_| Vec::new());
    let mut moved_bytes = 0usize;
    for (p, slot) in slots.iter_mut().enumerate() {
        let guard = slot.get_mut().map_err(|_| {
            DataFusionError::Execution("global distinct slot lock poisoned".to_owned())
        })?;
        let Some(entries) = guard.as_mut() else {
            continue;
        };
        for (agg_idx, dchunks) in entries.iter_mut() {
            if let DistinctPartitionChunks::Str(chunks) = dchunks {
                let mut by_part: [Vec<((), german_str::HashedGermanStr)>; NUM_PARTITIONS] =
                    std::array::from_fn(|_| Vec::new());
                for chunk in chunks.iter_mut() {
                    if !chunk.iter().any(|((), v)| v.str.is_compressed_ref()) {
                        continue;
                    }
                    let mut kept = Vec::with_capacity(chunk.len());
                    for &((), v) in chunk.iter() {
                        let (new_v, changed) =
                            redecode_hashed_german_str(v, store, decoder, arena, arena_id, hasher)?;
                        if changed {
                            let new_p = usize::try_from(new_v.hash & ((NUM_PARTITIONS - 1) as u64))
                                .expect("partition index fits in usize");
                            if new_p == p {
                                kept.push(((), new_v));
                            } else {
                                by_part[new_p].push(((), new_v));
                            }
                        } else {
                            kept.push(((), v));
                        }
                    }
                    *chunk = kept;
                    tracked.sync(arena.allocated_bytes().saturating_add(moved_bytes))?;
                }
                for (dst_p, vec) in by_part.into_iter().enumerate() {
                    if !vec.is_empty() {
                        moved_bytes = moved_bytes.saturating_add(
                            vec.capacity() * size_of::<((), german_str::HashedGermanStr)>(),
                        );
                        moved[dst_p].push((*agg_idx, DistinctChunkAny::Str(vec)));
                    }
                }
                tracked.sync(arena.allocated_bytes().saturating_add(moved_bytes))?;
            }
        }
    }
    for (dst_p, items) in moved.into_iter().enumerate() {
        if items.is_empty() {
            continue;
        }
        let guard = slots[dst_p].get_mut().map_err(|_| {
            DataFusionError::Execution("global distinct slot lock poisoned".to_owned())
        })?;
        let entries = guard.get_or_insert_with(Vec::new);
        for (agg_idx, chunk) in items {
            if let Some((_, existing)) = entries.iter_mut().find(|(idx, _)| *idx == agg_idx) {
                existing.push_chunk(chunk);
            } else {
                entries.push((agg_idx, DistinctPartitionChunks::from_chunk(chunk)));
            }
        }
    }
    tracked.sync_exact(arena.allocated_bytes().saturating_add(moved_bytes))
}

/// Decodes and re-routes grouped Phase 1 partitions (flushed, scattered, and
/// distinct chunks) when mixed compressed `OnPair` dictionaries were observed,
/// charging growth incrementally against `tracked`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal mixed-dict reconciliation helper over generic partition slots"
)]
fn redecode_partition_slots<'a, K: GroupKey>(
    slots: &mut [PartitionSlot<K>; NUM_PARTITIONS],
    num_aggs: usize,
    store: &StrStore<'a>,
    decoder: &mut StrOutputDecoder<'a>,
    arena: &mut StrArena,
    arena_id: u16,
    hasher: &LocalByteHasher,
    tracked: &mut TrackedReservation,
) -> DataFusionResult<()> {
    let mut moved_flushed: [Vec<phase1::FlushedPart<K>>; NUM_PARTITIONS] =
        std::array::from_fn(|_| Vec::new());
    let mut moved_scattered: [Vec<phase1::PartitionScatter<K>>; NUM_PARTITIONS] =
        std::array::from_fn(|_| Vec::new());
    let mut moved_distinct: [Vec<(usize, DistinctChunkAny<K>)>; NUM_PARTITIONS] =
        std::array::from_fn(|_| Vec::new());
    let mut moved_bytes = 0usize;

    for (p, slot) in slots.iter_mut().enumerate() {
        let guard = slot
            .get_mut()
            .map_err(|_| DataFusionError::Execution("partition slot lock poisoned".to_owned()))?;
        let Some(input) = guard.as_mut() else {
            continue;
        };

        // 1. Flushed L2 chunks.
        for chunk in &mut input.flushed {
            let mut by_part: [phase1::FlushedPart<K>; NUM_PARTITIONS] =
                std::array::from_fn(|_| phase1::FlushedPart {
                    keys: Vec::new(),
                    accs: Vec::new(),
                });
            let mut any_moved = false;
            let mut kept_keys = Vec::new();
            let mut kept_accs = Vec::new();
            for i in 0..chunk.keys.len() {
                let k = chunk.keys[i];
                let (new_k, new_h, changed) =
                    k.redecode_compressed(store, decoder, arena, arena_id, hasher)?;
                let dst_p = if changed {
                    usize::try_from(new_h & ((NUM_PARTITIONS - 1) as u64))
                        .expect("partition index fits in usize")
                } else {
                    p
                };
                if dst_p != p {
                    if !any_moved {
                        kept_keys.extend_from_slice(&chunk.keys[..i]);
                        if num_aggs > 0 {
                            kept_accs.extend_from_slice(&chunk.accs[..i * num_aggs]);
                        }
                        any_moved = true;
                    }
                    by_part[dst_p].keys.push(new_k);
                    if num_aggs > 0 {
                        let base = i * num_aggs;
                        by_part[dst_p]
                            .accs
                            .extend_from_slice(&chunk.accs[base..base + num_aggs]);
                    }
                } else if any_moved {
                    kept_keys.push(new_k);
                    if num_aggs > 0 {
                        let base = i * num_aggs;
                        kept_accs.extend_from_slice(&chunk.accs[base..base + num_aggs]);
                    }
                } else if changed {
                    chunk.keys[i] = new_k;
                }
            }
            if any_moved {
                chunk.keys = kept_keys;
                chunk.accs = kept_accs;
                for (dst_p, fp) in by_part.into_iter().enumerate() {
                    if !fp.keys.is_empty() {
                        moved_bytes = moved_bytes.saturating_add(fp.allocated_bytes());
                        moved_flushed[dst_p].push(fp);
                    }
                }
            }
            tracked.sync(arena.allocated_bytes().saturating_add(moved_bytes))?;
        }

        // 2. Scattered chunks.
        for sp in &mut input.scattered {
            let mut by_part: [phase1::PartitionScatter<K>; NUM_PARTITIONS] =
                std::array::from_fn(|_| phase1::PartitionScatter {
                    keys: Vec::new(),
                    run_lens: Vec::new(),
                    cols: sp
                        .cols
                        .iter()
                        .map(agg_state::TypedScatterCol::new_empty_like)
                        .collect(),
                });
            let mut any_moved = false;
            let mut kept_keys = Vec::new();
            let mut kept_run_lens = Vec::new();
            let mut kept_cols: Vec<agg_state::TypedScatterCol> = Vec::new();
            let has_rle = !sp.run_lens.is_empty();
            for i in 0..sp.keys.len() {
                let k = sp.keys[i];
                let (new_k, new_h, changed) =
                    k.redecode_compressed(store, decoder, arena, arena_id, hasher)?;
                let dst_p = if changed {
                    usize::try_from(new_h & ((NUM_PARTITIONS - 1) as u64))
                        .expect("partition index fits in usize")
                } else {
                    p
                };
                if dst_p != p {
                    if !any_moved {
                        kept_keys.extend_from_slice(&sp.keys[..i]);
                        if has_rle {
                            kept_run_lens.extend_from_slice(&sp.run_lens[..i]);
                        }
                        kept_cols = sp
                            .cols
                            .iter()
                            .map(agg_state::TypedScatterCol::new_empty_like)
                            .collect();
                        for r in 0..i {
                            for (ci, col) in kept_cols.iter_mut().enumerate() {
                                col.push_row_from(&sp.cols[ci], r);
                            }
                        }
                        any_moved = true;
                    }
                    by_part[dst_p].keys.push(new_k);
                    if has_rle {
                        by_part[dst_p].run_lens.push(sp.run_lens[i]);
                    }
                    for (ci, col) in by_part[dst_p].cols.iter_mut().enumerate() {
                        col.push_row_from(&sp.cols[ci], i);
                    }
                } else if any_moved {
                    kept_keys.push(new_k);
                    if has_rle {
                        kept_run_lens.push(sp.run_lens[i]);
                    }
                    for (ci, col) in kept_cols.iter_mut().enumerate() {
                        col.push_row_from(&sp.cols[ci], i);
                    }
                } else if changed {
                    sp.keys[i] = new_k;
                }
            }
            if any_moved {
                sp.keys = kept_keys;
                sp.run_lens = kept_run_lens;
                sp.cols = kept_cols;
                for (dst_p, msp) in by_part.into_iter().enumerate() {
                    if !msp.keys.is_empty() {
                        moved_bytes = moved_bytes.saturating_add(msp.allocated_bytes());
                        moved_scattered[dst_p].push(msp);
                    }
                }
            }
            tracked.sync(arena.allocated_bytes().saturating_add(moved_bytes))?;
        }

        // 3. Grouped COUNT(DISTINCT) chunks.
        for (agg_idx, dchunks) in &mut input.distinct {
            match dchunks {
                DistinctPartitionChunks::I32(chunks) => {
                    let mut by_part: [Vec<(K, i32)>; NUM_PARTITIONS] =
                        std::array::from_fn(|_| Vec::new());
                    for chunk in chunks.iter_mut() {
                        let mut kept = Vec::with_capacity(chunk.len());
                        let mut any_moved = false;
                        for &(k, v) in chunk.iter() {
                            let (new_k, new_h, changed) =
                                k.redecode_compressed(store, decoder, arena, arena_id, hasher)?;
                            let dst_p = if changed {
                                usize::try_from(new_h & ((NUM_PARTITIONS - 1) as u64))
                                    .expect("partition index fits in usize")
                            } else {
                                p
                            };
                            if dst_p == p {
                                kept.push((new_k, v));
                            } else {
                                any_moved = true;
                                by_part[dst_p].push((new_k, v));
                            }
                        }
                        if any_moved || kept.len() == chunk.len() {
                            *chunk = kept;
                        }
                    }
                    for (dst_p, vec) in by_part.into_iter().enumerate() {
                        if !vec.is_empty() {
                            moved_bytes =
                                moved_bytes.saturating_add(vec.capacity() * size_of::<(K, i32)>());
                            moved_distinct[dst_p].push((*agg_idx, DistinctChunkAny::I32(vec)));
                        }
                    }
                    tracked.sync(arena.allocated_bytes().saturating_add(moved_bytes))?;
                }
                DistinctPartitionChunks::I64(chunks) => {
                    let mut by_part: [Vec<(K, i64)>; NUM_PARTITIONS] =
                        std::array::from_fn(|_| Vec::new());
                    for chunk in chunks.iter_mut() {
                        let mut kept = Vec::with_capacity(chunk.len());
                        for &(k, v) in chunk.iter() {
                            let (new_k, new_h, changed) =
                                k.redecode_compressed(store, decoder, arena, arena_id, hasher)?;
                            let dst_p = if changed {
                                usize::try_from(new_h & ((NUM_PARTITIONS - 1) as u64))
                                    .expect("partition index fits in usize")
                            } else {
                                p
                            };
                            if dst_p == p {
                                kept.push((new_k, v));
                            } else {
                                by_part[dst_p].push((new_k, v));
                            }
                        }
                        *chunk = kept;
                    }
                    for (dst_p, vec) in by_part.into_iter().enumerate() {
                        if !vec.is_empty() {
                            moved_bytes =
                                moved_bytes.saturating_add(vec.capacity() * size_of::<(K, i64)>());
                            moved_distinct[dst_p].push((*agg_idx, DistinctChunkAny::I64(vec)));
                        }
                    }
                    tracked.sync(arena.allocated_bytes().saturating_add(moved_bytes))?;
                }
                DistinctPartitionChunks::Str(chunks) => {
                    let mut by_part: [Vec<(K, german_str::HashedGermanStr)>; NUM_PARTITIONS] =
                        std::array::from_fn(|_| Vec::new());
                    for chunk in chunks.iter_mut() {
                        let mut kept = Vec::with_capacity(chunk.len());
                        for &(k, v) in chunk.iter() {
                            let (new_k, new_h, k_changed) =
                                k.redecode_compressed(store, decoder, arena, arena_id, hasher)?;
                            let (new_v, _) = redecode_hashed_german_str(
                                v, store, decoder, arena, arena_id, hasher,
                            )?;
                            let dst_p = if k_changed {
                                usize::try_from(new_h & ((NUM_PARTITIONS - 1) as u64))
                                    .expect("partition index fits in usize")
                            } else {
                                p
                            };
                            if dst_p == p {
                                kept.push((new_k, new_v));
                            } else {
                                by_part[dst_p].push((new_k, new_v));
                            }
                        }
                        *chunk = kept;
                    }
                    for (dst_p, vec) in by_part.into_iter().enumerate() {
                        if !vec.is_empty() {
                            moved_bytes = moved_bytes.saturating_add(
                                vec.capacity() * size_of::<(K, german_str::HashedGermanStr)>(),
                            );
                            moved_distinct[dst_p].push((*agg_idx, DistinctChunkAny::Str(vec)));
                        }
                    }
                    tracked.sync(arena.allocated_bytes().saturating_add(moved_bytes))?;
                }
            }
        }
    }

    for dst_p in 0..NUM_PARTITIONS {
        if moved_flushed[dst_p].is_empty()
            && moved_scattered[dst_p].is_empty()
            && moved_distinct[dst_p].is_empty()
        {
            continue;
        }
        let guard = slots[dst_p]
            .get_mut()
            .map_err(|_| DataFusionError::Execution("partition slot lock poisoned".to_owned()))?;
        let input = guard.get_or_insert_with(PartitionInput::default);
        input
            .flushed
            .extend(std::mem::take(&mut moved_flushed[dst_p]));
        input
            .scattered
            .extend(std::mem::take(&mut moved_scattered[dst_p]));
        for (agg_idx, chunk) in std::mem::take(&mut moved_distinct[dst_p]) {
            if let Some((_, existing)) = input.distinct.iter_mut().find(|(idx, _)| *idx == agg_idx)
            {
                existing.push_chunk(chunk);
            } else {
                input
                    .distinct
                    .push((agg_idx, DistinctPartitionChunks::from_chunk(chunk)));
            }
        }
    }
    tracked.sync_exact(arena.allocated_bytes().saturating_add(moved_bytes))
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
            phase1: Arc::new(OnceCell::new()),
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
        if partition >= self.spec.output_partitions {
            return Err(DataFusionError::Execution(format!(
                "VortexAggregateExec partition {partition} out of range ({})",
                self.spec.output_partitions
            )));
        }

        let phase1_cell = Arc::clone(&self.phase1);
        let spec = Arc::clone(&self.spec);
        let baseline = BaselineMetrics::new(&self.metrics, partition);

        let stream = futures_util::stream::once(async move {
            let phase1 = phase1_cell
                .get_or_init(|| Self::run_phase1(Arc::clone(&spec), Arc::clone(&context)))
                .await
                .clone()
                .map_err(Phase1Error::into_df)?;

            let timer = baseline.elapsed_compute().timer();
            let batches = run_phase2_for_output_partition(Phase2RunRequest {
                out_part: partition,
                num_out_parts: spec.output_partitions,
                phase1: &phase1,
                layout: &spec.layout,
                aggs: &spec.aggs,
                scatter_spec: &spec.scatter_spec,
                mode: spec.output_mode,
                top_k: spec.top_k.as_ref(),
                output_schema: &spec.output_schema,
                memory_pool: context.memory_pool(),
            })?;
            let total_rows: usize = batches
                .iter()
                .map(arrow::record_batch::RecordBatch::num_rows)
                .sum();
            baseline.output_rows().add(total_rows);
            timer.done();
            Ok::<Vec<arrow::record_batch::RecordBatch>, DataFusionError>(batches)
        })
        .flat_map(|res| match res {
            Ok(batches) => futures_util::stream::iter(batches.into_iter().map(Ok)).boxed(),
            Err(err) => futures_util::stream::once(async move { Err(err) }).boxed(),
        });

        Ok(Box::pin(RecordBatchStreamAdapter::new(
            Arc::clone(&self.spec.output_schema),
            stream,
        )))
    }
}
