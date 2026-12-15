//! Output-partition merge stage of the bounded source-run fold aggregation engine.
//!
//! For each runtime radix partition `p ∈ 0..partition_plan.num_partitions()`
//! (executed in parallel across output partitions):
//! - Folds read-only ingest [`FlushedPart`] and [`PartitionScatter`] source runs
//!   directly into one bounded L2-resident [`MergeTable`] via [`SubSplitFilter`]
//!   without allocating or scattering destination key slabs.
//! - On bounded group-capacity overflow, refines [`SubSplitFilter`] 8-way (`+3`
//!   hash bits per level) and rereads the same source runs per child slice.
//! - Polls query cancellation across source-run scans and recursive subdivisions,
//!   supports pushed-down `HAVING` and [`StreamingTopK`], and maintains exact
//!   [`TrackedReservation`] accounting.

#[cfg(test)]
mod radix;
mod table;

use std::sync::{Arc, Mutex};

use arrow::array::ArrayRef;
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;
use tokio_util::sync::CancellationToken;

/// Software prefetch lookahead distance for production merge hash probes.
const MERGE_PREFETCH_DIST: usize = 8;

/// Cooperative cancellation poll cadence in source-run fold loops.
const MERGE_CANCEL_CHUNK: usize = 4_096;

use self::table::MergeScratch;
pub(crate) use self::table::MergeTable;
use super::agg_state::{
    AccSlot, AccWordLayout, AggKind, AggregateOutputMode, InlineFastPlan, InlinePayloadSpec,
    ScatterSpec,
};
use super::german_str::{BYTE_HASHER_SEED, GermanStr, StrStore, table_hash};
use super::having::{HavingPredicate, matches_all_having};
use super::ingest::{SealedSpillRun, SpillPartitionItem};
use super::key_layout::{FixedPlusStrOutputSlot, GroupKey};
use super::memory::{IngestReservationPool, TrackedReservation};
use super::output::{build_output_batches, emit_admitted};
use super::partitions::{
    FixedPlusStrPartitions, FlushedPart, IngestOutput, IngestPartitions, PartitionInput,
    PartitionScatter, PartitionSlot, SubSplitFilter, record_direct_source_fold_pass,
};
use super::top_k::{BorrowedSortVal, StreamingTopK, TopKSpec};
use super::unordered_limit::emit_locked_results;
use crate::oracle::hash_partition::PartitionPlan;
use crate::oracle::memory::{MergePhaseGrant, RetainedBatches};

/// Cloneable failure state preserved across sibling merge workers when one
/// worker aborts or the query is cancelled before all output partitions start.
#[derive(Clone)]
enum MergeAbortError {
    /// Memory pool or phase grant limit exceeded.
    ResourcesExhausted(String),
    /// Execution failure or query cancellation.
    Execution(String),
    /// Any other [`DataFusionError`] variant preserved via shared reference.
    Shared(Arc<DataFusionError>),
}

impl MergeAbortError {
    /// Reconstructs a [`DataFusionError`] preserving the originating variant.
    fn to_df(&self) -> DataFusionError {
        match self {
            Self::ResourcesExhausted(msg) => DataFusionError::ResourcesExhausted(msg.clone()),
            Self::Execution(msg) => DataFusionError::Execution(msg.clone()),
            Self::Shared(err) => DataFusionError::Shared(Arc::clone(err)),
        }
    }
}

/// Lifecycle state of a [`MergeAdmission`] shared across output partitions.
enum MergeAdmissionState {
    /// Unstarted output owners still remain and hold the shared phase grant.
    Active {
        /// Output partitions yet to claim their worker grant handle.
        remaining: usize,
        /// Shared phase grant retained until the last owner starts or aborts.
        grant: Arc<MergePhaseGrant>,
    },
    /// A worker failed or the merge phase was cancelled before all siblings
    /// started; the unstarted phase grant reference has been retired.
    Aborted(MergeAbortError),
    /// All output owners legitimately claimed their grant handles.
    Drained,
}

/// One phase grant retained until its last worker starts. Active workers then
/// own its lifetime independently of the cached ingest result.
pub(super) struct MergeAdmission {
    /// Largest single-partition physical input across all leaves of the main lane.
    selector_rows: usize,
    /// Largest single-partition physical input for the composite empty-string lane.
    empty_selector_rows: usize,
    /// Contiguous `[start, end)` partition batches packed by actual partition
    /// byte weights within the available merge memory budget.
    batches: Vec<(u32, u32)>,
    /// Shared lifecycle state tracking unstarted owners, drain, or abort.
    state: Mutex<MergeAdmissionState>,
}

/// Computes peak per-partition scratch bytes, populated stripes, per-partition
/// byte weights, and `(selector_rows, empty_selector_rows)` across `data`.
fn compute_partition_lane_bytes(
    data: &mut IngestPartitions,
    populated: &mut [bool],
    part_bytes: &mut Vec<u64>,
    aggs: &[AggKind],
    top: Option<&TopKSpec>,
) -> (usize, usize, usize) {
    let mut selector_rows = 0usize;
    let mut empty_selector_rows = 0usize;
    let bytes = match data {
        IngestPartitions::Empty { .. } | IngestPartitions::Locked { .. } => 0,
        IngestPartitions::FixedU32 { parts, .. } => {
            lane_bytes(parts, populated, part_bytes, aggs, top, &mut selector_rows)
        }
        IngestPartitions::FixedU64 { parts, .. } => {
            lane_bytes(parts, populated, part_bytes, aggs, top, &mut selector_rows)
        }
        IngestPartitions::FixedU128 { parts, .. } => {
            lane_bytes(parts, populated, part_bytes, aggs, top, &mut selector_rows)
        }
        IngestPartitions::GermanStr { parts, .. } | IngestPartitions::RowBytes { parts, .. } => {
            lane_bytes(parts, populated, part_bytes, aggs, top, &mut selector_rows)
        }
        IngestPartitions::FixedPlusStr { lanes, .. } => match lanes {
            FixedPlusStrPartitions::U64 { main, empty_str } => {
                lane_bytes(main, populated, part_bytes, aggs, top, &mut selector_rows).max(
                    lane_bytes(
                        empty_str,
                        populated,
                        part_bytes,
                        aggs,
                        top,
                        &mut empty_selector_rows,
                    ),
                )
            }
            FixedPlusStrPartitions::U128 { main, empty_str } => {
                lane_bytes(main, populated, part_bytes, aggs, top, &mut selector_rows).max(
                    lane_bytes(
                        empty_str,
                        populated,
                        part_bytes,
                        aggs,
                        top,
                        &mut empty_selector_rows,
                    ),
                )
            }
        },
    };
    (bytes, selector_rows, empty_selector_rows)
}

impl MergeAdmission {
    /// Sizes one reusable table from the largest physical partition and packs
    /// populated partitions into contiguous `[start, end)` merge batches using
    /// actual per-partition byte weights and the available merge budget.
    ///
    /// # Errors
    ///
    /// Returns a resource error if admission fails.
    pub(super) fn acquire(
        data: &mut IngestPartitions,
        aggs: &[AggKind],
        top: Option<&TopKSpec>,
        pool: &Arc<dyn MemoryPool>,
        owners: usize,
    ) -> DataFusionResult<Self> {
        // All routed outputs must start or be released, but only populated
        // stripes compete for scratch. Both composite lanes share a stripe.
        let owners = owners.max(1);
        let mut populated = vec![false; owners];
        let mut part_bytes: Vec<u64> = Vec::new();
        let (bytes, selector_rows, empty_selector_rows) =
            compute_partition_lane_bytes(data, &mut populated, &mut part_bytes, aggs, top);

        let avail_budget = match pool.memory_limit() {
            datafusion::execution::memory_pool::MemoryLimit::Finite(limit) => {
                (limit.saturating_sub(pool.reserved()) / 2)
                    .max(bytes)
                    .max(1) as u64
            }
            _ => bytes.max(1) as u64,
        };
        let packed = super::ingest::plan_merge_partition_batches(&part_bytes, 1, 0, avail_budget);
        let active_stripes = populated.iter().filter(|&&used| used).count().max(1);
        let per_owner_req = if bytes >= crate::oracle::memory::REGION_MIN {
            crate::oracle::memory::RegionDepot::region_bytes(bytes)
        } else {
            bytes.saturating_add(7) & !7
        };
        let requested = per_owner_req.saturating_mul(active_stripes);
        let requested = match pool.memory_limit() {
            datafusion::execution::memory_pool::MemoryLimit::Finite(limit) => {
                requested.min(limit.saturating_sub(pool.reserved()) / 2)
            }
            _ => requested,
        };
        let grant = MergePhaseGrant::acquire(
            pool,
            "VortexAggregateExec::merge",
            active_stripes,
            0,
            Some(requested),
        )?;
        Ok(Self {
            selector_rows,
            empty_selector_rows,
            batches: packed,
            state: Mutex::new(MergeAdmissionState::Active {
                remaining: owners,
                grant: Arc::new(grant),
            }),
        })
    }

    /// Returns the number of packed merge partition batches planned for this phase.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn batch_count(&self) -> usize {
        self.batches.len()
    }

    /// Hands a worker its share without keeping completed work charged on the plan.
    ///
    /// # Errors
    ///
    /// Propagates the originating failure if a sibling aborted, or rejects
    /// attempts to reuse legitimately drained ingest data.
    fn worker(&self) -> DataFusionResult<Arc<MergePhaseGrant>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &mut *state {
            MergeAdmissionState::Active { remaining, grant } => {
                let worker = Arc::clone(grant);
                *remaining -= 1;
                if *remaining == 0 {
                    *state = MergeAdmissionState::Drained;
                }
                Ok(worker)
            }
            MergeAdmissionState::Aborted(err) => Err(err.to_df()),
            MergeAdmissionState::Drained => Err(DataFusionError::Execution(
                "merge phase already drained".into(),
            )),
        }
    }

    /// Records the first worker failure and retires any unstarted phase grant
    /// reference so unstarted siblings observe the originating error instead
    /// of a drained-phase error and all unstarted reservations settle to zero.
    fn record_failure(&self, err: DataFusionError) -> DataFusionError {
        let (abort_err, ret_err) = match err {
            DataFusionError::ResourcesExhausted(msg) => (
                MergeAbortError::ResourcesExhausted(msg.clone()),
                DataFusionError::ResourcesExhausted(msg),
            ),
            DataFusionError::Execution(msg) => (
                MergeAbortError::Execution(msg.clone()),
                DataFusionError::Execution(msg),
            ),
            other => {
                let shared = Arc::new(other);
                (
                    MergeAbortError::Shared(Arc::clone(&shared)),
                    DataFusionError::Shared(shared),
                )
            }
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(*state, MergeAdmissionState::Aborted(_)) {
            *state = MergeAdmissionState::Aborted(abort_err);
        }
        ret_err
    }

    /// Releases any unstarted phase grant ownership immediately (used when an
    /// output stream is dropped or cancelled before all sibling partitions start).
    pub(super) fn release_pending(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*state, MergeAdmissionState::Active { .. }) {
            *state = MergeAdmissionState::Aborted(MergeAbortError::Execution(
                "query cancelled".to_owned(),
            ));
        }
    }
}

