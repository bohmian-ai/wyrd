//! Zone-ordered completion for unordered grouped `LIMIT K`.
//!
//! An unordered `GROUP BY ... LIMIT K` may return any `K` groups, so the
//! walk returns the `K` groups that are smallest under [`cmp_group_keys`],
//! whose leading position is the primary column: the first group column,
//! which must be an integer or temporal column proven free of SQL `NULL`s
//! either by a non-nullable schema field or by exact zero-null scan/file
//! statistics. Granules are claimed in ascending order of their exact zone
//! minimum on that column. Each worker keeps every group whose primary value
//! is among the `K` smallest distinct primary values it has seen, ties
//! included, and once it holds `K` distinct primary values publishes the
//! largest as its bound; the shared bound is the smallest value published.
//! A granule whose zone minimum exceeds the bound cannot hold a row of any
//! returned group and is never opened, and once an ordered granule is
//! skipped every later one is too.
//!
//! Every returned group is no larger than the bound any worker applied, so no
//! worker rejected, evicted, or skipped any of its rows: overlapping granules
//! whose minimum is within the bound still contribute every qualifying row.

use std::cmp::Ordering;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, PoisonError};

use arrow::array::{Array, RecordBatch};
use arrow::compute::SortOptions;
use arrow::datatypes::{DataType, Field};
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileGroup;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::object_store::ObjectStore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;

use super::super::super::memory::abort_and_drain_join_set;
use super::super::super::top_k_scan::{
    SortVal, TopKMorsel, ZonedMorselExpander, coalesce_full_file_ranges,
    coalesce_full_file_ranges_peak_bytes, granule_best_possible_value,
    partitioned_file_owned_bytes,
};
use super::super::super::unordered_limit::record_unordered_limit_locked_groups;
#[cfg(test)]
use super::super::PhaseBStats;
use super::super::workers::{
    file_column_name, next_stream_item_cancellable, open_morsel_range_cancellable,
};
use super::super::{
    CANCEL_POLL_ROW_MASK, CompositeKeyVal, FusedReservation, FusedUnorderedLimitSpec,
    UnorderedLimitSubstrateMetrics, admit_and_decode_scan_batch, arrow_varlen_byte_len,
    check_cancelled, composite_key_owned_bytes, extract_composite_key_val, file_scanned_bytes,
    read_arrow_bytes, read_arrow_i64, read_arrow_u64, resolve_arrow_dict_entry,
    select_primary_fixed_col,
};
use super::{LimitWork, UnorderedLimitRunEnv, ZoneWalkOut, finish_counts};
use crate::fused::top_k_scan::elapsed_ns;

/// Zone order of the primary column: ascending with `NULL` last.
const ZONE_ORDER: SortOptions = SortOptions {
    descending: false,
    nulls_first: false,
};

/// Memory consumer charged for the walk's plan: morsels, the comparison
/// order, and planning transients.
const ZONE_SCHEDULE_CONSUMER: &str = "FusedUnorderedLimitExec[zone_schedule]";

/// Merged group entries between cancellation polls while joining workers.
const MERGE_CANCEL_STRIDE: usize = 1_024;

/// One held group: its owned composite key and exact row count.
type GroupEntry = (Vec<CompositeKeyVal>, i64);

/// Ranks key variants so values of different variants, which one column
/// never produces, still order totally; `NULL` ranks last.
fn variant_rank(value: &CompositeKeyVal) -> u8 {
    match value {
        CompositeKeyVal::Bool(_) => 0,
        CompositeKeyVal::Int64(_) => 1,
        CompositeKeyVal::UInt64(_) => 2,
        CompositeKeyVal::Str(_) => 3,
        CompositeKeyVal::Bytes(_) => 4,
        CompositeKeyVal::Null => 5,
    }
}

/// Orders one group-key value: non-null values ascending, `NULL` last.
fn cmp_key_val(a: &CompositeKeyVal, b: &CompositeKeyVal) -> Ordering {
    match (a, b) {
        (CompositeKeyVal::Bool(x), CompositeKeyVal::Bool(y)) => x.cmp(y),
        (CompositeKeyVal::Int64(x), CompositeKeyVal::Int64(y)) => x.cmp(y),
        (CompositeKeyVal::UInt64(x), CompositeKeyVal::UInt64(y)) => x.cmp(y),
        (CompositeKeyVal::Str(x), CompositeKeyVal::Str(y)) => x.cmp(y),
        (CompositeKeyVal::Bytes(x), CompositeKeyVal::Bytes(y)) => x.cmp(y),
        _ => variant_rank(a).cmp(&variant_rank(b)),
    }
}

