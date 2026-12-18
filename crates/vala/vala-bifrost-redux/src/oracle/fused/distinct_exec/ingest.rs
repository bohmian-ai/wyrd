//! Prepared-lane ingestion into Phase-1 [`T1`] and [`BlockStore`] for fused
//! `COUNT(DISTINCT)` with ordinary aggregate riders.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{ArrayRef, RecordBatch};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryLimit, MemoryPool};
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::DType;
use vortex::session::VortexSession;

use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::distinct::{
    DistinctArg, RiderInput, emit_distinct_pairs, emit_distinct_pairs_prechecked,
    validate_distinct_emit_layout,
};
use crate::oracle::engine::key::FingerprintKeys;
use crate::oracle::engine::t1::{T1, T1_PHASE_MIN_BYTES, T1PhasePlan, T1Plan, T1State, T1Writer};
use crate::oracle::engine::t1_batch::UNLIFTED;
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::memory::{RegionDepot, TrackedReservation};
use crate::oracle::vortex_engine::vector::peel_chunked_and_slice;
use crate::oracle::vortex_scan::prepared_lanes::dict::{
    PreparedDictLane, open_prepared_dict_lane_and_part,
};
use crate::oracle::vortex_scan::prepared_lanes::{
    PreparedLaneStorage, PreparedPrimitiveAny, TILE_ROWS, df_vortex_err,
};

use super::extract::{
    DictGroupPairTile, ExtractCtx, ResolvedNumSlice, ResolvedTileCol, ResolvedTileCols,
    ResolvedValidity, TileColView, TileViews, extract_resolved_distinct_arg,
    extract_resolved_group_value, extract_resolved_rider_value, fold_resolved_rider_in_place,
    read_int_slice_word, resolved_col_rows_equal,
};
use super::plan::{
    DistinctEngineLayout, GroupRiderTable, TextPart, WorkerTextRegistry, distinct_dict_options,
};
use super::spec::DistinctValKind;

mod grouped_int;

use grouped_int::try_ingest_grouped_int_distinct_tile;

/// Completed worker ingest state handed off to the bounded `OwnerFold` merge.
pub(crate) struct WorkerIngestResult {
    /// Zero-based index of the worker that produced this result (matches
    /// `WorkerTextRegistry` upper `part_id` bits).
    pub(crate) worker_idx: usize,
    /// Bounded partition block store populated by `T1::finish`.
    pub(crate) block_store: BlockStore,
    /// Optional separated group-local ordinary rider accumulator table.
    pub(crate) group_riders: Option<GroupRiderTable>,
    /// Radix partition fanout exponent used by `T1` and `block_store`.
    pub(crate) pbits: u8,
    /// Worker-local text parts indexed by `CodeRepresentative::part`.
    pub(crate) text_parts: Vec<TextPart>,
    /// Reservation covering retained non-dict raw text arenas.
    pub(crate) text_res: FusedReservation,
    /// Distinct `(fp128 -> CodeRepresentative)` map built ONLY for `Partial`
    /// mode with `Bytes` distinct columns.
    pub(crate) partial_arg_reps: HashMap<[u64; 2], u64>,
    /// Total input rows read before validity/distinct filtering.
    pub(crate) input_rows: usize,
    /// Total qualifying rows fed through `emit_distinct_pairs`.
    pub(crate) qualifying_rows: usize,
    /// Duplicate pairs absorbed locally by `T1`.
    pub(crate) local_duplicate_hits: usize,
    /// Pairs emitted by `emit_distinct_pairs`.
    pub(crate) emitted_pairs: usize,
    /// Rider contributions (1 per qualifying row * non-rep riders).
    pub(crate) rider_contributions: usize,
    /// Prepared 1,024-row tiles decoded.
    pub(crate) prepared_tiles_consumed: usize,
    /// Dictionary entry hashes computed during ingest.
    pub(crate) hashes_computed: usize,
    /// Fallback Arrow spans materialized.
    pub(crate) generic_decode_spans: usize,
    /// Rows evaluated via fallback string hashing.
    pub(crate) full_string_fallback_rows: usize,
    /// Composite grouped rows ingested (`group_cols.len() == 2`).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) composite_rows: usize,
    /// Composite dictionary rows ingested without Arrow fallback.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) composite_dictionary_rows: usize,
    /// Composite dictionary rows backed by front-coded values.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) composite_front_coded_rows: usize,
    /// Forced composite hash override hits.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) forced_composite_hash_hits: usize,
}

impl WorkerIngestResult {
    /// Returns the bytes copied into this worker's raw text arenas for
    /// non-dictionary strings (`0` when every string column stayed on a
    /// dictionary or fingerprint path).
    #[must_use]
    pub(crate) fn arena_copied_bytes(&self) -> usize {
        self.text_parts
            .iter()
            .map(|part| match part {
                TextPart::RawBytes { data, .. } => data.len(),
                _ => 0,
            })
            .sum()
    }
}

/// Prepared column view for one Vortex leaf span (`<= leaf_len` rows).
enum SpanCol {
    /// Native prepared primitive lane (zero per-tile alloc).
    Primitive(PreparedPrimitiveAny),
    /// Native prepared dictionary lane with 128-bit fingerprint binding.
    Dict {
        lane: PreparedDictLane,
        part_id: u32,
        is_group_key: bool,
        is_front_coded: bool,
    },
    /// Arrow fallback array for floats, booleans, decimal128, or non-dict strings.
    Arrow(ArrayRef),
}

/// Mutable scratch and sink bundle passed into [`ingest_tile_rows`]
/// so borrow checking stays disjoint from `col_storages`.
struct TileIngestSink<'a> {
    layout: &'a DistinctEngineLayout,
    group_v_pos: &'a [usize],
    rider_v_pos: &'a [Option<usize>],
    distinct_v_pos: &'a [usize],
    block_store: &'a mut BlockStore,
    group_riders: &'a mut Option<GroupRiderTable>,
    text_reg: &'a mut WorkerTextRegistry,
    text_res: &'a mut FusedReservation,
    partial_arg_reps: &'a mut HashMap<[u64; 2], u64>,
    scratch_pair: &'a mut [u64],
    scratch_group: &'a mut [u64],
    scratch_rider_words: &'a mut [u64],
    scratch_valid_words: &'a mut [u64],
    scratch_args: &'a mut [[u64; 2]],
    scratch_arg_meta: &'a mut [(usize, bool)],
    scratch_wide_args: &'a mut Vec<DistinctArg<'static>>,
    scratch_wide_views: &'a mut Vec<TileColView<'static>>,
    carried_pair: &'a mut [u64; 16],
    carried_key: &'a mut Option<(u64, u64, u64)>,
    pub(super) input_rows: &'a mut usize,
    pub(super) qualifying_rows: &'a mut usize,
    pub(super) emitted_pairs: &'a mut usize,
    pub(super) rider_contributions: &'a mut usize,
    pub(super) full_string_fallback_rows: &'a mut usize,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) forced_composite_hash: Option<u64>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) forced_composite_hash_hits: &'a mut usize,
    #[cfg(any(test, feature = "test-support"))]
    dict_pair_rows: &'a mut usize,
}

/// Builds a [`TileIngestSink`] over disjoint field borrows of the worker `$w`.
macro_rules! tile_ingest_sink {
    ($w:ident) => {
        TileIngestSink {
            layout: &$w.layout,
            group_v_pos: &$w.group_v_pos,
            rider_v_pos: &$w.rider_v_pos,
            distinct_v_pos: &$w.distinct_v_pos,
            block_store: &mut $w.block_store,
            group_riders: &mut $w.group_riders,
            text_reg: &mut $w.text_reg,
            text_res: &mut $w.text_res,
            partial_arg_reps: &mut $w.partial_arg_reps,
            scratch_pair: &mut $w.scratch_pair,
            scratch_group: &mut $w.scratch_group,
            scratch_rider_words: &mut $w.scratch_rider_words,
            scratch_valid_words: &mut $w.scratch_valid_words,
            scratch_args: &mut $w.scratch_args,
            scratch_arg_meta: &mut $w.scratch_arg_meta,
            scratch_wide_args: &mut $w.scratch_wide_args,
            scratch_wide_views: &mut $w.scratch_wide_views,
            carried_pair: &mut $w.carried_pair,
            carried_key: &mut $w.carried_key,
            input_rows: &mut $w.input_rows,
            qualifying_rows: &mut $w.qualifying_rows,
            emitted_pairs: &mut $w.emitted_pairs,
            rider_contributions: &mut $w.rider_contributions,
            full_string_fallback_rows: &mut $w.full_string_fallback_rows,
            #[cfg(any(test, feature = "test-support"))]
            forced_composite_hash: $w.forced_composite_hash,
            #[cfg(any(test, feature = "test-support"))]
            forced_composite_hash_hits: &mut $w.forced_composite_hash_hits,
            #[cfg(any(test, feature = "test-support"))]
            dict_pair_rows: &mut $w.dict_pair_rows,
        }
    };
}

macro_rules! sink_extract_ctx {
    ($sink:expr, $partial:expr, $riders:expr) => {
        sink_extract_ctx!(
            $sink,
            $partial,
            $riders,
            $sink.scratch_group,
            $sink.scratch_rider_words,
            $sink.scratch_valid_words
        )
    };
    ($sink:expr, $partial:expr, $riders:expr, $sg:expr, $sr:expr, $sv:expr) => {
        ExtractCtx {
            fp_keys: $sink.layout.fp_keys,
            record_partial_rep: $partial,
            text_reg: $sink.text_reg,
            text_res: $sink.text_res,
            partial_arg_reps: $sink.partial_arg_reps,
            scratch_group: $sg,
            scratch_rider_words: $sr,
            scratch_valid_words: $sv,
            riders: $riders,
            fallback_rows: $sink.full_string_fallback_rows,
            #[cfg(any(test, feature = "test-support"))]
            forced_composite_hash: $sink.forced_composite_hash,
            #[cfg(any(test, feature = "test-support"))]
            forced_composite_hash_hits: $sink.forced_composite_hash_hits,
        }
    };
}

