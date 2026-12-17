/// Resolves `(win_len, tile_validity, dict_validity)` for a single-key tile
/// in either 4-word non-nullable or 6/7-word nullable mode, returning `None`
/// when all rows in the tile were `NULL` (already accumulated in `null_rows`).
fn prepare_single_tile_window<'a>(
    key_words: usize,
    validity: OwnedTileValidity,
    len: usize,
    (codes, mask_buf): (&mut [u32], &'a [bool]),
    (dv, binding): (
        &crate::oracle::engine::front_light::DictEntryValidity,
        &crate::oracle::vortex_scan::prepared_lanes::dict::PreparedDictBinding,
    ),
    null_rows: &mut u64,
) -> Option<(usize, vortex::encodings::fastlanes::TileValidity<'a>, crate::oracle::engine::front_light::DictEntryValidity)> {
    use crate::oracle::engine::front_light::DictEntryValidity;
    use vortex::encodings::fastlanes::TileValidity;

    if key_words != 2 {
        let tv = match validity {
            OwnedTileValidity::AllValid => TileValidity::AllValid,
            OwnedTileValidity::AllNull => TileValidity::AllNull,
            OwnedTileValidity::Mask(m_len) => TileValidity::Mask(&mask_buf[..m_len]),
        };
        return Some((len, tv, dv.clone()));
    }
    match validity {
        OwnedTileValidity::AllNull => {
            *null_rows = null_rows.saturating_add(len as u64);
            None
        }
        OwnedTileValidity::AllValid if matches!(dv, DictEntryValidity::AllValid) => {
            Some((len, TileValidity::AllValid, DictEntryValidity::AllValid))
        }
        _ => {
            let mask_opt = match validity {
                OwnedTileValidity::Mask(m_len) => Some(&mask_buf[..m_len]),
                _ => None,
            };
            let valid_len = compact_4w_tile_codes(codes, len, mask_opt, dv, binding, null_rows);
            (valid_len > 0).then_some((valid_len, TileValidity::AllValid, DictEntryValidity::AllValid))
        }
    }
}

/// Compacts non-null codes in `codes[..len]` in place for 4-word non-nullable
/// `FrontLight` tiles, accumulating null counts in `null_rows` and returning
/// the surviving code count.
fn compact_4w_tile_codes(
    codes: &mut [u32],
    len: usize,
    row_mask: Option<&[bool]>,
    dv: &crate::oracle::engine::front_light::DictEntryValidity,
    binding: &crate::oracle::vortex_scan::prepared_lanes::dict::PreparedDictBinding,
    null_rows: &mut u64,
) -> usize {
    use crate::oracle::engine::front_light::DictEntryValidity;

    let dict_mask = match dv {
        DictEntryValidity::AllValid => None,
        DictEntryValidity::ArcMask(m) => Some(m.as_ref()),
    };
    let mut valid_len = 0_usize;
    for idx in 0..len {
        let code = codes[idx];
        let row_ok = row_mask.is_none_or(|m| m[idx]);
        let dict_ok = dict_mask.is_none_or(|m| m.get(code as usize).copied().unwrap_or(false))
            && binding.is_valid(code);
        if row_ok && dict_ok {
            codes[valid_len] = code;
            valid_len += 1;
        } else {
            *null_rows = null_rows.saturating_add(1);
        }
    }
    valid_len
}

/// Returns `true` when `spec` qualifies for the [`FrontLight`] + `T1` +
/// [`OwnerFold`] dictionary-code counting engine: single direct string/binary
/// column `GROUP BY` (no `key_expr`) with `COUNT(*)` / `COUNT(col)` aggregates
/// in `Single`/`Final` mode.
#[must_use]
fn is_front_light_engine_eligible(
    spec: &FusedDictGroupSpec,
    top_k: Option<DictTopKSpec>,
    having_count_floor: Option<DictHavingCountFloor>,
) -> bool {
    if spec.output_mode == AggregateOutputMode::Partial || spec.key_expr.is_some() {
        return false;
    }
    if spec.aggs.is_empty()
        || !spec.aggs.iter().all(|a| {
            matches!(
                a,
                DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
            )
        })
    {
        return false;
    }
    if let Some(tk) = top_k
        && (tk.limit == 0 || tk.count_agg_idx >= spec.aggs.len())
    {
        return false;
    }
    if let Some(hf) = having_count_floor
        && hf.count_agg_idx >= spec.aggs.len()
    {
        return false;
    }
    matches!(
        spec.key_output_type,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}

/// Partition fanout exponent (`1 << 6 = 64` radix partitions) matching
/// [`FrontLight`] / `T1` routing and late Top-K survivor pruning.
const FRONT_LIGHT_PBITS: u8 = 6;

/// Number of radix partitions (`64`) for the multi-key engine path and tests.
#[cfg(test)]
const FRONT_LIGHT_PARTS: usize = 1 << FRONT_LIGHT_PBITS;

/// Retained single-key part source backing deferred dictionary/Arrow decoding.
enum RetainedPartSource {
    Dict(DictValuesSlice),
    Arrow(arrow::array::ArrayRef),
}

/// Worker-local part entry unpacked into `RetainedPartSource` or `MultiKeyPartSource`.
enum WorkerPartEntry {
    Single(RetainedPartSource),
    Multi(MultiKeyPartSource),
}

impl WorkerPartEntry {
    fn into_single(self) -> Option<RetainedPartSource> {
        match self {
            Self::Single(s) => Some(s),
            Self::Multi(_) => None,
        }
    }
    fn into_multi(self) -> MultiKeyPartSource {
        match self {
            Self::Single(RetainedPartSource::Dict(s)) => MultiKeyPartSource::Dict(vec![s]),
            Self::Single(RetainedPartSource::Arrow(a)) => MultiKeyPartSource::Arrow(vec![a]),
            Self::Multi(m) => m,
        }
    }
}

/// Resolved payload reference returned by [`RetainedPartSource::resolve_bytes_into`].
enum ResolvedPartBytes<'a> {
    Borrowed(&'a [u8]),
    Scratch,
}

impl RetainedPartSource {
    /// Returns a source deduplication key grouping parts that share the same
    /// retained dictionary handle (`tag = 0`) vs Arrow buffers (`tag = 1`).
    fn batch_source_key(&self, part_id: usize) -> (u8, u8, usize, usize) {
        match self {
            Self::Dict(slice) => {
                let id = slice.identity_key();
                (0, id.0, id.1, id.2)
            }
            Self::Arrow(_) => (1, 0, part_id, 0),
        }
    }

    /// Resolves key bytes for `code` into `scratch` without decoding unrelated blocks,
    /// reusing `fc_scratch` across calls on front-coded dictionaries.
    fn resolve_bytes_into<'a>(
        &'a self,
        code: u32,
        scratch: &mut Vec<u8>,
        fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        #[cfg(test)] render_metrics: Option<&TopKRenderMetrics>,
        admit_scratch: &mut impl FnMut(usize) -> DataFusionResult<()>,
    ) -> DataFusionResult<Option<ResolvedPartBytes<'a>>> {
        match self {
            Self::Dict(s) => resolve_dict_slice_bytes_into(
                s,
                code,
                scratch,
                fc_scratch,
                #[cfg(test)]
                render_metrics,
                admit_scratch,
            ),
            Self::Arrow(c) => Ok(arrow_bytes_at(c, code as usize)?.map(ResolvedPartBytes::Borrowed)),
        }
    }
}

/// Resolves bytes for `code` from one retained [`DictValuesSlice`] using
/// `fc_scratch` so front-coded restart blocks hit `block_memo` and local Pco pools.
fn resolve_dict_slice_bytes_into<'a>(
    slice: &'a DictValuesSlice,
    code: u32,
    scratch: &mut Vec<u8>,
    fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    #[cfg(test)] render_metrics: Option<&TopKRenderMetrics>,
    admit_scratch: &mut impl FnMut(usize) -> DataFusionResult<()>,
) -> DataFusionResult<Option<ResolvedPartBytes<'a>>> {
    let DictValuesSlice::FrontCodedFingerprints(entry) = slice else {
        return Ok(slice.get_opt_bytes(code)?.map(ResolvedPartBytes::Borrowed));
    };
    #[cfg(test)]
    if let Some(metrics) = render_metrics {
        let block_entries =
            vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE.min(entry.table.len());
        metrics
            .max_compressed_restart_entries
            .fetch_max(block_entries, Ordering::Relaxed);
    }
    let sc = fc_scratch.get_or_insert_with(|| entry.resolution_scratch());
    let mut admit_err: Option<DataFusionError> = None;
    let resolved = entry.with_resolved_entry_bytes(code, sc, |opt| {
        let Some(bytes) = opt else {
            return false;
        };
        if bytes.len() > scratch.capacity()
            && let Err(err) = admit_scratch(bytes.len() - scratch.capacity())
        {
            admit_err = Some(err);
            return false;
        }
        scratch.clear();
        scratch.extend_from_slice(bytes);
        true
    })?;
    if let Some(err) = admit_err {
        return Err(err);
    }
    Ok(resolved.then_some(ResolvedPartBytes::Scratch))
}

/// Retained multi-column part source exported through [`FrontLightPartTable`].
enum MultiKeyPartSource {
    Dict(Vec<DictValuesSlice>),
    Arrow(Vec<arrow::array::ArrayRef>),
}

impl MultiKeyPartSource {
    /// Resolves key `key_idx`'s bytes for `code` without decoding unrelated blocks.
    fn resolve_key_bytes_into<'a>(
        &'a self,
        key_idx: usize,
        code: u32,
        scratch: &mut Vec<u8>,
        fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Option<ResolvedPartBytes<'a>>> {
        match self {
            Self::Dict(slices) => {
                let s = slices.get(key_idx).ok_or_else(|| {
                    DataFusionError::Internal(format!("multi-key index {key_idx} out of bounds"))
                })?;
                resolve_dict_slice_bytes_into(
                    s,
                    code,
                    scratch,
                    fc_scratch,
                    #[cfg(test)]
                    None,
                    &mut |_| Ok(()),
                )
            }
            Self::Arrow(cols) => {
                let c = cols.get(key_idx).ok_or_else(|| {
                    DataFusionError::Internal(format!("multi-key index {key_idx} out of bounds"))
                })?;
                Ok(arrow_bytes_at(c, code as usize)?.map(ResolvedPartBytes::Borrowed))
            }
        }
    }
}

/// Retained dictionary and Arrow fallback part table exported to multi-key callers.
pub(crate) struct FrontLightPartTable {
    parts_by_id: Vec<Option<MultiKeyPartSource>>,
}

impl FrontLightPartTable {
    /// Returns an empty part table for zero-morsel plans.
    pub(crate) const fn empty() -> Self {
        Self {
            parts_by_id: Vec::new(),
        }
    }

    /// Streams decoded bytes for `records`' key column `slots.2` into `push`,
    /// polling cancellation every `<= 1,024` records.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, representative lookup errors, or decoding errors.
    pub(crate) fn visit_key_bytes(
        &self,
        records: &[&[u64]],
        slots: (usize, usize, usize),
        _exec_ctx: &mut vortex::array::ExecutionCtx,
        cancel: &CancellationToken,
        mut push: impl FnMut(Option<&[u8]>) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let (rep_off, null_word, key_idx) = slots;
        let null_bit = 1_u64 << key_idx;
        let (mut scratch, mut fc_scratch) = (Vec::new(), None);
        for (idx, &rec) in records.iter().enumerate() {
            if idx.trailing_zeros() >= 10 {
                crate::oracle::engine::topk::check_cancel(cancel)?;
            }
            if (rec[null_word] & null_bit) != 0
                || self
                    .resolve_key_bytes_with_scratch(
                        rec[rep_off],
                        key_idx,
                        &mut scratch,
                        &mut fc_scratch,
                    )?
                    .is_none()
            {
                push(None)?;
            } else {
                push(Some(scratch.as_slice()))?;
            }
        }
        Ok(())
    }

    /// Resolves key `key_idx`'s payload for encoded `rep_word` into `scratch`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `part_id` is missing or decoding fails.
    pub(crate) fn resolve_key_bytes_at(
        &self,
        rep_word: u64,
        key_idx: usize,
        scratch: &mut Vec<u8>,
        _exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> DataFusionResult<Option<()>> {
        let mut fc_scratch = None;
        self.resolve_key_bytes_with_scratch(rep_word, key_idx, scratch, &mut fc_scratch)
    }

    /// Resolves key `key_idx`'s payload reusing `fc_scratch` across calls.
    fn resolve_key_bytes_with_scratch(
        &self,
        rep_word: u64,
        key_idx: usize,
        scratch: &mut Vec<u8>,
        fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Option<()>> {
        if rep_word == crate::oracle::engine::MINCODE_NONE {
            return Ok(None);
        }
        let rep = crate::oracle::engine::key::CodeRepresentative::from_word(rep_word);
        let src = self
            .parts_by_id
            .get(rep.part() as usize)
            .and_then(Option::as_ref)
            .ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "missing FrontLight part_id {} for key {key_idx}",
                    rep.part()
                ))
            })?;
        match src.resolve_key_bytes_into(key_idx, rep.code(), scratch, fc_scratch)? {
            Some(ResolvedPartBytes::Borrowed(bytes)) => {
                scratch.clear();
                scratch.extend_from_slice(bytes);
                Ok(Some(()))
            }
            Some(ResolvedPartBytes::Scratch) => Ok(Some(())),
            None => Ok(None),
        }
    }
}