/// Orders composite group keys position by position in `order`, whose first
/// entry is the primary column, so ties on the primary value break on the
/// remaining group columns deterministically in every worker.
fn cmp_group_keys(a: &[CompositeKeyVal], b: &[CompositeKeyVal], order: &[usize]) -> Ordering {
    order
        .iter()
        .map(|&pos| cmp_key_val(&a[pos], &b[pos]))
        .find(|ord| ord.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// Orders row `row` of `array` against the held value `held` exactly as
/// [`cmp_key_val`] orders the value [`extract_composite_key_val`] would
/// produce for that row, borrowing the row instead of allocating it.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `array` cannot hold `held`'s
/// variant or a dictionary index is invalid.
fn cmp_row_val(
    array: &dyn Array,
    row: usize,
    held: &CompositeKeyVal,
) -> DataFusionResult<Ordering> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        return match resolve_arrow_dict_entry(array, row)? {
            (values, Some(idx)) => cmp_row_val(values, idx, held),
            (_, None) => Ok(cmp_key_val(&CompositeKeyVal::Null, held)),
        };
    }
    if array.is_null(row) {
        return Ok(cmp_key_val(&CompositeKeyVal::Null, held));
    }
    let dt = array.data_type();
    match held {
        CompositeKeyVal::Null => Ok(Ordering::Less),
        CompositeKeyVal::Int64(v) => Ok(read_arrow_i64(array, dt, row)?.cmp(v)),
        CompositeKeyVal::UInt64(v) => Ok(read_arrow_u64(array, dt, row)?.cmp(v)),
        CompositeKeyVal::Str(v) => borrowed_bytes(array, row).map(|b| b.cmp(v.as_bytes())),
        CompositeKeyVal::Bytes(v) => borrowed_bytes(array, row).map(|b| b.cmp(v.as_slice())),
        CompositeKeyVal::Bool(_) => Ok(cmp_key_val(&extract_composite_key_val(array, row)?, held)),
    }
}

/// Borrows the bytes of non-null string or binary row `row` of `array`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `array` is not string or binary.
fn borrowed_bytes(array: &dyn Array, row: usize) -> DataFusionResult<&[u8]> {
    read_arrow_bytes(array, row).ok_or_else(|| {
        DataFusionError::Execution(format!(
            "zone walk expected a string or binary group column, found {}",
            array.data_type()
        ))
    })
}

/// Converts a primary-column key value to the [`SortVal`] that zone
/// statistics compare against.
fn primary_sort_val(value: &CompositeKeyVal) -> SortVal {
    match value {
        CompositeKeyVal::Int64(v) => SortVal::I64(*v),
        CompositeKeyVal::UInt64(v) => SortVal::U64(*v),
        _ => SortVal::Null,
    }
}

/// Reads the primary value of `row` from the decoded integer or temporal
/// `array` of type `dt`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `array` does not match `dt`.
fn row_primary(array: &dyn Array, dt: &DataType, row: usize) -> DataFusionResult<SortVal> {
    if array.is_null(row) {
        return Ok(SortVal::Null);
    }
    match dt {
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            read_arrow_u64(array, dt, row).map(SortVal::U64)
        }
        _ => read_arrow_i64(array, dt, row).map(SortVal::I64),
    }
}

/// Every group one worker has seen whose primary value is among the `limit`
/// smallest distinct primary values it has seen, sorted by
/// [`cmp_group_keys`], each with the exact count of every row the worker
/// scanned for it. Groups tying on the largest held primary value are all
/// kept.
///
/// A group enters only on its first row in this worker and leaves only when
/// `limit` smaller distinct primary values are held; it is then larger than
/// the worker's bound and never re-enters, so a held count is never partial.
struct SmallestGroups {
    /// Distinct primary values that establish the bound (`LIMIT K`).
    limit: usize,
    /// Position of the primary column in every key.
    primary_pos: usize,
    /// Held groups in ascending key order.
    entries: Vec<GroupEntry>,
    /// Distinct primary values among `entries`.
    primaries: usize,
    /// Owned heap bytes of the held keys.
    key_bytes: usize,
}

impl SmallestGroups {
    /// Admits capacity for `limit + 1` entries against `res`, then allocates
    /// it; tied groups beyond it are admitted by [`Self::reserve_one`].
    ///
    /// # Errors
    ///
    /// Returns pool refusal before allocating.
    fn try_new(
        limit: usize,
        primary_pos: usize,
        res: &mut FusedReservation,
    ) -> DataFusionResult<Self> {
        let capacity = limit.saturating_add(1);
        res.sync(capacity.saturating_mul(size_of::<GroupEntry>()))?;
        Ok(Self {
            limit,
            primary_pos,
            entries: Vec::with_capacity(capacity),
            primaries: 0,
            key_bytes: 0,
        })
    }

