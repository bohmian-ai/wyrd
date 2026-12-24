//! Prepared-lane ingestion into Phase-1 [`T1`] and [`BlockStore`] for fused
//! `COUNT(DISTINCT)` with ordinary aggregate riders.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering as AtomicOrdering;

use arrow::array::{ArrayRef, RecordBatch};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::DType;

use crate::engine::FoldDesc;
use crate::engine::block_store::BlockStore;
use crate::engine::distinct::{
    DistinctArg, RiderInput, SINGLE_ARG_PAIR_MAX_WORDS, emit_distinct_pairs,
    emit_distinct_pairs_prechecked, validate_distinct_emit_layout,
};
use crate::engine::resident::{T1StorageGuard, WorkerPartitions};
use crate::engine::t1::{
    T1, T1_PHASE_MIN_BYTES, T1CancelRegistration, T1PhasePlan, T1Plan, T1State, T1Writer,
};
use crate::fused::memory::FusedReservation;
use crate::resources::memory::{RegionDepot, TrackedReservation};
use crate::storage::dictionary::key::FingerprintKeys;
use crate::vortex_scan::prepared_lanes::dict::{
    PreparedDictLane, open_prepared_dict_lane_and_part,
};
use crate::vortex_scan::prepared_lanes::{
    PreparedLaneStorage, PreparedPrimitiveAny, TILE_ROWS, df_vortex_err,
};
use crate::vortex_scan::vector::peel_chunked_and_slice;

#[cfg(test)]
use self::grouped_int::PairEmitCounters;
use self::grouped_int::{CarryAdmission, RunState};
use super::extract::{
    ExtractCtx, ResolvedNumSlice, ResolvedTileCol, ResolvedTileCols, ResolvedValidity, TileColView,
    TileViews, extract_resolved_distinct_arg, extract_resolved_group_value,
    extract_resolved_rider_value, fold_resolved_rider_in_place, read_int_slice_word,
    resolved_col_rows_equal,
};
use super::merge::entry_runs::{self, EntryRunSet};
use super::plan::{
    DistinctEngineLayout, GroupRiderTable, TextPart, WorkerTextRegistry, distinct_dict_options,
};
use super::spec::DistinctValKind;

mod grouped_int;

use grouped_int::{try_ingest_dict_group_pairs, try_ingest_grouped_int_distinct_tile};

/// Completed worker ingest state handed off to the bounded `OwnerFold` merge.
pub(crate) struct WorkerIngestResult {
    /// Zero-based index of the worker that produced this result (matches
    /// `WorkerTextRegistry` upper `part_id` bits).
    pub(crate) worker_idx: usize,
    /// Spilled blocks plus the partition chains and live slots resident in
    /// the worker's suspended `T1`, read in place by the owner merge.
    pub(crate) partitions: WorkerPartitions,
    /// Bytes `partitions` retains: the spilled store's reservation plus the
    /// resident `T1` storage while it holds records.
    #[cfg(test)]
    pub(crate) partition_bytes: usize,
    /// Resident fingerprint runs pinned in place of complete dictionary
    /// domains' entries, folded by the plain distinct owner.
    pub(crate) entry_runs: EntryRunSet,
    /// Optional separated group-local ordinary rider accumulator table.
    pub(crate) group_riders: Option<GroupRiderTable>,
    /// Radix partition fanout exponent used by `T1` and `partitions`.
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
    #[cfg(test)]
    pub(crate) local_duplicate_hits: usize,
    /// Pairs emitted by `emit_distinct_pairs` (physical records retained/spilled).
    pub(crate) emitted_pairs: usize,
    /// Physical records pushed into `T1` after pre-`T1` duplicate collapse.
    #[cfg(test)]
    pub(crate) pushed_pairs: usize,
    /// Rider contributions (1 per qualifying row * non-rep riders).
    #[cfg(test)]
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
    /// Identities appended straight into `T1`'s pool without a table probe.
    #[cfg(test)]
    pub(crate) direct_appends: usize,
    /// Observed grouped-pair direct and physical push counters.
    #[cfg(test)]
    pub(crate) pair_emit: PairEmitCounters,
}

