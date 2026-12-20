// ============================================================================
// Engine-backed Pass 2 (`T1` + `BlockStore` + parallel `OwnerFold`)
// ============================================================================

use datafusion::common::stats::Precision;
use vortex::array::arrays::{DictArray, Extension};
use vortex::mask::Mask;

use crate::engine::block_store::{BlockStore, SlabDepot};
use crate::engine::front_light::detect_host_machine_facts;
use crate::storage::dictionary::key::{FingerprintKeys, fp128_bytes};
use crate::engine::key::CodeRepresentative;
use crate::engine::owner::PartitionInput as _;
use crate::engine::owner::{fold_one_round_with_recovery_reusing, owned_result_records};
use crate::engine::region::{GroupKeyKind, OwnerPlan, OwnerRegion, ResultForm};
use crate::engine::resident::{EnginePartitionInput, T1StorageGuard, WorkerPartitions};
use crate::engine::t1::{T1, T1PhasePlan, T1Plan};
use crate::engine::topk::{
    CancelFlag, KeyComponent, KeyTieCmp, KeyWordOrder, check_cancel, compare_keys,
};
use crate::engine::{
    MINCODE_NONE, MOVING_BIT, RecordDesc, SlotKind, record_valid, set_record_valid,
};
use crate::fused::distinct_exec::plan::{
    TextPart, WorkerTextRegistry, with_resolved_rep_bytes,
};
use crate::resources::memory::TrackedReservation;
use crate::vortex_scan::extract_front_coded_fingerprints;
use crate::vortex_scan::prepared_lanes::dict::PreparedDictBinding;
use crate::vortex_scan::prepared_lanes::dict::open_prepared_dict_lane_and_part;

/// Maximum logical `GROUP BY` columns supported in one 64-bit `flags_word`.
const MAX_ENGINE_PASS2_GROUP_COLS: usize = 64;

/// Maximum stack-allocated engine record stride (`u64` words) avoiding per-row
/// heap scratch in the common case (`<= 128` words covers 64 group keys + riders).
const INLINE_RECORD_WORDS: usize = 128;

/// Physical family of a group key column stored in an engine Pass-2 record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EngineGroupKind {
    /// Signed integer or temporal column sign-extended to `i64` (`1` word).
    SignedI64,
    /// Unsigned integer column zero-extended to `u64` (`1` word).
    UnsignedU64,
    /// Boolean stored as `0` / `1` (`1` word).
    Boolean,
    /// UTF-8 or binary string stored as `[fp_lo, fp_hi]` (`2` words) plus a
    /// [`SlotKind::MinCode`] representative word.
    Bytes,
}

impl EngineGroupKind {
    /// Classifies an Arrow data type into [`EngineGroupKind`], returning `None`
    /// for unsupported types.
    fn from_data_type(dt: &DataType) -> Option<Self> {
        let logical = match dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
            other => other,
        };
        match logical {
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _) => Some(Self::SignedI64),
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                Some(Self::UnsignedU64)
            }
            DataType::Boolean => Some(Self::Boolean),
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => Some(Self::Bytes),
            _ => None,
        }
    }

    /// Returns the `KeyWordOrder` used by `KeyTieCmp` for tie breaking.
    #[inline]
    const fn word_order(self) -> KeyWordOrder {
        match self {
            Self::SignedI64 => KeyWordOrder::SignedI64,
            Self::UnsignedU64 | Self::Boolean => KeyWordOrder::UnsignedU64,
            Self::Bytes => KeyWordOrder::Fingerprint128,
        }
    }
}

/// Engine key metadata for one original `GROUP BY` position in `spec`.
#[derive(Clone, Copy, Debug)]
struct EngineGroupColInfo {
    orig_pos: usize,
    scan_col: usize,
    kind: EngineGroupKind,
    key_word: usize,
    null_bit: u16,
}

/// Physical slot mapping for one ordinary rider aggregate in engine Pass 2.
#[derive(Clone, Debug)]
struct EngineRiderSlot {
    col_idx: Option<usize>,
    kind: RiderKind,
    slot_idx: usize,
    slot_kind: SlotKind,
}

/// Maps one [`RiderKind`] to an engine [`SlotKind`] if supported by both
/// engine Pass 2 and [`emit_rider_column`].
fn map_pass2_rider_slot_kind(kind: &RiderKind) -> Option<SlotKind> {
    match kind {
        RiderKind::CountStar | RiderKind::Count { .. } => Some(SlotKind::Count),
        RiderKind::Sum { output_type, .. } => match output_type {
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _) => Some(SlotKind::SumI64),
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                Some(SlotKind::SumU64)
            }
            DataType::Float64 => Some(SlotKind::SumF64),
            _ => None,
        },
        RiderKind::Avg { .. } => Some(SlotKind::AvgF64),
        RiderKind::Min { data_type } => match data_type {
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _) => Some(SlotKind::MinI64),
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                Some(SlotKind::MinU64)
            }
            DataType::Float32 | DataType::Float64 => Some(SlotKind::MinF64),
            _ => None,
        },
        RiderKind::Max { data_type } => match data_type {
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _) => Some(SlotKind::MaxI64),
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                Some(SlotKind::MaxU64)
            }
            DataType::Float32 | DataType::Float64 => Some(SlotKind::MaxF64),
            _ => None,
        },
    }
}

/// Complete engine record descriptor and tie-break metadata for one Pass-2 spec.
struct EnginePass2Layout {
    record_desc: RecordDesc,
    key_cmp: KeyTieCmp,
    flags_word: Option<usize>,
    cols_by_orig_pos: Vec<EngineGroupColInfo>,
    fixed_col_positions: Vec<usize>,
    str_col_pos: Option<usize>,
    min_code_slot: Option<usize>,
    rider_slots: Vec<EngineRiderSlot>,
    scalar_is_bytes: bool,
}

/// Test-only counter of [`EnginePass2Layout::try_from_spec`] invocations used
/// to verify single-construction per two-pass execution.
#[cfg(test)]
static ENGINE_PASS2_LAYOUT_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Returns cumulative [`EnginePass2Layout::try_from_spec`] calls in this
/// process (test-only).
#[cfg(test)]
fn engine_pass2_layout_builds() -> usize {
    ENGINE_PASS2_LAYOUT_BUILDS.load(std::sync::atomic::Ordering::Relaxed)
}

impl EnginePass2Layout {
    /// Builds [`EnginePass2Layout`] if `spec` fits cleanly into the engine
    /// Pass-2 representation, or returns `None` so [`CompositeGroupTable`]
    /// handles exotic shapes.
    fn try_from_spec(spec: &FusedTwoPassTopKSpec) -> DataFusionResult<Option<Self>> {
        #[cfg(test)]
        ENGINE_PASS2_LAYOUT_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let num_cols = spec.group_scan_cols.len();
        if num_cols == 0
            || num_cols > MAX_ENGINE_PASS2_GROUP_COLS
            || spec.scalar_group_pos >= num_cols
        {
            return Ok(None);
        }

        let mut kinds = Vec::with_capacity(num_cols);
        let mut str_col_pos = None;
        for (pos, (_, dt)) in spec.group_scan_cols.iter().enumerate() {
            let Some(kind) = EngineGroupKind::from_data_type(dt) else {
                return Ok(None);
            };
            if kind == EngineGroupKind::Bytes {
                if str_col_pos.is_some() || spec.group_computed_col(pos).is_some() {
                    return Ok(None);
                }
                str_col_pos = Some(pos);
            }
            kinds.push(kind);
        }

        let mut rider_slot_kinds = Vec::with_capacity(spec.riders.len());
        for rider in &spec.riders {
            let Some(sk) = map_pass2_rider_slot_kind(&rider.kind) else {
                return Ok(None);
            };
            rider_slot_kinds.push(sk);
        }

        Self::build_from_classified(spec, &kinds, str_col_pos, rider_slot_kinds)
    }

    /// Assembles [`EnginePass2Layout`] once group column kinds and rider slots
    /// are validated.
    fn build_from_classified(
        spec: &FusedTwoPassTopKSpec,
        kinds: &[EngineGroupKind],
        str_col_pos: Option<usize>,
        rider_slot_kinds: Vec<SlotKind>,
    ) -> DataFusionResult<Option<Self>> {
        let num_cols = kinds.len();
        let mut ordered_pos = Vec::with_capacity(num_cols);
        ordered_pos.push(spec.scalar_group_pos);
        for (pos, &k) in kinds.iter().enumerate() {
            if pos != spec.scalar_group_pos && k != EngineGroupKind::Bytes {
                ordered_pos.push(pos);
            }
        }
        if let Some(sp) = str_col_pos
            && sp != spec.scalar_group_pos
        {
            ordered_pos.push(sp);
        }

        let all_nonnull = ordered_pos.iter().all(|&orig_pos| {
            spec.raw_schema
                .fields()
                .get(spec.group_scan_cols[orig_pos].0)
                .is_some_and(|f| !f.is_nullable())
        });
        let mut cols_by_orig_pos = vec![
            EngineGroupColInfo {
                orig_pos: 0,
                scan_col: 0,
                kind: EngineGroupKind::SignedI64,
                key_word: 0,
                null_bit: 0,
            };
            num_cols
        ];
        let mut fixed_col_positions = Vec::with_capacity(num_cols);
        let mut key_components = Vec::with_capacity(num_cols);
        let mut next_word = 0_usize;
        for (bit_idx, &orig_pos) in ordered_pos.iter().enumerate() {
            let kind = kinds[orig_pos];
            let null_bit = u16::try_from(bit_idx).map_err(|_| {
                DataFusionError::Internal("engine pass2 null bit index overflow".to_owned())
            })?;
            cols_by_orig_pos[orig_pos] = EngineGroupColInfo {
                orig_pos,
                scan_col: spec.group_scan_cols[orig_pos].0,
                kind,
                key_word: next_word,
                null_bit,
            };
            if kind != EngineGroupKind::Bytes {
                fixed_col_positions.push(orig_pos);
            }
            key_components.push(KeyComponent {
                order: kind.word_order(),
                null_bit: (!all_nonnull).then_some(null_bit),
            });
            next_word += if kind == EngineGroupKind::Bytes { 2 } else { 1 };
        }
        let flags_word = (!all_nonnull).then_some(next_word);
        let key_words = next_word + usize::from(!all_nonnull);

        let mut slots = Vec::with_capacity(2 + rider_slot_kinds.len());
        slots.push(SlotKind::Count);
        let min_code_slot = if str_col_pos.is_some() {
            let idx = slots.len();
            slots.push(SlotKind::MinCode);
            Some(idx)
        } else {
            None
        };
        let mut rider_slots = Vec::with_capacity(spec.riders.len());
        for (rider, sk) in spec.riders.iter().zip(rider_slot_kinds) {
            let slot_idx = slots.len();
            slots.push(sk);
            rider_slots.push(EngineRiderSlot {
                col_idx: rider.col_idx,
                kind: rider.kind.clone(),
                slot_idx,
                slot_kind: sk,
            });
        }

        let validity = !rider_slots.is_empty();
        let record_desc = RecordDesc::try_new(key_words, key_words, &slots, Some(0), validity)?;
        let key_cmp = KeyTieCmp::try_composite(&key_components, flags_word)?;
        let scalar_is_bytes = kinds[spec.scalar_group_pos] == EngineGroupKind::Bytes;

        Ok(Some(Self {
            record_desc,
            key_cmp,
            flags_word,
            cols_by_orig_pos,
            fixed_col_positions,
            str_col_pos,
            min_code_slot,
            rider_slots,
            scalar_is_bytes,
        }))
    }