/// Includes the nullable side accumulator and any disk-spilled partition
/// records even when no ordinary in-memory keys exist.
fn input_rows<K: GroupKey>(part_idx: usize, input: &PartitionInput<K>) -> usize {
    let spilled: usize = input
        .spills
        .iter()
        .map(|s| usize::try_from(s.partition_records(part_idx)).unwrap_or(usize::MAX))
        .fold(0usize, usize::saturating_add);
    input
        .flushed
        .iter()
        .map(|f| f.keys.len())
        .sum::<usize>()
        .saturating_add(input.scattered.iter().map(|s| s.keys.len()).sum::<usize>())
        .saturating_add(spilled)
        .saturating_add(usize::from(input.null_acc.is_some()))
}

/// Counts physical keys and records actual per-partition byte weights and
/// `selector_rows` without replaying source rows or locking unpublished slots.
fn lane_bytes<K: GroupKey>(
    parts: &mut [PartitionSlot<K>],
    populated: &mut [bool],
    part_bytes: &mut Vec<u64>,
    aggs: &[AggKind],
    top: Option<&TopKSpec>,
    selector_rows: &mut usize,
) -> usize {
    if part_bytes.len() < parts.len() {
        part_bytes.resize(parts.len(), 0);
    }
    let mut stripe_totals = vec![0usize; populated.len()];
    let mut rows = 0;
    for (index, slot) in parts.iter_mut().enumerate() {
        let Some(input) = slot
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        else {
            continue;
        };
        let count = input_rows(index, input);
        let stripe = index % populated.len();
        populated[stripe] |= count > 0;
        stripe_totals[stripe] = stripe_totals[stripe].saturating_add(count);
        if count > 0 {
            let bounded = top.map(|spec| spec.bounded(count));
            let est = working_bytes::<K>(count, aggs, bounded.as_deref()) as u64;
            part_bytes[index] = part_bytes[index].max(est);
        }
        rows = rows.max(count);
    }
    let max_stripe = stripe_totals.into_iter().max().unwrap_or(0);
    *selector_rows = rows;
    if rows == 0 {
        return 0;
    }
    let bounded = top.map(|spec| spec.bounded(max_stripe));
    working_bytes::<K>(rows.max(64), aggs, bounded.as_deref())
}

/// Includes row scratch, table storage, and simultaneous emission/Top-K drain
/// buffers (`heap` + `(top_keys, top_accs)` while the reusable table is live).
fn working_bytes<K: GroupKey>(rows: usize, aggs: &[AggKind], top: Option<&TopKSpec>) -> usize {
    let row = aggs.len().saturating_mul(size_of::<AccSlot>());
    let key_and_row = size_of::<Option<K>>().saturating_add(row);
    let emission = top.map_or_else(
        || rows.saturating_mul(key_and_row),
        |spec| StreamingTopK::<Option<K>>::working_bytes(spec, aggs.len()),
    );
    MergeTable::<K>::estimate_capacity_bytes(rows, aggs)
        .saturating_add(row)
        .saturating_add(emission)
}

/// Fits the table, reusable scratch, and emission work within the owner share.
///
/// Returns `None` when even a single group cannot fit within `region_bytes`.
#[inline]
#[must_use]
fn owner_region_max_groups<K: GroupKey>(
    aggs: &[AggKind],
    region_bytes: usize,
    top: Option<&TopKSpec>,
) -> Option<usize> {
    if working_bytes::<K>(1, aggs, top) > region_bytes {
        return None;
    }
    let mut lo = 1usize;
    let min_entry_bytes = size_of::<K>().max(1);
    let mut hi = (region_bytes / min_entry_bytes).max(1);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if working_bytes::<K>(mid, aggs, top) <= region_bytes {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo)
}

/// Shared immutable parameters for merge partition execution.
pub(crate) struct MergeContext<'a> {
    /// Aggregate specifications.
    pub(crate) aggs: &'a [AggKind],
    /// Deduplicated SoA scatter specification.
    pub(crate) scatter_spec: &'a ScatterSpec,
    /// `Final` or `Partial` output schema mode.
    pub(crate) mode: AggregateOutputMode,
    /// Pushed-down `HAVING` predicates evaluated before Top-K and key decoding.
    pub(crate) having: &'a [HavingPredicate],
    /// Optional local Top-K specification.
    pub(crate) top_k: Option<&'a TopKSpec>,
    /// Number of GROUP BY output key columns.
    pub(crate) num_key_cols: usize,
    /// The physical key is an Arrow row encoded into a single string handle.
    pub(crate) arrow_rows: bool,
    /// Read-only string store over frozen dicts and worker arenas.
    pub(crate) store: &'a StrStore<'a>,
    /// Fixed-seed byte hasher.
    pub(crate) hasher: &'a LocalByteHasher,
    /// Output `RecordBatch` schema.
    pub(crate) output_schema: &'a SchemaRef,
    /// Ingest reservation pool shrunk as merge drains worker chunks.
    pub(crate) ingest_res: &'a IngestReservationPool,
}

/// Request parameters for executing one output partition's merge.
pub(crate) struct MergeRunRequest<'a> {
    /// Output partition index (`0..num_out_parts`).
    pub(crate) out_part: usize,
    /// Total number of output partitions.
    pub(crate) num_out_parts: usize,
    /// Completed ingest output shared across all output partitions.
    pub(crate) ingest: &'a IngestOutput,
    /// Aggregate specifications.
    pub(crate) aggs: &'a [AggKind],
    /// Deduplicated SoA scatter specification.
    pub(crate) scatter_spec: &'a ScatterSpec,
    /// `Final` or `Partial` output schema mode.
    pub(crate) mode: AggregateOutputMode,
    /// Pushed-down `HAVING` predicates evaluated before Top-K and key decoding.
    pub(crate) having: &'a [HavingPredicate],
    /// Optional local Top-K specification.
    pub(crate) top_k: Option<&'a TopKSpec>,
    /// Output `RecordBatch` schema.
    pub(crate) output_schema: &'a SchemaRef,
    /// DataFusion task memory pool.
    pub(crate) memory_pool: &'a Arc<dyn MemoryPool>,
}

/// Executes the merge stage for one output partition `req.out_part` over its
/// assigned radix partitions (strided `p % num_out_parts == out_part`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if decoding, memory reservation, lock
/// acquisition, or batch creation fails.
#[cfg(test)]
pub(crate) fn aggregate_output_partition(
    req: MergeRunRequest<'_>,
) -> DataFusionResult<Vec<RecordBatch>> {
    aggregate_output_partition_with_cancel(req, None).map(RetainedBatches::into_batches)
}

/// Executes the merge stage for one output partition `req.out_part` over its
/// assigned radix partitions while polling `cancel` across direct source-run
/// fold scans and recursive split subdivisions.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if cancellation fires, or if decoding, memory
/// reservation, lock acquisition, or batch creation fails.
pub(crate) fn aggregate_output_partition_with_cancel(
    req: MergeRunRequest<'_>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<RetainedBatches> {
    if req.out_part >= req.ingest.partition_plan.num_partitions() {
        return Ok(RetainedBatches::from_parts(Vec::new(), Vec::new()));
    }
    let admission = &req.ingest.merge_grant;
    let grant = admission.worker()?;
    let mut output = MemoryConsumer::new("VortexAggregateExec::output").register(req.memory_pool);
    let result = merge_output(req, cancel, &grant, &mut output)
        .map(|batches| RetainedBatches::from_parts(batches, Vec::new()));
    match result {
        Ok(batches) => Ok(batches),
        Err(err) => Err(admission.record_failure(err)),
    }
}