/// Multi-key FrontLight scan contract consumed by `VortexAggregateExec`.
pub(crate) struct MultiKeyFrontLightSpec {
    /// Filtered file scan config whose projected schema aligns with `key_scan_cols`.
    pub(crate) file_scan_config: FileScanConfig,
    /// Underlying Vortex file source.
    pub(crate) vortex_source: Arc<VortexSource>,
    /// Projected column indices for each string/binary grouping key.
    pub(crate) key_scan_cols: Vec<usize>,
    /// Arrow field descriptors aligned with `key_scan_cols`.
    pub(crate) key_fields: Vec<arrow::datatypes::FieldRef>,
    /// Optional key-column index (`0..K`) for each `AggKind::Count`, `None` for `CountStar`.
    pub(crate) agg_key_indices: Vec<Option<usize>>,
}

/// Output of Phase-1 multi-key [`FrontLight`] + `T1` + [`BlockStore`] ingestion.
pub(crate) struct MultiKeyFrontLightScanOutput {
    /// Compiled engine record descriptor (`key_words = 2*K + 1`).
    pub(crate) desc: crate::oracle::engine::RecordDesc,
    /// Slot indices aligned with `VortexAggregateSpec::aggs`.
    pub(crate) agg_slot_indices: Vec<usize>,
    /// Representative `MinCode` slot indices aligned with `key_scan_cols`.
    pub(crate) rep_slots: Vec<usize>,
    /// Worker-local partitioned block stores ready for `OwnerFold`.
    pub(crate) stores: Vec<crate::oracle::engine::block_store::BlockStore>,
    /// Retained dictionary / fallback sources keyed by `part_id`.
    pub(crate) parts_table: FrontLightPartTable,
    /// Estimated total groups across partitions.
    pub(crate) groups_est: u64,
}

/// Extracts optional byte slice from a supported Arrow string/binary array at `row`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `col` has an unsupported array type.
fn arrow_bytes_at(col: &arrow::array::ArrayRef, row: usize) -> DataFusionResult<Option<&[u8]>> {
    use arrow::array::{
        Array as _, BinaryArray, BinaryViewArray, LargeBinaryArray, LargeStringArray, StringArray,
        StringViewArray,
    };
    if col.is_null(row) {
        return Ok(None);
    }
    let any = col.as_any();
    let bytes = if let Some(a) = any.downcast_ref::<StringArray>() {
        a.value(row).as_bytes()
    } else if let Some(a) = any.downcast_ref::<LargeStringArray>() {
        a.value(row).as_bytes()
    } else if let Some(a) = any.downcast_ref::<StringViewArray>() {
        a.value(row).as_bytes()
    } else if let Some(a) = any.downcast_ref::<BinaryArray>() {
        a.value(row)
    } else if let Some(a) = any.downcast_ref::<LargeBinaryArray>() {
        a.value(row)
    } else if let Some(a) = any.downcast_ref::<BinaryViewArray>() {
        a.value(row)
    } else {
        return Err(DataFusionError::Execution(format!(
            "unsupported Arrow key column type {:?}",
            col.data_type()
        )));
    };
    Ok(Some(bytes))
}

/// Builds an Arrow string/binary column of `len` elements using `value_at(row)`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on invalid UTF-8 or unsupported key types.
fn build_engine_key_col_from_fn<'a>(
    len: usize,
    key_type: &DataType,
    total_payload: usize,
    mut value_at: impl FnMut(usize) -> Option<&'a [u8]>,
) -> DataFusionResult<arrow::array::ArrayRef> {
    use arrow::array::{
        ArrayRef as ArrowArrayRef, BinaryBuilder, BinaryViewBuilder, LargeBinaryBuilder,
        LargeStringBuilder, StringBuilder, StringViewBuilder,
    };

    fn as_utf8(bytes: &[u8]) -> DataFusionResult<&str> {
        std::str::from_utf8(bytes)
            .map_err(|e| DataFusionError::Execution(format!("invalid utf8 key: {e}")))
    }

    macro_rules! finish_str {
        ($builder:expr) => {{
            let mut b = $builder;
            for i in 0..len {
                match value_at(i) {
                    Some(bytes) => b.append_value(as_utf8(bytes)?),
                    None => b.append_null(),
                }
            }
            Arc::new(b.finish())
        }};
    }
    macro_rules! finish_bin {
        ($builder:expr) => {{
            let mut b = $builder;
            (0..len).for_each(|i| b.append_option(value_at(i)));
            Arc::new(b.finish())
        }};
    }
    let col: ArrowArrayRef = match key_type {
        DataType::Utf8 => finish_str!(StringBuilder::with_capacity(len, total_payload)),
        DataType::LargeUtf8 => finish_str!(LargeStringBuilder::with_capacity(len, total_payload)),
        DataType::Utf8View => finish_str!(StringViewBuilder::with_capacity(len)),
        DataType::Binary => finish_bin!(BinaryBuilder::with_capacity(len, total_payload)),
        DataType::LargeBinary => finish_bin!(LargeBinaryBuilder::with_capacity(len, total_payload)),
        DataType::BinaryView => finish_bin!(BinaryViewBuilder::with_capacity(len)),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported engine key output type {other:?}"
            )));
        }
    };
    Ok(col)
}

/// Target `T1` workspace size (`512 KiB` = `65,536` `u64` words) on normal pools.
const DEFAULT_T1_WORDS: usize = 65_536;

/// Minimum `T1` workspace size (`8,192` `u64` words = `64 KiB`) on tighter pools.
const MIN_T1_WORDS: usize = 8_192;

/// Target [`FrontLight`] workspace size (`65,536` `u64` words = `512 KiB`).
const DEFAULT_FRONT_WORDS: usize = 65_536;

/// Prepared scheduler, pool, worker-seed, and `FrontLightScanShared` builder output.
struct FrontLightLaunchBundle {
    seeds: Vec<(usize, GroupedWorkerSeed)>,
    reservation: FusedReservation,
}

/// Seeded scheduler, pool, worker claims, and initial workspace bounds.
struct PreparedFrontLightSeeds {
    scheduler: Arc<MorselScheduler>,
    scan_pool: Arc<SharedFileScanPool>,
    parallel_row_range: bool,
    bundle: FrontLightLaunchBundle,
    t1_plan: crate::oracle::engine::t1::T1Plan,
    pbits: u8,
    t1_words: usize,
    front_words: usize,
}

/// Raw stores and part entries collected across parallel [`FrontLight`] workers.
struct RawFrontLightWorkersOut {
    stores: Vec<crate::oracle::engine::block_store::BlockStore>,
    pbits: u8,
    total_parts: usize,
    parts: Vec<(u32, WorkerPartEntry)>,
    null_rows: u64,
}

/// Outputs collected from all [`FrontLight`] scan workers before merge folding.
struct FrontLightScanPhaseOutput {
    layout: Arc<EngineCountLayout>,
    pbits: u8,
    stores: Vec<crate::oracle::engine::block_store::BlockStore>,
    parts_by_id: Vec<Option<RetainedPartSource>>,
    null_rows: u64,
}

/// Bundles scan metadata for [`launch_front_light_workers`].
struct FrontLightScanReq {
    vortex_source: Arc<VortexSource>,
    file_scan_config: FileScanConfig,
    key_scan_cols: Vec<usize>,
    key_fields: Vec<arrow::datatypes::FieldRef>,
    work_diag: Option<DictWorkDiagnosticCounts>,
    substrate: Option<DictGroupSubstrateMetrics>,
    allow_fp_only: bool,
    use_plan_phase: bool,
    #[cfg(test)]
    worker_barrier: Option<Arc<tokio::sync::Barrier>>,
    #[cfg(test)]
    active_workers: Option<Arc<AtomicUsize>>,
}