    /// Returns `true` when `OwnerFold`'s native [`ResultForm::CountTopK`] matches
    /// exact SQL ordering for `secondary_order` and `retention > 0`.
    #[inline]
    fn use_native_count_topk(
        &self,
        retention: usize,
        secondary_order: SecondaryScalarOrder,
    ) -> bool {
        if retention == 0 {
            return false;
        }
        match secondary_order {
            SecondaryScalarOrder::Unspecified => true,
            SecondaryScalarOrder::Asc { nulls_first: false } => !self.scalar_is_bytes,
            SecondaryScalarOrder::Asc { nulls_first: true } | SecondaryScalarOrder::Desc { .. } => {
                false
            }
        }
    }

    /// Reads the `COUNT(*)` word at slot `0` of folded record `rec`.
    #[inline]
    fn record_count(&self, rec: &[u64]) -> u64 {
        rec[self.record_desc.slots[0].offset] & !MOVING_BIT
    }

    /// Reads the string representative word from [`SlotKind::MinCode`], if any.
    #[inline]
    fn record_min_code(&self, rec: &[u64]) -> Option<u64> {
        let idx = self.min_code_slot?;
        Some(rec[self.record_desc.slots[idx].offset])
    }

    /// Returns `true` when logical group key `orig_pos` is `NULL` in `rec`.
    #[inline]
    fn key_is_null(&self, rec: &[u64], orig_pos: usize) -> bool {
        let Some(fw) = self.flags_word else {
            return false;
        };
        let bit = usize::from(self.cols_by_orig_pos[orig_pos].null_bit);
        ((rec[fw] >> bit) & 1) != 0
    }
}

/// Returns `(total_file_bytes, est_rows, has_row_stats)` from `file_scan_config`.
fn engine_scan_size_stats(file_scan_config: &FileScanConfig) -> (u64, u64, bool) {
    let mut total_bytes = 0_u64;
    let mut exact_or_inexact_rows = 0_u64;
    let mut all_have_rows = true;
    for group in &file_scan_config.file_groups {
        for file in group.files() {
            total_bytes = total_bytes.saturating_add(file.object_meta.size);
            match file.statistics.as_ref().map(|s| s.num_rows) {
                Some(Precision::Exact(n) | Precision::Inexact(n)) => {
                    exact_or_inexact_rows =
                        exact_or_inexact_rows.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
                }
                _ => {
                    all_have_rows = false;
                }
            }
        }
    }
    (total_bytes, exact_or_inexact_rows, all_have_rows)
}

/// Computes `T1PhasePlan` for all Pass-2 workers given `worker_count` and
/// current `pool` headroom.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if pool headroom cannot
/// satisfy minimum `T1` storage per worker.
fn plan_engine_pass2_t1_budget(
    layout: &EnginePass2Layout,
    spec: &FusedTwoPassTopKSpec,
    admission_stats: (usize, u64),
    worker_count: usize,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<T1PhasePlan> {
    let (admitted_keys, eliminated_rows) = admission_stats;
    let workers = worker_count.max(1);
    let per_worker_grant = T1Plan::per_worker_grant(pool, workers);
    let (total_file_bytes, mut total_rows, has_row_stats) =
        engine_scan_size_stats(&spec.file_scan_config);
    if !has_row_stats {
        total_rows = if total_file_bytes > 0 {
            (total_file_bytes / 16).max(eliminated_rows).max(1)
        } else {
            eliminated_rows.max(1)
        };
    }
    let admitted_u64 = u64::try_from(admitted_keys).unwrap_or(u64::MAX);
    let est_rows = total_rows
        .saturating_sub(eliminated_rows)
        .max(admitted_u64)
        .max(1);
    let est_groups_raw = if spec.group_scan_cols.len() == 1 {
        admitted_u64
    } else {
        admitted_u64.saturating_mul(4).min(est_rows.max(16))
    };
    let plan_width = if workers > 1 && per_worker_grant >= (2 << 20) {
        workers.max(16)
    } else {
        workers
    };
    T1Plan::plan_phase(
        &layout.record_desc,
        est_rows,
        est_groups_raw.max(16),
        u16::try_from(plan_width).unwrap_or(u16::MAX),
        per_worker_grant,
        detect_host_machine_facts(),
    )
}

/// Shared configuration across parallel Engine Pass-2 scan workers.
struct EnginePass2ScanShared {
    spec: Arc<FusedTwoPassTopKSpec>,
    layout: Arc<EnginePass2Layout>,
    object_store: Arc<dyn ObjectStore>,
    pool: Arc<dyn MemoryPool>,
    admission: Arc<CompactAdmitSet>,
    diag: Option<TwoPassDiagCounters>,
    substrate: TwoPassSubstrateMetrics,
    t1_phase: std::sync::Mutex<Option<DataFusionResult<T1PhasePlan>>>,
    slab_depot: Arc<SlabDepot>,
}

/// Output produced by one Engine Pass-2 scan worker.
struct EnginePass2WorkerOutput {
    worker_idx: usize,
    /// Spilled blocks plus the chains and live slots resident in the
    /// worker's suspended `T1`, read in place by the owner merge.
    partitions: WorkerPartitions,
    /// Records in `partitions`, spilled and resident.
    records: usize,
    text_parts: Vec<TextPart>,
    text_res: FusedReservation,
}

/// Cached per-dictionary-values entry avoiding redundant `TextPart` pushes and
/// fingerprint table lookups within a worker.
struct WorkerDictCacheEntry {
    part_id: u32,
    binding: PreparedDictBinding,
    _keep_alive: VortexArrayRef,
}

/// Worker dictionary-cache key: `(identity tag, values address, values length)`.
type WorkerDictKey = (u8, usize, usize);

/// Admits one more [`WorkerDictCacheEntry`] slot into `res` before `cache`
/// can grow, charging the old and replacement tables together and then
/// settling the actual replacement capacity.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] when `res` refuses the
/// replacement peak; `cache` is left unchanged.
fn reserve_dict_cache_slot(
    cache: &mut HashMap<WorkerDictKey, WorkerDictCacheEntry>,
    res: &mut FusedReservation,
) -> DataFusionResult<()> {
    use crate::resources::hashmap_bytes::{hashmap_backing_bytes, hashmap_next_backing_bytes};
    let cap = cache.capacity();
    if cache.len() < cap {
        return Ok(());
    }
    let before = res.reserved();
    res.try_grow_to(before.saturating_add(hashmap_next_backing_bytes::<
        WorkerDictKey,
        WorkerDictCacheEntry,
    >(cap)))?;
    cache.reserve(1);
    let settled = before
        .saturating_sub(hashmap_backing_bytes::<WorkerDictKey, WorkerDictCacheEntry>(cap))
        .saturating_add(
            hashmap_backing_bytes::<WorkerDictKey, WorkerDictCacheEntry>(cache.capacity()),
        );
    res.sync_exact(settled)
}

/// Decoded single string/binary key values for surviving rows of a span/batch.
struct DecodedStrCol {
    fps: Vec<[u64; 2]>,
    reps: Vec<u64>,
}

impl DecodedStrCol {
    /// Clears both columns and admits room for `rows` values into `res`
    /// before growing, charging each replacement while its old backing is
    /// still live. Capacity never shrinks, so the high-water charge persists
    /// across smaller later spans.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `res` refuses the
    /// growth; refused columns keep their previous capacity and charge.
    fn try_reset(&mut self, rows: usize, res: &mut FusedReservation) -> DataFusionResult<()> {
        self.fps.clear();
        self.reps.clear();
        res.reserve_list(&mut self.fps, rows)?;
        res.reserve_list(&mut self.reps, rows)
    }
}

/// Reusable worker-local buffers across spans to keep per-span allocations low.
///
/// Fields drop in declaration order, so every charged buffer is declared
/// before the reservations: backing frees strictly before its charge
/// releases, and the pool never reports bytes free that are still resident.
struct EnginePass2WorkerState<'a> {
    cfg: &'a EnginePass2ScanShared,
    vortex_session: vortex::session::VortexSession,
    vx_ctx: ExecutionCtx,
    scratch: ScalarTileScratch,
    admitted_rows: Vec<u32>,
    text_reg: WorkerTextRegistry,
    dict_cache: HashMap<WorkerDictKey, WorkerDictCacheEntry>,
    rec_buf: Vec<u64>,
    fixed_cols: Vec<DecodedFixedCol>,
    str_col: DecodedStrCol,
    /// Charges [`Self::scratch`], [`Self::admitted_rows`], and fixed-column
    /// values; declared after them so it releases last.
    aux_reservation: FusedReservation,
    /// Charges `rec_buf`, the decoded-column directory, [`Self::str_col`],
    /// and [`Self::dict_cache`] backing at their high-water capacity;
    /// declared after them so it releases last.
    scratch_res: FusedReservation,
    /// Charges [`Self::text_reg`] arena bytes; declared after it so it
    /// releases last.
    text_res: FusedReservation,
}