/// Merges fixed-width integer key partitions (`u32`, `u64`, or `u128`) under `schema`.
///
/// # Errors
///
/// Propagates cancellation, allocation, slot acquisition, and emission errors.
fn merge_fixed_key_parts<K: GroupKey + Into<u128>>(
    schema: &super::key_layout::FixedKeySchema,
    parts: &[PartitionSlot<K>],
    slice: MergePartSlice<'_>,
    ctx: &MergeContext<'_>,
    output: &mut MemoryReservation,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Vec<RecordBatch>> {
    run_merge_parts(
        parts,
        slice,
        ctx,
        output,
        cancel,
        |k_opt, ci| match k_opt {
            Some(k) => schema.borrowed_sort_val(k.into(), ci),
            None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
        },
        |ks| Ok(schema.decode_keys_opt(ks)),
    )
}

/// Merges the empty-string lane of a `FixedPlusStr` aggregate (`u64` or `u128` fixed half).
///
/// # Errors
///
/// Propagates cancellation, allocation, slot acquisition, and emission errors.
fn merge_fixed_plus_str_empty_lane<K: GroupKey + Into<u128>>(
    schema: &super::key_layout::FixedPlusStrSchema,
    empty_str: &[PartitionSlot<K>],
    slice: MergePartSlice<'_>,
    ctx: &MergeContext<'_>,
    output: &mut MemoryReservation,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Vec<RecordBatch>> {
    run_merge_parts(
        empty_str,
        slice,
        ctx,
        output,
        cancel,
        |k_opt, ci| {
            let fixed: u128 = k_opt
                .expect("FixedPlusStr empty_str never uses null side")
                .into();
            match schema.output_order[ci] {
                FixedPlusStrOutputSlot::Fixed(fi) => {
                    schema.fixed_schema.borrowed_sort_val(fixed, fi)
                }
                FixedPlusStrOutputSlot::Str => BorrowedSortVal::Slice(Some(b"")),
            }
        },
        |ks| {
            let fk: Vec<u128> = ks.iter().map(|k| k.expect("non-null").into()).collect();
            let sk = vec![GermanStr::EMPTY; fk.len()];
            schema.decode_keys(&fk, &sk, ctx.store)
        },
    )
}

/// Merges both main and empty-string lanes for `IngestPartitions::FixedPlusStr`.
///
/// # Errors
///
/// Propagates cancellation, allocation, slot acquisition, and emission errors.
fn merge_fixed_plus_str_lanes(
    schema: &super::key_layout::FixedPlusStrSchema,
    lanes: &FixedPlusStrPartitions,
    main_slice: MergePartSlice<'_>,
    empty_slice: MergePartSlice<'_>,
    ctx: &MergeContext<'_>,
    output: &mut MemoryReservation,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Vec<RecordBatch>> {
    match lanes {
        FixedPlusStrPartitions::U64 { main, empty_str } => {
            let mut all_batches = run_merge_parts(
                main,
                main_slice,
                ctx,
                output,
                cancel,
                |k_opt, ci| {
                    let k = k_opt.expect("FixedPlusStr main never uses null side");
                    match schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => schema
                            .fixed_schema
                            .borrowed_sort_val(u128::from(k.fixed), fi),
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                    }
                },
                |ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null").fixed))
                        .collect();
                    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                    schema.decode_keys(&fk, &sk, ctx.store)
                },
            )?;
            let mut empty_batches = merge_fixed_plus_str_empty_lane(
                schema,
                empty_str,
                empty_slice,
                ctx,
                output,
                cancel,
            )?;
            all_batches.append(&mut empty_batches);
            Ok(all_batches)
        }
        FixedPlusStrPartitions::U128 { main, empty_str } => {
            let mut all_batches = run_merge_parts(
                main,
                main_slice,
                ctx,
                output,
                cancel,
                |k_opt, ci| {
                    let (fixed, hgs) = k_opt.expect("FixedPlusStr main never uses null side");
                    match schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => {
                            schema.fixed_schema.borrowed_sort_val(fixed, fi)
                        }
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(hgs.str),
                    }
                },
                |ks| {
                    let fk: Vec<u128> = ks.iter().map(|k| k.expect("non-null").0).collect();
                    let sk: Vec<GermanStr> =
                        ks.iter().map(|k| k.expect("non-null").1.str).collect();
                    schema.decode_keys(&fk, &sk, ctx.store)
                },
            )?;
            let mut empty_batches = merge_fixed_plus_str_empty_lane(
                schema,
                empty_str,
                empty_slice,
                ctx,
                output,
                cancel,
            )?;
            all_batches.append(&mut empty_batches);
            Ok(all_batches)
        }
    }
}

/// Merges hashed [`GermanStr`] key partitions using caller-supplied decoding.
///
/// # Errors
///
/// Propagates cancellation, allocation, slot acquisition, and emission errors.
fn merge_hashed_str_parts(
    parts: &[PartitionSlot<super::german_str::HashedGermanStr>],
    slice: MergePartSlice<'_>,
    ctx: &MergeContext<'_>,
    output: &mut MemoryReservation,
    cancel: Option<&CancellationToken>,
    decode_raw: impl Fn(&[GermanStr]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    run_merge_parts(
        parts,
        slice,
        ctx,
        output,
        cancel,
        |k_opt, _| BorrowedSortVal::German(k_opt.map_or(GermanStr::NULL, |k| k.str)),
        |ks| {
            let raw: Vec<GermanStr> = ks
                .iter()
                .map(|h| h.map_or(GermanStr::NULL, |v| v.str))
                .collect();
            decode_raw(&raw)
        },
    )
}

///
/// # Panics
///
/// Panics if a non-null lane contains a null key.
fn merge_output(
    req: MergeRunRequest<'_>,
    cancel: Option<&CancellationToken>,
    grant: &Arc<MergePhaseGrant>,
    output: &mut MemoryReservation,
) -> DataFusionResult<Vec<RecordBatch>> {
    let MergeRunRequest {
        out_part,
        num_out_parts,
        ingest,
        aggs,
        scatter_spec,
        mode,
        having,
        top_k,
        output_schema,
        memory_pool: _,
    } = req;

    let store = StrStore::new(ingest.borrowed_dicts.as_slice(), &ingest.worker_arenas);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let ctx = MergeContext {
        aggs,
        scatter_spec,
        mode,
        having,
        top_k,
        num_key_cols: ingest.data.num_key_cols(),
        arrow_rows: matches!(&ingest.data, IngestPartitions::RowBytes { schema, .. } if schema.composite.is_none()),
        store: &store,
        hasher: &hasher,
        output_schema,
        ingest_res: &ingest.ingest_reservations,
    };

    let plan = ingest.partition_plan;
    let batches = ingest.merge_grant.batches.as_slice();
    let main_lane = || MergePartSlice {
        batches,
        out_part,
        num_out_parts,
        grant,
        plan,
        selector_rows: ingest.merge_grant.selector_rows,
    };
    let empty = || MergePartSlice {
        batches,
        out_part,
        num_out_parts,
        grant,
        plan,
        selector_rows: ingest.merge_grant.empty_selector_rows,
    };

    match &ingest.data {
        IngestPartitions::Empty { accs } => {
            if out_part != 0
                || (ingest.total_rows == 0 && mode == AggregateOutputMode::Partial)
                || !matches_all_having(having, accs, aggs)
            {
                return Ok(Vec::new());
            }
            emit_admitted(Some(output), &ctx, 1, [], accs, || {
                build_output_batches(output_schema, Vec::new(), aggs, mode, accs, 1, &store)
            })
        }
        IngestPartitions::Locked {
            locked,
            layout,
            accs,
            seen,
        } => {
            if out_part != 0 {
                return Ok(Vec::new());
            }
            emit_locked_results(locked, accs, seen, layout, &ctx, output)
        }
        IngestPartitions::FixedU32 { schema, parts } => {
            merge_fixed_key_parts(schema, parts, main_lane(), &ctx, output, cancel)
        }
        IngestPartitions::FixedU64 { schema, parts } => {
            merge_fixed_key_parts(schema, parts, main_lane(), &ctx, output, cancel)
        }
        IngestPartitions::FixedU128 { schema, parts } => {
            merge_fixed_key_parts(schema, parts, main_lane(), &ctx, output, cancel)
        }
        IngestPartitions::GermanStr { schema, parts } => {
            merge_hashed_str_parts(parts, main_lane(), &ctx, output, cancel, |raw| {
                Ok(vec![schema.decode_keys(raw, &store)?])
            })
        }
        IngestPartitions::RowBytes { schema, parts } => {
            merge_hashed_str_parts(parts, main_lane(), &ctx, output, cancel, |raw| {
                schema.decode_keys(raw, &store)
            })
        }
        IngestPartitions::FixedPlusStr { schema, lanes } => {
            merge_fixed_plus_str_lanes(schema, lanes, main_lane(), empty(), &ctx, output, cancel)
        }
    }
}

/// Owns a taken slot until the last source scan, including early exits.
struct MergeInput<'a, K: GroupKey> {
    /// Both block lists and their payloads transfer out of the slot together.
    input: PartitionInput<K>,
    /// Shared credits also cover other slots and the outer directory.
    ingest: &'a IngestReservationPool,
}

impl<K: GroupKey> Drop for MergeInput<'_, K> {
    /// Retires only the backing that disappears with this partition.
    fn drop(&mut self) {
        let input = std::mem::take(&mut self.input);
        let mut bytes = input.flushed.capacity() * size_of::<FlushedPart<K>>()
            + input.scattered.capacity() * size_of::<PartitionScatter<K>>();
        for chunk in input.flushed {
            bytes += chunk.allocated_bytes();
        }
        for block in input.scattered {
            bytes += block.allocated_bytes() + size_of_val(block.cols.as_slice());
        }
        self.ingest.release(bytes);
    }
}

/// Takes ownership of a partition slot's payload so drained ingest chunks are freed immediately.
fn take_slot<T>(slot: &Mutex<Option<T>>) -> DataFusionResult<Option<T>> {
    let mut guard = slot
        .lock()
        .map_err(|_| DataFusionError::Execution("partition slot mutex poisoned".into()))?;
    Ok(guard.take())
}

/// Returns a typed NULL [`BorrowedSortVal`] matching a fixed-width Arrow [`arrow::datatypes::DataType`].
#[inline]
fn null_fixed_borrowed_sort_val(dt: &arrow::datatypes::DataType) -> BorrowedSortVal<'static> {
    match dt {
        arrow::datatypes::DataType::Float32 | arrow::datatypes::DataType::Float64 => {
            BorrowedSortVal::F64(None)
        }
        arrow::datatypes::DataType::UInt64 => BorrowedSortVal::U64(None),
        _ => BorrowedSortVal::I64(None),
    }
}

/// Batch slice and phase-grant metadata routed to one output merge worker.
struct MergePartSlice<'a> {
    /// Contiguous `[start, end)` partition batches packed within merge budget.
    batches: &'a [(u32, u32)],
    /// Output partition index owned by this worker.
    out_part: usize,
    /// Total number of output partitions.
    num_out_parts: usize,
    /// Shared merge phase grant.
    grant: &'a Arc<MergePhaseGrant>,
    /// Runtime radix partition plan.
    plan: PartitionPlan,
    /// Maximum single-partition physical row bound.
    selector_rows: usize,
}

/// Counts total physical input rows assigned to `out_part` across `batches`,
/// stopping early once `limit` is reached so [`TopKSpec::bounded`] is exact
/// for the stripe without draining slots.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if a partition slot mutex is poisoned.
fn count_stripe_rows_up_to<K: GroupKey>(
    parts: &[PartitionSlot<K>],
    batches: &[(u32, u32)],
    out_part: usize,
    num_out_parts: usize,
    limit: usize,
) -> DataFusionResult<usize> {
    let mut total = 0usize;
    for &(batch_start, batch_end) in batches {
        for p in
            (batch_start as usize..batch_end as usize).filter(|&p| p % num_out_parts == out_part)
        {
            let guard = parts[p]
                .lock()
                .map_err(|_| DataFusionError::Execution("partition slot mutex poisoned".into()))?;
            if let Some(inp) = guard.as_ref() {
                total = total.saturating_add(input_rows(p, inp));
                if total >= limit {
                    return Ok(limit);
                }
            }
        }
    }
    Ok(total)
}