/// Reserves scheduler / pool state and claims initial per-worker [`GroupedWorkerSeed`]s.
///
/// # Errors
///
/// Propagates scheduler, scan-pool, and reservation failures from
/// [`PreparedGroupedScan::try_new`] and `T1` plan-sizing errors.
fn prepare_front_light_seeds(
    filtered_config: &FileScanConfig,
    vortex_source: &VortexSource,
    object_store: &Arc<dyn ObjectStore>,
    layout: &EngineCountLayout,
    target_partitions: usize,
    use_plan_phase: bool,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<Option<PreparedFrontLightSeeds>> {
    use crate::oracle::engine::front_light::{LIGHT_MIN_CODES, detect_host_machine_facts};
    use crate::oracle::engine::t1::T1Plan;

    let per_worker_min =
        (MIN_T1_WORDS + active_front_words(&layout.front_plan, LIGHT_MIN_CODES)) * size_of::<u64>();
    let Some(PreparedGroupedScan {
        scheduler,
        scan_pool,
        seeds,
        parallel_row_range,
        reservation,
    }) = PreparedGroupedScan::try_new(
        filtered_config,
        vortex_source,
        object_store,
        target_partitions,
        pool,
        per_worker_min,
        "FusedDictGroupExec[engine_sched]",
    )?
    else {
        return Ok(None);
    };
    let (_, planned_front_words) = choose_engine_worker_words(filtered_config, seeds.len(), pool);
    let front_words = active_front_words(&layout.front_plan, planned_front_words);
    let (t1_plan, t1_words, pbits) = if use_plan_phase {
        plan_front_light_t1_budget(
            &layout.desc,
            layout.groups_est,
            filtered_config,
            seeds.len(),
            pool,
        )?
    } else {
        let (words, _) = choose_engine_worker_words(filtered_config, seeds.len(), pool);
        let plan = T1Plan {
            machine: detect_host_machine_facts(),
            groups: layout.groups_est,
            pinned_partition_bits: Some(FRONT_LIGHT_PBITS),
            ..T1Plan::default()
        };
        (plan, words, FRONT_LIGHT_PBITS)
    };
    Ok(Some(PreparedFrontLightSeeds {
        scheduler,
        scan_pool,
        parallel_row_range,
        bundle: FrontLightLaunchBundle { seeds, reservation },
        t1_plan,
        pbits,
        t1_words,
        front_words,
    }))
}

/// Maps `(part_id, WorkerPartEntry)` list into an indexed `Vec<Option<T>>`.
fn pack_parts_table<T>(
    total_parts: usize,
    all_parts: Vec<(u32, WorkerPartEntry)>,
    mut map: impl FnMut(WorkerPartEntry) -> Option<T>,
) -> Vec<Option<T>> {
    let mut table: Vec<Option<T>> = (0..total_parts).map(|_| None).collect();
    for (part_id, entry) in all_parts {
        if let Some(slot) = table.get_mut(part_id as usize) {
            *slot = map(entry);
        }
    }
    table
}

/// Plans grant- and cardinality-aware `(t1_plan, t1_words, common_pbits)` via
/// [`T1Plan::plan_phase`] so [`FrontLight`] ingest (`T1` + `BlockStore`) and
/// [`OwnerFold`] merge share identical radix partitioning.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` headroom cannot
/// satisfy minimum `T1` storage per worker.
fn plan_front_light_t1_budget(
    desc: &crate::oracle::engine::RecordDesc,
    groups_est: u64,
    filtered_config: &FileScanConfig,
    worker_count: usize,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<(crate::oracle::engine::t1::T1Plan, usize, u8)> {
    use crate::oracle::engine::front_light::detect_host_machine_facts;
    use crate::oracle::engine::t1::T1Plan;

    let workers = worker_count.max(1);
    let per_worker_grant = match pool.memory_limit() {
        MemoryLimit::Finite(limit) => limit.saturating_sub(pool.reserved()) / workers,
        MemoryLimit::Infinite | MemoryLimit::Unknown => usize::MAX,
    };
    let (total_file_bytes, mut est_rows, has_row_stats) = scan_config_size_stats(filtered_config);
    if !has_row_stats {
        est_rows = if total_file_bytes > 0 {
            (total_file_bytes / 16).max(1)
        } else {
            1
        };
    }
    let phase_plan = T1Plan::plan_phase(
        desc,
        est_rows,
        groups_est.max(16),
        u16::try_from(workers).unwrap_or(u16::MAX),
        per_worker_grant,
        detect_host_machine_facts(),
    )?;
    let planned_words = phase_plan.worker_storage_bytes / size_of::<u64>();
    let t1_words = if (has_row_stats && est_rows <= 16_384) || total_file_bytes <= 512 * 1024 {
        const SMALL_T1_WORDS: usize = 4_096;
        planned_words.min(SMALL_T1_WORDS)
    } else {
        planned_words
    };
    Ok((
        phase_plan.t1_plan,
        t1_words,
        phase_plan.common_pbits,
    ))
}

/// Returns the per-worker [`FrontLight`] storage words `plan` can touch.
///
/// A [`FrontPlan::is_bypass_only`](crate::oracle::engine::front_light::FrontPlan::is_bypass_only)
/// plan latches decline when [`FrontLight`] opens, so every window bypasses it
/// and its counters are never written: such work requests `0` words, reserving
/// and zeroing no [`FrontLight`] storage. Plans that can admit windows keep
/// `planned`, so transitions between [`FrontLight`] and bypass are unchanged.
fn active_front_words(plan: &crate::oracle::engine::front_light::FrontPlan, planned: usize) -> usize {
    if plan.is_bypass_only() { 0 } else { planned }
}

/// Chooses bounded per-worker `T1` and [`FrontLight`] word sizes based on
/// input volume, finite pool headroom, and active worker count.
fn choose_engine_worker_words(
    filtered_config: &FileScanConfig,
    worker_count: usize,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> (usize, usize) {
    use crate::oracle::engine::front_light::LIGHT_MIN_CODES;

    const SMALL_T1_WORDS: usize = 4_096;

    let (total_file_bytes, est_rows, has_row_stats) = scan_config_size_stats(filtered_config);
    if (has_row_stats && est_rows <= 16_384) || total_file_bytes <= 512 * 1024 {
        return (SMALL_T1_WORDS, LIGHT_MIN_CODES);
    }

    if let MemoryLimit::Finite(limit) = pool.memory_limit() {
        let avail = limit.saturating_sub(pool.reserved());
        let per_worker = avail / worker_count.max(1);
        let t1_words = (per_worker / 4 / 8).clamp(MIN_T1_WORDS, DEFAULT_T1_WORDS);
        let front_words = (per_worker / 4 / 8).clamp(LIGHT_MIN_CODES, DEFAULT_FRONT_WORDS);
        (t1_words, front_words)
    } else {
        (DEFAULT_T1_WORDS, DEFAULT_FRONT_WORDS)
    }
}

/// Sums total file bytes and estimated rows from `filtered_config` statistics.
fn scan_config_size_stats(filtered_config: &FileScanConfig) -> (u64, u64, bool) {
    let (mut total_bytes, mut est_rows, mut has_stats) = (0_u64, 0_u64, false);
    for group in &filtered_config.file_groups {
        for file in group.files() {
            total_bytes = total_bytes.saturating_add(file.object_meta.size);
            if let Some(rows) = file
                .statistics
                .as_ref()
                .and_then(|s| s.num_rows.get_value().copied())
            {
                has_stats = true;
                est_rows = est_rows.saturating_add(u64::try_from(rows).unwrap_or(u64::MAX));
            }
        }
    }
    (total_bytes, est_rows, has_stats)
}

/// Estimates distinct group cardinality from scan statistics or file byte sizes.
fn estimate_front_light_groups(filtered_config: &FileScanConfig) -> u64 {
    let (total_bytes, est_rows, has_row_stats) = scan_config_size_stats(filtered_config);
    if has_row_stats && est_rows > 0 {
        (est_rows / 16).clamp(64, 1 << 20)
    } else if total_bytes > 0 {
        (total_bytes / 64).clamp(64, 1 << 20)
    } else {
        1_024
    }
}

/// Physical record layout shared across [`FrontLight`], `T1`, [`BlockStore`],
/// and [`OwnerFold`] for single- and multi-column dictionary-code scans.
#[derive(Clone)]
struct EngineCountLayout {
    desc: crate::oracle::engine::RecordDesc,
    front_plan: crate::oracle::engine::front_light::FrontPlan,
    count_slot: usize,
    rep_slot: usize,
    rep_slots: Vec<usize>,
    nonnull_count_slot: Option<usize>,
    nonnull_slots: Vec<Option<usize>>,
    sort_count_agg_offset: usize,
    having_count_agg_offset: Option<usize>,
    having_min_count: u64,
    groups_est: u64,
}

impl EngineCountLayout {
    /// Builds and validates the engine record and [`FrontPlan`] descriptors for `spec`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if record layout validation fails.
    #[cfg(test)]
    fn try_new(
        spec: &FusedDictGroupSpec,
        top_k: Option<DictTopKSpec>,
        having: Option<DictHavingCountFloor>,
    ) -> DataFusionResult<Self> {
        Self::try_new_inner(spec, &spec.file_scan_config, top_k, having, None, false)
    }

    /// Builds and validates descriptors using `filtered_config` and cooperative cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if record layout validation fails.
    fn try_new_with_config(
        spec: &FusedDictGroupSpec,
        filtered_config: &FileScanConfig,
        top_k: Option<DictTopKSpec>,
        having: Option<DictHavingCountFloor>,
        cancel: Option<CancellationToken>,
    ) -> DataFusionResult<Self> {
        Self::try_new_inner(spec, filtered_config, top_k, having, cancel, true)
    }

    fn try_new_inner(
        spec: &FusedDictGroupSpec,
        filtered_config: &FileScanConfig,
        top_k: Option<DictTopKSpec>,
        having: Option<DictHavingCountFloor>,
        cancel: Option<CancellationToken>,
        allow_compact_4w: bool,
    ) -> DataFusionResult<Self> {
        use crate::oracle::engine::front_light::{FrontCostFacts, FrontPlan};
        use crate::oracle::engine::{RecordDesc, SlotKind};

        let has_nonnull = spec.aggs.iter().any(|a| matches!(a, DictGroupAggKind::CountSameCol));
        let mut slots = vec![SlotKind::Count, SlotKind::MinCode];
        let nonnull_count_slot = has_nonnull.then(|| { slots.push(SlotKind::Count); 2 });
        let compact_4w = allow_compact_4w && !has_nonnull;
        let (kw, nullable, validity) = if compact_4w {
            (2, false, false)
        } else {
            (3, true, true)
        };
        let desc = RecordDesc::try_new(kw, 2, &slots, Some(0), validity)?;
        let groups_est = estimate_front_light_groups(filtered_config);
        let front_plan = FrontPlan::single_str(
            desc.clone(), 0, Some(1), nonnull_count_slot, nullable, groups_est, FrontCostFacts::detect_host(),
        )?
        .with_cancel(cancel);
        let count_off = desc.slots[0].offset;
        let nn_off = nonnull_count_slot.map_or(count_off, |s| desc.slots[s].offset);
        let agg_off = |idx: usize| {
            if matches!(spec.aggs.get(idx), Some(DictGroupAggKind::CountSameCol)) { nn_off } else { count_off }
        };
        let sort_count_agg_offset = top_k.map_or(count_off, |tk| agg_off(tk.count_agg_idx));
        let (having_count_agg_offset, having_min_count) =
            having.map_or((None, 0), |hf| (Some(agg_off(hf.count_agg_idx)), hf.min_count));
        Ok(Self {
            desc, front_plan, count_slot: 0, rep_slot: 1, rep_slots: vec![1],
            nonnull_count_slot, nonnull_slots: vec![nonnull_count_slot],
            sort_count_agg_offset, having_count_agg_offset, having_min_count, groups_est,
        })
    }

    /// Builds descriptors for a multi-key string/binary dictionary scan.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if record width or slots exceed limits.
    fn try_new_multi_key(
        key_scan_cols: &[usize],
        agg_key_indices: &[Option<usize>],
        filtered_config: &FileScanConfig,
        cancel: Option<CancellationToken>,
    ) -> DataFusionResult<(Self, Vec<usize>)> {
        use crate::oracle::engine::front_light::{FrontCostFacts, FrontKeyDesc, FrontPlan};
        use crate::oracle::engine::{RecordDesc, SlotKind};

        let nkeys = key_scan_cols.len();
        let mut slots = vec![SlotKind::Count];
        let rep_slots: Vec<usize> = (0..nkeys).map(|_| { let s = slots.len(); slots.push(SlotKind::MinCode); s }).collect();
        let mut nonnull_slots = vec![None; nkeys];
        let agg_slot_indices = agg_key_indices
            .iter()
            .map(|&key_opt| match key_opt {
                Some(k) => *nonnull_slots[k].get_or_insert_with(|| { let s = slots.len(); slots.push(SlotKind::Count); s }),
                None => 0,
            })
            .collect();
        let kw = nkeys * 2 + 1;
        let desc = RecordDesc::try_new(kw, kw, &slots, Some(0), true)?;
        let keys: Vec<FrontKeyDesc> = (0..nkeys)
            .map(|k| FrontKeyDesc { rep_slot: Some(rep_slots[k]), nonnull_count_slot: nonnull_slots[k], nullable: true })
            .collect();
        let groups_est = estimate_front_light_groups(filtered_config);
        let front_plan =
            FrontPlan::try_new(desc.clone(), 0, &keys, groups_est, FrontCostFacts::detect_host())?
                .with_cancel(cancel);
        let layout = Self {
            desc, front_plan, count_slot: 0, rep_slot: rep_slots[0], rep_slots,
            nonnull_count_slot: None, nonnull_slots,
            sort_count_agg_offset: 0, having_count_agg_offset: None, having_min_count: 0, groups_est,
        };
        Ok((layout, agg_slot_indices))
    }
}

/// Owned execution inputs for [`execute_dict_group_scan`].
struct DictGroupScanCtx {
    /// Immutable grouped-scan specification.
    spec: Arc<FusedDictGroupSpec>,
    /// DataFusion task context supplying memory pool, object store, and config.
    context: Arc<TaskContext>,
    /// Optional single-partition index in `AggregateOutputMode::Partial`.
    partition_filter: Option<usize>,
    /// Optional count-descending Top-K contract.
    top_k: Option<DictTopKSpec>,
    /// Optional `HAVING COUNT(*) >= min_count` lower bound.
    having_count_floor: Option<DictHavingCountFloor>,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<DictWorkDiagnosticCounts>,
    /// Substrate diagnostic counter handles.
    substrate: DictGroupSubstrateMetrics,
    /// Optional execution-local test hooks.
    #[cfg(test)]
    test_hooks: Option<DictExecTestHooks>,
}

/// Drains `join_set` of generic dictionary scan workers, aborting and draining
/// siblings on cancellation, worker error, or join failure.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or join failure, or
/// propagates the first worker error.
async fn drain_generic_scan_workers(
    join_set: &mut JoinSet<DataFusionResult<(DictGroupAccumulator, FusedReservation)>>,
    exec_cancel: &CancellationToken,
    worker_count: usize,
) -> DataFusionResult<Vec<(DictGroupAccumulator, FusedReservation)>> {
    let mut partials: Vec<(DictGroupAccumulator, FusedReservation)> =
        Vec::with_capacity(worker_count);
    while let Some(joined) = tokio::select! {
        biased;
        () = exec_cancel.cancelled() => {
            abort_and_drain_join_set(join_set).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = join_set.join_next() => res,
    } {
        let (acc, res) = match joined {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                exec_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                exec_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "morsel worker join error: {join_err}"
                )));
            }
        };
        if !acc.is_empty() {
            partials.push((acc, res));
        }
    }
    Ok(partials)
}