impl<'a> EnginePass2WorkerState<'a> {
    /// Initializes worker state (`aux_reservation`, `text_res`, `text_reg`, and
    /// reusable decoded-column staging vectors), admitting the record buffer
    /// and decoded-column directory into `scratch_res` before allocating them.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `worker_idx` exceeds `u32`
    /// and [`DataFusionError::ResourcesExhausted`] when the pool refuses the
    /// worker scratch.
    fn try_new(worker_idx: usize, cfg: &'a EnginePass2ScanShared) -> DataFusionResult<Self> {
        let worker_u32 = u32::try_from(worker_idx).map_err(|_| {
            DataFusionError::Execution("engine pass2 worker index exceeds u32".to_owned())
        })?;
        let rec_words = cfg.layout.record_desc.words.max(INLINE_RECORD_WORDS);
        let mut scratch_res = FusedReservation::new(
            format!("FusedTwoPassTopK::engine_scratch[{worker_idx}]"),
            &cfg.pool,
        );
        scratch_res.sync_exact(
            rec_words.saturating_mul(size_of::<u64>()).saturating_add(
                cfg.layout
                    .fixed_col_positions
                    .len()
                    .saturating_mul(size_of::<DecodedFixedCol>()),
            ),
        )?;
        let fixed_cols = cfg
            .layout
            .fixed_col_positions
            .iter()
            .map(|&pos| match cfg.layout.cols_by_orig_pos[pos].kind {
                EngineGroupKind::SignedI64 => DecodedFixedCol::I64 { vals: Vec::new() },
                EngineGroupKind::UnsignedU64 => DecodedFixedCol::U64 { vals: Vec::new() },
                EngineGroupKind::Boolean => DecodedFixedCol::Bool { vals: Vec::new() },
                EngineGroupKind::Bytes => unreachable!("fixed_col_positions excludes Bytes"),
            })
            .collect();
        Ok(Self {
            cfg,
            vortex_session: cfg.spec.vortex_source.vortex_session().clone(),
            vx_ctx: cfg
                .spec
                .vortex_source
                .vortex_session()
                .create_execution_ctx(),
            scratch: ScalarTileScratch::default(),
            admitted_rows: Vec::new(),
            aux_reservation: FusedReservation::new(
                format!("FusedTwoPassTopK::engine_aux[{worker_idx}]"),
                &cfg.pool,
            ),
            scratch_res,
            text_reg: WorkerTextRegistry::new(worker_u32),
            text_res: FusedReservation::new(
                format!("FusedTwoPassTopK::engine_text[{worker_idx}]"),
                &cfg.pool,
            ),
            dict_cache: HashMap::new(),
            rec_buf: vec![0_u64; rec_words],
            fixed_cols,
            str_col: DecodedStrCol {
                fps: Vec::new(),
                reps: Vec::new(),
            },
        })
    }
}

/// Computes a pre-decode identity key `(tag, ptr, len)` for dictionary `values`
/// while preserving a strong reference to `unwrapped`.
fn engine_dict_values_identity_key(
    values: &VortexArrayRef,
) -> (VortexArrayRef, (u8, usize, usize)) {
    let mut unwrapped = unwrap_shared(values.clone());
    loop {
        if let Some(ext) = unwrapped.as_opt::<Extension>() {
            unwrapped = unwrap_shared(ext.storage_array().clone());
            continue;
        }
        break;
    }
    let key = if let Some(retained) = extract_retained_flat_dict(&unwrapped) {
        let f = retained.flat();
        (0, std::ptr::from_ref(f) as usize, f.len())
    } else if let Some(entry) = extract_front_coded_fingerprints(&unwrapped) {
        (2, Arc::as_ptr(&entry) as usize, entry.table.len())
    } else if let Some(vbv) = unwrapped.as_opt::<VarBinView>() {
        (1, vbv.views().as_ptr() as usize, vbv.len())
    } else {
        (3, unwrapped.addr(), unwrapped.len())
    };
    (unwrapped, key)
}

