//! Whole-dictionary entry ranking and selected-part multiplicity tally for
//! key-only ordered text Top-K queries over proven `DictLayout` files.
//!
//! Reuses existing single-owner machinery:
//! - [`crate::fused::distinct_exec::FullDictSlice`],
//!   [`crate::fused::distinct_exec::collect_column_full_dict_slices`], and
//!   [`crate::fused::distinct_exec::read_full_dict_slice_values`] for layout
//!   coverage proof and dictionary value reads.
//! - [`rebind_single_col_filter`] for entry-judgeable predicate rebinding.
//! - [`head_table_len`], [`push_head_table`], and [`head_slot`] for O(1)
//!   direct-indexed multiplicity counting without per-row binary search.
//! - Scheduled handles already stored in `schedule.opened_files`, declining
//!   before issuing any additional object-store open.
//!
//! Offset skipping consumes `spec.skip` directly against multiplicity runs
//! during chunked emission so skipped duplicates are never materialized, and
//! every live buffer holds an independent [`FusedReservation`] admitted before
//! allocation.

use super::*;
use crate::fused::distinct_exec::{
    FullDictSlice, collect_column_full_dict_slices, read_full_dict_slice_values,
};

/// Row chunk size used while tallying selected-part dictionary codes.
const WHOLE_DICT_TALLY_CHUNK_ROWS: usize = 131_072;

/// Minimum element capacity allocated on first growth of `BinaryHeap`.
const HEAP_MIN_GROWTH_CAP: usize = 4;

/// Predicate classification for whole-dictionary entry ranking.
enum WholeDictPredicate {
    /// Unpredicated query: every entry is eligible (nullable codes declined).
    All,
    /// Single-column entry-judgeable predicate rebound to column `0`.
    Filter(Box<Phase1RowFilter>),
}

/// One proven whole-domain `DictLayout` part backed by `distinct_exec::FullDictSlice`.
struct WholeDictPart {
    /// Shared segment source of the already-opened immutable Vortex file.
    segment_source: Arc<dyn vortex::layout::segments::SegmentSource>,
    /// Verified full-dictionary slice metadata from `distinct_exec`.
    slice: FullDictSlice,
}

/// One winning `(part_id, code)` entry retained during entry-only ranking.
struct WholeDictMark {
    /// Owned key value (`SortVal::Bytes` or `SortVal::Null`).
    key: SortVal,
    /// Primary sort options governing heap order.
    opts: SortOptions,
    /// Proven slice ordinal in `parts`.
    part_id: u32,
    /// Dictionary code inside `part_id`'s `codes_layout`.
    code: u32,
}

impl PartialEq for WholeDictMark {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for WholeDictMark {}

impl PartialOrd for WholeDictMark {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WholeDictMark {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key
            .cmp_with(&other.key, self.opts)
            .then_with(|| self.part_id.cmp(&other.part_id))
            .then_with(|| self.code.cmp(&other.code))
    }
}

/// Winning `(code, mark_idx)` targets grouped for one selected part, strictly
/// sorted and deduplicated by `code`.
type SelectedPart = (u32, Vec<(u32, usize)>);

/// Execution phase marker for [`WholeDictRunCounters`]: entry ranking.
#[cfg(test)]
const PHASE_RANKING: u8 = 0;

/// Execution phase marker for [`WholeDictRunCounters`]: selected-part tally.
#[cfg(test)]
const PHASE_TALLY: u8 = 1;

/// Execution-local atomic counters for one [`try_execute_whole_dict_heads`]
/// invocation so repeated executions of the same `Arc<dyn ExecutionPlan>` never
/// accumulate counts across runs.
#[cfg(test)]
struct WholeDictRunCounters {
    /// Active execution phase ([`PHASE_RANKING`] or [`PHASE_TALLY`]).
    phase: std::sync::atomic::AtomicU8,
    /// Row codes actually read/visited during ranking (must remain `0`).
    ranking_code_visits: AtomicUsize,
    /// Actual row codes visited during selected-part multiplicity tally.
    tally_code_visits: AtomicUsize,
    /// Tallied part visits whose `part_id` was not in the sealed selected set.
    unselected_part_visits: AtomicUsize,
    /// Duplicate part claims observed during parallel selected-part tally.
    duplicate_part_claims: AtomicUsize,
    /// Dictionary entries decoded by `decode_dict_values_range` during ranking.
    values_decoded: AtomicUsize,
    /// Ranking workers that claimed at least one dictionary part.
    ranking_workers_used: AtomicUsize,
    /// Maximum entries ranked in any single dictionary slice during this run.
    max_slice_ranked: AtomicUsize,
}

#[cfg(test)]
impl Default for WholeDictRunCounters {
    fn default() -> Self {
        Self {
            phase: std::sync::atomic::AtomicU8::new(PHASE_RANKING),
            ranking_code_visits: AtomicUsize::new(0),
            tally_code_visits: AtomicUsize::new(0),
            unselected_part_visits: AtomicUsize::new(0),
            duplicate_part_claims: AtomicUsize::new(0),
            values_decoded: AtomicUsize::new(0),
            ranking_workers_used: AtomicUsize::new(0),
            max_slice_ranked: AtomicUsize::new(0),
        }
    }
}

#[cfg(test)]
impl WholeDictRunCounters {
    /// Returns `true` while execution is in the entry-ranking phase.
    fn is_ranking(&self) -> bool {
        self.phase.load(AtomicOrdering::Acquire) == PHASE_RANKING
    }

    /// Transitions execution accounting from entry ranking to selected-part tally.
    fn enter_tally_phase(&self) {
        self.phase.store(PHASE_TALLY, AtomicOrdering::Release);
    }
}

/// Test-only ownership guards tracking unselected-part and duplicate-claim
/// violations during parallel selected-part tallying.
#[cfg(test)]
struct TallyClaimGuards {
    /// Bitset indexed by `part_id`; `true` iff sealed into the selected set.
    selected_mask: Arc<Vec<bool>>,
    /// Per-part atomic claim flag detecting duplicate worker ownership.
    claimed: Arc<Vec<AtomicBool>>,
    /// Execution-local counters owned by one invocation of
    /// [`try_execute_whole_dict_heads`].
    counters: Arc<WholeDictRunCounters>,
}

/// Typed error marker returned strictly by [`CacheOnlyGuardSource`] when a
/// cache-only handle misses a segment so fallback classification inspects the
/// specific error's source chain instead of a shared execution flag.
#[derive(Debug)]
struct CacheOnlySegmentMiss {
    /// Underlying error returned by the cache-only or metadata-only source.
    inner: vortex::error::VortexError,
}

impl std::fmt::Display for CacheOnlySegmentMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cache-only segment miss: {}", self.inner)
    }
}

impl std::error::Error for CacheOnlySegmentMiss {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.inner)
    }
}

/// Wraps a cache-only [`vortex::layout::segments::SegmentSource`] obtained from
/// `OpenedVortexFileCache` so any segment miss carries [`CacheOnlySegmentMiss`]
/// in its error source chain, allowing `whole_dict_heads` to fall back cleanly
/// to Phase 1 without swallowing real decode, pool, or cancellation errors.
struct CacheOnlyGuardSource {
    /// Underlying cache-only or metadata-only segment source.
    inner: Arc<dyn vortex::layout::segments::SegmentSource>,
}

impl vortex::layout::segments::SegmentSource for CacheOnlyGuardSource {
    fn request(
        &self,
        id: vortex::layout::segments::SegmentId,
    ) -> vortex::layout::segments::SegmentFuture {
        use futures_util::FutureExt as _;
        let fut = self.inner.request(id);
        async move {
            fut.await.map_err(|inner| {
                vortex::error::VortexError::external(CacheOnlySegmentMiss { inner })
            })
        }
        .boxed()
    }
}

/// Returns `true` when `err`'s source chain carries [`CacheOnlySegmentMiss`]
/// and `cancel` has not fired.
fn is_cache_only_miss(err: &DataFusionError, cancel: &CancellationToken) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    let DataFusionError::External(ext) = err else {
        return false;
    };
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(ext.as_ref());
    while let Some(e) = cur {
        if e.is::<CacheOnlySegmentMiss>() {
            return true;
        }
        cur = e.source();
    }
    false
}

/// Builds a [`WholeDictPredicate`] when `spec` is a key-only single-key
/// text/binary Top-K over proven coalesced whole files with either no predicate
/// or one fully entry-judgeable predicate on the sort column.
///
/// # Errors
///
/// Returns a static decline reason string when `spec` or `coalesced_whole_files`
/// does not qualify for whole-dictionary entry ranking.
fn classify_predicate(
    spec: &TopKScanSpec,
    coalesced_whole_files: bool,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> Result<WholeDictPredicate, &'static str> {
    if !is_whole_dict_candidate_shape(spec) {
        return Err("unsupported_spec_shape");
    }
    if !coalesced_whole_files {
        return Err("non_whole_or_duplicate_files");
    }
    let Some(pred) = spec.phase1_source.predicate() else {
        return Ok(WholeDictPredicate::All);
    };
    let cols = datafusion::physical_expr::utils::collect_columns(pred);
    if cols.is_empty()
        || !cols.iter().all(|c| c.name() == spec.leading_col_name)
        || !is_entry_judgeable(pred)
    {
        return Err("predicate_not_entry_judgeable");
    }
    let projected = spec
        .file_scan_config
        .projected_schema()
        .map_err(|_| "projected_schema_error")?;
    let field = projected
        .field_with_name(&spec.leading_col_name)
        .map_err(|_| "missing_leading_field")?;
    let (expr, schema) = rebind_single_col_filter(pred, field).ok_or("filter_rebind_failed")?;
    let verdicts = crate::vortex_engine::dict_eval::SharedDictEvalRegistry::new(pool)
        .with_cancellation(cancel.clone());
    Ok(WholeDictPredicate::Filter(Box::new(Phase1RowFilter {
        expr,
        schema,
        seg_col: 0,
        verdicts,
    })))
}

/// Validates Top-K-specific constraints over one slice produced by
/// [`collect_column_full_dict_slices`] and updates `covered_rows`.
fn validate_topk_slice(
    slice: &FullDictSlice,
    (has_filter, want_utf8): (bool, bool),
    covered_rows: &mut u64,
) -> bool {
    use vortex::dtype::DType;
    let family_ok = if want_utf8 {
        matches!(slice.values_layout.dtype(), DType::Utf8(_))
    } else {
        matches!(slice.values_layout.dtype(), DType::Binary(_))
    };
    let rows_u64 = u64::try_from(slice.row_count).ok();
    let Some(rows_u64) = rows_u64 else {
        return false;
    };
    if !family_ok
        || (!has_filter && slice.codes_layout.dtype().is_nullable())
        || (slice.is_front_coded && !want_utf8)
        || u32::try_from(slice.values_len).is_err()
    {
        return false;
    }
    let Some(next) = covered_rows.checked_add(rows_u64) else {
        return false;
    };
    *covered_rows = next;
    true
}