    /// Admits room for one more entry against `res` before it is inserted.
    ///
    /// # Errors
    ///
    /// Returns pool refusal, leaving the entries untouched.
    fn reserve_one(&mut self, res: &mut FusedReservation) -> DataFusionResult<()> {
        res.reserve_list(&mut self.entries, 1)
    }

    /// Bytes retained by the entry table and its owned keys.
    fn retained_bytes(&self) -> usize {
        self.entries
            .capacity()
            .saturating_mul(size_of::<GroupEntry>())
            .saturating_add(self.key_bytes)
    }

    /// Largest held primary value once `limit` distinct ones are held.
    fn bound(&self) -> Option<SortVal> {
        (self.primaries >= self.limit)
            .then(|| {
                self.entries
                    .last()
                    .map(|(key, _)| primary_sort_val(&key[self.primary_pos]))
            })
            .flatten()
    }

    /// Locates row `row` of `rb` among the held groups without allocating:
    /// `Ok(slot)` when its group is held, otherwise `Err(slot)` with the slot
    /// a new group would take. `cols` maps group positions to scan columns.
    ///
    /// # Errors
    ///
    /// Propagates [`cmp_row_val`] failures.
    fn locate(
        &self,
        rb: &RecordBatch,
        cols: &[(usize, DataType)],
        row: usize,
        order: &[usize],
    ) -> DataFusionResult<Result<usize, usize>> {
        let mut failure = None;
        let found = self.entries.binary_search_by(|(held, _)| {
            for &pos in order {
                match cmp_row_val(rb.column(cols[pos].0).as_ref(), row, &held[pos]) {
                    Ok(Ordering::Equal) => {}
                    Ok(row_vs_held) => return row_vs_held.reverse(),
                    Err(err) => {
                        failure.get_or_insert(err);
                        return Ordering::Equal;
                    }
                }
            }
            Ordering::Equal
        });
        failure.map_or(Ok(found), Err)
    }

    /// Adds one row to the held group at `slot`.
    fn bump(&mut self, slot: usize) {
        self.entries[slot].1 = self.entries[slot].1.saturating_add(1);
    }

    /// Inserts the new group `key` at `slot` (from [`Self::locate`]) with one
    /// row. When its primary value makes `limit + 1` distinct ones, every
    /// group holding the largest primary value is evicted.
    fn admit(&mut self, slot: usize, key: Vec<CompositeKeyVal>) {
        let p = self.primary_pos;
        let ties = |entry: Option<&GroupEntry>| {
            entry.is_some_and(|(held, _)| cmp_key_val(&held[p], &key[p]).is_eq())
        };
        let before = slot.checked_sub(1).and_then(|i| self.entries.get(i));
        let new_primary = !ties(before) && !ties(self.entries.get(slot));
        self.key_bytes = self
            .key_bytes
            .saturating_add(composite_key_owned_bytes(&key, key.capacity()));
        self.entries.insert(slot, (key, 1));
        self.primaries += usize::from(new_primary);
        if self.primaries <= self.limit {
            return;
        }
        let cut = self.entries.last().map_or(0, |(last, _)| {
            self.entries
                .partition_point(|(held, _)| cmp_key_val(&held[p], &last[p]).is_lt())
        });
        for (evicted, _) in self.entries.drain(cut..) {
            self.key_bytes = self
                .key_bytes
                .saturating_sub(composite_key_owned_bytes(&evicted, evicted.capacity()));
        }
        self.primaries -= 1;
    }
}

/// Immutable walk plan and the shared monotone bound owned by every worker.
struct ZoneWalkShared {
    /// Operator specification.
    spec: Arc<FusedUnorderedLimitSpec>,
    /// Morsels in ascending zone-minimum order after any unprunable ones.
    morsels: Vec<TopKMorsel>,
    /// Charge for `morsels`, released when the last worker drops this plan.
    _sched_res: FusedReservation,
    /// Next morsel index to claim.
    cursor: AtomicUsize,
    /// Set once an ordered morsel is beyond the bound, ending all claims.
    stopped: AtomicBool,
    /// Smallest primary bound any worker published.
    bound: Mutex<Option<SortVal>>,
    /// Group positions in comparison order, primary first.
    order: Vec<usize>,
    /// Raw scan column and type of the primary group column.
    primary: (usize, DataType),
    /// Object store backing the selected Vortex files.
    object_store: Arc<dyn ObjectStore>,
    /// Query memory pool governing worker reservations.
    pool: Arc<dyn MemoryPool>,
    /// Substrate diagnostic metric handles.
    substrate: UnorderedLimitSubstrateMetrics,
    /// Whether work diagnostics are enabled for this execution.
    diag_enabled: bool,
    /// Worker cancellation token.
    cancel: CancellationToken,
    /// Test-only count of granules in opened morsels.
    #[cfg(test)]
    granules_scanned: AtomicUsize,
}