/// Unwraps `Shared`, `Slice`, and `Masked` shells around `field_arr` over `range`,
/// returning `Some((values, codes_span, masked_validities))` when the inner leaf
/// is a `Dict`.
fn try_unwrap_dict_span(
    field_arr: &VortexArrayRef,
    range: std::ops::Range<usize>,
) -> DataFusionResult<Option<(VortexArrayRef, VortexArrayRef, Vec<Validity>)>> {
    use vortex::array::arrays::masked::{MaskedArrayExt as _, MaskedArraySlotsExt as _};
    use vortex::array::arrays::slice::SliceArraySlotsExt as _;
    use vortex::array::arrays::{Masked, Slice};

    let mut cur = unwrap_shared(field_arr.clone());
    let mut cur_range = range;
    let mut masked_layers = Vec::new();
    loop {
        if let Some(sliced) = cur.as_opt::<Slice>() {
            let r = sliced.slice_range();
            cur_range = (r.start + cur_range.start)..(r.start + cur_range.end);
            cur = unwrap_shared(sliced.child().clone());
            continue;
        }
        if let Some(masked) = cur.as_opt::<Masked>() {
            let sliced_val =
                slice_validity(&masked.masked_validity(), cur_range.start, cur_range.len())?;
            if !matches!(sliced_val, Validity::NonNullable | Validity::AllValid) {
                masked_layers.push(sliced_val);
            }
            cur = unwrap_shared(masked.child().clone());
            continue;
        }
        break;
    }
    let Some(dict) = cur.as_opt::<Dict>() else {
        return Ok(None);
    };
    let codes_raw = unwrap_shared(dict.codes().clone());
    let codes_span = if cur_range.start == 0 && cur_range.len() == codes_raw.len() {
        codes_raw
    } else {
        codes_raw
            .slice(cur_range)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    Ok(Some((dict.values().clone(), codes_span, masked_layers)))
}

/// Evaluates `masked_layers` against `len` into an optional `Mask`.
fn eval_masked_layers(
    layers: &[Validity],
    len: usize,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<Mask>> {
    let mut combined: Option<Mask> = None;
    for v in layers {
        match v {
            Validity::NonNullable | Validity::AllValid => {}
            Validity::AllInvalid => return Ok(Some(Mask::new_false(len))),
            Validity::Array(_) => {
                let m = v
                    .execute_mask(len, ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                combined = Some(match combined {
                    None => m,
                    Some(prev) => prev & &m,
                });
            }
        }
    }
    Ok(combined)
}

/// Decodes a small surviving-row primitive dictionary `codes` array using
/// `binding` and `part_id`, filling `out.fps` and `out.reps` after admitting
/// their growth into `res`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on out-of-bounds valid dictionary
/// codes or Vortex decode failure, and
/// [`DataFusionError::ResourcesExhausted`] when `res` refuses the columns.
fn decode_dict_codes_into_str_col(
    codes: &VortexArrayRef,
    binding: &PreparedDictBinding,
    part_id: u32,
    masks: (Option<&Mask>, Option<&Mask>, Option<&[u32]>),
    ctx: &mut ExecutionCtx,
    (out, res): (&mut DecodedStrCol, &mut FusedReservation),
) -> DataFusionResult<()> {
    let (ancestor_mask, inner_mask, admitted_rows) = masks;
    let fps_slice = binding.fingerprints_slice().ok_or_else(|| {
        DataFusionError::Internal("dict binding missing fingerprint slice".to_owned())
    })?;
    let prim = codes
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let code_mask = prim
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(prim.len(), ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let code_all_valid = code_mask.all_true();
    out.try_reset(prim.len(), res)?;

    let n = prim.len();
    for i in 0..n {
        let base_row = admitted_rows.map_or(i, |r| r[i] as usize);
        let anc_ok = ancestor_mask.is_none_or(|m| m.value(base_row));
        let inner_ok = inner_mask.is_none_or(|m| m.value(base_row));
        let code_ok = anc_ok && inner_ok && (code_all_valid || code_mask.value(i));
        if !code_ok {
            out.fps.push([0_u64, 0_u64]);
            out.reps.push(MINCODE_NONE);
            continue;
        }
        let code_u64 = prim_array_u64(&prim, i).ok_or_else(|| {
            DataFusionError::Execution(
                "dictionary codes array must have unsigned integer type".to_owned(),
            )
        })?;
        let code_usize = usize::try_from(code_u64).map_err(|_| {
            DataFusionError::Execution(format!(
                "dictionary code {code_u64} out of bounds for len {}",
                fps_slice.len()
            ))
        })?;
        let Some(&fp) = fps_slice.get(code_usize) else {
            return Err(DataFusionError::Execution(format!(
                "dictionary code {code_usize} out of bounds for len {}",
                fps_slice.len()
            )));
        };
        let code_u32 = u32::try_from(code_usize).map_err(|_| {
            DataFusionError::Execution(format!("dictionary code {code_usize} exceeds u32"))
        })?;
        if binding.is_valid(code_u32) {
            out.fps.push(fp);
            out.reps
                .push(CodeRepresentative::new(part_id, code_u32).word());
        } else {
            out.fps.push([0_u64, 0_u64]);
            out.reps.push(MINCODE_NONE);
        }
    }
    Ok(())
}

/// Fills `w.str_col` from an Arrow string/binary array of surviving rows (or
/// full span indexed by `w.admitted_rows` when `use_admitted_rows` is `true`),
/// updating `text_reg` and `text_res`. `ancestor_mask` is indexed like the
/// rows read from `arr`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] when the decoded column or
/// raw text growth is refused, and [`DataFusionError::Internal`] on a
/// non-byte value.
fn fill_str_col_from_arrow(
    arr: &dyn Array,
    use_admitted_rows: bool,
    ancestor_mask: Option<&Mask>,
    w: &mut EnginePass2WorkerState<'_>,
) -> DataFusionResult<()> {
    let n = if use_admitted_rows {
        w.admitted_rows.len()
    } else {
        arr.len()
    };
    w.str_col.try_reset(n, &mut w.scratch_res)?;
    for i in 0..n {
        let row = if use_admitted_rows {
            w.admitted_rows[i] as usize
        } else {
            i
        };
        let anc_ok = ancestor_mask.is_none_or(|m| m.value(row));
        if !anc_ok {
            w.str_col.fps.push([0_u64, 0_u64]);
            w.str_col.reps.push(MINCODE_NONE);
            continue;
        }
        match extract_borrowed_val(arr, row)? {
            BorrowedKeyVal::Null => {
                w.str_col.fps.push([0_u64, 0_u64]);
                w.str_col.reps.push(MINCODE_NONE);
            }
            BorrowedKeyVal::Bytes(b) | BorrowedKeyVal::DictBytes { bytes: b, .. } => {
                w.str_col.fps.push(fp128_bytes(b));
                let rep = w.text_reg.intern_raw_bytes_admitted(b, &mut w.text_res)?;
                w.str_col.reps.push(rep);
            }
            other => {
                return Err(DataFusionError::Internal(format!(
                    "expected Bytes for engine string column, got {other:?}"
                )));
            }
        }
    }
    Ok(())
}

/// Returns `arr` with every row `mask` marks invalid set to `NULL`, so a
/// computed expression evaluates ancestor-masked rows as `NULL` instead of
/// their hidden child values. `mask` must be indexed like `arr`.
///
/// # Errors
///
/// Returns [`DataFusionError::ArrowError`] if the Arrow `nullif` kernel fails.
fn null_ancestor_rows(arr: &ArrayRef, mask: Option<&Mask>) -> DataFusionResult<ArrayRef> {
    match mask {
        None => Ok(Arc::clone(arr)),
        Some(m) if m.all_true() => Ok(Arc::clone(arr)),
        Some(m) => {
            let invalid =
                arrow::array::BooleanArray::from_iter((0..arr.len()).map(|i| Some(!m.value(i))));
            arrow::compute::nullif(arr.as_ref(), &invalid)
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
        }
    }
}

/// Projects span-indexed ancestor validity `mask` through `rows` (the span
/// rows that survived admission, in output order), so columns compacted by
/// the same rows read it by output position.
///
/// # Panics
///
/// Panics if a row in `rows` is outside `mask`.
fn project_ancestor_mask(mask: &Mask, rows: &[u32]) -> Mask {
    Mask::from_iter(rows.iter().map(|&row| mask.value(row as usize)))
}

/// Decodes all Vortex fixed/computed group columns for surviving rows in `span`.
///
/// `ancestors` is `(span_mask, taken_mask)`: the ancestor validity indexed by
/// span row, and the same validity projected through `w.admitted_rows` for
/// columns compacted by `take_indices`. Ancestor-invalid rows become `NULL`
/// before a computed expression sees them, so hidden child values never
/// split a `NULL` group.
///
/// # Errors
///
/// Propagates Vortex slice/take/decode, computed-expression, and fixed
/// column admission errors.
fn decode_engine_vortex_fixed_cols(
    struct_arr: &StructArray,
    span: std::ops::Range<usize>,
    take_indices: Option<&VortexArrayRef>,
    scalar_arrow: Option<&ArrayRef>,
    populated_scalar_slot: Option<usize>,
    ancestors: (Option<&Mask>, Option<&Mask>),
    w: &mut EnginePass2WorkerState<'_>,
) -> DataFusionResult<(Option<usize>, Option<ArrayRef>)> {
    let (ancestor_mask, taken_ancestor) = ancestors;
    let base_off = span.start;
    let base_len = span.len();
    let use_take = take_indices.is_some();
    let scalar_orig_pos = w.cfg.spec.scalar_group_pos;
    let mut cached_scalar_scan: Option<(usize, ArrayRef)> = None;

    for slot_i in 0..w.cfg.layout.fixed_col_positions.len() {
        if populated_scalar_slot == Some(slot_i) {
            continue;
        }
        let orig_pos = w.cfg.layout.fixed_col_positions[slot_i];
        let scan_col = w.cfg.layout.cols_by_orig_pos[orig_pos].scan_col;
        let comp = w.cfg.spec.group_computed_col(orig_pos);
        let native_kernel = comp.and_then(|c| c.native_kernel);

        let (arr, row_indices, reuse_candidate): (ArrayRef, Option<&[u32]>, bool) = if orig_pos
            == scalar_orig_pos
            && comp.is_none()
            && let Some(sa) = scalar_arrow
        {
            (
                Arc::clone(sa),
                use_take.then_some(w.admitted_rows.as_slice()),
                true,
            )
        } else {
            let field_arr = struct_arr.unmasked_field(scan_col);
            let sliced = if base_off == 0 && base_len == field_arr.len() {
                field_arr.clone()
            } else {
                field_arr
                    .slice(base_off..base_off + base_len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let target = if let Some(idx_arr) = take_indices {
                sliced
                    .take(idx_arr.clone())
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            } else {
                sliced
            };
            let raw_arrow = target
                .execute_arrow(None, &mut w.vx_ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            if let Some(c) = comp
                && c.native_kernel.is_none()
            {
                let anc = if use_take {
                    taken_ancestor
                } else {
                    ancestor_mask
                };
                let evaluated =
                    eval_computed_group_arrow(c, &null_ancestor_rows(&raw_arrow, anc)?)?;
                (evaluated, None, false)
            } else {
                if comp.is_none() && cached_scalar_scan.is_none() && !use_take {
                    cached_scalar_scan = Some((scan_col, Arc::clone(&raw_arrow)));
                }
                (raw_arrow, None, comp.is_none())
            }
        };

        let anc_for_col = if row_indices.is_some() || !use_take {
            ancestor_mask
        } else {
            taken_ancestor
        };
        let eval_kernel = if comp.is_some() { native_kernel } else { None };
        fill_fixed_col_from_arrow(
            arr.as_ref(),
            row_indices,
            anc_for_col,
            eval_kernel,
            &mut w.fixed_cols[slot_i],
            &mut w.aux_reservation,
        )?;
        if reuse_candidate && cached_scalar_scan.is_none() && (!use_take || scalar_arrow.is_some())
        {
            cached_scalar_scan = Some((scan_col, arr));
        }
    }
    Ok((
        cached_scalar_scan.as_ref().map(|x| x.0),
        cached_scalar_scan.map(|x| x.1),
    ))
}

/// Decodes the single optional Vortex string/binary group column for surviving
/// rows of `struct_arr` over `span`, using cached [`PreparedDictBinding`] +
/// [`TextPart`] when dictionary-encoded.
///
/// `ancestors` is `(span_mask, taken_mask)` as in
/// [`decode_engine_vortex_fixed_cols`]: the dictionary path indexes the span
/// mask through `w.admitted_rows`, and the compacted fallback uses the
/// projected mask.
///
/// # Errors
///
/// Propagates Vortex decode, dictionary lane, and admission errors.
fn decode_engine_vortex_str_col(
    struct_arr: &StructArray,
    span: std::ops::Range<usize>,
    take_indices: Option<&VortexArrayRef>,
    ancestors: (Option<&Mask>, Option<&Mask>),
    cancel: Option<&CancellationToken>,
    w: &mut EnginePass2WorkerState<'_>,
) -> DataFusionResult<()> {
    let (ancestor_mask, taken_ancestor) = ancestors;
    let Some(str_pos) = w.cfg.layout.str_col_pos else {
        return Ok(());
    };
    let scan_col = w.cfg.layout.cols_by_orig_pos[str_pos].scan_col;
    let field_arr = struct_arr.unmasked_field(scan_col);
    let base_off = span.start;
    let base_len = span.len();
    let use_take = take_indices.is_some();

    if let Some((values, codes_span, masked_layers)) =
        try_unwrap_dict_span(field_arr, base_off..base_off + base_len)?
    {
        let inner_mask = eval_masked_layers(&masked_layers, base_len, &mut w.vx_ctx)?;
        let taken_codes = if let Some(idx_arr) = take_indices {
            codes_span
                .take(idx_arr.clone())
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        } else {
            codes_span
        };
        let (unwrapped_vals, val_key) = engine_dict_values_identity_key(&values);
        let row_masks = (
            ancestor_mask,
            inner_mask.as_ref(),
            use_take.then_some(w.admitted_rows.as_slice()),
        );
        if let Some(entry) = w.dict_cache.get(&val_key) {
            let part_id = entry.part_id;
            let binding = entry.binding.clone();
            return decode_dict_codes_into_str_col(
                &taken_codes,
                &binding,
                part_id,
                row_masks,
                &mut w.vx_ctx,
                (&mut w.str_col, &mut w.scratch_res),
            );
        }

        let dict_for_lane = DictArray::try_new(taken_codes.clone(), values.clone())
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .into_array();
        let fallback_tok = CancellationToken::new();
        let lane_tok = cancel.unwrap_or(&fallback_tok);
        if let Some((lane, text_part, _)) = open_prepared_dict_lane_and_part(
            &dict_for_lane,
            &[],
            FingerprintKeys::process(),
            &w.cfg.pool,
            lane_tok,
            &w.vortex_session,
            &mut w.vx_ctx,
        )? {
            let binding = lane.binding().clone();
            reserve_dict_cache_slot(&mut w.dict_cache, &mut w.scratch_res)?;
            let part_id = w.text_reg.push_part_admitted(text_part, &mut w.text_res)?;
            w.dict_cache.insert(
                val_key,
                WorkerDictCacheEntry {
                    part_id,
                    binding: binding.clone(),
                    _keep_alive: unwrapped_vals,
                },
            );
            return decode_dict_codes_into_str_col(
                &taken_codes,
                &binding,
                part_id,
                row_masks,
                &mut w.vx_ctx,
                (&mut w.str_col, &mut w.scratch_res),
            );
        }
    }

    let sliced = if base_off == 0 && base_len == field_arr.len() {
        field_arr.clone()
    } else {
        field_arr
            .slice(base_off..base_off + base_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let target = if let Some(idx_arr) = take_indices {
        sliced
            .take(idx_arr.clone())
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    } else {
        sliced
    };
    let arrow_str = target
        .execute_arrow(None, &mut w.vx_ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let surviving = arrow_str.len();
    if let Some(d) = &w.cfg.diag {
        d.full_string_fallback_rows.add(surviving);
    }
    let anc = if use_take {
        taken_ancestor
    } else {
        ancestor_mask
    };
    fill_str_col_from_arrow(arrow_str.as_ref(), false, anc, w)
}

/// Decodes Pass-2 rider columns for surviving rows of `struct_arr` over `span`.
fn decode_engine_vortex_riders(
    struct_arr: &StructArray,
    span: std::ops::Range<usize>,
    take_indices: Option<&VortexArrayRef>,
    reused_group: (Option<usize>, Option<ArrayRef>),
    w: &mut EnginePass2WorkerState<'_>,
) -> DataFusionResult<Vec<Option<(ArrayRef, bool)>>> {
    let base_off = span.start;
    let base_len = span.len();
    let use_take = take_indices.is_some();
    let (reused_col, reused_arr) = reused_group;
    let mut out: Vec<Option<(ArrayRef, bool)>> = Vec::with_capacity(w.cfg.layout.rider_slots.len());

    for (idx, r) in w.cfg.layout.rider_slots.iter().enumerate() {
        let Some(scan_col) = r.col_idx else {
            out.push(None);
            continue;
        };
        if let Some(prev) =
            w.cfg.layout.rider_slots[..idx]
                .iter()
                .enumerate()
                .find_map(|(pi, pr)| {
                    (pr.col_idx == Some(scan_col))
                        .then(|| out[pi].as_ref())
                        .flatten()
                })
        {
            out.push(Some(prev.clone()));
            continue;
        }
        if reused_col == Some(scan_col)
            && let Some(ref ra) = reused_arr
        {
            let full_span = use_take && ra.len() == base_len;
            out.push(Some((Arc::clone(ra), full_span)));
            continue;
        }
        let field_arr = struct_arr.unmasked_field(scan_col);
        let sliced = if base_off == 0 && base_len == field_arr.len() {
            field_arr.clone()
        } else {
            field_arr
                .slice(base_off..base_off + base_len)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        let target = if let Some(idx_arr) = take_indices {
            sliced
                .take(idx_arr.clone())
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        } else {
            sliced
        };
        let arr = target
            .execute_arrow(None, &mut w.vx_ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        out.push(Some((arr, false)));
    }
    Ok(out)
}

/// Populates one engine rider slot in `rec` at `row` (`rider_arr`, `is_full_span`).
fn write_engine_rider_slot(
    desc: &RecordDesc,
    slot_info: &EngineRiderSlot,
    rec: &mut [u64],
    rider_col: Option<&(ArrayRef, bool)>,
    surv_row: usize,
    base_row: usize,
    row_valid: bool,
) -> DataFusionResult<()> {
    let s_off = desc.slots[slot_info.slot_idx].offset;
    let s_idx = slot_info.slot_idx;
    if matches!(slot_info.kind, RiderKind::CountStar) {
        rec[s_off] = 1;
        set_record_valid(desc, rec, s_idx);
        return Ok(());
    }
    let Some((arr, full_span)) = rider_col else {
        return Err(DataFusionError::Internal(
            "engine pass2 rider missing input array".to_owned(),
        ));
    };
    let row = if *full_span { base_row } else { surv_row };
    if !row_valid || arr.is_null(row) {
        if matches!(slot_info.kind, RiderKind::Count { .. }) {
            rec[s_off] = 0;
            set_record_valid(desc, rec, s_idx);
        }
        return Ok(());
    }
    let arr_ref = arr.as_ref();
    match slot_info.slot_kind {
        SlotKind::Count => {
            rec[s_off] = 1;
            set_record_valid(desc, rec, s_idx);
        }
        SlotKind::SumI64 | SlotKind::MinI64 | SlotKind::MaxI64 => {
            if let Some(v) = extract_rider_i64(arr_ref, row)? {
                rec[s_off] = u64::from_ne_bytes(v.to_ne_bytes());
                set_record_valid(desc, rec, s_idx);
            }
        }
        SlotKind::SumU64 | SlotKind::MinU64 | SlotKind::MaxU64 => {
            if let Some(v) = extract_rider_u64(arr_ref, row)? {
                rec[s_off] = v;
                set_record_valid(desc, rec, s_idx);
            }
        }
        SlotKind::SumF64 | SlotKind::MinF64 | SlotKind::MaxF64 => {
            if let Some(v) = extract_rider_f64(arr_ref, row)? {
                rec[s_off] = v.to_bits();
                set_record_valid(desc, rec, s_idx);
            }
        }
        SlotKind::AvgF64 => {
            if let Some(v) = extract_rider_f64(arr_ref, row)? {
                rec[s_off] = v.to_bits();
                rec[s_off + 1] = 1;
                set_record_valid(desc, rec, s_idx);
            }
        }
        other => {
            return Err(DataFusionError::Internal(format!(
                "unsupported engine pass2 rider slot {other:?}"
            )));
        }
    }
    Ok(())
}

/// Packs all decoded fixed, optional string, and rider values for each surviving
/// row and pushes records into `t1` -> `block_store`.
fn push_surviving_rows_to_t1(
    w: &mut EnginePass2WorkerState<'_>,
    surviving: usize,
    rider_cols: &[Option<(ArrayRef, bool)>],
    ancestor_mask: Option<&Mask>,
    t1: &mut T1<'_>,
    block_store: &mut BlockStore,
) -> DataFusionResult<()> {
    let layout = Arc::clone(&w.cfg.layout);
    let desc = &layout.record_desc;
    let rw = desc.words;
    let kw = desc.key_words;
    let count_off = desc.slots[0].offset;
    let has_riders = !layout.rider_slots.is_empty();
    let mc_off_opt = layout.min_code_slot.map(|idx| desc.slots[idx].offset);
    let can_collapse = !has_riders && rw <= 16;
    let mut carried = [0_u64; 16];
    let mut has_carried = false;

    for i in 0..surviving {
        let rec = &mut w.rec_buf[..rw];
        rec.fill(0);
        let mut null_flags = 0_u64;

        for (slot_i, &orig_pos) in layout.fixed_col_positions.iter().enumerate() {
            let info = &layout.cols_by_orig_pos[orig_pos];
            let word_opt = match &w.fixed_cols[slot_i] {
                DecodedFixedCol::I64 { vals } => {
                    vals[i].map(|v| u64::from_ne_bytes(v.to_ne_bytes()))
                }
                DecodedFixedCol::U64 { vals } => vals[i],
                DecodedFixedCol::Bool { vals } => vals[i].map(u64::from),
            };
            match word_opt {
                Some(word) => rec[info.key_word] = word,
                None => null_flags |= 1_u64 << usize::from(info.null_bit),
            }
        }

        if let Some(str_pos) = layout.str_col_pos {
            let info = &layout.cols_by_orig_pos[str_pos];
            let mc_idx = layout.min_code_slot.ok_or_else(|| {
                DataFusionError::Internal("str_col_pos set without min_code_slot".to_owned())
            })?;
            let mc_off = desc.slots[mc_idx].offset;
            let rep = w.str_col.reps[i];
            if rep == MINCODE_NONE {
                null_flags |= 1_u64 << usize::from(info.null_bit);
                rec[mc_off] = MINCODE_NONE;
            } else {
                let fp = w.str_col.fps[i];
                rec[info.key_word] = fp[0];
                rec[info.key_word + 1] = fp[1];
                rec[mc_off] = rep;
                if has_riders {
                    set_record_valid(desc, rec, mc_idx);
                }
            }
        }

        if let Some(fw) = layout.flags_word {
            rec[fw] = null_flags;
        }
        rec[count_off] = 1;
        if can_collapse {
            if has_carried && carried[..kw] == rec[..kw] {
                carried[count_off] = carried[count_off].wrapping_add(1);
                if let Some(mc_off) = mc_off_opt {
                    carried[mc_off] = carried[mc_off].min(rec[mc_off]);
                }
                continue;
            }
            if has_carried {
                t1.push(&carried[..rw], block_store)?;
            }
            carried[..rw].copy_from_slice(rec);
            has_carried = true;
            continue;
        }
        if has_riders {
            set_record_valid(desc, rec, 0);
            let base_row = w.admitted_rows[i] as usize;
            let row_valid = ancestor_mask.is_none_or(|m| m.value(base_row));
            for (r_idx, r_slot) in layout.rider_slots.iter().enumerate() {
                write_engine_rider_slot(
                    desc,
                    r_slot,
                    rec,
                    rider_cols[r_idx].as_ref(),
                    i,
                    base_row,
                    row_valid,
                )?;
            }
        }
        t1.push(rec, block_store)?;
    }
    if has_carried {
        t1.push(&carried[..rw], block_store)?;
    }
    Ok(())
}

/// Probes the scalar column of `struct_arr` over `base_off..base_off + base_len`,
/// returning `(scalar_arrow, populated_scalar_slot, surviving)`.
fn probe_engine_pass2_vortex_scalar(
    struct_arr: &StructArray,
    base_off: usize,
    base_len: usize,
    base_ancestor: &Validity,
    scalar_scan_col: usize,
    cancel: Option<&CancellationToken>,
    w: &mut EnginePass2WorkerState<'_>,
) -> DataFusionResult<(Option<ArrayRef>, Option<usize>, usize)> {
    w.admitted_rows.clear();
    let scalar_orig_pos = w.cfg.spec.scalar_group_pos;
    let scalar_fixed_slot = w
        .cfg
        .spec
        .group_computed_col(scalar_orig_pos)
        .is_none()
        .then(|| {
            w.cfg
                .layout
                .fixed_col_positions
                .iter()
                .position(|&p| p == scalar_orig_pos)
        })
        .flatten();
    if let Some(slot) = scalar_fixed_slot {
        w.fixed_cols[slot].clear();
    }
    let extra_fixed_bytes: usize = w
        .fixed_cols
        .iter()
        .enumerate()
        .filter(|&(idx, _)| Some(idx) != scalar_fixed_slot)
        .map(|(_, col)| col.capacity_bytes())
        .sum();
    let admitted_fixed = scalar_fixed_slot.map(|slot| &mut w.fixed_cols[slot]);
    let mut probe_ctx = Pass2ScalarProbeCtx {
        admission: w.cfg.admission.as_ref(),
        aux_reservation: &mut w.aux_reservation,
        scratch: &mut w.scratch,
        admitted_rows: &mut w.admitted_rows,
        admitted_fixed,
        extra_fixed_bytes,
        ctx: &mut w.vx_ctx,
        cancel,
    };
    let counts = (
        w.cfg.spec.group_scan_cols.len(),
        w.cfg.layout.rider_slots.len(),
    );
    let _base_aux = pre_admit_aux_buffers(&mut probe_ctx, counts, base_len, true)?;
    let (scalar_arrow, scalar_populated) = probe_vortex_scalar_column(
        struct_arr.unmasked_field(scalar_scan_col),
        base_off,
        base_len,
        base_ancestor,
        &mut probe_ctx,
    )?;
    let surviving = w.admitted_rows.len();
    let populated_slot = scalar_populated.then_some(scalar_fixed_slot).flatten();
    Ok((scalar_arrow, populated_slot, surviving))
}

/// Consumes one Vortex struct leaf span in Engine Pass 2: probes ONLY the Pass-1
/// scalar column BEFORE decoding composite columns, applies Vortex `take` on
/// mixed spans, and ingests surviving rows into `t1` -> `block_store`.
fn consume_engine_pass2_vortex_span(
    leaf: VortexArrayRef,
    base_span: std::ops::Range<usize>,
    scalar_scan_col: usize,
    cancel: Option<&CancellationToken>,
    w: &mut EnginePass2WorkerState<'_>,
    t1: &mut T1<'_>,
    block_store: &mut BlockStore,
) -> DataFusionResult<()> {
    check_cancelled(cancel)?;
    let (base_off, base_len) = (base_span.start, base_span.len());
    let struct_arr = leaf
        .execute::<StructArray>(&mut w.vx_ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let struct_val = struct_arr
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let base_ancestor = if base_off == 0 && base_len == struct_arr.len() {
        struct_val
    } else {
        slice_validity(&struct_val, base_off, base_len)?
    };
    let (scalar_arrow, populated_scalar_slot, surviving) = probe_engine_pass2_vortex_scalar(
        &struct_arr,
        base_off,
        base_len,
        &base_ancestor,
        scalar_scan_col,
        cancel,
        w,
    )?;
    let rejected = base_len.saturating_sub(surviving);
    if let Some(d) = &w.cfg.diag
        && rejected > 0
    {
        d.pass2_rejected_before_decode.add(rejected);
    }
    if surviving == 0 {
        return Ok(());
    }
    if let Some(d) = &w.cfg.diag {
        d.pass2_decoded_composite_rows.add(surviving);
    }

    let need_take = surviving < base_len
        && (populated_scalar_slot.is_none()
            || w.cfg.layout.fixed_col_positions.len() > 1
            || w.cfg.layout.str_col_pos.is_some()
            || !w.cfg.layout.rider_slots.is_empty());
    let ancestor_mask = match &base_ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            base_ancestor
                .execute_mask(base_len, &mut w.vx_ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };
    let mask_bytes = ancestor_mask.as_ref().map_or(0, |_| surviving.div_ceil(8));
    let take_bytes = usize::from(need_take) * (surviving * size_of::<u32>() + mask_bytes);
    if take_bytes > 0 {
        w.aux_reservation.try_grow(take_bytes)?;
    }
    let take_indices =
        need_take.then(|| PrimitiveArray::from_iter(w.admitted_rows.iter().copied()).into_array());
    let taken_ancestor = ancestor_mask
        .as_ref()
        .filter(|_| need_take)
        .map(|m| project_ancestor_mask(m, &w.admitted_rows));
    let ancestors = (ancestor_mask.as_ref(), taken_ancestor.as_ref());

    let reused_group = decode_engine_vortex_fixed_cols(
        &struct_arr,
        base_span.clone(),
        take_indices.as_ref(),
        scalar_arrow.as_ref(),
        populated_scalar_slot,
        ancestors,
        w,
    )?;
    decode_engine_vortex_str_col(
        &struct_arr,
        base_span.clone(),
        take_indices.as_ref(),
        ancestors,
        cancel,
        w,
    )?;
    let rider_cols = decode_engine_vortex_riders(
        &struct_arr,
        base_span,
        take_indices.as_ref(),
        reused_group,
        w,
    )?;
    drop((take_indices, taken_ancestor));
    w.aux_reservation.shrink_up_to(take_bytes);
    push_surviving_rows_to_t1(
        w,
        surviving,
        &rider_cols,
        ancestor_mask.as_ref(),
        t1,
        block_store,
    )
}

/// Consumes an already-decoded Arrow [`RecordBatch`] in Engine Pass 2, matching
/// diagnostic counters with the fallback Arrow path.
fn consume_engine_pass2_arrow_batch(
    rb: &RecordBatch,
    scalar_scan_col: usize,
    cancel: Option<&CancellationToken>,
    w: &mut EnginePass2WorkerState<'_>,
    t1: &mut T1<'_>,
    block_store: &mut BlockStore,
) -> DataFusionResult<()> {
    let num_rows = rb.num_rows();
    if num_rows == 0 {
        return Ok(());
    }
    w.admitted_rows.clear();
    let extra_fixed_bytes: usize = w
        .fixed_cols
        .iter()
        .map(DecodedFixedCol::capacity_bytes)
        .sum();
    let mut probe_ctx = Pass2ScalarProbeCtx {
        admission: w.cfg.admission.as_ref(),
        aux_reservation: &mut w.aux_reservation,
        scratch: &mut w.scratch,
        admitted_rows: &mut w.admitted_rows,
        admitted_fixed: None,
        extra_fixed_bytes,
        ctx: &mut w.vx_ctx,
        cancel,
    };
    let counts = (
        w.cfg.spec.group_scan_cols.len(),
        w.cfg.layout.rider_slots.len(),
    );
    let _ = pre_admit_aux_buffers(&mut probe_ctx, counts, num_rows, false)?;
    collect_admitted_rows_arrow(
        rb.column(scalar_scan_col).as_ref(),
        None,
        w.cfg.admission.as_ref(),
        &mut w.admitted_rows,
        cancel,
    )?;
    if let Some(d) = &w.cfg.diag {
        d.pass2_decoded_composite_rows.add(num_rows);
        d.generic_decode_spans.add(1);
    }
    let surviving = w.admitted_rows.len();
    if surviving == 0 {
        return Ok(());
    }
    let take_bytes = surviving.saturating_mul(size_of::<u32>());
    w.aux_reservation.try_grow(take_bytes)?;
    let take_idx = UInt32Array::from_iter_values(w.admitted_rows.iter().copied());
    for slot_i in 0..w.cfg.layout.fixed_col_positions.len() {
        let orig_pos = w.cfg.layout.fixed_col_positions[slot_i];
        let scan_col = w.cfg.layout.cols_by_orig_pos[orig_pos].scan_col;
        let col = rb.column(scan_col);
        if let Some(c) = w.cfg.spec.group_computed_col(orig_pos) {
            let taken = arrow::compute::take(col.as_ref(), &take_idx, None)
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
            let eval = eval_computed_group_arrow(c, &taken)?;
            fill_fixed_col_from_arrow(
                eval.as_ref(),
                None,
                None,
                None,
                &mut w.fixed_cols[slot_i],
                &mut w.aux_reservation,
            )?;
        } else {
            fill_fixed_col_from_arrow(
                col.as_ref(),
                Some(&w.admitted_rows),
                None,
                None,
                &mut w.fixed_cols[slot_i],
                &mut w.aux_reservation,
            )?;
        }
    }
    drop(take_idx);
    w.aux_reservation.shrink_up_to(take_bytes);
    if let Some(str_pos) = w.cfg.layout.str_col_pos {
        let scan_col = w.cfg.layout.cols_by_orig_pos[str_pos].scan_col;
        if let Some(d) = &w.cfg.diag {
            d.full_string_fallback_rows.add(surviving);
        }
        fill_str_col_from_arrow(rb.column(scan_col).as_ref(), true, None, w)?;
    }
    let rider_cols: Vec<Option<(ArrayRef, bool)>> = w
        .cfg
        .layout
        .rider_slots
        .iter()
        .map(|r| r.col_idx.map(|c| (Arc::clone(rb.column(c)), true)))
        .collect();
    push_surviving_rows_to_t1(w, surviving, &rider_cols, None, t1, block_store)
}

/// Drains the window `scan` was just advanced onto in Engine Pass 2 into
/// `t1` -> `block_store`, returning the scanned segment count.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, or
/// memory exhaustion.
async fn process_engine_pass2_morsel(
    scan: &mut crate::vortex_scan::WorkerScanCursor<'_>,
    scalar_scan_col: usize,
    cancel: &CancellationToken,
    worker: &mut EnginePass2WorkerState<'_>,
    t1: &mut T1<'_>,
    block_store: &mut BlockStore,
) -> DataFusionResult<usize> {
    let mut segments_scanned = 0usize;
    let mut spans = Vec::new();
    while let Some(batch) = scan.next_batch(cancel).await? {
        if cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        segments_scanned = segments_scanned.saturating_add(1);
        match batch {
            VortexScanBatch::Arrow(rb) => {
                consume_engine_pass2_arrow_batch(
                    &rb,
                    scalar_scan_col,
                    Some(cancel),
                    worker,
                    t1,
                    block_store,
                )?;
            }
            VortexScanBatch::Vortex(vx) => {
                let vx_len = vx.len();
                if vx_len == 0 {
                    continue;
                }
                spans.clear();
                peel_chunked_and_slice(&vx, 0, vx_len, 0, &mut spans);
                for &(ref leaf, base_off, base_len, _) in &spans {
                    if base_len == 0 {
                        continue;
                    }
                    consume_engine_pass2_vortex_span(
                        leaf.clone(),
                        base_off..base_off + base_len,
                        scalar_scan_col,
                        Some(cancel),
                        worker,
                        t1,
                        block_store,
                    )?;
                }
            }
        }
    }
    Ok(segments_scanned)
}

/// Runs one Engine Pass-2 scan worker starting from `seed` and draining `scheduler`,
/// writing all surviving composite records into `T1` -> `BlockStore`.
///
/// # Errors
///
/// Propagates reservation refusals, cancellation, decode errors, or `T1`
/// and `BlockStore` errors.
async fn run_engine_pass2_scan_worker(
    worker_idx: usize,
    seed: Morsel,
    scheduler: Arc<MorselScheduler>,
    cancel: CancellationToken,
    cfg: Arc<EnginePass2ScanShared>,
) -> DataFusionResult<EnginePass2WorkerOutput> {
    let _overlap_guard = cfg.diag.as_ref().map(TwoPassDiagCounters::enter_worker);
    let missing = || DataFusionError::Internal("engine pass2 missing T1 plan".to_owned());
    let phase_plan = match cfg
        .t1_phase
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .ok_or_else(missing)?
    {
        Ok(p) => *p,
        Err(e) => return Err(DataFusionError::ResourcesExhausted(e.to_string())),
    };

    let num_parts = 1_usize << phase_plan.common_pbits;
    let desc = &cfg.layout.record_desc;
    let t1_bytes = phase_plan
        .admit_open_bytes(desc, phase_plan.worker_storage_bytes)
        .ok_or_else(|| {
            DataFusionError::ResourcesExhausted(format!(
                "no T1 opening of {}..={} B gives multi-record partition blocks",
                phase_plan.min_open_bytes, phase_plan.worker_storage_bytes
            ))
        })?;
    let t1_words = t1_bytes / size_of::<u64>();
    let mut t1_storage = lease_t1_storage(worker_idx, t1_words, &cfg.pool)?;

    #[cfg(test)]
    let mut t1 = crate::fused::test_support::run_in_worker_setup_scope(|| {
        T1::try_open(
            &mut t1_storage.buf[..t1_words],
            &cfg.layout.record_desc,
            phase_plan.t1_plan,
        )
    })?;
    #[cfg(not(test))]
    let mut t1 = T1::try_open(
        &mut t1_storage.buf[..t1_words],
        &cfg.layout.record_desc,
        phase_plan.t1_plan,
    )?;

    let bs_tracked = TrackedReservation::new(
        format!("FusedTwoPassTopK::block_store[{worker_idx}]"),
        &cfg.pool,
    );
    let mut block_store = BlockStore::with_depot(
        num_parts,
        cfg.layout.record_desc.words,
        bs_tracked,
        Some(Arc::clone(&cfg.slab_depot)),
    )?;
    let mut worker = EnginePass2WorkerState::try_new(worker_idx, &cfg)?;
    let (scalar_scan_col, _) = cfg.spec.group_scan_cols[cfg.spec.scalar_group_pos];

    let mut scan = crate::vortex_scan::WorkerScanCursor::new(
        &cfg.spec.vortex_source,
        Arc::clone(&cfg.object_store),
        &cfg.spec.file_scan_config,
    );
    let mut w_segments_scanned = 0usize;
    let mut w_bytes_read = 0usize;
    let mut next_morsel = Some(seed);
    while let Some(morsel) = next_morsel {
        scan.check_cancel(&cancel)?;
        let morsel_units = morsel.units;
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
        scan.advance(morsel, &cancel).await?;
        let segs = process_engine_pass2_morsel(
            &mut scan,
            scalar_scan_col,
            &cancel,
            &mut worker,
            &mut t1,
            &mut block_store,
        )
        .await?;
        w_segments_scanned = w_segments_scanned.saturating_add(segs);
        if segs == 0 {
            scheduler.record_skipped_for_worker(worker_idx, morsel_units);
        }
        next_morsel = scheduler.next_for_worker(worker_idx);
    }

    let state = t1.suspend();
    let spilled = block_store.total_records();
    let desc = &cfg.layout.record_desc;
    let partitions = WorkerPartitions::retain(block_store, t1_storage, state, desc, &cancel)?;
    let records = spilled
        .saturating_add(usize::try_from(partitions.resident_records()).unwrap_or(usize::MAX));

    scan.release();
    let (w_files_opened, w_scans_built) = scan.stats().plan_metrics();
    let sub = &cfg.substrate;
    sub.files_opened.add(w_files_opened);
    sub.scans_built.add(w_scans_built);
    sub.segments_scanned.add(w_segments_scanned);
    sub.bytes_read.add(w_bytes_read);

    Ok(EnginePass2WorkerOutput {
        worker_idx,
        partitions,
        records,
        text_parts: worker.text_reg.into_parts(),
        text_res: worker.text_res,
    })
}

/// Leases worker `worker_idx`'s initialized `t1_words` of `T1` storage from
/// the query pool's governed [`RegionDepot`], charging `pool` the
/// class-rounded capacity before taking it.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] when `pool` refuses the
/// charge or the depot cannot supply the buffer; nothing stays charged.
fn lease_t1_storage(
    worker_idx: usize,
    t1_words: usize,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<T1StorageGuard> {
    let max_bytes = RegionDepot::pooled_vec_capacity_bytes::<u64>(t1_words);
    let mut res = TrackedReservation::new(format!("FusedTwoPassTopK::t1[{worker_idx}]"), pool);
    res.sync_exact(max_bytes)?;
    let region = RegionDepot::governing(pool);
    let buf = region.try_take_initialized_u64_bounded(t1_words, max_bytes)?;
    Ok(T1StorageGuard { buf, res, region })
}

/// Shared inputs for parallel [`OwnerFold`] partition merge workers in Engine
/// Pass 2.
struct EnginePass2MergeShared {
    /// Every scan worker's retained partitions, read in place.
    stores: Vec<WorkerPartitions>,
    layout: Arc<EnginePass2Layout>,
    pbits: u8,
    part_order: Vec<u32>,
    retention: usize,
    use_native_count_topk: bool,
    secondary_order: SecondaryScalarOrder,
    next_part: AtomicUsize,
    pool: Arc<dyn MemoryPool>,
}

/// Contiguous, reservation-backed flat record buffer replacing per-candidate
/// `Vec<u64>` allocations in Engine Pass-2 merge and winner resolution.
struct EngineCandidateBuf {
    rw: usize,
    words: Vec<u64>,
    res: FusedReservation,
}

impl EngineCandidateBuf {
    fn new(rw: usize, label: &str, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            rw,
            words: Vec::new(),
            res: FusedReservation::new(label, pool),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.words.len() / self.rw.max(1)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    #[inline]
    fn row(&self, idx: usize) -> &[u64] {
        let start = idx * self.rw;
        &self.words[start..start + self.rw]
    }

    fn extend_records(&mut self, rec_words: &[u64]) -> DataFusionResult<()> {
        if rec_words.is_empty() {
            return Ok(());
        }
        if self.words.len().saturating_add(rec_words.len()) > self.words.capacity() {
            let need = self
                .words
                .len()
                .saturating_add(rec_words.len())
                .max(self.words.capacity().saturating_mul(2));
            self.res
                .try_grow_to(need.saturating_mul(size_of::<u64>()))?;
            self.words
                .try_reserve_exact(need.saturating_sub(self.words.len()))
                .map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!("candidate buf alloc failed: {e}"))
                })?;
            let actual = self.words.capacity().saturating_mul(size_of::<u64>());
            if actual > self.res.reserved() {
                self.res.sync_exact(actual)?;
            }
        }
        self.words.extend_from_slice(rec_words);
        Ok(())
    }

    fn absorb(&mut self, other: Self) -> DataFusionResult<()> {
        self.extend_records(&other.words)
    }

    fn prune(
        &mut self,
        layout: &EnginePass2Layout,
        secondary_order: SecondaryScalarOrder,
        retention: usize,
        need_byte_ties: bool,
    ) -> DataFusionResult<()> {
        if retention == 0 || self.is_empty() {
            self.words.clear();
            return self
                .res
                .sync_exact(self.words.capacity().saturating_mul(size_of::<u64>()));
        }
        let n = self.len();
        let cur_bytes = self.words.capacity().saturating_mul(size_of::<u64>());
        let order_bytes = n.saturating_mul(size_of::<usize>());
        self.res
            .try_grow_to(cur_bytes.saturating_add(order_bytes))?;
        let mut order = Vec::new();
        order.try_reserve_exact(n).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("candidate order alloc failed: {e}"))
        })?;
        order.extend(0..n);
        order.sort_unstable_by(|&ia, &ib| {
            cmp_engine_records(layout, secondary_order, self.row(ia), self.row(ib))
        });
        let keep = if n <= retention {
            n
        } else if need_byte_ties {
            let cutoff = layout.record_count(self.row(order[retention - 1]));
            let mut k = retention;
            while k < n && layout.record_count(self.row(order[k])) == cutoff {
                k += 1;
            }
            k
        } else {
            retention
        };
        let want = keep.saturating_mul(self.rw);
        let kept_bytes = want.saturating_mul(size_of::<u64>());
        self.res.try_grow_to(
            cur_bytes
                .saturating_add(order_bytes)
                .saturating_add(kept_bytes),
        )?;
        let mut kept = Vec::new();
        kept.try_reserve_exact(want).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("candidate prune alloc failed: {e}"))
        })?;
        for &idx in &order[..keep] {
            kept.extend_from_slice(self.row(idx));
        }
        drop(order);
        self.words = kept;
        self.res
            .sync_exact(self.words.capacity().saturating_mul(size_of::<u64>()))
    }
}

/// Compares two folded engine records `a` and `b` according to `COUNT(*) DESC`
/// and (when not `Bytes`) exact scalar tie-breaking order. Returns
/// `Ordering::Less` when `a` precedes `b` in final Top-K order.
fn cmp_engine_records(
    layout: &EnginePass2Layout,
    secondary_order: SecondaryScalarOrder,
    a: &[u64],
    b: &[u64],
) -> Ordering {
    let c_ord = layout.record_count(b).cmp(&layout.record_count(a));
    if c_ord != Ordering::Equal {
        return c_ord;
    }
    if layout.scalar_is_bytes {
        return compare_keys(&layout.key_cmp, layout.record_desc.key_words, a, b);
    }
    let (desc, nulls_first) = match secondary_order {
        SecondaryScalarOrder::Unspecified => return Ordering::Equal,
        SecondaryScalarOrder::Asc { nulls_first } => (false, nulls_first),
        SecondaryScalarOrder::Desc { nulls_first } => (true, nulls_first),
    };
    let na = layout.key_is_null(a, layout.spec_scalar_pos_dummy());
    let nb = layout.key_is_null(b, layout.spec_scalar_pos_dummy());
    if na != nb {
        return if nulls_first {
            if na {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        } else if na {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }
    if na {
        return Ordering::Equal;
    }
    let info = &layout.cols_by_orig_pos[layout.spec_scalar_pos_dummy()];
    let base = match info.kind {
        EngineGroupKind::SignedI64 => {
            i64::from_ne_bytes(a[0].to_ne_bytes()).cmp(&i64::from_ne_bytes(b[0].to_ne_bytes()))
        }
        EngineGroupKind::UnsignedU64 => a[0].cmp(&b[0]),
        EngineGroupKind::Boolean => (a[0] != 0).cmp(&(b[0] != 0)),
        EngineGroupKind::Bytes => Ordering::Equal,
    };
    if desc { base.reverse() } else { base }
}

impl EnginePass2Layout {
    /// Returns the original `GROUP BY` column position placed at key word 0.
    #[inline]
    fn spec_scalar_pos_dummy(&self) -> usize {
        self.cols_by_orig_pos
            .iter()
            .find(|c| c.key_word == 0)
            .map_or(0, |c| c.orig_pos)
    }
}

/// Runs one parallel [`OwnerFold`] merge worker claiming partitions from
/// `shared.next_part` in descending work order and reusing a single [`OwnerRegion`].
///
/// # Errors
///
/// Propagates cancellation, memory-pool refusal, or `OwnerFold` errors.
fn run_engine_pass2_merge_worker(
    shared: &EnginePass2MergeShared,
    tok: &CancellationToken,
) -> DataFusionResult<EngineCandidateBuf> {
    let cancel = CancelFlag::new(tok.clone());
    let combined = EnginePartitionInput::new(&shared.stores, &shared.layout.record_desc, &cancel);
    let rw = shared.layout.record_desc.words;
    let result_form = if shared.use_native_count_topk {
        ResultForm::CountTopK {
            k: shared.retention,
            count_slot: 0,
        }
    } else {
        ResultForm::Runs
    };
    let need_byte_ties = shared.layout.scalar_is_bytes
        && !matches!(shared.secondary_order, SecondaryScalarOrder::Unspecified);
    let mut reusable_region: Option<OwnerRegion> = None;
    let mut candidates =
        EngineCandidateBuf::new(rw, "FusedTwoPassTopK::engine_cands", &shared.pool);
    let prune_trigger = shared.retention.saturating_mul(2).max(64);

    loop {
        check_cancel(tok)?;
        let slot = shared.next_part.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(&part_u32) = shared.part_order.get(slot) else {
            break;
        };
        let est = combined.estimated_records(part_u32);
        if est == 0 {
            continue;
        }
        let owner_plan = OwnerPlan {
            fold: crate::engine::FoldDesc::ordinary(shared.layout.record_desc.clone()),
            group_key: GroupKeyKind::UnsignedInt,
            groups: est.max(64),
            rows: None,
            pbits: shared.pbits,
            result: result_form,
            dense: None,
            owners: 1,
            table_cap_override: None,
            key_cmp: if matches!(result_form, ResultForm::Runs) {
                None
            } else {
                Some(shared.layout.key_cmp.clone())
            },
        };
        fold_one_round_with_recovery_reusing(
            "FusedTwoPassTopK[owner]",
            &owner_plan,
            &combined,
            &[part_u32],
            (&shared.pool, tok),
            &mut reusable_region,
            |words| {
                let (rec_words, _) = owned_result_records(words, result_form, rw);
                if rec_words.is_empty() {
                    return Ok(());
                }
                candidates.extend_records(rec_words)?;
                if !need_byte_ties && candidates.len() >= prune_trigger {
                    candidates.prune(
                        &shared.layout,
                        shared.secondary_order,
                        shared.retention,
                        false,
                    )?;
                }
                Ok(())
            },
        )?;
    }

    drop(reusable_region);
    candidates.prune(
        &shared.layout,
        shared.secondary_order,
        shared.retention,
        need_byte_ties,
    )?;
    Ok(candidates)
}

/// Arguments bundled for [`execute_engine_pass2`] (`T1` + [`BlockStore`] +
/// [`OwnerFold`] Pass-2 execution).
struct EnginePass2Args {
    /// Immutable two-pass physical operator specification.
    spec: Arc<FusedTwoPassTopKSpec>,
    /// Pre-validated engine Pass-2 record layout constructed once at dispatch.
    layout: Arc<EnginePass2Layout>,
    /// Backing object store hosting the scanned Vortex files.
    object_store: Arc<dyn ObjectStore>,
    /// Query-scoped DataFusion memory pool governing all Pass-2 allocations.
    pool: Arc<dyn MemoryPool>,
    /// Compact Pass-1 admitted key set filtering Pass-2 scan rows.
    admission: Arc<CompactAdmitSet>,
    /// Optional opt-in work-diagnostic counters for Pass-2 execution.
    diag_metrics: Option<TwoPassDiagCounters>,
    /// Shared substrate scan and fallback metric handles.
    substrate: TwoPassSubstrateMetrics,
    /// Optional attempt cancellation token propagated across workers and merge.
    attempt_cancel: Option<CancellationToken>,
    /// Target worker/merge partition parallelism for Pass-2 execution.
    target_partitions: usize,
}

/// Executes Pass 2 of [`FusedTwoPassTopKExec`] using the engine pipeline
/// (`T1` + [`BlockStore`] + parallel [`OwnerFold`] + deferred string
/// resolution).
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode failure, memory
/// exhaustion, or Arrow batch construction error.
async fn execute_engine_pass2(
    args: EnginePass2Args,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    let EnginePass2Args {
        spec,
        layout,
        object_store,
        pool,
        admission,
        diag_metrics,
        substrate,
        attempt_cancel,
        target_partitions,
    } = args;
    let admitted_key_count = admission.admitted_key_count();
    let eliminated_rows = admission.eliminated_rows();
    let scan_shared = Arc::new(EnginePass2ScanShared {
        spec: Arc::clone(&spec),
        layout: Arc::clone(&layout),
        object_store,
        pool: Arc::clone(&pool),
        admission,
        diag: diag_metrics.clone(),
        substrate,
        t1_phase: std::sync::Mutex::new(None),
        slab_depot: SlabDepot::new(&pool),
    });

    let spec_for_parts = Arc::clone(&spec);
    let layout_for_parts = Arc::clone(&layout);
    let pool_for_parts = Arc::clone(&pool);
    let shared_for_parts = Arc::clone(&scan_shared);
    let (num_parts, worker_outputs) = collect_parallel_morsel_workers(
        &spec.file_scan_config,
        target_partitions,
        &pool,
        attempt_cancel.as_ref(),
        move |worker_count| {
            let res = plan_engine_pass2_t1_budget(
                &layout_for_parts,
                &spec_for_parts,
                (admitted_key_count, eliminated_rows),
                worker_count,
                &pool_for_parts,
            );
            let pbits = res.as_ref().map_or(1, |p| p.common_pbits);
            *shared_for_parts
                .t1_phase
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
            1_usize << pbits
        },
        |worker_idx, _num_parts, seed, scheduler, worker_cancel| {
            let shared_ref = Arc::clone(&scan_shared);
            async move {
                run_engine_pass2_scan_worker(worker_idx, seed, scheduler, worker_cancel, shared_ref)
                    .await
            }
        },
    )
    .await?;

    // Release `CompactAdmitSet` and Pass-1 reservation immediately after Pass-2 scan.
    drop(scan_shared);

    if let Some(diag) = &diag_metrics {
        diag.publish_peak_overlap();
    }

    let parts_len = worker_outputs
        .iter()
        .map(|w| w.worker_idx + 1)
        .max()
        .unwrap_or(0);
    let mut stores = Vec::with_capacity(worker_outputs.len());
    let mut worker_parts: Vec<Vec<TextPart>> = (0..parts_len).map(|_| Vec::new()).collect();
    let mut text_reservations = Vec::with_capacity(worker_outputs.len());
    let mut total_records = 0_usize;
    for w_out in worker_outputs {
        total_records = total_records.saturating_add(w_out.records);
        stores.push(w_out.partitions);
        worker_parts[w_out.worker_idx] = w_out.text_parts;
        text_reservations.push(w_out.text_res);
    }

    if total_records == 0 || spec.admission_spec.limit() == 0 {
        drop((stores, worker_parts, text_reservations));
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    merge_and_emit_engine_pass2(
        &spec,
        &layout,
        stores,
        worker_parts,
        text_reservations,
        (num_parts, target_partitions),
        (&pool, attempt_cancel),
    )
    .await
}

/// Folds every worker's retained partitions in parallel via [`OwnerFold`],
/// selects global winners, resolves winning strings, and emits the Arrow batch.
///
/// # Errors
///
/// Propagates cancellation, memory-pool refusal, owner fold or join errors,
/// winner selection, or Arrow output errors.
async fn merge_and_emit_engine_pass2(
    spec: &FusedTwoPassTopKSpec,
    layout: &Arc<EnginePass2Layout>,
    stores: Vec<WorkerPartitions>,
    worker_parts: Vec<Vec<TextPart>>,
    text_reservations: Vec<FusedReservation>,
    part_cfg: (usize, usize),
    budget: (&Arc<dyn MemoryPool>, Option<CancellationToken>),
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    let (num_parts, target_partitions) = part_cfg;
    let (pool, attempt_cancel) = budget;
    let offset = spec.admission_spec.offset();
    let limit = spec.admission_spec.limit();
    let retention = offset.saturating_add(limit);
    let secondary_order = spec.admission_spec.secondary_order();
    let pbits = u8::try_from(num_parts.trailing_zeros()).unwrap_or(1);
    let merge_cancel = attempt_cancel.unwrap_or_default();
    let use_native_count_topk = layout.use_native_count_topk(retention, secondary_order);
    let part_order = {
        let cancel = CancelFlag::new(merge_cancel.clone());
        let combined = EnginePartitionInput::new(&stores, &layout.record_desc, &cancel);
        let mut ranked: Vec<(usize, u32)> = (0..num_parts)
            .filter_map(|p| {
                let pu = u32::try_from(p).ok()?;
                let est = combined.estimated_records(pu);
                (est > 0).then_some((est, pu))
            })
            .collect();
        ranked.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        ranked.into_iter().map(|(_, p)| p).collect::<Vec<_>>()
    };
    let active_parts = part_order.len().max(1);

    let merge_shared = Arc::new(EnginePass2MergeShared {
        stores,
        layout: Arc::clone(layout),
        pbits,
        part_order,
        retention,
        use_native_count_topk,
        secondary_order,
        next_part: AtomicUsize::new(0),
        pool: Arc::clone(pool),
    });

    let owner_concurrency = target_partitions.clamp(1, active_parts);
    let owner_tasks: Vec<_> = (0..owner_concurrency)
        .map(|_| {
            let shared_ref = Arc::clone(&merge_shared);
            move |tok: CancellationToken| run_engine_pass2_merge_worker(&shared_ref, &tok)
        })
        .collect();
    let per_worker_cands =
        run_parallel_owner_tasks(owner_tasks, owner_concurrency, Some(&merge_cancel)).await?;
    drop(merge_shared);

    let mut all_candidates = EngineCandidateBuf::new(
        layout.record_desc.words,
        "FusedTwoPassTopK::engine_all_cands",
        pool,
    );
    for worker_cands in per_worker_cands {
        all_candidates.absorb(worker_cands)?;
    }
    let winners = resolve_final_winners_slice(
        layout,
        secondary_order,
        retention,
        offset,
        &worker_parts,
        all_candidates,
        pool,
    )?;
    let result = build_engine_winning_output(spec, layout, winners, pool);
    drop(worker_parts);
    drop(text_reservations);
    result
}

include!("engine_pass2_winners.rs");