/// Folds every planned merge batch belonging to `part_slice.out_part`
/// strictly batch-by-batch, releasing each batch's merge table and scratch
/// before starting the next batch.
/// Releases all partition slots assigned to `out_part` when `selector_rows == 0`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on query cancellation or slot lock poisoning.
fn drain_empty_selector_parts<K: GroupKey>(
    parts: &[PartitionSlot<K>],
    batches: &[(u32, u32)],
    out_part: usize,
    num_out_parts: usize,
    ingest_res: &IngestReservationPool,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    for &(batch_start, batch_end) in batches {
        for p in
            (batch_start as usize..batch_end as usize).filter(|&p| p % num_out_parts == out_part)
        {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if let Some(input) = take_slot(&parts[p])? {
                drop(MergeInput {
                    input,
                    ingest: ingest_res,
                });
            }
        }
    }
    Ok(())
}

/// Executes one packed `[batch_start, batch_end)` merge batch on `out_part`,
/// releasing its reusable table and scratch before returning while preserving
/// any stripe-wide [`StreamingTopK`] heap across batches.
///
/// # Errors
///
/// Propagates cancellation, allocation, slot acquisition, and emission errors.
fn run_merge_single_batch<'ctx, K: GroupKey>(
    parts: &[PartitionSlot<K>],
    range_and_slice: ((u32, u32), &MergePartSlice<'_>),
    limits: (usize, u32, Option<&CancellationToken>),
    ctx: &MergeContext<'ctx>,
    stripe_state: (
        &mut TrackedReservation,
        &mut Option<StreamingTopK<'ctx, Option<K>>>,
    ),
    sink: (&mut MemoryReservation, &mut Vec<RecordBatch>),
    callbacks: (
        &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
        &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ),
) -> DataFusionResult<()> {
    let ((batch_start, batch_end), part_slice) = range_and_slice;
    let (max_groups, radix_shift, cancel) = limits;
    let (tracked, shared_topk) = stripe_state;
    let (output, out) = sink;
    let mut batch_inputs = (batch_start as usize..batch_end as usize)
        .filter(|&p| p % part_slice.num_out_parts == part_slice.out_part)
        .filter_map(|p| {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Some(Err(DataFusionError::Execution(
                    "query cancelled".to_owned(),
                )));
            }
            let input = match take_slot(&parts[p]).transpose()? {
                Ok(input) => input,
                Err(err) => return Some(Err(err)),
            };
            let source = MergeInput {
                input,
                ingest: ctx.ingest_res,
            };
            (input_rows(p, &source.input) > 0).then_some(Ok((p, source)))
        });
    let Some(first) = batch_inputs.next().transpose()? else {
        return Ok(());
    };
    let init_topk_bytes = shared_topk
        .as_ref()
        .map_or(0, StreamingTopK::allocated_bytes);
    tracked.sync_exact(
        init_topk_bytes
            .saturating_add(ctx.aggs.len().saturating_mul(size_of::<AccSlot>()))
            .saturating_add(MergeTable::<K>::estimate_capacity_bytes(0, ctx.aggs)),
    )?;
    let mut scratch = MergeScratch::new(ctx.aggs.len());
    let mut reusable_table = MergeTable::<K>::new(ctx.aggs);
    let init_table_cap = part_slice.selector_rows.min(max_groups).max(1);
    if shared_topk.is_none()
        && let Some(spec) = ctx.top_k
    {
        *shared_topk = Some(StreamingTopK::<Option<K>>::try_new(
            spec,
            ctx.num_key_cols,
            ctx.aggs,
            ctx.store,
            tracked,
            scratch
                .allocated_bytes()
                .saturating_add(reusable_table.allocated_bytes()),
        )?);
    }
    for item in std::iter::once(Ok(first)).chain(batch_inputs) {
        let (part_idx, mut source) = item?;
        let inp = std::mem::take(&mut source.input);
        if reusable_table.table.allocation_size() == 0
            && (!inp.flushed.is_empty() || !inp.scattered.is_empty() || !inp.spills.is_empty())
        {
            let topk_bytes = shared_topk
                .as_ref()
                .map_or(0, StreamingTopK::allocated_bytes);
            reusable_table.try_reserve_initial(
                init_table_cap,
                ctx.aggs,
                tracked,
                scratch.allocated_bytes().saturating_add(topk_bytes),
            );
        }
        let mut batch_out = execute_merge_partition_with_shared_topk(
            part_idx,
            inp,
            ctx,
            tracked,
            MergeWorkerState {
                output: Some(output),
                scratch: &mut scratch,
                reusable_table: &mut reusable_table,
                max_groups,
                radix_shift,
                cancel,
            },
            Some(shared_topk),
            callbacks,
        )?;
        out.append(&mut batch_out);
    }
    drop(reusable_table);
    drop(scratch);
    let end_topk_bytes = shared_topk
        .as_ref()
        .map_or(0, StreamingTopK::allocated_bytes);
    tracked.sync_exact(end_topk_bytes)
}

/// Folds every planned merge batch belonging to `part_slice.out_part`
/// batch-by-batch, releasing each batch's merge table and scratch before
/// starting the next while sharing one stripe-wide [`StreamingTopK`] heap.
///
/// # Errors
///
/// Propagates cancellation, allocation, slot acquisition and output errors.
///
/// # Panics
///
/// Panics if the plan assigns a partition outside the ingest slots.
fn run_merge_parts<K: GroupKey>(
    parts: &[PartitionSlot<K>],
    part_slice: MergePartSlice<'_>,
    ctx: &MergeContext<'_>,
    output: &mut MemoryReservation,
    cancel: Option<&CancellationToken>,
    key_sort_val: impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    if part_slice.selector_rows == 0 {
        drain_empty_selector_parts(
            parts,
            part_slice.batches,
            part_slice.out_part,
            part_slice.num_out_parts,
            ctx.ingest_res,
            cancel,
        )?;
        return Ok(Vec::new());
    }
    let bounded = match ctx.top_k {
        Some(spec) => {
            let stripe_rows = count_stripe_rows_up_to(
                parts,
                part_slice.batches,
                part_slice.out_part,
                part_slice.num_out_parts,
                spec.limit,
            )?;
            Some(spec.bounded(stripe_rows))
        }
        None => None,
    };
    let ctx = &MergeContext {
        top_k: bounded.as_deref(),
        ..*ctx
    };
    let owner_region_bytes = part_slice.grant.owner_share().bytes();
    let max_groups =
        owner_region_max_groups::<K>(ctx.aggs, owner_region_bytes, ctx.top_k).ok_or_else(|| {
            DataFusionError::ResourcesExhausted(format!(
                "partition merge owner region ({owner_region_bytes} bytes) cannot fit a single group"
            ))
        })?;
    let root_split = part_slice.plan.root_sub_split();
    let mut tracked = TrackedReservation::within_grant(Arc::clone(part_slice.grant));
    let mut shared_topk: Option<StreamingTopK<'_, Option<K>>> = None;
    let mut out = Vec::new();
    for &batch_range in part_slice.batches {
        run_merge_single_batch(
            parts,
            (batch_range, &part_slice),
            (max_groups, root_split.base_shift, cancel),
            ctx,
            (&mut tracked, &mut shared_topk),
            (output, &mut out),
            (&key_sort_val, &decode_keys),
        )?;
    }
    if let Some(heap) = shared_topk.take() {
        tracked.sync_exact(heap.allocated_bytes())?;
        let (top_keys, top_accs) = heap.finish(&mut tracked, 0)?;
        out.extend(emit_decoded_batches(
            Some(output),
            ctx,
            &top_keys,
            &top_accs,
            &decode_keys,
        )?);
    }
    tracked.sync_exact(0)?;
    Ok(out)
}

/// Admits `keys` and `slots` against `output` and builds decoded `RecordBatch`es.
///
/// # Errors
///
/// Propagates admission, decoding, and batch construction failures.
fn emit_decoded_batches<K: GroupKey>(
    output: Option<&MemoryReservation>,
    ctx: &MergeContext<'_>,
    keys: &[Option<K>],
    slots: &[AccSlot],
    decode: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    emit_admitted(
        output,
        ctx,
        keys.len(),
        keys.iter().flatten().filter_map(|k| k.output_string()),
        slots,
        || {
            build_output_batches(
                ctx.output_schema,
                decode(keys)?,
                ctx.aggs,
                ctx.mode,
                slots,
                keys.len(),
                ctx.store,
            )
        },
    )
}

/// Retained per-partition fold executor borrowing the worker's reusable
/// [`MergeTable`] and holding the optional [`StreamingTopK`] heap and output batches.
struct LeafBucketExecutor<'a, 't, K: GroupKey> {
    /// Reusable L2-resident hash table cleared per leaf fold and retained across partitions.
    table: &'t mut MergeTable<K>,
    /// Optional local Top-K selector (either moved in from a stripe-shared heap or owned per partition).
    topk_heap: Option<StreamingTopK<'a, Option<K>>>,
    /// Accumulated output batches when Top-K is inactive.
    out_batches: Vec<RecordBatch>,
    /// Independent output charge, absent for direct table tests.
    output: Option<&'t mut MemoryReservation>,
}