impl WorkerIngestResult {
    /// Visits partition `part`'s spilled and resident records, laid out by
    /// `desc`, as the owner merge reads them.
    ///
    /// # Errors
    ///
    /// Propagates `visitor` errors and resident storage/geometry mismatches.
    #[cfg(test)]
    pub(crate) fn visit_partition(
        &self,
        desc: &crate::engine::RecordDesc,
        part: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<std::ops::ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        use crate::engine::owner::PartitionInput as _;

        let cancel = crate::engine::topk::CancelFlag::new(CancellationToken::new());
        let workers = std::slice::from_ref(&self.partitions);
        crate::engine::resident::EnginePartitionInput::new(workers, desc, &cancel)
            .visit_partition(part, visitor)
    }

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

/// Successful tile ingestion route returned by [`ingest_tile_rows`].
enum TileRoute {
    /// Global single-column integer fast path.
    GlobalInteger,
    /// Grouped integer pair fast path.
    GroupedInteger,
    /// Dictionary-encoded group/distinct pair fast path.
    DictionaryPair,
    /// Generic row-by-row fallback loop.
    Generic,
}

/// Per-worker DISTINCT tile-route counts and timings (work diagnostics only).
#[derive(Default)]
struct DistinctTileWork {
    /// Original input rows completed via [`TileRoute::GlobalInteger`].
    global_integer_rows: u64,
    /// Original input rows completed via [`TileRoute::GroupedInteger`].
    grouped_integer_rows: u64,
    /// Original input rows completed via [`TileRoute::DictionaryPair`].
    dictionary_pair_rows: u64,
    /// Original input rows completed via [`TileRoute::Generic`].
    generic_rows: u64,
    /// Input rows whose separated group-local riders were accumulated.
    separated_rider_rows: u64,
    /// Elapsed nanoseconds spent decoding prepared columns into tile views.
    prepared_decode_ns: u64,
    /// Elapsed nanoseconds spent ingesting decoded tile views into `T1`.
    pair_ingest_ns: u64,
}

impl DistinctTileWork {
    /// Opens attribution state iff [`crate::diagnostics::work_diagnostics_enabled`].
    fn open() -> Option<Self> {
        crate::diagnostics::work_diagnostics_enabled().then(Self::default)
    }

    /// Accumulates one completed tile's route row count and phase timings.
    fn record_tile(&mut self, route: TileRoute, tile_len: usize, decode_ns: u64, ingest_ns: u64) {
        let rows = u64::try_from(tile_len).unwrap_or(u64::MAX);
        let bucket = match route {
            TileRoute::GlobalInteger => &mut self.global_integer_rows,
            TileRoute::GroupedInteger => &mut self.grouped_integer_rows,
            TileRoute::DictionaryPair => &mut self.dictionary_pair_rows,
            TileRoute::Generic => &mut self.generic_rows,
        };
        *bucket = bucket.saturating_add(rows);
        self.prepared_decode_ns = self.prepared_decode_ns.saturating_add(decode_ns);
        self.pair_ingest_ns = self.pair_ingest_ns.saturating_add(ingest_ns);
    }

    /// Emits one structured numeric summary under the current execution span.
    fn emit(self, worker_idx: usize) {
        tracing::info!(target: "bifrost_execution::distinct_tile_work", worker_idx, global_integer_rows = self.global_integer_rows, grouped_integer_rows = self.grouped_integer_rows, dictionary_pair_rows = self.dictionary_pair_rows, generic_rows = self.generic_rows, separated_rider_rows = self.separated_rider_rows, prepared_decode_ns = self.prepared_decode_ns, pair_ingest_ns = self.pair_ingest_ns, "distinct tile work");
    }
}

/// Returns elapsed nanoseconds since `start`, or `0` when disabled.
fn elapsed_ns(start: Option<std::time::Instant>) -> u64 {
    start.map_or(0, |t| {
        u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX)
    })
}

/// Ingests one tile via [`ingest_tile_rows`] and records route/time when enabled.
fn ingest_and_record_tile(
    sink: &mut TileIngestSink<'_>,
    views: TileViews<'_, '_>,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
    decode_ns: u64,
) -> DataFusionResult<()> {
    let start = sink.tile_work.is_some().then(std::time::Instant::now);
    let route = ingest_tile_rows(sink, views, tile_len, t1)?;
    if let Some(work) = sink.tile_work.as_mut() {
        work.record_tile(route, tile_len, decode_ns, elapsed_ns(start));
    }
    Ok(())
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
    carried_state: &'a mut RunState,
    const_col_mask: u64,
    carry_admission: CarryAdmission,
    identity_domains: bool,
    typed_pair_run: &'a mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
    pub(super) input_rows: &'a mut usize,
    pub(super) qualifying_rows: &'a mut usize,
    pub(super) emitted_pairs: &'a mut usize,
    pub(super) collapsed_duplicates: &'a mut usize,
    pub(super) rider_contributions: &'a mut usize,
    pub(super) full_string_fallback_rows: &'a mut usize,
    tile_work: &'a mut Option<DistinctTileWork>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) forced_composite_hash: Option<u64>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) forced_composite_hash_hits: &'a mut usize,
    #[cfg(any(test, feature = "test-support"))]
    dict_pair_rows: &'a mut usize,
    #[cfg(any(test, feature = "test-support"))]
    typed_pair_pushes: &'a mut usize,
    #[cfg(any(test, feature = "test-support"))]
    dict_int_pushes: &'a mut usize,
    #[cfg(test)]
    pub(super) pair_emit: &'a mut PairEmitCounters,
}

/// Closes any open carried pair on worker `$w` through the shared
/// [`grouped_int::close_carry_record`] owner with cancellation polling.
macro_rules! close_worker_carry {
    ($w:ident, $t1:expr) => {
        grouped_int::close_carry_record(
            &$w.carried_pair,
            $w.layout.fold.record.words(),
            &mut $w.carried_key,
            &mut $w.carried_state,
            |rec| {
                $t1.writer(Some($w.cancel_reg.flag()))
                    .push(rec, &mut $w.block_store)?;
                #[cfg(test)]
                {
                    $w.pair_emit.physical_t1_pushes += 1;
                }
                Ok(())
            },
        )
    };
}