impl ZoneWalkShared {
    /// Returns the current shared primary bound.
    fn bound(&self) -> Option<SortVal> {
        self.bound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Lowers the shared bound to `candidate` when smaller and returns the
    /// resulting bound.
    fn tighten(&self, candidate: SortVal) -> SortVal {
        let mut bound = self.bound.lock().unwrap_or_else(PoisonError::into_inner);
        match bound.as_ref() {
            Some(current) if candidate.cmp_with(current, ZONE_ORDER) != Ordering::Less => {
                current.clone()
            }
            _ => {
                *bound = Some(candidate.clone());
                candidate
            }
        }
    }

    /// Claims the next morsel whose exact zone minimum is within the bound,
    /// skipping the others, and stops all claims at the first ordered morsel
    /// beyond it.
    fn claim(&self) -> Option<&TopKMorsel> {
        while !self.stopped.load(AtomicOrdering::Acquire) {
            let morsel = self
                .morsels
                .get(self.cursor.fetch_add(1, AtomicOrdering::Relaxed))?;
            let beyond = morsel.granule_stats.as_ref().is_some_and(|stats| {
                let best = granule_best_possible_value(stats, &self.primary.1, ZONE_ORDER);
                matches!((best, self.bound()), (Some(best), Some(bound))
                    if best.cmp_with(&bound, ZONE_ORDER) == Ordering::Greater)
            });
            if !beyond {
                #[cfg(test)]
                self.granules_scanned
                    .fetch_add(morsel.granule_count, AtomicOrdering::Relaxed);
                return Some(morsel);
            }
            if morsel.ordered_prunable {
                self.stopped.store(true, AtomicOrdering::Release);
            }
        }
        None
    }
}

/// Folds one decoded batch into `groups`, rejecting rows whose primary value
/// exceeds `bound` (ties are kept) before reading any other column, counting rows of held
/// groups by borrowed comparison, and allocating an owned key only when a new
/// group is admitted, which also publishes the worker's bound.
///
/// # Errors
///
/// Propagates cancellation, key extraction, and pool refusal of a key's bytes.
fn consume_zone_batch(
    rb: &RecordBatch,
    batch_bytes: usize,
    shared: &ZoneWalkShared,
    groups: &mut SmallestGroups,
    bound: &mut Option<SortVal>,
    res: &mut FusedReservation,
) -> DataFusionResult<()> {
    let (primary_col, primary_dt) = &shared.primary;
    let primary = rb.column(*primary_col).as_ref();
    let cols = &shared.spec.group_scan_cols;
    let fixed_key_bytes = cols.len().saturating_mul(size_of::<CompositeKeyVal>());
    for row in 0..rb.num_rows() {
        if (row & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(Some(&shared.cancel))?;
        }
        let value = row_primary(primary, primary_dt, row)?;
        if bound
            .as_ref()
            .is_some_and(|b| value.cmp_with(b, ZONE_ORDER) == Ordering::Greater)
        {
            continue;
        }
        let slot = match groups.locate(rb, cols, row, &shared.order)? {
            Ok(held) => {
                groups.bump(held);
                continue;
            }
            Err(slot) => slot,
        };
        groups.reserve_one(res)?;
        let varlen: usize = cols
            .iter()
            .map(|&(col, _)| arrow_varlen_byte_len(rb.column(col).as_ref(), row))
            .sum();
        res.sync(
            groups
                .retained_bytes()
                .saturating_add(batch_bytes)
                .saturating_add(fixed_key_bytes)
                .saturating_add(varlen),
        )?;
        let mut key = Vec::with_capacity(cols.len());
        for &(col, _) in cols {
            key.push(extract_composite_key_val(rb.column(col).as_ref(), row)?);
        }
        groups.admit(slot, key);
        if let Some(local) = groups.bound() {
            *bound = Some(shared.tighten(local));
        }
    }
    Ok(())
}

/// Runs one zone-walk worker over claimed morsels until the walk ends,
/// starting from its admitted `groups` table charged to `res`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, scan/decode failure, or pool
/// refusal.
async fn run_zone_walk_worker(
    worker_idx: usize,
    shared: Arc<ZoneWalkShared>,
    (mut groups, mut res): (SmallestGroups, FusedReservation),
) -> DataFusionResult<(SmallestGroups, FusedReservation, Option<LimitWork>)> {
    let spec = &shared.spec;
    let cancel = Some(&shared.cancel);
    let (_pco_res, session) = crate::vortex_scan::worker_session::create_worker_execution_session(
        spec.vortex_source.vortex_session(),
        &shared.pool,
        &format!("FusedUnorderedLimitExec[zone_pco:{worker_idx}]"),
    );
    let mut ctx = session.create_execution_ctx();
    drop(session);
    let mut opener = crate::vortex_scan::LiveScanRangeOpener::new();
    let (mut files, mut scans, mut segments, mut bytes) = (0_usize, 0_usize, 0_usize, 0_usize);
    let mut work = shared.diag_enabled.then(LimitWork::default);
    while let Some(morsel) = shared.claim() {
        check_cancelled(cancel)?;
        scans = scans.saturating_add(1);
        bytes = bytes.saturating_add(file_scanned_bytes(&morsel.file));
        let o0 = work.as_ref().map(|_| std::time::Instant::now());
        let (mut stream, rebound) = open_morsel_range_cancellable(
            &mut opener,
            &spec.vortex_source,
            &shared.object_store,
            &spec.file_scan_config,
            (morsel.group_idx, &morsel.file),
            cancel,
        )
        .await?;
        if let (Some(t), Some(w)) = (o0, work.as_mut()) {
            w.scans = w.scans.saturating_add(1);
            w.open_ns = w.open_ns.saturating_add(elapsed_ns(t));
        }
        files = files.saturating_add(usize::from(!rebound));
        let mut empty_flag = work.as_ref().map(|_| true);
        while let Some(item) = next_stream_item_cancellable(&mut stream, cancel).await? {
            segments = segments.saturating_add(1);
            if empty_flag.is_some() {
                empty_flag = Some(false);
            }
            let base = groups.retained_bytes();
            let d0 = work.as_ref().map(|_| std::time::Instant::now());
            let Some((rb, batch_bytes)) =
                admit_and_decode_scan_batch(item?, &spec.raw_schema, &mut ctx, &mut res, base)?
            else {
                continue;
            };
            let c0 = d0.map(|t| {
                if let Some(w) = work.as_mut() {
                    w.decode_ns = w.decode_ns.saturating_add(elapsed_ns(t));
                }
                std::time::Instant::now()
            });
            let rows = c0.map_or(0, |_| rb.num_rows());
            let mut bound = shared.bound();
            consume_zone_batch(&rb, batch_bytes, &shared, &mut groups, &mut bound, &mut res)?;
            if let (Some(t), Some(w)) = (c0, work.as_mut()) {
                w.decoded_rows = w
                    .decoded_rows
                    .saturating_add(u64::try_from(rows).unwrap_or(u64::MAX));
                w.consume_ns = w.consume_ns.saturating_add(elapsed_ns(t));
            }
            drop(rb);
            res.sync(groups.retained_bytes())?;
        }
        if let (Some(true), Some(w)) = (empty_flag, work.as_mut()) {
            w.empty_scans = w.empty_scans.saturating_add(1);
        }
    }
    opener.release();
    shared.substrate.files_opened.add(files);
    shared.substrate.scans_built.add(scans);
    shared.substrate.segments_scanned.add(segments);
    shared.substrate.bytes_read.add(bytes);
    Ok((groups, res, work))
}

/// Returns `true` when the leading group column `field` at `primary_col` is
/// proven free of SQL `NULL`s across every covered file.
///
/// Short-circuits in O(1) when the field schema is `NOT NULL`; otherwise
/// delegates to [`crate::fused::planner::leaf::scan_col_has_exact_zero_nulls`]
/// over projected scan-level or per-file `Precision::Exact(0)` null statistics
/// with zero additional I/O and no dependency on warmed file-handle caches.
///
/// Refuses empty file groups, unaligned projections, and unknown, partial,
/// inexact, or nonzero null counts.
fn leading_col_is_proven_non_null(
    spec: &FusedUnorderedLimitSpec,
    field: &Field,
    primary_col: usize,
) -> bool {
    if !field.is_nullable() {
        return true;
    }
    let fsc = &spec.file_scan_config;
    if fsc.file_groups.iter().all(|group| group.files().is_empty()) {
        return false;
    }
    let projected_stats = match fsc.file_source().projection() {
        None => Some(fsc.statistics()),
        Some(projection) => {
            let raw_stats = fsc.statistics();
            let table_len = fsc
                .file_source()
                .table_schema()
                .table_schema()
                .fields()
                .len();
            (raw_stats.column_statistics.len() == table_len)
                .then(|| {
                    projection
                        .project_statistics(raw_stats, &spec.raw_schema)
                        .ok()
                })
                .flatten()
        }
    };
    crate::fused::planner::leaf::scan_col_has_exact_zero_nulls(
        fsc,
        &spec.raw_schema,
        projected_stats.as_ref(),
        primary_col,
    )
}

/// Returns `true` when zone statistics read by `field`'s name describe the
/// column the scan reads in every file: always without an Iceberg field id,
/// otherwise only when every file is resident and stores the field under
/// that same name.
fn leading_name_is_stable(env: &UnorderedLimitRunEnv<'_>, field: &Field) -> bool {
    if !field
        .metadata()
        .contains_key(crate::tables::fields::PARQUET_FIELD_ID)
    {
        return true;
    }
    let session = env.spec.vortex_source.vortex_session();
    env.spec
        .file_scan_config
        .file_groups
        .iter()
        .flat_map(FileGroup::files)
        .all(|file| {
            crate::vortex_scan::lookup_cached_opened_vortex_file(session, &env.object_store, file)
                .is_some_and(|cached| {
                    file_column_name(field, cached.storage_schema()) == Some(field.name().as_str())
                })
        })
}

/// Plans zone-ordered morsels over the primary column `field` of type `dt`,
/// one per granule with an exact zone minimum, charging them to `sched_res`
/// on top of the `live` caller bytes it already holds. Every table is
/// admitted before it is allocated. Returns `None` when the pool refuses the
/// plan or no morsel carries an exact zone minimum; the caller then drops
/// `sched_res`, releasing every charge.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, or pool refusal of
/// the final plan charge.
async fn plan_zone_morsels(
    env: &UnorderedLimitRunEnv<'_>,
    (field, dt): (&Field, &DataType),
    live: usize,
    sched_res: &mut FusedReservation,
) -> DataFusionResult<Option<Vec<TopKMorsel>>> {
    let file_groups = &env.spec.file_scan_config.file_groups;
    let peak = live.saturating_add(coalesce_full_file_ranges_peak_bytes(file_groups));
    if sched_res.sync_exact(peak).is_err() {
        return Ok(None);
    }
    let coalesced = coalesce_full_file_ranges(file_groups);
    let raw_bytes = coalesced
        .iter()
        .map(|(_, file)| size_of::<TopKMorsel>().saturating_add(partitioned_file_owned_bytes(file)))
        .fold(live, usize::saturating_add);
    let coalesced_bytes = coalesced
        .capacity()
        .saturating_mul(size_of::<(usize, PartitionedFile)>());
    if sched_res
        .sync_exact(raw_bytes.saturating_add(coalesced_bytes))
        .is_err()
    {
        return Ok(None);
    }
    let mut raw = Vec::with_capacity(coalesced.len());
    for (idx, (group_idx, file)) in coalesced.into_iter().enumerate() {
        let Ok(file_idx) = u32::try_from(idx) else {
            return Ok(None);
        };
        raw.push(TopKMorsel {
            group_idx,
            file,
            file_idx,
            granule_stats: None,
            ordered_prunable: false,
            granule_count: 1,
        });
    }
    let expanded = ZonedMorselExpander {
        session: env.spec.vortex_source.vortex_session(),
        object_store: &env.object_store,
        leading_field_id: None,
        leading_col_name: field.name(),
        primary_dt: dt,
        primary_opts: ZONE_ORDER,
        heap_limit: env.spec.limit,
        has_predicate: true,
        caller_live_bytes: raw_bytes,
        sched_res: &mut *sched_res,
        opened_files: None,
        cancel: &env.worker_cancel,
        granule_morsels: true,
    }
    .expand(&raw)
    .await?;
    drop(raw);
    match expanded {
        Some((morsels, owned, _)) if morsels.iter().any(|m| m.ordered_prunable) => {
            sched_res.sync_exact(
                morsels
                    .capacity()
                    .saturating_mul(size_of::<TopKMorsel>())
                    .saturating_add(owned)
                    .saturating_add(live),
            )?;
            Ok(Some(morsels))
        }
        _ => Ok(None),
    }
}

/// Sums the owned key bytes of `tail`, a run of discarded groups, polling
/// `cancel` every [`MERGE_CANCEL_STRIDE`] entries so an unbounded tail
/// stays cancellable.
///
/// # Errors
///
/// Returns cancellation.
fn discarded_key_bytes(
    tail: impl IntoIterator<Item = GroupEntry>,
    cancel: &CancellationToken,
) -> DataFusionResult<usize> {
    let mut bytes = 0_usize;
    for (seen, (key, _)) in tail.into_iter().enumerate() {
        if seen % MERGE_CANCEL_STRIDE == 0 {
            check_cancelled(Some(cancel))?;
        }
        bytes = bytes.saturating_add(composite_key_owned_bytes(&key, key.capacity()));
    }
    Ok(bytes)
}

/// Merges `run` into `merged`, both ascending by `order` (primary first)
/// with distinct keys, summing the counts of a group both hold and keeping
/// every group whose primary value is among the smallest `limit` distinct
/// ones, so a group tied on the `limit`-th primary value is still summed by
/// later merges; the caller applies the final `LIMIT`. `res` already charges
/// both inputs' key bytes. The merged table is admitted against `res` before
/// it is allocated, while both inputs stay charged; after, the replaced
/// table's charge and the bytes of every discarded key (a shared group's
/// second key and each group past the `limit`-th primary value) are
/// released, so `res` holds exactly the merged table and its retained keys.
/// Cancellation is polled every [`MERGE_CANCEL_STRIDE`] merged or discarded
/// entries.
///
/// # Errors
///
/// Returns pool refusal before allocating, or cancellation.
fn merge_sorted_groups(
    merged: &mut Vec<GroupEntry>,
    run: Vec<GroupEntry>,
    (order, limit): (&[usize], usize),
    res: &mut FusedReservation,
    cancel: &CancellationToken,
) -> DataFusionResult<()> {
    let mut out = Vec::new();
    res.reserve_list(&mut out, merged.len().saturating_add(run.len()))?;
    let replaced = merged.capacity().saturating_mul(size_of::<GroupEntry>());
    let p = order.first().copied().unwrap_or_default();
    let mut primaries = 0_usize;
    let mut discarded = 0_usize;
    let mut left = std::mem::take(merged).into_iter().peekable();
    let mut right = run.into_iter().peekable();
    loop {
        let (side, next) = match (left.peek(), right.peek()) {
            (Some(a), Some(b)) => match cmp_group_keys(&a.0, &b.0, order) {
                Ordering::Greater => (Ordering::Greater, b),
                side => (side, a),
            },
            (Some(a), None) => (Ordering::Less, a),
            (None, Some(b)) => (Ordering::Greater, b),
            (None, None) => break,
        };
        let new_primary = out
            .last()
            .is_none_or(|(held, _): &GroupEntry| cmp_key_val(&held[p], &next.0[p]).is_ne());
        if new_primary {
            if primaries == limit {
                break;
            }
            primaries += 1;
        }
        if out.len() % MERGE_CANCEL_STRIDE == 0 {
            check_cancelled(Some(cancel))?;
        }
        let entry = match side {
            Ordering::Less => left.next(),
            Ordering::Greater => right.next(),
            Ordering::Equal => left.next().zip(right.next()).map(|((key, a), (dup, b))| {
                discarded =
                    discarded.saturating_add(composite_key_owned_bytes(&dup, dup.capacity()));
                (key, a.saturating_add(b))
            }),
        };
        out.extend(entry);
    }
    let discarded = discarded.saturating_add(discarded_key_bytes(left.chain(right), cancel)?);
    *merged = out;
    res.shrink_up_to(replaced.saturating_add(discarded));
    Ok(())
}

/// Joins every worker, merges its held groups into one ascending,
/// distinct-key table charged to `out_res`, releasing each worker's charge
/// after its merge, then keeps the smallest `limit` groups and releases the
/// discarded keys' bytes.
///
/// # Errors
///
/// Cancels and drains sibling workers before propagating the first worker,
/// join, admission, or cancellation error.
async fn join_zone_workers(
    join_set: &mut JoinSet<DataFusionResult<(SmallestGroups, FusedReservation, Option<LimitWork>)>>,
    (order, limit): (&[usize], usize),
    out_res: &mut FusedReservation,
    cancel: &CancellationToken,
) -> DataFusionResult<(Vec<GroupEntry>, Option<LimitWork>)> {
    let mut merged: Vec<GroupEntry> = Vec::new();
    let mut total: Option<LimitWork> = None;
    let joined: DataFusionResult<()> = async {
        while let Some(joined) = join_set.join_next().await {
            let (groups, worker_res, work) = joined.map_err(|e| {
                DataFusionError::Execution(format!(
                    "FusedUnorderedLimitExec zone worker task failed: {e}"
                ))
            })??;
            if let Some(w) = work {
                total.get_or_insert_with(LimitWork::default).merge(w);
            }
            out_res.try_grow(groups.key_bytes)?;
            merge_sorted_groups(&mut merged, groups.entries, (order, limit), out_res, cancel)?;
            drop(worker_res);
        }
        let cut = limit.min(merged.len());
        out_res.shrink_up_to(discarded_key_bytes(merged.drain(cut..), cancel)?);
        Ok(())
    }
    .await;
    if let Err(err) = joined {
        cancel.cancel();
        abort_and_drain_join_set(join_set).await;
        return Err(err);
    }
    Ok((merged, total))
}

/// Runs the zone walk when the shape is eligible: an integer or temporal
/// leading (first) group column proven free of SQL `NULL`s (by schema
/// non-nullability or exact zero-null scan/file statistics) with a stable
/// file name, exact zone minima on it, and a pool
/// that admits every worker's `K + 1`-entry group table. Returns `None`
/// before scanning any row so the caller falls back to pilot discovery.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, worker failure, pool refusal
/// while scanning, or output construction failure.
pub(super) async fn run_zone_walk(
    env: &UnorderedLimitRunEnv<'_>,
) -> DataFusionResult<Option<ZoneWalkOut>> {
    let spec = &env.spec;
    let leading = spec.group_scan_cols.get(..1).unwrap_or_default();
    let Some(primary_pos) = select_primary_fixed_col(leading) else {
        return Ok(None);
    };
    let (primary_col, primary_dt) = spec.group_scan_cols[primary_pos].clone();
    let Some(field) = spec.raw_schema.fields().get(primary_col) else {
        return Ok(None);
    };
    if !leading_col_is_proven_non_null(spec, field, primary_col)
        || !leading_name_is_stable(env, field)
    {
        return Ok(None);
    }
    let mut sched_res = FusedReservation::new(ZONE_SCHEDULE_CONSUMER, &env.pool);
    let order_len = spec.group_scan_cols.len();
    let order_bytes = order_len.saturating_mul(size_of::<usize>());
    if sched_res.sync_exact(order_bytes).is_err() {
        return Ok(None);
    }
    let mut order = Vec::with_capacity(order_len);
    order.push(primary_pos);
    order.extend((0..order_len).filter(|&pos| pos != primary_pos));
    let Some(morsels) =
        plan_zone_morsels(env, (field, &primary_dt), order_bytes, &mut sched_res).await?
    else {
        return Ok(None);
    };
    let workers = env.target_partitions.min(morsels.len()).max(1);
    let mut tables = Vec::new();
    if sched_res.reserve_list(&mut tables, workers).is_err() {
        return Ok(None);
    }
    for _ in 0..workers {
        let mut res = FusedReservation::new("FusedUnorderedLimitExec[zone_worker]", &env.pool);
        let Ok(groups) = SmallestGroups::try_new(spec.limit, primary_pos, &mut res) else {
            return Ok(None);
        };
        tables.push((groups, res));
    }
    let shared = Arc::new(ZoneWalkShared {
        spec: Arc::clone(spec),
        morsels,
        _sched_res: sched_res,
        cursor: AtomicUsize::new(0),
        stopped: AtomicBool::new(false),
        bound: Mutex::new(None),
        order,
        primary: (primary_col, primary_dt),
        object_store: Arc::clone(&env.object_store),
        pool: Arc::clone(&env.pool),
        substrate: env.substrate.clone(),
        diag_enabled: env.diag_enabled,
        cancel: env.worker_cancel.clone(),
        #[cfg(test)]
        granules_scanned: AtomicUsize::new(0),
    });
    let mut join_set = JoinSet::new();
    for (worker_idx, table) in tables.into_iter().enumerate() {
        join_set.spawn(run_zone_walk_worker(worker_idx, Arc::clone(&shared), table));
    }
    let mut out_res = FusedReservation::new("FusedUnorderedLimitExec", &env.pool);
    let (merged, total_work) = join_zone_workers(
        &mut join_set,
        (&shared.order, spec.limit),
        &mut out_res,
        &env.worker_cancel,
    )
    .await?;
    #[cfg(test)]
    let stats = {
        let stats = Arc::new(PhaseBStats::default());
        stats.zone_granules_scanned.store(
            shared.granules_scanned.load(AtomicOrdering::Relaxed),
            AtomicOrdering::Relaxed,
        );
        Some(stats)
    };
    #[cfg(not(test))]
    let stats = ();
    drop(shared);
    let (batch, res) = finish_zone_output(env, merged, out_res)?;
    Ok(Some(((batch, res, stats), total_work)))
}

/// Converts merged zone-walk groups into the retained output batch, moving
/// ownership of `out_res` without allocating a replacement reservation.
///
/// # Errors
///
/// Returns [`DataFusionError`] on reservation or Arrow construction failure.
fn finish_zone_output(
    env: &UnorderedLimitRunEnv<'_>,
    merged: Vec<GroupEntry>,
    mut out_res: FusedReservation,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    if merged.is_empty() {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&env.spec.output_schema)),
            None,
        ));
    }
    record_unordered_limit_locked_groups(env.metrics, env.partition, merged.len());
    let key_bytes = merged
        .iter()
        .map(|(k, _)| composite_key_owned_bytes(k, k.capacity()))
        .fold(0_usize, usize::saturating_add);
    let held = merged.capacity().saturating_mul(size_of::<GroupEntry>());
    let split = merged
        .len()
        .saturating_mul(size_of::<Vec<CompositeKeyVal>>() + size_of::<i64>());
    out_res.sync_exact(held.saturating_add(split).saturating_add(key_bytes))?;
    let (keys, counts): (Vec<_>, Vec<_>) = merged.into_iter().unzip();
    let batch = finish_counts(&env.spec, keys, counts, key_bytes, &mut out_res)?;
    Ok((batch, Some(out_res)))
}

#[cfg(test)]
mod tests;