/// Plans the common grant-aware [`T1PhasePlan`] for all workers within `pool`
/// via [`T1Plan::plan_phase`], fitted with [`T1PhasePlan::fit_open_bytes`] to
/// the smallest opening a worker backs off to ([`T1_PHASE_MIN_BYTES`]), so
/// the published partition bits keep multi-record blocks for every worker
/// contributing to a combined `BlockStore`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` headroom cannot
/// satisfy [`T1_PHASE_MIN_BYTES`] per worker.
pub(crate) fn plan_t1_budget(
    layout: &DistinctEngineLayout,
    est_groups: u64,
    est_rows: u64,
    worker_count: usize,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<T1PhasePlan> {
    let workers = worker_count.max(1);
    let per_worker_grant = match pool.memory_limit() {
        MemoryLimit::Finite(limit) => limit.saturating_sub(pool.reserved()) / workers,
        MemoryLimit::Infinite | MemoryLimit::Unknown => usize::MAX,
    };
    let mut phase_plan = T1Plan::plan_phase(
        &layout.fold.record,
        est_rows,
        est_groups.max(16),
        u16::try_from(workers).unwrap_or(u16::MAX),
        per_worker_grant,
        DistinctEngineLayout::machine_facts(),
    )?;
    phase_plan.fit_backoff_floor(&layout.fold.record, T1_PHASE_MIN_BYTES);
    Ok(phase_plan)
}

/// Per-worker ingest engine driving prepared lanes into `T1` + `BlockStore`.
pub(crate) struct EngineIngestWorker {
    layout: Arc<DistinctEngineLayout>,
    worker_idx: usize,
    pool: Arc<dyn MemoryPool>,
    cancel: CancellationToken,
    needed_cols: Vec<usize>,
    group_v_pos: Vec<usize>,
    rider_v_pos: Vec<Option<usize>>,
    distinct_v_pos: Vec<usize>,
    col_storages: Vec<PreparedLaneStorage>,
    t1_storage: super::plan::T1StorageBuf,
    t1_res: TrackedReservation,
    t1_state: Option<T1State>,
    pbits: u8,
    block_store: BlockStore,
    group_riders: Option<GroupRiderTable>,
    text_reg: WorkerTextRegistry,
    text_res: FusedReservation,
    /// Charge for primitive and Arrow fallback columns of the current
    /// sub-span, admitted before materialization and released after ingest.
    span_fallback_res: FusedReservation,
    partial_arg_reps: HashMap<[u64; 2], u64>,
    scratch_pair: Vec<u64>,
    scratch_group: Vec<u64>,
    scratch_rider_words: Vec<u64>,
    scratch_valid_words: Vec<u64>,
    scratch_args: Vec<[u64; 2]>,
    scratch_arg_meta: Vec<(usize, bool)>,
    scratch_wide_args: Vec<DistinctArg<'static>>,
    scratch_wide_views: Vec<TileColView<'static>>,
    /// Charge for the per-worker scratch buffers above, admitted before
    /// they allocate.
    _scratch_res: FusedReservation,
    carried_pair: [u64; 16],
    carried_key: Option<(u64, u64, u64)>,
    input_rows: usize,
    qualifying_rows: usize,
    emitted_pairs: usize,
    rider_contributions: usize,
    pub(crate) prepared_tiles_consumed: usize,
    pub(crate) hashes_computed: usize,
    pub(crate) generic_decode_spans: usize,
    pub(crate) full_string_fallback_rows: usize,
    #[cfg(any(test, feature = "test-support"))]
    forced_composite_hash: Option<u64>,
    #[cfg(any(test, feature = "test-support"))]
    composite_rows: usize,
    #[cfg(any(test, feature = "test-support"))]
    composite_dictionary_rows: usize,
    #[cfg(any(test, feature = "test-support"))]
    composite_front_coded_rows: usize,
    #[cfg(any(test, feature = "test-support"))]
    forced_composite_hash_hits: usize,
    /// Rows ingested through [`DictGroupPairTile`] instead of generic extraction.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) dict_pair_rows: usize,
}

impl EngineIngestWorker {
    /// Opens a fresh worker backed by `T1` and `BlockStore` reservations on `pool`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `pool` refuses `T1` admission or `BlockStore`
    /// setup fails.
    #[cfg(test)]
    pub(crate) fn try_new(
        layout: Arc<DistinctEngineLayout>,
        worker_idx: usize,
        est_groups: u64,
        est_rows: u64,
        worker_count: usize,
        pool: &Arc<dyn MemoryPool>,
        cancel: CancellationToken,
    ) -> DataFusionResult<Self> {
        let phase = plan_t1_budget(&layout, est_groups, est_rows, worker_count, pool)?;
        Self::try_new_with_budget(
            layout,
            worker_idx,
            est_groups,
            worker_count,
            phase,
            pool,
            cancel,
        )
    }

    /// Opens one worker's `T1` storage under the common `phase` plan.
    ///
    /// The first candidate is the phase's worker storage; a refused charge
    /// halves the candidate, and every candidate, initial or reduced, passes
    /// through [`T1PhasePlan::admit_open_bytes`], so the worker never opens
    /// below [`T1PhasePlan::min_open_bytes`] and keeps the pinned partition
    /// routing with multi-record blocks.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool refuses
    /// the phase's minimum opening or no opening gives multi-record blocks,
    /// and propagates depot allocation and `T1` open errors.
    fn open_worker_t1(
        layout: &DistinctEngineLayout,
        worker_idx: usize,
        phase: T1PhasePlan,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<(super::plan::T1StorageBuf, TrackedReservation, T1State)> {
        let desc = &layout.fold.record;
        let floor = phase.min_open_bytes;
        let admit = |bytes: usize| {
            phase.admit_open_bytes(desc, bytes.max(floor)).ok_or_else(|| {
                DataFusionError::ResourcesExhausted(format!(
                    "no distinct T1 opening of {floor}..={} B gives multi-record partition blocks",
                    phase.worker_storage_bytes
                ))
            })
        };
        let mut t1_bytes = admit(phase.worker_storage_bytes)?;
        let mut t1_res = TrackedReservation::new(format!("DistinctT1[{worker_idx}]"), pool);
        let region = RegionDepot::governing(pool);
        let mut buf = loop {
            let words = t1_bytes / 8;
            let max_bytes = RegionDepot::region_bytes(t1_bytes);
            match t1_res.sync_exact(max_bytes) {
                Ok(()) => {
                    break region.try_take_initialized_u64_bounded(words, max_bytes)?;
                }
                Err(DataFusionError::ResourcesExhausted(_)) if t1_bytes > floor => {
                    t1_bytes = admit(t1_bytes / 2)?;
                }
                Err(err) => return Err(err),
            }
        };
        buf.truncate(t1_bytes / 8);
        let mut t1_storage = super::plan::T1StorageBuf(buf, region);
        #[cfg(test)]
        let t1 = crate::oracle::fused::test_support::run_in_worker_setup_scope(|| {
            T1::try_open(&mut t1_storage.0, desc, phase.t1_plan)
        })?;
        #[cfg(not(test))]
        let t1 = T1::try_open(&mut t1_storage.0, desc, phase.t1_plan)?;
        let t1_state = t1.suspend();
        Ok((t1_storage, t1_res, t1_state))
    }

    /// Opens a fresh worker with a pre-planned common `(pbits, t1_bytes)` so
    /// every worker in a multi-worker execution shares compatible partitioning.
    /// Each needed column's prepared lane storage charges `pool` for its
    /// buffers on first decode and releases them when the worker drops.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `pool` refuses `T1` admission or `BlockStore`
    /// setup fails.
    pub(crate) fn try_new_with_budget(
        layout: Arc<DistinctEngineLayout>,
        worker_idx: usize,
        est_groups: u64,
        worker_count: usize,
        t1_budget: T1PhasePlan,
        pool: &Arc<dyn MemoryPool>,
        cancel: CancellationToken,
    ) -> DataFusionResult<Self> {
        let pbits = t1_budget.common_pbits;
        let num_parts = 1_usize << pbits;
        let bs_tracked = TrackedReservation::new(format!("DistinctBlockStore[{worker_idx}]"), pool);
        let block_store = BlockStore::new(num_parts, layout.fold.record.words(), bs_tracked)?;
        let (t1_storage, t1_res, t1_state) =
            Self::open_worker_t1(&layout, worker_idx, t1_budget, pool)?;
        let est_rows = layout
            .est_rows
            .unwrap_or_else(|| est_groups.saturating_mul(4));
        let group_riders = GroupRiderTable::try_open(
            &layout,
            worker_idx,
            worker_count,
            est_groups,
            est_rows,
            pool,
        )?;

        let needed_cols = collect_needed_cols(&layout);
        let col_storages = (0..needed_cols.len())
            .map(|_| {
                PreparedLaneStorage::new(Some(FusedReservation::new(
                    format!("DistinctPreparedLane[{worker_idx}]"),
                    pool,
                )))
            })
            .collect::<Vec<_>>();

        let worker_u32 = u32::try_from(worker_idx)
            .map_err(|_| DataFusionError::Execution("worker index exceeds u32".to_owned()))?;
        let col_pos = resolve_col_positions(&layout, &needed_cols)?;
        let mut scratch_res =
            FusedReservation::new(format!("DistinctWorkerScratch[{worker_idx}]"), pool);
        scratch_res.try_grow(WorkerScratch::heap_bytes(&layout, needed_cols.len()))?;
        let scratch = WorkerScratch::try_new(&layout, needed_cols.len())?;

        Ok(Self {
            scratch_pair: scratch.pair,
            scratch_group: scratch.group,
            scratch_rider_words: scratch.rider_words,
            scratch_valid_words: scratch.valid_words,
            scratch_args: scratch.args,
            scratch_arg_meta: scratch.arg_meta,
            scratch_wide_args: scratch.wide_args,
            scratch_wide_views: scratch.wide_views,
            _scratch_res: scratch_res,
            carried_pair: [0_u64; 16],
            carried_key: None,
            layout,
            worker_idx,
            pool: Arc::clone(pool),
            cancel,
            needed_cols,
            group_v_pos: col_pos.groups,
            rider_v_pos: col_pos.riders,
            distinct_v_pos: col_pos.distincts,
            col_storages,
            t1_storage,
            t1_res,
            t1_state: Some(t1_state),
            pbits,
            block_store,
            group_riders,
            text_reg: WorkerTextRegistry::new(worker_u32),
            text_res: FusedReservation::new(format!("DistinctText[{worker_idx}]"), pool),
            span_fallback_res: FusedReservation::new(
                format!("DistinctSpanFallback[{worker_idx}]"),
                pool,
            ),
            partial_arg_reps: HashMap::new(),
            input_rows: 0,
            qualifying_rows: 0,
            emitted_pairs: 0,
            rider_contributions: 0,
            prepared_tiles_consumed: 0,
            hashes_computed: 0,
            generic_decode_spans: 0,
            full_string_fallback_rows: 0,
            #[cfg(any(test, feature = "test-support"))]
            forced_composite_hash: None,
            #[cfg(any(test, feature = "test-support"))]
            composite_rows: 0,
            #[cfg(any(test, feature = "test-support"))]
            composite_dictionary_rows: 0,
            #[cfg(any(test, feature = "test-support"))]
            composite_front_coded_rows: 0,
            #[cfg(any(test, feature = "test-support"))]
            forced_composite_hash_hits: 0,
            #[cfg(any(test, feature = "test-support"))]
            dict_pair_rows: 0,
        })
    }

    /// Sets a test-only forced 64-bit component hash override for composite
    /// dictionary keys.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_forced_composite_hash(&mut self, forced: Option<u64>) {
        self.forced_composite_hash = forced;
    }

    /// Accounts for empty-dictionary input rows in a global single-column domain.
    pub(crate) fn add_empty_input_rows(&mut self, rows: usize) {
        self.input_rows += rows;
    }

    /// Consumes a proven full-dictionary domain slice directly into `T1` via
    /// [`PreparedDictBinding`](crate::oracle::vortex_scan::prepared_lanes::dict::PreparedDictBinding)
    /// without decoding per-row codes or text bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, OOM, or dictionary binding failure.
    pub(crate) fn ingest_full_dict_domain_values(
        &mut self,
        values_arr: &VortexArrayRef,
        row_count: usize,
        is_front_coded: bool,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        if is_front_coded
            && let Some(entry) =
                crate::oracle::vortex_scan::try_resolve_front_coded_fingerprints(values_arr, ctx)?
            && self.layout.fp_keys == FingerprintKeys::process()
        {
            return self.push_dict_fingerprints_into_t1(entry.table.len(), 0, row_count, |code| {
                Ok(entry.table.fp128(code))
            });
        }
        // `from_values_array` peels Shared/Slice wrappers, binds
        // segment-identified `OnPair` values through the session decoded
        // cache, and decodes ordinary `OnPair` values as plain strings under
        // admission; only `is_front_coded` selects prefix reconstruction.
        let opts = distinct_dict_options(
            self.layout.fp_keys,
            is_front_coded,
            Some(&self.pool),
            Some(&self.cancel),
        );
        let binding = crate::oracle::vortex_scan::prepared_lanes::dict::PreparedDictBinding::from_values_array(
            values_arr,
            opts,
            ctx,
        )?;
        let hashed = binding.hashed_fingerprints();
        self.push_dict_fingerprints_into_t1(binding.dict_len(), hashed, row_count, |code_u32| {
            if !binding.is_valid(code_u32) {
                return Ok(None);
            }
            binding.fingerprint(code_u32).map(Some).ok_or_else(|| {
                DataFusionError::Execution(format!("full-dict code {code_u32} missing fp"))
            })
        })
    }

    /// Pushes `0..dict_len` non-null dictionary fingerprints directly into `T1`,
    /// counting only the `hashed` fingerprints the caller's binding actually
    /// computed (`0` when they were borrowed from a shared cache entry).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, missing fingerprint, or `T1`
    /// insertion failure.
    fn push_dict_fingerprints_into_t1(
        &mut self,
        dict_len: usize,
        hashed: usize,
        row_count: usize,
        fp_at: impl Fn(u32) -> DataFusionResult<Option<[u64; 2]>>,
    ) -> DataFusionResult<()> {
        self.input_rows += row_count;
        self.prepared_tiles_consumed += 1;
        self.hashes_computed += hashed;
        let Some(state) = self.t1_state.take() else {
            return Err(DataFusionError::Internal("missing T1State".to_owned()));
        };
        let mut t1 = T1::resume(&mut self.t1_storage.0, &self.layout.fold.record, state)?;
        if self.carried_key.take().is_some() {
            let pair_rw = self.layout.fold.record.words();
            t1.push_cancellable(
                &self.carried_pair[..pair_rw],
                &mut self.block_store,
                Some(&self.cancel),
            )?;
        }
        let res = crate::oracle::fused::worker_span::run_in_worker_hot_loop_scope(|| {
            let mut t1 = t1.writer(Some(&self.cancel));
            for code in 0..dict_len {
                if code % TILE_ROWS == 0 && self.cancel.is_cancelled() {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let code_u32 = u32::try_from(code).unwrap_or(u32::MAX);
                let Some(fp) = fp_at(code_u32)? else {
                    continue;
                };
                self.qualifying_rows += 1;
                self.scratch_args[0] = fp;
                let arg = [DistinctArg {
                    words: &self.scratch_args[0],
                    is_null: false,
                }];
                emit_distinct_pairs(
                    &self.layout.fold,
                    &[],
                    0,
                    &arg,
                    &RiderInput::empty(),
                    &mut self.scratch_pair,
                    |rec| {
                        self.emitted_pairs += 1;
                        t1.push(rec, &mut self.block_store)
                    },
                )?;
            }
            Ok(())
        });
        self.t1_state = Some(t1.suspend());
        res
    }

    /// Consumes a Vortex chunk using prepared `<= 1,024`-row lanes and zero
    /// per-tile allocation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, OOM, or Vortex decode failure.
    pub(crate) fn consume_vortex_chunk(
        &mut self,
        chunk: VortexArrayRef,
        session: &VortexSession,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        let mut outer_spans = Vec::new();
        peel_chunked_and_slice(&chunk, 0, chunk.len(), 0, &mut outer_spans);
        for (leaf, base_off, base_len, _) in outer_spans {
            if base_len == 0 {
                continue;
            }
            if self.cancel.is_cancelled() {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            self.consume_leaf_span(leaf, base_off, base_len, session, ctx)?;
        }
        Ok(())
    }

    /// Consumes an already-materialized Arrow [`RecordBatch`] (fallback scan stream).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, OOM, or type mismatch.
    pub(crate) fn consume_arrow_batch(&mut self, batch: &RecordBatch) -> DataFusionResult<()> {
        let num_rows = batch.num_rows();
        if num_rows == 0 {
            return Ok(());
        }
        self.generic_decode_spans += 1;
        let has_non_dict_key_col = !self.group_v_pos.is_empty() || !self.distinct_v_pos.is_empty();
        let state = self
            .t1_state
            .take()
            .ok_or_else(|| DataFusionError::Internal("missing T1State".to_owned()))?;
        let mut t1 = T1::resume(&mut self.t1_storage.0, &self.layout.fold.record, state)?;
        let ancestor_valid = [true; TILE_ROWS];
        let mut cols: Vec<TileColView<'_>> = Vec::with_capacity(self.needed_cols.len());
        let mut sink = tile_ingest_sink!(self);
        let res = crate::oracle::fused::worker_span::run_in_worker_hot_loop_scope(|| {
            let mut t1 = t1.writer(Some(&self.cancel));
            let mut row_off = 0_usize;
            while row_off < num_rows {
                if self.cancel.is_cancelled() {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let tile_len = (num_rows - row_off).min(TILE_ROWS);
                cols.clear();
                for &col_idx in &self.needed_cols {
                    cols.push(TileColView::Arrow {
                        arr: batch.column(col_idx).as_ref(),
                        offset: row_off,
                        ancestor_valid: &ancestor_valid[..tile_len],
                    });
                }
                ingest_tile_rows(&mut sink, TileViews::Slice(&cols), tile_len, &mut t1)?;
                row_off += tile_len;
            }
            Ok(())
        });
        self.t1_state = Some(t1.suspend());
        if res.is_ok() && has_non_dict_key_col {
            self.hashes_computed += num_rows;
        }
        res
    }

    /// Opens prepared lanes over `leaf` sliced to `base_off..base_off+base_len`
    /// and tiles them in `<= 1,024`-row blocks.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, Vortex slice/execute failure,
    /// or `T1` ingestion failure.
    fn consume_leaf_span(
        &mut self,
        leaf: VortexArrayRef,
        base_off: usize,
        base_len: usize,
        session: &VortexSession,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        let leaf_sliced = if base_off == 0 && base_len == leaf.len() {
            leaf
        } else {
            leaf.slice(base_off..base_off + base_len)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        let struct_arr = leaf_sliced
            .execute::<vortex::array::arrays::StructArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let parent_val = struct_arr
            .as_ref()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let sub_spans = collect_leaf_sub_spans(&struct_arr, &self.needed_cols, base_len);
        for (sub_off, sub_len) in sub_spans {
            let sub_ancestor_val = if sub_off == 0 && sub_len == base_len {
                parent_val.clone()
            } else {
                crate::oracle::vortex_engine::vector::slice_validity(&parent_val, sub_off, sub_len)?
            };
            let ancestors =
                if matches!(sub_ancestor_val, Validity::NonNullable | Validity::AllValid) {
                    Vec::new()
                } else {
                    vec![sub_ancestor_val.clone()]
                };
            let ancestor_mask = if ancestors.is_empty() {
                None
            } else {
                Some(
                    sub_ancestor_val
                        .execute_mask(sub_len, ctx)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?,
                )
            };

            let mut prepared_cols = Vec::with_capacity(self.needed_cols.len());
            for idx in 0..self.needed_cols.len() {
                let col_idx = self.needed_cols[idx];
                let peeled_field =
                    peel_single_field_span(struct_arr.unmasked_field(col_idx), sub_off, sub_len)?;
                let col =
                    self.prepare_span_col(col_idx, &peeled_field, &ancestors, session, ctx)?;
                prepared_cols.push(col);
            }
            self.ingest_prepared_sub_span(&prepared_cols, sub_len, ancestor_mask.as_ref())?;
            drop(prepared_cols);
            self.span_fallback_res.sync_exact(0)?;
        }
        Ok(())
    }

    /// Prepares one column of a leaf span onto `PreparedPrimitiveAny`,
    /// `PreparedDictLane`, or bounded Arrow fallback.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if dictionary opening, primitive lane setup,
    /// or Arrow fallback execution fails, or
    /// [`DataFusionError::ResourcesExhausted`] if the sub-span fallback
    /// reservation refuses a primitive or Arrow materialization.
    fn prepare_span_col(
        &mut self,
        col_idx: usize,
        field_arr: &VortexArrayRef,
        ancestors: &[Validity],
        session: &VortexSession,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<SpanCol> {
        let is_bytes_group_key =
            self.layout.group_cols.iter().any(|g| {
                g.col_idx() == col_idx && matches!(g, super::plan::GroupColRep::Bytes { .. })
            });
        let needs_bytes = is_bytes_group_key
            || self
                .layout
                .spec
                .distincts
                .iter()
                .any(|d| d.col_idx == col_idx && d.val_kind == DistinctValKind::Bytes);

        if needs_bytes
            && let Some(dict_col) =
                self.try_open_dict_col(field_arr, ancestors, is_bytes_group_key, session, ctx)?
        {
            return Ok(dict_col);
        }

        let unwrapped = crate::oracle::vortex_engine::vector::unwrap_prim_extension(
            crate::oracle::vortex_engine::vector::unwrap_shared(field_arr.clone()),
        );
        if let DType::Primitive(ptype, _) = unwrapped.dtype() {
            if let Some(prim) = PreparedPrimitiveAny::try_open(unwrapped.clone(), ancestors, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
            {
                return Ok(SpanCol::Primitive(prim));
            }
            if ptype.is_int() {
                let len = unwrapped.len();
                self.span_fallback_res.try_grow(
                    len.saturating_mul(ptype.byte_width())
                        .saturating_add(len.div_ceil(8)),
                )?;
                let prim_arr = unwrapped
                    .execute::<vortex::array::arrays::PrimitiveArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                if let Some(prim) =
                    PreparedPrimitiveAny::try_open(prim_arr.into_array(), ancestors, ctx)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?
                {
                    return Ok(SpanCol::Primitive(prim));
                }
            }
        }

        // Admit a canonical-size bound before decoding, then settle to the
        // decoded Arrow footprint.
        self.generic_decode_spans += 1;
        let before = self.span_fallback_res.reserved();
        let len = field_arr.len();
        self.span_fallback_res.try_grow(
            usize::try_from(field_arr.nbytes())
                .unwrap_or(usize::MAX)
                .saturating_add(len.saturating_mul(size_of::<i64>()))
                .saturating_add(len.div_ceil(8)),
        )?;
        let sliced_arr = field_arr
            .clone()
            .execute_arrow(None, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        self.span_fallback_res
            .sync_exact(before.saturating_add(sliced_arr.get_array_memory_size()))?;
        Ok(SpanCol::Arrow(sliced_arr))
    }

    /// Opens a dictionary column via [`PreparedDictLane`] + [`TextPart`] without
    /// expanding compressed dictionary values upfront.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if dictionary opening or part registration
    /// fails.
    fn try_open_dict_col(
        &mut self,
        field_arr: &VortexArrayRef,
        ancestors: &[Validity],
        is_group_key: bool,
        session: &VortexSession,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<SpanCol>> {
        let Some((lane, text_part, is_front_coded)) = open_prepared_dict_lane_and_part(
            field_arr,
            ancestors,
            self.layout.fp_keys,
            &self.pool,
            &self.cancel,
            session,
            ctx,
        )?
        else {
            return Ok(None);
        };
        self.hashes_computed += lane.binding().hashed_fingerprints();
        let part_id = self
            .text_reg
            .push_part_admitted(text_part, &mut self.text_res)?;
        Ok(Some(SpanCol::Dict {
            lane,
            part_id,
            is_group_key,
            is_front_coded,
        }))
    }
}

/// Flags summarized while decoding one prepared tile across columns.
#[derive(Default)]
struct PreparedTileFlags {
    /// At least one column decoded through a prepared lane (not Arrow).
    any_prepared: bool,
    /// At least one column decoded dictionary codes or fingerprints.
    has_dict_col: bool,
    /// At least one dictionary column is front-coded.
    has_front_coded_col: bool,
}

/// Decodes one prepared column slice into a [`TileColView`] and updates `flags`:
/// a dictionary group key (or any dictionary column when `need_partial_rep`)
/// decodes codes so representatives can resolve, other dictionary columns
/// decode fingerprints only, and Arrow columns are borrowed at `rows.start`.
///
/// # Errors
///
/// Returns [`DataFusionError`] when the Vortex lane fails to decode `rows`
/// into `storage`.
fn decode_one_prepared_col<'a>(
    storage: &'a mut PreparedLaneStorage,
    col: &'a SpanCol,
    rows: std::ops::Range<usize>,
    ancestor_valid: &'a [bool],
    need_partial_rep: bool,
    flags: &mut PreparedTileFlags,
) -> DataFusionResult<TileColView<'a>> {
    match col {
        SpanCol::Primitive(prim) => {
            flags.any_prepared = true;
            let tile = prim.decode_tile(rows, storage).map_err(df_vortex_err)?;
            Ok(TileColView::Primitive(tile))
        }
        SpanCol::Dict {
            lane,
            part_id,
            is_group_key,
            is_front_coded,
        } => {
            flags.any_prepared = true;
            flags.has_dict_col = true;
            if *is_front_coded {
                flags.has_front_coded_col = true;
            }
            if *is_group_key || need_partial_rep {
                let tile = lane
                    .decode_codes_tile(rows, storage)
                    .map_err(df_vortex_err)?;
                Ok(TileColView::DictCodes {
                    tile,
                    lane,
                    part_id: *part_id,
                })
            } else {
                let tile = lane
                    .decode_fingerprint_tile(rows, storage)
                    .map_err(df_vortex_err)?;
                Ok(TileColView::DictFingerprints { tile })
            }
        }
        SpanCol::Arrow(arr) => Ok(TileColView::Arrow {
            arr: arr.as_ref(),
            offset: rows.start,
            ancestor_valid,
        }),
    }
}

/// Decodes one `<= 1,024`-row tile across `prepared_cols` into reusable
/// `col_storages`, appending one view per column to the worker-owned
/// `decoded_views` buffer.
///
/// # Errors
///
/// Returns [`DataFusionError`] on storage count mismatch or Vortex lane decode
/// failure.
fn decode_prepared_cols<'a>(
    col_storages: &'a mut [PreparedLaneStorage],
    prepared_cols: &'a [SpanCol],
    rows: std::ops::Range<usize>,
    ancestor_valid: &'a [bool],
    need_partial_rep: bool,
    decoded_views: &mut Vec<TileColView<'a>>,
) -> DataFusionResult<PreparedTileFlags> {
    let mut flags = PreparedTileFlags::default();
    let mut storages_iter = col_storages.iter_mut();
    for col in prepared_cols {
        let storage = storages_iter
            .next()
            .ok_or_else(|| DataFusionError::Internal("storage count mismatch".to_owned()))?;
        decoded_views.push(decode_one_prepared_col(
            storage,
            col,
            rows.clone(),
            ancestor_valid,
            need_partial_rep,
            &mut flags,
        )?);
    }
    Ok(flags)
}

impl EngineIngestWorker {
    /// Streams all tiles of a prepared sub-span while keeping [`T1`] resumed
    /// across tile boundaries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, tile decoding failure, or
    /// `T1` ingestion error.
    fn ingest_prepared_sub_span(
        &mut self,
        prepared_cols: &[SpanCol],
        sub_len: usize,
        ancestor_mask: Option<&vortex::mask::Mask>,
    ) -> DataFusionResult<()> {
        let need_partial_rep =
            self.layout.spec.output_mode.is_partial() && self.layout.has_bytes_distinct;
        let has_non_dict_key_col = self
            .group_v_pos
            .iter()
            .chain(self.distinct_v_pos.iter())
            .any(|&pos| {
                prepared_cols
                    .get(pos)
                    .is_some_and(|col| !matches!(col, SpanCol::Dict { .. }))
            });
        // An empty-tile decode through the loop's own path charges and
        // allocates each column's first-use lane buffers outside the
        // zero-allocation tile loop.
        let mut warm_flags = PreparedTileFlags::default();
        for (storage, col) in self.col_storages.iter_mut().zip(prepared_cols) {
            decode_one_prepared_col(storage, col, 0..0, &[], need_partial_rep, &mut warm_flags)?;
        }
        let state = self
            .t1_state
            .take()
            .ok_or_else(|| DataFusionError::Internal("missing T1State".to_owned()))?;
        let mut t1 = T1::resume(&mut self.t1_storage.0, &self.layout.fold.record, state)?;
        let mut ancestor_tile_valid = [true; TILE_ROWS];
        let mut sink = tile_ingest_sink!(self);
        let res = crate::oracle::fused::worker_span::run_in_worker_hot_loop_scope(|| {
            let mut t1 = t1.writer(Some(&self.cancel));
            let mut tile_off = 0_usize;
            while tile_off < sub_len {
                if self.cancel.is_cancelled() {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let tile_end = (tile_off + TILE_ROWS).min(sub_len);
                let tile_len = tile_end - tile_off;
                if let Some(mask) = ancestor_mask {
                    for (i, dst) in ancestor_tile_valid[..tile_len].iter_mut().enumerate() {
                        *dst = mask.value(tile_off + i);
                    }
                }
                let flags = decode_and_ingest_tile(
                    &mut self.col_storages,
                    prepared_cols,
                    tile_off..tile_end,
                    &ancestor_tile_valid[..tile_len],
                    need_partial_rep,
                    &mut sink,
                    &mut t1,
                )?;
                if flags.any_prepared {
                    self.prepared_tiles_consumed += 1;
                }
                #[cfg(any(test, feature = "test-support"))]
                if self.layout.group_cols.len() == 2 && self.layout.has_bytes_group {
                    self.composite_rows += tile_len;
                    if flags.has_dict_col {
                        self.composite_dictionary_rows += tile_len;
                    }
                    if flags.has_front_coded_col {
                        self.composite_front_coded_rows += tile_len;
                    }
                }
                tile_off = tile_end;
            }
            Ok(())
        });
        self.t1_state = Some(t1.suspend());
        if res.is_ok() && has_non_dict_key_col {
            self.hashes_computed += sub_len;
        }
        res
    }

    /// Returns the bytes this worker's text reservation holds for its
    /// registry's part list and raw arenas.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn text_reserved(&self) -> usize {
        self.text_res.reserved()
    }

    /// Flushes `T1` into `block_store` and transfers ownership of all retained
    /// state into [`WorkerIngestResult`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if flushing `T1` fails or is cancelled.
    pub(crate) fn finish(mut self) -> DataFusionResult<WorkerIngestResult> {
        let state = self
            .t1_state
            .take()
            .ok_or_else(|| DataFusionError::Internal("missing T1State on finish".to_owned()))?;
        {
            let mut t1 = T1::resume(&mut self.t1_storage.0, &self.layout.fold.record, state)?;
            if self.carried_key.take().is_some() {
                let pair_rw = self.layout.fold.record.words();
                t1.push_cancellable(
                    &self.carried_pair[..pair_rw],
                    &mut self.block_store,
                    Some(&self.cancel),
                )?;
            }
            t1.flush_and_drain_with_cancel(&mut self.block_store, &self.cancel)?;
        }
        // Destroy (return to the depot) the T1 storage before releasing its charge.
        let region = Arc::clone(&self.t1_storage.1);
        drop(std::mem::replace(
            &mut self.t1_storage,
            super::plan::T1StorageBuf(Vec::new(), region),
        ));
        let _ = self.t1_res.sync_exact(0);
        let emitted_pairs = self.block_store.total_records();
        let local_duplicate_hits = self.emitted_pairs.saturating_sub(emitted_pairs);

        Ok(WorkerIngestResult {
            worker_idx: self.worker_idx,
            block_store: self.block_store,
            group_riders: self.group_riders,
            pbits: self.pbits,
            text_parts: self.text_reg.into_parts(),
            text_res: self.text_res,
            partial_arg_reps: self.partial_arg_reps,
            input_rows: self.input_rows,
            qualifying_rows: self.qualifying_rows,
            local_duplicate_hits,
            emitted_pairs,
            rider_contributions: self.rider_contributions,
            prepared_tiles_consumed: self.prepared_tiles_consumed,
            hashes_computed: self.hashes_computed,
            generic_decode_spans: self.generic_decode_spans,
            full_string_fallback_rows: self.full_string_fallback_rows,
            #[cfg(any(test, feature = "test-support"))]
            composite_rows: self.composite_rows,
            #[cfg(any(test, feature = "test-support"))]
            composite_dictionary_rows: self.composite_dictionary_rows,
            #[cfg(any(test, feature = "test-support"))]
            composite_front_coded_rows: self.composite_front_coded_rows,
            #[cfg(any(test, feature = "test-support"))]
            forced_composite_hash_hits: self.forced_composite_hash_hits,
        })
    }
}

/// Emits distinct pairs for one decoded tile row into `t1` + `block_store`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `T1` or `BlockStore` insertion fails.
fn emit_row_to_t1(
    sink: &mut TileIngestSink<'_>,
    group_flags: u64,
    arg_meta: &[(usize, bool)],
    rider_null_seen: bool,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    let rider_in = RiderInput {
        words: sink.scratch_rider_words,
        valid_words: sink.scratch_valid_words,
        null_seen: rider_null_seen,
    };
    let num_distincts = arg_meta.len();
    let mut stack_args = [const {
        DistinctArg {
            words: &[],
            is_null: true,
        }
    }; 8];
    // Rows wider than the stack array borrow the worker's admitted buffer,
    // sized to `num_distincts` at worker open, instead of allocating.
    let mut wide_args: Vec<DistinctArg<'_>> = recycle_vec(std::mem::take(sink.scratch_wide_args));
    let scratch_args = &*sink.scratch_args;
    let args_of = |(d_idx, &(word_count, is_null)): (usize, &(usize, bool))| DistinctArg {
        words: &scratch_args[d_idx][..word_count],
        is_null,
    };
    let args: &[DistinctArg<'_>] = if num_distincts <= 8 {
        for (dst, arg) in stack_args
            .iter_mut()
            .zip(arg_meta.iter().enumerate().map(args_of))
        {
            *dst = arg;
        }
        &stack_args[..num_distincts]
    } else {
        wide_args.extend(arg_meta.iter().enumerate().map(args_of));
        &wide_args
    };
    let emitted_pairs = &mut *sink.emitted_pairs;
    let block_store = &mut *sink.block_store;
    let result = emit_distinct_pairs_prechecked(
        &sink.layout.fold,
        sink.scratch_group,
        group_flags,
        args,
        &rider_in,
        sink.scratch_pair,
        |rec| {
            *emitted_pairs += 1;
            t1.push(rec, block_store)
        },
    );
    *sink.scratch_wide_args = recycle_vec(wide_args);
    result
}

/// Empties `buf` and re-types it to a new element borrow lifetime, keeping
/// its allocation: collecting an empty in-place iterator reuses the source
/// buffer when `T` and `U` share size and alignment.
fn recycle_vec<T, U>(mut buf: Vec<T>) -> Vec<U> {
    buf.clear();
    buf.into_iter().filter_map(|_| None).collect()
}

/// Pushes `[v, 0, 1]` for each value `value_at` yields over `0..tile_len`,
/// collapsing adjacent duplicates into [`T1Writer::push_args3`] batches; a
/// `None` row is SQL `NULL` and emits `[0, 1, 1]` once.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `t1` insertion fails.
fn push_collapsed_args(
    tile_len: usize,
    value_at: impl Fn(usize) -> Option<u64>,
    t1: &mut T1Writer<'_, '_>,
    bs: &mut BlockStore,
) -> DataFusionResult<()> {
    let mut buf = [0_u64; TILE_ROWS];
    let (mut n, mut prev, mut null_emitted) = (0, None, false);
    for row in 0..tile_len {
        match value_at(row) {
            Some(v) if prev != Some(v) => {
                if n == buf.len() {
                    t1.push_args3(&buf, bs)?;
                    n = 0;
                }
                (prev, buf[n], n) = (Some(v), v, n + 1);
            }
            None if !null_emitted => {
                t1.push(&[0, 1, 1], bs)?;
                null_emitted = true;
            }
            _ => {}
        }
    }
    t1.push_args3(&buf[..n], bs)
}

/// Pushes an all-valid numeric slice of global integer distinct values into `t1`
/// with typed adjacent duplicate collapse; signed `PrimU64` words above
/// `i64::MAX` are SQL `NULL`. Returns `Ok(false)` for float or out-of-domain
/// slices so the caller falls back to general ingestion.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `t1` insertion fails.
fn push_global_int_all_valid(
    values: ResolvedNumSlice<'_>,
    tile_len: usize,
    signed: bool,
    t1: &mut T1Writer<'_, '_>,
    bs: &mut BlockStore,
) -> DataFusionResult<bool> {
    let s = i64::cast_unsigned;
    match values {
        ResolvedNumSlice::I8(v) => push_collapsed_args(tile_len, |r| Some(s(v[r].into())), t1, bs),
        ResolvedNumSlice::I16(v) => push_collapsed_args(tile_len, |r| Some(s(v[r].into())), t1, bs),
        ResolvedNumSlice::I32(v) => push_collapsed_args(tile_len, |r| Some(s(v[r].into())), t1, bs),
        ResolvedNumSlice::I64(v) => push_collapsed_args(tile_len, |r| Some(s(v[r])), t1, bs),
        ResolvedNumSlice::U8(v) => push_collapsed_args(tile_len, |r| Some(v[r].into()), t1, bs),
        ResolvedNumSlice::U16(v) => push_collapsed_args(tile_len, |r| Some(v[r].into()), t1, bs),
        ResolvedNumSlice::U32(v) => push_collapsed_args(tile_len, |r| Some(v[r].into()), t1, bs),
        ResolvedNumSlice::PrimU64(v) if signed => {
            push_collapsed_args(tile_len, |r| i64::try_from(v[r]).ok().map(s), t1, bs)
        }
        ResolvedNumSlice::PrimU64(v) => push_collapsed_args(tile_len, |r| Some(v[r]), t1, bs),
        ResolvedNumSlice::ArrowU64(v) if !signed => {
            push_collapsed_args(tile_len, |r| Some(v[r]), t1, bs)
        }
        ResolvedNumSlice::ArrowU64(_) | ResolvedNumSlice::F32(_) | ResolvedNumSlice::F64(_) => {
            return Ok(false);
        }
    }?;
    Ok(true)
}

/// Pushes a partially-valid numeric slice of global integer distinct values into
/// `t1` with adjacent duplicate collapse and at-most-once null emission.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `t1` insertion or `block_store` allocation fails.
fn push_global_int_masked(
    values: ResolvedNumSlice<'_>,
    validity: ResolvedValidity<'_>,
    tile_len: usize,
    signed: bool,
    t1: &mut T1Writer<'_, '_>,
    block_store: &mut BlockStore,
) -> DataFusionResult<bool> {
    let signed_prim_u64 = match values {
        ResolvedNumSlice::F32(_) | ResolvedNumSlice::F64(_) => return Ok(false),
        ResolvedNumSlice::ArrowU64(_) if signed => return Ok(false),
        ResolvedNumSlice::PrimU64(_) if signed => true,
        _ => false,
    };
    let value_at = |row| {
        let u = read_int_slice_word(values, row);
        (validity.is_valid(row) && !(signed_prim_u64 && i64::try_from(u).is_err())).then_some(u)
    };
    push_collapsed_args(tile_len, value_at, t1, block_store)?;
    Ok(true)
}

/// Direct fixed-width tile loop for global single integer `COUNT(DISTINCT)` (no
/// groups, no ordinary riders), bypassing scratch assembly and `emit_distinct_pairs`.
///
/// Returns `Ok(true)` if the tile was handled via the specialized path, or
/// `Ok(false)` to fall through to general tile ingestion.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `t1` insertion fails.
fn try_ingest_global_int_distinct_tile(
    sink: &mut TileIngestSink<'_>,
    views: TileViews<'_, '_>,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<bool> {
    if !sink.layout.group_cols.is_empty()
        || !sink.layout.carried_riders().is_empty()
        || sink.layout.spec.distincts.len() != 1
    {
        return Ok(false);
    }
    let signed = match sink.layout.spec.distincts[0].val_kind {
        DistinctValKind::I32 | DistinctValKind::I64 => true,
        DistinctValKind::U64 => false,
        DistinctValKind::Bytes => return Ok(false),
    };
    let fold = &sink.layout.fold;
    if fold.record.words() != 3 || fold.record.key_words != 2 {
        return Ok(false);
    }
    let Some(distinct) = fold.distinct.as_ref() else {
        return Ok(false);
    };
    if distinct.flags_word != Some(1) || distinct.null_argument_bit != Some(0) {
        return Ok(false);
    }
    let ResolvedTileCol::Numeric { values, validity } =
        ResolvedTileCol::resolve(views.get(sink.distinct_v_pos[0]), tile_len)
    else {
        return Ok(false);
    };
    if signed && matches!(values, ResolvedNumSlice::ArrowU64(_)) {
        return Ok(false);
    }
    let handled = match validity {
        ResolvedValidity::AllValid => {
            push_global_int_all_valid(values, tile_len, signed, t1, sink.block_store)?
        }
        ResolvedValidity::AllNull => {
            if tile_len > 0 {
                t1.push(&[0, 1, 1], sink.block_store)?;
            }
            true
        }
        other => push_global_int_masked(values, other, tile_len, signed, t1, sink.block_store)?,
    };
    if handled {
        *sink.input_rows += tile_len;
        *sink.qualifying_rows += tile_len;
        *sink.emitted_pairs += tile_len;
    }
    Ok(handled)
}

/// Returns `true` when every grouping and distinct column in `resolved` matches
/// identically between `a` and `b`.
#[inline]
fn tile_row_group_and_distinct_eq(
    sink: &TileIngestSink<'_>,
    resolved: &ResolvedTileCols<'_>,
    a: usize,
    b: usize,
    need_partial_rep: bool,
) -> bool {
    let allow_group_fp = !sink.layout.has_bytes_group;
    for &v_pos in sink.group_v_pos {
        if !resolved_col_rows_equal(resolved.get(v_pos), a, b, allow_group_fp) {
            return false;
        }
    }
    let allow_arg_fp = !need_partial_rep;
    for &v_pos in sink.distinct_v_pos {
        if !resolved_col_rows_equal(resolved.get(v_pos), a, b, allow_arg_fp) {
            return false;
        }
    }
    true
}

/// Extracts group keys, riders, and the single distinct arg for `row` directly
/// into `carried[..pair_rw]`, marking `has_carried` and incrementing
/// `*sink.emitted_pairs` without intermediate `scratch_pair` copies.
///
/// # Errors
///
/// Returns [`DataFusionError`] if group or argument extraction fails, a SQL
/// `NULL` reaches a proven non-null identity layout, or a rider value cannot
/// be extracted.
///
/// # Panics
///
/// Panics if the layout lacks its distinct descriptor, or a rider-bearing pair
/// lacks its validity word; distinct layout construction guarantees both.
fn extract_tile_row_to_carried(
    sink: &mut TileIngestSink<'_>,
    resolved: &ResolvedTileCols<'_>,
    row: usize,
    carried: &mut [u64],
    has_carried: &mut bool,
) -> DataFusionResult<()> {
    let pair_desc = &sink.layout.fold.record;
    let distinct = sink.layout.fold.distinct.as_ref().expect("distinct desc");
    let group_words = sink.layout.group_words;
    let arg_words = distinct.argument_words;
    let key_words = pair_desc.key_words;
    let sentinel = pair_desc.sentinel();
    let v_off = pair_desc.validity.expect("validity when riders > 0");

    carried[v_off..].fill(0);
    let (head, tail) = carried.split_at_mut(v_off);
    let (keys_and_riders, sentinel_slice) = head.split_at_mut(sentinel);
    sentinel_slice[0] = 1;
    let (keys_dst, rider_dst) = keys_and_riders.split_at_mut(key_words);
    let (group_dst, arg_and_flags_dst) = keys_dst.split_at_mut(group_words);

    let mut group_flags = 0_u64;
    let mut rider_null_seen = false;
    let carried_riders = sink.layout.carried_riders();
    let mut ext_ctx = sink_extract_ctx!(sink, false, carried_riders, group_dst, rider_dst, tail);
    for (g_idx, &rep) in sink.layout.group_cols.iter().enumerate() {
        if extract_resolved_group_value(
            rep,
            resolved.get(sink.group_v_pos[g_idx]),
            row,
            &mut ext_ctx,
        )? {
            group_flags |= 1_u64 << g_idx;
        }
    }
    for (r_idx, rider) in sink.layout.carried_riders().iter().enumerate() {
        let valid = match sink.rider_v_pos[r_idx] {
            None => {
                ext_ctx.scratch_rider_words[rider.rider_word_off] = 1;
                true
            }
            Some(v_pos) => extract_resolved_rider_value(
                &rider.kind,
                resolved.get(v_pos),
                row,
                &mut ext_ctx.scratch_rider_words
                    [rider.rider_word_off..rider.rider_word_off + rider.word_len],
            )?,
        };
        if valid {
            ext_ctx.scratch_valid_words[rider.valid_bit / 64] |= 1_u64 << (rider.valid_bit % 64);
        } else {
            rider_null_seen = true;
        }
    }
    let d_spec = &sink.layout.spec.distincts[0];
    let mut tmp_arg = [0_u64; 2];
    let (word_count, arg_is_null) = extract_resolved_distinct_arg(
        d_spec.val_kind,
        resolved.get(sink.distinct_v_pos[0]),
        row,
        &mut ext_ctx,
        &mut tmp_arg,
    )?;
    if arg_is_null {
        arg_and_flags_dst[..arg_words].fill(0);
    } else {
        let copy_len = word_count.min(arg_words);
        arg_and_flags_dst[..copy_len].copy_from_slice(&tmp_arg[..copy_len]);
        if copy_len < arg_words {
            arg_and_flags_dst[copy_len..arg_words].fill(0);
        }
    }
    let mut flags = group_flags;
    if let Some(bit) = distinct.null_argument_bit {
        if arg_is_null {
            flags |= 1_u64 << bit;
        } else {
            flags &= !(1_u64 << bit);
        }
    }
    match distinct.flags_word {
        Some(flags_word) => {
            let flags_rel = flags_word - group_words;
            arg_and_flags_dst[flags_rel] = flags;
            arg_and_flags_dst[flags_rel + 1..].fill(0);
        }
        None if flags != 0 || arg_is_null => {
            return Err(crate::oracle::engine::distinct::non_null_layout_violation());
        }
        None => arg_and_flags_dst[arg_words..].fill(0),
    }
    if rider_null_seen {
        crate::oracle::engine::set_record_null_seen(pair_desc, carried);
    }
    *sink.emitted_pairs += 1;
    *has_carried = true;
    Ok(())
}

/// Folds riders for `row` directly into `carried[..pair_rw]` in place without
/// constructing or copying intermediate pair records.
fn fold_adjacent_riders_into_carried(
    sink: &mut TileIngestSink<'_>,
    resolved: &ResolvedTileCols<'_>,
    row: usize,
    all_count_star: bool,
    carried: &mut [u64],
) -> DataFusionResult<()> {
    let pair_desc = &sink.layout.fold.record;
    let key_w = pair_desc.key_words;
    if all_count_star {
        for rider in sink.layout.carried_riders() {
            carried[key_w + rider.rider_word_off] =
                carried[key_w + rider.rider_word_off].wrapping_add(1);
        }
        return Ok(());
    }
    let v_off = pair_desc.validity.expect("validity when riders > 0");
    let mut rider_null_seen = false;
    for (r_idx, rider) in sink.layout.carried_riders().iter().enumerate() {
        let v_word_idx = v_off + (rider.valid_bit / 64);
        let v_bit_mask = 1_u64 << (rider.valid_bit % 64);
        let d_valid = (carried[v_word_idx] & v_bit_mask) != 0;
        let col = sink.rider_v_pos[r_idx].map(|v_pos| resolved.get(v_pos));
        let dst_off = key_w + rider.rider_word_off;
        let valid = fold_resolved_rider_in_place(
            &rider.kind,
            rider.slot_kind,
            col,
            row,
            &mut carried[dst_off..dst_off + rider.word_len],
            d_valid,
        )?;
        if valid {
            carried[v_word_idx] |= v_bit_mask;
        } else {
            rider_null_seen = true;
        }
    }
    if rider_null_seen {
        crate::oracle::engine::set_record_null_seen(pair_desc, carried);
    }
    Ok(())
}

/// Extracts group keys, riders, and distinct args for one tile `row` into
/// `sink`'s scratch buffers, returning `(group_flags, rider_null_seen)`.
fn extract_tile_row_to_scratch(
    sink: &mut TileIngestSink<'_>,
    resolved: &ResolvedTileCols<'_>,
    row: usize,
    need_partial_rep: bool,
    arg_meta: &mut [(usize, bool)],
) -> DataFusionResult<(u64, bool)> {
    if sink.scratch_valid_words.len() == 1 {
        sink.scratch_valid_words[0] = 0;
    } else {
        sink.scratch_valid_words.fill(0);
    }
    let mut group_flags = 0_u64;
    let mut rider_null_seen = false;
    let carried_riders = sink.layout.carried_riders();
    let mut ext_ctx = sink_extract_ctx!(sink, need_partial_rep, carried_riders);
    for (g_idx, &rep) in sink.layout.group_cols.iter().enumerate() {
        if extract_resolved_group_value(
            rep,
            resolved.get(sink.group_v_pos[g_idx]),
            row,
            &mut ext_ctx,
        )? {
            group_flags |= 1_u64 << g_idx;
        }
    }
    for (r_idx, rider) in carried_riders.iter().enumerate() {
        let valid = match sink.rider_v_pos[r_idx] {
            None => {
                ext_ctx.scratch_rider_words[rider.rider_word_off] = 1;
                true
            }
            Some(v_pos) => extract_resolved_rider_value(
                &rider.kind,
                resolved.get(v_pos),
                row,
                &mut ext_ctx.scratch_rider_words
                    [rider.rider_word_off..rider.rider_word_off + rider.word_len],
            )?,
        };
        if valid {
            ext_ctx.scratch_valid_words[rider.valid_bit / 64] |= 1_u64 << (rider.valid_bit % 64);
        } else {
            rider_null_seen = true;
        }
    }
    for (d_idx, d_spec) in sink.layout.spec.distincts.iter().enumerate() {
        arg_meta[d_idx] = extract_resolved_distinct_arg(
            d_spec.val_kind,
            resolved.get(sink.distinct_v_pos[d_idx]),
            row,
            &mut ext_ctx,
            &mut sink.scratch_args[d_idx],
        )?;
    }
    Ok((group_flags, rider_null_seen))
}

/// Flushes any carried grouped-integer run in `sink` to `t1`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `t1` insertion fails.
fn flush_carried_pair(
    sink: &mut TileIngestSink<'_>,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    flush_carried_pair_as::<UNLIFTED>(sink, t1)
}

/// [`flush_carried_pair`] through [`T1Writer::push_lifted`]`::<W>`, for
/// loops that lifted the pair width to `W` once per tile.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `t1` insertion fails.
fn flush_carried_pair_as<const W: usize>(
    sink: &mut TileIngestSink<'_>,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    if sink.carried_key.take().is_some() {
        let pair_rw = sink.layout.fold.record.words();
        t1.push_lifted::<W>(&sink.carried_pair[..pair_rw], sink.block_store)?;
    }
    Ok(())
}

/// Accumulates separated group-local ordinary riders for `0..tile_len` rows.
fn ingest_separated_group_riders(
    sink: &mut TileIngestSink<'_>,
    resolved: &ResolvedTileCols<'_>,
    tile_len: usize,
) -> DataFusionResult<()> {
    let Some(mut gr) = sink.group_riders.take() else {
        return Ok(());
    };
    let group_rep = sink.layout.group_cols[0];
    let group_v_pos = sink.group_v_pos[0];
    let rider_v_pos = sink.rider_v_pos;
    let res = {
        let mut fallback_fn = |row: usize| -> DataFusionResult<(u64, u64)> {
            let mut ext_ctx = sink_extract_ctx!(sink, false, &[]);
            let is_null = extract_resolved_group_value(
                group_rep,
                resolved.get(group_v_pos),
                row,
                &mut ext_ctx,
            )?;
            Ok((ext_ctx.scratch_group[0], u64::from(is_null)))
        };
        gr.ingest_tile(
            resolved,
            group_v_pos,
            rider_v_pos,
            tile_len,
            &mut fallback_fn,
        )
    };
    let num_riders = gr.num_riders();
    *sink.group_riders = Some(gr);
    res?;
    *sink.rider_contributions += tile_len.saturating_mul(num_riders);
    Ok(())
}

/// Pushes a [`DictGroupPairTile`]-shaped tile's pairs straight into `t1`
/// with the pair width lifted to a constant once per tile (widths `2..=8`),
/// returning `false` (nothing ingested) when the tile does not bind.
///
/// # Errors
///
/// Returns [`DataFusionError`] on a missing fingerprint or `T1` insertion failure.
fn try_ingest_dict_group_pairs(
    sink: &mut TileIngestSink<'_>,
    resolved: &ResolvedTileCols<'_>,
    need_partial_rep: bool,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<bool> {
    let (Some(&g), Some(&d)) = (sink.group_v_pos.first(), sink.distinct_v_pos.first()) else {
        return Ok(false);
    };
    let Some(mut tile) = DictGroupPairTile::bind(sink.layout, resolved.get(g), resolved.get(d))
        .filter(|_| !need_partial_rep)
    else {
        return Ok(false);
    };
    #[cfg(any(test, feature = "test-support"))]
    {
        tile.forced_hash = sink.forced_composite_hash;
    }
    let bs = &mut *sink.block_store;
    match sink.layout.fold.record.words() {
        2 => tile.push_pairs(tile_len, |rec| t1.push_lifted::<2>(rec, bs)),
        3 => tile.push_pairs(tile_len, |rec| t1.push_lifted::<3>(rec, bs)),
        4 => tile.push_pairs(tile_len, |rec| t1.push_lifted::<4>(rec, bs)),
        5 => tile.push_pairs(tile_len, |rec| t1.push_lifted::<5>(rec, bs)),
        6 => tile.push_pairs(tile_len, |rec| t1.push_lifted::<6>(rec, bs)),
        7 => tile.push_pairs(tile_len, |rec| t1.push_lifted::<7>(rec, bs)),
        8 => tile.push_pairs(tile_len, |rec| t1.push_lifted::<8>(rec, bs)),
        _ => tile.push_pairs(tile_len, |rec| t1.push(rec, bs)),
    }?;
    #[cfg(any(test, feature = "test-support"))]
    {
        *sink.dict_pair_rows += tile_len;
        *sink.forced_composite_hash_hits += tile.forced_hits;
    }
    *sink.input_rows += tile_len;
    *sink.qualifying_rows += tile_len;
    *sink.emitted_pairs += tile_len;
    Ok(true)
}

/// Runs the inner per-row loop against an already-resumed [`T1`], collapsing
/// adjacent identical group+distinct keys inside each prepared tile.
///
/// # Errors
///
/// Returns [`DataFusionError`] on missing tile column, value extraction
/// failure, or `T1` insertion failure.
fn ingest_tile_rows(
    sink: &mut TileIngestSink<'_>,
    views: TileViews<'_, '_>,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    if try_ingest_global_int_distinct_tile(sink, views, tile_len, t1)? {
        return Ok(());
    }
    let resolved = ResolvedTileCols::resolve(views, tile_len);
    if sink.group_riders.is_some() {
        ingest_separated_group_riders(sink, &resolved, tile_len)?;
    }
    if try_ingest_grouped_int_distinct_tile(sink, &resolved, tile_len, t1)? {
        return Ok(());
    }
    let need_partial_rep =
        sink.layout.spec.output_mode.is_partial() && sink.layout.has_bytes_distinct;
    if try_ingest_dict_group_pairs(sink, &resolved, need_partial_rep, tile_len, t1)? {
        return Ok(());
    }
    let num_distincts = sink.layout.spec.distincts.len();
    // The worker's admitted metadata slice is lent out for the tile and
    // returned on success; an error ends the worker's ingest.
    let arg_meta = std::mem::take(&mut sink.scratch_arg_meta);
    let carried_riders = sink.layout.carried_riders();
    let num_riders = carried_riders.len();
    let pair_rw = sink.layout.fold.record.words();
    let can_carry_riders =
        num_riders > 0 && num_distincts == 1 && !need_partial_rep && pair_rw <= 16;
    let all_count_star = can_carry_riders
        && carried_riders
            .iter()
            .all(|r| matches!(r.kind, crate::oracle::fused::merge::RiderKind::CountStar));

    let mut prev_row: Option<usize> = None;
    let mut last_row_pairs = 0_usize;
    let mut carried = [0_u64; 16];
    let mut has_carried = false;

    for row in 0..tile_len {
        if let Some(prev) = prev_row
            && tile_row_group_and_distinct_eq(sink, &resolved, row, prev, need_partial_rep)
        {
            if num_riders == 0 && !need_partial_rep {
                *sink.emitted_pairs += last_row_pairs;
                prev_row = Some(row);
                continue;
            }
            if has_carried {
                fold_adjacent_riders_into_carried(
                    sink,
                    &resolved,
                    row,
                    all_count_star,
                    &mut carried[..pair_rw],
                )?;
                *sink.emitted_pairs += 1;
                prev_row = Some(row);
                continue;
            }
        }
        if has_carried {
            t1.push(&carried[..pair_rw], sink.block_store)?;
            has_carried = false;
        }
        if can_carry_riders {
            extract_tile_row_to_carried(
                sink,
                &resolved,
                row,
                &mut carried[..pair_rw],
                &mut has_carried,
            )?;
        } else {
            let (group_flags, rider_null_seen) =
                extract_tile_row_to_scratch(sink, &resolved, row, need_partial_rep, arg_meta)?;
            let before_pairs = *sink.emitted_pairs;
            emit_row_to_t1(sink, group_flags, arg_meta, rider_null_seen, t1)?;
            last_row_pairs = *sink.emitted_pairs - before_pairs;
        }
        prev_row = Some(row);
    }
    if has_carried {
        t1.push(&carried[..pair_rw], sink.block_store)?;
    }
    sink.scratch_arg_meta = arg_meta;
    *sink.input_rows += tile_len;
    *sink.qualifying_rows += tile_len;
    *sink.rider_contributions += tile_len.saturating_mul(num_riders);
    Ok(())
}

/// Decodes one tile of `prepared_cols` and ingests it into an already-resumed `t1`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if decoding a prepared column or tile
/// ingestion fails.
fn decode_and_ingest_tile(
    col_storages: &mut [PreparedLaneStorage],
    prepared_cols: &[SpanCol],
    rows: std::ops::Range<usize>,
    ancestor_valid: &[bool],
    need_partial_rep: bool,
    sink: &mut TileIngestSink<'_>,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<PreparedTileFlags> {
    let tile_len = rows.len();
    let num_cols = prepared_cols.len();
    if num_cols <= 8 && col_storages.len() == num_cols {
        let mut flags = PreparedTileFlags::default();
        let mut stack_views: [Option<TileColView<'_>>; 8] = [const { None }; 8];
        for ((storage, col), dst) in col_storages
            .iter_mut()
            .zip(prepared_cols.iter())
            .zip(&mut stack_views[..num_cols])
        {
            *dst = Some(decode_one_prepared_col(
                storage,
                col,
                rows.clone(),
                ancestor_valid,
                need_partial_rep,
                &mut flags,
            )?);
        }
        ingest_tile_rows(
            sink,
            TileViews::Stack(&stack_views[..num_cols]),
            tile_len,
            t1,
        )?;
        return Ok(flags);
    }
    let mut decoded_views: Vec<TileColView<'_>> =
        recycle_vec(std::mem::take(sink.scratch_wide_views));
    let result = decode_prepared_cols(
        col_storages,
        prepared_cols,
        rows,
        ancestor_valid,
        need_partial_rep,
        &mut decoded_views,
    )
    .and_then(|flags| {
        ingest_tile_rows(sink, TileViews::Slice(&decoded_views), tile_len, t1)?;
        Ok(flags)
    });
    *sink.scratch_wide_views = recycle_vec(decoded_views);
    result
}

/// Reusable per-worker scratch buffers validated once against `layout`.
///
/// `wide_args` and `wide_views` serve rows and tiles wider than the
/// eight-slot stack arrays; [`recycle_vec`] re-types them per use so no
/// tile or row allocates.
struct WorkerScratch {
    pair: Vec<u64>,
    group: Vec<u64>,
    rider_words: Vec<u64>,
    valid_words: Vec<u64>,
    args: Vec<[u64; 2]>,
    arg_meta: Vec<(usize, bool)>,
    wide_args: Vec<DistinctArg<'static>>,
    wide_views: Vec<TileColView<'static>>,
}

impl WorkerScratch {
    /// Returns the heap bytes [`Self::try_new`] allocates for `layout` with
    /// `num_cols` prepared columns, so callers admit them first.
    fn heap_bytes(layout: &DistinctEngineLayout, num_cols: usize) -> usize {
        let rider_valid_words = layout.fold.record.riding_slots().div_ceil(64).max(1);
        let num_d = layout.spec.distincts.len();
        let words = layout.fold.record.words()
            + layout.group_words
            + layout.total_rider_words
            + rider_valid_words;
        words * size_of::<u64>()
            + num_d
                * (size_of::<[u64; 2]>()
                    + size_of::<(usize, bool)>()
                    + size_of::<DistinctArg<'static>>())
            + num_cols * size_of::<TileColView<'static>>()
    }

    /// Allocates and validates per-row emission scratch buffers once per worker.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if the buffers do not match `layout`.
    fn try_new(layout: &DistinctEngineLayout, num_cols: usize) -> DataFusionResult<Self> {
        let rider_valid_words = layout.fold.record.riding_slots().div_ceil(64).max(1);
        let pair = vec![0_u64; layout.fold.record.words()];
        let group = vec![0_u64; layout.group_words];
        let rider_words = vec![0_u64; layout.total_rider_words];
        let valid_words = vec![0_u64; rider_valid_words];
        let args = vec![[0_u64; 2]; layout.spec.distincts.len()];
        let arg_meta = vec![(0_usize, false); layout.spec.distincts.len()];
        let wide_args = Vec::with_capacity(layout.spec.distincts.len());
        let wide_views = Vec::with_capacity(num_cols);
        validate_distinct_emit_layout(
            &layout.fold,
            group.len(),
            args.len(),
            rider_words.len(),
            valid_words.len(),
            pair.len(),
        )?;
        Ok(Self {
            pair,
            group,
            rider_words,
            valid_words,
            args,
            arg_meta,
            wide_args,
            wide_views,
        })
    }
}

/// Precomputed tile view column positions for an [`EngineIngestWorker`].
struct ResolvedColPositions {
    groups: Vec<usize>,
    riders: Vec<Option<usize>>,
    distincts: Vec<usize>,
}

/// Precomputes tile view column positions once for an [`EngineIngestWorker`].
fn resolve_col_positions(
    layout: &DistinctEngineLayout,
    needed_cols: &[usize],
) -> DataFusionResult<ResolvedColPositions> {
    let groups = layout
        .group_cols
        .iter()
        .map(|g| find_col_pos(needed_cols, g.col_idx()))
        .collect::<DataFusionResult<Vec<_>>>()?;
    let riders = layout
        .effective_riders()
        .iter()
        .map(|r| r.col_idx.map(|c| find_col_pos(needed_cols, c)).transpose())
        .collect::<DataFusionResult<Vec<_>>>()?;
    let distincts = layout
        .spec
        .distincts
        .iter()
        .map(|d| find_col_pos(needed_cols, d.col_idx))
        .collect::<DataFusionResult<Vec<_>>>()?;
    Ok(ResolvedColPositions {
        groups,
        riders,
        distincts,
    })
}

/// Collects deduplicated input column indices needed by `layout`.
fn collect_needed_cols(layout: &DistinctEngineLayout) -> Vec<usize> {
    let mut cols = Vec::new();
    let mut push_uniq = |c| {
        if !cols.contains(&c) {
            cols.push(c);
        }
    };
    for g in &layout.group_cols {
        push_uniq(g.col_idx());
    }
    for d in &layout.spec.distincts {
        push_uniq(d.col_idx);
    }
    for r in layout.effective_riders() {
        if let Some(c) = r.col_idx {
            push_uniq(c);
        }
    }
    cols
}

/// Finds the position of `col_idx` inside `needed_cols`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if `col_idx` is absent from `needed_cols`.
#[inline]
fn find_col_pos(needed_cols: &[usize], col_idx: usize) -> DataFusionResult<usize> {
    needed_cols
        .iter()
        .position(|&c| c == col_idx)
        .ok_or_else(|| DataFusionError::Internal(format!("missing column {col_idx} in tile")))
}

/// Splits `0..base_len` along any multi-chunk field boundaries inside
/// `struct_arr` so every sub-span aligns to single-leaf primitive or dict arrays.
fn collect_leaf_sub_spans(
    struct_arr: &vortex::array::arrays::StructArray,
    needed_cols: &[usize],
    base_len: usize,
) -> Vec<(usize, usize)> {
    let mut bounds = Vec::new();
    for &col_idx in needed_cols {
        let mut peeled = Vec::new();
        peel_chunked_and_slice(
            struct_arr.unmasked_field(col_idx),
            0,
            base_len,
            0,
            &mut peeled,
        );
        if peeled.len() > 1 {
            if bounds.is_empty() {
                bounds.push(0);
                bounds.push(base_len);
            }
            for (_, _, slen, local_start) in peeled {
                if slen > 0 {
                    bounds.push(local_start);
                    bounds.push(local_start.saturating_add(slen).min(base_len));
                }
            }
        }
    }
    if bounds.is_empty() {
        return vec![(0, base_len)];
    }
    bounds.sort_unstable();
    bounds.dedup();
    bounds
        .windows(2)
        .filter_map(|w| {
            let len = w[1].saturating_sub(w[0]);
            (len > 0).then_some((w[0], len))
        })
        .collect()
}

/// Extracts the single underlying leaf sliced to `sub_off..sub_off+sub_len`.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if Vortex slicing fails.
///
/// # Panics
///
/// Never in practice: the single-leaf `expect` runs only after checking that
/// exactly one leaf was peeled.
pub(crate) fn peel_single_field_span(
    field_arr: &VortexArrayRef,
    sub_off: usize,
    sub_len: usize,
) -> DataFusionResult<VortexArrayRef> {
    let mut peeled = Vec::new();
    peel_chunked_and_slice(field_arr, sub_off, sub_len, 0, &mut peeled);
    if peeled.len() == 1 {
        let (leaf, off, len, _) = peeled.pop().expect("len checked to be 1");
        if off == 0 && len == leaf.len() {
            return Ok(leaf);
        }
        return leaf
            .slice(off..off + len)
            .map_err(|e| DataFusionError::External(Box::new(e)));
    }
    if sub_off == 0 && sub_len == field_arr.len() {
        return Ok(field_arr.clone());
    }
    field_arr
        .slice(sub_off..sub_off + sub_len)
        .map_err(|e| DataFusionError::External(Box::new(e)))
}

#[cfg(test)]
mod c1_tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ops::ControlFlow;

    use arrow::array::{Int32Array, Int64Array, UInt64Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    use super::*;
    use crate::oracle::engine::key::KeyHash;
    use crate::oracle::engine::owner::PartitionInput as _;
    use crate::oracle::fused::distinct_exec::spec::{DistinctColSpec, FusedDistinctSpec};
    use crate::oracle::fused::spec::AggregateOutputMode;

    /// Every stored record of one finished worker, sorted within its partition.
    type Stored = BTreeMap<u32, Vec<Vec<u64>>>;

    /// Ingests `(groups, v)` batches through one worker, grouping by `groups`
    /// only when `grouped`, and returns the full stored records by partition.
    ///
    /// # Panics
    ///
    /// Panics if setup, ingest, or finish fails, if the input row count is
    /// wrong, if a record is stored outside its routed partition, or if
    /// dropping the result leaves any reservation on the pool.
    fn ingest_int_distinct(grouped: bool, batches: &[(&[Option<i32>], &ArrayRef)]) -> Stored {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let data_type = batches[0].1.data_type().clone();
        let spec = FusedDistinctSpec {
            group_cols: [(0, DataType::Int32)][..usize::from(grouped)].to_vec(),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                val_kind: DistinctValKind::from_data_type(&data_type).expect("int kind"),
                data_type: data_type.clone(),
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        };
        let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false).expect("layout"));
        let d = &layout.fold.record;
        let (rw, route) = (d.words(), d.route_words.min(d.key_words));
        let mut worker =
            EngineIngestWorker::try_new(layout, 0, 300, 0, 1, &pool, CancellationToken::new())
                .expect("worker");
        let schema = Arc::new(Schema::new(vec![
            Field::new("g", DataType::Int32, true),
            Field::new("v", data_type, true),
        ]));
        let rows: usize = batches.iter().map(|b| b.0.len()).sum();
        for (g, v) in batches {
            let cols: Vec<ArrayRef> = vec![Arc::new(Int32Array::from(g.to_vec())), Arc::clone(v)];
            let batch = RecordBatch::try_new(Arc::clone(&schema), cols).expect("batch");
            worker.consume_arrow_batch(&batch).expect("ingest");
        }
        let res = worker.finish().expect("finish");
        assert_eq!(res.input_rows, rows);
        let mut stored = Stored::new();
        for part in 0..1_u32 << res.pbits {
            let recs = stored.entry(part).or_default();
            let mut f = |s: &[u64]| {
                recs.extend(s.chunks_exact(rw).map(<[u64]>::to_vec));
                Ok(ControlFlow::Continue(()))
            };
            res.block_store.visit_partition(part, &mut f).expect("v");
            recs.sort_unstable();
            let routed = |r: &Vec<u64>| KeyHash::of(&r[..route]).partition(res.pbits.into());
            assert!(recs.iter().all(|r| routed(r) == part), "partition {part}");
        }
        drop(res);
        assert_eq!(pool.reserved(), 0, "dropped result releases the pool");
        stored
    }

    /// Signed `(i32 group, i64 distinct)` tiles with null groups and args,
    /// duplicate runs, and enough unique pairs to leave table mode store
    /// exactly the distinct `[group, distinct, flags, 1]` records.
    #[test]
    fn grouped_int_distinct_tiles_store_exact_records() {
        let groups: Vec<Option<i32>> = (0..60_000)
            .map(|i| (i % 17 != 0).then_some(i % 300 - 150))
            .collect();
        let d: Vec<Option<i64>> = (0..60_000)
            .map(|i| (i % 23 != 0).then_some(i64::from(i / 2) * 7_919 - 9_000))
            .collect();
        let word = |x: Option<i64>| x.map_or(0, i64::cast_unsigned);
        let mut expect = BTreeSet::new();
        for (g, d) in groups.iter().zip(&d) {
            for g in [Some(1), *g] {
                let flags = u64::from(g.is_none()) | (u64::from(d.is_none()) << 1);
                expect.insert(vec![word(g.map(i64::from)), word(*d), flags, 1]);
            }
        }
        let v: ArrayRef = Arc::new(Int64Array::from(d));
        let ones = vec![Some(1); groups.len()];
        let got = ingest_int_distinct(true, &[(&ones, &v), (&groups, &v)]);
        assert_eq!(got.into_values().flatten().collect::<BTreeSet<_>>(), expect);
    }

    /// Global signed and unsigned (above `i64::MAX`) integer distinct tiles
    /// with null args and duplicate runs store exactly `[arg, null_flag, 1]`.
    #[test]
    fn global_int_distinct_tiles_store_exact_records() {
        let mix = |i: u64| (i / 3).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let u: Vec<Option<u64>> = (0..60_000).map(|i| (i % 29 != 0).then(|| mix(i))).collect();
        let s: Vec<Option<i64>> = u.iter().map(|x| x.map(u64::cast_signed)).collect();
        let arrays: [ArrayRef; 2] = [
            Arc::new(UInt64Array::from(u.clone())),
            Arc::new(Int64Array::from(s)),
        ];
        let expect: BTreeSet<Vec<u64>> = u
            .iter()
            .map(|x| vec![x.unwrap_or(0), u64::from(x.is_none()), 1])
            .collect();
        assert!(expect.iter().any(|k| k[0] > i64::MAX.cast_unsigned()));
        let nulls = vec![None; u.len()];
        for v in &arrays {
            let got = ingest_int_distinct(false, &[(&nulls, v), (&nulls, v)]);
            let got: BTreeSet<_> = got.into_values().flatten().collect();
            assert_eq!(got, expect, "{}", v.data_type());
        }
    }

    /// All-valid grouped and global integer tiles take the all-valid fast
    /// paths and store the same per-partition records, multiplicities, and
    /// payloads as the masked paths, which the same rows take when one
    /// trailing null-arg row in its own tile gives the column a null buffer;
    /// that row adds exactly its one null record.
    #[test]
    fn all_valid_int_distinct_tiles_match_masked_tiles() {
        let rows = 0..i32::try_from(60 * TILE_ROWS).expect("rows");
        let groups: Vec<Option<i32>> = rows.clone().map(|i| Some(i % 300 - 150)).collect();
        let d: Vec<_> = rows
            .map(|i| Some(i64::from(i / 2) * 7_919 - 9_000))
            .collect();
        let masked_groups = [&groups[..], &[Some(1)]].concat();
        let all_valid: ArrayRef = Arc::new(Int64Array::from(d.clone()));
        let masked: ArrayRef = Arc::new(Int64Array::from([d, vec![None]].concat()));
        for (grouped, null_rec) in [(true, vec![1, 0, 2, 1]), (false, vec![0, 1, 1])] {
            let fast = ingest_int_distinct(grouped, &[(&groups, &all_valid)]);
            let mut slow = ingest_int_distinct(grouped, &[(&masked_groups, &masked)]);
            let nulls = slow.values().flatten().filter(|r| **r == null_rec).count();
            assert_eq!(nulls, 1, "grouped={grouped}");
            for recs in slow.values_mut() {
                recs.retain(|r| *r != null_rec);
            }
            assert_eq!(slow, fast, "grouped={grouped}");
        }
    }

    /// A worker's prepared lane storage charges the query pool: an ample pool
    /// charges the lanes on the first chunk and reuses them unchanged on the
    /// next, a pool that admits the opened worker but not its first lane
    /// decode refuses on the lane reservation, and dropping either worker
    /// settles the pool to zero.
    ///
    /// # Panics
    ///
    /// Panics if setup or an admitted ingest fails, or if a lane charge,
    /// refusal, or pool balance differs from the expectation.
    #[test]
    fn worker_lane_storage_charges_query_pool_on_first_use() {
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};

        let n = 2 * TILE_ROWS;
        let codes = PrimitiveArray::from_iter((0..n).map(|i| u32::from(i % 2 == 1)));
        let names = VarBinViewArray::from_iter_str(["alpha", "beta"]).into_array();
        let grp = DictArray::try_new(codes.into_array(), names).expect("dict");
        let k = PrimitiveArray::from_iter((0..n).map(|i| i64::try_from(i / 2 % 4).expect("k")));
        let cols = vec![grp.into_array(), k.into_array()];
        let chunk = StructArray::try_new(["grp", "k"].into(), cols, n, Validity::NonNullable)
            .expect("struct")
            .into_array();
        let spec = FusedDistinctSpec {
            group_cols: vec![(0, DataType::Utf8)],
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        };
        let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false).expect("layout"));
        let session = crate::oracle::vortex_scan::oracle_vortex_session();
        let mut ctx = session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let budget = plan_t1_budget(&layout, 16, 64, 1, &pool).expect("budget");
        let open = |pool: &Arc<dyn MemoryPool>| {
            let cancel = CancellationToken::new();
            EngineIngestWorker::try_new_with_budget(
                Arc::clone(&layout),
                0,
                16,
                1,
                budget,
                pool,
                cancel,
            )
            .expect("worker")
        };
        let lanes = |w: &EngineIngestWorker| -> usize {
            w.col_storages
                .iter()
                .map(PreparedLaneStorage::reserved_bytes)
                .sum()
        };
        let mut worker = open(&pool);
        let opened = pool.reserved();
        assert_eq!(lanes(&worker), 0);
        worker
            .consume_vortex_chunk(chunk.clone(), &session, &mut ctx)
            .expect("cold");
        let (charged, cold) = (lanes(&worker), pool.reserved());
        assert!(charged > 0 && cold >= opened + charged, "{charged} {cold}");
        worker
            .consume_vortex_chunk(chunk.clone(), &session, &mut ctx)
            .expect("warm");
        assert_eq!((lanes(&worker), pool.reserved()), (charged, cold));
        drop(worker);
        assert_eq!(pool.reserved(), 0);

        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(opened + charged - 1));
        let mut worker = open(&tight);
        let err = worker
            .consume_vortex_chunk(chunk, &session, &mut ctx)
            .expect_err("tight pool refuses the first lane decode");
        assert!(err.to_string().contains("DistinctPreparedLane[0]"), "{err}");
        drop(worker);
        assert_eq!(tight.reserved(), 0);
    }

    /// A worker on a pool far below the phase's worker storage backs off only
    /// through admitted openings: it keeps the fitted partition bits, never
    /// opens below the fitted multi-record minimum, and stores every distinct
    /// `(group, value)` record exactly once.
    ///
    /// # Panics
    ///
    /// Panics if planning, opening, ingest, or a geometry or record-count
    /// assertion fails.
    #[test]
    fn tight_pool_worker_opens_only_admitted_phase_geometry() {
        let spec = FusedDistinctSpec {
            group_cols: vec![(0, DataType::Int32)],
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        };
        let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false).expect("layout"));
        let desc = layout.fold.record.clone();
        let roomy: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let phase = plan_t1_budget(&layout, 1_000_000, 5_000_000, 1, &roomy).expect("phase");
        let floor = phase
            .admit_open_bytes(&desc, 0)
            .expect("multi-record floor");
        assert!(floor >= phase.min_open_bytes.max(T1_PHASE_MIN_BYTES));
        assert!(phase.worker_storage_bytes > 2 * floor, "{phase:?}");
        let region = crate::oracle::memory::RegionDepot::region_bytes;
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(region(floor) + (8 << 20)));
        let ballast =
            datafusion::execution::memory_pool::MemoryConsumer::new("ballast").register(&tight);
        ballast.try_grow(7 << 20).expect("ballast");
        let mut worker = EngineIngestWorker::try_new_with_budget(
            Arc::clone(&layout),
            0,
            1_000_000,
            1,
            phase,
            &tight,
            CancellationToken::new(),
        )
        .expect("tight worker");
        let opened = worker.t1_storage.0.len() * 8;
        assert!(
            opened >= floor && opened < phase.worker_storage_bytes,
            "{opened}"
        );
        assert_eq!(phase.admit_open_bytes(&desc, opened), Some(opened));
        drop(ballast);
        let n = 4_096_i64;
        let g: Vec<Option<i32>> = (0..n)
            .map(|i| Some(i32::try_from(i % 7).expect("g")))
            .collect();
        let v: ArrayRef = Arc::new(Int64Array::from(
            (0..n).map(|i| i % 1_000).collect::<Vec<_>>(),
        ));
        let schema = Arc::new(Schema::new(vec![
            Field::new("g", DataType::Int32, true),
            Field::new("v", DataType::Int64, true),
        ]));
        let cols: Vec<ArrayRef> = vec![Arc::new(Int32Array::from(g)), v];
        let batch = RecordBatch::try_new(schema, cols).expect("batch");
        worker.consume_arrow_batch(&batch).expect("ingest");
        let res = worker.finish().expect("finish");
        assert_eq!(res.pbits, phase.common_pbits);
        let unique: BTreeSet<(i64, i64)> = (0..n).map(|i| (i % 7, i % 1_000)).collect();
        assert_eq!(res.block_store.total_records(), unique.len());
        drop(res);
        assert_eq!(tight.reserved(), 0);
    }

    /// Recycling per-row and per-tile scratch across element lifetimes keeps
    /// the admitted allocation and empties it, so reuse never reallocates.
    ///
    /// # Panics
    ///
    /// Panics if the recycled buffer is not the original, emptied allocation.
    #[test]
    fn recycle_vec_keeps_allocation_across_lifetimes() {
        let row = String::from("row");
        let mut buf: Vec<&str> = Vec::with_capacity(16);
        buf.push(&row);
        let (ptr, cap) = (buf.as_ptr().cast::<u8>(), buf.capacity());
        let reused: Vec<&'static str> = super::recycle_vec(buf);
        assert!(reused.is_empty());
        assert_eq!(
            (reused.as_ptr().cast::<u8>(), reused.capacity()),
            (ptr, cap)
        );
    }
}