/// Accumulates `T1::fixed_push_calls()` into `pair_emit.physical_t1_pushes`,
/// then suspends `$t1` on worker `$w`.
macro_rules! suspend_worker_t1 {
    ($w:ident, $t1:expr) => {{
        #[cfg(test)]
        {
            $w.pair_emit.physical_t1_pushes += $t1.fixed_push_calls();
            $w.pair_emit.appender_opens += $t1.appender_opens();
            $w.pair_emit.appender_records += $t1.appender_records();
        }
        $t1.suspend()
    }};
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
            carried_state: &mut $w.carried_state,
            const_col_mask: 0,
            carry_admission: CarryAdmission::default(),
            identity_domains: $w.identity_domains,
            typed_pair_run: &mut $w.typed_pair_run,
            input_rows: &mut $w.input_rows,
            qualifying_rows: &mut $w.qualifying_rows,
            emitted_pairs: &mut $w.emitted_pairs,
            collapsed_duplicates: &mut $w.collapsed_duplicates,
            rider_contributions: &mut $w.rider_contributions,
            full_string_fallback_rows: &mut $w.full_string_fallback_rows,
            tile_work: &mut $w.tile_work,
            #[cfg(any(test, feature = "test-support"))]
            forced_composite_hash: $w.forced_composite_hash,
            #[cfg(any(test, feature = "test-support"))]
            forced_composite_hash_hits: &mut $w.forced_composite_hash_hits,
            #[cfg(any(test, feature = "test-support"))]
            dict_pair_rows: &mut $w.dict_pair_rows,
            #[cfg(any(test, feature = "test-support"))]
            typed_pair_pushes: &mut $w.typed_pair_pushes,
            #[cfg(any(test, feature = "test-support"))]
            dict_int_pushes: &mut $w.dict_int_pushes,
            #[cfg(test)]
            pair_emit: &mut $w.pair_emit,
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
    let per_worker_grant = T1Plan::per_worker_grant(pool, workers);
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
    cancel_reg: T1CancelRegistration,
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
    /// Whether complete dictionary domains take resident fingerprint runs or
    /// direct identity appends ([`entry_runs::admits`]).
    identity_domains: bool,
    /// Resident fingerprint runs pinned for the owner phase, each once.
    entry_runs: EntryRunSet,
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
    carried_state: RunState,
    /// Last pair a typed pair tile pushed, retained across compatible tiles
    /// so a run crossing a tile boundary is not pushed twice.
    typed_pair_run: Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
    input_rows: usize,
    qualifying_rows: usize,
    emitted_pairs: usize,
    collapsed_duplicates: usize,
    rider_contributions: usize,
    pub(crate) prepared_tiles_consumed: usize,
    pub(crate) hashes_computed: usize,
    pub(crate) generic_decode_spans: usize,
    pub(crate) full_string_fallback_rows: usize,
    tile_work: Option<DistinctTileWork>,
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
    /// Rows ingested through `grouped_int::TypedPairTile` instead of generic extraction.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) dict_pair_rows: usize,
    /// Pairs `grouped_int::TypedPairTile` pushed into `T1`.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) typed_pair_pushes: usize,
    /// Pairs the single-dictionary integer-argument loop pushed into `T1`.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) dict_int_pushes: usize,
    /// Identities appended straight into `T1`'s pool without a table probe.
    #[cfg(test)]
    direct_appends: usize,
    #[cfg(test)]
    pair_emit: PairEmitCounters,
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
        let t1 = crate::fused::test_support::run_in_worker_setup_scope(|| {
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

        let res = |n| FusedReservation::new(format!("{n}[{worker_idx}]"), pool);
        let needed_cols = grouped_int::collect_needed_cols(&layout);
        let col_storages = (0..needed_cols.len())
            .map(|_| PreparedLaneStorage::new(Some(res("DistinctPreparedLane"))))
            .collect::<Vec<_>>();

        let worker_u32 = u32::try_from(worker_idx)
            .map_err(|_| DataFusionError::Execution("worker index exceeds u32".to_owned()))?;
        let col_pos = grouped_int::resolve_col_positions(&layout, &needed_cols)?;
        let (scratch_res, mut scratch) =
            WorkerScratch::admit(&layout, needed_cols.len(), worker_idx, pool)?;
        let identity_domains = entry_runs::admits(&layout, pbits)
            && global_text_pair_template(&layout.fold, &mut scratch.pair)
                == Some(([0, 0, 1, 0], 3));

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
            carried_state: RunState::Closed,
            typed_pair_run: None,
            layout,
            worker_idx,
            pool: Arc::clone(pool),
            cancel_reg: T1CancelRegistration::new(cancel.clone()),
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
            identity_domains,
            entry_runs: EntryRunSet::new(format!("DistinctEntryRuns[{worker_idx}]"), pool),
            group_riders,
            text_reg: WorkerTextRegistry::new(worker_u32),
            text_res: res("DistinctText"),
            span_fallback_res: res("DistinctSpanFallback"),
            partial_arg_reps: HashMap::new(),
            input_rows: 0,
            qualifying_rows: 0,
            emitted_pairs: 0,
            collapsed_duplicates: 0,
            rider_contributions: 0,
            prepared_tiles_consumed: 0,
            hashes_computed: 0,
            generic_decode_spans: 0,
            full_string_fallback_rows: 0,
            tile_work: DistinctTileWork::open(),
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
            #[cfg(any(test, feature = "test-support"))]
            typed_pair_pushes: 0,
            #[cfg(any(test, feature = "test-support"))]
            dict_int_pushes: 0,
            #[cfg(test)]
            direct_appends: 0,
            #[cfg(test)]
            pair_emit: PairEmitCounters::default(),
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
    /// [`PreparedDictBinding`](crate::vortex_scan::prepared_lanes::dict::PreparedDictBinding)
    /// without decoding per-row codes or text bytes.
    ///
    /// On an identity layout ([`entry_runs::admits`]) a resident front-coded
    /// dictionary instead pins its
    /// [`FingerprintRuns`](crate::storage::dictionary::cache::FingerprintRuns) for
    /// the owner phase, building them on the dictionary's first such use, so
    /// a warm domain touches neither `T1` nor its entries; a run this worker
    /// already pinned is not pinned again. Raw values read straight from the
    /// full-domain layout carry no segment identity, so their dictionary is
    /// the one located by that layout (`values.dictionary`): its resident
    /// runs slot is checked before any fingerprint table is resolved or
    /// rebuilt, so the runs outlive the table's eviction. Values without a
    /// located dictionary, and a table or runs the ledger refuses, keep the
    /// ordinary `T1` ingestion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, OOM, or dictionary binding failure.
    ///
    /// # Panics
    ///
    /// Never panics.
    pub(crate) async fn ingest_full_dict_domain_values(
        &mut self,
        values: &super::FullDictValues,
        row_count: usize,
        is_front_coded: bool,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        let values_arr = &values.array;
        let entry = if is_front_coded && self.layout.fp_keys == FingerprintKeys::process() {
            match crate::vortex_scan::try_resolve_front_coded_fingerprints(values_arr, ctx)? {
                Some(entry) => Some(entry),
                None => match values.dictionary.as_ref().filter(|_| self.identity_domains) {
                    Some(dictionary) => {
                        if let Some(runs) = dictionary.resident_runs() {
                            return self.pin_domain_runs(runs, row_count);
                        }
                        Some(dictionary.fingerprints(values_arr, ctx, &self.cancel)?)
                    }
                    None => None,
                },
            }
        } else {
            None
        };
        if let Some(entry) = entry {
            if self.identity_domains
                && let Some(runs) = entry.resident_fingerprint_runs(&self.cancel).await?
            {
                return self.pin_domain_runs(runs, row_count);
            }
            let table = &entry.table;
            return self.push_dict_fingerprints_into_t1(
                DictFingerprintDomain {
                    fps: &table.fingerprints,
                    dict_len: table.len(),
                    hashed: 0,
                },
                row_count,
                |code| table.is_valid(code),
            );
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
        let binding =
            crate::vortex_scan::prepared_lanes::dict::PreparedDictBinding::from_values_array(
                values_arr, opts, ctx,
            )?;
        self.push_dict_fingerprints_into_t1(
            DictFingerprintDomain {
                fps: binding.fingerprints_slice().unwrap_or_default(),
                dict_len: binding.dict_len(),
                hashed: binding.hashed_fingerprints(),
            },
            row_count,
            |code| binding.is_valid(code),
        )
    }

    /// Pins `dictionary`'s already-resident [`FingerprintRuns`] directly when
    /// this worker runs in identity-domain mode with process fingerprint keys,
    /// returning `Ok(true)` so the caller skips reading the dictionary values
    /// segment completely.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if pinning the resident runs is refused.
    pub(crate) fn try_pin_resident_domain_runs(
        &mut self,
        dictionary: &crate::vortex_scan::FullDomainDictionary,
        row_count: usize,
    ) -> DataFusionResult<bool> {
        if !self.identity_domains || self.layout.fp_keys != FingerprintKeys::process() {
            return Ok(false);
        }
        let Some(runs) = dictionary.resident_runs() else {
            return Ok(false);
        };
        self.pin_domain_runs(runs, row_count)?;
        Ok(true)
    }

    /// Consumes a full-domain slice of `row_count` rows as its dictionary's
    /// resident `runs`, pinning them for the owner phase instead of touching
    /// `T1` or the entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if pinning the runs is refused.
    fn pin_domain_runs(
        &mut self,
        runs: Arc<crate::storage::dictionary::cache::FingerprintRuns>,
        row_count: usize,
    ) -> DataFusionResult<()> {
        self.input_rows += row_count;
        self.prepared_tiles_consumed += 1;
        self.qualifying_rows += runs.len();
        self.entry_runs.pin(runs)
    }

    /// Pushes every non-null entry of the full dictionary `domain` directly
    /// into `T1`, one pair per entry, counting only the `domain.hashed`
    /// fingerprints the caller's binding actually computed (`0` when they
    /// were borrowed from a shared cache entry).
    ///
    /// An admitted identity layout ([`entry_runs::admits`]) appends each entry
    /// as `[lo, hi, 1]` straight into `T1`'s pool through
    /// [`T1Writer::append_identity`], never probing the table; another
    /// layout whose pair is the fixed global text identity (see
    /// [`global_text_pair_template`]) stores each entry as one constant-width
    /// record through [`T1Writer::push_fixed`]; any other layout emits through
    /// [`emit_distinct_pairs`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, a valid entry without a
    /// fingerprint, or `T1` insertion failure.
    ///
    /// # Panics
    ///
    /// Never panics.
    fn push_dict_fingerprints_into_t1(
        &mut self,
        domain: DictFingerprintDomain<'_>,
        row_count: usize,
        is_valid: impl Fn(u32) -> bool,
    ) -> DataFusionResult<()> {
        self.input_rows += row_count;
        self.prepared_tiles_consumed += 1;
        self.hashes_computed += domain.hashed;
        let Some(state) = self.t1_state.take() else {
            return Err(DataFusionError::Internal("missing T1State".to_owned()));
        };
        let mut t1 = T1::resume(&mut self.t1_storage.0, &self.layout.fold.record, state)?;
        close_worker_carry!(self, t1)?;
        let template = global_text_pair_template(&self.layout.fold, &mut self.scratch_pair);
        let res = crate::fused::worker_span::run_in_worker_hot_loop_scope(|| {
            let cancel_flag = self.cancel_reg.flag();
            let bs = &mut self.block_store;
            if self.identity_domains {
                let mut t1 = t1.identity_writer(Some(cancel_flag))?;
                let pushed = domain
                    .for_each_valid(&self.cancel, is_valid, |fp| t1.append_identity(fp, bs))?;
                self.qualifying_rows += pushed;
                self.emitted_pairs += pushed;
                #[cfg(test)]
                {
                    self.direct_appends += pushed;
                }
                return Ok(());
            }
            let mut t1 = t1.writer(Some(cancel_flag));
            if let Some(([_, _, w2, w3], words)) = template {
                let pushed = if words == 3 {
                    domain.for_each_valid(&self.cancel, is_valid, |[lo, hi]| {
                        t1.push_fixed([lo, hi, w2], bs)
                    })?
                } else {
                    domain.for_each_valid(&self.cancel, is_valid, |[lo, hi]| {
                        t1.push_fixed([lo, hi, w2, w3], bs)
                    })?
                };
                self.qualifying_rows += pushed;
                self.emitted_pairs += pushed;
                return Ok(());
            }
            let (fold, scratch_pair) = (&self.layout.fold, &mut self.scratch_pair);
            let mut emitted = 0_usize;
            let qualifying = domain.for_each_valid(&self.cancel, is_valid, |fp| {
                let arg = [DistinctArg {
                    words: &fp,
                    is_null: false,
                }];
                emit_distinct_pairs(
                    fold,
                    &[],
                    0,
                    &arg,
                    &RiderInput::empty(),
                    scratch_pair,
                    |rec| {
                        emitted += 1;
                        t1.push(rec, bs)
                    },
                )
            });
            self.emitted_pairs += emitted;
            self.qualifying_rows += qualifying?;
            Ok(())
        });
        self.t1_state = Some(suspend_worker_t1!(self, t1));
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
            self.consume_leaf_span(leaf, base_off, base_len, ctx)?;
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
        let need_partial_rep =
            sink.layout.spec.output_mode.is_partial() && sink.layout.has_bytes_distinct;
        sink.const_col_mask = grouped_int::arrow_const_col_mask(batch, &self.needed_cols);
        sink.carry_admission =
            CarryAdmission::evaluate(sink.layout, sink.identity_domains, need_partial_rep);
        let res = crate::fused::worker_span::run_in_worker_hot_loop_scope(|| {
            let cancel_flag = self.cancel_reg.flag();
            let mut t1 = t1.writer(Some(cancel_flag));
            let mut row_off = 0_usize;
            while row_off < num_rows {
                if cancel_flag.load(AtomicOrdering::Acquire) {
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
                ingest_and_record_tile(&mut sink, TileViews::Slice(&cols), tile_len, &mut t1, 0)?;
                row_off += tile_len;
            }
            flush_carried_pair(&mut sink, &mut t1)
        });
        self.t1_state = Some(suspend_worker_t1!(self, t1));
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
        let sub_spans =
            grouped_int::collect_leaf_sub_spans(&struct_arr, &self.needed_cols, base_len);
        for (sub_off, sub_len) in sub_spans {
            let sub_ancestor_val = if sub_off == 0 && sub_len == base_len {
                parent_val.clone()
            } else {
                crate::vortex_scan::vector::slice_validity(&parent_val, sub_off, sub_len)?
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

            let (prepared_cols, const_col_mask) =
                self.prepare_sub_span_cols(&struct_arr, sub_off, sub_len, &ancestors, ctx)?;
            self.ingest_prepared_sub_span(
                &prepared_cols,
                sub_len,
                ancestor_mask.as_ref(),
                const_col_mask,
            )?;
            drop(prepared_cols);
            self.span_fallback_res.sync_exact(0)?;
        }
        Ok(())
    }

    /// Prepares all needed columns of `struct_arr` over `sub_off..sub_off+sub_len`
    /// and returns their exact O(1) constant-column bitmask.
    ///
    /// # Errors
    ///
    /// Propagates field-peeling and column-preparation errors.
    fn prepare_sub_span_cols(
        &mut self,
        struct_arr: &vortex::array::arrays::StructArray,
        sub_off: usize,
        sub_len: usize,
        ancestors: &[Validity],
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<(Vec<SpanCol>, u64)> {
        let mut prepared_cols = Vec::with_capacity(self.needed_cols.len());
        let mut const_col_mask = 0_u64;
        for idx in 0..self.needed_cols.len() {
            let col_idx = self.needed_cols[idx];
            let peeled_field =
                peel_single_field_span(struct_arr.unmasked_field(col_idx), sub_off, sub_len)?;
            if idx < 64 && grouped_int::span_col_is_constant(&peeled_field, ancestors) {
                const_col_mask |= 1_u64 << idx;
            }
            prepared_cols.push(self.prepare_span_col(col_idx, &peeled_field, ancestors, ctx)?);
        }
        Ok((prepared_cols, const_col_mask))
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
                self.try_open_dict_col(field_arr, ancestors, is_bytes_group_key, ctx)?
        {
            return Ok(dict_col);
        }

        let unwrapped = crate::vortex_scan::vector::unwrap_prim_extension(
            crate::vortex_scan::vector::unwrap_shared(field_arr.clone()),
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
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<SpanCol>> {
        let Some((lane, text_part, is_front_coded)) = open_prepared_dict_lane_and_part(
            field_arr,
            ancestors,
            self.layout.fp_keys,
            &self.pool,
            &self.cancel,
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
        const_col_mask: u64,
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
        sink.const_col_mask = const_col_mask;
        sink.carry_admission =
            CarryAdmission::evaluate(sink.layout, sink.identity_domains, need_partial_rep);
        let res = crate::fused::worker_span::run_in_worker_hot_loop_scope(|| {
            let cancel_flag = self.cancel_reg.flag();
            let mut t1 = t1.writer(Some(cancel_flag));
            let mut tile_off = 0_usize;
            while tile_off < sub_len {
                if cancel_flag.load(AtomicOrdering::Acquire) {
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
            flush_carried_pair(&mut sink, &mut t1)
        });
        self.t1_state = Some(suspend_worker_t1!(self, t1));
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

    /// Pushes the carried pair into `T1`, then retains `T1`'s partition
    /// chains and live table slots in place beside the spilled
    /// `block_store` and transfers ownership of all retained state into
    /// [`WorkerIngestResult`]; the owner merge reads both without a drain.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] once the query is cancelled,
    /// and propagates a failed carried-pair push.
    pub(crate) fn finish(mut self) -> DataFusionResult<WorkerIngestResult> {
        if self.cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let state = self
            .t1_state
            .take()
            .ok_or_else(|| DataFusionError::Internal("missing T1State on finish".to_owned()))?;
        let mut t1 = T1::resume(&mut self.t1_storage.0, &self.layout.fold.record, state)?;
        close_worker_carry!(self, t1)?;
        let state = suspend_worker_t1!(self, t1);
        #[cfg(test)]
        let spilled_bytes = self.block_store.reserved_bytes();
        let spilled = self.block_store.total_records();
        let storage = T1StorageGuard {
            buf: std::mem::take(&mut self.t1_storage.0),
            res: self.t1_res,
            region: Arc::clone(&self.t1_storage.1),
        };
        #[cfg(test)]
        let resident_bytes = storage.buf.capacity() * size_of::<u64>();
        let partitions = WorkerPartitions::retain(
            self.block_store,
            storage,
            state,
            &self.layout.fold.record,
            &self.cancel,
        )?;
        let resident = usize::try_from(partitions.resident_records()).unwrap_or(usize::MAX);
        let emitted_pairs = spilled.saturating_add(resident);
        #[cfg(test)]
        let local_duplicate_hits = self
            .emitted_pairs
            .saturating_add(self.collapsed_duplicates)
            .saturating_sub(emitted_pairs);
        #[cfg(test)]
        let partition_bytes = spilled_bytes + if resident > 0 { resident_bytes } else { 0 };
        if let Some(work) = self.tile_work.take() {
            work.emit(self.worker_idx);
        }

        Ok(WorkerIngestResult {
            worker_idx: self.worker_idx,
            partitions,
            #[cfg(test)]
            partition_bytes,
            entry_runs: self.entry_runs,
            group_riders: self.group_riders,
            pbits: self.pbits,
            text_parts: self.text_reg.into_parts(),
            text_res: self.text_res,
            partial_arg_reps: self.partial_arg_reps,
            input_rows: self.input_rows,
            qualifying_rows: self.qualifying_rows,
            #[cfg(test)]
            local_duplicate_hits,
            emitted_pairs,
            #[cfg(test)]
            pushed_pairs: self.emitted_pairs,
            #[cfg(test)]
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
            #[cfg(test)]
            direct_appends: self.direct_appends,
            #[cfg(test)]
            pair_emit: self.pair_emit,
        })
    }
}

/// Full-dictionary fingerprint domain of one dictionary slice: per-code
/// fingerprints for codes `0..dict_len` and the number of them its binding
/// hashed for this slice.
struct DictFingerprintDomain<'a> {
    /// Per-code `[lo, hi]` fingerprints; a valid code past the end has none.
    fps: &'a [[u64; 2]],
    /// Dictionary entries in the domain, valid or not.
    dict_len: usize,
    /// Fingerprints computed rather than borrowed from a shared cache entry.
    hashed: usize,
}

impl DictFingerprintDomain<'_> {
    /// Calls `visit` with the fingerprint of every code in `0..dict_len` that
    /// `is_valid` admits, in code order, polling `cancel` every
    /// [`TILE_ROWS`] codes, and returns the number of codes visited. Null
    /// entries are skipped, so an entry no row can reference as a value is
    /// never visited.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or when a valid
    /// code has no fingerprint, and propagates any `visit` error.
    fn for_each_valid(
        &self,
        cancel: &CancellationToken,
        is_valid: impl Fn(u32) -> bool,
        mut visit: impl FnMut([u64; 2]) -> DataFusionResult<()>,
    ) -> DataFusionResult<usize> {
        let mut visited = 0_usize;
        for code in 0..self.dict_len {
            if code % TILE_ROWS == 0 && cancel.is_cancelled() {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if !is_valid(u32::try_from(code).unwrap_or(u32::MAX)) {
                continue;
            }
            let Some(&fp) = self.fps.get(code) else {
                return Err(DataFusionError::Execution(format!(
                    "full-dict code {code} missing fp"
                )));
            };
            visit(fp)?;
            visited += 1;
        }
        Ok(visited)
    }
}

/// Returns the fixed pair record of a global, single-argument, rider-free
/// 128-bit distinct layout and its width: flagged `[fp_lo, fp_hi, flags,
/// sentinel]` (`4`) or entry identity `[fp_lo, fp_hi, sentinel, 0]` (`3`);
/// `None` for any other layout.
///
/// The template is the record [`emit_distinct_pairs`] writes for a zero
/// non-null argument. With no group words and one tag the argument occupies
/// words `0..2` and nothing else in the record depends on its value, so
/// substituting a fingerprint into those words reproduces the generic
/// record exactly.
fn global_text_pair_template(
    fold: &FoldDesc,
    scratch_pair: &mut [u64],
) -> Option<([u64; 4], usize)> {
    let distinct = fold.distinct.as_ref()?;
    if distinct.group_words != 0 || distinct.tags != 1 || distinct.argument_words != 2 {
        return None;
    }
    let mut template = None;
    let arg = [DistinctArg {
        words: &[0, 0],
        is_null: false,
    }];
    emit_distinct_pairs(
        fold,
        &[],
        0,
        &arg,
        &RiderInput::empty(),
        scratch_pair,
        |rec| {
            template = match *rec {
                [lo, hi, w2] => Some(([lo, hi, w2, 0], 3)),
                [lo, hi, w2, w3] => Some(([lo, hi, w2, w3], 4)),
                _ => None,
            };
            Ok(())
        },
    )
    .ok()?;
    template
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
/// Returns the exact number of physical records emitted into `t1`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `t1` insertion fails.
fn push_collapsed_args(
    tile_len: usize,
    value_at: impl Fn(usize) -> Option<u64>,
    t1: &mut T1Writer<'_, '_>,
    bs: &mut BlockStore,
) -> DataFusionResult<usize> {
    let mut buf = [0_u64; TILE_ROWS];
    let (mut n, mut emitted, mut prev, mut null_emitted) = (0, 0_usize, None, false);
    for row in 0..tile_len {
        match value_at(row) {
            Some(v) if prev != Some(v) => {
                if n == buf.len() {
                    t1.push_args3(&buf, bs)?;
                    emitted += n;
                    n = 0;
                }
                (prev, buf[n], n) = (Some(v), v, n + 1);
            }
            None if !null_emitted => {
                t1.push(&[0, 1, 1], bs)?;
                emitted += 1;
                null_emitted = true;
            }
            _ => {}
        }
    }
    t1.push_args3(&buf[..n], bs)?;
    Ok(emitted + n)
}

/// Pushes an all-valid numeric slice of global integer distinct values into `t1`
/// with adjacent duplicate collapse, returning `Ok(Some(emitted))` or `Ok(None)`
/// to fall back. Signed `PrimU64` values above `i64::MAX` are SQL `NULL`.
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
) -> DataFusionResult<Option<usize>> {
    let s = i64::cast_unsigned;
    let emitted = match values {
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
            return Ok(None);
        }
    }?;
    Ok(Some(emitted))
}

/// Pushes a partially-valid numeric slice of global integer distinct values
/// with adjacent duplicate collapse and at-most-once null emission, returning
/// `Ok(Some(emitted))` or `Ok(None)` to fall back.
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
) -> DataFusionResult<Option<usize>> {
    let signed_prim_u64 = match values {
        ResolvedNumSlice::F32(_) | ResolvedNumSlice::F64(_) => return Ok(None),
        ResolvedNumSlice::ArrowU64(_) if signed => return Ok(None),
        ResolvedNumSlice::PrimU64(_) if signed => true,
        _ => false,
    };
    let value_at = |row| {
        let u = read_int_slice_word(values, row);
        (validity.is_valid(row) && !(signed_prim_u64 && i64::try_from(u).is_err())).then_some(u)
    };
    let emitted = push_collapsed_args(tile_len, value_at, t1, block_store)?;
    Ok(Some(emitted))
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
    let emitted = match validity {
        ResolvedValidity::AllValid => {
            push_global_int_all_valid(values, tile_len, signed, t1, sink.block_store)?
        }
        ResolvedValidity::AllNull => {
            if tile_len > 0 {
                t1.push(&[0, 1, 1], sink.block_store)?;
                Some(1)
            } else {
                Some(0)
            }
        }
        other => push_global_int_masked(values, other, tile_len, signed, t1, sink.block_store)?,
    };
    if let Some(emitted_records) = emitted {
        *sink.input_rows += tile_len;
        *sink.qualifying_rows += tile_len;
        *sink.emitted_pairs += emitted_records;
        *sink.collapsed_duplicates += tile_len.saturating_sub(emitted_records);
        return Ok(true);
    }
    Ok(false)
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
            return Err(crate::engine::distinct::non_null_layout_violation());
        }
        None => arg_and_flags_dst[arg_words..].fill(0),
    }
    if rider_null_seen {
        crate::engine::set_record_null_seen(pair_desc, carried);
    }
    *sink.emitted_pairs += 1;
    *has_carried = true;
    Ok(())
}

/// Folds riders for `row` directly into `carried[..pair_rw]` in place without
/// constructing or copying intermediate pair records.
fn fold_adjacent_riders_into_carried(
    layout: &DistinctEngineLayout,
    rider_v_pos: &[Option<usize>],
    resolved: &ResolvedTileCols<'_>,
    row: usize,
    all_count_star: bool,
    carried: &mut [u64],
) -> DataFusionResult<()> {
    let pair_desc = &layout.fold.record;
    let key_w = pair_desc.key_words;
    if all_count_star {
        for rider in layout.carried_riders() {
            carried[key_w + rider.rider_word_off] =
                carried[key_w + rider.rider_word_off].wrapping_add(1);
        }
        return Ok(());
    }
    let v_off = pair_desc.validity.expect("validity when riders > 0");
    let mut rider_null_seen = false;
    for (r_idx, rider) in layout.carried_riders().iter().enumerate() {
        let v_word_idx = v_off + (rider.valid_bit / 64);
        let v_bit_mask = 1_u64 << (rider.valid_bit % 64);
        let d_valid = (carried[v_word_idx] & v_bit_mask) != 0;
        let col = rider_v_pos[r_idx].map(|v_pos| resolved.get(v_pos));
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
        crate::engine::set_record_null_seen(pair_desc, carried);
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

/// Flushes any open carried grouped-integer run in `sink` to `t1`, selecting
/// the fixed-width [`T1Writer::push_fixed`] path for widths `3..=8` and
/// clearing carry state only after acceptance.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `t1` insertion fails.
fn flush_carried_pair(
    sink: &mut TileIngestSink<'_>,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    grouped_int::flush_carried_pair_dispatch(sink, t1)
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
) -> DataFusionResult<TileRoute> {
    if try_ingest_global_int_distinct_tile(sink, views, tile_len, t1)? {
        return Ok(TileRoute::GlobalInteger);
    }
    let resolved = ResolvedTileCols::resolve(views, tile_len);
    if sink.group_riders.is_some() {
        ingest_separated_group_riders(sink, &resolved, tile_len)?;
        if let Some(work) = sink.tile_work.as_mut() {
            let rows = u64::try_from(tile_len).unwrap_or(u64::MAX);
            work.separated_rider_rows = work.separated_rider_rows.saturating_add(rows);
        }
    }
    if try_ingest_grouped_int_distinct_tile(sink, &resolved, tile_len, t1)? {
        return Ok(TileRoute::GroupedInteger);
    }
    let need_partial_rep =
        sink.layout.spec.output_mode.is_partial() && sink.layout.has_bytes_distinct;
    if try_ingest_dict_group_pairs(sink, &resolved, need_partial_rep, tile_len, t1)? {
        return Ok(TileRoute::DictionaryPair);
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
            .all(|r| matches!(r.kind, crate::fused::merge::RiderKind::CountStar));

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
                    sink.layout,
                    sink.rider_v_pos,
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
    Ok(TileRoute::Generic)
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
    let decode_start = sink.tile_work.is_some().then(std::time::Instant::now);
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
        ingest_and_record_tile(
            sink,
            TileViews::Stack(&stack_views[..num_cols]),
            tile_len,
            t1,
            elapsed_ns(decode_start),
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
        ingest_and_record_tile(
            sink,
            TileViews::Slice(&decoded_views),
            tile_len,
            t1,
            elapsed_ns(decode_start),
        )?;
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
    /// Reserves [`Self::heap_bytes`] from `pool` and allocates worker scratch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `pool` refuses the reservation or
    /// scratch allocation fails.
    fn admit(
        layout: &DistinctEngineLayout,
        num_cols: usize,
        worker_idx: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<(FusedReservation, Self)> {
        let mut res = FusedReservation::new(format!("DistinctWorkerScratch[{worker_idx}]"), pool);
        res.try_grow(Self::heap_bytes(layout, num_cols))?;
        Ok((res, Self::try_new(layout, num_cols)?))
    }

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
mod c1_tests;