impl<'a, 't, K: GroupKey> LeafBucketExecutor<'a, 't, K> {
    /// Creates a new [`LeafBucketExecutor`] borrowing `table` and taking either
    /// an existing stripe-shared `borrowed_topk` or pre-admitting a new
    /// [`StreamingTopK`] when `ctx.top_k` is active.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving initial
    /// Top-K heap capacity exceeds the task memory pool limit.
    fn try_new(
        ctx: &MergeContext<'a>,
        table: &'t mut MergeTable<K>,
        borrowed_topk: Option<StreamingTopK<'a, Option<K>>>,
        output: Option<&'t mut MemoryReservation>,
        input_rows: usize,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<Self> {
        let topk_heap = if borrowed_topk.is_some() {
            borrowed_topk
        } else {
            ctx.top_k
                .map(|spec| {
                    StreamingTopK::<Option<K>>::try_new(
                        &spec.bounded(input_rows),
                        ctx.num_key_cols,
                        ctx.aggs,
                        ctx.store,
                        tracked,
                        base_bytes,
                    )
                })
                .transpose()?
        };
        Ok(Self {
            table,
            topk_heap,
            out_batches: Vec::new(),
            output,
        })
    }

    /// Admits the selected keys and accumulators before invoking the decoder.
    ///
    /// # Errors
    /// Propagates admission, decoding and batch construction failures.
    fn emit(
        &mut self,
        ctx: &MergeContext<'_>,
        keys: &[Option<K>],
        slots: &[AccSlot],
        decode: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ) -> DataFusionResult<()> {
        let batches = emit_decoded_batches(self.output.as_deref(), ctx, keys, slots, decode)?;
        self.out_batches.extend(batches);
        Ok(())
    }

    /// Returns heap bytes currently retained by [`Self::topk_heap`].
    #[inline]
    fn topk_bytes(&self) -> usize {
        self.topk_heap
            .as_ref()
            .map_or(0, StreamingTopK::allocated_bytes)
    }

    /// Pushes all groups in [`Self::table`] that satisfy `HAVING` into
    /// [`Self::topk_heap`], applying primary-word gating and cancellation checks.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation, or propagates
    /// Top-K admission and dictionary-resolution failures.
    fn push_current_table_to_topk(
        &mut self,
        row_scratch: &mut Vec<AccSlot>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        merge_table_base: usize,
        cancel: Option<&CancellationToken>,
        key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    ) -> DataFusionResult<()> {
        let Some(heap) = self.topk_heap.as_mut() else {
            return Ok(());
        };
        let MergeContext { aggs, having, .. } = *ctx;
        let stride = self.table.word_layout.stride;
        let mut primary_gate = heap.primary_word_threshold();
        for (gi, &k) in self.table.keys.iter().enumerate() {
            if gi.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let gw = if stride > 0 {
                &self.table.acc_words[gi * stride..(gi + 1) * stride]
            } else {
                &[]
            };
            if let Some(gate) = primary_gate
                && gate.rejects_words(gw, &self.table.word_layout)
            {
                continue;
            }
            self.table.word_layout.unpack_group(gw, aggs, row_scratch);
            if !having.is_empty() && !matches_all_having(having, row_scratch, aggs) {
                continue;
            }
            heap.push_candidate(
                Some(k),
                row_scratch,
                |ci| key_sort_val(Some(k), ci),
                tracked,
                merge_table_base,
            )?;
            primary_gate = heap.primary_word_threshold();
        }
        Ok(())
    }

    /// Emits all groups currently populated in [`Self::table`] into
    /// [`Self::topk_heap`] or [`Self::out_batches`], enforcing pushed-down
    /// `HAVING` predicates, Top-K primary-word gating, pre-admission of output
    /// scratch, and cancellation polling.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation, or a
    /// [`DataFusionError`] if memory reservation, key decoding, or batch
    /// construction fails.
    fn emit_current_table(
        &mut self,
        row_scratch: &mut Vec<AccSlot>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        retained_bytes: usize,
        cancel: Option<&CancellationToken>,
        callbacks: (
            &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
            &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
        ),
    ) -> DataFusionResult<()> {
        let (key_sort_val, decode_keys) = callbacks;
        let MergeContext { aggs, having, .. } = *ctx;
        let merge_table_base = retained_bytes.saturating_add(self.table.allocated_bytes());
        let stride = self.table.word_layout.stride;
        if self.topk_heap.is_some() {
            return self.push_current_table_to_topk(
                row_scratch,
                ctx,
                tracked,
                merge_table_base,
                cancel,
                key_sort_val,
            );
        }
        if having.is_empty() && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let num_groups = self.table.keys.len();
        let est_unpacked = num_groups
            .saturating_mul(size_of::<Option<K>>())
            .saturating_add(
                num_groups
                    .saturating_mul(aggs.len())
                    .saturating_mul(size_of::<AccSlot>()),
            );
        tracked.sync(merge_table_base.saturating_add(est_unpacked))?;
        let mut kept_keys: Vec<Option<K>> = Vec::with_capacity(num_groups);
        let mut kept_accs: Vec<AccSlot> = Vec::with_capacity(num_groups.saturating_mul(aggs.len()));
        let check_having = !having.is_empty();
        for (gi, &k) in self.table.keys.iter().enumerate() {
            if gi.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let gw = if stride > 0 {
                &self.table.acc_words[gi * stride..(gi + 1) * stride]
            } else {
                &[]
            };
            self.table.word_layout.unpack_group(gw, aggs, row_scratch);
            if !check_having || matches_all_having(having, row_scratch, aggs) {
                kept_keys.push(Some(k));
                kept_accs.extend_from_slice(row_scratch);
            }
        }
        let kept_bytes = kept_keys.capacity() * size_of::<Option<K>>()
            + kept_accs.capacity() * size_of::<AccSlot>();
        tracked.sync(merge_table_base.saturating_add(kept_bytes))?;
        if !check_having || !kept_keys.is_empty() {
            self.emit(ctx, &kept_keys, &kept_accs, decode_keys)?;
        }
        drop(kept_keys);
        drop(kept_accs);
        tracked.sync(merge_table_base)
    }
}

/// Probes or inserts `pure_k` (with canonical hash `h`) into `table` without
/// exceeding `max_groups`, returning `Ok(None)` on bounded capacity overflow
/// before mutating or allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
/// within budget exceeds `tracked`.
///
/// # Panics
///
/// Panics if the number of distinct groups in `table` exceeds `u32::MAX`.
#[inline]
fn try_probe_or_insert_bounded<K: GroupKey>(
    table: &mut MergeTable<K>,
    pure_k: K,
    h: u64,
    max_groups: usize,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    base_bytes: usize,
) -> DataFusionResult<Option<usize>> {
    if table.keys.len() >= max_groups {
        let th = table_hash(h);
        let hashes = (!K::CHEAP_REHASH).then_some((table.hashes.as_slice(), h));
        return super::key_layout::try_find_group_key(
            &table.table,
            th,
            pure_k,
            &table.keys,
            hashes,
            ctx.store,
            &mut table.cmp_scratch,
        );
    }
    let (slot, _inserted) = table.try_probe_or_insert(
        pure_k,
        h,
        ctx.aggs,
        ctx.store,
        ctx.hasher,
        (tracked, base_bytes),
    )?;
    Ok(Some(slot))
}

/// Reusable worker-owned scratch, bounded merge table, group cap, and
/// cancellation token threaded across partition merges.
struct MergeWorkerState<'a, K: GroupKey> {
    /// Output reservation shared across all leaves and lanes of this worker.
    output: Option<&'a mut MemoryReservation>,
    /// Reusable per-worker row-unpacking scratch.
    scratch: &'a mut MergeScratch,
    /// Reusable bounded merge hash table.
    reusable_table: &'a mut MergeTable<K>,
    /// Bounded group cap per fold pass before 8-way [`SubSplitFilter`] refinement.
    max_groups: usize,
    /// Right-shift past ingest's runtime partition routing bits (`plan.radix_shift()`).
    radix_shift: u32,
    /// Optional query cancellation token polled across source-run scans and
    /// recursive split subdivisions.
    cancel: Option<&'a CancellationToken>,
}

/// Borrowed in-memory and sealed disk-spill source runs for one partition.
#[derive(Clone, Copy)]
struct MergeSourceRuns<'a, K: GroupKey> {
    /// Partition index being merged.
    part_idx: usize,
    /// Pre-aggregated L2-flushed chunks.
    flushed: &'a [FlushedPart<K>],
    /// Raw scattered chunks.
    scattered: &'a [PartitionScatter<K>],
    /// Sealed disk-backed spill runs containing frames for [`Self::part_idx`].
    spills: &'a [Arc<SealedSpillRun<K>>],
}

/// Applies `rl` repetitions of an inline-packed `u128` key payload into a
/// group's accumulator word slice `gw`, keeping resident and spilled merge
/// paths identical.
#[inline]
fn apply_inline_payload_words(
    gw: &mut [u64],
    raw: u128,
    rl: u64,
    inline: &InlinePayloadSpec,
    aggs: &[AggKind],
    agg_to_col: &[Option<usize>],
    word_layout: &AccWordLayout,
) {
    match inline.fast_plan {
        InlineFastPlan::CountStarSumI64Avg {
            count_off,
            sum_off,
            sum_shift,
            sum_kind,
            avg_sum_off,
            avg_shift,
            avg_kind,
        } => {
            gw[count_off] = gw[count_off].wrapping_add(rl);
            let sv = sum_kind.extract_i64(raw, sum_shift);
            let add = sv.wrapping_mul(rl.cast_signed());
            gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(add).cast_unsigned();
            gw[sum_off + 1] = 1;
            let av = avg_kind.extract_f64(raw, avg_shift);
            for _ in 0..rl {
                gw[avg_sum_off] = (f64::from_bits(gw[avg_sum_off]) + av).to_bits();
            }
        }
        InlineFastPlan::CountStarSumI64 {
            count_off,
            sum_off,
            sum_shift,
            sum_kind,
        } => {
            gw[count_off] = gw[count_off].wrapping_add(rl);
            let sv = sum_kind.extract_i64(raw, sum_shift);
            let add = sv.wrapping_mul(rl.cast_signed());
            gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(add).cast_unsigned();
            gw[sum_off + 1] = 1;
        }
        InlineFastPlan::CountStarAvg {
            count_off,
            avg_sum_off,
            avg_shift,
            avg_kind,
        } => {
            gw[count_off] = gw[count_off].wrapping_add(rl);
            let av = avg_kind.extract_f64(raw, avg_shift);
            for _ in 0..rl {
                gw[avg_sum_off] = (f64::from_bits(gw[avg_sum_off]) + av).to_bits();
            }
        }
        InlineFastPlan::SumI64Only {
            sum_off,
            sum_shift,
            sum_kind,
        } => {
            let sv = sum_kind.extract_i64(raw, sum_shift);
            let add = sv.wrapping_mul(rl.cast_signed());
            gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(add).cast_unsigned();
            gw[sum_off + 1] = 1;
        }
        InlineFastPlan::Generic => {
            if !aggs.is_empty() {
                for _ in 0..rl {
                    inline.update_group_words_generic(gw, raw, aggs, agg_to_col, word_layout);
                }
            }
        }
    }
}