impl DictGroupScanCtx {
    /// Resolves and binds the query-scoped attempt cancellation token and
    /// memory pool onto `self.spec.vortex_source`, returning an execution-local
    /// child [`CancellationToken`].
    fn bind_exec_cancel(
        &self,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> CancellationToken {
        #[cfg(test)]
        let cancel_override = self
            .test_hooks
            .as_ref()
            .and_then(|h| h.cancel_override.clone());
        #[cfg(not(test))]
        let cancel_override: Option<CancellationToken> = None;

        let attempt_cancel = cancel_override.or_else(|| {
            crate::oracle::bindings::bindings_for_task(&self.context)
                .ok()
                .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()))
        });
        // Bind the query-scoped `attempt_cancel` (NEVER the per-partition
        // `CancelOnDropGuard`-backed `exec_cancel`) into the shared
        // `vortex_source` so one partition finishing in
        // `AggregateOutputMode::Partial` cannot cancel concurrent sibling
        // partitions.
        crate::oracle::vortex_scan::bind_source_attempt_context(
            &self.spec.vortex_source,
            attempt_cancel.clone(),
            Some(Arc::clone(pool)),
        );
        match &attempt_cancel {
            Some(parent) => parent.child_token(),
            None => CancellationToken::new(),
        }
    }

    /// Runs the generic work-stealing morsel scan workers and returns all
    /// non-empty worker-local partial accumulators with their reservations.
    ///
    /// # Errors
    ///
    /// Propagates any scheduling, scan, cancellation, or memory-pool error.
    async fn run_generic_scan_workers(
        &self,
        filtered_config: &FileScanConfig,
        object_store: &Arc<dyn ObjectStore>,
        target_partitions: usize,
        exec_cancel: &CancellationToken,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> DataFusionResult<Vec<(DictGroupAccumulator, FusedReservation)>> {
        let per_worker_min =
            size_of::<PrimitiveTileScratch<u32>>().max(MIN_SCRATCH_RESERVATION_BYTES);
        let Some(PreparedGroupedScan {
            scheduler,
            scan_pool,
            seeds,
            parallel_row_range,
            reservation: scheduler_reservation,
        }) = PreparedGroupedScan::try_new(
            filtered_config,
            &self.spec.vortex_source,
            object_store,
            target_partitions,
            pool,
            per_worker_min,
            "FusedDictGroupExec[scheduler]",
        )?
        else {
            return Ok(Vec::new());
        };

        #[cfg(test)]
        if let Some(ref hooks) = self.test_hooks {
            hooks.spawned_workers.store(seeds.len(), Ordering::Relaxed);
        }

        let worker_count = seeds.len();
        let shared_worker = Arc::new(MorselWorkerShared {
            scheduler: Arc::clone(&scheduler),
            scan_pool: Arc::clone(&scan_pool),
            parallel_row_range,
            spec: Arc::clone(&self.spec),
            object_store: Arc::clone(object_store),
            cancel: Some(exec_cancel.clone()),
            work_diag: self.work_diag.clone(),
            substrate: self.substrate.clone(),
            pool: Arc::clone(pool),
            #[cfg(test)]
            worker_barrier: self
                .test_hooks
                .as_ref()
                .and_then(|h| h.worker_barrier.clone()),
            #[cfg(test)]
            active_workers: self
                .test_hooks
                .as_ref()
                .map(|h| Arc::clone(&h.active_workers)),
        });
        let partials = if worker_count == 1 {
            let (worker_idx, seed) = seeds
                .into_iter()
                .next()
                .expect("worker_count == 1 guarantees one seed");
            let work = run_morsel_worker(worker_idx, seed, Arc::clone(&shared_worker));
            let partial = tokio::select! {
                biased;
                () = exec_cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                res = work => res?,
            };
            vec![partial]
        } else {
            let mut join_set: JoinSet<DataFusionResult<(DictGroupAccumulator, FusedReservation)>> =
                JoinSet::new();
            for (worker_idx, seed) in seeds {
                join_set.spawn(run_morsel_worker(
                    worker_idx,
                    seed,
                    Arc::clone(&shared_worker),
                ));
            }
            drain_generic_scan_workers(&mut join_set, exec_cancel, worker_count).await?
        };
        drop(shared_worker);
        drop(scan_pool);
        drop(scheduler);
        drop(scheduler_reservation);
        Ok(partials)
    }

    /// Emits a single-accumulator or sequentially-merged result batch under a
    /// dedicated output [`FusedReservation`].
    ///
    /// # Errors
    ///
    /// Propagates any memory-pool, merge, or Arrow emission error.
    fn merge_sequential_and_emit(
        &self,
        mut partials: Vec<(DictGroupAccumulator, FusedReservation)>,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> DataFusionResult<RetainedBatches> {
        let largest_idx = partials
            .iter()
            .enumerate()
            .max_by_key(|(_, (a, _))| a.len())
            .map_or(0, |(idx, _)| idx);
        let (mut final_acc, mut final_reservation) = partials.swap_remove(largest_idx);

        for (partial, partial_reservation) in partials {
            let reg_growth = final_acc
                .registry_growth_bytes(partial.registry().dicts().len())
                .saturating_add(partial.registry().varbinview_bytes());
            let ext_hint = if final_acc.has_extremum() {
                partial.allocated_bytes()
            } else {
                0
            };
            let merge_budget = final_acc
                .allocated_bytes()
                .saturating_add(final_acc.worst_case_growth_bytes_for_lengths(
                    partial.len(),
                    partial.out_of_line_key_lengths(),
                ))
                .saturating_add(reg_growth)
                .saturating_add(ext_hint);
            final_reservation.sync_exact(merge_budget)?;
            final_acc.merge_from(partial)?;
            drop(partial_reservation);
            final_reservation.sync_exact(final_acc.allocated_bytes())?;
        }

        let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", pool);
        let batch = final_acc.emit_batch_with_reservation(
            &EmitBatchOpts {
                output_schema: &self.spec.output_schema,
                key_output_type: &self.spec.key_output_type,
                output_mode: self.spec.output_mode,
                top_k: self.top_k,
                having_count_floor: self.having_count_floor,
                work_diag: self.work_diag.as_ref(),
            },
            Some(pool),
            Some((&mut output_res, 0)),
        )?;
        drop(final_acc);
        drop(final_reservation);
        Ok(RetainedBatches::single(batch, output_res))
    }
}

/// Runs the dictionary-domain grouped scan across bounded parallel
/// `MorselScheduler` + `JoinSet` workers (`W = min(target_partitions, actual_morsels)`,
/// restricted to `partition_filter`'s file group in `Partial` mode) and emits
/// the result [`RecordBatch`]es.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on memory-pool refusal,
/// [`DataFusionError::Execution`] on cancellation or worker join failure, or
/// propagates any object-store, Vortex decoding, or emission error. All sibling
/// workers are aborted and drained before returning any error.
async fn execute_dict_group_scan(ctx: DictGroupScanCtx) -> DataFusionResult<RetainedBatches> {
    let pool = Arc::clone(ctx.context.memory_pool());
    let exec_cancel = ctx.bind_exec_cancel(&pool);
    let _exec_cancel_guard = CancelOnDropGuard(exec_cancel.clone());
    if exec_cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let filtered_config =
        filter_scan_config_for_partition(&ctx.spec.file_scan_config, ctx.partition_filter);
    let total_files: usize = filtered_config
        .file_groups
        .iter()
        .map(|fg| fg.files().len())
        .sum();
    if total_files == 0 {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    }

    let object_store = ctx
        .context
        .runtime_env()
        .object_store(&ctx.spec.file_scan_config.object_store_url)?;
    let target_partitions = ctx.context.session_config().target_partitions().max(1);

    if ctx.spec.output_mode != AggregateOutputMode::Partial
        && ctx.top_k.is_some_and(|tk| tk.limit == 0)
    {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    }

    if let Some(retained) = try_execute_engine_group(
        &ctx,
        &filtered_config,
        &object_store,
        target_partitions,
        &exec_cancel,
        &pool,
    )
    .await?
    {
        return Ok(retained);
    }

    let partials = ctx
        .run_generic_scan_workers(
            &filtered_config,
            &object_store,
            target_partitions,
            &exec_cancel,
            &pool,
        )
        .await?;
    if partials.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    }

    let total_groups: usize = partials.iter().map(|(a, _)| a.len()).sum();
    if partials.len() > 1 && total_groups >= PARALLEL_MERGE_THRESHOLD && target_partitions > 1 {
        return merge_partials_parallel_radix(
            partials,
            RadixMergeCtx {
                spec: &ctx.spec,
                target_partitions,
                top_k: ctx.top_k,
                having_count_floor: ctx.having_count_floor,
                work_diag: ctx.work_diag.as_ref(),
                cancel: Some(&exec_cancel),
                pool: &pool,
                #[cfg(test)]
                merge_barrier: None,
                #[cfg(test)]
                merge_stats: None,
            },
        )
        .await;
    }

    ctx.merge_sequential_and_emit(partials, &pool)
}