/// Coverage state of one original file inside `schedule.scheduled_morsels`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FileScheduleState {
    /// Zero surviving morsels (fully pruned): never inspect or read.
    Pruned,
    /// At least one surviving morsel covers the entire file.
    Full,
    /// Surviving morsels carry `VortexAccessPlan::row_ranges()` requiring union check.
    RowRanges,
    /// Surviving morsels carry a selection that cannot prove full-file coverage.
    Partial,
}

/// One surviving row-range span `(file_idx, start, end)` used for multi-morsel
/// full-file coverage checks.
type ScheduledRowSpan = (u32, u64, u64);

/// Classifies each original file in `schedule.unique_files` by its surviving
/// morsels in `schedule.scheduled_morsels` and collects sorted
/// [`ScheduledRowSpan`] entries only for files needing a multi-morsel row-range
/// union check.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving schedule-state
/// or span-check scratch memory fails.
fn classify_scheduled_files(
    schedule: &TopKSchedule,
    state_res: &mut FusedReservation,
    ranges_res: &mut FusedReservation,
) -> DataFusionResult<(Vec<FileScheduleState>, Vec<ScheduledRowSpan>)> {
    let file_count = schedule.unique_files.len();
    let mut file_states = Vec::new();
    state_res.try_grow_to(file_count.saturating_mul(size_of::<FileScheduleState>()))?;
    file_states.reserve_exact(file_count);
    file_states.resize(file_count, FileScheduleState::Pruned);
    state_res.sync_exact(
        file_states
            .capacity()
            .saturating_mul(size_of::<FileScheduleState>()),
    )?;
    let mut need_range_union = false;
    for morsel in &schedule.scheduled_morsels {
        let idx = morsel.file_idx as usize;
        let Some(state) = file_states.get_mut(idx) else {
            continue;
        };
        if *state == FileScheduleState::Full {
            continue;
        }
        let Some(plan) = morsel.file.extensions.get::<VortexAccessPlan>() else {
            *state = FileScheduleState::Full;
            continue;
        };
        if let Some(row_ranges) = plan.row_ranges() {
            let covers_file = schedule
                .opened_files
                .get(idx)
                .and_then(Option::as_ref)
                .or_else(|| {
                    schedule
                        .cached_opened_files
                        .get(idx)
                        .and_then(Option::as_ref)
                })
                .is_some_and(|vxf| {
                    row_ranges.len() == 1
                        && row_ranges[0].start == 0
                        && row_ranges[0].end >= vxf.row_count()
                });
            if covers_file {
                *state = FileScheduleState::Full;
            } else if *state == FileScheduleState::Pruned {
                *state = FileScheduleState::RowRanges;
                need_range_union = true;
            }
        } else if matches!(
            plan.selection(),
            Some(vortex::scan::selection::Selection::All)
        ) {
            *state = FileScheduleState::Full;
        } else {
            *state = FileScheduleState::Partial;
        }
    }
    let mut range_spans: Vec<(u32, u64, u64)> = Vec::new();
    if need_range_union {
        let mut total_ranges = 0_usize;
        for morsel in &schedule.scheduled_morsels {
            if file_states.get(morsel.file_idx as usize) != Some(&FileScheduleState::RowRanges) {
                continue;
            }
            if let Some(row_ranges) = morsel
                .file
                .extensions
                .get::<VortexAccessPlan>()
                .and_then(VortexAccessPlan::row_ranges)
            {
                total_ranges = total_ranges.saturating_add(row_ranges.len());
            }
        }
        if total_ranges > 0 {
            ranges_res.try_grow_to(total_ranges.saturating_mul(size_of::<(u32, u64, u64)>()))?;
            range_spans.reserve_exact(total_ranges);
            ranges_res.sync_exact(range_spans.capacity().saturating_mul(size_of::<(
                u32,
                u64,
                u64,
            )>()))?;
            for morsel in &schedule.scheduled_morsels {
                if file_states.get(morsel.file_idx as usize) != Some(&FileScheduleState::RowRanges)
                {
                    continue;
                }
                if let Some(row_ranges) = morsel
                    .file
                    .extensions
                    .get::<VortexAccessPlan>()
                    .and_then(VortexAccessPlan::row_ranges)
                {
                    for r in row_ranges {
                        if r.start < r.end {
                            range_spans.push((morsel.file_idx, r.start, r.end));
                        }
                    }
                }
            }
            range_spans.sort_unstable();
        }
    }
    Ok((file_states, range_spans))
}

/// Verifies that sorted `range_spans` for `file_idx_u32` cover `0..file_rows`
/// without gaps, advancing `span_cursor`.
fn covers_all_row_ranges(
    range_spans: &[ScheduledRowSpan],
    span_cursor: &mut usize,
    file_idx_u32: u32,
    file_rows: u64,
) -> bool {
    while *span_cursor < range_spans.len() && range_spans[*span_cursor].0 < file_idx_u32 {
        *span_cursor += 1;
    }
    let mut covered_end = 0_u64;
    while *span_cursor < range_spans.len() && range_spans[*span_cursor].0 == file_idx_u32 {
        let (_, start, end) = range_spans[*span_cursor];
        *span_cursor += 1;
        if start > covered_end {
            return false;
        }
        covered_end = covered_end.max(end);
    }
    covered_end >= file_rows
}

/// Returns the preferred live handle from `schedule.opened_files[idx]` or a
/// cache-only handle from `schedule.cached_opened_files[idx]`.
fn resolve_schedule_handle(
    schedule: &TopKSchedule,
    idx: usize,
) -> Option<(&Arc<vortex::file::VortexFile>, bool)> {
    if let Some(live) = schedule.opened_files[idx].as_ref() {
        Some((live, false))
    } else {
        schedule
            .cached_opened_files
            .get(idx)
            .and_then(Option::as_ref)
            .map(|cached| (cached, true))
    }
}

/// Inspects already-opened file handles in `schedule.opened_files` (falling
/// back to tenant-validated `schedule.cached_opened_files` populated during
/// Option-A prepared-index scheduling) whose `file_idx` has surviving morsels
/// covering the full file in `schedule.scheduled_morsels`, returning proven
/// [`WholeDictPart`]s or `Ok(Err(reason))` immediately if any surviving handle
/// is unavailable, partially pruned, or fails whole-dictionary coverage proof.
///
/// Fully pruned files (zero surviving morsels) are never inspected or read.
/// Issues zero object-store opens.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory-pool exhaustion while
/// reserving schedule-state, range-check, or `parts` capacity.
fn inspect_opened_files(
    spec: &TopKScanSpec,
    schedule: &TopKSchedule,
    has_filter: bool,
    (pool, cancel): (&Arc<dyn MemoryPool>, &CancellationToken),
    parts_res: &mut FusedReservation,
) -> DataFusionResult<Result<(Vec<WholeDictPart>, usize), &'static str>> {
    let want_utf8 = matches!(
        spec.narrow_types[spec.sort_narrow_indices[0]],
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    );
    let mut state_res = FusedReservation::new("VortexTopKScanExec[whole_dict_schedule]", pool);
    let mut ranges_res = FusedReservation::new("VortexTopKScanExec[whole_dict_ranges]", pool);
    let (file_states, range_spans) =
        classify_scheduled_files(schedule, &mut state_res, &mut ranges_res)?;
    let (mut parts, mut opened_rows, mut span_cursor) = (Vec::new(), 0_usize, 0_usize);
    let mut scratch_slices = Vec::new();
    let mut scratch_res = FusedReservation::new("VortexTopKScanExec[whole_dict_scratch]", pool);
    for (idx, _file) in schedule.unique_files.iter().enumerate() {
        check_cancelled(Some(cancel))?;
        let state = file_states[idx];
        if state == FileScheduleState::Pruned {
            continue;
        }
        let Ok(file_idx_u32) = u32::try_from(idx) else {
            return Ok(Err("file_index_overflow"));
        };
        let Some((vxf, from_cache)) = resolve_schedule_handle(schedule, idx) else {
            return Ok(Err("missing_opened_file_handle"));
        };
        let file_rows = vxf.row_count();
        if file_rows == 0 {
            continue;
        }
        if state == FileScheduleState::Partial {
            return Ok(Err("partial_selection"));
        }
        if state == FileScheduleState::RowRanges
            && !covers_all_row_ranges(&range_spans, &mut span_cursor, file_idx_u32, file_rows)
        {
            return Ok(Err("partial_row_ranges"));
        }
        scratch_slices.clear();
        if !collect_column_full_dict_slices(
            vxf.footer().layout(),
            &spec.leading_col_name,
            &mut scratch_slices,
            Some(&mut scratch_res),
        )? {
            return Ok(Err("non_full_dict_layout"));
        }
        let mut covered_rows = 0_u64;
        if scratch_slices
            .iter()
            .any(|s| !validate_topk_slice(s, (has_filter, want_utf8), &mut covered_rows))
        {
            return Ok(Err("slice_validation_failed"));
        }
        if covered_rows != file_rows || u32::try_from(parts.len() + scratch_slices.len()).is_err() {
            return Ok(Err("row_count_or_part_overflow"));
        }
        parts_res.reserve_list(&mut parts, scratch_slices.len())?;
        let raw_seg_src = vxf.segment_source();
        let seg_src: Arc<dyn vortex::layout::segments::SegmentSource> = if from_cache {
            Arc::new(CacheOnlyGuardSource { inner: raw_seg_src })
        } else {
            raw_seg_src
        };
        for slice in scratch_slices.drain(..) {
            parts.push(WholeDictPart {
                segment_source: Arc::clone(&seg_src),
                slice,
            });
        }
        parts_res.sync_exact(parts.capacity().saturating_mul(size_of::<WholeDictPart>()))?;
        opened_rows = opened_rows.saturating_add(usize::try_from(file_rows).unwrap_or(usize::MAX));
    }
    drop((
        scratch_slices,
        scratch_res,
        range_spans,
        ranges_res,
        file_states,
        state_res,
    ));
    Ok(Ok((parts, opened_rows)))
}

/// Evaluates `range` on `codes_layout`, racing against `cancel` and recording
/// actual code reads against the execution-local phase and part observer.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, range overflow, or Vortex read
/// error.
async fn read_codes_chunk(
    part_id: u32,
    part: &WholeDictPart,
    col_name: &str,
    (session, reader_ctx, cancel): (
        &VortexSession,
        &vortex::layout::LayoutReaderContext,
        &CancellationToken,
    ),
    range: std::ops::Range<u64>,
    #[cfg(test)] (counters, selected_mask): (&WholeDictRunCounters, Option<&[bool]>),
) -> DataFusionResult<VortexArrayRef> {
    let reader = part
        .slice
        .codes_layout
        .new_reader(
            Arc::from(format!("{col_name}.codes")),
            Arc::clone(&part.segment_source),
            session,
            reader_ctx,
        )
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let expr = vortex::expr::root()
        .bind(reader.dtype())
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let len = usize::try_from(range.end - range.start)
        .map_err(|_| DataFusionError::Internal("codes layout range overflow".to_owned()))?;
    #[cfg(test)]
    if counters.is_ranking() {
        DictHeadWork::add(&counters.ranking_code_visits, len);
    } else if selected_mask
        .is_some_and(|mask| !mask.get(part_id as usize).copied().unwrap_or(false))
    {
        DictHeadWork::add(&counters.unselected_part_visits, 1);
    }
    #[cfg(not(test))]
    let _ = part_id;
    let fut = reader
        .projection_evaluation(
            &range,
            &expr,
            vortex::array::MaskFuture::ready(Mask::new_true(len)),
        )
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(DataFusionError::Execution("query cancelled".to_owned())),
        res = fut => res.map_err(|e| DataFusionError::External(Box::new(e))),
    }
}