/// Drives a bounded probe/insert loop over `keys` for `split`: uses an 8-ahead
/// software-prefetched, [`MERGE_CANCEL_CHUNK`]-chunked loop on the root pass
/// (`split.mask == 0`), or filters by `split.matches(h)` on 8-way sub-splits,
/// invoking `on_slot(table, slot, row_idx)` for each matching key.
///
/// Returns `Ok(true)` if the bounded `max_groups` cap overflowed.
///
/// # Errors
///
/// Propagates cancellation, reservation, and dictionary decode failures.
#[inline]
fn fold_keys_subsplit<K: GroupKey>(
    table: &mut MergeTable<K>,
    keys: &[K],
    key_mask: u128,
    split_and_cap: (SubSplitFilter, usize, Option<&CancellationToken>),
    ctx: &MergeContext<'_>,
    accounting: (&mut TrackedReservation, usize),
    mut on_slot: impl FnMut(&mut MergeTable<K>, usize, usize),
) -> DataFusionResult<bool> {
    let (split, max_groups, cancel) = split_and_cap;
    let (tracked, merge_base) = accounting;
    let (store, hasher) = (ctx.store, ctx.hasher);
    for (chunk_idx, chunk) in keys.chunks(MERGE_CANCEL_CHUNK).enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let base = chunk_idx * MERGE_CANCEL_CHUNK;
        if split.mask == 0 {
            let len = chunk.len();
            let prime = len.min(MERGE_PREFETCH_DIST);
            let mut ring = [0u64; MERGE_PREFETCH_DIST];
            for (j, &k) in chunk[..prime].iter().enumerate() {
                let h = k.mask_key(key_mask).hash_key(store, hasher);
                ring[j] = h;
                table.table.prefetch(table_hash(h));
            }
            for i in 0..len {
                let h = ring[i % MERGE_PREFETCH_DIST];
                let ahead = i + MERGE_PREFETCH_DIST;
                if ahead < len {
                    let ah = chunk[ahead].mask_key(key_mask).hash_key(store, hasher);
                    ring[ahead % MERGE_PREFETCH_DIST] = ah;
                    table.table.prefetch(table_hash(ah));
                    prefetch_slice_element(chunk, ahead);
                }
                let pure_k = chunk[i].mask_key(key_mask);
                let Some(slot) = try_probe_or_insert_bounded(
                    table, pure_k, h, max_groups, ctx, tracked, merge_base,
                )?
                else {
                    return Ok(true);
                };
                on_slot(table, slot, base + i);
            }
        } else {
            for (i, &k) in chunk.iter().enumerate() {
                let pure_k = k.mask_key(key_mask);
                let h = pure_k.hash_key(store, hasher);
                if !split.matches(h) {
                    continue;
                }
                let Some(slot) = try_probe_or_insert_bounded(
                    table, pure_k, h, max_groups, ctx, tracked, merge_base,
                )?
                else {
                    return Ok(true);
                };
                on_slot(table, slot, base + i);
            }
        }
    }
    Ok(false)
}