/// Attempts fast-path dictionary execution via `FrontLight` or `CountWalk`,
/// returning `Ok(None)` when the query is ineligible or declines before any
/// storage scan begins.
///
/// # Errors
///
/// Propagates execution, cancellation, memory-pool exhaustion
/// (`ResourcesExhausted`), and object-store errors, as well as
/// [`CountWalkFallback`] if any storage scan or file open has already started.
async fn try_execute_engine_group(
    ctx: &DictGroupScanCtx,
    filtered_config: &FileScanConfig,
    object_store: &Arc<dyn ObjectStore>,
    target_partitions: usize,
    exec_cancel: &CancellationToken,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<Option<RetainedBatches>> {
    if is_front_light_engine_eligible(&ctx.spec, ctx.top_k, ctx.having_count_floor) {
        return execute_front_light_count_group(
            ctx,
            filtered_config,
            object_store,
            target_partitions,
            exec_cancel,
            pool,
        )
        .await
        .map(Some);
    }
    if is_countwalk_engine_eligible(&ctx.spec, ctx.top_k, ctx.having_count_floor) {
        match execute_countwalk_group(
            ctx,
            filtered_config,
            object_store,
            target_partitions,
            exec_cancel,
            pool,
        )
        .await
        {
            Ok(retained) => return Ok(Some(retained)),
            Err(DataFusionError::External(err))
                if err.is::<CountWalkFallback>()
                    && ctx.substrate.scans_built.value() == 0
                    && ctx.substrate.files_opened.value() == 0 =>
            {
                tracing::debug!(
                    "CountWalk group engine ineligible before storage scan; falling back to generic path"
                );
            }
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

/// Decodes an unexpanded [`FrontCodedFingerprintsOwner`] array into owned UTF-8
/// values before Arrow fallback execution, or returns `arr` unchanged when it
/// is already directly decodable.
///
/// # Errors
///
/// Propagates front-coded UTF-8 decoding errors when fallback expansion fails.
fn decode_fp_entry_for_arrow(
    arr: vortex::array::ArrayRef,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<vortex::array::ArrayRef> {
    crate::oracle::vortex_scan::expand_front_coded_values_for_arrow(arr, ctx)
}

/// Fast-path drain of precomputed fingerprints through one retained 4-word
/// bypass [`T1Bypass4Writer`](crate::oracle::engine::t1::T1Bypass4Writer):
/// the counter's live codes stream as one fixed-width
/// [`append_run`](crate::oracle::engine::t1::T1Bypass4Writer::append_run),
/// each valid code's `[fp_lo, fp_hi, count, rep]` record stored straight into
/// its partition slot (no staging or sorting), adding the NULL rows of codes
/// whose dictionary entry is NULL to `null_rows` as they are walked.
///
/// The walk follows the counter's density policy: a dense counter whose
/// touched list covers at least a third of the domain walks every code in
/// order (and may have stopped maintaining the list, see
/// [`LocalCodeCounter::record_tile_front`]), a sparser dense counter walks
/// the touched list, and a sparse counter walks its map. Every walked count
/// is cleared, so a successful drain leaves the counter empty.
///
/// A failed drain is retryable: each code walked before the failure is
/// either stored or added to `null_rows` exactly once, and the one record the
/// writer refused gets its count back, so draining the counter again through
/// a fresh writer emits every remaining record exactly once.
///
/// # Errors
///
/// Propagates cancellation, sink, and pool-exhaustion errors.
#[inline]
fn drain_fl_bypass4_fps(
    fl_cc: &mut LocalCodeCounter,
    mut writer: crate::oracle::engine::t1::T1Bypass4Writer<'_, '_>,
    store: &mut crate::oracle::engine::block_store::BlockStore,
    (part_id, binding, fps): (
        u32,
        &crate::oracle::vortex_scan::prepared_lanes::dict::PreparedDictBinding,
        &[[u64; 2]],
    ),
    cancel: Option<&CancellationToken>,
    null_rows: &mut u64,
) -> DataFusionResult<()> {
    use crate::oracle::engine::key::CodeRepresentative;
    use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;

    if fl_cc.is_empty() {
        return Ok(());
    }
    let mut record = |code: u32, count: u64| -> Option<DataFusionResult<[u64; 4]>> {
        if !binding.is_valid(code) {
            *null_rows = null_rows.saturating_add(count);
            return None;
        }
        let fp = fps[code as usize];
        Some(Ok([fp[0], fp[1], count, CodeRepresentative::new(part_id, code).word()]))
    };
    let cancelled = |i: usize| {
        (i > 0 && i.trailing_zeros() >= 10)
            .then(|| check_cw_cancel(cancel).err())
            .flatten()
    };
    let LocalCodeCounter { is_dense, dict_len, touched, sparse_counts, dense_counts, .. } = fl_cc;
    let run = if !*is_dense {
        let recs = sparse_counts.iter_mut().enumerate().filter_map(|(i, (&code, slot))| {
            if let Some(err) = cancelled(i) {
                return Some(Err(err));
            }
            let count = std::mem::take(slot);
            if count == 0 { None } else { record(code, count) }
        });
        writer.append_run(recs, store)
    } else if touched.len().saturating_mul(3) >= *dict_len {
        let limit = (*dict_len).min(dense_counts.len());
        let recs = (0_u32..).zip(&mut dense_counts[..limit]).filter_map(|(code, slot)| {
            let at = code as usize;
            if let Some(err) = cancelled(at) {
                return Some(Err(err));
            }
            if at + 32 < fps.len() {
                prefetch_slice_element(fps, at + 32);
            }
            let count = std::mem::take(slot);
            if count == 0 { None } else { record(code, count) }
        });
        writer.append_run(recs, store)
    } else {
        let t_len = touched.len();
        let recs = (0..t_len).filter_map(|i| {
            if let Some(err) = cancelled(i) {
                return Some(Err(err));
            }
            if i + 16 < t_len {
                prefetch_slice_element(dense_counts, touched[i + 16] as usize);
            }
            if i + 32 < t_len && (touched[i + 32] as usize) < fps.len() {
                prefetch_slice_element(fps, touched[i + 32] as usize);
            }
            let code = touched[i];
            let count = std::mem::take(&mut dense_counts[code as usize]);
            if count == 0 { None } else { record(code, count) }
        });
        writer.append_run(recs, store)
    };
    if let Err(err) = run {
        if let Some([_, _, count, rep]) = writer.take_refused() {
            let code = CodeRepresentative::from_word(rep).code();
            if *is_dense {
                dense_counts[code as usize] = count;
            } else {
                sparse_counts.insert(code, count);
            }
        }
        return Err(err);
    }
    if *is_dense {
        touched.clear();
    } else {
        sparse_counts.clear();
    }
    writer.finish();
    Ok(())
}

/// Unwraps `vortex.shared` and full-length `vortex.slice` shells around a
/// dictionary `values` array so zero-copy [`RetainedFlatDict`] and cached
/// front-coded handles remain directly recognizable.
fn unwrap_dict_values_shell(mut values: vortex::array::ArrayRef) -> vortex::array::ArrayRef {
    use crate::oracle::vortex_engine::vector::unwrap_shared;
    use vortex::array::arrays::Slice;
    use vortex::array::arrays::slice::SliceArraySlotsExt as _;

    loop {
        values = unwrap_shared(values);
        if let Some(sliced) = values.as_opt::<Slice>()
            && sliced.slice_range().start == 0
            && sliced.slice_range().end == sliced.child().len()
        {
            values = sliced.child().clone();
            continue;
        }
        return values;
    }
}

/// Computes a pre-decode identity key `(tag, ptr, len)` for `values` **before**
/// invoking [`resolve_dict_values_slice`] or [`PreparedDictBinding`] so warm
/// worker-local cache hits avoid validity-mask execution and cache lookups.
///
/// Callers storing an entry with tag `3` (raw unwrapped [`ArrayRef`]) MUST
/// retain a clone of the unwrapped `values` inside the cache entry so its
/// heap address cannot be reused while cached.
#[must_use]
fn dict_values_identity_key(values: &vortex::array::ArrayRef) -> (vortex::array::ArrayRef, (u8, usize, usize)) {
    use crate::oracle::vortex_scan::extract_front_coded_fingerprints;
    use crate::storage::file_cache::extract_retained_flat_dict;
    use vortex::array::arrays::VarBinView;

    let unwrapped = unwrap_dict_values_shell(values.clone());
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

/// Normalized leaf produced by [`unwrap_dict_leaves`] preserving dictionary
/// identity across `Shared`, `Slice`, `Chunked`, `Masked`, and `Filter` layers.
enum UnwrappedDictLeaf {
    /// Span whose ancestor or `Masked` validity is statically all-null.
    AllNull(usize),
    /// Dictionary leaf with unwrapped `values`, filtered/sliced `codes_span`,
    /// and conjoined ancestor validity layers.
    Dict {
        values: vortex::array::ArrayRef,
        codes_span: vortex::array::ArrayRef,
        ancestors: Vec<vortex::array::validity::Validity>,
    },
    /// Non-dictionary leaf sliced to the requested range with conjoined
    /// ancestor validity layers.
    NonDict {
        leaf: vortex::array::ArrayRef,
        ancestors: Vec<vortex::array::validity::Validity>,
    },
}

/// Slices every [`Validity`] in `ancestors` to `off..off + len`.
fn slice_ancestors(
    ancestors: &[vortex::array::validity::Validity],
    off: usize,
    len: usize,
) -> DataFusionResult<Vec<vortex::array::validity::Validity>> {
    use crate::oracle::vortex_engine::vector::slice_validity;
    ancestors
        .iter()
        .map(|v| slice_validity(v, off, len))
        .collect()
}

/// Conjoins `ancestors` into one [`Validity`] (or [`Mask`]) over `len` rows.
fn conjoin_ancestors_mask(
    ancestors: &[vortex::array::validity::Validity],
    len: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Option<vortex::mask::Mask>> {
    use vortex::array::validity::Validity;
    let mut combined: Option<vortex::mask::Mask> = None;
    for anc in ancestors {
        match anc {
            Validity::NonNullable | Validity::AllValid => {}
            Validity::AllInvalid => return Ok(Some(vortex::mask::Mask::new_false(len))),
            Validity::Array(_) => {
                let m = anc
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

/// Unwraps `Shared`, `Slice`, `Masked`, `Filter`, and `Chunked` layers around a
/// column leaf without losing `Dict` identity.
fn unwrap_dict_leaves(
    arr: vortex::array::ArrayRef,
    range: std::ops::Range<usize>,
    ancestors: Vec<vortex::array::validity::Validity>,
    out: &mut Vec<UnwrappedDictLeaf>,
) -> DataFusionResult<()> {
    use crate::oracle::vortex_engine::vector::{slice_validity, unwrap_shared};
    use vortex::array::arrays::dict::DictArraySlotsExt as _;
    use vortex::array::arrays::filter::FilterArraySlotsExt as _;
    use vortex::array::arrays::masked::{MaskedArrayExt as _, MaskedArraySlotsExt as _};
    use vortex::array::arrays::slice::SliceArraySlotsExt as _;
    use vortex::array::arrays::{Chunked, Dict, Filter, Masked, Slice};
    use vortex::array::validity::Validity;

    if range.is_empty() {
        return Ok(());
    }
    if ancestors.iter().any(|v| matches!(v, Validity::AllInvalid)) {
        out.push(UnwrappedDictLeaf::AllNull(range.len()));
        return Ok(());
    }
    let cur = unwrap_shared(arr);
    if let Some(sliced) = cur.as_opt::<Slice>() {
        let r = sliced.slice_range();
        return unwrap_dict_leaves(
            sliced.child().clone(),
            (r.start + range.start)..(r.start + range.end),
            ancestors,
            out,
        );
    }
    if let Some(masked) = cur.as_opt::<Masked>() {
        let m_val = slice_validity(&masked.masked_validity(), range.start, range.len())?;
        if matches!(m_val, Validity::AllInvalid) {
            out.push(UnwrappedDictLeaf::AllNull(range.len()));
            return Ok(());
        }
        let mut next_anc = ancestors;
        if !matches!(m_val, Validity::NonNullable | Validity::AllValid) {
            next_anc.push(m_val);
        }
        return unwrap_dict_leaves(masked.child().clone(), range, next_anc, out);
    }
    if let Some(chunked) = cur.as_opt::<Chunked>() {
        return unwrap_chunked_dict_leaves(&chunked, range, &ancestors, out);
    }
    if let Some(dict) = cur.as_opt::<Dict>() {
        let values = unwrap_dict_values_shell(dict.values().clone());
        let codes_span = slice_array_if_needed(unwrap_shared(dict.codes().clone()), range)?;
        out.push(UnwrappedDictLeaf::Dict {
            values,
            codes_span,
            ancestors,
        });
        return Ok(());
    }
    if let Some(filt) = cur.as_opt::<Filter>() {
        return unwrap_filtered_dict_leaves(
            &cur,
            filt.child().clone(),
            filt.filter_mask().clone(),
            range,
            ancestors,
            out,
        );
    }
    let leaf = slice_array_if_needed(cur, range)?;
    out.push(UnwrappedDictLeaf::NonDict { leaf, ancestors });
    Ok(())
}

/// Distributes `range` and `ancestors` across chunks of a `Chunked` array.
fn unwrap_chunked_dict_leaves(
    chunked: &vortex::array::ArrayView<'_, vortex::array::arrays::Chunked>,
    range: std::ops::Range<usize>,
    ancestors: &[vortex::array::validity::Validity],
    out: &mut Vec<UnwrappedDictLeaf>,
) -> DataFusionResult<()> {
    use vortex::array::arrays::chunked::ChunkedArrayExt as _;

    let mut remaining = range.len();
    let mut skip = range.start;
    let mut local_off = 0_usize;
    for chunk in chunked.iter_chunks() {
        let clen = chunk.len();
        if skip >= clen {
            skip -= clen;
            continue;
        }
        let take = remaining.min(clen - skip);
        let chunk_anc = slice_ancestors(ancestors, local_off, take)?;
        unwrap_dict_leaves(chunk.clone(), skip..(skip + take), chunk_anc, out)?;
        skip = 0;
        remaining -= take;
        local_off += take;
        if remaining == 0 {
            break;
        }
    }
    Ok(())
}

/// Unwraps `Filter` around `Dict`, `Slice(Dict)`, `Masked(Dict)`, `Filter(Dict)`,
/// or `Chunked`, preserving dictionary identity whenever possible.
fn unwrap_filtered_dict_leaves(
    orig_leaf: &vortex::array::ArrayRef,
    child: vortex::array::ArrayRef,
    outer_mask: vortex::mask::Mask,
    range: std::ops::Range<usize>,
    mut ancestors: Vec<vortex::array::validity::Validity>,
    out: &mut Vec<UnwrappedDictLeaf>,
) -> DataFusionResult<()> {
    use crate::oracle::vortex_engine::vector::unwrap_shared;
    use vortex::array::arrays::dict::DictArraySlotsExt as _;
    use vortex::array::arrays::filter::FilterArraySlotsExt as _;
    use vortex::array::arrays::masked::{MaskedArrayExt as _, MaskedArraySlotsExt as _};
    use vortex::array::arrays::slice::SliceArraySlotsExt as _;
    use vortex::array::arrays::{Chunked, Dict, Filter, Masked, Slice};
    use vortex::array::validity::Validity;

    let mut cur = unwrap_shared(child);
    let mut masks = vec![outer_mask];
    let mut inner_slice: Option<std::ops::Range<usize>> = None;
    let mut masked_vals: Vec<(vortex::array::validity::Validity, usize)> = Vec::new();
    loop {
        if let Some(sliced) = cur.as_opt::<Slice>() {
            let r = sliced.slice_range();
            inner_slice = Some(match inner_slice {
                None => r.clone(),
                Some(outer) => (r.start + outer.start)..(r.start + outer.end),
            });
            cur = unwrap_shared(sliced.child().clone());
            continue;
        }
        if let Some(masked) = cur.as_opt::<Masked>() {
            let mv = masked.masked_validity();
            if !matches!(mv, Validity::NonNullable | Validity::AllValid) {
                masked_vals.push((mv, masks.len()));
            }
            cur = unwrap_shared(masked.child().clone());
            continue;
        }
        if let Some(filt) = cur.as_opt::<Filter>() {
            if inner_slice.is_some() {
                break;
            }
            masks.push(filt.filter_mask().clone());
            cur = unwrap_shared(filt.child().clone());
            continue;
        }
        break;
    }

    if masks.len() == 1
        && inner_slice.is_none()
        && masked_vals.is_empty()
        && let Some(chunked) = cur.as_opt::<Chunked>()
    {
        return unwrap_filtered_chunked_dict(&chunked, &masks[0], range, &ancestors, out);
    }

    if let Some(dict) = cur.as_opt::<Dict>() {
        let mut codes = unwrap_shared(dict.codes().clone());
        if let Some(r) = inner_slice {
            codes = slice_array_if_needed(codes, r)?;
        }
        for m in masks.iter().rev() {
            codes = codes
                .filter(m.clone())
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
        }
        for (mv, depth) in masked_vals {
            let mut filtered_mv = mv;
            for m in masks[..depth].iter().rev() {
                filtered_mv = filtered_mv
                    .filter(m)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
            }
            let sliced_mv =
                crate::oracle::vortex_engine::vector::slice_validity(&filtered_mv, range.start, range.len())?;
            if matches!(sliced_mv, Validity::AllInvalid) {
                out.push(UnwrappedDictLeaf::AllNull(range.len()));
                return Ok(());
            }
            if !matches!(sliced_mv, Validity::NonNullable | Validity::AllValid) {
                ancestors.push(sliced_mv);
            }
        }
        let values = unwrap_dict_values_shell(dict.values().clone());
        let codes_span = slice_array_if_needed(codes, range)?;
        out.push(UnwrappedDictLeaf::Dict {
            values,
            codes_span,
            ancestors,
        });
        return Ok(());
    }

    let leaf = slice_array_if_needed(orig_leaf.clone(), range)?;
    out.push(UnwrappedDictLeaf::NonDict { leaf, ancestors });
    Ok(())
}

/// Distributes a single outer `Filter` mask across `Chunked` children while
/// preserving `Dict` leaves inside each chunk.
fn unwrap_filtered_chunked_dict(
    chunked: &vortex::array::ArrayView<'_, vortex::array::arrays::Chunked>,
    mask: &vortex::mask::Mask,
    range: std::ops::Range<usize>,
    ancestors: &[vortex::array::validity::Validity],
    out: &mut Vec<UnwrappedDictLeaf>,
) -> DataFusionResult<()> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::FilterArray;
    use vortex::array::arrays::chunked::ChunkedArrayExt as _;

    let mut pre_off = 0_usize;
    let mut out_off = 0_usize;
    for chunk in chunked.iter_chunks() {
        let clen = chunk.len();
        let sub_mask = mask.slice(pre_off..(pre_off + clen));
        pre_off += clen;
        let sub_true = sub_mask.true_count();
        if sub_true == 0 {
            continue;
        }
        let chunk_end = out_off + sub_true;
        if chunk_end > range.start && out_off < range.end {
            let local_lo = range.start.saturating_sub(out_off);
            let local_hi = (range.end - out_off).min(sub_true);
            let anc_lo = out_off + local_lo - range.start;
            let chunk_anc = slice_ancestors(ancestors, anc_lo, local_hi - local_lo)?;
            let sub_filt = FilterArray::try_new(chunk.clone(), sub_mask)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .into_array();
            unwrap_dict_leaves(sub_filt, local_lo..local_hi, chunk_anc, out)?;
        }
        out_off = chunk_end;
        if out_off >= range.end {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod scan_track2_tests {
    use super::*;
    use crate::oracle::BifrostIcebergStorage;
    use crate::oracle::engine::countwalk::CountWalkDeclineCounts;
    use crate::oracle::exec::HotObjects;
    use crate::oracle::fused::dictionary::countwalk::LengthMetric;
    use crate::oracle::fused::grouped_exec::{
        CompactFrontCodedBinding, bind_compact_front_coded_guard, prove_compact_front_coded_binding,
    };
    use crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry;
    use crate::storage::BifrostStorage;
    use crate::storage::file_cache::DictFingerprintTable;
    use arrow::array::{Array as _, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::catalog::{CatalogProvider as _, CatalogProviderList as _, SchemaProvider as _};
    use datafusion::common::ScalarValue;
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::FileScanConfigBuilder;
    use datafusion::execution::SessionStateBuilder;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::physical_plan::collect;
    use datafusion::prelude::SessionContext;

    fn write_fc_track2_file(dir: &std::path::Path) -> (SchemaRef, u64) {
        let field_key = Field::new("referer", DataType::Utf8, true).with_metadata(HashMap::from([(
            crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
            "20".to_owned(),
        )]));
        let schema = Arc::new(Schema::new(vec![field_key]));
        let rows: Vec<Option<String>> = (0..8_192_usize)
            .map(|i| match i % 19 {
                0 => None,
                1 => Some(String::new()),
                _ => {
                    let k_idx = if i % 5 == 0 { i % 4 } else { i % 128 };
                    Some(format!("https://www.host{}.example/org-01/shard-{:02}/asset-path-entry-{k_idx:05}", k_idx % 6, k_idx / 16))
                }
            })
            .collect();
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringArray::from(rows))])
            .expect("record batch");
        let tenant = *crate::oracle::exec::tests::FIXTURE_TENANT;
        let mut w = crate::vortex::BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            rb.schema_ref(),
            "track2_fc.vortex",
            crate::vortex::VortexWriterOptions {
                two_layer_compact: true,
                ..crate::vortex::VortexWriterOptions::default()
            },
        )
        .expect("writer");
        w.write(&rb).expect("write");
        let bytes = w.finish(tenant, None).expect("seal").2;
        std::fs::write(dir.join("track2_fc.vortex"), &bytes).expect("write file");
        (schema, u64::try_from(bytes.len()).expect("u64"))
    }

    fn open_track2_source(
        with_not_empty_pred: bool,
    ) -> (tempfile::TempDir, Arc<BifrostStorage>, SchemaRef, FileScanConfig, Arc<VortexSource>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (schema, file_size) = write_fc_track2_file(dir.path());
        let storage = BifrostStorage::for_test(dir.path(), true);
        let wh = Arc::new(BifrostIcebergStorage::new(
            Arc::clone(&storage),
            &format!("file://{}", dir.path().display()),
        ));
        let mut src = crate::oracle::vortex_scan::vortex_source(
            &HotObjects::Warehouse(wh),
            *crate::oracle::exec::tests::FIXTURE_TENANT,
            &schema,
        );
        if with_not_empty_pred {
            let pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
                Arc::new(Column::new("referer", 0)),
                Operator::NotEq,
                Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))),
            ));
            src = datafusion::datasource::physical_plan::FileSource::try_pushdown_filters(
                src.as_ref(),
                vec![pred],
                &datafusion::config::ConfigOptions::default(),
            )
            .expect("pushdown")
            .updated_node
            .expect("accepted");
        }
        let vx_src = Arc::new(src.downcast_ref::<VortexSource>().expect("vx").clone());
        let fsc = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://track2/").expect("url"),
            Arc::clone(&vx_src) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file(PartitionedFile::new("track2_fc.vortex", file_size))
        .build();
        (dir, storage, schema, fsc, vx_src)
    }

    fn q28_track2_regex() -> Arc<dyn PhysicalExpr> {
        Arc::new(ScalarFunctionExpr::new(
            "regexp_replace",
            datafusion::functions::regex::regexp_replace(),
            vec![
                Arc::new(Column::new("referer", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(r"^https?://(?:www\.)?([^/]+)/.*$".to_owned())))),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
            ],
            Arc::new(Field::new("k", DataType::Utf8View, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn q28_derived_front_coded_emptiness_guard_skips_flat_dict() {
        let (_dir, storage, schema, fsc, pushed_src) = open_track2_source(true);
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("l", DataType::Float64, true),
            Field::new("c", DataType::Int64, false),
            Field::new("mn", DataType::Utf8, true),
        ]));
        let spec = FusedDictGroupSpec {
            file_scan_config: fsc,
            vortex_source: pushed_src,
            source_scan_col: 0,
            source_field: Arc::clone(&schema.fields()[0]),
            key_expr: Some(q28_track2_regex()),
            key_output_type: DataType::Utf8,
            aggs: vec![
                DictGroupAggKind::AvgLengthSameCol { metric: LengthMetric::CharLength },
                DictGroupAggKind::CountStar,
                DictGroupAggKind::MinSameCol { data_type: DataType::Utf8 },
            ],
            output_mode: AggregateOutputMode::Single,
            output_schema: out_schema,
            has_filter: true,
        };
        assert_eq!(prove_compact_front_coded_binding(&spec, true), Some(CompactFrontCodedBinding::EmptinessOnly(20)));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let rt = RuntimeEnvBuilder::new().with_memory_pool(Arc::clone(&pool)).build_arc().expect("rt");
        rt.register_object_store(&url::Url::parse("memory://track2/").expect("u"), Arc::clone(storage.objects()));
        let df_ctx = SessionContext::new_with_state(SessionStateBuilder::new().with_default_features().with_runtime_env(rt).build());
        let batches = collect(Arc::new(FusedDictGroupExec::from_spec(spec)), df_ctx.task_ctx()).await.expect("collect");
        let total_c: i64 = batches.iter().flat_map(|b| {
            let arr = b.column(2).as_any().downcast_ref::<Int64Array>().expect("i64");
            (0..arr.len()).map(|i| arr.value(i)).collect::<Vec<_>>()
        }).sum();
        assert_eq!(
            total_c,
            i64::try_from((0..8_192_usize).filter(|i| i % 19 > 1).count()).expect("i64")
        );
        drop(batches);
        assert_eq!(pool.reserved(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn q34_constant_plus_url_groupby_eliminates_constant_and_admits_front_light() {
        let (_dir, storage, schema, fsc, vx_src) = open_track2_source(false);
        let mem_tbl = datafusion::datasource::MemTable::try_new(
            Arc::clone(&schema),
            vec![vec![RecordBatch::new_empty(Arc::clone(&schema))]],
        )
        .expect("mem");
        let cats = Arc::new(datafusion::catalog::MemoryCatalogProviderList::new());
        let cat = Arc::new(datafusion::catalog::MemoryCatalogProvider::new());
        let sch = Arc::new(datafusion::catalog::MemorySchemaProvider::new());
        sch.register_table("hits".to_owned(), Arc::new(mem_tbl)).expect("reg");
        cat.register_schema("public", sch).expect("reg");
        cats.register_catalog("datafusion".to_owned(), cat);
        let opt_state = crate::oracle::session::OracleSessionTemplate::shared()
            .session_with_catalog(datafusion::prelude::SessionConfig::new(), cats);
        let opt_ctx = SessionContext::new_with_state(opt_state);
        let plan = opt_ctx
            .sql("SELECT 1, referer, COUNT(*) AS c FROM hits GROUP BY 1, referer ORDER BY c DESC LIMIT 5")
            .await.expect("sql").into_optimized_plan().expect("opt");
        let plan_str = format!("{}", plan.display_indent());
        assert!(plan_str.contains("Aggregate: groupBy=[[hits.referer]]"), "Q34 constant must fold: {plan_str}");
        let spec = FusedDictGroupSpec {
            file_scan_config: fsc,
            vortex_source: vx_src,
            source_scan_col: 0,
            source_field: Arc::clone(&schema.fields()[0]),
            key_expr: None,
            key_output_type: DataType::Utf8,
            aggs: vec![DictGroupAggKind::CountStar],
            output_mode: AggregateOutputMode::Single,
            output_schema: Arc::new(Schema::new(vec![
                Field::new("referer", DataType::Utf8, true),
                Field::new("c", DataType::Int64, false),
            ])),
            has_filter: false,
        };
        let top_k = Some(DictTopKSpec { limit: 5, count_agg_idx: 0, key_tie_break: Some((false, false)) });
        assert!(is_front_light_engine_eligible(&spec, top_k, None));
        let (_g, allow_fp_only) = bind_compact_front_coded_guard(&spec, false);
        assert!(allow_fp_only);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let rt = RuntimeEnvBuilder::new().with_memory_pool(Arc::clone(&pool)).build_arc().expect("rt");
        rt.register_object_store(&url::Url::parse("memory://track2/").expect("u"), Arc::clone(storage.objects()));
        let exec = FusedDictGroupExec::from_spec(spec).with_top_k(top_k);
        let df_ctx = SessionContext::new_with_state(SessionStateBuilder::new().with_default_features().with_runtime_env(rt).build());
        let batches = collect(Arc::new(exec), df_ctx.task_ctx()).await.expect("collect");
        assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 5);
        drop(batches);
        assert_eq!(pool.reserved(), 0);
    }

    fn build_sparse_cw_shared(pool: &Arc<dyn MemoryPool>) -> Arc<CountWalkScanShared> {
        let (_dir, _storage, schema, fsc, vx_src) = open_track2_source(false);
        let spec = Arc::new(FusedDictGroupSpec {
            file_scan_config: fsc,
            vortex_source: vx_src,
            source_scan_col: 0,
            source_field: Arc::clone(&schema.fields()[0]),
            key_expr: Some(q28_track2_regex()),
            key_output_type: DataType::Utf8,
            aggs: vec![DictGroupAggKind::CountStar],
            output_mode: AggregateOutputMode::Single,
            output_schema: Arc::new(Schema::new(vec![
                Field::new("k", DataType::Utf8, true),
                Field::new("c", DataType::Int64, false),
            ])),
            has_filter: false,
        });
        let cancel = CancellationToken::new();
        let mut lay = EngineCountWalkLayout::try_new(&spec, None, cancel.clone()).expect("lay");
        lay.native_prefix_pattern = Some(crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern { strip_www: true });
        let cw_words = crate::oracle::engine::countwalk::countwalk_storage_words(lay.desc.words).expect("cw");
        Arc::new(CountWalkScanShared {
            scheduler: Arc::new(crate::oracle::vortex_engine::morsel::MorselScheduler::new(&spec.file_scan_config, 1)),
            scan_pool: Arc::new(SharedFileScanPool::empty()),
            parallel_row_range: false,
            spec,
            layout: Arc::new(lay),
            object_store: Arc::new(object_store::memory::InMemory::new()),
            cancel: Some(cancel),
            work_diag: None,
            substrate: DictGroupSubstrateMetrics {
                files_opened: datafusion::physical_plan::metrics::Count::new(),
                scans_built: datafusion::physical_plan::metrics::Count::new(),
                segments_scanned: datafusion::physical_plan::metrics::Count::new(),
                bytes_read: datafusion::physical_plan::metrics::Count::new(),
                input_rows: datafusion::physical_plan::metrics::Count::new(),
            },
            pool: Arc::clone(pool),
            next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(1)),
            worker_count: 1,
            t1_words: 16_384,
            cw_words,
            worker_barrier: None,
            active_workers: None,
        })
    }

    #[test]
    fn countwalk_large_sparse_dict_caches_across_flushes_and_releases_depot() {
        use crate::oracle::engine::block_store::BlockStore;
        use crate::oracle::engine::countwalk::CountWalk;
        use crate::oracle::engine::key::fp128_bytes;
        use crate::oracle::engine::t1::{T1, T1Plan};
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::VarBinViewArray;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
        let shared = build_sparse_cw_shared(&pool);
        let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
        let t1 = T1::try_open(&mut t1_buf, &shared.layout.desc, T1Plan { groups: 16_385, width: 8, pinned_partition_bits: Some(FRONT_LIGHT_PBITS), ..T1Plan::default() }).expect("t1");
        let cw = CountWalk::try_open(&mut cw_buf, shared.layout.cw_plan.clone()).expect("cw");
        let dict_len = 200_000_usize;
        let fps = vec![fp128_bytes(b"https://host.example/path"); dict_len].into_boxed_slice();
        let enc: Vec<&[u8]> = vec![b"\0https://host.example/path"; dict_len];
        let vals = VarBinViewArray::from_iter_bin(enc).into_array();
        let fp_entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(
            DictFingerprintTable { fingerprints: fps, validity: None },
            vals,
        ));
        let dict_slice = DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry));
        let k = dict_slice.identity_key();
        let id_key = (k.0, k.1, k.2, 0);
        let mut entry = RetainedCountWalkDict {
            _source: VarBinViewArray::from_iter_str(["x"]).into_array(),
            dict_slice, dict_len, is_sorted: false, has_newline: false, base_part_id: 0, flushes_done: 0,
        };
        let mut w = CountWalkWorkerState {
            shared: &shared, t1, cw,
            store: BlockStore::new(1 << FRONT_LIGHT_PBITS, shared.layout.desc.words, FusedReservation::new("b", &pool)).expect("bs"),
            lane: crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage::try_new(Some(FusedReservation::new("l", &pool))).expect("ln"),
            ctx: shared.spec.vortex_source.vortex_session().create_execution_ctx(),
            derived_res: FusedReservation::new("d", &pool),
            derived_caches: DerivedDictCodeCache::new(&pool),
            seen_dicts: HashMap::from([(id_key, entry.clone())]),
            code_counter: LocalCodeCounter::new(), active_cw_dict_key: id_key,
            decline_counts: CountWalkDeclineCounts::default(), local_parts: Vec::new(),
            null_group: NullGroupState::with_pool("null", &pool), scan_counts: WorkerScanCounts::default(),
            segments_scanned: 0, input_rows: 0, fc_scratch: None, live_scratch: Vec::new(),
            chunk_scratch: CountWalkChunkScratch::new(&pool), active_borrowed: None, miss_buf: Vec::new(),
        };
        fp_entry.reset_resolve_block_calls();
        w.flush_borrowed_live_code_chunk(id_key, &entry, &[(10, 2), (600, 3)], None, true).expect("c0");
        assert_eq!(fp_entry.resolve_block_calls(), 2, "oversized dict populates sparse cache on first flush");
        assert!(w.derived_caches.get(id_key, 10).is_some() && w.derived_caches.get(id_key, 600).is_some());
        entry.flushes_done = 1;
        w.flush_borrowed_live_code_chunk(id_key, &entry, &[(10, 2), (600, 3)], None, true).expect("c1");
        assert_eq!(fp_entry.resolve_block_calls(), 2, "repeated codes hit prepared cache without re-resolving");
        w.flush_borrowed_live_code_chunk(id_key, &entry, &[(10, 5), (1_200, 1)], None, true).expect("c2");
        assert_eq!(fp_entry.resolve_block_calls(), 3, "only unseen code resolves across flushes");
        assert!(w.derived_caches.get(id_key, 10).is_some() && w.derived_caches.get(id_key, 1_200).is_some());
        w.flush_active_borrowed().expect("flush");
        w.clear_segment_derived_state();
        drop(w);
        drop((shared, fp_entry));
        assert_eq!(pool.reserved(), 0);
    }

    #[tokio::test]
    async fn hash_only_and_emptiness_only_arrow_fallback_decodes_exact_utf8() {
        use crate::oracle::vortex_scan::{
            FrontCodedDictCache, VortexAttemptContext, oracle_vortex_session,
            with_session_front_coded_cache_for_test,
        };
        use crate::storage::file_cache::ObjectIdentity;
        use crate::storage::{SegmentExternalOwner, SegmentIdentity};
        use futures_util::TryStreamExt as _;
        use vortex::array::IntoArray as _;
        use vortex::file::{OpenOptionsSessionExt as _, WriteOptionsSessionExt as _};
        use vortex::layout::layouts::dict::FrontCodedDictCache as _;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

        let (_dir, storage, schema, _fsc, _vx_src) = open_track2_source(false);
        let file_cache = storage.immutable_file_cache().expect("fc");
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let attempt = Arc::new(VortexAttemptContext::new());
        attempt.bind(None, Some(Arc::clone(&pool)));
        let dict_slices = Arc::new(std::sync::RwLock::new(HashMap::new()));
        let obj = ObjectIdentity::from_path("arrow_fb/fc.vortex", None);
        dict_slices.write().expect("w").insert((obj, 7), (701, 0));
        let fc_cache = Arc::new(FrontCodedDictCache::new(Arc::clone(file_cache), Arc::clone(&attempt), dict_slices));
        let vx_sess = with_session_front_coded_cache_for_test(oracle_vortex_session(), Arc::clone(&fc_cache));
        let raw_urls = ["https://www.alpha.example/a", "https://www.alpha.example/b", "https://www.alpha.example/c"];
        let mut prev = "";
        let enc: Vec<Vec<u8>> = raw_urls.iter().enumerate().map(|(i, s)| {
            let res = if i % 32 == 0 {
                s.as_bytes().to_vec()
            } else {
                let sh = s.bytes().zip(prev.bytes()).take_while(|(a, b)| a == b).count().min(127);
                [&[u8::try_from(sh).expect("u8")][..], &s.as_bytes()[sh..]].concat()
            };
            prev = s;
            res
        }).collect();
        let fc_arr = vortex::array::arrays::VarBinViewArray::from_iter_str(enc.iter().map(|v| std::str::from_utf8(v).expect("utf8"))).into_array();
        let mut buf = Vec::new();
        vx_sess.write_options().with_strategy(Arc::new(FlatLayoutStrategy::default())).write(&mut buf, fc_arr.clone().to_array_stream()).await.expect("write");
        let tagged = SegmentExternalOwner::tag_buffer(vortex::buffer::ByteBuffer::from(buf), SegmentIdentity { tenant_id: *crate::oracle::exec::tests::FIXTURE_TENANT, object: obj, segment_id: 7 }, *blake3::hash(b"k").as_bytes());
        let raw_seg = vx_sess.open_options().open_buffer(tagged).expect("open").scan().expect("scan").into_array_stream().expect("st").try_next().await.expect("nx").expect("arr");
        let guard = crate::oracle::vortex_scan::scoped_hash_only_guard_from_session(&vx_sess);
        attempt.bind_hash_only_cols([701]);
        let mut ctx = vx_sess.create_execution_ctx();
        let hash_only_val = fc_cache.decode_front_coded(raw_seg, &mut ctx).expect("hash_only");
        let expanded_ho = decode_fp_entry_for_arrow(hash_only_val, &mut ctx).expect("expand ho");
        let arrow_ho = vortex::arrow::ExecuteArrowExt::execute_arrow(expanded_ho.clone(), Some(schema.field(0)), &mut ctx).expect("arrow ho");
        assert_eq!(arrow_ho.as_any().downcast_ref::<StringArray>().expect("s").iter().flatten().collect::<Vec<_>>(), raw_urls);
        let fp_entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(DictFingerprintTable { fingerprints: vec![[1, 2]; 3].into_boxed_slice(), validity: None }, fc_arr.clone()));
        let emp_arr = crate::oracle::vortex_scan::varbinview_from_front_coded_fingerprints_emptiness_for_test(&fp_entry, fc_arr.dtype().clone(), &attempt).expect("emp");
        let expanded_emp = decode_fp_entry_for_arrow(emp_arr, &mut ctx).expect("expand emp");
        let arrow_emp = vortex::arrow::ExecuteArrowExt::execute_arrow(expanded_emp.clone(), Some(schema.field(0)), &mut ctx).expect("arrow emp");
        assert_eq!(arrow_emp.as_any().downcast_ref::<StringArray>().expect("s").iter().flatten().collect::<Vec<_>>(), raw_urls);
        drop((guard, arrow_ho, arrow_emp, expanded_ho, expanded_emp, fp_entry, ctx, vx_sess, fc_cache, file_cache, attempt));
        assert_eq!(pool.reserved(), 0);
    }
}

/// Pins [`active_front_words`] sizing against [`FrontLight`]'s open-time
/// decline latch, so bypass-only plans reserve no [`FrontLight`] storage.
#[cfg(test)]
mod scan_front_words_tests {
    use super::active_front_words;
    use crate::oracle::engine::front_light::{
        FrontCostFacts, FrontKeyDesc, FrontLight, FrontPlan, LIGHT_KEYS_MAX_GROUPS,
    };
    use crate::oracle::engine::{RecordDesc, SlotKind};

    /// Bypass-only plans request zero storage and still open declined over it,
    /// agreeing with [`FrontLight`]'s latch; admitting plans keep planned storage.
    #[test]
    fn bypass_only_front_plan_requests_no_storage() {
        let planned = 65_536;
        let key = |rep| FrontKeyDesc { rep_slot: Some(rep), nonnull_count_slot: None, nullable: true };
        let two_key = |groups| {
            let slots = [SlotKind::Count, SlotKind::MinCode, SlotKind::MinCode];
            let desc = RecordDesc::try_new(5, 5, &slots, Some(0), true).expect("desc");
            FrontPlan::try_new(desc, 0, &[key(1), key(2)], groups, FrontCostFacts::reference()).expect("plan")
        };
        let desc_1k = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false).expect("1k");
        let single = FrontPlan::single_str(desc_1k, 0, Some(1), None, false, u64::MAX, FrontCostFacts::reference()).expect("single");
        for (plan, bypass_only) in [
            (two_key(LIGHT_KEYS_MAX_GROUPS + 1), true),
            (two_key(LIGHT_KEYS_MAX_GROUPS), false),
            (single, false),
        ] {
            let words = active_front_words(&plan, planned);
            assert_eq!(words, if bypass_only { 0 } else { planned });
            let mut storage = vec![0_u64; words];
            let front = FrontLight::try_open(&mut storage, plan).expect("open");
            assert_eq!(front.is_declined(), bypass_only, "sizing matches FrontLight's latch");
        }
    }
}

#[cfg(test)]
mod front_light_direct_drain_tests {
    use super::*;
    use crate::oracle::engine::block_store::{BlockStore, SlabDepot};
    use crate::oracle::engine::key::{CodeRepresentative, FingerprintKeys};
    use crate::oracle::engine::owner::PartitionInput as _;
    use crate::oracle::engine::t1::{T1, T1BypassPolicy, T1Plan};
    use crate::oracle::engine::{RecordDesc, SlotKind};
    use crate::oracle::vortex_scan::prepared_lanes::dict::{PreparedDictBinding, PreparedDictOptions};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::array::{IntoArray as _, arrays::VarBinViewArray};
    use vortex::encodings::fastlanes::TileValidity;

    /// Builds a prepared binding over `n` URL entries, NULL where `null(i)`.
    fn binding(n: usize, null: impl Fn(usize) -> bool) -> PreparedDictBinding {
        let entries: Vec<Option<String>> = (0..n).map(|i| (!null(i)).then(|| format!("https://ex.test/p/{i}"))).collect();
        let vals = VarBinViewArray::from_iter_nullable_str(entries.iter().map(Option::as_deref)).into_array();
        let mut ctx = vortex::session::VortexSession::empty().create_execution_ctx();
        let opts = PreparedDictOptions::new(FingerprintKeys::process(), true, false, false);
        PreparedDictBinding::from_values_array(&vals, opts, &mut ctx).expect("binding")
    }

    /// Counts `codes` through the FrontLight counting path once per part in
    /// `part_ids` and drains each count into one retained-writer `T1`,
    /// returning NULL rows, sorted per-partition records, and whether the
    /// drains flushed partition runs from an exhausted pool. With
    /// `refuse_cap` (the pool's capacity), each part's drain first runs twice
    /// against a fully reserved pool and must be refused, then retries.
    fn drain(binding: &PreparedDictBinding, codes: &[u32], part_ids: &[u32], pool: &Arc<dyn MemoryPool>, refuse_cap: Option<usize>) -> (u64, Vec<Vec<[u64; 4]>>, bool) {
        let fps = binding.fingerprints_slice().expect("fps");
        let desc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false).expect("4w");
        let plan = T1Plan { pinned_partition_bits: Some(3), policy: T1BypassPolicy { declared_bypass: true, ..T1BypassPolicy::default() }, ..T1Plan::default() };
        let (mut cc, mut res) = (LocalCodeCounter::new(), FusedReservation::new("lcc", pool));
        let mut storage = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("t1");
        let mut store = BlockStore::with_depot(8, 4, FusedReservation::new("bs", pool), Some(SlabDepot::new())).expect("bs");
        let mut nulls = 0;
        for &part_id in part_ids {
            cc.reset_for_dict((0, 1, 0), fps.len(), &mut res).expect("reset");
            for tile in codes.chunks(1_024) {
                cc.record_tile_front(fps.len(), tile, TileValidity::AllValid).expect("tile");
            }
            if let Some(cap) = refuse_cap {
                let mut hog = FusedReservation::new("hog", pool);
                hog.sync_exact(cap - pool.reserved()).expect("hog");
                for _ in 0..2 {
                    let writer = t1.open_bypass_4w_or_general().ok().expect("4w writer");
                    let refused = drain_fl_bypass4_fps(&mut cc, writer, &mut store, (part_id, binding, fps), None, &mut nulls);
                    assert!(matches!(refused, Err(DataFusionError::ResourcesExhausted(_))), "{refused:?}");
                }
            }
            let writer = t1.open_bypass_4w_or_general().ok().expect("4w writer");
            drain_fl_bypass4_fps(&mut cc, writer, &mut store, (part_id, binding, fps), None, &mut nulls).expect("direct");
            assert!(cc.is_empty() && cc.dense_counts.iter().all(|&c| c == 0), "drain leaves a clean reusable counter");
        }
        let flushed_runs = t1.flushes() > 0;
        t1.finish(&mut store).expect("finish");
        let parts = (0..8_u32).map(|p| {
            let mut recs = Vec::new();
            store.visit_partition(p, &mut |sl| { recs.extend_from_slice(sl.as_chunks::<4>().0); Ok(std::ops::ControlFlow::Continue(())) }).expect("visit");
            recs.sort_unstable();
            recs
        }).collect();
        (nulls, parts, flushed_runs)
    }

    /// Asserts the drained records hold exactly one `[fp, count, rep]` per
    /// part and valid code, that equal fingerprints of different parts share
    /// one `T1` partition, and that NULL entries only count NULL rows.
    fn check(binding: &PreparedDictBinding, codes: &[u32], part_ids: &[u32], (nulls, parts, _): &(u64, Vec<Vec<[u64; 4]>>, bool)) {
        let (mut want, mut want_nulls) = (std::collections::BTreeMap::new(), 0_u64);
        for &part in part_ids {
            for &code in codes {
                if binding.is_valid(code) {
                    *want.entry((part, code)).or_insert(0_u64) += 1;
                } else {
                    want_nulls += 1;
                }
            }
        }
        let (mut got, mut home) = (std::collections::BTreeMap::new(), std::collections::BTreeMap::new());
        for (t1_part, recs) in parts.iter().enumerate() {
            for &[fp_lo, fp_hi, count, rep] in recs {
                let rep = CodeRepresentative::from_word(rep);
                assert_eq!(binding.fingerprint(rep.code()), Some([fp_lo, fp_hi]));
                assert!(got.insert((rep.part(), rep.code()), count).is_none(), "one record per part and code");
                assert_eq!(*home.entry([fp_lo, fp_hi]).or_insert(t1_part), t1_part, "equal fingerprints share a partition");
            }
        }
        assert_eq!((*nulls, got), (want_nulls, want));
    }

    /// A dense full-domain drain over two parts whose codes share
    /// fingerprints counts NULL rows, stores one record per part and valid
    /// code, and reaches the store as flushed partition runs.
    #[test]
    fn retained_fp_drain_counts_nulls_and_representatives() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
        let binding = binding(6_000, |i| i % 7 == 3);
        let codes: Vec<u32> = (0..6_000).chain((0..6_000).step_by(5)).collect();
        let drained = drain(&binding, &codes, &[9, 10], &pool, None);
        assert!(drained.2, "records must reach the store as flushed partition runs");
        check(&binding, &codes, &[9, 10], &drained);
        assert_eq!(pool.reserved(), 0);
    }

    /// A dense counter whose touched list stays under a third of the domain
    /// drains through the list, and a counter over a domain past the dense
    /// limit drains its sparse map, both with NULL entries.
    #[test]
    fn touched_and_sparse_drains_store_one_record_per_valid_code() {
        use crate::oracle::engine::countwalk::PERCODE_CODE_DOMAIN;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let touched = binding(6_000, |i| i % 7 == 3);
        let few: Vec<u32> = (0..6_000).step_by(97).cycle().take(186).collect();
        check(&touched, &few, &[3], &drain(&touched, &few, &[3], &pool, None));
        let sparse = binding(PERCODE_CODE_DOMAIN + 9_000, |i| i % 11 == 4);
        let spread: Vec<u32> = (0..u32::try_from(PERCODE_CODE_DOMAIN).expect("u32") + 9_000).step_by(13).chain([4, 15, 15]).collect();
        check(&sparse, &spread, &[5, 6], &drain(&sparse, &spread, &[5, 6], &pool, None));
        assert_eq!(pool.reserved(), 0);
    }

    /// A drain whose pool flush is refused mid-walk keeps every unplaced
    /// count, including the refused record's, so retrying through a fresh
    /// writer after memory frees stores exactly one record per valid code
    /// and counts every NULL row once, on dense and sparse counters, with no
    /// reservation left behind.
    #[test]
    fn refused_fp_drain_retry_emits_every_record_exactly_once() {
        use crate::oracle::engine::countwalk::PERCODE_CODE_DOMAIN;

        let cap = 64 << 20;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap));
        let dense = binding(6_000, |i| i % 7 == 3);
        let codes: Vec<u32> = (0..6_000).chain((0..6_000).step_by(5)).collect();
        check(&dense, &codes, &[9], &drain(&dense, &codes, &[9], &pool, Some(cap)));
        let sparse = binding(PERCODE_CODE_DOMAIN + 9_000, |i| i % 11 == 4);
        let spread: Vec<u32> = (0..u32::try_from(PERCODE_CODE_DOMAIN).expect("u32") + 9_000).step_by(13).chain([4, 15, 15]).collect();
        check(&sparse, &spread, &[5], &drain(&sparse, &spread, &[5], &pool, Some(cap)));
        assert_eq!(pool.reserved(), 0);
    }

    /// FrontLight counting stops maintaining the touched list only for
    /// all-valid tiles once the drain would walk the full domain; masked and
    /// all-NULL tiles keep their handling, and out-of-range codes fail on
    /// both paths.
    #[test]
    fn front_counting_skips_touched_list_only_for_full_domain_all_valid_tiles() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
        let (mut cc, mut res) = (LocalCodeCounter::new(), FusedReservation::new("lcc", &pool));
        cc.reset_for_dict((0, 1, 0), 3_000, &mut res).expect("reset");
        let first: Vec<u32> = (0..999).collect();
        assert_eq!(cc.record_tile_front(3_000, &first, TileValidity::AllValid).expect("first"), (0, 999));
        assert!(matches!(cc.record_tile_front(3_000, &[3_000], TileValidity::AllValid), Err(DataFusionError::Execution(_))));
        cc.record_tile_front(3_000, &[999], TileValidity::AllValid).expect("threshold");
        let full: Vec<u32> = (1_000..2_000).chain(0..10).collect();
        assert_eq!(cc.record_tile_front(3_000, &full, TileValidity::AllValid).expect("full"), (0, 1_010));
        assert_eq!(cc.touched.len(), 1_000, "full-domain walk needs no touched list");
        assert!(matches!(cc.record_tile_front(3_000, &[3_000], TileValidity::AllValid), Err(DataFusionError::Execution(_))));
        let mask = cc.record_tile_front(3_000, &[2_000, 2_001], TileValidity::Mask(&[true, false])).expect("mask");
        assert_eq!((mask, cc.touched.len()), ((1, 1), 1_001), "masked tiles keep the touched list");
        assert_eq!(cc.record_tile_front(3_000, &[5, 6], TileValidity::AllNull).expect("null"), (2, 0));
        let want: Vec<u64> = (0..3_000).map(|c| match c { 0..10 => 2, 10..=2_000 => 1, _ => 0 }).collect();
        assert_eq!(cc.dense_counts[..3_000], want[..]);
        drop((cc, res));
        assert_eq!(pool.reserved(), 0);
    }
}