/// Visits dictionary codes of `codes[0..len]` and records actual visit counts
/// against the execution-local phase counter.
///
/// # Errors
///
/// Returns [`DataFusionError`] if unpacking or visiting dictionary codes fails.
fn visit_codes_chunk(
    codes: VortexArrayRef,
    len: usize,
    ctx: &mut ExecutionCtx,
    #[cfg(test)] visit_counter: &AtomicUsize,
    mut on_code: impl FnMut(usize, bool, usize),
) -> DataFusionResult<()> {
    let valid = codes
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(len, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let all_valid = valid.all_true();
    #[cfg(test)]
    let mut visited = 0_usize;
    crate::vortex_engine::vector::visit_dict_codes(
        &DictCodes::Packed(codes),
        0,
        len,
        ctx,
        |r, code| {
            #[cfg(test)]
            {
                visited += 1;
            }
            on_code(r, all_valid || valid.value(r), code);
        },
    )?;
    #[cfg(test)]
    DictHeadWork::add(visit_counter, visited);
    Ok(())
}

/// Result of attempting sorted early-stop ranking on one decoded value slice.
enum SortedSliceOutcome {
    /// Early-stop ranking completed cleanly, inspecting `visited` entries.
    Done(usize),
    /// Slice contained nulls or lacked `window` eligible entries; caller must
    /// fall back to full-slice decoding without mutating its heap.
    Fallback,
}

/// Computes the self-contained front-coded range needed to inspect the leading
/// `window + 2` entries for `ASC` (or `= ''`) or the anchor-aligned trailing
/// entries for `DESC`.
///
/// For `DESC`, `range.start` is rounded down to a multiple of
/// [`vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE`] so index `0` of the
/// sliced array remains a valid front-coding restart anchor.
fn sorted_front_coded_range(
    values_len: usize,
    window: usize,
    (descending, empties): (bool, Option<bool>),
) -> std::ops::Range<usize> {
    let prefix_len = window.saturating_add(2).min(values_len);
    if !descending || empties == Some(true) {
        return 0..prefix_len;
    }
    let block = vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;
    let raw_start = values_len.saturating_sub(prefix_len);
    let tail_start = (raw_start / block) * block;
    tail_start..values_len
}

/// Decodes `raw[range]` into a canonical `VarBinViewArray` and its validity
/// mask, applying front-coded UTF-8 decoding when `is_front_coded` is `true`
/// (which requires `range.start` to be a multiple of
/// [`vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE`]).
///
/// # Errors
///
/// Returns [`DataFusionError`] on slice, decode, or memory-admission failure.
fn decode_dict_values_range(
    raw: &VortexArrayRef,
    range: std::ops::Range<usize>,
    is_front_coded: bool,
    ctx: &mut ExecutionCtx,
    (base_est, read_res): (usize, &mut FusedReservation),
    #[cfg(test)] counters: &WholeDictRunCounters,
) -> DataFusionResult<(VortexArrayRef, VarBinViewArray, vortex::mask::Mask)> {
    let slice_len = range.end.saturating_sub(range.start);
    #[cfg(test)]
    DictHeadWork::add(&counters.values_decoded, slice_len);
    let target = if range.start == 0 && range.end == raw.len() {
        raw.clone()
    } else {
        raw.slice(range)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let decoded_arr = if is_front_coded {
        let fc = if target
            .as_opt::<vortex::array::arrays::VarBinView>()
            .is_some()
        {
            target
        } else {
            target
                .execute::<VarBinViewArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .into_array()
        };
        vortex::layout::layouts::dict::decode_front_coded_utf8_default(fc, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    } else {
        target
    };
    let vbv = decoded_arr
        .clone()
        .execute::<VarBinViewArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let validity = vbv
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(slice_len, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    read_res.try_grow_to(
        base_est.saturating_add(usize::try_from(decoded_arr.nbytes()).unwrap_or(usize::MAX)),
    )?;
    Ok((decoded_arr, vbv, validity))
}

/// Ranks all leading `""` entries on a sorted non-null dictionary value slice
/// (`= ''` predicate), stopping on the first non-empty entry or after `window`
/// accepted marks.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory-pool exhaustion.
///
/// # Panics
///
/// Panics if `slice_base + local_idx` exceeds `u32::MAX` (checked during
/// `validate_topk_slice`).
fn rank_sorted_empties_only(
    vbv: &VarBinViewArray,
    (slice_base, is_subslice): (usize, bool),
    (part_id, opts, window): (u32, SortOptions, usize),
    cancel: &CancellationToken,
    (heap, heap_bytes, heap_res): (
        &mut BinaryHeap<WholeDictMark>,
        &mut usize,
        &mut FusedReservation,
    ),
) -> DataFusionResult<SortedSliceOutcome> {
    let (mut visited, mut accepted) = (0_usize, 0_usize);
    // In ascending sorted order, every "" entry sits at the front (0..);
    // tie-breaking keeps the smallest `code` for both ASC and DESC.
    for local_idx in 0..vbv.len() {
        if (visited & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(Some(cancel))?;
        }
        visited += 1;
        let bytes = crate::storage::dictionary::onpair::varbinview_bytes_at(vbv, local_idx);
        if !bytes.is_empty() {
            return Ok(SortedSliceOutcome::Done(visited));
        }
        let code = u32::try_from(slice_base + local_idx).expect("validated values_len");
        offer_entry_mark(
            Some(bytes),
            (part_id, code, opts, window),
            (heap, heap_bytes, heap_res),
        )?;
        accepted += 1;
        if accepted >= window {
            return Ok(SortedSliceOutcome::Done(visited));
        }
    }
    Ok(if is_subslice {
        SortedSliceOutcome::Fallback
    } else {
        SortedSliceOutcome::Done(visited)
    })
}

/// Attempts early-stop ranking over a lexicographically sorted, non-null
/// dictionary value slice `(slice_base..slice_base + vbv.len())` for
/// [`WholeDictPredicate::All`] or [`LiteralMatch::emptiness`].
///
/// Returns [`SortedSliceOutcome::Fallback`] without mutating `heap` when
/// `validity` contains nulls or when a proper sub-slice lacks `window`
/// eligible entries.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory-pool exhaustion.
///
/// # Panics
///
/// Panics if `slice_base + local_idx` exceeds `u32::MAX` (checked during
/// `validate_topk_slice`).
fn try_rank_sorted_slice(
    vbv: &VarBinViewArray,
    validity: &vortex::mask::Mask,
    (slice_base, is_subslice): (usize, bool),
    (part_id, opts, window, empties): (u32, SortOptions, usize, Option<bool>),
    cancel: &CancellationToken,
    (heap, heap_bytes, heap_res): (
        &mut BinaryHeap<WholeDictMark>,
        &mut usize,
        &mut FusedReservation,
    ),
) -> DataFusionResult<SortedSliceOutcome> {
    if !validity.all_true() {
        return Ok(SortedSliceOutcome::Fallback);
    }
    if empties == Some(true) {
        return rank_sorted_empties_only(
            vbv,
            (slice_base, is_subslice),
            (part_id, opts, window),
            cancel,
            (heap, heap_bytes, heap_res),
        );
    }
    let slice_len = vbv.len();
    let (mut start, mut end, mut visited, mut accepted) = (0_usize, slice_len, 0_usize, 0_usize);
    if empties == Some(false) {
        while start < end {
            if (visited & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(Some(cancel))?;
            }
            let edge = if opts.descending { end - 1 } else { start };
            if crate::storage::dictionary::onpair::varbinview_bytes_at(vbv, edge).is_empty() {
                visited += 1;
                if opts.descending {
                    end -= 1;
                } else {
                    start += 1;
                }
            } else {
                break;
            }
        }
    }
    if is_subslice && end.saturating_sub(start) < window {
        return Ok(SortedSliceOutcome::Fallback);
    }
    let mut step = 0_usize;
    let remaining = end.saturating_sub(start);
    while step < remaining {
        if (visited & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(Some(cancel))?;
        }
        let local_idx = if opts.descending {
            end - 1 - step
        } else {
            start + step
        };
        step += 1;
        visited += 1;
        let bytes = crate::storage::dictionary::onpair::varbinview_bytes_at(vbv, local_idx);
        if empties == Some(false) && bytes.is_empty() {
            if opts.descending {
                break;
            }
            continue;
        }
        let code = u32::try_from(slice_base + local_idx).expect("validated values_len");
        offer_entry_mark(
            Some(bytes),
            (part_id, code, opts, window),
            (heap, heap_bytes, heap_res),
        )?;
        accepted += 1;
        if accepted >= window {
            break;
        }
    }
    Ok(SortedSliceOutcome::Done(visited))
}

/// Attempts prefix-only (`ASC` / `= ''`) or anchor-aligned tail-only (`DESC`)
/// front-coded decode and early-stop ranking over a proper sub-slice of `raw`.
///
/// Returns `Ok(Some(visited))` when satisfied, or `Ok(None)` after releasing
/// sub-slice decode memory back to `raw_nbytes` so the caller can fall back to
/// full-slice decoding.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, decode failure, or memory-pool
/// exhaustion.
fn try_rank_sorted_front_coded_subslice(
    raw: &VortexArrayRef,
    (values_len, raw_nbytes): (usize, usize),
    (part_id, opts, window, empties): (u32, SortOptions, usize, Option<bool>),
    (ctx, cancel, read_res): (&mut ExecutionCtx, &CancellationToken, &mut FusedReservation),
    (heap, heap_bytes, heap_res): (
        &mut BinaryHeap<WholeDictMark>,
        &mut usize,
        &mut FusedReservation,
    ),
    #[cfg(test)] counters: &WholeDictRunCounters,
) -> DataFusionResult<Option<usize>> {
    // Vortex sorts NULL dictionary values last, so unfiltered `All` must not
    // rely on prefix-only validity when `raw` is nullable (would miss a
    // trailing NULL under ASC NULLS FIRST).
    if values_len <= window || (empties.is_none() && raw.dtype().is_nullable()) {
        return Ok(None);
    }
    let range = sorted_front_coded_range(values_len, window, (opts.descending, empties));
    if range.start == 0 && range.end == values_len {
        return Ok(None);
    }
    let sub_est = raw_nbytes.max(range.len().saturating_mul(size_of::<u128>()));
    read_res.try_grow_to(sub_est)?;
    let slice_base = range.start;
    let (sub_arr, sub_vbv, sub_validity) = decode_dict_values_range(
        raw,
        range,
        true,
        ctx,
        (sub_est, read_res),
        #[cfg(test)]
        counters,
    )?;
    if let SortedSliceOutcome::Done(visited) = try_rank_sorted_slice(
        &sub_vbv,
        &sub_validity,
        (slice_base, true),
        (part_id, opts, window, empties),
        cancel,
        (heap, heap_bytes, heap_res),
    )? {
        return Ok(Some(visited));
    }
    drop((sub_validity, sub_vbv, sub_arr));
    read_res.sync_exact(raw_nbytes)?;
    Ok(None)
}

/// Evaluates a non-literal single-column predicate over `decoded_arr` using an
/// admitted memory reservation.
///
/// # Errors
///
/// Returns [`DataFusionError`] on Arrow conversion, memory exhaustion, or
/// predicate evaluation failure.
fn eval_arrow_predicate(
    predicate: &WholeDictPredicate,
    literal: Option<&LiteralMatch>,
    decoded_arr: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<Option<arrow::array::BooleanArray>> {
    use vortex::arrow::ExecuteArrowExt as _;
    let WholeDictPredicate::Filter(f) = predicate else {
        return Ok(None);
    };
    if literal.is_some() {
        return Ok(None);
    }
    let decoded = decoded_arr
        .clone()
        .execute_arrow(None, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let eval_res = MemoryConsumer::new("VortexTopKScanExec[whole_dict_eval]").register(pool);
    eval_res.try_grow(decoded.get_array_memory_size())?;
    Ok(Some(f.evaluate(f.cast_admitted(decoded, &eval_res)?)?))
}

/// Decodes `part`'s dictionary entries via [`read_full_dict_slice_values`] and
/// ranks eligible entries into `heap` without reading or visiting row codes.
///
/// For sorted dictionaries with [`WholeDictPredicate::All`] or
/// [`LiteralMatch::emptiness`], front-coded dictionaries decode only the
/// leading `window + 2` entries (or an anchor-aligned tail block for `DESC`)
/// and stop once `window` eligible entries are ranked; any null entry or
/// insufficient sub-slice falls back cleanly to full-slice decoding.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, decode failure, predicate
/// evaluation error, or memory-pool exhaustion.
async fn rank_part_entries(
    part_id: u32,
    part: &WholeDictPart,
    (col_name, opts, window): (&str, SortOptions, usize),
    predicate: &WholeDictPredicate,
    (session, rctx, pool, cancel): (
        &VortexSession,
        &vortex::layout::LayoutReaderContext,
        &Arc<dyn MemoryPool>,
        &CancellationToken,
    ),
    (heap, heap_bytes, heap_res): (
        &mut BinaryHeap<WholeDictMark>,
        &mut usize,
        &mut FusedReservation,
    ),
    #[cfg(test)] counters: &WholeDictRunCounters,
) -> DataFusionResult<usize> {
    check_cancelled(Some(cancel))?;
    #[cfg(test)]
    let _ = counters;
    let values_len = part.slice.values_len;
    if values_len == 0 || window == 0 {
        return Ok(0);
    }
    let literal = match predicate {
        WholeDictPredicate::Filter(f) => LiteralMatch::classify(&f.expr),
        WholeDictPredicate::All => None,
    };
    let empties = literal.as_ref().and_then(LiteralMatch::emptiness);
    let can_early_stop =
        part.slice.is_sorted && (matches!(predicate, WholeDictPredicate::All) || empties.is_some());
    let raw = read_full_dict_slice_values(
        &part.slice,
        col_name,
        Arc::clone(&part.segment_source),
        session,
        rctx,
        Some(cancel),
    )
    .await?
    .into_array();
    let mut read_res = FusedReservation::new("VortexTopKScanExec[whole_dict_values]", pool);
    let raw_nbytes = usize::try_from(raw.nbytes()).unwrap_or(usize::MAX);
    let mut ctx = session.create_execution_ctx();
    if can_early_stop
        && part.slice.is_front_coded
        && let Some(visited) = try_rank_sorted_front_coded_subslice(
            &raw,
            (values_len, raw_nbytes),
            (part_id, opts, window, empties),
            (&mut ctx, cancel, &mut read_res),
            (heap, heap_bytes, heap_res),
            #[cfg(test)]
            counters,
        )?
    {
        return Ok(visited);
    }
    let est = raw_nbytes.max(values_len.saturating_mul(size_of::<u128>()));
    read_res.try_grow_to(est)?;
    let (decoded_arr, vbv, validity) = decode_dict_values_range(
        &raw,
        0..values_len,
        part.slice.is_front_coded,
        &mut ctx,
        (est, &mut read_res),
        #[cfg(test)]
        counters,
    )?;
    if can_early_stop
        && let SortedSliceOutcome::Done(visited) = try_rank_sorted_slice(
            &vbv,
            &validity,
            (0, false),
            (part_id, opts, window, empties),
            cancel,
            (heap, heap_bytes, heap_res),
        )?
    {
        return Ok(visited);
    }
    let all_valid = validity.all_true();
    let arrow_verdict =
        eval_arrow_predicate(predicate, literal.as_ref(), &decoded_arr, &mut ctx, pool)?;
    for (idx, code) in (0..values_len).zip(0_u32..) {
        if (idx & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(Some(cancel))?;
        }
        let entry = (all_valid || validity.value(idx))
            .then(|| crate::storage::dictionary::onpair::varbinview_bytes_at(&vbv, idx));
        let eligible = match (predicate, empties, literal.as_ref(), arrow_verdict.as_ref()) {
            (WholeDictPredicate::All, _, _, _) => true,
            (_, Some(want_empty), _, _) => entry.is_some_and(|b| b.is_empty() == want_empty),
            (_, None, Some(lit), _) => lit.matches(entry)?,
            (_, None, None, Some(arr)) => arr.is_valid(idx) && arr.value(idx),
            _ => false,
        };
        if !eligible {
            continue;
        }
        offer_entry_mark(
            entry,
            (part_id, code, opts, window),
            (heap, heap_bytes, heap_res),
        )?;
    }
    Ok(values_len)
}

/// Pre-admits replacement payload bytes and any backing `BinaryHeap` growth on
/// `heap_res` before mutating `heap`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `heap_res` refuses growth.
fn reserve_heap_slot(
    heap: &BinaryHeap<WholeDictMark>,
    window: usize,
    new_key_bytes: usize,
    (heap_bytes, heap_res): (usize, &mut FusedReservation),
) -> DataFusionResult<()> {
    let old_cap_bytes = heap.capacity().saturating_mul(size_of::<WholeDictMark>());
    let needed_cap_bytes = if heap.len() < window && heap.len() == heap.capacity() {
        heap.capacity()
            .saturating_mul(2)
            .max(HEAP_MIN_GROWTH_CAP)
            .saturating_mul(size_of::<WholeDictMark>())
    } else {
        old_cap_bytes
    };
    heap_res.try_grow_to(
        heap_bytes
            .saturating_add(new_key_bytes)
            .saturating_add(needed_cap_bytes),
    )
}

/// Offers one eligible dictionary entry into the bounded `window` max-heap,
/// pre-admitting both replacement payload bytes and any backing growth before
/// allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `heap_res` refuses growth.
///
/// # Panics
///
/// Does not panic: the `else` branch runs only when `heap.len() >= window > 0`.
fn offer_entry_mark(
    entry: Option<&[u8]>,
    (part_id, code, opts, window): (u32, u32, SortOptions, usize),
    (heap, heap_bytes, heap_res): (
        &mut BinaryHeap<WholeDictMark>,
        &mut usize,
        &mut FusedReservation,
    ),
) -> DataFusionResult<()> {
    if heap.len() >= window
        && heap.peek().is_some_and(|worst| {
            cmp_opt_against_sort_val(entry, &worst.key, opts, |x, o| match o {
                SortVal::Bytes(y) => x.cmp(y.as_slice()),
                _ => Ordering::Equal,
            }) != Ordering::Less
        })
    {
        return Ok(());
    }
    let new_key_bytes = entry.map_or(0, <[u8]>::len);
    reserve_heap_slot(heap, window, new_key_bytes, (*heap_bytes, heap_res))?;
    let key = entry.map_or(SortVal::Null, |b| SortVal::Bytes(b.to_vec()));
    let next_bytes = if heap.len() < window {
        heap_bytes.saturating_add(key.heap_bytes())
    } else {
        let evicted = heap.pop().expect("non-empty full heap");
        heap_bytes
            .saturating_sub(evicted.key.heap_bytes())
            .saturating_add(key.heap_bytes())
    };
    *heap_bytes = next_bytes;
    heap.push(WholeDictMark {
        key,
        opts,
        part_id,
        code,
    });
    heap_res.sync_exact(
        heap_bytes.saturating_add(heap.capacity().saturating_mul(size_of::<WholeDictMark>())),
    )?;
    Ok(())
}

/// Moves winning marks from one worker's bounded `window` heap into the
/// coordinator's global bounded `window` heap without cloning key payloads,
/// pre-admitting replacement bytes and backing growth on `heap_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `heap_res` refuses growth.
///
/// # Panics
///
/// Does not panic: eviction only runs when `heap.len() >= window > 0`.
fn merge_worker_heap(
    worker_heap: BinaryHeap<WholeDictMark>,
    window: usize,
    (heap, heap_bytes, heap_res): (
        &mut BinaryHeap<WholeDictMark>,
        &mut usize,
        &mut FusedReservation,
    ),
) -> DataFusionResult<()> {
    for mark in worker_heap {
        if heap.len() >= window && heap.peek().is_some_and(|worst| mark >= *worst) {
            continue;
        }
        let new_key_bytes = mark.key.heap_bytes();
        reserve_heap_slot(heap, window, new_key_bytes, (*heap_bytes, heap_res))?;
        let evicted_bytes = if heap.len() < window {
            0
        } else {
            heap.pop().expect("non-empty full heap").key.heap_bytes()
        };
        *heap_bytes = heap_bytes
            .saturating_sub(evicted_bytes)
            .saturating_add(new_key_bytes);
        heap.push(mark);
        heap_res.sync_exact(
            heap_bytes.saturating_add(heap.capacity().saturating_mul(size_of::<WholeDictMark>())),
        )?;
    }
    Ok(())
}

/// Tallies exact `u64` row multiplicities for sorted unique `targets` inside
/// one selected part using the shared direct-indexed [`head_table_len`],
/// [`push_head_table`], and [`head_slot`] machinery.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, out-of-range codes, `u64`
/// overflow, decode failure, or memory-pool exhaustion.
///
/// # Panics
///
/// Panics if `targets` is empty (callers only schedule parts with `>= 1` mark).
async fn tally_selected_part(
    part_id: u32,
    part: &WholeDictPart,
    col_name: &str,
    targets: &[(u32, usize)],
    (session, rctx, cancel): (
        &VortexSession,
        &vortex::layout::LayoutReaderContext,
        &CancellationToken,
    ),
    (retained_bytes, res): (usize, &mut FusedReservation),
    #[cfg(test)] guards: &TallyClaimGuards,
) -> DataFusionResult<Vec<u64>> {
    debug_assert!(!targets.is_empty());
    debug_assert!(targets.windows(2).all(|w| w[0].0 < w[1].0));
    #[cfg(test)]
    if guards
        .claimed
        .get(part_id as usize)
        .is_some_and(|flag| flag.swap(true, AtomicOrdering::AcqRel))
    {
        DictHeadWork::add(&guards.counters.duplicate_part_claims, 1);
    }
    let heads_bytes = targets.len().saturating_mul(size_of::<(u32, u32)>());
    let counts_bytes = targets.len().saturating_mul(size_of::<u64>());
    res.try_grow_to(
        retained_bytes
            .saturating_add(heads_bytes)
            .saturating_add(counts_bytes),
    )?;
    let heads: Vec<(u32, u32)> = targets.iter().map(|&(code, _)| (code, 0)).collect();
    let table_len = head_table_len(&heads);
    let table_bytes = table_len.saturating_mul(size_of::<u32>());
    let working_bytes = retained_bytes
        .saturating_add(heads_bytes)
        .saturating_add(table_bytes)
        .saturating_add(counts_bytes);
    res.try_grow_to(working_bytes)?;
    let mut table = Vec::new();
    push_head_table(&heads, &mut table);
    let mut counts = vec![0_u64; targets.len()];
    let mut ctx = session.create_execution_ctx();
    let total = u64::try_from(part.slice.row_count).unwrap_or(u64::MAX);
    let (mut start, mut oor, mut ovf) = (0_u64, None, false);
    while start < total {
        check_cancelled(Some(cancel))?;
        let end = (start + WHOLE_DICT_TALLY_CHUNK_ROWS as u64).min(total);
        let len = usize::try_from(end - start).expect("bounded chunk len");
        let codes = read_codes_chunk(
            part_id,
            part,
            col_name,
            (session, rctx, cancel),
            start..end,
            #[cfg(test)]
            (
                guards.counters.as_ref(),
                Some(guards.selected_mask.as_slice()),
            ),
        )
        .await?;
        let chunk_bytes = usize::try_from(codes.nbytes()).unwrap_or(usize::MAX);
        res.try_grow_to(working_bytes.saturating_add(chunk_bytes))?;
        visit_codes_chunk(
            codes,
            len,
            &mut ctx,
            #[cfg(test)]
            &guards.counters.tally_code_visits,
            |_r, valid, code| {
                if !valid {
                    return;
                }
                if code >= part.slice.values_len {
                    oor = Some(code);
                    return;
                }
                if let Some(slot) = head_slot(&heads, &table, code) {
                    match counts[slot].checked_add(1) {
                        Some(next) => counts[slot] = next,
                        None => ovf = true,
                    }
                }
            },
        )?;
        res.sync_exact(working_bytes)?;
        start = end;
    }
    drop((table, heads));
    res.sync_exact(retained_bytes.saturating_add(counts_bytes))?;
    if let Some(code) = oor {
        return Err(DataFusionError::Execution(format!(
            "dictionary code {code} out of range for {}-entry dictionary",
            part.slice.values_len
        )));
    }
    if ovf {
        return Err(DataFusionError::Execution(
            "dictionary multiplicity overflowed u64".to_owned(),
        ));
    }
    Ok(counts)
}

/// Builds shared test-only ownership guards for one parallel selected-part tally.
#[cfg(test)]
fn build_tally_claim_guards(
    parts_len: usize,
    selected: &[SelectedPart],
    counters: &Arc<WholeDictRunCounters>,
) -> TallyClaimGuards {
    let mut selected_mask = vec![false; parts_len];
    for &(pid, _) in selected {
        if let Some(slot) = selected_mask.get_mut(pid as usize) {
            *slot = true;
        }
    }
    let claimed = (0..parts_len).map(|_| AtomicBool::new(false)).collect();
    TallyClaimGuards {
        selected_mask: Arc::new(selected_mask),
        claimed: Arc::new(claimed),
        counters: Arc::clone(counters),
    }
}

/// Drains `join_set`, passing each successful worker payload to `on_ok` and
/// prioritizing any non-cache-miss fatal error over a concurrent
/// [`CacheOnlySegmentMiss`].
///
/// # Errors
///
/// Returns the first non-cache-miss error (or join panic) immediately
/// (cancelling `child_cancel` and aborting siblings), any error returned by
/// `on_ok`, or the first [`CacheOnlySegmentMiss`] once all in-flight workers
/// have finished.
///
/// # Panics
///
/// Does not panic in production; under `#[cfg(test)]`, panics if the test-only
/// cache-miss acknowledgement mutex is poisoned.
async fn drain_worker_join_set<T: 'static>(
    join_set: &mut tokio::task::JoinSet<DataFusionResult<T>>,
    stop_claiming: &AtomicBool,
    (parent_cancel, child_cancel): (&CancellationToken, &CancellationToken),
    mut on_ok: impl FnMut(T) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let mut first_cache_miss: Option<DataFusionError> = None;
    while let Some(joined) = join_set.join_next().await {
        let step = match joined {
            Ok(res) => res,
            Err(e) => Err(DataFusionError::Execution(format!(
                "whole-dict worker join error: {e}"
            ))),
        };
        match step {
            Ok(payload) => {
                if let Err(err) = on_ok(payload) {
                    child_cancel.cancel();
                    abort_and_drain_join_set(join_set).await;
                    return Err(err);
                }
            }
            Err(err) if is_cache_only_miss(&err, parent_cancel) => {
                // Stop claiming new parts, but let in-flight workers finish so
                // any concurrent genuine error takes precedence over fallback.
                stop_claiming.store(true, AtomicOrdering::Release);
                if first_cache_miss.is_none() {
                    first_cache_miss = Some(err);
                }
                #[cfg(test)]
                if let Some(tx) = CACHE_MISS_RECORDED_ACK
                    .lock()
                    .expect("cache miss ack lock")
                    .as_ref()
                {
                    let _ = tx.send_replace(true);
                }
            }
            Err(err) => {
                child_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(err);
            }
        }
    }
    if let Some(miss) = first_cache_miss {
        return Err(miss);
    }
    Ok(())
}

/// Spawns `future` onto `join_set`, inheriting `lanes` when active.
fn spawn_laned<T: Send + 'static>(
    join_set: &mut tokio::task::JoinSet<T>,
    lanes: Option<wyrd_runtime::resources::Inherited>,
    future: impl std::future::Future<Output = T> + Send + 'static,
) {
    match lanes {
        Some(l) => join_set.spawn(l.laned(future)),
        None => join_set.spawn(future),
    };
}

/// Ranks entries across `parts_arc` in parallel using up to `target_partitions`
/// workers inheriting any active [`wyrd_runtime::resources::Inherited`] CPU
/// lanes, each maintaining an independent bounded `window` heap and
/// [`FusedReservation`] before merging into the coordinator's global heap.
///
/// # Errors
///
/// Returns [`DataFusionError`] on worker failure, join panic, cancellation, or
/// memory-pool exhaustion.
///
/// # Panics
///
/// Panics if a validated part ordinal exceeds `u32::MAX` (checked during
/// `inspect_opened_files`).
async fn rank_parts_parallel(
    parts_arc: &Arc<Vec<WholeDictPart>>,
    predicate: &Arc<WholeDictPredicate>,
    spec: &TopKScanSpec,
    (pool, target_partitions, rctx, parent_cancel): (
        &Arc<dyn MemoryPool>,
        usize,
        &vortex::layout::LayoutReaderContext,
        &CancellationToken,
    ),
    #[cfg(test)] counters: &Arc<WholeDictRunCounters>,
) -> DataFusionResult<(BinaryHeap<WholeDictMark>, usize, FusedReservation, usize)> {
    let window = spec.skip.saturating_add(spec.fetch);
    let opts = spec.sort_options[0];
    let mut heap_res = FusedReservation::new("VortexTopKScanExec[whole_dict_heap]", pool);
    let (mut heap, mut heap_bytes, mut entries_ranked) = (BinaryHeap::new(), 0_usize, 0_usize);
    if parts_arc.is_empty() || window == 0 {
        return Ok((heap, heap_bytes, heap_res, 0));
    }
    let rank_cancel = parent_cancel.child_token();
    let stop_claiming = Arc::new(AtomicBool::new(false));
    let cursor = Arc::new(AtomicUsize::new(0));
    let inherited = wyrd_runtime::resources::Inherited::current();
    let mut join_set = tokio::task::JoinSet::new();
    for _ in 0..target_partitions.min(parts_arc.len()).max(1) {
        let p_arc = Arc::clone(parts_arc);
        let pred_arc = Arc::clone(predicate);
        let c_arc = Arc::clone(&cursor);
        let stop_arc = Arc::clone(&stop_claiming);
        let col = spec.leading_col_name.clone();
        let sess = spec.phase1_source.vortex_session().clone();
        let rc = rctx.clone();
        let tok = rank_cancel.clone();
        let wp = Arc::clone(pool);
        #[cfg(test)]
        let w_counters = Arc::clone(counters);
        let worker = async move {
            let mut local_heap = BinaryHeap::new();
            let mut local_bytes = 0_usize;
            let mut local_ranked = 0_usize;
            #[cfg(test)]
            let mut claimed_any = false;
            let mut lres = FusedReservation::new("VortexTopKScanExec[whole_dict_rank_heap]", &wp);
            loop {
                if stop_arc.load(AtomicOrdering::Acquire) {
                    break;
                }
                let idx = c_arc.fetch_add(1, AtomicOrdering::Relaxed);
                let Some(part) = p_arc.get(idx) else {
                    break;
                };
                #[cfg(test)]
                if !claimed_any {
                    claimed_any = true;
                    DictHeadWork::add(&w_counters.ranking_workers_used, 1);
                }
                let part_id = u32::try_from(idx).expect("validated part_id");
                let ranked = rank_part_entries(
                    part_id,
                    part,
                    (&col, opts, window),
                    pred_arc.as_ref(),
                    (&sess, &rc, &wp, &tok),
                    (&mut local_heap, &mut local_bytes, &mut lres),
                    #[cfg(test)]
                    w_counters.as_ref(),
                )
                .await?;
                #[cfg(test)]
                w_counters
                    .max_slice_ranked
                    .fetch_max(ranked, AtomicOrdering::Relaxed);
                local_ranked = local_ranked.saturating_add(ranked);
            }
            Ok::<_, DataFusionError>((local_heap, local_ranked, lres))
        };
        spawn_laned(&mut join_set, inherited.clone(), worker);
    }
    drain_worker_join_set(
        &mut join_set,
        &stop_claiming,
        (parent_cancel, &rank_cancel),
        |(local_heap, local_ranked, lres)| {
            entries_ranked = entries_ranked.saturating_add(local_ranked);
            merge_worker_heap(
                local_heap,
                window,
                (&mut heap, &mut heap_bytes, &mut heap_res),
            )?;
            drop(lres);
            Ok(())
        },
    )
    .await?;
    Ok((heap, heap_bytes, heap_res, entries_ranked))
}

/// Tallies selected parts once per parallel owner without cloning target code
/// lists, holding worker reservations until merged into the charged `counts`
/// vector.
///
/// # Errors
///
/// Returns [`DataFusionError`] on worker failure, join panic, cancellation, or
/// memory-pool exhaustion.
async fn tally_selected_parts_parallel(
    parts_arc: &Arc<Vec<WholeDictPart>>,
    selected: Arc<Vec<SelectedPart>>,
    marks_len: usize,
    spec: &TopKScanSpec,
    (pool, target_partitions, rctx, parent_cancel): (
        &Arc<dyn MemoryPool>,
        usize,
        &vortex::layout::LayoutReaderContext,
        &CancellationToken,
    ),
    #[cfg(test)] counters: &Arc<WholeDictRunCounters>,
) -> DataFusionResult<(usize, Vec<u64>, FusedReservation)> {
    let mut counts_res = FusedReservation::new("VortexTopKScanExec[whole_dict_counts]", pool);
    counts_res.try_grow_to(marks_len.saturating_mul(size_of::<u64>()))?;
    let mut counts = vec![0_u64; marks_len];
    let selected_len = selected.len();
    if selected_len == 0 {
        return Ok((0, counts, counts_res));
    }
    #[cfg(test)]
    let guards = Arc::new(build_tally_claim_guards(
        parts_arc.len(),
        &selected,
        counters,
    ));
    let tally_cancel = parent_cancel.child_token();
    let stop_claiming = Arc::new(AtomicBool::new(false));
    let cursor = Arc::new(AtomicUsize::new(0));
    let inherited = wyrd_runtime::resources::Inherited::current();
    let mut join_set = tokio::task::JoinSet::new();
    for _ in 0..target_partitions.min(selected_len).max(1) {
        let p_arc = Arc::clone(parts_arc);
        let s_arc = Arc::clone(&selected);
        let c_arc = Arc::clone(&cursor);
        let stop_arc = Arc::clone(&stop_claiming);
        let col = spec.leading_col_name.clone();
        let sess = spec.phase1_source.vortex_session().clone();
        let rc = rctx.clone();
        let tok = tally_cancel.clone();
        let wp = Arc::clone(pool);
        #[cfg(test)]
        let w_guards = Arc::clone(&guards);
        spawn_laned(&mut join_set, inherited.clone(), async move {
            let mut out: Vec<(usize, Vec<u64>)> = Vec::new();
            let mut retained = 0_usize;
            let mut lres = FusedReservation::new("VortexTopKScanExec[whole_dict_tally]", &wp);
            let mut out_res =
                FusedReservation::new("VortexTopKScanExec[whole_dict_tally_out]", &wp);
            loop {
                if stop_arc.load(AtomicOrdering::Acquire) {
                    break;
                }
                let sel_idx = c_arc.fetch_add(1, AtomicOrdering::Relaxed);
                let Some((pid, targets)) = s_arc.get(sel_idx) else {
                    break;
                };
                let part_counts = tally_selected_part(
                    *pid,
                    &p_arc[*pid as usize],
                    &col,
                    targets,
                    (&sess, &rc, &tok),
                    (retained, &mut lres),
                    #[cfg(test)]
                    w_guards.as_ref(),
                )
                .await?;
                let next_retained = retained
                    .saturating_add(part_counts.capacity().saturating_mul(size_of::<u64>()));
                out_res.reserve_list(&mut out, 1)?;
                retained = next_retained;
                out.push((sel_idx, part_counts));
                out_res.sync_exact(
                    out.capacity()
                        .saturating_mul(size_of::<(usize, Vec<u64>)>()),
                )?;
            }
            Ok::<_, DataFusionError>((out, lres, out_res))
        });
    }
    let mut tallied_parts = 0_usize;
    let mut worker_res = Vec::new();
    drain_worker_join_set(
        &mut join_set,
        &stop_claiming,
        (parent_cancel, &tally_cancel),
        |(rows, lres, out_res)| {
            for (sel_idx, part_counts) in rows {
                tallied_parts += 1;
                let (_, targets) = &selected[sel_idx];
                for (&(_, mark_idx), count) in targets.iter().zip(part_counts) {
                    counts[mark_idx] = count;
                }
            }
            worker_res.push((lres, out_res));
            Ok(())
        },
    )
    .await?;
    drop(worker_res);
    Ok((tallied_parts, counts, counts_res))
}

/// Seals winning `marks` into sorted distinct `(part_id, [(code, mark_idx)])`
/// groups charged to `sel_res` (outer and every inner vector capacity).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if pool admission fails.
fn group_marks_by_part(
    marks: &[WholeDictMark],
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(Vec<SelectedPart>, FusedReservation)> {
    let mut group_res = FusedReservation::new("VortexTopKScanExec[whole_dict_group]", pool);
    let mut by_part: Vec<(u32, u32, usize)> = Vec::new();
    group_res.try_grow_to(marks.len().saturating_mul(size_of::<(u32, u32, usize)>()))?;
    by_part.reserve_exact(marks.len());
    for (i, m) in marks.iter().enumerate() {
        by_part.push((m.part_id, m.code, i));
    }
    by_part.sort_unstable_by_key(|&(p, c, _)| (p, c));
    let mut sel_res = FusedReservation::new("VortexTopKScanExec[whole_dict_selected]", pool);
    let mut selected: Vec<SelectedPart> = Vec::new();
    let mut inner_bytes = 0_usize;
    for (part_id, code, mark_idx) in by_part {
        match selected.last_mut() {
            Some((last_part, codes)) if *last_part == part_id => {
                let old_inner = codes.capacity().saturating_mul(size_of::<(u32, usize)>());
                sel_res.reserve_list(codes, 1)?;
                let new_inner = codes.capacity().saturating_mul(size_of::<(u32, usize)>());
                inner_bytes = inner_bytes
                    .saturating_sub(old_inner)
                    .saturating_add(new_inner);
                codes.push((code, mark_idx));
                sel_res.sync_exact(
                    inner_bytes.saturating_add(
                        selected
                            .capacity()
                            .saturating_mul(size_of::<SelectedPart>()),
                    ),
                )?;
            }
            _ => {
                let mut codes = Vec::new();
                sel_res.try_grow_to(
                    inner_bytes
                        .saturating_add(
                            selected
                                .capacity()
                                .saturating_mul(size_of::<SelectedPart>()),
                        )
                        .saturating_add(size_of::<(u32, usize)>())
                        .saturating_add(size_of::<SelectedPart>()),
                )?;
                codes.reserve_exact(1);
                inner_bytes = inner_bytes
                    .saturating_add(codes.capacity().saturating_mul(size_of::<(u32, usize)>()));
                codes.push((code, mark_idx));
                sel_res.reserve_list(&mut selected, 1)?;
                selected.push((part_id, codes));
                sel_res.sync_exact(
                    inner_bytes.saturating_add(
                        selected
                            .capacity()
                            .saturating_mul(size_of::<SelectedPart>()),
                    ),
                )?;
            }
        }
    }
    drop(group_res);
    Ok((selected, sel_res))
}

/// Appends repeated optional UTF-8 values from `runs` into `append_opt`,
/// validating UTF-8 once per run and polling cancellation every
/// `CANCEL_POLL_ROW_MASK + 1` emitted rows.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on invalid UTF-8 or cancellation.
fn populate_utf8_runs(
    runs: &[(&SortVal, usize)],
    cancel: &CancellationToken,
    mut append_opt: impl FnMut(Option<&str>),
) -> DataFusionResult<()> {
    let mut emitted = 0_usize;
    for &(val, count) in runs {
        let s = match val {
            SortVal::Bytes(bytes) => Some(std::str::from_utf8(bytes).map_err(|e| {
                DataFusionError::Execution(format!("invalid UTF-8 sort value: {e}"))
            })?),
            _ => None,
        };
        for _ in 0..count {
            if (emitted & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(Some(cancel))?;
            }
            append_opt(s);
            emitted += 1;
        }
    }
    Ok(())
}

/// Appends repeated optional binary values from `runs` into `append_opt`,
/// polling cancellation every `CANCEL_POLL_ROW_MASK + 1` emitted rows.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
fn populate_binary_runs(
    runs: &[(&SortVal, usize)],
    cancel: &CancellationToken,
    mut append_opt: impl FnMut(Option<&[u8]>),
) -> DataFusionResult<()> {
    let mut emitted = 0_usize;
    for &(val, count) in runs {
        let bytes = match val {
            SortVal::Bytes(b) => Some(b.as_slice()),
            _ => None,
        };
        for _ in 0..count {
            if (emitted & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(Some(cancel))?;
            }
            append_opt(bytes);
            emitted += 1;
        }
    }
    Ok(())
}

/// Computes `(payload_bytes, ool_bytes)` across all repeated key runs in one
/// output chunk.
fn run_chunk_byte_totals(runs: &[(&SortVal, usize)]) -> (usize, usize) {
    let (mut payload, mut ool) = (0_usize, 0_usize);
    for &(val, count) in runs {
        if let SortVal::Bytes(b) = val {
            let len = b.len();
            payload = payload.saturating_add(len.saturating_mul(count));
            if len > arrow::array::MAX_INLINE_VIEW_LEN as usize {
                ool = ool.saturating_add(len.saturating_mul(count));
            }
        }
    }
    (payload, ool)
}

/// Builds one string or binary Arrow column array directly from `(SortVal, repeat)`
/// runs without materializing skipped offset rows.
///
/// # Errors
///
/// Returns [`DataFusionError`] on invalid UTF-8, cancellation, or unsupported
/// output data type.
fn build_varlen_array_from_runs(
    runs: &[(&SortVal, usize)],
    rows: usize,
    (payload, ool): (usize, usize),
    dt: &DataType,
    cancel: &CancellationToken,
) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Utf8 => {
            let mut b = StringBuilder::with_capacity(rows, payload);
            populate_utf8_runs(runs, cancel, |opt| b.append_option(opt))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let mut b = LargeStringBuilder::with_capacity(rows, payload);
            populate_utf8_runs(runs, cancel, |opt| b.append_option(opt))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let ool_block = view_builder_ool_block_bytes(ool);
            let mut b = match u32::try_from(ool_block) {
                Ok(bs) if bs > 0 => {
                    StringViewBuilder::with_capacity(rows).with_fixed_block_size(bs)
                }
                _ => StringViewBuilder::with_capacity(rows),
            };
            populate_utf8_runs(runs, cancel, |opt| b.append_option(opt))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::Binary => {
            let mut b = BinaryBuilder::with_capacity(rows, payload);
            populate_binary_runs(runs, cancel, |opt| b.append_option(opt))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let mut b = LargeBinaryBuilder::with_capacity(rows, payload);
            populate_binary_runs(runs, cancel, |opt| b.append_option(opt))?;
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let ool_block = view_builder_ool_block_bytes(ool);
            let mut b = match u32::try_from(ool_block) {
                Ok(bs) if bs > 0 => {
                    BinaryViewBuilder::with_capacity(rows).with_fixed_block_size(bs)
                }
                _ => BinaryViewBuilder::with_capacity(rows),
            };
            populate_binary_runs(runs, cancel, |opt| b.append_option(opt))?;
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported whole-dictionary output data type: {other:?}"
        ))),
    }
}

/// Estimates Arrow memory footprint for one output chunk of `runs`.
fn estimate_chunk_output_bytes(
    runs: &[(&SortVal, usize)],
    rows: usize,
    output_schema: &SchemaRef,
) -> (usize, (usize, usize)) {
    let (payload, ool) = run_chunk_byte_totals(runs);
    let dt = output_schema.field(0).data_type();
    let per_col = match dt {
        DataType::Utf8 | DataType::Binary => payload
            .saturating_add(rows.saturating_add(1).saturating_mul(size_of::<i32>()))
            .saturating_add(rows.div_ceil(8)),
        DataType::LargeUtf8 | DataType::LargeBinary => payload
            .saturating_add(rows.saturating_add(1).saturating_mul(size_of::<i64>()))
            .saturating_add(rows.div_ceil(8)),
        DataType::Utf8View | DataType::BinaryView => ool
            .saturating_add(rows.saturating_mul(size_of::<u128>()))
            .saturating_add(rows.div_ceil(8)),
        _ => payload,
    };
    let est = per_col.saturating_add(size_of::<RecordBatch>());
    (est, (payload, ool))
}

/// Flushes one accumulated chunk of `(SortVal, repeat)` runs into `batches`,
/// pre-admitting output memory on `emit_res` before constructing the Arrow array.
///
/// # Errors
///
/// Returns [`DataFusionError`] on memory exhaustion, invalid UTF-8,
/// cancellation, or batch construction failure.
fn flush_emit_chunk(
    runs: &mut Vec<(&SortVal, usize)>,
    chunk_rows: &mut usize,
    output_schema: &SchemaRef,
    (batches, actual_bytes, emit_res): (&mut Vec<RecordBatch>, &mut usize, &mut FusedReservation),
    cancel: &CancellationToken,
) -> DataFusionResult<()> {
    if *chunk_rows == 0 {
        return Ok(());
    }
    let rows = *chunk_rows;
    let (est, totals) = estimate_chunk_output_bytes(runs, rows, output_schema);
    let vec_bytes = batches
        .capacity()
        .saturating_add(1)
        .saturating_mul(size_of::<RecordBatch>());
    emit_res.try_grow_to(actual_bytes.saturating_add(vec_bytes).saturating_add(est))?;
    let col0 = build_varlen_array_from_runs(
        runs,
        rows,
        totals,
        output_schema.field(0).data_type(),
        cancel,
    )?;
    let cols: Vec<ArrayRef> = (0..output_schema.fields().len())
        .map(|_| Arc::clone(&col0))
        .collect();
    let batch = RecordBatch::try_new(Arc::clone(output_schema), cols)?;
    let batch_bytes = batch.get_array_memory_size();
    emit_res.reserve_list(batches, 1)?;
    batches.push(batch);
    *actual_bytes = actual_bytes.saturating_add(batch_bytes);
    emit_res.sync_exact(
        actual_bytes.saturating_add(batches.capacity().saturating_mul(size_of::<RecordBatch>())),
    )?;
    runs.clear();
    *chunk_rows = 0;
    Ok(())
}

/// Emits `[skip..skip + fetch]` rows directly from multiplicity runs into
/// chunked [`RetainedBatches`], consuming `skip` in O(1) per run without
/// materializing skipped payloads.
///
/// # Errors
///
/// Returns [`DataFusionError`] if a proven referenced entry has zero rows,
/// cancellation fires, UTF-8 validation fails, or memory admission fails.
fn emit_marks_in_batches(
    marks: &[WholeDictMark],
    counts: &[u64],
    output_schema: &SchemaRef,
    (skip, fetch): (usize, usize),
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(RetainedBatches, usize)> {
    let mut emit_res = FusedReservation::new("VortexTopKScanExec[whole_dict_emit]", pool);
    let mut runs_res = FusedReservation::new("VortexTopKScanExec[whole_dict_runs]", pool);
    let mut batches = Vec::new();
    let mut actual_bytes = 0_usize;
    let mut runs: Vec<(&SortVal, usize)> = Vec::new();
    let mut chunk_rows = 0_usize;
    let mut rem_skip = u64::try_from(skip).unwrap_or(u64::MAX);
    let mut rem_fetch = fetch;
    let mut emitted_rows = 0_usize;
    for (mark, &count) in marks.iter().zip(counts) {
        check_cancelled(Some(cancel))?;
        if count == 0 {
            return Err(DataFusionError::Internal(
                "whole-dictionary proof entry had zero referencing rows".to_owned(),
            ));
        }
        if rem_fetch == 0 {
            continue;
        }
        if rem_skip >= count {
            rem_skip -= count;
            continue;
        }
        let available = count - rem_skip;
        rem_skip = 0;
        let mut take = usize::try_from(available.min(rem_fetch as u64)).unwrap_or(rem_fetch);
        rem_fetch -= take;
        emitted_rows = emitted_rows.saturating_add(take);
        while take > 0 {
            let space = TOP_K_DRAIN_BATCH_ROWS - chunk_rows;
            let n = take.min(space);
            runs_res.reserve_list(&mut runs, 1)?;
            runs.push((&mark.key, n));
            chunk_rows += n;
            take -= n;
            if chunk_rows == TOP_K_DRAIN_BATCH_ROWS {
                flush_emit_chunk(
                    &mut runs,
                    &mut chunk_rows,
                    output_schema,
                    (&mut batches, &mut actual_bytes, &mut emit_res),
                    cancel,
                )?;
            }
        }
    }
    flush_emit_chunk(
        &mut runs,
        &mut chunk_rows,
        output_schema,
        (&mut batches, &mut actual_bytes, &mut emit_res),
        cancel,
    )?;
    drop((runs, runs_res));
    Ok((
        RetainedBatches::from_parts(batches, vec![emit_res]),
        emitted_rows,
    ))
}

/// Test-only acknowledgement raised immediately after `drain_tally_join_set`
/// records a [`CacheOnlySegmentMiss`], letting deterministic race tests release
/// a sibling worker without sleeping.
#[cfg(test)]
static CACHE_MISS_RECORDED_ACK: std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>> =
    std::sync::Mutex::new(None);

/// Installs `tx` as the test-only acknowledgement notified when
/// `drain_tally_join_set` records a [`CacheOnlySegmentMiss`].
#[cfg(test)]
pub(super) fn set_cache_miss_recorded_ack(tx: Option<tokio::sync::watch::Sender<bool>>) {
    *CACHE_MISS_RECORDED_ACK.lock().expect("cache miss ack lock") = tx;
}

/// Logs a single debug event describing why `whole_dict_heads` declined.
fn log_whole_dict_decline(reason: &str, col: &str) {
    tracing::debug!(reason, col, "whole_dict_heads declined");
}

/// Output of [`rank_and_emit_whole_dict`] on success.
struct WholeDictOutcome {
    /// Emitted output batches.
    retained: RetainedBatches,
    /// Total dictionary slices inspected.
    slices_total: usize,
    /// Total dictionary entries ranked.
    entries_ranked: usize,
    /// Distinct parts selected for tallying.
    selected_len: usize,
    /// Parts actually tallied.
    tallied_parts: usize,
    /// Output rows emitted after `skip`.
    emitted_rows: usize,
}

/// Ranks entries across `parts`, tallies selected-part multiplicities in
/// parallel under a child cancellation token so tally failure never cancels
/// the caller's token, and emits winning output batches. Returns `Ok(None)`
/// when a cache-only segment source misses during ranking or tallying.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, memory exhaustion, or
/// non-cache-miss decode failures.
///
/// # Panics
///
/// Panics if a validated part ordinal exceeds `u32::MAX` (checked during
/// `inspect_opened_files`).
async fn rank_and_emit_whole_dict(
    spec: &Arc<TopKScanSpec>,
    parts: Vec<WholeDictPart>,
    parts_res: FusedReservation,
    predicate: Arc<WholeDictPredicate>,
    (pool, target_partitions, worker_cancel): (&Arc<dyn MemoryPool>, usize, &CancellationToken),
    #[cfg(test)] run_counters: &Arc<WholeDictRunCounters>,
) -> DataFusionResult<Option<WholeDictOutcome>> {
    let rctx = vortex::layout::LayoutReaderContext::default();
    let slices_total = parts.len();
    let parts_arc = Arc::new(parts);
    let rank_res = rank_parts_parallel(
        &parts_arc,
        &predicate,
        spec,
        (pool, target_partitions, &rctx, worker_cancel),
        #[cfg(test)]
        run_counters,
    )
    .await;
    let (heap, heap_bytes, mut heap_res, entries_ranked) = match rank_res {
        Ok(res) => res,
        Err(err) if is_cache_only_miss(&err, worker_cancel) => {
            log_whole_dict_decline("cached_segment_miss", &spec.leading_col_name);
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let marks = heap.into_sorted_vec();
    heap_res.sync_exact(
        heap_bytes.saturating_add(marks.capacity().saturating_mul(size_of::<WholeDictMark>())),
    )?;
    let (selected, sel_res) = group_marks_by_part(&marks, pool)?;
    let selected_len = selected.len();
    let selected_arc = Arc::new(selected);
    #[cfg(test)]
    run_counters.enter_tally_phase();
    let tally_res = tally_selected_parts_parallel(
        &parts_arc,
        Arc::clone(&selected_arc),
        marks.len(),
        spec,
        (pool, target_partitions, &rctx, worker_cancel),
        #[cfg(test)]
        run_counters,
    )
    .await;
    let (tallied_parts, counts, counts_res) = match tally_res {
        Ok(res) => res,
        Err(err) if is_cache_only_miss(&err, worker_cancel) => {
            log_whole_dict_decline("cached_segment_miss", &spec.leading_col_name);
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    drop((selected_arc, sel_res, parts_arc, parts_res));
    let (retained, emitted_rows) = emit_marks_in_batches(
        &marks,
        &counts,
        &spec.output_schema,
        (spec.skip, spec.fetch),
        pool,
        worker_cancel,
    )?;
    drop((counts, counts_res, marks, heap_res));
    Ok(Some(WholeDictOutcome {
        retained,
        slices_total,
        entries_ranked,
        selected_len,
        tallied_parts,
        emitted_rows,
    }))
}

/// Attempts key-only ordered text Top-K directly over whole-domain dictionary
/// entries and tallies multiplicities solely in the selected parts.
///
/// Returns `Ok(None)` before reading dictionary values or codes whenever the
/// plan, predicate, unavailable scheduled handles, or any file footer fails
/// whole-dictionary coverage proof, or when a cache-only handle misses a
/// segment during ranking or tallying. Issues zero extra object-store opens.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, I/O, decode, predicate,
/// multiplicity, or memory-pool failure.
pub(super) async fn try_execute_whole_dict_heads(
    spec: &Arc<TopKScanSpec>,
    schedule: &mut TopKSchedule,
    (pool, target_partitions, worker_cancel): (&Arc<dyn MemoryPool>, usize, &CancellationToken),
    run_metrics: &TopKRunMetrics,
) -> DataFusionResult<Option<RetainedBatches>> {
    let predicate =
        match classify_predicate(spec, schedule.coalesced_whole_files, pool, worker_cancel) {
            Ok(pred) => pred,
            Err(reason) => {
                schedule.release_cached_opened_files();
                log_whole_dict_decline(reason, &spec.leading_col_name);
                return Ok(None);
            }
        };
    let mut parts_res = FusedReservation::new("VortexTopKScanExec[whole_dict_parts]", pool);
    let has_filter = matches!(predicate, WholeDictPredicate::Filter(_));
    let inspect_res = inspect_opened_files(
        spec,
        schedule,
        has_filter,
        (pool, worker_cancel),
        &mut parts_res,
    );
    // `parts` holds cloned `Arc<dyn SegmentSource>` handles, so cached file
    // slots can be released before ranking or fallback begins.
    schedule.release_cached_opened_files();
    let (parts, opened_rows) = match inspect_res? {
        Ok(inspected) => inspected,
        Err(reason) => {
            log_whole_dict_decline(reason, &spec.leading_col_name);
            return Ok(None);
        }
    };
    #[cfg(test)]
    let run_counters = Arc::new(WholeDictRunCounters::default());
    let Some(outcome) = rank_and_emit_whole_dict(
        spec,
        parts,
        parts_res,
        Arc::new(predicate),
        (pool, target_partitions, worker_cancel),
        #[cfg(test)]
        &run_counters,
    )
    .await?
    else {
        return Ok(None);
    };
    tracing::debug!(
        slices_total = outcome.slices_total,
        selected_parts = outcome.selected_len,
        tallied_parts = outcome.tallied_parts,
        entries_ranked = outcome.entries_ranked,
        emitted_rows = outcome.emitted_rows,
        col = %spec.leading_col_name,
        "whole_dict_heads admitted"
    );
    run_metrics
        .substrate
        .scans_built
        .add(outcome.slices_total.saturating_add(outcome.tallied_parts));
    run_metrics
        .substrate
        .segments_scanned
        .add(outcome.slices_total.saturating_add(outcome.tallied_parts));
    run_metrics
        .input_rows
        .add(opened_rows.max(outcome.emitted_rows));
    run_metrics.record_v2_settled(outcome.emitted_rows);
    #[cfg(test)]
    record_whole_dict_work(
        &spec.head_work,
        &run_counters,
        (
            outcome.slices_total,
            outcome.entries_ranked,
            outcome.selected_len,
            outcome.tallied_parts,
            outcome.emitted_rows,
        ),
    );
    Ok(Some(outcome.retained))
}

/// Test-only `(values_decoded, ranking_workers_used, max_slice_ranked)`
/// recorded by the most recent [`record_whole_dict_work`] invocation.
#[cfg(test)]
static LAST_RANK_TEST_STATS: std::sync::Mutex<(usize, usize, usize)> =
    std::sync::Mutex::new((0, 0, 0));

/// Returns `(values_decoded, ranking_workers_used, max_slice_ranked)` from the
/// most recent admitted [`try_execute_whole_dict_heads`] run in this process.
///
/// # Panics
///
/// Panics if the test-only stats mutex is poisoned.
#[cfg(test)]
pub(super) fn last_rank_test_stats() -> (usize, usize, usize) {
    *LAST_RANK_TEST_STATS
        .lock()
        .expect("last rank test stats lock")
}

/// Publishes the complete execution-local whole-dictionary snapshot atomically
/// into `head_work` after completion.
///
/// # Panics
///
/// Panics if the test-only stats mutex is poisoned.
#[cfg(test)]
fn record_whole_dict_work(
    head_work: &DictHeadWork,
    counters: &WholeDictRunCounters,
    (slices_total, entries_ranked, selected_len, tallied_parts, emitted_rows): (
        usize,
        usize,
        usize,
        usize,
        usize,
    ),
) {
    *LAST_RANK_TEST_STATS
        .lock()
        .expect("last rank test stats lock") = (
        counters.values_decoded.load(AtomicOrdering::Relaxed),
        counters.ranking_workers_used.load(AtomicOrdering::Relaxed),
        counters.max_slice_ranked.load(AtomicOrdering::Relaxed),
    );
    head_work.publish_whole_snapshot(WholeDictWorkSnapshot {
        admitted: true,
        slices_total,
        entries_ranked,
        ranking_code_visits: counters.ranking_code_visits.load(AtomicOrdering::Relaxed),
        selected_parts: selected_len,
        tallied_parts,
        tally_code_visits: counters.tally_code_visits.load(AtomicOrdering::Relaxed),
        unselected_part_visits: counters
            .unselected_part_visits
            .load(AtomicOrdering::Relaxed),
        duplicate_part_claims: counters.duplicate_part_claims.load(AtomicOrdering::Relaxed),
        emitted_rows,
    });
}

#[cfg(test)]
/// Fixed two-child `LayoutChildren` adapter for test-built `DictLayout` files.
#[derive(Clone)]
pub(super) struct TwoLayoutChildren(pub(super) [vortex::layout::LayoutRef; 2]);

#[cfg(test)]
impl vortex::layout::LayoutChildren for TwoLayoutChildren {
    fn to_arc(&self) -> Arc<dyn vortex::layout::LayoutChildren> {
        Arc::new(self.clone())
    }
    fn child(
        &self,
        idx: usize,
        _dtype: &vortex::dtype::DType,
    ) -> vortex::error::VortexResult<vortex::layout::LayoutRef> {
        Ok(self.0[idx].clone())
    }
    fn child_row_count(&self, idx: usize) -> u64 {
        self.0[idx].row_count()
    }
    fn nchildren(&self) -> usize {
        2
    }
}

#[cfg(test)]
/// Test `LayoutStrategy` writing an explicit `DictLayout`.
pub(super) struct ExplicitDictStrategy {
    pub(super) values: Vec<String>,
    pub(super) codes: Option<Vec<u32>>,
    pub(super) constant: Option<(u32, usize)>,
    pub(super) all_values_referenced: bool,
}

#[cfg(test)]
#[async_trait::async_trait]
impl vortex::layout::LayoutStrategy for ExplicitDictStrategy {
    /// Writes explicit dict values/codes layouts with configured metadata.
    ///
    /// # Errors
    /// Returns Vortex errors if layout writing or deserialization fails.
    ///
    /// # Panics
    /// Panics if both `codes` and `constant` are `None` or lengths overflow.
    async fn write_stream(
        &self,
        ctx: vortex::layout::LayoutWriterContext,
        sink: vortex::layout::segments::SegmentSinkRef,
        mut stream: vortex::layout::sequence::SendableSequentialStream,
        mut eof: vortex::layout::sequence::SequencePointer,
        session: &vortex::session::VortexSession,
    ) -> vortex::error::VortexResult<vortex::layout::LayoutRef> {
        use futures_util::StreamExt as _;
        use vortex::array::{
            DeserializeMetadata as _, IntoArray as _, ProstMetadata,
            arrays::{ConstantArray, PrimitiveArray, VarBinViewArray},
            validity::Validity,
        };
        use vortex::dtype::{DType, Nullability::NonNullable, PType};
        use vortex::layout::{
            LayoutDeserializeArgs, LayoutParts, VTable as _,
            layouts::{
                dict::{Dict, DictLayoutMetadata},
                flat::writer::FlatLayoutStrategy,
            },
            sequence::SequentialStreamAdapter,
        };
        let dtype = stream.dtype().clone();
        while stream.next().await.is_some() {}
        let flat = FlatLayoutStrategy::default();
        let va =
            VarBinViewArray::from_iter_str(self.values.iter().map(String::as_str)).into_array();
        let mut ve = eof.split_off();
        let vs = ve.advance();
        let vstr = Box::pin(SequentialStreamAdapter::new(
            DType::Utf8(NonNullable),
            futures_util::stream::once(async move { Ok((vs, va)) }),
        ));
        let vl = flat
            .write_stream(ctx.clone(), Arc::clone(&sink), vstr, ve, session)
            .await?;
        let (ca, rc) = match (&self.codes, self.constant) {
            (Some(c), _) => (
                PrimitiveArray::new(
                    vortex::buffer::Buffer::from(c.clone()),
                    Validity::NonNullable,
                )
                .into_array(),
                u64::try_from(c.len()).expect("rc"),
            ),
            (None, Some((k, n))) => (
                ConstantArray::new(k, n).into_array(),
                u64::try_from(n).expect("rc"),
            ),
            _ => panic!("codes or constant"),
        };
        let cs = eof.advance();
        let cstr = Box::pin(SequentialStreamAdapter::new(
            DType::Primitive(PType::U32, NonNullable),
            futures_util::stream::once(async move { Ok((cs, ca)) }),
        ));
        let cl = flat.write_stream(ctx, sink, cstr, eof, session).await?;
        let kids: Arc<dyn vortex::layout::LayoutChildren> = Arc::new(TwoLayoutChildren([vl, cl]));
        let rctx = vortex::session::registry::ReadContext::new(Vec::new());
        let mb = [
            0x08_u8,
            PType::U32 as u8,
            0x10,
            0x00,
            0x18,
            u8::from(self.all_values_referenced),
        ];
        let meta = ProstMetadata::<DictLayoutMetadata>::deserialize(&mb)?;
        let args = LayoutDeserializeArgs {
            session,
            array_read_ctx: &rctx,
            dtype: &dtype,
            row_count: rc,
            segment_ids: Vec::new(),
            children: kids.as_ref(),
        };
        let data = Dict.deserialize(&args, &meta)?;
        Ok(LayoutParts::new(Dict, dtype, rc, Vec::new(), kids, data).into_layout())
    }
}

#[cfg(test)]
/// Memory pool wrapper cancelling `token` on the first `whole_dict_emit` grow.
#[derive(Debug)]
pub(super) struct CancelOnEmitPool {
    pub(super) inner: Arc<dyn MemoryPool>,
    pub(super) token: CancellationToken,
    pub(super) fired: AtomicBool,
}

#[cfg(test)]
impl std::fmt::Display for CancelOnEmitPool {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("CancelOnEmitPool")
    }
}

#[cfg(test)]
impl MemoryPool for CancelOnEmitPool {
    fn name(&self) -> &'static str {
        "CancelOnEmitPool"
    }
    fn grow(&self, r: &datafusion::execution::memory_pool::MemoryReservation, n: usize) {
        if r.consumer().name() == "VortexTopKScanExec[whole_dict_emit]"
            && !self.fired.swap(true, AtomicOrdering::AcqRel)
        {
            self.token.cancel();
        }
        self.inner.grow(r, n);
    }
    fn shrink(&self, r: &datafusion::execution::memory_pool::MemoryReservation, n: usize) {
        self.inner.shrink(r, n);
    }
    fn try_grow(
        &self,
        r: &datafusion::execution::memory_pool::MemoryReservation,
        n: usize,
    ) -> DataFusionResult<()> {
        if r.consumer().name() == "VortexTopKScanExec[whole_dict_emit]"
            && !self.fired.swap(true, AtomicOrdering::AcqRel)
        {
            self.token.cancel();
        }
        self.inner.try_grow(r, n)
    }
    fn reserved(&self) -> usize {
        self.inner.reserved()
    }
}