/// Folds pre-aggregated [`FlushedPart`] source runs matching `split` into
/// `table`, returning `Ok(true)` if the bounded group cap overflowed.
///
/// # Errors
///
/// Propagates cancellation, reservation, and lazy dictionary decode failures.
fn fold_flushed_runs_subsplit<K: GroupKey>(
    table: &mut MergeTable<K>,
    flushed: &[FlushedPart<K>],
    split_and_cap: (SubSplitFilter, usize, Option<&CancellationToken>),
    ctx: &MergeContext<'_>,
    accounting: (&mut TrackedReservation, usize),
) -> DataFusionResult<bool> {
    let (tracked, merge_base) = accounting;
    let MergeContext {
        aggs,
        scatter_spec,
        store,
        ..
    } = *ctx;
    let num_aggs = aggs.len();
    let key_mask = scatter_spec.key_mask();
    let stride = table.word_layout.stride;
    let is_count_star_only = num_aggs == 1 && matches!(aggs[0], AggKind::CountStar);
    for chunk in flushed {
        let overflow = fold_keys_subsplit(
            table,
            &chunk.keys,
            key_mask,
            split_and_cap,
            ctx,
            (tracked, merge_base),
            |tbl, slot, i| {
                if is_count_star_only {
                    tbl.acc_words[slot] = tbl.acc_words[slot].wrapping_add(chunk.accs[i].lo);
                } else if num_aggs > 0 {
                    let gw = &mut tbl.acc_words[slot * stride..(slot + 1) * stride];
                    let src_base = i * num_aggs;
                    for (ai, kind) in aggs.iter().enumerate() {
                        tbl.word_layout
                            .merge_slot(gw, ai, kind, chunk.accs[src_base + ai], store);
                    }
                }
            },
        )?;
        if overflow {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Folds inline-payload scattered runs matching `split` into `table`, returning
/// `Ok(true)` if the bounded group cap overflowed.
///
/// # Errors
///
/// Propagates cancellation, reservation, and lazy dictionary decode failures.
fn fold_scattered_inline_subsplit<K: GroupKey>(
    table: &mut MergeTable<K>,
    scattered: &[PartitionScatter<K>],
    inline: &InlinePayloadSpec,
    split_and_cap: (SubSplitFilter, usize, Option<&CancellationToken>),
    ctx: &MergeContext<'_>,
    accounting: (&mut TrackedReservation, usize),
) -> DataFusionResult<bool> {
    let (tracked, merge_base) = accounting;
    let stride = table.word_layout.stride;
    let agg_to_col = &ctx.scatter_spec.agg_to_col;
    for sp in scattered {
        let overflow = fold_keys_subsplit(
            table,
            &sp.keys,
            inline.key_mask,
            split_and_cap,
            ctx,
            (tracked, merge_base),
            |tbl, slot, i| {
                let gw = &mut tbl.acc_words[slot * stride..(slot + 1) * stride];
                apply_inline_payload_words(
                    gw,
                    sp.keys[i].as_u128_raw(),
                    1,
                    inline,
                    ctx.aggs,
                    agg_to_col,
                    &tbl.word_layout,
                );
            },
        )?;
        if overflow {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Folds raw [`PartitionScatter`] source runs matching `split` into `table`,
/// returning `Ok(true)` if the bounded group cap overflowed.
///
/// # Errors
///
/// Propagates cancellation, reservation, and lazy dictionary decode failures.
fn fold_scattered_runs_subsplit<K: GroupKey>(
    table: &mut MergeTable<K>,
    scattered: &[PartitionScatter<K>],
    split_and_cap: (SubSplitFilter, usize, Option<&CancellationToken>),
    ctx: &MergeContext<'_>,
    accounting: (&mut TrackedReservation, usize),
) -> DataFusionResult<bool> {
    if let Some(inline) = &ctx.scatter_spec.inline_payload {
        return fold_scattered_inline_subsplit(
            table,
            scattered,
            inline,
            split_and_cap,
            ctx,
            accounting,
        );
    }
    let (tracked, merge_base) = accounting;
    let MergeContext {
        aggs,
        scatter_spec,
        store,
        ..
    } = *ctx;
    let num_aggs = aggs.len();
    let stride = table.word_layout.stride;
    let is_count_star_only = num_aggs == 1 && matches!(aggs[0], AggKind::CountStar);
    for sp in scattered {
        let run_lens = sp.run_lens.as_slice();
        let has_rle = !run_lens.is_empty();
        let overflow = if is_count_star_only && has_rle {
            fold_keys_subsplit(
                table,
                &sp.keys,
                u128::MAX,
                split_and_cap,
                ctx,
                (tracked, merge_base),
                |tbl, slot, i| {
                    tbl.acc_words[slot] = tbl.acc_words[slot].wrapping_add(u64::from(run_lens[i]));
                },
            )?
        } else if is_count_star_only {
            fold_keys_subsplit(
                table,
                &sp.keys,
                u128::MAX,
                split_and_cap,
                ctx,
                (tracked, merge_base),
                |tbl, slot, _| tbl.acc_words[slot] = tbl.acc_words[slot].wrapping_add(1),
            )?
        } else {
            fold_keys_subsplit(
                table,
                &sp.keys,
                u128::MAX,
                split_and_cap,
                ctx,
                (tracked, merge_base),
                |tbl, slot, i| {
                    if num_aggs > 0 {
                        let rl = if has_rle { u64::from(run_lens[i]) } else { 1 };
                        let gw = &mut tbl.acc_words[slot * stride..(slot + 1) * stride];
                        for (ai, kind) in aggs.iter().enumerate() {
                            let col = scatter_spec.agg_to_col[ai].map(|ci| &sp.cols[ci]);
                            tbl.word_layout
                                .update_from_scatter(gw, ai, kind, col, (i, rl), store);
                        }
                    }
                },
            )?
        };
        if overflow {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Applies one decoded [`SpillPartitionItem::KeyCount`] record matching `split`
/// into `table`, returning `Ok(false)` on group-cap overflow.
///
/// # Errors
///
/// Propagates reservation and lazy dictionary decode failures.
fn fold_spill_key_count_item<K: GroupKey>(
    table: &mut MergeTable<K>,
    key_count: (K, u64),
    split_and_cap: (SubSplitFilter, usize),
    ctx: &MergeContext<'_>,
    accounting: (&mut TrackedReservation, usize),
) -> DataFusionResult<bool> {
    let (k, rl) = key_count;
    let (split, max_groups) = split_and_cap;
    let (tracked, merge_base) = accounting;
    let stride = table.word_layout.stride;
    if let Some(inline) = &ctx.scatter_spec.inline_payload {
        let pure_k = k.mask_key(inline.key_mask);
        let h = pure_k.hash_key(ctx.store, ctx.hasher);
        if !split.matches(h) {
            return Ok(true);
        }
        let Some(slot) =
            try_probe_or_insert_bounded(table, pure_k, h, max_groups, ctx, tracked, merge_base)?
        else {
            return Ok(false);
        };
        let gw = &mut table.acc_words[slot * stride..(slot + 1) * stride];
        apply_inline_payload_words(
            gw,
            k.as_u128_raw(),
            rl,
            inline,
            ctx.aggs,
            &ctx.scatter_spec.agg_to_col,
            &table.word_layout,
        );
        return Ok(true);
    }
    let h = k.hash_key(ctx.store, ctx.hasher);
    if !split.matches(h) {
        return Ok(true);
    }
    let Some(slot) =
        try_probe_or_insert_bounded(table, k, h, max_groups, ctx, tracked, merge_base)?
    else {
        return Ok(false);
    };
    let num_aggs = ctx.aggs.len();
    if num_aggs == 1 && matches!(ctx.aggs[0], AggKind::CountStar) {
        table.acc_words[slot] = table.acc_words[slot].wrapping_add(rl);
    } else if num_aggs > 0 {
        let gw = &mut table.acc_words[slot * stride..(slot + 1) * stride];
        for (ai, kind) in ctx.aggs.iter().enumerate() {
            table
                .word_layout
                .update_from_scatter(gw, ai, kind, None, (0, rl), ctx.store);
        }
    }
    Ok(true)
}

/// Applies one decoded [`SpillPartitionItem`] matching `split` into `table`,
/// returning `Ok(false)` when the bounded group cap overflows.
///
/// # Errors
///
/// Propagates spill format validation, reservation, and dictionary decode errors.
fn fold_spill_item<K: GroupKey>(
    table: &mut MergeTable<K>,
    item: SpillPartitionItem<K>,
    split_and_cap: (SubSplitFilter, usize),
    ctx: &MergeContext<'_>,
    accounting: (&mut TrackedReservation, usize),
) -> DataFusionResult<bool> {
    let (split, max_groups) = split_and_cap;
    let (tracked, merge_base) = accounting;
    let MergeContext {
        aggs,
        scatter_spec,
        store,
        hasher,
        ..
    } = *ctx;
    let num_aggs = aggs.len();
    let stride = table.word_layout.stride;
    match item {
        SpillPartitionItem::Flushed(k, accs) => {
            let pure_k = k.mask_key(scatter_spec.key_mask());
            let h = pure_k.hash_key(store, hasher);
            if !split.matches(h) {
                return Ok(true);
            }
            let Some(slot) = try_probe_or_insert_bounded(
                table, pure_k, h, max_groups, ctx, tracked, merge_base,
            )?
            else {
                return Ok(false);
            };
            if num_aggs > 0 {
                let gw = &mut table.acc_words[slot * stride..(slot + 1) * stride];
                for (ai, kind) in aggs.iter().enumerate() {
                    if let Some(&acc) = accs.get(ai) {
                        table.word_layout.merge_slot(gw, ai, kind, acc, store);
                    }
                }
            }
            Ok(true)
        }
        SpillPartitionItem::KeyCount(k, rl) => {
            fold_spill_key_count_item(table, (k, rl), split_and_cap, ctx, (tracked, merge_base))
        }
        SpillPartitionItem::ScatterBlock(sp) => {
            if sp.cols.len() != scatter_spec.cols.len() {
                return Err(DataFusionError::Execution(format!(
                    "spill scatter block column count mismatch: expected {}, got {}",
                    scatter_spec.cols.len(),
                    sp.cols.len(),
                )));
            }
            if sp.cols.iter().any(|col| col.len() != sp.keys.len()) {
                return Err(DataFusionError::Execution(
                    "spill scatter block column length does not match key count".to_owned(),
                ));
            }
            for (i, &k) in sp.keys.iter().enumerate() {
                let h = k.hash_key(store, hasher);
                if !split.matches(h) {
                    continue;
                }
                let Some(slot) =
                    try_probe_or_insert_bounded(table, k, h, max_groups, ctx, tracked, merge_base)?
                else {
                    return Ok(false);
                };
                if num_aggs > 0 {
                    let gw = &mut table.acc_words[slot * stride..(slot + 1) * stride];
                    for (ai, kind) in aggs.iter().enumerate() {
                        let col = scatter_spec.agg_to_col[ai].map(|ci| &sp.cols[ci]);
                        table
                            .word_layout
                            .update_from_scatter(gw, ai, kind, col, (i, 1), store);
                    }
                }
            }
            Ok(true)
        }
    }
}

/// Streams spilled source runs for `part_idx` matching `split` into `table`,
/// returning `Ok(true)` if the bounded group cap overflowed.
///
/// # Errors
///
/// Propagates spill I/O, validation, cancellation, and reservation errors.
fn fold_spill_runs_subsplit<K: GroupKey>(
    table: &mut MergeTable<K>,
    part_idx: usize,
    spills: &[Arc<SealedSpillRun<K>>],
    split_and_cap: (SubSplitFilter, usize, Option<&CancellationToken>),
    ctx: &MergeContext<'_>,
    accounting: (&mut TrackedReservation, usize),
) -> DataFusionResult<bool> {
    if spills.is_empty() {
        return Ok(false);
    }
    let (split, max_groups, cancel) = split_and_cap;
    let (tracked, merge_base) = accounting;
    let refill_res = tracked.new_empty();
    let mut overflowed = false;
    for spill in spills {
        if overflowed {
            break;
        }
        spill.stream_partition(part_idx, ctx.aggs, cancel, Some(&refill_res), |item| {
            if overflowed {
                return Ok(false);
            }
            let cont =
                fold_spill_item(table, item, (split, max_groups), ctx, (tracked, merge_base))?;
            if !cont {
                overflowed = true;
            }
            Ok(cont)
        })?;
    }
    Ok(overflowed)
}

/// Pre-sizes an unallocated [`MergeTable`] to the bounded source-run row count.
fn reserve_subsplit_table_initial<K: GroupKey>(
    table: &mut MergeTable<K>,
    sources: &MergeSourceRuns<'_, K>,
    max_groups: usize,
    aggs: &[AggKind],
    tracked: &mut TrackedReservation,
    merge_base: usize,
) {
    if table.table.allocation_size() != 0 {
        return;
    }
    let spilled_rows: usize = sources
        .spills
        .iter()
        .map(|s| usize::try_from(s.partition_records(sources.part_idx)).unwrap_or(usize::MAX))
        .fold(0usize, usize::saturating_add);
    let total_source_rows: usize = sources.flushed.iter().map(|f| f.keys.len()).sum::<usize>()
        + sources
            .scattered
            .iter()
            .map(|s| s.keys.len())
            .sum::<usize>()
        + spilled_rows;
    let init_cap = total_source_rows.min(max_groups).max(1);
    let _ = table.try_reserve_initial(init_cap, aggs, tracked, merge_base);
}

/// Directly folds all source runs (`flushed`, `scattered`, and `spills`)
/// matching `split` into `executor.table`, recursively subdividing 8-way on
/// bounded group-capacity overflow.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if hash bits are exhausted
/// within the bounded capacity, or propagates cancellation, spill, and output
/// emission failures.
fn fold_source_runs_subsplit<K: GroupKey>(
    sources: MergeSourceRuns<'_, K>,
    split_and_cap: (SubSplitFilter, usize, Option<&CancellationToken>),
    executor: &mut LeafBucketExecutor<'_, '_, K>,
    row_scratch: &mut Vec<AccSlot>,
    ctx: &MergeContext<'_>,
    accounting: (&mut TrackedReservation, usize),
    callbacks: (
        &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
        &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ),
) -> DataFusionResult<()> {
    let (split, max_groups, cancel) = split_and_cap;
    let (tracked, retained_bytes) = accounting;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    executor.table.clear();
    let topk_bytes = executor.topk_bytes();
    let merge_base = retained_bytes.saturating_add(topk_bytes);
    reserve_subsplit_table_initial(
        executor.table,
        &sources,
        max_groups,
        ctx.aggs,
        tracked,
        merge_base,
    );

    let mut overflowed = fold_flushed_runs_subsplit(
        executor.table,
        sources.flushed,
        split_and_cap,
        ctx,
        (tracked, merge_base),
    )?;
    if !overflowed {
        overflowed = fold_scattered_runs_subsplit(
            executor.table,
            sources.scattered,
            split_and_cap,
            ctx,
            (tracked, merge_base),
        )?;
    }
    if !overflowed {
        overflowed = fold_spill_runs_subsplit(
            executor.table,
            sources.part_idx,
            sources.spills,
            split_and_cap,
            ctx,
            (tracked, merge_base),
        )?;
    }

    if overflowed {
        if !split.can_refine() {
            return Err(DataFusionError::ResourcesExhausted(
                "partition merge direct source-run fold exhausted hash bits within bounded group capacity"
                    .to_owned(),
            ));
        }
        record_direct_source_fold_pass(true);
        for sub in 0..8u64 {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            fold_source_runs_subsplit(
                sources,
                (split.refine_child(sub), max_groups, cancel),
                executor,
                row_scratch,
                ctx,
                (tracked, retained_bytes),
                callbacks,
            )?;
        }
        return Ok(());
    }

    record_direct_source_fold_pass(false);
    let merge_table_base = retained_bytes.saturating_add(executor.table.allocated_bytes());
    tracked.sync(merge_table_base.saturating_add(topk_bytes))?;
    if !executor.table.keys.is_empty() {
        executor.emit_current_table(
            row_scratch,
            ctx,
            tracked,
            retained_bytes,
            cancel,
            callbacks,
        )?;
    }
    Ok(())
}

/// Executes the single bounded source-run fold merge engine over one partition
/// `inp` with explicit bounded `max_groups` cap for deterministic subdivision
/// tests.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if cancellation fires, or if memory
/// reservation, key decoding, or batch construction fails.
#[cfg(test)]
pub(crate) fn execute_merge_partition_with_max_groups<K: GroupKey>(
    inp: PartitionInput<K>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    max_groups: usize,
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    execute_merge_partition_at_with_max_groups(
        (0, PartitionPlan::default_plan().radix_shift()),
        inp,
        ctx,
        tracked,
        max_groups,
        key_sort_val,
        decode_keys,
    )
}

/// Test entry point exercising the production [`execute_merge_partition_at`]
/// path for a specific `(part_idx, radix_shift)` pair.
///
/// # Errors
///
/// Propagates cancellation, memory-admission, decoding, or batch-build errors.
#[cfg(test)]
pub(crate) fn execute_merge_partition_at_with_max_groups<K: GroupKey>(
    (part_idx, radix_shift): (usize, u32),
    inp: PartitionInput<K>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    max_groups: usize,
    key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
    decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let mut scratch = MergeScratch::new(ctx.aggs.len());
    let mut reusable_table = MergeTable::<K>::new(ctx.aggs);
    tracked.sync_exact(scratch.allocated_bytes())?;
    let res = execute_merge_partition_at(
        part_idx,
        inp,
        ctx,
        tracked,
        MergeWorkerState {
            output: None,
            scratch: &mut scratch,
            reusable_table: &mut reusable_table,
            max_groups,
            radix_shift,
            cancel: None,
        },
        (key_sort_val, decode_keys),
    );
    drop(reusable_table);
    drop(scratch);
    if res.is_ok() {
        tracked.sync_exact(0)?;
    }
    res
}

/// Convenience entry point for single-partition merge tests (`part_idx = 0`).
#[cfg(test)]
fn execute_merge_partition_inner<K: GroupKey>(
    input: PartitionInput<K>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    state: MergeWorkerState<'_, K>,
    callbacks: (
        &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
        &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ),
) -> DataFusionResult<Vec<RecordBatch>> {
    execute_merge_partition_at(0, input, ctx, tracked, state, callbacks)
}

/// Core single-engine merge partition execution folding source runs directly
/// through [`fold_source_runs_subsplit`] into `state.reusable_table` with
/// bounded owner-region capacity and 8-way [`SubSplitFilter`] subdivision on
/// overflow.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if cancellation fires, or if memory
/// reservation, key decoding, or batch construction fails.
#[cfg(test)]
fn execute_merge_partition_at<K: GroupKey>(
    part_idx: usize,
    input: PartitionInput<K>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    state: MergeWorkerState<'_, K>,
    callbacks: (
        &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
        &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ),
) -> DataFusionResult<Vec<RecordBatch>> {
    execute_merge_partition_with_shared_topk(part_idx, input, ctx, tracked, state, None, callbacks)
}

/// Executes one partition fold using either a caller-retained stripe-shared
/// [`StreamingTopK`] slot (`Some`) or a partition-local [`StreamingTopK`] (`None`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if cancellation fires, or if memory
/// reservation, key decoding, or batch construction fails.
fn execute_merge_partition_with_shared_topk<'ctx, K: GroupKey>(
    part_idx: usize,
    input: PartitionInput<K>,
    ctx: &MergeContext<'ctx>,
    tracked: &mut TrackedReservation,
    state: MergeWorkerState<'_, K>,
    shared_topk: Option<&mut Option<StreamingTopK<'ctx, Option<K>>>>,
    callbacks: (
        &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
        &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ),
) -> DataFusionResult<Vec<RecordBatch>> {
    let MergeWorkerState {
        output,
        scratch,
        reusable_table,
        max_groups,
        radix_shift,
        cancel,
    } = state;
    let mut sources = MergeInput {
        input,
        ingest: ctx.ingest_res,
    };
    let inp = &mut sources.input;
    let (key_sort_val, decode_keys) = callbacks;
    let MergeContext { aggs, having, .. } = *ctx;
    let spilled_rows: usize = inp
        .spills
        .iter()
        .map(|s| usize::try_from(s.partition_records(part_idx)).unwrap_or(usize::MAX))
        .fold(0usize, usize::saturating_add);
    let total_rows: usize = inp.flushed.iter().map(|f| f.keys.len()).sum::<usize>()
        + inp.scattered.iter().map(|s| s.keys.len()).sum::<usize>()
        + spilled_rows;
    if total_rows == 0 && inp.null_acc.is_none() {
        return Ok(Vec::new());
    }

    // Finalize optional single-column `NULL` side accumulator (partition 0 only).
    let null_group: Option<Vec<AccSlot>> = inp
        .null_acc
        .take()
        .filter(|null_accs| matches_all_having(having, null_accs, aggs));

    reusable_table.clear();
    let executor_base = scratch
        .allocated_bytes()
        .saturating_add(reusable_table.allocated_bytes());
    let mut shared_topk = shared_topk;
    let borrowed_topk = shared_topk.as_mut().and_then(|slot| slot.take());
    let mut executor = LeafBucketExecutor::<K>::try_new(
        ctx,
        reusable_table,
        borrowed_topk,
        output,
        total_rows.saturating_add(usize::from(null_group.is_some())),
        tracked,
        executor_base,
    )?;

    if let Some(null_accs) = null_group {
        if let Some(heap) = executor.topk_heap.as_mut() {
            heap.push_candidate(
                None,
                &null_accs,
                |ci| key_sort_val(None, ci),
                tracked,
                scratch
                    .allocated_bytes()
                    .saturating_add(executor.table.allocated_bytes()),
            )?;
        } else {
            executor.emit(ctx, &[None], &null_accs, decode_keys)?;
        }
    }

    if total_rows > 0 {
        let retained = scratch.allocated_bytes();
        fold_source_runs_subsplit(
            MergeSourceRuns {
                part_idx,
                flushed: &inp.flushed,
                scattered: &inp.scattered,
                spills: &inp.spills,
            },
            (SubSplitFilter::root(radix_shift), max_groups, cancel),
            &mut executor,
            &mut scratch.row_scratch,
            ctx,
            (tracked, retained),
            (key_sort_val, decode_keys),
        )?;
    }
    drop(sources);

    let worker_end_bytes = scratch
        .allocated_bytes()
        .saturating_add(executor.table.allocated_bytes());
    if let Some(slot) = shared_topk {
        *slot = executor.topk_heap.take();
        let topk_bytes = slot.as_ref().map_or(0, StreamingTopK::allocated_bytes);
        tracked.sync_exact(topk_bytes.saturating_add(worker_end_bytes))?;
    } else if let Some(heap) = executor.topk_heap.take() {
        tracked.sync_exact(heap.allocated_bytes().saturating_add(worker_end_bytes))?;
        let (top_keys, top_accs) = heap.finish(tracked, worker_end_bytes)?;
        executor.emit(ctx, &top_keys, &top_accs, decode_keys)?;
        tracked.sync_exact(worker_end_bytes)?;
    } else {
        tracked.sync_exact(worker_end_bytes)?;
    }
    Ok(executor.out_batches)
}

/// Drains `0..owners - 1` empty stripes in the merge-grant settlement test,
/// verifying each leaves `grant.charged_bytes() == 0`.
///
/// # Panics
///
/// Panics if an empty stripe emits batches or retains a charge.
#[cfg(test)]
fn drain_empty_settlement_stripes(
    parts: &[PartitionSlot<u64>],
    admission: &MergeAdmission,
    ctx: &MergeContext<'_>,
    pool: &Arc<dyn MemoryPool>,
    plan: PartitionPlan,
    owners: usize,
) {
    for p in 0..owners - 1 {
        let grant = admission.worker().expect("empty worker");
        let mut output = MemoryConsumer::new("empty").register(pool);
        let batches = run_merge_parts(
            parts,
            MergePartSlice {
                batches: &[(
                    u32::try_from(p).expect("p fits u32"),
                    u32::try_from(p + 1).expect("p+1 fits u32"),
                )],
                out_part: 0,
                num_out_parts: 1,
                grant: &grant,
                plan,
                selector_rows: admission.selector_rows,
            },
            ctx,
            &mut output,
            None,
            |_, _| unreachable!(),
            |_| unreachable!(),
        )
        .expect("empty stripe");
        assert!(batches.is_empty());
        assert_eq!(grant.charged_bytes(), 0);
    }
}

/// Runs one merge-grant settlement case (`owners` stripes, optional decode failure).
///
/// # Panics
///
/// Panics if working memory is uncharged, double-charged, or leaked on drop.
#[cfg(test)]
fn run_merge_grant_settlement_case(
    ctx: &MergeContext<'_>,
    aggs: &[AggKind],
    owners: usize,
    fail: bool,
) {
    use super::key_layout::FixedKeySchema;
    use arrow::array::Int64Array;
    use arrow::datatypes::DataType;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let plan = PartitionPlan::with_bits(5);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8192));
    let mut data = IngestPartitions::FixedU64 {
        schema: FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false).expect("key"),
        parts: (0..owners)
            .map(|p| {
                Mutex::new((p == owners - 1).then(|| PartitionInput {
                    flushed: vec![FlushedPart {
                        keys: vec![7],
                        accs: vec![AccSlot { lo: 1, hi: 0 }],
                        depot: None,
                    }],
                    ..Default::default()
                }))
            })
            .collect(),
    };
    let admission = MergeAdmission::acquire(&mut data, aggs, None, &pool, owners).expect("grant");
    let IngestPartitions::FixedU64 { parts, .. } = data else {
        unreachable!()
    };
    drain_empty_settlement_stripes(&parts, &admission, ctx, &pool, plan, owners);
    let grant = admission.worker().expect("worker");
    let admitted = grant.admitted_bytes();
    assert!(admitted > 0 && admitted <= 4096);
    assert_eq!(grant.owner_share().bytes(), admitted);
    let mut output = MemoryConsumer::new("output").register(&pool);
    let result = run_merge_parts(
        &parts,
        MergePartSlice {
            batches: &[(
                u32::try_from(owners - 1).expect("owners-1 fits u32"),
                u32::try_from(owners).expect("owners fits u32"),
            )],
            out_part: 0,
            num_out_parts: 1,
            grant: &grant,
            plan,
            selector_rows: admission.selector_rows,
        },
        ctx,
        &mut output,
        None,
        |_, _| BorrowedSortVal::I64(None),
        |keys| {
            assert!(grant.charged_bytes() > size_of::<AccSlot>());
            assert!(pool.reserved() > admitted);
            if fail {
                return Err(DataFusionError::Execution("decode refused".into()));
            }
            Ok(vec![Arc::new(Int64Array::from_iter(
                keys.iter().map(|k| k.map(u64::cast_signed)),
            ))])
        },
    );
    assert_eq!(grant.charged_bytes(), 0);
    drop(grant);
    if fail {
        assert!(
            result
                .expect_err("decode failure")
                .to_string()
                .contains("decode refused")
        );
    } else {
        let mut retained = RetainedBatches::from_parts(result.expect("merge"), Vec::new());
        let batch = retained.pop_next().expect("one group");
        assert_eq!(batch.num_rows(), 1);
        assert_eq!(
            batch.column(1).as_ref(),
            &Int64Array::from(vec![1]) as &dyn arrow::array::Array
        );
        assert_eq!(pool.reserved(), batch.get_array_memory_size());
        assert!(retained.pop_next().is_none());
        assert_eq!(pool.reserved(), batch.get_array_memory_size());
        drop(batch);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Exercises production admission and worker accounting at the decode boundary.
///
/// # Panics
///
/// Panics if working memory is uncharged, charged twice, or survives the worker.
#[cfg(test)]
pub(crate) fn assert_merge_grant_settlement() {
    use arrow::datatypes::{DataType, Field, Schema};

    let aggs = [AggKind::CountStar];
    let scatter = ScatterSpec::build(&aggs);
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("n", DataType::Int64, false),
    ]));
    let store = StrStore::new(&[], &[]);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let ingest_res = IngestReservationPool::default();
    let ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &scatter,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store: &store,
        hasher: &hasher,
        output_schema: &schema,
        ingest_res: &ingest_res,
    };
    for (owners, fail) in [(1, false), (1, true), (32, false)] {
        run_merge_grant_settlement_case(&ctx, &aggs, owners, fail);
    }
}

#[cfg(test)]
mod tests;