#[cfg(test)]
mod front_light_mid_drain_tests {
    use super::*;

    /// A FrontLight drain whose general-mode `T1` enters 4-word bypass
    /// mid-drain switches once to the retained bypass writer, stores exactly
    /// the records a hosted reference `T1` produces per partition, flushes
    /// partition runs from the exhausted pool, and settles every reservation.
    #[test]
    fn test_fl_mid_drain_transition_to_bypass_4w_preserves_records_and_settles_zero() {
        use crate::oracle::engine::{block_store::{BlockStore, SlabDepot}, front_light::FrontLight, key::CodeRepresentative, owner::PartitionInput as _, t1::{T1, T1BypassPolicy, T1Plan}};
        use crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage;
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::array::{IntoArray as _, arrays::{PrimitiveArray, VarBinViewArray}, validity::Validity};

        let f = Arc::new(Field::new("k", DataType::Utf8, true));
        let url = datafusion::execution::object_store::ObjectStoreUrl::parse("memory://t").expect("u");
        let src = Arc::new(vortex_datafusion::VortexSource::new(datafusion_datasource::TableSchema::from(Arc::new(Schema::new(vec![Arc::clone(&f)]))), vortex::session::VortexSession::empty()));
        let fsc = datafusion_datasource::file_scan_config::FileScanConfigBuilder::new(url, Arc::clone(&src) as Arc<_>).build();
        let spec = Arc::new(FusedDictGroupSpec {
            file_scan_config: fsc.clone(), vortex_source: src, source_scan_col: 0, source_field: f,
            key_expr: None, key_output_type: DataType::Utf8, aggs: vec![DictGroupAggKind::CountStar],
            output_schema: Arc::new(Schema::new(vec![Field::new("k", DataType::Utf8, true), Field::new("c", DataType::Int64, false)])),
            output_mode: AggregateOutputMode::Final, has_filter: false,
        });
        let lay = Arc::new(EngineCountLayout::try_new_with_config(&spec, &fsc, None, None, None).expect("lay"));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let t1_plan = T1Plan { groups: 16_385, width: 8, pinned_partition_bits: Some(FRONT_LIGHT_PBITS), policy: T1BypassPolicy::default(), ..T1Plan::default() };
        let shared = Arc::new(FrontLightScanShared {
            scheduler: Arc::new(MorselScheduler::new(&fsc, 1)), scan_pool: Arc::new(SharedFileScanPool::empty()),
            parallel_row_range: false, vortex_source: Arc::clone(&spec.vortex_source), file_scan_config: fsc,
            key_scan_cols: vec![0], key_fields: vec![Arc::clone(&spec.source_field)], layout: Arc::clone(&lay),
            object_store: Arc::new(object_store::memory::InMemory::new()), cancel: None, work_diag: None, substrate: None,
            pool: Arc::clone(&pool), next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(0)), allow_fp_only: false,
            t1_plan, pbits: FRONT_LIGHT_PBITS, t1_words: 16_384, front_words: 1_024,
            slab_depot: SlabDepot::new(), worker_barrier: None, active_workers: None,
        });
        let (mut t1_buf, mut ref_buf, mut fl_buf) = (vec![0_u64; 16_384], vec![0_u64; 16_384], vec![0_u64; 1_024]);
        let mut w = FrontLightWorkerState {
            shared: &shared, t1: T1::try_open(&mut t1_buf, &lay.desc, t1_plan).expect("t1"),
            front: FrontLight::try_open(&mut fl_buf, lay.front_plan.clone()).expect("fl"),
            store: BlockStore::with_depot(FRONT_LIGHT_PARTS, lay.desc.words, FusedReservation::new("b", &pool), Some(Arc::clone(&shared.slab_depot))).expect("bs"),
            lane: PreparedLaneStorage::try_new(Some(FusedReservation::new("l", &pool))).expect("ln"),
            ctx: spec.vortex_source.vortex_session().create_execution_ctx(),
            dict_cache: HashMap::new(), tuple_part_cache: HashMap::new(), local_parts: Vec::new(),
            fl_code_counter: LocalCodeCounter::new(), fl_counter_res: FusedReservation::new("c", &pool),
            local_fp_fold: LocalFrontLightFpFold::new(), active_front_id_key: None, fc_scratch: None,
            scan_counts: WorkerScanCounts::default(), segments_scanned: 0, input_rows: 0, null_rows: 0,
            multi_u32_scratch: vec![[0_u32; 1_024]], multi_mask_scratch: vec![[false; 1_024]],
        };
        let mut st_ref = BlockStore::new(FRONT_LIGHT_PARTS, lay.desc.words, FusedReservation::new("r", &pool)).expect("rs");
        let mut t1_ref = T1::try_open(&mut ref_buf, &lay.desc, T1Plan { policy: T1BypassPolicy { hosted: true, ..T1BypassPolicy::default() }, ..t1_plan }).expect("ref");
        assert!(!w.t1.is_bypass() && !w.t1.is_bypass_4w_eligible());
        let dict: Vec<String> = (0..8_192).map(|i| format!("https://ex.test/p/{i}")).collect();
        let vals = VarBinViewArray::from_iter_str(dict.iter().map(String::as_str)).into_array();
        let ca = PrimitiveArray::from_iter((0..8_192_u32).chain(0..1_024_u32)).into_array();
        assert!(w.try_consume_single_dict_leaf(&vals, ca, &[Validity::AllValid]).expect("consume"));
        let mut obs = (0_usize, 0_usize, 0_usize);
        w.drain_local_code_counter_inner(&mut obs).expect("drain");
        assert!(obs.2 == 1 && obs.0 > 0 && obs.1 > obs.0 && obs.0 + obs.1 == 8_192 && w.t1.is_bypass_4w_eligible() && w.t1.flushes() > 0);
        let binding = &w.dict_cache.values().next().expect("d").binding;
        for c in 0..8_192_u32 {
            let fp = binding.fingerprint(c).expect("fp");
            t1_ref.push(&[fp[0], fp[1], if c < 1_024 { 2 } else { 1 }, CodeRepresentative::new(0, c).word()], &mut st_ref).expect("rp");
        }
        let mut st = w.store;
        w.t1.finish(&mut st).expect("fin");
        t1_ref.finish(&mut st_ref).expect("rfin");
        assert_eq!(st.total_records(), 8_192);
        let sorted = |s: &BlockStore, p| { let mut v = Vec::new(); s.visit_partition(p, &mut |sl| { v.extend_from_slice(sl.as_chunks::<4>().0); Ok(std::ops::ControlFlow::Continue(())) }).expect("vp"); v.sort_unstable(); v };
        for p in 0..u32::try_from(FRONT_LIGHT_PARTS).expect("u32") {
            assert_eq!(sorted(&st, p), sorted(&st_ref, p));
        }
        w.local_fp_fold.release();
        let _ = w.fl_counter_res.sync_exact(0);
        drop((st, st_ref, w.lane, w.fl_counter_res, w.dict_cache, shared));
        assert_eq!(pool.reserved(), 0);
    }
}
