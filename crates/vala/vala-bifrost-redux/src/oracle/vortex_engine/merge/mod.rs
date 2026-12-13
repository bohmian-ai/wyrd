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
use tokio_util::sync::CancellationToken;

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
    /// Largest physical input across all leaves of any one selector.
    selector_rows: usize,
    /// Independent physical bound for the composite empty-string selector.
    empty_selector_rows: usize,
    /// Contiguous `[start, end)` partition batches packed by actual partition
    /// byte weights within the available merge memory budget.
    batches: Vec<(u32, u32)>,
    /// Shared lifecycle state tracking unstarted owners, drain, or abort.
    state: Mutex<MergeAdmissionState>,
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
        let mut selector_rows = 0;
        let mut empty_selector_rows = 0;
        let bytes = match data {
            IngestPartitions::Empty { .. } | IngestPartitions::Locked { .. } => 0,
            IngestPartitions::FixedU32 { parts, .. } => lane_bytes(
                parts,
                &mut populated,
                &mut part_bytes,
                aggs,
                top,
                &mut selector_rows,
            ),
            IngestPartitions::FixedU64 { parts, .. } => lane_bytes(
                parts,
                &mut populated,
                &mut part_bytes,
                aggs,
                top,
                &mut selector_rows,
            ),
            IngestPartitions::FixedU128 { parts, .. } => lane_bytes(
                parts,
                &mut populated,
                &mut part_bytes,
                aggs,
                top,
                &mut selector_rows,
            ),
            IngestPartitions::GermanStr { parts, .. }
            | IngestPartitions::RowBytes { parts, .. } => lane_bytes(
                parts,
                &mut populated,
                &mut part_bytes,
                aggs,
                top,
                &mut selector_rows,
            ),
            IngestPartitions::FixedPlusStr { lanes, .. } => match lanes {
                FixedPlusStrPartitions::U64 { main, empty_str } => lane_bytes(
                    main,
                    &mut populated,
                    &mut part_bytes,
                    aggs,
                    top,
                    &mut selector_rows,
                )
                .max(lane_bytes(
                    empty_str,
                    &mut populated,
                    &mut part_bytes,
                    aggs,
                    top,
                    &mut empty_selector_rows,
                )),
                FixedPlusStrPartitions::U128 { main, empty_str } => lane_bytes(
                    main,
                    &mut populated,
                    &mut part_bytes,
                    aggs,
                    top,
                    &mut selector_rows,
                )
                .max(lane_bytes(
                    empty_str,
                    &mut populated,
                    &mut part_bytes,
                    aggs,
                    top,
                    &mut empty_selector_rows,
                )),
            },
        };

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
        let requested = (bytes.saturating_add(7) & !7).saturating_mul(active_stripes);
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

/// Counts physical keys and records actual per-partition byte weights without
/// replaying source rows or locking unpublished slots.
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
    let mut rows = 0;
    for (index, slot) in parts.iter_mut().enumerate() {
        let Some(input) = slot
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        else {
            continue;
        };
        let count = input_rows(index, input);
        populated[index % populated.len()] |= count > 0;
        if count > 0 {
            let bounded = top.map(|spec| spec.bounded(count));
            let est = working_bytes::<K>(count, aggs, bounded.as_deref()) as u64;
            part_bytes[index] = part_bytes[index].max(est);
        }
        rows = rows.max(count);
    }
    *selector_rows = rows;
    if rows == 0 {
        return 0;
    }
    let bounded = top.map(|spec| spec.bounded(rows));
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

/// Charges only worker state to the phase. Emitted arrays outlive that phase.
///
/// # Errors
///
/// Propagates admission, cancellation, decoding and output failures.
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
            if out_part != 0 {
                return Ok(Vec::new());
            }
            if ingest.total_rows == 0 && mode == AggregateOutputMode::Partial {
                return Ok(Vec::new());
            }
            if !matches_all_having(having, accs, aggs) {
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
        IngestPartitions::FixedU32 { schema, parts } => run_merge_parts(
            parts,
            main_lane(),
            &ctx,
            output,
            cancel,
            |k_opt, ci| match k_opt {
                Some(k) => schema.borrowed_sort_val(u128::from(k), ci),
                None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
            },
            |ks| Ok(schema.decode_keys_opt(ks)),
        ),
        IngestPartitions::FixedU64 { schema, parts } => run_merge_parts(
            parts,
            main_lane(),
            &ctx,
            output,
            cancel,
            |k_opt, ci| match k_opt {
                Some(k) => schema.borrowed_sort_val(u128::from(k), ci),
                None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
            },
            |ks| Ok(schema.decode_keys_opt(ks)),
        ),
        IngestPartitions::FixedU128 { schema, parts } => run_merge_parts(
            parts,
            main_lane(),
            &ctx,
            output,
            cancel,
            |k_opt, ci| match k_opt {
                Some(k) => schema.borrowed_sort_val(k, ci),
                None => null_fixed_borrowed_sort_val(&schema.cols[ci].data_type),
            },
            |ks| Ok(schema.decode_keys_opt(ks)),
        ),
        IngestPartitions::GermanStr { schema, parts } => run_merge_parts(
            parts,
            main_lane(),
            &ctx,
            output,
            cancel,
            |k_opt, _| BorrowedSortVal::German(k_opt.map_or(GermanStr::NULL, |k| k.str)),
            |ks| {
                let raw: Vec<GermanStr> = ks
                    .iter()
                    .map(|h| h.map_or(GermanStr::NULL, |v| v.str))
                    .collect();
                Ok(vec![schema.decode_keys(&raw, &store)?])
            },
        ),
        IngestPartitions::RowBytes { schema, parts } => run_merge_parts(
            parts,
            main_lane(),
            &ctx,
            output,
            cancel,
            |k_opt, _| BorrowedSortVal::German(k_opt.map_or(GermanStr::NULL, |k| k.str)),
            |ks| {
                let raw: Vec<GermanStr> = ks
                    .iter()
                    .map(|h| h.map_or(GermanStr::NULL, |v| v.str))
                    .collect();
                schema.decode_keys(&raw, &store)
            },
        ),
        IngestPartitions::FixedPlusStr { schema, lanes } => match lanes {
            FixedPlusStrPartitions::U64 { main, empty_str } => {
                let mut all_batches = run_merge_parts(
                    main,
                    main_lane(),
                    &ctx,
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
                        let sk: Vec<GermanStr> =
                            ks.iter().map(|k| k.expect("non-null").str).collect();
                        schema.decode_keys(&fk, &sk, &store)
                    },
                )?;
                let mut empty_batches = run_merge_parts(
                    empty_str,
                    empty(),
                    &ctx,
                    output,
                    cancel,
                    |k_opt, ci| {
                        let fixed =
                            u128::from(k_opt.expect("FixedPlusStr empty_str never uses null side"));
                        match schema.output_order[ci] {
                            FixedPlusStrOutputSlot::Fixed(fi) => {
                                schema.fixed_schema.borrowed_sort_val(fixed, fi)
                            }
                            FixedPlusStrOutputSlot::Str => BorrowedSortVal::Slice(Some(b"")),
                        }
                    },
                    |ks| {
                        let fk: Vec<u128> = ks
                            .iter()
                            .map(|k| u128::from(k.expect("non-null")))
                            .collect();
                        let sk = vec![GermanStr::EMPTY; fk.len()];
                        schema.decode_keys(&fk, &sk, &store)
                    },
                )?;
                all_batches.append(&mut empty_batches);
                Ok(all_batches)
            }
            FixedPlusStrPartitions::U128 { main, empty_str } => {
                let mut all_batches = run_merge_parts(
                    main,
                    main_lane(),
                    &ctx,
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
                        schema.decode_keys(&fk, &sk, &store)
                    },
                )?;
                let mut empty_batches = run_merge_parts(
                    empty_str,
                    empty(),
                    &ctx,
                    output,
                    cancel,
                    |k_opt, ci| {
                        let fixed = k_opt.expect("FixedPlusStr empty_str never uses null side");
                        match schema.output_order[ci] {
                            FixedPlusStrOutputSlot::Fixed(fi) => {
                                schema.fixed_schema.borrowed_sort_val(fixed, fi)
                            }
                            FixedPlusStrOutputSlot::Str => BorrowedSortVal::Slice(Some(b"")),
                        }
                    },
                    |ks| {
                        let fk: Vec<u128> = ks.iter().map(|k| k.expect("non-null")).collect();
                        let sk = vec![GermanStr::EMPTY; fk.len()];
                        schema.decode_keys(&fk, &sk, &store)
                    },
                )?;
                all_batches.append(&mut empty_batches);
                Ok(all_batches)
            }
        },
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

/// Runs the bounded source-run fold merge stage across all `part_indices` owned
/// by one output partition, reusing one [`MergeScratch`] and one [`MergeTable`]
/// across partitions to eliminate allocator churn.
///
/// # Errors
///
/// Propagates cancellation, allocation, slot acquisition and output errors.
///
/// # Panics
///
/// Panics if the plan assigns a partition outside the ingest slots.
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
    /// Maximum physical selector row bound.
    selector_rows: usize,
}

/// Folds every planned merge batch belonging to `part_slice.out_part`
/// strictly batch-by-batch, releasing each batch's merge table and scratch
/// before starting the next batch.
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
    let MergePartSlice {
        batches,
        out_part,
        num_out_parts,
        grant,
        plan,
        selector_rows,
    } = part_slice;
    if selector_rows == 0 {
        for &(batch_start, batch_end) in batches {
            for p in (batch_start as usize..batch_end as usize)
                .filter(|&p| p % num_out_parts == out_part)
            {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if let Some(input) = take_slot(&parts[p])? {
                    drop(MergeInput {
                        input,
                        ingest: ctx.ingest_res,
                    });
                }
            }
        }
        return Ok(Vec::new());
    }
    let bounded = ctx.top_k.map(|spec| spec.bounded(selector_rows));
    let ctx = &MergeContext {
        top_k: bounded.as_deref(),
        ..*ctx
    };
    let owner_region_bytes = grant.owner_share().bytes();
    let max_groups =
        owner_region_max_groups::<K>(ctx.aggs, owner_region_bytes, ctx.top_k).ok_or_else(|| {
            DataFusionError::ResourcesExhausted(format!(
                "partition merge owner region ({owner_region_bytes} bytes) cannot fit a single group"
            ))
        })?;
    let root_split = plan.root_sub_split();
    let mut out = Vec::new();

    // Execute planned merge batches strictly batch-by-batch, dropping and
    // releasing each batch's merge table, scratch, and reservation back to
    // the grant before starting the next batch.
    for &(batch_start, batch_end) in batches {
        let mut batch_inputs = (batch_start as usize..batch_end as usize)
            .filter(|&p| p % num_out_parts == out_part)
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
            continue;
        };
        let mut tracked = TrackedReservation::within_grant(Arc::clone(grant));
        tracked.sync_exact(
            ctx.aggs
                .len()
                .saturating_mul(size_of::<AccSlot>())
                .saturating_add(MergeTable::<K>::estimate_capacity_bytes(0, ctx.aggs)),
        )?;
        let mut scratch = MergeScratch::new(ctx.aggs.len());
        let mut reusable_table = MergeTable::<K>::new(ctx.aggs);
        for item in std::iter::once(Ok(first)).chain(batch_inputs) {
            let (part_idx, mut source) = item?;
            let inp = std::mem::take(&mut source.input);
            // Later partitions may be larger. Reserve the fitted table once per
            // batch so rehashing never needs a second table beside the admitted one.
            if reusable_table.table.allocation_size() == 0
                && (!inp.flushed.is_empty() || !inp.scattered.is_empty() || !inp.spills.is_empty())
            {
                reusable_table.try_reserve_initial(
                    max_groups,
                    ctx.aggs,
                    &mut tracked,
                    scratch.allocated_bytes(),
                );
            }
            let mut batch_out = execute_merge_partition_at(
                part_idx,
                inp,
                ctx,
                &mut tracked,
                MergeWorkerState {
                    output: Some(output),
                    scratch: &mut scratch,
                    reusable_table: &mut reusable_table,
                    max_groups,
                    radix_shift: root_split.base_shift,
                    cancel,
                },
                (&key_sort_val, &decode_keys),
            )?;
            out.append(&mut batch_out);
        }
        drop(reusable_table);
        drop(scratch);
        tracked.sync_exact(0)?;
    }
    Ok(out)
}

/// Retained per-partition fold executor borrowing the worker's reusable
/// [`MergeTable`] and owning the optional [`StreamingTopK`] heap and output batches.
struct LeafBucketExecutor<'a, 't, K: GroupKey> {
    /// Reusable L2-resident hash table cleared per leaf fold and retained across partitions.
    table: &'t mut MergeTable<K>,
    /// Optional local Top-K selector fed across all leaf folds.
    topk_heap: Option<StreamingTopK<'a, Option<K>>>,
    /// Accumulated output batches when Top-K is inactive.
    out_batches: Vec<RecordBatch>,
    /// Independent output charge, absent for direct table tests.
    output: Option<&'t mut MemoryReservation>,
}

impl<'a, 't, K: GroupKey> LeafBucketExecutor<'a, 't, K> {
    /// Creates a new [`LeafBucketExecutor`] borrowing `table` for `ctx`,
    /// pre-admitting any initial [`StreamingTopK`] heap capacity against
    /// `tracked` before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving initial
    /// Top-K heap capacity exceeds the task memory pool limit.
    fn try_new(
        ctx: &MergeContext<'a>,
        table: &'t mut MergeTable<K>,
        output: Option<&'t mut MemoryReservation>,
        input_rows: usize,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<Self> {
        let topk_heap = ctx
            .top_k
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
            .transpose()?;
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
        let batches = emit_admitted(
            self.output.as_deref(),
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
        )?;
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
        if let Some(heap) = self.topk_heap.as_mut() {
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
        } else if having.is_empty() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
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
            let mut opt_keys: Vec<Option<K>> = Vec::with_capacity(num_groups);
            let mut unpacked: Vec<AccSlot> =
                Vec::with_capacity(num_groups.saturating_mul(aggs.len()));
            for (gi, &k) in self.table.keys.iter().enumerate() {
                if gi.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                opt_keys.push(Some(k));
                let gw = if stride > 0 {
                    &self.table.acc_words[gi * stride..(gi + 1) * stride]
                } else {
                    &[]
                };
                self.table.word_layout.unpack_group(gw, aggs, row_scratch);
                unpacked.extend_from_slice(row_scratch);
            }
            let unpacked_bytes = opt_keys.capacity() * size_of::<Option<K>>()
                + unpacked.capacity() * size_of::<AccSlot>();
            tracked.sync(merge_table_base.saturating_add(unpacked_bytes))?;
            self.emit(ctx, &opt_keys, &unpacked, decode_keys)?;
            drop(opt_keys);
            drop(unpacked);
            tracked.sync(merge_table_base)?;
        } else {
            let num_groups = self.table.keys.len();
            let worst_kept_bytes = num_groups
                .saturating_mul(size_of::<Option<K>>())
                .saturating_add(
                    num_groups
                        .saturating_mul(aggs.len())
                        .saturating_mul(size_of::<AccSlot>()),
                );
            tracked.sync(merge_table_base.saturating_add(worst_kept_bytes))?;
            let mut kept_keys: Vec<Option<K>> = Vec::with_capacity(num_groups);
            let mut kept_accs: Vec<AccSlot> =
                Vec::with_capacity(num_groups.saturating_mul(aggs.len()));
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
                if matches_all_having(having, row_scratch, aggs) {
                    kept_keys.push(Some(k));
                    kept_accs.extend_from_slice(row_scratch);
                }
            }
            let kept_bytes = kept_keys.capacity() * size_of::<Option<K>>()
                + kept_accs.capacity() * size_of::<AccSlot>();
            tracked.sync(merge_table_base.saturating_add(kept_bytes))?;
            if !kept_keys.is_empty() {
                self.emit(ctx, &kept_keys, &kept_accs, decode_keys)?;
            }
            drop(kept_keys);
            drop(kept_accs);
            tracked.sync(merge_table_base)?;
        }
        Ok(())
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
        let keys_ref: &[K] = &table.keys;
        let hashes_ref: &[u64] = &table.hashes;
        let found = if K::CHEAP_REHASH {
            table.table.find(th, |&slot| {
                keys_ref[slot as usize].eq_key(pure_k, ctx.store)
            })
        } else {
            table.table.find(th, |&slot| {
                let s = slot as usize;
                hashes_ref[s] == h && keys_ref[s].eq_key(pure_k, ctx.store)
            })
        };
        return Ok(found.map(|&slot| slot as usize));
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

/// Folds source `inp_flushed` and `inp_scattered` chunks (both zero-column and
/// non-zero-column aggregate specs) matching `split` directly into
/// `executor.table` (bounded to `max_groups`), refining `split` 8-way and
/// rereading the same source runs on overflow without allocating or scattering
/// destination key slabs.
///
/// Polls `cancel` at entry, every 4,096 scanned source records, and before each
/// recursive subdivision. Returns [`DataFusionError::ResourcesExhausted`] if
/// hash bits are exhausted without fitting within `max_groups`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] on memory-pool or hash-bit
/// exhaustion, or a [`DataFusionError`] if key decoding or output batch
/// construction fails.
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
    let MergeSourceRuns {
        part_idx,
        flushed: inp_flushed,
        scattered: inp_scattered,
        spills: inp_spills,
    } = sources;
    let (split, max_groups, cancel) = split_and_cap;
    let (tracked, retained_bytes) = accounting;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let MergeContext {
        aggs,
        scatter_spec,
        store,
        hasher,
        ..
    } = *ctx;
    let num_aggs = aggs.len();
    let key_mask = scatter_spec.key_mask();

    executor.table.clear();
    let topk_bytes = executor.topk_bytes();
    let merge_base = retained_bytes.saturating_add(topk_bytes);
    if executor.table.table.allocation_size() == 0 {
        let spilled_rows: usize = inp_spills
            .iter()
            .map(|s| usize::try_from(s.partition_records(part_idx)).unwrap_or(usize::MAX))
            .fold(0usize, usize::saturating_add);
        let total_source_rows: usize = inp_flushed.iter().map(|f| f.keys.len()).sum::<usize>()
            + inp_scattered.iter().map(|s| s.keys.len()).sum::<usize>()
            + spilled_rows;
        let init_cap = total_source_rows.min(max_groups).max(1);
        let _ = executor
            .table
            .try_reserve_initial(init_cap, aggs, tracked, merge_base);
    }

    let stride = executor.table.word_layout.stride;
    let mut overflowed = false;
    let mut scanned = 0usize;

    'flushed: for chunk in inp_flushed {
        for (i, &k) in chunk.keys.iter().enumerate() {
            if scanned.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            scanned = scanned.wrapping_add(1);
            let pure_k = k.mask_key(key_mask);
            let h = pure_k.hash_key(store, hasher);
            if !split.matches(h) {
                continue;
            }
            let Some(slot) = try_probe_or_insert_bounded(
                executor.table,
                pure_k,
                h,
                max_groups,
                ctx,
                tracked,
                merge_base,
            )?
            else {
                overflowed = true;
                break 'flushed;
            };
            if num_aggs > 0 {
                let gw = &mut executor.table.acc_words[slot * stride..(slot + 1) * stride];
                let src_base = i * num_aggs;
                for (ai, kind) in aggs.iter().enumerate() {
                    executor.table.word_layout.merge_slot(
                        gw,
                        ai,
                        kind,
                        chunk.accs[src_base + ai],
                        store,
                    );
                }
            }
        }
    }

    if !overflowed {
        if let Some(inline) = &scatter_spec.inline_payload {
            let agg_to_col = &scatter_spec.agg_to_col;
            'inline_scan: for sp in inp_scattered {
                for &k in &sp.keys {
                    if scanned.is_multiple_of(4_096)
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    scanned = scanned.wrapping_add(1);
                    let pure_k = k.mask_key(inline.key_mask);
                    let h = pure_k.hash_key(store, hasher);
                    if !split.matches(h) {
                        continue;
                    }
                    let Some(slot) = try_probe_or_insert_bounded(
                        executor.table,
                        pure_k,
                        h,
                        max_groups,
                        ctx,
                        tracked,
                        merge_base,
                    )?
                    else {
                        overflowed = true;
                        break 'inline_scan;
                    };
                    let gw = &mut executor.table.acc_words[slot * stride..(slot + 1) * stride];
                    apply_inline_payload_words(
                        gw,
                        k.as_u128_raw(),
                        1,
                        inline,
                        aggs,
                        agg_to_col,
                        &executor.table.word_layout,
                    );
                }
            }
        } else if num_aggs == 1 && matches!(aggs[0], AggKind::CountStar) {
            'count_star_scan: for sp in inp_scattered {
                let has_rle = !sp.run_lens.is_empty();
                for (i, &k) in sp.keys.iter().enumerate() {
                    if scanned.is_multiple_of(4_096)
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    scanned = scanned.wrapping_add(1);
                    let h = k.hash_key(store, hasher);
                    if !split.matches(h) {
                        continue;
                    }
                    let Some(slot) = try_probe_or_insert_bounded(
                        executor.table,
                        k,
                        h,
                        max_groups,
                        ctx,
                        tracked,
                        merge_base,
                    )?
                    else {
                        overflowed = true;
                        break 'count_star_scan;
                    };
                    let rl = if has_rle {
                        u64::from(sp.run_lens[i])
                    } else {
                        1
                    };
                    executor.table.acc_words[slot] =
                        executor.table.acc_words[slot].wrapping_add(rl);
                }
            }
        } else {
            'generic_scan: for sp in inp_scattered {
                let has_rle = !sp.run_lens.is_empty();
                for (i, &k) in sp.keys.iter().enumerate() {
                    if scanned.is_multiple_of(4_096)
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    scanned = scanned.wrapping_add(1);
                    let h = k.hash_key(store, hasher);
                    if !split.matches(h) {
                        continue;
                    }
                    let Some(slot) = try_probe_or_insert_bounded(
                        executor.table,
                        k,
                        h,
                        max_groups,
                        ctx,
                        tracked,
                        merge_base,
                    )?
                    else {
                        overflowed = true;
                        break 'generic_scan;
                    };
                    if num_aggs > 0 {
                        let rl = if has_rle {
                            u64::from(sp.run_lens[i])
                        } else {
                            1
                        };
                        let gw = &mut executor.table.acc_words[slot * stride..(slot + 1) * stride];
                        for (ai, kind) in aggs.iter().enumerate() {
                            let col = scatter_spec.agg_to_col[ai].map(|ci| &sp.cols[ci]);
                            executor.table.word_layout.update_from_scatter(
                                gw,
                                ai,
                                kind,
                                col,
                                (i, rl),
                                store,
                            );
                        }
                    }
                }
            }
        }
    }

    if !overflowed && !inp_spills.is_empty() {
        let refill_res = tracked.new_empty();
        for spill in inp_spills {
            if overflowed {
                break;
            }
            spill.stream_partition(part_idx, aggs, cancel, Some(&refill_res), |item| {
                if overflowed {
                    return Ok(false);
                }
                match item {
                    SpillPartitionItem::Flushed(k, accs) => {
                        let pure_k = k.mask_key(key_mask);
                        let h = pure_k.hash_key(store, hasher);
                        if !split.matches(h) {
                            return Ok(true);
                        }
                        let Some(slot) = try_probe_or_insert_bounded(
                            executor.table,
                            pure_k,
                            h,
                            max_groups,
                            ctx,
                            tracked,
                            merge_base,
                        )?
                        else {
                            overflowed = true;
                            return Ok(false);
                        };
                        if num_aggs > 0 {
                            let gw =
                                &mut executor.table.acc_words[slot * stride..(slot + 1) * stride];
                            for (ai, kind) in aggs.iter().enumerate() {
                                if let Some(&acc) = accs.get(ai) {
                                    executor
                                        .table
                                        .word_layout
                                        .merge_slot(gw, ai, kind, acc, store);
                                }
                            }
                        }
                    }
                    SpillPartitionItem::KeyCount(k, rl) => {
                        if let Some(inline) = &scatter_spec.inline_payload {
                            let pure_k = k.mask_key(inline.key_mask);
                            let h = pure_k.hash_key(store, hasher);
                            if !split.matches(h) {
                                return Ok(true);
                            }
                            let Some(slot) = try_probe_or_insert_bounded(
                                executor.table,
                                pure_k,
                                h,
                                max_groups,
                                ctx,
                                tracked,
                                merge_base,
                            )?
                            else {
                                overflowed = true;
                                return Ok(false);
                            };
                            let gw =
                                &mut executor.table.acc_words[slot * stride..(slot + 1) * stride];
                            apply_inline_payload_words(
                                gw,
                                k.as_u128_raw(),
                                rl,
                                inline,
                                aggs,
                                &scatter_spec.agg_to_col,
                                &executor.table.word_layout,
                            );
                        } else {
                            let h = k.hash_key(store, hasher);
                            if !split.matches(h) {
                                return Ok(true);
                            }
                            let Some(slot) = try_probe_or_insert_bounded(
                                executor.table,
                                k,
                                h,
                                max_groups,
                                ctx,
                                tracked,
                                merge_base,
                            )?
                            else {
                                overflowed = true;
                                return Ok(false);
                            };
                            if num_aggs > 0 {
                                if num_aggs == 1 && matches!(aggs[0], AggKind::CountStar) {
                                    executor.table.acc_words[slot] =
                                        executor.table.acc_words[slot].wrapping_add(rl);
                                } else {
                                    let gw = &mut executor.table.acc_words
                                        [slot * stride..(slot + 1) * stride];
                                    for (ai, kind) in aggs.iter().enumerate() {
                                        executor.table.word_layout.update_from_scatter(
                                            gw,
                                            ai,
                                            kind,
                                            None,
                                            (0, rl),
                                            store,
                                        );
                                    }
                                }
                            }
                        }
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
                                "spill scatter block column length does not match key count"
                                    .to_owned(),
                            ));
                        }
                        for (i, &k) in sp.keys.iter().enumerate() {
                            let h = k.hash_key(store, hasher);
                            if !split.matches(h) {
                                continue;
                            }
                            let Some(slot) = try_probe_or_insert_bounded(
                                executor.table,
                                k,
                                h,
                                max_groups,
                                ctx,
                                tracked,
                                merge_base,
                            )?
                            else {
                                overflowed = true;
                                return Ok(false);
                            };
                            if num_aggs > 0 {
                                let gw = &mut executor.table.acc_words
                                    [slot * stride..(slot + 1) * stride];
                                for (ai, kind) in aggs.iter().enumerate() {
                                    let col = scatter_spec.agg_to_col[ai].map(|ci| &sp.cols[ci]);
                                    executor.table.word_layout.update_from_scatter(
                                        gw,
                                        ai,
                                        kind,
                                        col,
                                        (i, 1),
                                        store,
                                    );
                                }
                            }
                        }
                    }
                }
                Ok(true)
            })?;
        }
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
    let mut executor = LeafBucketExecutor::<K>::try_new(
        ctx,
        reusable_table,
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
    if let Some(heap) = executor.topk_heap.take() {
        tracked.sync_exact(heap.allocated_bytes().saturating_add(worker_end_bytes))?;
        let (top_keys, top_accs) = heap.finish(tracked, worker_end_bytes)?;
        executor.emit(ctx, &top_keys, &top_accs, decode_keys)?;
        tracked.sync_exact(worker_end_bytes)?;
    } else {
        tracked.sync_exact(worker_end_bytes)?;
    }
    Ok(executor.out_batches)
}

/// Exercises production admission and worker accounting at the decode boundary.
///
/// # Panics
///
/// Panics if working memory is uncharged, charged twice, or survives the worker.
#[cfg(test)]
pub(crate) fn assert_merge_grant_settlement() {
    use super::key_layout::FixedKeySchema;
    use arrow::array::Int64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::execution::memory_pool::GreedyMemoryPool;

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
        let plan = PartitionPlan::with_bits(5);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8192));
        let mut data = IngestPartitions::FixedU64 {
            schema: FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
                .expect("key"),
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
        let admission =
            MergeAdmission::acquire(&mut data, &aggs, None, &pool, owners).expect("grant");
        let IngestPartitions::FixedU64 { parts, .. } = data else {
            unreachable!()
        };
        for p in 0..owners - 1 {
            let grant = admission.worker().expect("empty worker");
            let mut output = MemoryConsumer::new("empty").register(&pool);
            let batches = run_merge_parts(
                &parts,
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
                &ctx,
                &mut output,
                None,
                |_, _| unreachable!(),
                |_| unreachable!(),
            )
            .expect("empty stripe");
            assert!(batches.is_empty());
            assert_eq!(grant.charged_bytes(), 0);
        }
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
            &ctx,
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
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use arrow::array::{Array as _, Float64Array, Int64Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool, UnboundedMemoryPool};

    use super::*;
    use crate::oracle::memory::OwnerRegionShare;
    use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use crate::oracle::vortex_engine::key_layout::{FixedKeySchema, KeyLayout};
    use crate::oracle::vortex_engine::top_k::{TopKSortCol, TopKSpec};

    /// Consuming one output returns its lists and column layout immediately,
    /// leaving space for the next output while outer slots stay live.
    #[test]
    fn successive_outputs_release_partition_backing() {
        use super::super::agg_state::TypedScatterCol;
        let limit = 1 << 20;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        {
            let aggs = [AggKind::Sum {
                proj_col: 1,
                input_type: DataType::Int64,
                output_type: DataType::Int64,
                input_nullable: false,
            }];
            let scatter = ScatterSpec::build(&aggs);
            let schema = Arc::new(Schema::new(vec![
                Field::new("k", DataType::Int64, false),
                Field::new("s", DataType::Int64, true),
            ]));
            let mut parts = Vec::new();
            let mut backing = Vec::new();
            for key in [1_u64, 2, 0] {
                let mut input = PartitionInput {
                    flushed: Vec::with_capacity(4),
                    scattered: Vec::with_capacity(4),
                    spills: Vec::new(),
                    null_acc: None,
                };
                let mut bytes =
                    4 * (size_of::<FlushedPart<u64>>() + size_of::<PartitionScatter<u64>>());
                if key != 0 {
                    let mut block = PartitionScatter::new(&scatter);
                    block.keys.push(key);
                    let TypedScatterCol::I64(values) = &mut block.cols[0] else {
                        unreachable!()
                    };
                    values.push_opt(Some(9));
                    bytes += block.allocated_bytes() + size_of_val(block.cols.as_slice());
                    input.scattered.push(block);
                }
                backing.push(bytes);
                parts.push(Mutex::new(Some(input)));
            }
            let parts = parts.into_boxed_slice();
            let mut ingest = IngestReservationPool::with_capacity(&pool, 1).expect("credits");
            let slots = size_of_val(parts.as_ref());
            let mut charge = TrackedReservation::new("assembled", &pool);
            charge
                .sync_exact(slots + backing.iter().sum::<usize>())
                .expect("input");
            ingest.push_worker(charge);
            let grant = Arc::new(
                MergePhaseGrant::acquire(&pool, "merge", 1, 0, Some(16384)).expect("grant"),
            );
            let base = slots + size_of::<TrackedReservation>() + grant.admitted_bytes();
            let ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &scatter,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                num_key_cols: 1,
                arrow_rows: false,
                store: &StrStore::new(&[], &[]),
                hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
                output_schema: &schema,
                ingest_res: &ingest,
            };
            let mut output = MemoryConsumer::new("output").register(&pool);
            let mut pressure = TrackedReservation::new("sibling", &pool);
            for p in 0..3 {
                if p == 1 {
                    // Two one-row Int64 arrays, including validity and headers.
                    pressure
                        .sync_exact(limit - base - backing[1] - backing[2] - 2 * (8 + 1 + 256))
                        .expect("sibling");
                }
                let rows = usize::from(p < 2);
                let batches = run_merge_parts(
                    &parts,
                    MergePartSlice {
                        batches: &[(
                            u32::try_from(p).expect("p fits u32"),
                            u32::try_from(p + 1).expect("p+1 fits u32"),
                        )],
                        out_part: 0,
                        num_out_parts: 1,
                        grant: &grant,
                        plan: PartitionPlan::with_bits(3),
                        selector_rows: rows,
                    },
                    &ctx,
                    &mut output,
                    None,
                    |_, _| BorrowedSortVal::I64(None),
                    |keys| {
                        Ok(vec![Arc::new(Int64Array::from_iter(
                            keys.iter().map(|k| k.map(u64::cast_signed)),
                        ))])
                    },
                )
                .expect("output fits");
                assert_eq!(batches.len(), rows);
                drop(batches);
                assert_eq!(
                    pool.reserved(),
                    base + pressure.reserved() + backing[p + 1..].iter().sum::<usize>()
                );
            }
        }
        assert_eq!(pool.reserved(), 0);
    }

    /// Sizing must not build a layout, even when the owner cannot fit one group.
    #[test]
    fn packed_layout_admission() {
        use crate::oracle::fused::test_support::count_thread_allocations;
        let avg = |proj_col| AggKind::Avg {
            proj_col,
            input_type: DataType::Int32,
            input_nullable: false,
        };
        for aggs in [
            vec![avg(0), avg(1)],
            vec![avg(0), AggKind::CountStar, avg(1)],
        ] {
            let (fit, allocations) =
                count_thread_allocations(|| owner_region_max_groups::<u64>(&aggs, 1, None));
            assert_eq!(fit, None);
            assert_eq!(allocations, 0);
            let rows = 64;
            let layout = aggs.len() * (size_of::<usize>() + size_of::<Option<usize>>());
            let table_bytes = crate::oracle::memory::estimate_flat_tag_table_bytes(rows)
                + rows * (size_of::<u64>() + 3 * size_of::<u64>())
                + layout;
            assert_eq!(
                MergeTable::<u64>::estimate_capacity_bytes(rows, &aggs),
                table_bytes
            );
            let row = aggs.len() * size_of::<AccSlot>();
            let base = row + rows * (size_of::<Option<u64>>() + row);
            let total = base + table_bytes;
            assert_eq!(working_bytes::<u64>(rows, &aggs, None), total);
            for limit in [total - 1, total] {
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
                let mut tracked = TrackedReservation::new("table", &pool);
                let result = MergeTable::<u64>::try_with_capacity(rows, &aggs, &mut tracked, base);
                if limit == total {
                    let table = result.expect("exact fit");
                    assert_eq!(table.allocated_bytes(), table_bytes);
                    assert_eq!(pool.reserved(), total);
                } else {
                    assert!(matches!(
                        result,
                        Err(DataFusionError::ResourcesExhausted(_))
                    ));
                }
                drop(tracked);
                assert_eq!(pool.reserved(), 0);
            }
        }
    }

    /// Every consumer shares the charge, including a slice held past EOF.
    #[test]
    fn sliced_output_retains_one_backing_charge() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(3 << 20));
        let output = MemoryConsumer::new("sliced output").register(&pool);
        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("c", DataType::Int64, false),
        ]));
        let rows = 131_072;
        let aggs = [AggKind::CountStar];
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &ScatterSpec::build(&aggs),
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            store: &StrStore::new(&[], &[]),
            hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            output_schema: &schema,
            ingest_res: &IngestReservationPool::default(),
        };
        let slots = vec![AccSlot::init(&AggKind::CountStar); rows];
        let mut slices = emit_admitted(Some(&output), &ctx, rows, [], &slots, || {
            let keys = Arc::new(Int64Array::from(vec![1; rows]));
            build_output_batches(
                &schema,
                vec![keys],
                &aggs,
                ctx.mode,
                &slots,
                rows,
                ctx.store,
            )
        })
        .expect("output");
        assert_eq!(slices.len(), 16);
        let bytes = slices[0].get_array_memory_size();
        assert_eq!(pool.reserved(), bytes);
        let last = slices.remove(3);
        drop(slices);
        assert_eq!(pool.reserved(), bytes);
        drop(last);
        assert_eq!(pool.reserved(), 0);
    }

    /// Reuses one [`MergeScratch`] and one [`MergeTable`] across `partitions`
    /// using the single bounded source-run fold merge engine.
    fn execute_merge_partitions_for_test<K: GroupKey>(
        partitions: Vec<PartitionInput<K>>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        max_groups: usize,
        key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
        decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ) -> DataFusionResult<Vec<RecordBatch>> {
        let mut scratch = MergeScratch::new(ctx.aggs.len());
        let mut reusable_table = MergeTable::<K>::new(ctx.aggs);
        tracked.sync_exact(scratch.allocated_bytes())?;
        let mut out = Vec::new();
        for inp in partitions {
            let mut batches = execute_merge_partition_inner(
                inp,
                ctx,
                tracked,
                MergeWorkerState {
                    output: None,
                    scratch: &mut scratch,
                    reusable_table: &mut reusable_table,
                    max_groups,
                    radix_shift: PartitionPlan::default_plan().radix_shift(),
                    cancel: None,
                },
                (key_sort_val, decode_keys),
            )?;
            out.append(&mut batches);
        }
        drop(reusable_table);
        drop(scratch);
        tracked.sync_exact(0)?;
        Ok(out)
    }

    /// Verifies that the bounded source-run fold merge engine reuses one
    /// [`MergeTable`] and [`MergeScratch`] across multiple `u128` inline-payload
    /// partitions under forced 8-way subdivision, matches unsplit aggregate and
    /// Top-K results identically, and releases all pool reservations on normal
    /// drop and on OOM.
    #[test]
    fn source_fold_u128_reuse_aggregate_and_topk_parity() {
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        let ingest_res = IngestReservationPool::default();
        let key_field = Arc::new(Field::new("k", DataType::Int64, false));
        let key_cols = vec![(0usize, Arc::clone(&key_field))];
        let mut layout = KeyLayout::FixedU64(
            FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
                .expect("FixedU64 schema"),
        );
        let aggs = vec![
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 1,
                input_type: DataType::Int32,
                output_type: DataType::Int64,
                input_nullable: false,
            },
            AggKind::Avg {
                proj_col: 2,
                input_type: DataType::Int32,
                input_nullable: false,
            },
        ];
        let scatter_spec = ScatterSpec::build_with_inline(
            &aggs,
            &[None, Some((-100, 100)), Some((0, 4096))],
            &key_cols,
            &mut layout,
        );
        let inline = scatter_spec
            .inline_payload
            .as_ref()
            .expect("inline payload active");
        let sum_shift = inline.cols[0].fixed_col.bit_offset;
        let avg_shift = inline.cols[1].fixed_col.bit_offset;

        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("cnt", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
            Field::new("a", DataType::Float64, true),
        ]));
        let KeyLayout::FixedU128(fixed_schema) = &layout else {
            panic!("expected promoted FixedU128 layout");
        };
        let key_sort = |k_opt: Option<u128>, ci: usize| {
            fixed_schema.borrowed_sort_val(k_opt.expect("non-null key"), ci)
        };
        let decode_keys = |ks: &[Option<u128>]| Ok(fixed_schema.decode_keys_opt(ks));

        let make_partition = |seed: usize, rows: usize| -> PartitionInput<u128> {
            let mut sp = PartitionScatter::<u128>::new(&scatter_spec);
            for i in 0..rows {
                let key = i64::try_from((seed * 10_000 + i) % 409).expect("key fits i64");
                let s_val = i8::try_from((i + seed) % 21).expect("s_val fits i8") - 10;
                let a_val = u16::try_from(((i * 19) + seed * 7) % 1920).expect("a_val fits u16");
                let packed = u128::from(key.cast_unsigned())
                    | (u128::from(s_val.cast_unsigned()) << sum_shift)
                    | (u128::from(a_val) << avg_shift);
                sp.keys.push(packed);
            }
            PartitionInput {
                flushed: Vec::new(),
                scattered: vec![sp],
                spills: Vec::new(),
                null_acc: None,
            }
        };

        let collect_map = |batches: &[RecordBatch]| -> BTreeMap<i64, (i64, i64, u64)> {
            let mut map = BTreeMap::new();
            for b in batches {
                let ks = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("k");
                let cs = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt");
                let ss = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("sum");
                let av = b
                    .column(3)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("avg");
                for r in 0..b.num_rows() {
                    assert!(!ss.is_null(r) && !av.is_null(r));
                    let prev = map.insert(
                        ks.value(r),
                        (cs.value(r), ss.value(r), av.value(r).to_bits()),
                    );
                    assert!(prev.is_none(), "duplicate group key in output");
                }
            }
            map
        };

        // 1. Reuse one `MergeTable` and one `MergeScratch` across 3 partitions
        //    with tight `max_groups = 64` forcing 8-way subdivision, verifying
        //    exact parity against unsplit folding.
        let ctx_full = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            store: &store,
            hasher: &hasher,
            output_schema: &output_schema,
            ingest_res: &ingest_res,
        };
        let mut scratch = MergeScratch::new(aggs.len());
        let mut reusable_table = MergeTable::<u128>::new(&aggs);
        let mut tracked = TrackedReservation::new("reuse_subsplit", &pool);
        tracked.sync_exact(scratch.allocated_bytes()).expect("sync");

        let mut table_bytes_after_p0 = 0usize;
        for (p_idx, &(seed, rows)) in [(0usize, 4096usize), (1, 3072), (2, 2048)]
            .iter()
            .enumerate()
        {
            let got = execute_merge_partition_inner(
                make_partition(seed, rows),
                &ctx_full,
                &mut tracked,
                MergeWorkerState {
                    output: None,
                    scratch: &mut scratch,
                    reusable_table: &mut reusable_table,
                    max_groups: 64,
                    radix_shift: PartitionPlan::default_plan().radix_shift(),
                    cancel: None,
                },
                (&key_sort, &decode_keys),
            )
            .expect("subsplit merge");
            if p_idx == 0 {
                table_bytes_after_p0 = reusable_table.allocated_bytes();
                assert!(table_bytes_after_p0 > 0);
            } else {
                assert!(
                    reusable_table.allocated_bytes() >= table_bytes_after_p0,
                    "reusable_table must retain allocation across partitions"
                );
            }

            let mut tracked_ref = TrackedReservation::new("unsplit_ref", &pool);
            let expected = execute_merge_partition_with_max_groups(
                make_partition(seed, rows),
                &ctx_full,
                &mut tracked_ref,
                usize::MAX,
                &key_sort,
                &decode_keys,
            )
            .expect("unsplit ref");
            drop(tracked_ref);
            assert_eq!(
                collect_map(&got),
                collect_map(&expected),
                "partition {p_idx} aggregate parity mismatch"
            );
        }
        drop(reusable_table);
        drop(scratch);
        tracked.sync_exact(0).expect("sync zero");
        drop(tracked);
        assert_eq!(pool.reserved(), 0);

        // 2. Top-K parity under forced 8-way subdivision.
        let top_k = TopKSpec {
            limit: 10,
            sort_cols: Arc::from([
                TopKSortCol {
                    output_col: 1,
                    descending: true,
                    nulls_first: false,
                },
                TopKSortCol {
                    output_col: 0,
                    descending: false,
                    nulls_first: false,
                },
            ]),
        };
        let ctx_topk = MergeContext {
            top_k: Some(&top_k),
            ..ctx_full
        };
        let mut tracked_tk_unsplit = TrackedReservation::new("tk_unsplit", &pool);
        let tk_unsplit = execute_merge_partition_with_max_groups(
            make_partition(7, 4096),
            &ctx_topk,
            &mut tracked_tk_unsplit,
            usize::MAX,
            &key_sort,
            &decode_keys,
        )
        .expect("unsplit topk");
        drop(tracked_tk_unsplit);

        let mut tracked_tk_split = TrackedReservation::new("tk_split", &pool);
        let tk_split = execute_merge_partition_with_max_groups(
            make_partition(7, 4096),
            &ctx_topk,
            &mut tracked_tk_split,
            64,
            &key_sort,
            &decode_keys,
        )
        .expect("subsplit topk");
        drop(tracked_tk_split);
        assert_eq!(collect_map(&tk_split), collect_map(&tk_unsplit));
        assert_eq!(pool.reserved(), 0);

        let huge = TopKSpec {
            limit: 1_000_000,
            sort_cols: top_k.sort_cols.clone(),
        };
        let small_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let mut single = TrackedReservation::new("one winner", &small_pool);
        let one = execute_merge_partition_with_max_groups(
            make_partition(0, 1),
            &MergeContext {
                top_k: Some(&huge),
                ..ctx_full
            },
            &mut single,
            64,
            &key_sort,
            &decode_keys,
        )
        .expect("a single row fits regardless of LIMIT");
        assert_eq!(collect_map(&one).len(), 1);
        drop(single);
        assert_eq!(small_pool.reserved(), 0);

        // More winners than a leaf can hold, with a single selector across all leaves.
        let large = TopKSpec {
            limit: 1025,
            sort_cols: top_k.sort_cols.clone(),
        };
        let bytes = super::working_bytes::<u128>(64, &aggs, Some(&large));
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(bytes));
        let mut charge = TrackedReservation::new("recursive winners", &tight);
        let mut input = make_partition(0, 4096);
        for (id, key) in input.scattered[0].keys.iter_mut().enumerate() {
            *key = (*key & !u128::from(u64::MAX)) | id as u128;
        }
        let winners = execute_merge_partition_with_max_groups(
            input,
            &MergeContext {
                top_k: Some(&large),
                ..ctx_full
            },
            &mut charge,
            64,
            &key_sort,
            &decode_keys,
        )
        .expect("the fitted table and 1025 winners fit");
        assert_eq!(
            collect_map(&winners).into_keys().collect::<Vec<_>>(),
            (0..1025).collect::<Vec<_>>()
        );
        drop(charge);
        assert_eq!(tight.reserved(), 0);

        // 3. Tight MemoryPool OOM during bounded fold must return
        //    ResourcesExhausted and leave `tight_pool.reserved() == 0`.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
        let mut tracked_oom = TrackedReservation::new("oom_subsplit", &tight_pool);
        let err = execute_merge_partition_with_max_groups(
            make_partition(3, 4096),
            &ctx_full,
            &mut tracked_oom,
            64,
            &key_sort,
            &decode_keys,
        );
        assert!(
            matches!(err, Err(DataFusionError::ResourcesExhausted(_))),
            "expected ResourcesExhausted on tight pool, got {err:?}"
        );
        drop(tracked_oom);
        assert_eq!(tight_pool.reserved(), 0);
    }

    /// Verifies bounded source-run fold parity across multiple subdivision caps
    /// and multi-partition [`MergeTable`] reuse for `u128` inline-payload
    /// (`COUNT`, `SUM`, `AVG`) riders (including mixed flushed + scattered
    /// chunks), asserting exact parity and `pool.reserved() == 0`.
    #[test]
    fn source_fold_u128_riders_parity_and_pool_release() {
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        let ingest_res = IngestReservationPool::default();
        let key_field = Arc::new(Field::new("k", DataType::Int64, false));
        let key_cols = vec![(0usize, Arc::clone(&key_field))];
        let mut layout = KeyLayout::FixedU64(
            FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
                .expect("FixedU64 schema"),
        );
        let aggs = vec![
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 1,
                input_type: DataType::Int32,
                output_type: DataType::Int64,
                input_nullable: false,
            },
            AggKind::Avg {
                proj_col: 2,
                input_type: DataType::Int32,
                input_nullable: false,
            },
        ];
        let scatter_spec = ScatterSpec::build_with_inline(
            &aggs,
            &[None, Some((-100, 100)), Some((0, 4096))],
            &key_cols,
            &mut layout,
        );
        let inline = scatter_spec
            .inline_payload
            .as_ref()
            .expect("inline payload active");
        let sum_shift = inline.cols[0].fixed_col.bit_offset;
        let avg_shift = inline.cols[1].fixed_col.bit_offset;

        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("cnt", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
            Field::new("a", DataType::Float64, true),
        ]));
        let KeyLayout::FixedU128(fixed_schema) = &layout else {
            panic!("expected promoted FixedU128 layout");
        };
        let key_sort = |k_opt: Option<u128>, ci: usize| {
            fixed_schema.borrowed_sort_val(k_opt.expect("non-null key"), ci)
        };
        let decode_keys = |ks: &[Option<u128>]| Ok(fixed_schema.decode_keys_opt(ks));

        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            store: &store,
            hasher: &hasher,
            output_schema: &output_schema,
            ingest_res: &ingest_res,
        };

        let make_mixed_input = |rows: usize, seed: usize| -> PartitionInput<u128> {
            let mut sp1 = PartitionScatter::<u128>::new(&scatter_spec);
            let mut sp2 = PartitionScatter::<u128>::new(&scatter_spec);
            for i in 0..rows {
                let key = i64::try_from((i * 13 + seed * 17) % 1021).expect("fits i64");
                let s_val = i8::try_from((i + seed) % 19).expect("fits i8") - 9;
                let a_val = u16::try_from((i * 23 + seed * 5) % 2048).expect("fits u16");
                let packed = u128::from(key.cast_unsigned())
                    | (u128::from(s_val.cast_unsigned()) << sum_shift)
                    | (u128::from(a_val) << avg_shift);
                if i % 2 == 0 {
                    sp1.keys.push(packed);
                } else {
                    sp2.keys.push(packed);
                }
            }
            let mut fl = FlushedPart {
                keys: Vec::new(),
                accs: Vec::new(),
                depot: None,
            };
            for g in 0_i64..64 {
                fl.keys.push(u128::from(g.cast_unsigned()));
                fl.accs.push(AccSlot { lo: 3, hi: 0 });
                fl.accs.push(AccSlot {
                    lo: (g - 20).cast_unsigned(),
                    hi: 1,
                });
                fl.accs.push(AccSlot {
                    lo: ((g as f64) * 3.0).to_bits(),
                    hi: 3,
                });
            }
            PartitionInput {
                flushed: vec![fl],
                scattered: vec![sp1, sp2],
                spills: Vec::new(),
                null_acc: None,
            }
        };

        let collect_map = |batches: &[RecordBatch]| -> BTreeMap<i64, (i64, i64, u64)> {
            let mut map = BTreeMap::new();
            for b in batches {
                let ks = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("k");
                let cs = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt");
                let ss = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("sum");
                let av = b
                    .column(3)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("avg");
                for r in 0..b.num_rows() {
                    let prev = map.insert(
                        ks.value(r),
                        (cs.value(r), ss.value(r), av.value(r).to_bits()),
                    );
                    assert!(prev.is_none(), "duplicate group key in output");
                }
            }
            map
        };

        let mut tracked_unsplit = TrackedReservation::new("unsplit", &pool);
        let unsplit = execute_merge_partition_with_max_groups(
            make_mixed_input(3000, 1),
            &ctx,
            &mut tracked_unsplit,
            usize::MAX,
            &key_sort,
            &decode_keys,
        )
        .expect("unsplit");
        drop(tracked_unsplit);
        let expected = collect_map(&unsplit);

        for (label, max_groups) in [("subsplit_64", 64usize), ("subsplit_256", 256)] {
            let mut tracked = TrackedReservation::new(label, &pool);
            let out = execute_merge_partition_with_max_groups(
                make_mixed_input(3000, 1),
                &ctx,
                &mut tracked,
                max_groups,
                &key_sort,
                &decode_keys,
            )
            .expect(label);
            drop(tracked);
            assert_eq!(collect_map(&out), expected, "{label} parity mismatch");
        }

        // Reuse one MergeTable + MergeScratch across two partitions where the
        // second partition grows past the first.
        let mut scratch = MergeScratch::new(aggs.len());
        let mut table = MergeTable::<u128>::new(&aggs);
        let mut tracked_reuse = TrackedReservation::new("reuse_grow", &pool);
        let p1 = execute_merge_partition_inner(
            make_mixed_input(1000, 2),
            &ctx,
            &mut tracked_reuse,
            MergeWorkerState {
                output: None,
                scratch: &mut scratch,
                reusable_table: &mut table,
                max_groups: 128,
                radix_shift: PartitionPlan::default_plan().radix_shift(),
                cancel: None,
            },
            (&key_sort, &decode_keys),
        )
        .expect("p1");
        let p2 = execute_merge_partition_inner(
            make_mixed_input(3000, 1),
            &ctx,
            &mut tracked_reuse,
            MergeWorkerState {
                output: None,
                scratch: &mut scratch,
                reusable_table: &mut table,
                max_groups: 128,
                radix_shift: PartitionPlan::default_plan().radix_shift(),
                cancel: None,
            },
            (&key_sort, &decode_keys),
        )
        .expect("p2");
        assert_eq!(collect_map(&p2), expected);
        assert!(!p1.is_empty());
        drop(table);
        drop(scratch);
        drop(tracked_reuse);
        assert_eq!(pool.reserved(), 0);
    }

    /// Synthetic non-cheap [`GroupKey`] (`CHEAP_REHASH == false`) verifying
    /// [`MergeTable`] carries hashes when rehash is expensive.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct NonCheapKey(u64);

    impl GroupKey for NonCheapKey {
        const STORES_HASH: bool = true;
        const CHEAP_REHASH: bool = false;
        const ZERO: Self = Self(0);

        fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
            crate::oracle::vortex_engine::german_str::mix_u64(self.0)
        }

        fn eq_key(self, other: Self, _store: &StrStore<'_>) -> bool {
            self.0 == other.0
        }

        fn tag_arena_id(self, _worker_idx: u16) -> Self {
            self
        }

        fn write_spill_bytes(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
            out.write_all(&self.0.to_le_bytes())
        }

        fn read_spill_bytes(inp: &mut impl std::io::Read) -> std::io::Result<Self> {
            let mut buf = [0u8; 8];
            inp.read_exact(&mut buf)?;
            Ok(Self(u64::from_le_bytes(buf)))
        }
    }

    /// Verifies that `MergeTable<u128>` keeps `hashes.capacity() == 0` under
    /// bounded source-run folding while `MergeTable<NonCheapKey>`
    /// (`CHEAP_REHASH == false`) carries exact hashes across flushed + scattered
    /// source-run folds and releases all memory reservations.
    #[test]
    fn cheap_rehash_skips_hash_buffers_while_non_cheap_carries_hashes() {
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        let ingest_res = IngestReservationPool::default();
        let aggs = vec![AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("cnt", DataType::Int64, false),
        ]));
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            store: &store,
            hasher: &hasher,
            output_schema: &output_schema,
            ingest_res: &ingest_res,
        };

        // 1. Cheap-rehash `u128`: zero hash allocations in `MergeTable`.
        let mut sp_u128 = PartitionScatter::<u128>::new(&scatter_spec);
        for i in 0..1500usize {
            sp_u128.keys.push((i as u128) % 257);
        }
        let mut fl_u128 = FlushedPart {
            keys: Vec::new(),
            accs: Vec::new(),
            depot: None,
        };
        for g in 0u128..64 {
            fl_u128.keys.push(g);
            fl_u128.accs.push(AccSlot { lo: 2, hi: 0 });
        }
        let mut scratch_u128 = MergeScratch::new(aggs.len());
        let mut table_u128 = MergeTable::<u128>::new(&aggs);
        let mut tracked_u128 = TrackedReservation::new("cheap_u128", &pool);
        let batches_u128 = execute_merge_partition_inner(
            PartitionInput {
                flushed: vec![fl_u128],
                scattered: vec![sp_u128],
                spills: Vec::new(),
                null_acc: None,
            },
            &ctx,
            &mut tracked_u128,
            MergeWorkerState {
                output: None,
                scratch: &mut scratch_u128,
                reusable_table: &mut table_u128,
                max_groups: 512,
                radix_shift: PartitionPlan::default_plan().radix_shift(),
                cancel: None,
            },
            (
                &|k_opt: Option<u128>, _| {
                    BorrowedSortVal::I64(k_opt.map(|v| i64::try_from(v).expect("fits")))
                },
                &|ks: &[Option<u128>]| {
                    let arr = Int64Array::from_iter_values(
                        ks.iter()
                            .map(|v| i64::try_from(v.expect("non-null")).expect("fits")),
                    );
                    Ok(vec![Arc::new(arr) as ArrayRef])
                },
            ),
        )
        .expect("u128 source-run fold");
        assert_eq!(table_u128.hashes.capacity(), 0);
        assert_eq!(table_u128.keys.len(), 257);
        assert_eq!(
            batches_u128
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            257
        );
        drop(table_u128);
        drop(scratch_u128);
        drop(tracked_u128);
        assert_eq!(pool.reserved(), 0);

        // 2. Non-cheap key (`CHEAP_REHASH == false`): carries exact hashes in `MergeTable`.
        let mut sp_nc = PartitionScatter::<NonCheapKey>::new(&scatter_spec);
        for i in 0u64..1500 {
            sp_nc.keys.push(NonCheapKey(i % 257));
        }
        let mut fl_nc = FlushedPart {
            keys: Vec::new(),
            accs: Vec::new(),
            depot: None,
        };
        for g in 0u64..64 {
            fl_nc.keys.push(NonCheapKey(g));
            fl_nc.accs.push(AccSlot { lo: 2, hi: 0 });
        }
        let mut scratch_nc = MergeScratch::new(aggs.len());
        let mut table_nc = MergeTable::<NonCheapKey>::new(&aggs);
        let mut tracked_nc = TrackedReservation::new("non_cheap", &pool);
        let batches_nc = execute_merge_partition_inner(
            PartitionInput {
                flushed: vec![fl_nc],
                scattered: vec![sp_nc],
                spills: Vec::new(),
                null_acc: None,
            },
            &ctx,
            &mut tracked_nc,
            MergeWorkerState {
                output: None,
                scratch: &mut scratch_nc,
                reusable_table: &mut table_nc,
                max_groups: 512,
                radix_shift: PartitionPlan::default_plan().radix_shift(),
                cancel: None,
            },
            (
                &|k_opt: Option<NonCheapKey>, _| {
                    BorrowedSortVal::I64(k_opt.map(|v| i64::try_from(v.0).expect("fits")))
                },
                &|ks: &[Option<NonCheapKey>]| {
                    let arr = Int64Array::from_iter_values(
                        ks.iter()
                            .map(|v| i64::try_from(v.expect("non-null").0).expect("fits")),
                    );
                    Ok(vec![Arc::new(arr) as ArrayRef])
                },
            ),
        )
        .expect("non-cheap source-run fold");
        assert_eq!(table_nc.keys.len(), 257);
        assert_eq!(table_nc.hashes.len(), 257);
        for (&k, &h) in table_nc.keys.iter().zip(table_nc.hashes.iter()) {
            assert_eq!(h, k.hash_key(&store, &hasher));
        }
        assert_eq!(
            batches_nc.iter().map(RecordBatch::num_rows).sum::<usize>(),
            257
        );
        drop(table_nc);
        drop(scratch_nc);
        drop(tracked_nc);
        assert_eq!(pool.reserved(), 0);
    }

    /// Wave R2 realistic-scale regression test for carried-hash
    /// [`CompactFixed64StrKey`] and single-engine source-run merge:
    /// - verifies `size_of::<CompactFixed64StrKey>() <= 32` and `CHEAP_REHASH == true`;
    /// - exercises both flat (`VarBinViewArray`) and front-coded
    ///   (`RetainedFlatDict`) dictionary ingest-to-merge paths with raw non-RLE
    ///   out-of-line strings;
    /// - verifies `merge_string_bytes_hashed == 0`, `source_hash_scratch_bytes == 0`,
    ///   exact histogram/copy/output record visit counts, `destination_key_and_hash_bytes <= 32 * N`,
    ///   and `0` warm scratch alloc/realloc calls and bytes across ascending,
    ///   descending, and alternating partition sizes;
    /// - verifies exact byte-level collision equality under forced 64-bit hash collisions.
    #[test]
    fn test_wave_r2_compact_fixed64_carried_hash_zero_rehash_budget() {
        use std::sync::Arc;

        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::common::hash_utils::LocalByteHasher;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
        use vortex::array::dtype::{DType, Nullability};
        use vortex::array::validity::Validity;
        use vortex::buffer::Buffer;
        use vortex::mask::Mask;

        use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
        use crate::oracle::vortex_engine::german_str::{
            BYTE_HASHER_SEED, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry, StrArena,
            StrStore,
        };
        use crate::oracle::vortex_engine::ingest::{
            FixedPlusStrLane, SegmentScratchBufs, WorkerState,
        };
        use crate::oracle::vortex_engine::key_layout::{
            CompactFixed64StrKey, FixedPlusStrOutputSlot, GroupKey, KeyLayout,
        };
        use crate::oracle::vortex_engine::memory::{IngestReservationPool, TrackedReservation};
        use crate::oracle::vortex_engine::partitions::{
            PartitionInput, PartitionScatter, merge_scatter_metrics_snapshot,
            reset_merge_scatter_metrics,
        };
        use crate::oracle::vortex_engine::top_k::BorrowedSortVal;
        use crate::oracle::vortex_engine::vector::{
            DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch,
        };
        use crate::storage::file_cache::{
            CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity,
            RetainedFlatDict, varbin_array_from_retained_flat_dict,
        };
        use wyrd_spec::DataTenantId;

        // 1. Key layout & carried-hash invariants.
        const { assert!(size_of::<CompactFixed64StrKey>() <= 32) };
        const { assert!(size_of::<CompactFixed64StrKey>() < size_of::<(u128, HashedGermanStr)>()) };
        assert_eq!(size_of::<CompactFixed64StrKey>(), 32);
        const {
            assert!(
                <CompactFixed64StrKey as GroupKey>::CHEAP_REHASH,
                "CompactFixed64StrKey must advertise CHEAP_REHASH == true"
            );
        };
        const {
            assert!(
                !<CompactFixed64StrKey as GroupKey>::STORES_HASH,
                "CompactFixed64StrKey carries its hash inline and must set STORES_HASH == false"
            );
        };

        let aggs = [AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

        // Build 256 long (>12 B) distinct dictionary strings so every non-empty
        // string is an out-of-line dictionary reference rather than inline.
        let dict_strings: Vec<String> = (0..256usize)
            .map(|i| format!("wyrd_carried_hash_search_phrase_entry_{i:04}"))
            .collect();

        // 2. Full ingest -> source-run merge for BOTH flat (`VarBinViewArray`)
        //    and front-coded (`RetainedFlatDict`) dictionary representations.
        let key_cols = vec![
            (
                0usize,
                Arc::new(Field::new("user_id", DataType::Int64, false)),
            ),
            (
                1usize,
                Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
            ),
        ];
        let layout = KeyLayout::choose(&key_cols);
        let KeyLayout::FixedPlusStr(fps_schema) = &layout else {
            panic!("expected FixedPlusStr layout");
        };
        assert!(fps_schema.is_narrow_fixed());

        let flat_varbin_dict =
            VarBinViewArray::from_iter_str(dict_strings.iter().map(String::as_str)).into_array();

        let mut flat_bytes = Vec::new();
        let mut flat_offsets = Vec::with_capacity(dict_strings.len() + 1);
        flat_offsets.push(0u32);
        for s in &dict_strings {
            flat_bytes.extend_from_slice(s.as_bytes());
            flat_offsets.push(u32::try_from(flat_bytes.len()).expect("offsets fit u32"));
        }
        let flat_dict = FlatDict {
            offsets: Buffer::from(flat_offsets),
            bytes: flat_bytes,
            is_sorted: true,
            empty_code: None,
            is_binary: false,
        };
        let file_cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
        let flat_dict_key = FlatDictKey {
            tenant_id: DataTenantId::new(uuid::Uuid::now_v7()).expect("valid tenant id"),
            object: ObjectIdentity::from_path("test/wave_r2_front_coded.vortex", None),
            col_id: 1,
            dict_slice_id: 0,
        };
        let CacheOutcome::Cached(cached_flat) = file_cache
            .get_or_insert_flat_dict(flat_dict_key, flat_dict.retained_bytes(), || {
                Ok::<_, ()>(flat_dict)
            })
            .expect("cache admits flat dict")
        else {
            panic!("expected cached FlatDict");
        };
        let front_coded_retained_dict = varbin_array_from_retained_flat_dict(
            RetainedFlatDict::Cached(cached_flat),
            DType::Utf8(Nullability::NonNullable),
        );

        for (dict_label, dict_values) in [
            ("flat_varbinview", flat_varbin_dict),
            ("front_coded_retained", front_coded_retained_dict),
        ] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
            let mut ws =
                WorkerState::new_with_pool(&layout, &aggs, &scatter_spec, None, Some(&pool));
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let mut local_dicts = Vec::new();
            let mut arena = StrArena::new();
            let mut dict_cache = DictValuesCache::default();
            let mut vx_ctx =
                vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
            let mut bufs = SegmentScratchBufs::default();

            let seg_len = 16_384usize;
            let num_segs = 4usize;
            let total_ingest_rows = seg_len * num_segs;
            {
                let mut scratch = WorkerScratch {
                    shared_dicts: &shared_dicts,
                    local_dicts: &mut local_dicts,
                    arena: &mut arena,
                    hasher: &hasher,
                    dict_cache: &mut dict_cache,
                    shared_eval: None,
                    ctx: &mut vx_ctx,
                };
                for seg_idx in 0..num_segs {
                    let mut uids = Vec::with_capacity(seg_len);
                    let mut codes = Vec::with_capacity(seg_len);
                    for r in 0..seg_len {
                        let g = seg_idx * seg_len + r;
                        // Distinct adjacent keys -> raw non-RLE stream.
                        uids.push(i64::try_from(g).expect("fits i64"));
                        codes.push(u32::try_from((g * 37) % dict_strings.len()).expect("fits u32"));
                    }
                    let seg = DecodedSegment {
                        columns: vec![
                            VortexColumn::Primitive {
                                array: PrimitiveArray::new(
                                    Buffer::from(uids),
                                    Validity::NonNullable,
                                ),
                                validity: Mask::new_true(seg_len),
                                offset: 0,
                                len: seg_len,
                            },
                            VortexColumn::Dict {
                                codes: DictCodes::Primitive(PrimitiveArray::new(
                                    Buffer::from(codes),
                                    Validity::NonNullable,
                                )),
                                codes_validity: Mask::new_true(seg_len),
                                values: dict_values.clone(),
                                compacted: None,
                                offset: 0,
                                len: seg_len,
                            },
                        ],
                        len: seg_len,
                    };
                    ws.ingest_segment(&seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                        .expect("ingest segment");
                }
            }

            let mut finished = match ws {
                WorkerState::FixedPlusStr(fps) => match fps.lane {
                    FixedPlusStrLane::U64 { main, .. } => main.finish(0, &aggs).expect("finish"),
                    FixedPlusStrLane::U128 { .. } => panic!("expected compact U64 lane"),
                },
                _ => panic!("expected FixedPlusStr worker state"),
            };
            let frozen_dicts = shared_dicts.freeze().expect("freeze dicts");
            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let ingest_res = IngestReservationPool::default();
            let ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                num_key_cols: 2,
                arrow_rows: false,
                store: &store,
                hasher: &hasher,
                output_schema: &output_schema,
                ingest_res: &ingest_res,
            };
            let num_parts = finished.flushed.len();
            let part_inputs: Vec<PartitionInput<CompactFixed64StrKey>> = (0..num_parts)
                .map(|p| PartitionInput {
                    flushed: std::mem::take(&mut finished.flushed[p]),
                    scattered: std::mem::take(&mut finished.scattered[p]),
                    ..Default::default()
                })
                .collect();

            reset_merge_scatter_metrics();
            let mut tracked = TrackedReservation::new("wave_r2_dict_merge", &pool);
            let batches = execute_merge_partitions_for_test(
                part_inputs,
                &ctx,
                &mut tracked,
                owner_region_max_groups::<CompactFixed64StrKey>(
                    ctx.aggs,
                    OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                    None,
                )
                .expect("pool fits"),
                &|k_opt, ci| {
                    let k = k_opt.expect("non-null");
                    match fps_schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
                            .fixed_schema
                            .borrowed_sort_val(u128::from(k.fixed), fi),
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                    }
                },
                &|ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null").fixed))
                        .collect();
                    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                    fps_schema.decode_keys(&fk, &sk, &store)
                },
            )
            .expect("source-run fold merge");
            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(
                snap.merge_string_bytes_hashed, 0,
                "{dict_label}: merge must hash 0 string bytes"
            );
            assert!(
                snap.direct_source_fold_passes > 0,
                "{dict_label}: must exercise bounded source-run fold"
            );

            let merged_rows: i64 = batches
                .iter()
                .map(|b| {
                    b.column(2)
                        .as_any()
                        .downcast_ref::<arrow::array::Int64Array>()
                        .expect("count col")
                        .values()
                        .iter()
                        .sum::<i64>()
                })
                .sum();
            assert_eq!(
                usize::try_from(merged_rows).expect("non-negative"),
                total_ingest_rows,
                "{dict_label}: exact row conservation"
            );
            drop(tracked);
            drop(finished);
            drop(local_dicts);
            drop(frozen_dicts);
            assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
        }

        // 4. Forced 64-bit hash collision equality preservation.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
            let mut arena = StrArena::new();
            let gs_a = GermanStr::from_bytes_in_arena(b"collision_string_alpha_12345", &mut arena);
            let gs_b = GermanStr::from_bytes_in_arena(b"collision_string_bravo_67890", &mut arena);
            let gs_a_dup =
                GermanStr::from_bytes_in_arena(b"collision_string_alpha_12345", &mut arena);
            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(&[], &worker_arenas);

            let forced_hash = 0xDEAD_BEEF_CAFE_BABEu64;
            let k_a = CompactFixed64StrKey::new(42, gs_a, forced_hash);
            let k_b = CompactFixed64StrKey::new(42, gs_b, forced_hash);
            let k_a_dup = CompactFixed64StrKey::new(42, gs_a_dup, forced_hash);
            let k_diff_hash = CompactFixed64StrKey::new(42, gs_a, forced_hash ^ 1);

            assert_eq!(
                k_a.hash_key(&store, &hasher),
                k_b.hash_key(&store, &hasher),
                "forced collision keys must produce identical 64-bit hash_key"
            );
            assert!(
                !k_a.eq_key(k_b, &store),
                "exact byte-level equality must distinguish colliding strings"
            );
            assert!(
                k_a.eq_key(k_a_dup, &store),
                "identical strings at distinct arena offsets with same hash must compare equal"
            );
            assert!(
                !k_a.eq_key(k_diff_hash, &store),
                "cached-hash fast-reject must reject differing str_hash"
            );

            let ingest_res = IngestReservationPool::default();
            let ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                num_key_cols: 2,
                arrow_rows: false,
                store: &store,
                hasher: &hasher,
                output_schema: &output_schema,
                ingest_res: &ingest_res,
            };
            let mut sp = PartitionScatter::<CompactFixed64StrKey>::new(&scatter_spec);
            sp.keys.extend_from_slice(&[k_a, k_b, k_a_dup, k_b, k_a]);
            let mut tracked = TrackedReservation::new("wave_r2_collision", &pool);

            reset_merge_scatter_metrics();
            let batches = execute_merge_partition_with_max_groups(
                PartitionInput {
                    flushed: Vec::new(),
                    scattered: vec![sp],
                    spills: Vec::new(),
                    null_acc: None,
                },
                &ctx,
                &mut tracked,
                64,
                &|k_opt, ci| {
                    let k = k_opt.expect("non-null");
                    match fps_schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
                            .fixed_schema
                            .borrowed_sort_val(u128::from(k.fixed), fi),
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                    }
                },
                &|ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null").fixed))
                        .collect();
                    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                    fps_schema.decode_keys(&fk, &sk, &store)
                },
            )
            .expect("collision source-run fold");
            let mut counts: Vec<u64> = Vec::new();
            for b in &batches {
                let c_col = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<arrow::array::Int64Array>()
                    .expect("count col");
                for r in 0..b.num_rows() {
                    counts.push(u64::try_from(c_col.value(r)).expect("non-negative"));
                }
            }
            let distinct_groups = counts.len();
            counts.sort_unstable();
            assert_eq!(
                distinct_groups, 2,
                "forced hash collision must keep k_a and k_b as 2 distinct groups"
            );
            assert_eq!(
                counts,
                vec![2, 3],
                "k_b must have count 2 and k_a + k_a_dup must merge to count 3"
            );
            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(snap.merge_string_bytes_hashed, 0);

            drop(tracked);
            assert_eq!(pool.reserved(), 0);
        }

        // 6. Full N = 1,048,576 raw non-RLE Composite matrix covering:
        //    - real dictionary ingest (`WorkerState::ingest_segment`) for BOTH
        //      flat (`VarBinViewArray`) and front-coded (`RetainedFlatDict`) dicts,
        //    - both fixed widths (`u64` 32B carried-hash flat-slab lane and
        //      `u128` 48B wide radix-scatter lane, never bypassing scatter),
        //    - worker counts `{1, 4}` across real threads.
        {
            const MATRIX_N: usize = 1_048_576;
            const SEG_LEN: usize = 16_384;

            let wide_key_cols = vec![
                (
                    0usize,
                    Arc::new(Field::new("user_id", DataType::Int64, true)),
                ),
                (
                    1usize,
                    Arc::new(Field::new("region_id", DataType::Int32, false)),
                ),
                (
                    2usize,
                    Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
                ),
            ];
            let wide_layout = KeyLayout::choose(&wide_key_cols);
            let KeyLayout::FixedPlusStr(wide_fps_schema) = &wide_layout else {
                panic!("expected wide FixedPlusStr layout");
            };
            assert!(
                !wide_fps_schema.is_narrow_fixed(),
                "nullable Int64 + Int32 + Utf8 (>64 bits) must select wide u128 FixedPlusStr lane"
            );
            let wide_output_schema = Arc::new(Schema::new(vec![
                Field::new("user_id", DataType::Int64, true),
                Field::new("region_id", DataType::Int32, false),
                Field::new("search_phrase", DataType::Utf8, true),
                Field::new("c", DataType::Int64, false),
            ]));

            let matrix_flat_dict =
                VarBinViewArray::from_iter_str(dict_strings.iter().map(String::as_str))
                    .into_array();
            let mut m_flat_bytes = Vec::new();
            let mut m_flat_offsets = Vec::with_capacity(dict_strings.len() + 1);
            m_flat_offsets.push(0u32);
            for s in &dict_strings {
                m_flat_bytes.extend_from_slice(s.as_bytes());
                m_flat_offsets.push(u32::try_from(m_flat_bytes.len()).expect("offsets fit u32"));
            }
            let m_flat = FlatDict {
                offsets: Buffer::from(m_flat_offsets),
                bytes: m_flat_bytes,
                is_sorted: true,
                empty_code: None,
                is_binary: false,
            };
            let m_cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
            let m_key = FlatDictKey {
                tenant_id: DataTenantId::new(uuid::Uuid::now_v7()).expect("valid tenant id"),
                object: ObjectIdentity::from_path("test/wave_r2_matrix_front_coded.vortex", None),
                col_id: 2,
                dict_slice_id: 0,
            };
            let CacheOutcome::Cached(m_cached) = m_cache
                .get_or_insert_flat_dict(m_key, m_flat.retained_bytes(), || Ok::<_, ()>(m_flat))
                .expect("cache admits matrix flat dict")
            else {
                panic!("expected cached FlatDict");
            };
            let matrix_front_coded_dict = varbin_array_from_retained_flat_dict(
                RetainedFlatDict::Cached(m_cached),
                DType::Utf8(Nullability::NonNullable),
            );

            // 6a. Narrow `u64` (`CompactFixed64StrKey`) 1,048,576-row dictionary
            //     ingest -> source-run merge across flat & front-coded dicts
            //     and workers `{1, 4}`.
            for (dict_label, dict_values, workers) in [
                ("u64_flat_w1", matrix_flat_dict.clone(), 1usize),
                ("u64_flat_w4", matrix_flat_dict.clone(), 4usize),
                (
                    "u64_front_coded_w1",
                    matrix_front_coded_dict.clone(),
                    1usize,
                ),
                (
                    "u64_front_coded_w4",
                    matrix_front_coded_dict.clone(),
                    4usize,
                ),
            ] {
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
                let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
                let total_segs = MATRIX_N / SEG_LEN;
                let segs_per_worker = total_segs / workers;

                let worker_results: Vec<_> = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for w in 0..workers {
                        let pool = Arc::clone(&pool);
                        let shared_dicts_ref = &shared_dicts;
                        let layout_ref = &layout;
                        let aggs_ref = &aggs;
                        let scatter_spec_ref = &scatter_spec;
                        let dict_vals = dict_values.clone();
                        let dict_len = dict_strings.len();
                        handles.push(scope.spawn(move || {
                            let mut ws = WorkerState::new_with_pool(
                                layout_ref,
                                aggs_ref,
                                scatter_spec_ref,
                                None,
                                Some(&pool),
                            );
                            let mut local_dicts = Vec::new();
                            let mut arena = StrArena::new();
                            let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                            let mut dict_cache = DictValuesCache::default();
                            let mut vx_ctx = vortex::array::ExecutionCtx::new(
                                vortex::session::VortexSession::empty(),
                            );
                            let mut bufs = SegmentScratchBufs::default();
                            {
                                let mut scratch = WorkerScratch {
                                    shared_dicts: shared_dicts_ref,
                                    local_dicts: &mut local_dicts,
                                    arena: &mut arena,
                                    hasher: &worker_hasher,
                                    dict_cache: &mut dict_cache,
                                    shared_eval: None,
                                    ctx: &mut vx_ctx,
                                };
                                for ls in 0..segs_per_worker {
                                    let seg_idx = w * segs_per_worker + ls;
                                    let base_row = seg_idx * SEG_LEN;
                                    let mut uids = Vec::with_capacity(SEG_LEN);
                                    let mut codes = Vec::with_capacity(SEG_LEN);
                                    for r in 0..SEG_LEN {
                                        let g = base_row + r;
                                        uids.push(i64::try_from(g).expect("fits i64"));
                                        codes
                                            .push(u32::try_from((g * 37) % dict_len).expect("u32"));
                                    }
                                    let seg = DecodedSegment {
                                        columns: vec![
                                            VortexColumn::Primitive {
                                                array: PrimitiveArray::new(
                                                    Buffer::from(uids),
                                                    Validity::NonNullable,
                                                ),
                                                validity: Mask::new_true(SEG_LEN),
                                                offset: 0,
                                                len: SEG_LEN,
                                            },
                                            VortexColumn::Dict {
                                                codes: DictCodes::Primitive(PrimitiveArray::new(
                                                    Buffer::from(codes),
                                                    Validity::NonNullable,
                                                )),
                                                codes_validity: Mask::new_true(SEG_LEN),
                                                values: dict_vals.clone(),
                                                compacted: None,
                                                offset: 0,
                                                len: SEG_LEN,
                                            },
                                        ],
                                        len: SEG_LEN,
                                    };
                                    ws.ingest_segment(
                                        &seg,
                                        aggs_ref,
                                        scatter_spec_ref,
                                        &mut scratch,
                                        &mut bufs,
                                    )
                                    .expect("u64 1M dict ingest");
                                }
                            }
                            ws.flush_l2();
                            let finished = match ws {
                                WorkerState::FixedPlusStr(fps) => match fps.lane {
                                    FixedPlusStrLane::U64 { main, .. } => main
                                        .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                        .expect("finish"),
                                    FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
                                },
                                _ => panic!("expected FixedPlusStr"),
                            };
                            (finished, arena.into_vec())
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("u64 ingest worker join"))
                        .collect()
                });

                let num_parts = worker_results[0].0.flushed.len();
                let mut part_inputs: Vec<PartitionInput<CompactFixed64StrKey>> =
                    (0..num_parts).map(|_| PartitionInput::default()).collect();
                let mut worker_arenas = Vec::with_capacity(workers);
                for (mut finished, arena_vec) in worker_results {
                    worker_arenas.push(arena_vec);
                    for (p, inp) in part_inputs.iter_mut().enumerate() {
                        inp.flushed.append(&mut finished.flushed[p]);
                        inp.scattered.append(&mut finished.scattered[p]);
                    }
                }
                let frozen_dicts = shared_dicts.freeze().expect("freeze u64 dicts");
                let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
                let ingest_res = IngestReservationPool::default();
                let part_slots: Vec<Mutex<Option<PartitionInput<CompactFixed64StrKey>>>> =
                    part_inputs
                        .into_iter()
                        .map(|p| Mutex::new(Some(p)))
                        .collect();
                let parts_per_worker = num_parts / workers;

                reset_merge_scatter_metrics();
                let merged_rows: i64 = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for w in 0..workers {
                        let pool = Arc::clone(&pool);
                        let store_ref = &store;
                        let aggs_ref = &aggs;
                        let scatter_spec_ref = &scatter_spec;
                        let output_schema_ref = &output_schema;
                        let ingest_res_ref = &ingest_res;
                        let part_slots_ref = &part_slots;
                        handles.push(scope.spawn(move || {
                            let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                            let ctx = MergeContext {
                                aggs: aggs_ref,
                                scatter_spec: scatter_spec_ref,
                                mode: AggregateOutputMode::Final,
                                having: &[],
                                top_k: None,
                                num_key_cols: 2,
                                arrow_rows: false,
                                store: store_ref,
                                hasher: &merge_hasher,
                                output_schema: output_schema_ref,
                                ingest_res: ingest_res_ref,
                            };
                            let mut scratch = MergeScratch::new(aggs_ref.len());
                            let mut table = MergeTable::<CompactFixed64StrKey>::new(aggs_ref);
                            let mut tracked = TrackedReservation::new(
                                format!("wave_r2_{dict_label}_m{w}"),
                                &pool,
                            );
                            let max_groups = owner_region_max_groups::<CompactFixed64StrKey>(
                                ctx.aggs,
                                OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                                None,
                            )
                            .expect("pool fits");
                            let mut local_rows = 0i64;
                            for lp in 0..parts_per_worker {
                                let p = w * parts_per_worker + lp;
                                let inp = part_slots_ref[p]
                                    .lock()
                                    .expect("slot lock")
                                    .take()
                                    .expect("partition present");
                                let batches = execute_merge_partition_inner(
                                    inp,
                                    &ctx,
                                    &mut tracked,
                                    MergeWorkerState {
                                        output: None,
                                        scratch: &mut scratch,
                                        reusable_table: &mut table,
                                        max_groups,
                                        radix_shift: PartitionPlan::default_plan().radix_shift(),
                                        cancel: None,
                                    },
                                    (
                                        &|k_opt, ci| {
                                            let k = k_opt.expect("non-null");
                                            match fps_schema.output_order[ci] {
                                                FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
                                                    .fixed_schema
                                                    .borrowed_sort_val(u128::from(k.fixed), fi),
                                                FixedPlusStrOutputSlot::Str => {
                                                    BorrowedSortVal::German(k.str)
                                                }
                                            }
                                        },
                                        &|ks| {
                                            let fk: Vec<u128> = ks
                                                .iter()
                                                .map(|k| u128::from(k.expect("non-null").fixed))
                                                .collect();
                                            let sk: Vec<GermanStr> = ks
                                                .iter()
                                                .map(|k| k.expect("non-null").str)
                                                .collect();
                                            fps_schema.decode_keys(&fk, &sk, store_ref)
                                        },
                                    ),
                                )
                                .expect("u64 1M source-run fold merge");
                                assert_eq!(table.hashes.capacity(), 0);
                                for b in &batches {
                                    local_rows += b
                                        .column(2)
                                        .as_any()
                                        .downcast_ref::<arrow::array::Int64Array>()
                                        .expect("count col")
                                        .values()
                                        .iter()
                                        .sum::<i64>();
                                }
                            }
                            drop(table);
                            drop(scratch);
                            drop(tracked);
                            local_rows
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("u64 merge worker join"))
                        .sum()
                });

                let snap = merge_scatter_metrics_snapshot();
                assert_eq!(
                    usize::try_from(merged_rows).expect("fits"),
                    MATRIX_N,
                    "{dict_label}: exact 1,048,576 row conservation"
                );
                assert_eq!(
                    snap.merge_string_bytes_hashed, 0,
                    "{dict_label}: merge_string_bytes_hashed must be 0 at N=1,048,576"
                );
                assert!(
                    snap.direct_source_fold_passes > 0,
                    "{dict_label}: must complete direct source-run fold passes"
                );
                drop(frozen_dicts);
                assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
            }

            // 6b. Wide `u128` (`(u128, HashedGermanStr)`) 1,048,576-row dictionary
            //     ingest -> radix scatter merge (`direct = 0`, exercising real
            //     64-way radix scatter) across flat & front-coded dicts and
            //     workers `{1, 4}`.
            for (dict_label, dict_values, workers) in [
                ("u128_flat_w1", matrix_flat_dict.clone(), 1usize),
                ("u128_flat_w4", matrix_flat_dict, 4usize),
                (
                    "u128_front_coded_w1",
                    matrix_front_coded_dict.clone(),
                    1usize,
                ),
                ("u128_front_coded_w4", matrix_front_coded_dict, 4usize),
            ] {
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
                let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
                let total_segs = MATRIX_N / SEG_LEN;
                let segs_per_worker = total_segs / workers;

                let worker_results: Vec<_> = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for w in 0..workers {
                        let pool = Arc::clone(&pool);
                        let shared_dicts_ref = &shared_dicts;
                        let layout_ref = &wide_layout;
                        let aggs_ref = &aggs;
                        let scatter_spec_ref = &scatter_spec;
                        let dict_vals = dict_values.clone();
                        let dict_len = dict_strings.len();
                        handles.push(scope.spawn(move || {
                            let mut ws = WorkerState::new_with_pool(
                                layout_ref,
                                aggs_ref,
                                scatter_spec_ref,
                                None,
                                Some(&pool),
                            );
                            let mut local_dicts = Vec::new();
                            let mut arena = StrArena::new();
                            let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                            let mut dict_cache = DictValuesCache::default();
                            let mut vx_ctx = vortex::array::ExecutionCtx::new(
                                vortex::session::VortexSession::empty(),
                            );
                            let mut bufs = SegmentScratchBufs::default();
                            {
                                let mut scratch = WorkerScratch {
                                    shared_dicts: shared_dicts_ref,
                                    local_dicts: &mut local_dicts,
                                    arena: &mut arena,
                                    hasher: &worker_hasher,
                                    dict_cache: &mut dict_cache,
                                    shared_eval: None,
                                    ctx: &mut vx_ctx,
                                };
                                for ls in 0..segs_per_worker {
                                    let seg_idx = w * segs_per_worker + ls;
                                    let base_row = seg_idx * SEG_LEN;
                                    let mut uids = Vec::with_capacity(SEG_LEN);
                                    let mut regions = Vec::with_capacity(SEG_LEN);
                                    let mut codes = Vec::with_capacity(SEG_LEN);
                                    for r in 0..SEG_LEN {
                                        let g = base_row + r;
                                        uids.push(i64::try_from(g).expect("fits i64"));
                                        regions.push(i32::try_from(g % 1024).expect("fits i32"));
                                        codes
                                            .push(u32::try_from((g * 37) % dict_len).expect("u32"));
                                    }
                                    let seg = DecodedSegment {
                                        columns: vec![
                                            VortexColumn::Primitive {
                                                array: PrimitiveArray::new(
                                                    Buffer::from(uids),
                                                    Validity::AllValid,
                                                ),
                                                validity: Mask::new_true(SEG_LEN),
                                                offset: 0,
                                                len: SEG_LEN,
                                            },
                                            VortexColumn::Primitive {
                                                array: PrimitiveArray::new(
                                                    Buffer::from(regions),
                                                    Validity::NonNullable,
                                                ),
                                                validity: Mask::new_true(SEG_LEN),
                                                offset: 0,
                                                len: SEG_LEN,
                                            },
                                            VortexColumn::Dict {
                                                codes: DictCodes::Primitive(PrimitiveArray::new(
                                                    Buffer::from(codes),
                                                    Validity::NonNullable,
                                                )),
                                                codes_validity: Mask::new_true(SEG_LEN),
                                                values: dict_vals.clone(),
                                                compacted: None,
                                                offset: 0,
                                                len: SEG_LEN,
                                            },
                                        ],
                                        len: SEG_LEN,
                                    };
                                    ws.ingest_segment(
                                        &seg,
                                        aggs_ref,
                                        scatter_spec_ref,
                                        &mut scratch,
                                        &mut bufs,
                                    )
                                    .expect("u128 1M dict ingest");
                                }
                            }
                            ws.flush_l2();
                            let finished = match ws {
                                WorkerState::FixedPlusStr(fps) => match fps.lane {
                                    FixedPlusStrLane::U128 { main, .. } => main
                                        .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                        .expect("finish"),
                                    FixedPlusStrLane::U64 { .. } => panic!("expected U128 lane"),
                                },
                                _ => panic!("expected FixedPlusStr"),
                            };
                            (finished, arena.into_vec())
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("u128 ingest worker join"))
                        .collect()
                });

                let num_parts = worker_results[0].0.flushed.len();
                let mut part_inputs: Vec<PartitionInput<(u128, HashedGermanStr)>> =
                    (0..num_parts).map(|_| PartitionInput::default()).collect();
                let mut worker_arenas = Vec::with_capacity(workers);
                for (mut finished, arena_vec) in worker_results {
                    worker_arenas.push(arena_vec);
                    for (p, inp) in part_inputs.iter_mut().enumerate() {
                        inp.flushed.append(&mut finished.flushed[p]);
                        inp.scattered.append(&mut finished.scattered[p]);
                    }
                }
                let frozen_dicts = shared_dicts.freeze().expect("freeze u128 dicts");
                let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
                let ingest_res = IngestReservationPool::default();
                let part_slots: Vec<PartitionSlot<(u128, HashedGermanStr)>> = part_inputs
                    .into_iter()
                    .map(|p| Mutex::new(Some(p)))
                    .collect();
                let parts_per_worker = num_parts / workers;

                reset_merge_scatter_metrics();
                let merged_rows: i64 = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for w in 0..workers {
                        let pool = Arc::clone(&pool);
                        let store_ref = &store;
                        let aggs_ref = &aggs;
                        let scatter_spec_ref = &scatter_spec;
                        let output_schema_ref = &wide_output_schema;
                        let ingest_res_ref = &ingest_res;
                        let part_slots_ref = &part_slots;
                        handles.push(scope.spawn(move || {
                            let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                            let ctx = MergeContext {
                                aggs: aggs_ref,
                                scatter_spec: scatter_spec_ref,
                                mode: AggregateOutputMode::Final,
                                having: &[],
                                top_k: None,
                                num_key_cols: 3,
                                arrow_rows: false,
                                store: store_ref,
                                hasher: &merge_hasher,
                                output_schema: output_schema_ref,
                                ingest_res: ingest_res_ref,
                            };
                            let mut scratch = MergeScratch::new(aggs_ref.len());
                            let mut table = MergeTable::<(u128, HashedGermanStr)>::new(aggs_ref);
                            let mut tracked = TrackedReservation::new(
                                format!("wave_r2_{dict_label}_m{w}"),
                                &pool,
                            );
                            let max_groups = owner_region_max_groups::<(u128, HashedGermanStr)>(
                                ctx.aggs,
                                OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                                None,
                            )
                            .expect("pool fits");
                            let mut local_rows = 0i64;
                            for lp in 0..parts_per_worker {
                                let p = w * parts_per_worker + lp;
                                let inp = part_slots_ref[p]
                                    .lock()
                                    .expect("slot lock")
                                    .take()
                                    .expect("partition present");
                                let batches = execute_merge_partition_inner(
                                    inp,
                                    &ctx,
                                    &mut tracked,
                                    MergeWorkerState {
                                        output: None,
                                        scratch: &mut scratch,
                                        reusable_table: &mut table,
                                        max_groups,
                                        radix_shift: PartitionPlan::default_plan().radix_shift(),
                                        cancel: None,
                                    },
                                    (
                                        &|k_opt, ci| {
                                            let (fixed, hgs) = k_opt.expect("non-null");
                                            match wide_fps_schema.output_order[ci] {
                                                FixedPlusStrOutputSlot::Fixed(fi) => {
                                                    wide_fps_schema
                                                        .fixed_schema
                                                        .borrowed_sort_val(fixed, fi)
                                                }
                                                FixedPlusStrOutputSlot::Str => {
                                                    BorrowedSortVal::German(hgs.str)
                                                }
                                            }
                                        },
                                        &|ks| {
                                            let fk: Vec<u128> =
                                                ks.iter().map(|k| k.expect("non-null").0).collect();
                                            let sk: Vec<GermanStr> = ks
                                                .iter()
                                                .map(|k| k.expect("non-null").1.str)
                                                .collect();
                                            wide_fps_schema.decode_keys(&fk, &sk, store_ref)
                                        },
                                    ),
                                )
                                .expect("u128 1M source-run fold merge");
                                assert_eq!(table.hashes.capacity(), 0);
                                for b in &batches {
                                    local_rows += b
                                        .column(3)
                                        .as_any()
                                        .downcast_ref::<arrow::array::Int64Array>()
                                        .expect("count col")
                                        .values()
                                        .iter()
                                        .sum::<i64>();
                                }
                            }
                            drop(table);
                            drop(scratch);
                            drop(tracked);
                            local_rows
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("u128 merge worker join"))
                        .sum()
                });

                let snap = merge_scatter_metrics_snapshot();
                assert_eq!(
                    usize::try_from(merged_rows).expect("fits"),
                    MATRIX_N,
                    "{dict_label}: exact 1,048,576 row conservation"
                );
                assert_eq!(
                    snap.merge_string_bytes_hashed, 0,
                    "{dict_label}: merge_string_bytes_hashed must be 0 at N=1,048,576"
                );
                drop(frozen_dicts);
                assert_eq!(pool.reserved(), 0, "{dict_label}: pool must drain to 0");
            }
        }
    }

    /// Wave S4 realistic-scale regression test for keyed 128-bit `Fp128`
    /// (`[u64; 2]`, `exact: true`) dictionary-encoded `FixedPlusStr` composite
    /// grouping:
    /// - exercises `N = 1,048,576` raw non-RLE rows with repeated keys across
    ///   `u64` (`CompactFixed64StrKey`, 32 B) and `u128` (`(u128, HashedGermanStr)`,
    ///   48 B) fixed widths, flat (`VarBinViewArray`) and front-coded
    ///   (`RetainedFlatDict`) dictionaries, and workers `{1, 4}`;
    /// - asserts `str_store_eq_calls == 0`, `merge_string_bytes_hashed == 0`,
    ///   `source_hash_scratch_bytes == 0`, `string_arena_bytes_copied == 0`,
    ///   exact group counts, exact output string parity (including Top-K
    ///   `ORDER BY count DESC, search_phrase ASC LIMIT 25` lexical tie-break),
    ///   cross-dictionary `Fp128` merge parity, and `pool.reserved() == 0`;
    /// - runs non-vacuous positive controls proving `StrStore::eq` increments
    ///   `str_store_eq_calls` and `StrArena` copies increment
    ///   `string_arena_bytes_copied`.
    #[test]
    fn test_wave_s4_fixed_plus_str_fp128_zero_byte_eq_and_zero_arena_copy() {
        use std::sync::Arc;

        use arrow::array::{Int32Array, Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::common::hash_utils::LocalByteHasher;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
        use vortex::array::dtype::{DType, Nullability};
        use vortex::array::validity::Validity;
        use vortex::buffer::Buffer;
        use vortex::mask::Mask;

        use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
        use crate::oracle::vortex_engine::german_str::{
            BYTE_HASHER_SEED, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry, StrArena,
            StrStore,
        };
        use crate::oracle::vortex_engine::ingest::{
            FixedPlusStrLane, SegmentScratchBufs, WorkerState,
        };
        use crate::oracle::vortex_engine::key_layout::{
            CompactFixed64StrKey, FixedPlusStrOutputSlot, GroupKey, KeyLayout,
        };
        use crate::oracle::vortex_engine::memory::{IngestReservationPool, TrackedReservation};
        use crate::oracle::vortex_engine::partitions::{
            PartitionInput, PartitionSlot, merge_scatter_metrics_snapshot,
            reset_merge_scatter_metrics,
        };
        use crate::oracle::vortex_engine::top_k::{BorrowedSortVal, TopKSortCol, TopKSpec};
        use crate::oracle::vortex_engine::vector::{
            DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch,
        };
        use crate::storage::file_cache::{
            CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity,
            RetainedFlatDict, varbin_array_from_retained_flat_dict,
        };
        use wyrd_spec::DataTenantId;

        const MATRIX_N: usize = 1_048_576;
        const SEG_LEN: usize = 16_384;
        // 262,144 distinct composite keys (4 rows per key), strictly exceeding
        // `INGEST_L2_MAX_ENTRIES` so workers overflow L2 into scatter and merge
        // probes hit `GroupKey::eq_key` on every repeated key without RLE.
        const DISTINCT_KEYS: usize = 262_144;
        const ROWS_PER_KEY: i64 = 4;
        const TOP_K_LIMIT: usize = 25;

        const { assert!(MATRIX_N == DISTINCT_KEYS * 4) };

        const { assert!(size_of::<CompactFixed64StrKey>() == 32) };
        const { assert!(<CompactFixed64StrKey as GroupKey>::CHEAP_REHASH) };
        const { assert!(!<CompactFixed64StrKey as GroupKey>::STORES_HASH) };
        const { assert!(<(u128, HashedGermanStr) as GroupKey>::CHEAP_REHASH) };
        const { assert!(!<(u128, HashedGermanStr) as GroupKey>::STORES_HASH) };

        let aggs = [AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);

        // 256 long (>12 B) distinct dictionary strings so every non-empty
        // string would require out-of-line handling if not keyed by Fp128.
        let dict_strings: Vec<String> = (0..256usize)
            .map(|i| format!("wyrd_fp128_composite_search_phrase_entry_{i:04}"))
            .collect();

        let flat_dict_arr =
            VarBinViewArray::from_iter_str(dict_strings.iter().map(String::as_str)).into_array();

        let mut fc_bytes = Vec::new();
        let mut fc_offsets = Vec::with_capacity(dict_strings.len() + 1);
        fc_offsets.push(0u32);
        for s in &dict_strings {
            fc_bytes.extend_from_slice(s.as_bytes());
            fc_offsets.push(u32::try_from(fc_bytes.len()).expect("offsets fit u32"));
        }
        let flat_dict = FlatDict {
            offsets: Buffer::from(fc_offsets),
            bytes: fc_bytes,
            is_sorted: true,
            empty_code: None,
            is_binary: false,
        };
        let file_cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
        let flat_dict_key = FlatDictKey {
            tenant_id: DataTenantId::new(uuid::Uuid::now_v7()).expect("valid tenant id"),
            object: ObjectIdentity::from_path("test/wave_s4_front_coded.vortex", None),
            col_id: 1,
            dict_slice_id: 0,
        };
        let CacheOutcome::Cached(cached_flat) = file_cache
            .get_or_insert_flat_dict(flat_dict_key, flat_dict.retained_bytes(), || {
                Ok::<_, ()>(flat_dict)
            })
            .expect("cache admits front-coded dict")
        else {
            panic!("expected cached FlatDict");
        };
        let front_coded_dict_arr = varbin_array_from_retained_flat_dict(
            RetainedFlatDict::Cached(cached_flat),
            DType::Utf8(Nullability::NonNullable),
        );

        // --- 1. Narrow `u64` (`CompactFixed64StrKey`, 32 B) matrix ---
        let u64_key_cols = vec![
            (
                0usize,
                Arc::new(Field::new("user_id", DataType::Int64, false)),
            ),
            (
                1usize,
                Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
            ),
        ];
        let u64_layout = KeyLayout::choose(&u64_key_cols);
        let KeyLayout::FixedPlusStr(u64_fps_schema) = &u64_layout else {
            panic!("expected narrow FixedPlusStr layout");
        };
        assert!(u64_fps_schema.is_narrow_fixed());
        let u64_output_schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let u64_top_k = TopKSpec {
            sort_cols: Arc::from([
                TopKSortCol {
                    output_col: 2,
                    descending: true,
                    nulls_first: false,
                },
                TopKSortCol {
                    output_col: 1,
                    descending: false,
                    nulls_first: false,
                },
                TopKSortCol {
                    output_col: 0,
                    descending: false,
                    nulls_first: false,
                },
            ]),
            limit: TOP_K_LIMIT,
        };

        for (label, dict_values, workers) in [
            ("u64_flat_w1", flat_dict_arr.clone(), 1usize),
            ("u64_flat_w4", flat_dict_arr.clone(), 4usize),
            ("u64_front_coded_w1", front_coded_dict_arr.clone(), 1usize),
            ("u64_front_coded_w4", front_coded_dict_arr.clone(), 4usize),
        ] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let total_segs = MATRIX_N / SEG_LEN;
            let segs_per_worker = total_segs / workers;

            reset_merge_scatter_metrics();

            let worker_results: Vec<_> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let shared_dicts_ref = &shared_dicts;
                    let layout_ref = &u64_layout;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let dict_vals = dict_values.clone();
                    let dict_len = dict_strings.len();
                    handles.push(scope.spawn(move || {
                        let mut ws = WorkerState::new_with_pool(
                            layout_ref,
                            aggs_ref,
                            scatter_spec_ref,
                            None,
                            Some(&pool),
                        );
                        let mut local_dicts = Vec::new();
                        let mut arena = StrArena::new();
                        let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let mut dict_cache = DictValuesCache::default();
                        let mut vx_ctx = vortex::array::ExecutionCtx::new(
                            vortex::session::VortexSession::empty(),
                        );
                        let mut bufs = SegmentScratchBufs::default();
                        {
                            let mut scratch = WorkerScratch {
                                shared_dicts: shared_dicts_ref,
                                local_dicts: &mut local_dicts,
                                arena: &mut arena,
                                hasher: &worker_hasher,
                                dict_cache: &mut dict_cache,
                                shared_eval: None,
                                ctx: &mut vx_ctx,
                            };
                            for ls in 0..segs_per_worker {
                                let seg_idx = w * segs_per_worker + ls;
                                let base_row = seg_idx * SEG_LEN;
                                let mut uids = Vec::with_capacity(SEG_LEN);
                                let mut codes = Vec::with_capacity(SEG_LEN);
                                for r in 0..SEG_LEN {
                                    let g = base_row + r;
                                    // Non-RLE interleaved key across all 4 repetitions.
                                    let key_id = g % DISTINCT_KEYS;
                                    uids.push(i64::try_from(key_id).expect("fits i64"));
                                    codes.push(
                                        u32::try_from((key_id * 37) % dict_len).expect("u32"),
                                    );
                                }
                                let seg = DecodedSegment {
                                    columns: vec![
                                        VortexColumn::Primitive {
                                            array: PrimitiveArray::new(
                                                Buffer::from(uids),
                                                Validity::NonNullable,
                                            ),
                                            validity: Mask::new_true(SEG_LEN),
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                        VortexColumn::Dict {
                                            codes: DictCodes::Primitive(PrimitiveArray::new(
                                                Buffer::from(codes),
                                                Validity::NonNullable,
                                            )),
                                            codes_validity: Mask::new_true(SEG_LEN),
                                            values: dict_vals.clone(),
                                            compacted: None,
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                    ],
                                    len: SEG_LEN,
                                };
                                ws.ingest_segment(
                                    &seg,
                                    aggs_ref,
                                    scatter_spec_ref,
                                    &mut scratch,
                                    &mut bufs,
                                )
                                .expect("s4 u64 ingest");
                            }
                        }
                        ws.flush_l2();
                        let finished = match ws {
                            WorkerState::FixedPlusStr(fps) => match fps.lane {
                                FixedPlusStrLane::U64 { main, .. } => main
                                    .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                    .expect("finish"),
                                FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
                            },
                            _ => panic!("expected FixedPlusStr"),
                        };
                        (finished, arena.into_vec())
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("s4 u64 ingest join"))
                    .collect()
            });

            let num_parts = worker_results[0].0.flushed.len();
            let mut part_inputs: Vec<PartitionInput<CompactFixed64StrKey>> =
                (0..num_parts).map(|_| PartitionInput::default()).collect();
            let mut worker_arenas = Vec::with_capacity(workers);
            for (mut finished, arena_vec) in worker_results {
                assert!(
                    arena_vec.is_empty(),
                    "{label}: dict-encoded FixedPlusStr must copy 0 bytes to worker arena"
                );
                worker_arenas.push(arena_vec);
                for (p, inp) in part_inputs.iter_mut().enumerate() {
                    inp.flushed.append(&mut finished.flushed[p]);
                    inp.scattered.append(&mut finished.scattered[p]);
                }
            }
            let frozen_dicts = shared_dicts.freeze().expect("freeze s4 u64 dicts");
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let ingest_res = IngestReservationPool::default();
            let part_slots: Vec<PartitionSlot<CompactFixed64StrKey>> = part_inputs
                .into_iter()
                .map(|p| Mutex::new(Some(p)))
                .collect();
            let parts_per_worker = num_parts / workers;

            let (total_groups, total_rows, mut top_k_candidates): (
                usize,
                i64,
                Vec<(i64, String, i64)>,
            ) = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let store_ref = &store;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let output_schema_ref = &u64_output_schema;
                    let ingest_res_ref = &ingest_res;
                    let part_slots_ref = &part_slots;
                    let dict_strings_ref = &dict_strings;
                    let top_k_ref = &u64_top_k;
                    handles.push(scope.spawn(move || {
                        let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let ctx = MergeContext {
                            aggs: aggs_ref,
                            scatter_spec: scatter_spec_ref,
                            mode: AggregateOutputMode::Final,
                            having: &[],
                            top_k: None,
                            num_key_cols: 2,
                            arrow_rows: false,
                            store: store_ref,
                            hasher: &merge_hasher,
                            output_schema: output_schema_ref,
                            ingest_res: ingest_res_ref,
                        };
                        let mut scratch = MergeScratch::new(aggs_ref.len());
                        let mut table = MergeTable::<CompactFixed64StrKey>::new(aggs_ref);
                        let mut tracked =
                            TrackedReservation::new(format!("wave_s4_{label}_m{w}"), &pool);
                        let max_groups = owner_region_max_groups::<CompactFixed64StrKey>(
                            ctx.aggs,
                            OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                            None,
                        )
                        .expect("pool fits");
                        let mut local_groups = 0usize;
                        let mut local_rows = 0i64;
                        let mut local_top_k: Vec<(i64, String, i64)> = Vec::new();
                        for lp in 0..parts_per_worker {
                            let p = w * parts_per_worker + lp;
                            let inp = part_slots_ref[p]
                                .lock()
                                .expect("slot lock")
                                .take()
                                .expect("partition present");
                            let batches = execute_merge_partition_inner(
                                inp,
                                &ctx,
                                &mut tracked,
                                MergeWorkerState {
                                    output: None,
                                    scratch: &mut scratch,
                                    reusable_table: &mut table,
                                    max_groups,
                                    radix_shift: PartitionPlan::default_plan().radix_shift(),
                                    cancel: None,
                                },
                                (
                                    &|k_opt, ci| {
                                        let k = k_opt.expect("non-null");
                                        match u64_fps_schema.output_order[ci] {
                                            FixedPlusStrOutputSlot::Fixed(fi) => u64_fps_schema
                                                .fixed_schema
                                                .borrowed_sort_val(u128::from(k.fixed), fi),
                                            FixedPlusStrOutputSlot::Str => {
                                                BorrowedSortVal::German(k.str)
                                            }
                                        }
                                    },
                                    &|ks| {
                                        let fk: Vec<u128> = ks
                                            .iter()
                                            .map(|k| u128::from(k.expect("non-null").fixed))
                                            .collect();
                                        let sk: Vec<GermanStr> =
                                            ks.iter().map(|k| k.expect("non-null").str).collect();
                                        u64_fps_schema.decode_keys(&fk, &sk, store_ref)
                                    },
                                ),
                            )
                            .expect("s4 u64 merge");
                            assert_eq!(table.hashes.capacity(), 0);
                            for b in &batches {
                                let uids = b
                                    .column(0)
                                    .as_any()
                                    .downcast_ref::<Int64Array>()
                                    .expect("uid col");
                                let strs = b
                                    .column(1)
                                    .as_any()
                                    .downcast_ref::<StringArray>()
                                    .expect("str col");
                                let cnts = b
                                    .column(2)
                                    .as_any()
                                    .downcast_ref::<Int64Array>()
                                    .expect("cnt col");
                                local_groups += b.num_rows();
                                for r in 0..b.num_rows() {
                                    let uid = uids.value(r);
                                    let expected_str = &dict_strings_ref[(usize::try_from(uid)
                                        .expect("uid")
                                        * 37)
                                        % dict_strings_ref.len()];
                                    assert_eq!(
                                        strs.value(r),
                                        expected_str.as_str(),
                                        "{label}: output string mismatch for uid={uid}"
                                    );
                                    assert_eq!(
                                        cnts.value(r),
                                        ROWS_PER_KEY,
                                        "{label}: exact group count mismatch for uid={uid}"
                                    );
                                    local_rows += cnts.value(r);
                                    if local_top_k.len() < top_k_ref.limit
                                        || (strs.value(r), uid)
                                            < (
                                                local_top_k[top_k_ref.limit - 1].1.as_str(),
                                                local_top_k[top_k_ref.limit - 1].0,
                                            )
                                    {
                                        local_top_k.push((
                                            uid,
                                            strs.value(r).to_owned(),
                                            cnts.value(r),
                                        ));
                                        local_top_k.sort_by(|a, b| {
                                            b.2.cmp(&a.2)
                                                .then_with(|| a.1.cmp(&b.1))
                                                .then_with(|| a.0.cmp(&b.0))
                                        });
                                        local_top_k.truncate(top_k_ref.limit);
                                    }
                                }
                            }
                        }
                        drop(table);
                        drop(scratch);
                        drop(tracked);
                        (local_groups, local_rows, local_top_k)
                    }));
                }
                let mut g = 0usize;
                let mut r = 0i64;
                let mut top = Vec::new();
                for h in handles {
                    let (lg, lr, mut lt) = h.join().expect("s4 u64 merge join");
                    g += lg;
                    r += lr;
                    top.append(&mut lt);
                }
                (g, r, top)
            });

            top_k_candidates.sort_by(|a, b| {
                b.2.cmp(&a.2)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.0.cmp(&b.0))
            });
            top_k_candidates.truncate(TOP_K_LIMIT);
            assert_eq!(top_k_candidates.len(), TOP_K_LIMIT);
            assert_eq!(
                top_k_candidates[0].1, dict_strings[0],
                "{label}: top-K lexical tie-break must resolve dictionary entry 0 first"
            );

            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(
                total_groups, DISTINCT_KEYS,
                "{label}: exact distinct group count"
            );
            assert_eq!(
                usize::try_from(total_rows).expect("fits"),
                MATRIX_N,
                "{label}: exact 1,048,576 row conservation"
            );
            assert_eq!(
                snap.str_store_eq_calls, 0,
                "{label}: Fp128 exact keying must invoke 0 StrStore::eq calls"
            );
            assert_eq!(
                snap.merge_string_bytes_hashed, 0,
                "{label}: merge_string_bytes_hashed must be 0"
            );
            assert_eq!(
                snap.string_arena_bytes_copied, 0,
                "{label}: string_arena_bytes_copied must be 0"
            );
            drop(frozen_dicts);
            assert_eq!(pool.reserved(), 0, "{label}: pool must drain to 0");
        }

        // --- 2. Wide `u128` (`(u128, HashedGermanStr)`, 48 B) matrix ---
        let wide_key_cols = vec![
            (
                0usize,
                Arc::new(Field::new("user_id", DataType::Int64, true)),
            ),
            (
                1usize,
                Arc::new(Field::new("region_id", DataType::Int32, false)),
            ),
            (
                2usize,
                Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
            ),
        ];
        let wide_layout = KeyLayout::choose(&wide_key_cols);
        let KeyLayout::FixedPlusStr(wide_fps_schema) = &wide_layout else {
            panic!("expected wide FixedPlusStr layout");
        };
        assert!(!wide_fps_schema.is_narrow_fixed());
        let wide_output_schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, true),
            Field::new("region_id", DataType::Int32, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));

        for (label, dict_values, workers) in [
            ("u128_flat_w1", flat_dict_arr.clone(), 1usize),
            ("u128_flat_w4", flat_dict_arr.clone(), 4usize),
            ("u128_front_coded_w1", front_coded_dict_arr.clone(), 1usize),
            ("u128_front_coded_w4", front_coded_dict_arr.clone(), 4usize),
        ] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let total_segs = MATRIX_N / SEG_LEN;
            let segs_per_worker = total_segs / workers;

            reset_merge_scatter_metrics();

            let worker_results: Vec<_> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let shared_dicts_ref = &shared_dicts;
                    let layout_ref = &wide_layout;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let dict_vals = dict_values.clone();
                    let dict_len = dict_strings.len();
                    handles.push(scope.spawn(move || {
                        let mut ws = WorkerState::new_with_pool(
                            layout_ref,
                            aggs_ref,
                            scatter_spec_ref,
                            None,
                            Some(&pool),
                        );
                        let mut local_dicts = Vec::new();
                        let mut arena = StrArena::new();
                        let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let mut dict_cache = DictValuesCache::default();
                        let mut vx_ctx = vortex::array::ExecutionCtx::new(
                            vortex::session::VortexSession::empty(),
                        );
                        let mut bufs = SegmentScratchBufs::default();
                        {
                            let mut scratch = WorkerScratch {
                                shared_dicts: shared_dicts_ref,
                                local_dicts: &mut local_dicts,
                                arena: &mut arena,
                                hasher: &worker_hasher,
                                dict_cache: &mut dict_cache,
                                shared_eval: None,
                                ctx: &mut vx_ctx,
                            };
                            for ls in 0..segs_per_worker {
                                let seg_idx = w * segs_per_worker + ls;
                                let base_row = seg_idx * SEG_LEN;
                                let mut uids = Vec::with_capacity(SEG_LEN);
                                let mut regions = Vec::with_capacity(SEG_LEN);
                                let mut codes = Vec::with_capacity(SEG_LEN);
                                for r in 0..SEG_LEN {
                                    let g = base_row + r;
                                    let key_id = g % DISTINCT_KEYS;
                                    uids.push(i64::try_from(key_id).expect("fits i64"));
                                    regions.push(i32::try_from(key_id % 1024).expect("fits i32"));
                                    codes.push(
                                        u32::try_from((key_id * 37) % dict_len).expect("u32"),
                                    );
                                }
                                let seg = DecodedSegment {
                                    columns: vec![
                                        VortexColumn::Primitive {
                                            array: PrimitiveArray::new(
                                                Buffer::from(uids),
                                                Validity::AllValid,
                                            ),
                                            validity: Mask::new_true(SEG_LEN),
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                        VortexColumn::Primitive {
                                            array: PrimitiveArray::new(
                                                Buffer::from(regions),
                                                Validity::NonNullable,
                                            ),
                                            validity: Mask::new_true(SEG_LEN),
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                        VortexColumn::Dict {
                                            codes: DictCodes::Primitive(PrimitiveArray::new(
                                                Buffer::from(codes),
                                                Validity::NonNullable,
                                            )),
                                            codes_validity: Mask::new_true(SEG_LEN),
                                            values: dict_vals.clone(),
                                            compacted: None,
                                            offset: 0,
                                            len: SEG_LEN,
                                        },
                                    ],
                                    len: SEG_LEN,
                                };
                                ws.ingest_segment(
                                    &seg,
                                    aggs_ref,
                                    scatter_spec_ref,
                                    &mut scratch,
                                    &mut bufs,
                                )
                                .expect("s4 u128 ingest");
                            }
                        }
                        ws.flush_l2();
                        let finished = match ws {
                            WorkerState::FixedPlusStr(fps) => match fps.lane {
                                FixedPlusStrLane::U128 { main, .. } => main
                                    .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                    .expect("finish"),
                                FixedPlusStrLane::U64 { .. } => panic!("expected U128 lane"),
                            },
                            _ => panic!("expected FixedPlusStr"),
                        };
                        (finished, arena.into_vec())
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("s4 u128 ingest join"))
                    .collect()
            });

            let num_parts = worker_results[0].0.flushed.len();
            let mut part_inputs: Vec<PartitionInput<(u128, HashedGermanStr)>> =
                (0..num_parts).map(|_| PartitionInput::default()).collect();
            let mut worker_arenas = Vec::with_capacity(workers);
            for (mut finished, arena_vec) in worker_results {
                assert!(
                    arena_vec.is_empty(),
                    "{label}: dict-encoded wide FixedPlusStr must copy 0 bytes to worker arena"
                );
                worker_arenas.push(arena_vec);
                for (p, inp) in part_inputs.iter_mut().enumerate() {
                    inp.flushed.append(&mut finished.flushed[p]);
                    inp.scattered.append(&mut finished.scattered[p]);
                }
            }
            let frozen_dicts = shared_dicts.freeze().expect("freeze s4 u128 dicts");
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let ingest_res = IngestReservationPool::default();
            let part_slots: Vec<PartitionSlot<(u128, HashedGermanStr)>> = part_inputs
                .into_iter()
                .map(|p| Mutex::new(Some(p)))
                .collect();
            let parts_per_worker = num_parts / workers;

            let (total_groups, total_rows): (usize, i64) = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for w in 0..workers {
                    let pool = Arc::clone(&pool);
                    let store_ref = &store;
                    let aggs_ref = &aggs;
                    let scatter_spec_ref = &scatter_spec;
                    let output_schema_ref = &wide_output_schema;
                    let ingest_res_ref = &ingest_res;
                    let part_slots_ref = &part_slots;
                    let dict_strings_ref = &dict_strings;
                    handles.push(scope.spawn(move || {
                        let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                        let ctx = MergeContext {
                            aggs: aggs_ref,
                            scatter_spec: scatter_spec_ref,
                            mode: AggregateOutputMode::Final,
                            having: &[],
                            top_k: None,
                            num_key_cols: 3,
                            arrow_rows: false,
                            store: store_ref,
                            hasher: &merge_hasher,
                            output_schema: output_schema_ref,
                            ingest_res: ingest_res_ref,
                        };
                        let mut scratch = MergeScratch::new(aggs_ref.len());
                        let mut table = MergeTable::<(u128, HashedGermanStr)>::new(aggs_ref);
                        let mut tracked =
                            TrackedReservation::new(format!("wave_s4_{label}_m{w}"), &pool);
                        let max_groups = owner_region_max_groups::<(u128, HashedGermanStr)>(
                            ctx.aggs,
                            OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                            None,
                        )
                        .expect("pool fits");
                        let mut local_groups = 0usize;
                        let mut local_rows = 0i64;
                        for lp in 0..parts_per_worker {
                            let p = w * parts_per_worker + lp;
                            let inp = part_slots_ref[p]
                                .lock()
                                .expect("slot lock")
                                .take()
                                .expect("partition present");
                            let batches = execute_merge_partition_inner(
                                inp,
                                &ctx,
                                &mut tracked,
                                MergeWorkerState {
                                    output: None,
                                    scratch: &mut scratch,
                                    reusable_table: &mut table,
                                    max_groups,
                                    radix_shift: PartitionPlan::default_plan().radix_shift(),
                                    cancel: None,
                                },
                                (
                                    &|k_opt, ci| {
                                        let (fixed, hgs) = k_opt.expect("non-null");
                                        match wide_fps_schema.output_order[ci] {
                                            FixedPlusStrOutputSlot::Fixed(fi) => wide_fps_schema
                                                .fixed_schema
                                                .borrowed_sort_val(fixed, fi),
                                            FixedPlusStrOutputSlot::Str => {
                                                BorrowedSortVal::German(hgs.str)
                                            }
                                        }
                                    },
                                    &|ks| {
                                        let fk: Vec<u128> =
                                            ks.iter().map(|k| k.expect("non-null").0).collect();
                                        let sk: Vec<GermanStr> =
                                            ks.iter().map(|k| k.expect("non-null").1.str).collect();
                                        wide_fps_schema.decode_keys(&fk, &sk, store_ref)
                                    },
                                ),
                            )
                            .expect("s4 u128 merge");
                            assert_eq!(table.hashes.capacity(), 0);
                            for b in &batches {
                                let uids = b
                                    .column(0)
                                    .as_any()
                                    .downcast_ref::<Int64Array>()
                                    .expect("uid col");
                                let regs = b
                                    .column(1)
                                    .as_any()
                                    .downcast_ref::<Int32Array>()
                                    .expect("region col");
                                let strs = b
                                    .column(2)
                                    .as_any()
                                    .downcast_ref::<StringArray>()
                                    .expect("str col");
                                let cnts = b
                                    .column(3)
                                    .as_any()
                                    .downcast_ref::<Int64Array>()
                                    .expect("cnt col");
                                local_groups += b.num_rows();
                                for r in 0..b.num_rows() {
                                    let uid = uids.value(r);
                                    let key_id = usize::try_from(uid).expect("uid");
                                    assert_eq!(
                                        regs.value(r),
                                        i32::try_from(key_id % 1024).expect("fits i32")
                                    );
                                    let expected_str =
                                        &dict_strings_ref[(key_id * 37) % dict_strings_ref.len()];
                                    assert_eq!(
                                        strs.value(r),
                                        expected_str.as_str(),
                                        "{label}: output string mismatch for uid={uid}"
                                    );
                                    assert_eq!(
                                        cnts.value(r),
                                        ROWS_PER_KEY,
                                        "{label}: exact group count mismatch for uid={uid}"
                                    );
                                    local_rows += cnts.value(r);
                                }
                            }
                        }
                        drop(table);
                        drop(scratch);
                        drop(tracked);
                        (local_groups, local_rows)
                    }));
                }
                let mut g = 0usize;
                let mut r = 0i64;
                for h in handles {
                    let (lg, lr) = h.join().expect("s4 u128 merge join");
                    g += lg;
                    r += lr;
                }
                (g, r)
            });

            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(
                total_groups, DISTINCT_KEYS,
                "{label}: exact distinct group count"
            );
            assert_eq!(
                usize::try_from(total_rows).expect("fits"),
                MATRIX_N,
                "{label}: exact 1,048,576 row conservation"
            );
            assert_eq!(
                snap.str_store_eq_calls, 0,
                "{label}: Fp128 exact keying must invoke 0 StrStore::eq calls"
            );
            assert_eq!(
                snap.merge_string_bytes_hashed, 0,
                "{label}: merge_string_bytes_hashed must be 0"
            );
            assert_eq!(
                snap.string_arena_bytes_copied, 0,
                "{label}: string_arena_bytes_copied must be 0"
            );
            drop(frozen_dicts);
            assert_eq!(pool.reserved(), 0, "{label}: pool must drain to 0");
        }

        // --- 3. Cross-dictionary Fp128 exact merge + StreamingTopK ORDER BY parity ---
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
            let mut ws =
                WorkerState::new_with_pool(&u64_layout, &aggs, &scatter_spec, None, Some(&pool));
            let mut local_dicts = Vec::new();
            let mut arena = StrArena::new();
            let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let mut dict_cache = DictValuesCache::default();
            let mut vx_ctx =
                vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
            let mut bufs = SegmentScratchBufs::default();

            reset_merge_scatter_metrics();
            {
                let mut scratch = WorkerScratch {
                    shared_dicts: &shared_dicts,
                    local_dicts: &mut local_dicts,
                    arena: &mut arena,
                    hasher: &hasher,
                    dict_cache: &mut dict_cache,
                    shared_eval: None,
                    ctx: &mut vx_ctx,
                };
                // Ingest 64 keys from flat dict, then the exact same 64 keys
                // from front-coded dict (distinct dict_slot, identical strings).
                for dict_vals in [flat_dict_arr, front_coded_dict_arr] {
                    let seg_len = 64usize;
                    let uids: Vec<i64> = (0..seg_len)
                        .map(|i| i64::try_from(i).expect("i64"))
                        .collect();
                    let codes: Vec<u32> = (0..seg_len)
                        .map(|i| u32::try_from(i).expect("u32"))
                        .collect();
                    let seg = DecodedSegment {
                        columns: vec![
                            VortexColumn::Primitive {
                                array: PrimitiveArray::new(
                                    Buffer::from(uids),
                                    Validity::NonNullable,
                                ),
                                validity: Mask::new_true(seg_len),
                                offset: 0,
                                len: seg_len,
                            },
                            VortexColumn::Dict {
                                codes: DictCodes::Primitive(PrimitiveArray::new(
                                    Buffer::from(codes),
                                    Validity::NonNullable,
                                )),
                                codes_validity: Mask::new_true(seg_len),
                                values: dict_vals,
                                compacted: None,
                                offset: 0,
                                len: seg_len,
                            },
                        ],
                        len: seg_len,
                    };
                    ws.ingest_segment(&seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                        .expect("cross-dict ingest");
                }
            }
            ws.flush_l2();
            let mut finished = match ws {
                WorkerState::FixedPlusStr(fps) => match fps.lane {
                    FixedPlusStrLane::U64 { main, .. } => main.finish(0, &aggs).expect("finish"),
                    FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
                },
                _ => panic!("expected FixedPlusStr"),
            };
            let frozen_dicts = shared_dicts.freeze().expect("freeze cross dicts");
            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
            let ingest_res = IngestReservationPool::default();
            let ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: Some(&u64_top_k),
                num_key_cols: 2,
                arrow_rows: false,
                store: &store,
                hasher: &hasher,
                output_schema: &u64_output_schema,
                ingest_res: &ingest_res,
            };
            // Combine all 64 keys into one partition so `StreamingTopK` trims
            // 64 -> 25 using `BorrowedSortVal::German` lexical tie-breaking.
            let mut single_part = PartitionInput::<CompactFixed64StrKey>::default();
            for p in 0..finished.flushed.len() {
                single_part.flushed.append(&mut finished.flushed[p]);
                single_part.scattered.append(&mut finished.scattered[p]);
            }
            let part_inputs = vec![single_part];
            let mut tracked = TrackedReservation::new("wave_s4_cross_dict_topk", &pool);
            let batches = execute_merge_partitions_for_test(
                part_inputs,
                &ctx,
                &mut tracked,
                owner_region_max_groups::<CompactFixed64StrKey>(
                    ctx.aggs,
                    OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                    None,
                )
                .expect("pool fits"),
                &|k_opt, ci| {
                    let k = k_opt.expect("non-null");
                    match u64_fps_schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => u64_fps_schema
                            .fixed_schema
                            .borrowed_sort_val(u128::from(k.fixed), fi),
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                    }
                },
                &|ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null").fixed))
                        .collect();
                    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                    u64_fps_schema.decode_keys(&fk, &sk, &store)
                },
            )
            .expect("cross-dict topk merge");
            let mut emitted: Vec<(i64, String, i64)> = Vec::new();
            for b in &batches {
                let uids = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("uid");
                let strs = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("str");
                let cnts = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt");
                for r in 0..b.num_rows() {
                    emitted.push((uids.value(r), strs.value(r).to_owned(), cnts.value(r)));
                }
            }
            assert_eq!(
                emitted.len(),
                TOP_K_LIMIT,
                "Top-K must emit exactly 25 rows"
            );
            for (rank, (uid, phrase, cnt)) in emitted.iter().enumerate() {
                assert_eq!(*uid, i64::try_from(rank).expect("i64"));
                assert_eq!(phrase.as_str(), dict_strings[rank].as_str());
                assert_eq!(
                    *cnt, 2,
                    "cross-dictionary equal strings must merge to count 2"
                );
            }
            let snap = merge_scatter_metrics_snapshot();
            assert_eq!(snap.str_store_eq_calls, 0);
            assert_eq!(snap.merge_string_bytes_hashed, 0);
            assert_eq!(snap.string_arena_bytes_copied, 0);
            drop(tracked);
            drop(finished);
            drop(local_dicts);
            drop(frozen_dicts);
            assert_eq!(pool.reserved(), 0);
        }

        // --- 4. Positive controls proving counters are non-vacuous ---
        {
            reset_merge_scatter_metrics();
            let mut arena = StrArena::new();
            let payload_a = b"wave_s4_positive_control_arena_string_alpha";
            let payload_b = b"wave_s4_positive_control_arena_string_bravo";
            let gs_a = GermanStr::from_bytes_in_arena(payload_a, &mut arena);
            let gs_b = GermanStr::from_bytes_in_arena(payload_b, &mut arena);
            let expected_copied = (payload_a.len() + payload_b.len()) as u64;
            assert_eq!(
                merge_scatter_metrics_snapshot().string_arena_bytes_copied,
                expected_copied,
                "positive control: StrArena copy must increment string_arena_bytes_copied"
            );

            let worker_arenas = vec![arena.into_vec()];
            let store = StrStore::new(&[], &worker_arenas);
            assert!(store.eq(gs_a, gs_a));
            assert!(!store.eq(gs_a, gs_b));
            assert_eq!(
                merge_scatter_metrics_snapshot().str_store_eq_calls,
                2,
                "positive control: StrStore::eq must increment str_store_eq_calls"
            );
        }

        // --- 5. Single-flight concurrent Fp128 build, tight-pool refusal, and
        //        mixed dict + plain keys with NULL vs "" separation ---
        {
            use std::sync::Barrier;

            // 5a. Concurrent single-flight build: 4 threads racing on the same
            //     dictionary slot must execute strictly 1 Fp128 table build and
            //     return identical `Arc<Vec<[u64; 2]>>` pointers with exact
            //     single-allocation memory reservation.
            let sf_strings: Vec<String> = (0..1024usize)
                .map(|i| format!("wyrd_single_flight_fp128_entry_{i:04}"))
                .collect();
            let sf_arr =
                VarBinViewArray::from_iter_str(sf_strings.iter().map(String::as_str)).into_array();
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let reg = SharedBorrowedDictRegistry::new(&pool, false);
            let mut vx_ctx =
                vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
            let (slot, decoded) = reg
                .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
                .expect("register decoded dict");
            let before_fp_reserved = pool.reserved();
            let expected_fp_bytes =
                sf_strings.len() * size_of::<[u64; 2]>() + size_of::<Vec<[u64; 2]>>();

            let barrier = Barrier::new(4);
            let results: Vec<_> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(4);
                for _ in 0..4 {
                    let reg_ref = &reg;
                    let dec_ref = &decoded;
                    let bar_ref = &barrier;
                    handles.push(scope.spawn(move || {
                        bar_ref.wait();
                        reg_ref
                            .entry_fp128_for_decoded(slot, dec_ref)
                            .expect("single-flight entry_fp128_for_decoded")
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("single-flight worker join"))
                    .collect()
            });
            assert_eq!(
                reg.fp128_build_count(),
                1,
                "4 concurrent workers on same slot must build Fp128 table strictly once"
            );
            for r in &results[1..] {
                assert!(
                    Arc::ptr_eq(&results[0], r),
                    "all concurrent workers must share the exact same Arc<Vec<[u64; 2]>>"
                );
            }
            assert_eq!(results[0].len(), sf_strings.len());
            assert_eq!(results[0].capacity(), sf_strings.len());
            assert_eq!(
                pool.reserved() - before_fp_reserved,
                expected_fp_bytes,
                "single-flight Fp128 reservation must match exact Vec bytes with zero 2x peak"
            );
            drop(results);
            drop(decoded);
            drop(reg);
            assert_eq!(pool.reserved(), 0, "single-flight pool must drain to 0");

            // 5b. Tight-pool admission refusal: pool with headroom smaller than
            //     `expected_fp_bytes` must fail with `ResourcesExhausted`, perform
            //     0 builds, and drain back to 0 on drop.
            let dict_bytes_only = {
                let probe_pool: Arc<dyn MemoryPool> =
                    Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
                let probe_reg = SharedBorrowedDictRegistry::new(&probe_pool, false);
                let _ = probe_reg
                    .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
                    .expect("probe dict");
                let used = probe_pool.reserved();
                drop(probe_reg);
                assert_eq!(probe_pool.reserved(), 0);
                used
            };
            let tight_limit = dict_bytes_only + expected_fp_bytes.saturating_sub(1);
            let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
            let tight_reg = SharedBorrowedDictRegistry::new(&tight_pool, false);
            let (tight_slot, tight_decoded) = tight_reg
                .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
                .expect("register dict inside tight pool");
            let err = tight_reg
                .entry_fp128_for_decoded(tight_slot, &tight_decoded)
                .expect_err("tight pool must refuse Fp128 allocation");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
            assert_eq!(
                tight_reg.fp128_build_count(),
                0,
                "refused Fp128 reservation must perform 0 builds"
            );
            drop(tight_decoded);
            drop(tight_reg);
            assert_eq!(tight_pool.reserved(), 0, "tight pool must drain to 0");

            // 5c. Mixed dict (Fp128) + plain (VarBinView) keys AND NULL vs ""
            //     separation in FixedPlusStr (`u64` lane).
            let mix_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let mix_shared_dicts = SharedBorrowedDictRegistry::new(&mix_pool, false);
            let mut mix_ws = WorkerState::new_with_pool(
                &u64_layout,
                &aggs,
                &scatter_spec,
                None,
                Some(&mix_pool),
            );
            let mut mix_local_dicts = Vec::new();
            let mut mix_arena = StrArena::new();
            let mix_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let mut mix_dict_cache = DictValuesCache::default();
            let mut mix_bufs = SegmentScratchBufs::default();

            let long_str = "wyrd_mixed_dict_and_plain_long_string_payload";
            let mix_dict_vals =
                VarBinViewArray::from_iter_nullable_str([Some(long_str), Some(""), None])
                    .into_array();
            let plain_arrow: ArrayRef =
                Arc::new(StringArray::from(vec![Some(long_str), Some(""), None]));

            {
                let mut scratch = WorkerScratch {
                    shared_dicts: &mix_shared_dicts,
                    local_dicts: &mut mix_local_dicts,
                    arena: &mut mix_arena,
                    hasher: &mix_hasher,
                    dict_cache: &mut mix_dict_cache,
                    shared_eval: None,
                    ctx: &mut vx_ctx,
                };
                // Segment 0: Dict-encoded (Fp128 + FP128_NULL + empty_str).
                let seg_dict = DecodedSegment {
                    columns: vec![
                        VortexColumn::Primitive {
                            array: PrimitiveArray::new(
                                Buffer::from(vec![7i64, 7i64, 7i64]),
                                Validity::NonNullable,
                            ),
                            validity: Mask::new_true(3),
                            offset: 0,
                            len: 3,
                        },
                        VortexColumn::Dict {
                            codes: DictCodes::Primitive(PrimitiveArray::new(
                                Buffer::from(vec![0u32, 1u32, 2u32]),
                                Validity::NonNullable,
                            )),
                            codes_validity: Mask::from_iter([true, true, false]),
                            values: mix_dict_vals,
                            compacted: None,
                            offset: 0,
                            len: 3,
                        },
                    ],
                    len: 3,
                };
                // Segment 1: Plain Arrow StringArray (arena GermanStr + GermanStr::NULL + empty_str).
                let seg_plain = DecodedSegment {
                    columns: vec![
                        VortexColumn::Primitive {
                            array: PrimitiveArray::new(
                                Buffer::from(vec![7i64, 7i64, 7i64]),
                                Validity::NonNullable,
                            ),
                            validity: Mask::new_true(3),
                            offset: 0,
                            len: 3,
                        },
                        VortexColumn::ArrowFallback {
                            array: plain_arrow,
                            offset: 0,
                            len: 3,
                        },
                    ],
                    len: 3,
                };
                mix_ws
                    .ingest_segment(&seg_dict, &aggs, &scatter_spec, &mut scratch, &mut mix_bufs)
                    .expect("ingest dict seg");
                mix_ws
                    .ingest_segment(
                        &seg_plain,
                        &aggs,
                        &scatter_spec,
                        &mut scratch,
                        &mut mix_bufs,
                    )
                    .expect("ingest plain seg");
            }
            mix_ws.flush_l2();
            let (mut fin_main, mut fin_empty) = match mix_ws {
                WorkerState::FixedPlusStr(fps) => match fps.lane {
                    FixedPlusStrLane::U64 { main, empty_str } => (
                        main.finish(0, &aggs).expect("finish"),
                        empty_str
                            .expect("empty_str must be populated")
                            .finish(0, &aggs)
                            .expect("finish"),
                    ),
                    FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
                },
                _ => panic!("expected FixedPlusStr"),
            };
            let mix_frozen = mix_shared_dicts.freeze().expect("freeze mix dicts");
            let mix_arenas = vec![mix_arena.into_vec()];
            let mix_store = StrStore::new(mix_frozen.as_slice(), &mix_arenas);
            let mix_ingest_res = IngestReservationPool::default();
            let mix_ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                num_key_cols: 2,
                arrow_rows: false,
                store: &mix_store,
                hasher: &mix_hasher,
                output_schema: &u64_output_schema,
                ingest_res: &mix_ingest_res,
            };
            let main_inputs: Vec<PartitionInput<CompactFixed64StrKey>> =
                (0..fin_main.flushed.len())
                    .map(|p| PartitionInput {
                        flushed: std::mem::take(&mut fin_main.flushed[p]),
                        scattered: std::mem::take(&mut fin_main.scattered[p]),
                        ..Default::default()
                    })
                    .collect();
            let empty_inputs: Vec<PartitionInput<u64>> = (0..fin_empty.flushed.len())
                .map(|p| PartitionInput {
                    flushed: std::mem::take(&mut fin_empty.flushed[p]),
                    scattered: std::mem::take(&mut fin_empty.scattered[p]),
                    ..Default::default()
                })
                .collect();

            let mut mix_tracked = TrackedReservation::new("wave_s4_mixed_merge", &mix_pool);
            let mut main_batches = execute_merge_partitions_for_test(
                main_inputs,
                &mix_ctx,
                &mut mix_tracked,
                owner_region_max_groups::<CompactFixed64StrKey>(
                    mix_ctx.aggs,
                    OwnerRegionShare::from_pool_headroom(&mix_pool, 1, 0).bytes(),
                    None,
                )
                .expect("pool fits"),
                &|k_opt, ci| {
                    let k = k_opt.expect("non-null");
                    match u64_fps_schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => u64_fps_schema
                            .fixed_schema
                            .borrowed_sort_val(u128::from(k.fixed), fi),
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                    }
                },
                &|ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null").fixed))
                        .collect();
                    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                    u64_fps_schema.decode_keys(&fk, &sk, &mix_store)
                },
            )
            .expect("mixed main merge");
            let mut empty_batches = execute_merge_partitions_for_test(
                empty_inputs,
                &mix_ctx,
                &mut mix_tracked,
                owner_region_max_groups::<u64>(
                    mix_ctx.aggs,
                    OwnerRegionShare::from_pool_headroom(&mix_pool, 1, 0).bytes(),
                    None,
                )
                .expect("pool fits"),
                &|k_opt, ci| {
                    let fixed = u128::from(k_opt.expect("non-null"));
                    match u64_fps_schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => {
                            u64_fps_schema.fixed_schema.borrowed_sort_val(fixed, fi)
                        }
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::Slice(Some(b"")),
                    }
                },
                &|ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null")))
                        .collect();
                    let sk = vec![GermanStr::EMPTY; fk.len()];
                    u64_fps_schema.decode_keys(&fk, &sk, &mix_store)
                },
            )
            .expect("mixed empty_str merge");
            main_batches.append(&mut empty_batches);

            let mut rows: Vec<(i64, Option<String>, i64)> = Vec::new();
            for b in &main_batches {
                let uids = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("uid");
                let strs = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("str");
                let cnts = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt");
                for r in 0..b.num_rows() {
                    let s = if strs.is_null(r) {
                        None
                    } else {
                        Some(strs.value(r).to_owned())
                    };
                    rows.push((uids.value(r), s, cnts.value(r)));
                }
            }
            rows.sort();
            assert_eq!(
                rows,
                vec![
                    (7, None, 2),
                    (7, Some(String::new()), 2),
                    (7, Some(long_str.to_owned()), 2),
                ],
                "mixed dict + plain keys must merge identical strings, merge NULLs, and separate NULL from empty string"
            );
            drop(mix_tracked);
            drop(fin_main);
            drop(fin_empty);
            drop(mix_local_dicts);
            drop(mix_frozen);
            assert_eq!(mix_pool.reserved(), 0, "mixed pool must drain to 0");
        }
    }

    /// Verifies that direct source-run partition merge folds `FlushedPart` and
    /// RLE-encoded `PartitionScatter` runs directly through [`SubSplitFilter`]
    /// into bounded owner storage, refining 8-way on overflow without
    /// allocating or scattering destination key slabs, while preserving exact
    /// counts, RLE multiplicities, non-zero-column `SUM`, cancellation polling,
    /// and zero residual memory reservations.
    ///
    /// # Panics
    ///
    /// Panics if setup fails or the result or memory contract is violated.
    #[test]
    fn partition_merge_folds_source_runs_without_destination_slabs() {
        use std::collections::HashMap;
        use std::sync::Arc;

        use arrow::array::Int64Array;
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        use super::super::agg_state::{
            AccSlot, AggKind, AggregateOutputMode, ScatterSpec, TypedScatterCol,
        };
        use super::super::german_str::{BYTE_HASHER_SEED, StrStore};
        use super::super::memory::IngestReservationPool;
        use super::super::partitions::{
            FlushedPart, PartitionInput, PartitionScatter, merge_scatter_metrics_snapshot,
            reset_merge_scatter_metrics,
        };
        use super::super::top_k::BorrowedSortVal;
        use super::{
            MergeContext, MergeScratch, MergeTable, MergeWorkerState, TrackedReservation,
            execute_merge_partition_inner, execute_merge_partition_with_max_groups,
        };

        reset_merge_scatter_metrics();

        let aggs = vec![AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        assert!(scatter_spec.cols.is_empty());
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("cnt", DataType::Int64, false),
        ]));
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
        let ingest_res = IngestReservationPool::default();

        let build_input = || -> (PartitionInput<u64>, HashMap<u64, i64>) {
            let mut expected: HashMap<u64, i64> = HashMap::new();
            let mut fl_keys = Vec::with_capacity(256);
            let mut fl_accs = Vec::with_capacity(256);
            for k in 0..256u64 {
                let c = (k % 7) + 1;
                fl_keys.push(k);
                fl_accs.push(AccSlot { lo: c, hi: 0 });
                *expected.entry(k).or_default() += i64::try_from(c).expect("fits");
            }
            let mut scattered = Vec::new();
            for chunk_idx in 0..2u64 {
                let mut sp = PartitionScatter::<u64>::new(&scatter_spec);
                for i in 0..1_200u64 {
                    let k = (chunk_idx * 900 + i) % 2_000;
                    let rl = u16::try_from((i % 11) + 1).expect("fits in u16");
                    sp.keys.push(k);
                    sp.run_lens.push(rl);
                    *expected.entry(k).or_default() += i64::from(rl);
                }
                scattered.push(sp);
            }
            (
                PartitionInput {
                    flushed: vec![FlushedPart {
                        keys: fl_keys,
                        accs: fl_accs,
                        depot: None,
                    }],
                    scattered,
                    spills: Vec::new(),
                    null_acc: None,
                },
                expected,
            )
        };

        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            store: &store,
            hasher: &hasher,
            output_schema: &output_schema,
            ingest_res: &ingest_res,
        };
        let key_sort = |k_opt: Option<u64>, _ci: usize| {
            BorrowedSortVal::I64(k_opt.map(|k| i64::try_from(k).expect("fits")))
        };
        let decode_keys = |ks: &[Option<u64>]| -> DataFusionResult<Vec<ArrayRef>> {
            let arr = Int64Array::from_iter_values(
                ks.iter()
                    .map(|k| i64::try_from(k.expect("non-null")).expect("fits")),
            );
            Ok(vec![Arc::new(arr) as ArrayRef])
        };

        let collect_map = |batches: &[RecordBatch]| -> HashMap<u64, i64> {
            let mut map = HashMap::new();
            for b in batches {
                let ks = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("k col");
                let cs = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt col");
                for r in 0..b.num_rows() {
                    let key = u64::try_from(ks.value(r)).expect("non-negative");
                    let prev = map.insert(key, cs.value(r));
                    assert!(prev.is_none(), "duplicate output key {key} in merge");
                }
            }
            map
        };

        // 1. Direct source-run fold with tight max_groups = 128 forcing
        //    multi-level 8-way SubSplitFilter subdivision (2,000 keys > 128).
        let (inp, expected) = build_input();
        let mut scratch = MergeScratch::new(aggs.len());
        let mut reusable_table = MergeTable::<u64>::new(&aggs);
        let mut tracked = TrackedReservation::new("direct_source_fold::test", &pool);
        tracked
            .sync_exact(scratch.allocated_bytes())
            .expect("sync initial");

        let batches = execute_merge_partition_inner(
            inp,
            &ctx,
            &mut tracked,
            MergeWorkerState {
                output: None,
                scratch: &mut scratch,
                reusable_table: &mut reusable_table,
                max_groups: 128,
                radix_shift: PartitionPlan::default_plan().radix_shift(),
                cancel: None,
            },
            (&key_sort, &decode_keys),
        )
        .expect("direct source-run fold succeeds");

        let snap = merge_scatter_metrics_snapshot();
        assert!(
            snap.direct_source_fold_subdivisions > 0 && snap.direct_source_fold_subdivisions <= 9,
            "tight group cap must force bounded 2-level 8-way SubSplitFilter subdivision (got {})",
            snap.direct_source_fold_subdivisions
        );
        assert!(
            snap.direct_source_fold_passes >= 8 && snap.direct_source_fold_passes <= 73,
            "subdivided merge must stay within upper 2-level source-run pass budget (got {})",
            snap.direct_source_fold_passes
        );
        assert!(
            reusable_table.keys.capacity() <= 512,
            "bounded owner table capacity must stay bounded across subdivisions (got {})",
            reusable_table.keys.capacity()
        );

        let got = collect_map(&batches);
        assert_eq!(
            got, expected,
            "direct source-run fold counts and RLE multiplicities must match exact truth"
        );

        // 2. Parity check against unsplit fold.
        let (inp_unsplit, _) = build_input();
        let mut unsplit_tracked = TrackedReservation::new("direct_source_fold::baseline", &pool);
        let baseline_batches = execute_merge_partition_with_max_groups(
            inp_unsplit,
            &ctx,
            &mut unsplit_tracked,
            usize::MAX,
            &key_sort,
            &decode_keys,
        )
        .expect("unsplit baseline succeeds");
        assert_eq!(got, collect_map(&baseline_batches));

        drop(reusable_table);
        drop(scratch);
        tracked.sync_exact(0).expect("release reservation");
        drop(unsplit_tracked);
        assert_eq!(pool.reserved(), 0, "pool must drain to 0");

        // 3. Non-zero-column aggregate (`SUM(Int64)`) direct source-run fold
        //    with forced subdivision, plus cancellation polling check.
        let sum_aggs = vec![AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        }];
        let sum_spec = ScatterSpec::build(&sum_aggs);
        assert!(!sum_spec.cols.is_empty());
        let sum_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
        ]));
        let mut expected_sum: HashMap<u64, i64> = HashMap::new();
        let mut sum_sp = PartitionScatter::<u64>::new(&sum_spec);
        for i in 0..400u64 {
            let k = i % 200;
            let v = i64::try_from((i % 13) + 1).expect("fits");
            sum_sp.keys.push(k);
            if let TypedScatterCol::I64(vals) = &mut sum_sp.cols[0] {
                vals.push_opt(Some(v));
            }
            *expected_sum.entry(k).or_default() += v;
        }
        let sum_ctx = MergeContext {
            aggs: &sum_aggs,
            scatter_spec: &sum_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            store: &store,
            hasher: &hasher,
            output_schema: &sum_schema,
            ingest_res: &ingest_res,
        };
        let mut sum_tracked = TrackedReservation::new("direct_source_fold::sum", &pool);
        let sum_batches = execute_merge_partition_with_max_groups(
            PartitionInput {
                flushed: Vec::new(),
                scattered: vec![sum_sp],
                spills: Vec::new(),
                null_acc: None,
            },
            &sum_ctx,
            &mut sum_tracked,
            64,
            &key_sort,
            &decode_keys,
        )
        .expect("non-zero-column direct source-run fold succeeds");
        assert_eq!(collect_map(&sum_batches), expected_sum);
        drop(sum_tracked);
        assert_eq!(pool.reserved(), 0);

        // 4. Cancellation polling aborts production `aggregate_output_partition_with_cancel` cleanly.
        let cancel_token = CancellationToken::new();
        cancel_token.cancel();
        let (inp_cancel, _) = build_input();
        let mut opt_cancel = Some(inp_cancel);
        let cancel_plan = PartitionPlan::default_plan();
        let cancel_parts: Box<[PartitionSlot<u64>]> = (0..cancel_plan.num_partitions())
            .map(|p| Mutex::new(if p == 0 { opt_cancel.take() } else { None }))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let dict_reg = super::super::german_str::SharedBorrowedDictRegistry::new(&pool, false);
        let frozen_dicts = dict_reg.freeze().expect("freeze empty dicts");
        let fixed_schema = super::super::key_layout::FixedKeySchema::try_new(
            &[(0, DataType::Int64, false)],
            64,
            false,
        )
        .expect("FixedU64 schema");
        let mut data = super::super::partitions::IngestPartitions::FixedU64 {
            schema: fixed_schema,
            parts: cancel_parts,
        };
        let cancel_ingest = super::super::partitions::IngestOutput {
            borrowed_dicts: frozen_dicts,
            worker_arenas: Vec::new(),
            partition_plan: cancel_plan,
            merge_grant: super::MergeAdmission::acquire(&mut data, &aggs, None, &pool, 1)
                .expect("admission"),
            data,
            total_rows: 1,
            ingest_reservations: IngestReservationPool::default(),
        };
        let cancel_err = super::aggregate_output_partition_with_cancel(
            super::MergeRunRequest {
                out_part: 0,
                num_out_parts: 1,
                ingest: &cancel_ingest,
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                output_schema: &output_schema,
                memory_pool: &pool,
            },
            Some(&cancel_token),
        )
        .expect_err("cancelled token must abort production aggregate_output_partition_with_cancel");
        assert!(cancel_err.to_string().contains("cancelled"));
        drop(cancel_ingest);

        // 5. Mid-execution cancellation: token starts live, flips during the first
        //    leaf emission callback, and aborts the next recursive child before completion.
        let mid_cancel = CancellationToken::new();
        let mid_cancel_clone = mid_cancel.clone();
        let decode_keys_mid_cancel = move |ks: &[Option<u64>]| -> DataFusionResult<Vec<ArrayRef>> {
            mid_cancel_clone.cancel();
            let vals: Vec<Option<i64>> = ks
                .iter()
                .map(|opt| opt.map(|k| i64::try_from(k).expect("fits i64")))
                .collect();
            Ok(vec![Arc::new(Int64Array::from(vals)) as ArrayRef])
        };
        let (inp_mid, _) = build_input();
        let mut mid_scratch = MergeScratch::new(aggs.len());
        let mut mid_table = MergeTable::<u64>::new(&aggs);
        let mut mid_tracked = TrackedReservation::new("direct_source_fold::mid_cancel", &pool);
        mid_tracked
            .sync_exact(mid_scratch.allocated_bytes())
            .expect("sync initial");
        let mid_err = execute_merge_partition_inner(
            inp_mid,
            &ctx,
            &mut mid_tracked,
            MergeWorkerState {
                output: None,
                scratch: &mut mid_scratch,
                reusable_table: &mut mid_table,
                max_groups: 128,
                radix_shift: PartitionPlan::default_plan().radix_shift(),
                cancel: Some(&mid_cancel),
            },
            (&key_sort, &decode_keys_mid_cancel),
        )
        .expect_err("mid-execution cancellation must abort remaining SubSplitFilter leaves");
        assert!(mid_err.to_string().contains("cancelled"));
        drop(mid_table);
        drop(mid_scratch);
        drop(mid_tracked);
        assert_eq!(pool.reserved(), 0);
    }

    /// Regression for variable-width Top-K borrowed string admission on
    /// both `Infinite` (`UnboundedMemoryPool`) and `Finite` (`GreedyMemoryPool`)
    /// pools: long string sort keys must never exhaust an undersized phase grant
    /// and must settle to 0 on completion.
    ///
    /// # Panics
    ///
    /// Panics if either pool fails to return four groups or retains a charge.
    #[test]
    fn vortex_topk_long_string_payloads_admitted_on_infinite_and_finite_pools() {
        use super::super::german_str::{GermanStr, HashedGermanStr, StrArena};
        use super::super::key_layout::StrKeySchema;
        use super::super::top_k::{TopKSortCol, TopKSpec};
        use datafusion::execution::memory_pool::UnboundedMemoryPool;

        let pools: Vec<(&str, Arc<dyn MemoryPool>)> = vec![
            ("infinite", Arc::new(UnboundedMemoryPool::default())),
            ("finite", Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024))),
        ];
        let aggs = vec![AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        let top_k = TopKSpec {
            limit: 4,
            sort_cols: Arc::from([TopKSortCol {
                output_col: 0,
                descending: true,
                nulls_first: false,
            }]),
        };
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8, false),
            Field::new("c", DataType::Int64, false),
        ]));
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let plan = PartitionPlan::default_plan();

        for (label, pool) in pools {
            let mut arena = StrArena::new();
            let mut keys = Vec::new();
            let mut accs = Vec::new();
            // 8 distinct 64 KiB string keys (512 KiB total owned payload).
            for i in 0..8usize {
                let payload = format!("k{i:02}_{}", "x".repeat(64 * 1024));
                let gs = GermanStr::from_bytes_in_arena(payload.as_bytes(), &mut arena);
                let h = hasher.hash_bytes(payload.as_bytes());
                keys.push(HashedGermanStr { str: gs, hash: h });
                let mut slot = AccSlot::init(&AggKind::CountStar);
                slot.add_count(1);
                accs.push(slot);
            }
            let arena_vec = arena.into_vec();
            let mut parts_vec: Vec<Option<PartitionInput<HashedGermanStr>>> =
                (0..plan.num_partitions()).map(|_| None).collect();
            parts_vec[0] = Some(PartitionInput {
                flushed: vec![FlushedPart {
                    keys,
                    accs,
                    depot: None,
                }],
                scattered: Vec::new(),
                spills: Vec::new(),
                null_acc: None,
            });
            let parts: Box<[PartitionSlot<HashedGermanStr>]> =
                parts_vec.into_iter().map(Mutex::new).collect();
            let dict_reg = super::super::german_str::SharedBorrowedDictRegistry::new(&pool, false);
            let frozen_dicts = dict_reg.freeze().expect("freeze");
            let mut data = super::super::partitions::IngestPartitions::GermanStr {
                schema: StrKeySchema {
                    proj_col: 0,
                    data_type: DataType::Utf8,
                    nullable: false,
                },
                parts,
            };
            let merge_grant =
                super::MergeAdmission::acquire(&mut data, &aggs, Some(&top_k), &pool, 1)
                    .expect("long-string top-k admission must succeed");
            let ingest = super::super::partitions::IngestOutput {
                borrowed_dicts: frozen_dicts,
                worker_arenas: vec![arena_vec],
                partition_plan: plan,
                data,
                total_rows: 8,
                ingest_reservations: IngestReservationPool::default(),
                merge_grant,
            };
            let retained = super::aggregate_output_partition_with_cancel(
                super::MergeRunRequest {
                    out_part: 0,
                    num_out_parts: 1,
                    ingest: &ingest,
                    aggs: &aggs,
                    scatter_spec: &scatter_spec,
                    mode: AggregateOutputMode::Final,
                    having: &[],
                    top_k: Some(&top_k),
                    output_schema: &output_schema,
                    memory_pool: &pool,
                },
                None,
            )
            .unwrap_or_else(|e| panic!("{label} long-string top-k must succeed: {e}"));
            assert_eq!(retained.total_rows(), 4, "{label}: top-4 rows");
            drop(retained);
            drop(ingest);
            assert_eq!(
                pool.reserved(),
                0,
                "{label}: all reservations must settle to 0"
            );
        }
    }

    /// Refusal must precede the decoder even when many keys borrow one payload.
    #[test]
    fn variable_width_output_refuses_before_decode() {
        use super::super::german_str::{HashedGermanStr, StrArena};
        for (dt, len, rows, limit) in [
            (DataType::Utf8, 16 * 1024, 16, 256 * 1024 - 1),
            (DataType::Utf8View, 13, 1, 1024),
            (DataType::BinaryView, 13, 1, 1024),
            (DataType::Utf8View, 9000, 2, 32 * 1024),
        ] {
            let mut arena = StrArena::new();
            let string = GermanStr::from_bytes_in_arena(&vec![b'x'; len], &mut arena);
            let arenas = [arena.into_vec()];
            let keys = [Some(HashedGermanStr {
                str: string,
                hash: 1,
            }); 16];
            let aggs = [AggKind::CountStar];
            let schema = Arc::new(Schema::new(vec![
                Field::new("s", dt, false),
                Field::new("n", DataType::Int64, false),
            ]));
            let ctx = MergeContext {
                aggs: &aggs,
                scatter_spec: &ScatterSpec::build(&aggs),
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                num_key_cols: 1,
                arrow_rows: false,
                store: &StrStore::new(&[], &arenas),
                hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
                output_schema: &schema,
                ingest_res: &IngestReservationPool::default(),
            };
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
            let mut output = MemoryConsumer::new("output").register(&pool);
            let mut executor = LeafBucketExecutor {
                table: &mut MergeTable::new(&aggs),
                topk_heap: None,
                out_batches: Vec::new(),
                output: Some(&mut output),
            };
            let result = executor.emit(
                &ctx,
                &keys[..rows],
                &[AccSlot::init(&aggs[0]); 16][..rows],
                &|_| panic!("decoder ran before admission"),
            );
            assert!(matches!(
                result,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert!(executor.out_batches.is_empty());
            assert_eq!(pool.reserved(), 0);
        }
    }

    /// The compact main selector must never inherit the empty-string lane's limit.
    #[test]
    fn composite_top_k_dominant_empty_lane() {
        for rows in [0, 2] {
            for pool in [
                Arc::new(GreedyMemoryPool::new(2 << 20)) as Arc<dyn MemoryPool>,
                Arc::new(UnboundedMemoryPool::default()),
            ] {
                assert_composite_top_k(1, rows, 128, pool);
            }
        }
    }

    /// Reuses one frozen dictionary entry across 128 distinct composite groups.
    /// The selected strings alone exceed the entire merge grant if copied.
    ///
    /// # Panics
    ///
    /// Panics on admission failure, incorrect tie ordering or leaked reservations.
    #[test]
    fn vortex_topk_shared_dictionary_composite_groups_borrow_one_string() {
        assert_composite_top_k(1, 128, 0, Arc::new(GreedyMemoryPool::new(2 << 20)));
    }

    /// Numeric ordering must leave the owner share available to the merge table
    /// even when unrelated dictionary storage exceeds the remaining grant.
    ///
    /// # Panics
    ///
    /// Panics on admission failure, incorrect counts or leaked reservations.
    #[test]
    fn vortex_topk_numeric_sort_with_large_string_storage_on_finite_pool() {
        assert_composite_top_k(2, 128, 0, Arc::new(GreedyMemoryPool::new(2 << 20)));
    }

    /// Runs the same composite groups ordered by string or count, then by id.
    ///
    /// # Panics
    ///
    /// Panics if the fixture cannot be built or the bounded merge returns
    /// anything other than the sixteen largest ids in descending order.
    fn assert_composite_top_k(
        primary: usize,
        main_rows: u64,
        empty_rows: u64,
        pool: Arc<dyn MemoryPool>,
    ) {
        use super::super::german_str::SharedBorrowedDictRegistry;
        use super::super::key_layout::CompactFixed64StrKey;

        let registry = SharedBorrowedDictRegistry::new(&pool, false);
        let bytes = vec![b'x'; 16 * 1024];
        let (handle, hash) = registry
            .register_constant(&bytes)
            .expect("shared dictionary");
        let string = GermanStr::from_dict_entry(&bytes, handle.slot(), handle.code());
        if primary == 2 {
            registry
                .register_constant(&vec![b'y'; 512 * 1024])
                .expect("large dictionary");
        }
        let borrowed_dicts = registry.freeze().expect("freeze");
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("s", DataType::Utf8, false),
            Field::new("c", DataType::Int64, false),
        ]));
        let fields = output_schema.fields();
        let KeyLayout::FixedPlusStr(schema) =
            KeyLayout::choose(&[(0, Arc::clone(&fields[0])), (1, Arc::clone(&fields[1]))])
        else {
            panic!("expected composite layout");
        };
        let plan = PartitionPlan::with_bits(4);
        let main: Box<[_]> = (0..plan.num_partitions())
            .map(|_| Mutex::new(None))
            .collect();
        *main[0].lock().expect("partition") = Some(PartitionInput {
            flushed: vec![FlushedPart {
                keys: (0..main_rows)
                    .map(|id| CompactFixed64StrKey::new(id, string, hash))
                    .collect(),
                accs: (1..=main_rows).map(|lo| AccSlot { lo, hi: 0 }).collect(),
                depot: None,
            }],
            scattered: Vec::new(),
            spills: Vec::new(),
            null_acc: None,
        });
        let empty_str: Box<[_]> = (0..plan.num_partitions())
            .map(|_| Mutex::new(None))
            .collect();
        if empty_rows > 0 {
            *empty_str[0].lock().expect("empty-string partition") = Some(PartitionInput {
                flushed: vec![FlushedPart {
                    keys: (0..empty_rows).collect(),
                    accs: (1..=empty_rows).map(|lo| AccSlot { lo, hi: 0 }).collect(),
                    depot: None,
                }],
                scattered: Vec::new(),
                spills: Vec::new(),
                null_acc: None,
            });
        }
        let mut data = IngestPartitions::FixedPlusStr {
            schema,
            lanes: FixedPlusStrPartitions::U64 { main, empty_str },
        };
        let aggs = [AggKind::CountStar];
        let top = TopKSpec {
            limit: if empty_rows == 0 { 16 } else { 128 },
            sort_cols: [primary, 0]
                .into_iter()
                .map(|output_col| TopKSortCol {
                    output_col,
                    descending: true,
                    nulls_first: false,
                })
                .collect(),
        };
        let before = pool.reserved();
        let merge_grant =
            MergeAdmission::acquire(&mut data, &aggs, Some(&top), &pool, 1).expect("bounded grant");
        assert!(pool.reserved() - before < top.limit * bytes.len());
        let ingest = IngestOutput {
            borrowed_dicts,
            worker_arenas: Vec::new(),
            partition_plan: plan,
            data,
            total_rows: main_rows + empty_rows,
            ingest_reservations: IngestReservationPool::default(),
            merge_grant,
        };
        let batches = aggregate_output_partition_with_cancel(
            MergeRunRequest {
                out_part: 0,
                num_out_parts: 1,
                ingest: &ingest,
                aggs: &aggs,
                scatter_spec: &ScatterSpec::build(&aggs),
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: Some(&top),
                output_schema: &output_schema,
                memory_pool: &pool,
            },
            None,
        )
        .expect("bounded composite Top-K")
        .into_batches();
        let expected: Vec<_> = [main_rows, empty_rows]
            .into_iter()
            .filter(|&n| n > 0)
            .collect();
        assert_eq!(batches.len(), expected.len());
        for (batch, rows) in batches.iter().zip(expected) {
            let rows = rows.cast_signed();
            let start = (rows - i64::try_from(top.limit).expect("small limit")).max(0);
            let ids = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("ids");
            let counts = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("counts");
            assert_eq!(
                ids.values().as_ref(),
                (start..rows).rev().collect::<Vec<i64>>()
            );
            assert_eq!(
                counts.values().as_ref(),
                (start + 1..=rows).rev().collect::<Vec<i64>>()
            );
        }
        drop(ingest);
        assert_eq!(
            pool.reserved(),
            batches
                .iter()
                .map(RecordBatch::get_array_memory_size)
                .sum::<usize>()
        );
        drop(batches);
        assert_eq!(pool.reserved(), 0);
    }

    /// Exercises real output streams over a published four-owner ingest.
    ///
    /// # Panics
    ///
    /// Panics if partition zero fails, the pending grant disappears early,
    /// or unpolled siblings leave a charge on the retained plan.
    #[tokio::test]
    async fn vortex_multi_partition_drop_unpolled_streams_releases_grant_with_plan_alive() {
        use super::super::{VortexAggregateExec, VortexAggregateSpec};
        use datafusion::datasource::physical_plan::FileScanConfigBuilder;
        use datafusion::execution::object_store::ObjectStoreUrl;
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::ExecutionPlan;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use futures_util::TryStreamExt as _;
        use vortex_datafusion::VortexSource;

        for (refuse_output, drain, early_drop) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, true, true),
        ] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
            let aggs = vec![AggKind::CountStar];
            let scatter_spec = ScatterSpec::build(&aggs);
            let output_schema = Arc::new(Schema::new(vec![
                Field::new("k", DataType::Int64, false),
                Field::new("c", DataType::Int64, false),
            ]));
            let plan = PartitionPlan::with_bits(11);
            let dict_reg = super::super::german_str::SharedBorrowedDictRegistry::new(&pool, false);
            let frozen_dicts = dict_reg.freeze().expect("freeze");
            let fixed_schema = super::super::key_layout::FixedKeySchema::try_new(
                &[(0, DataType::Int64, false)],
                64,
                false,
            )
            .expect("schema");
            let layout = KeyLayout::FixedU64(fixed_schema.clone());
            let store = super::super::german_str::StrStore::new(frozen_dicts.as_slice(), &[]);
            let ingest_reservations = IngestReservationPool::default();
            let lane_bytes = plan.num_partitions() * size_of::<PartitionSlot<u64>>();
            let pressure = super::MemoryConsumer::new("assembly pressure").register(&pool);
            pressure
                .try_grow((8 << 20) - pool.reserved() - lane_bytes + 1)
                .expect("pressure");
            assert!(matches!(
                super::super::assemble_ingest_partitions(
                    Vec::new(),
                    &layout,
                    &aggs,
                    &store,
                    plan.num_partitions(),
                    &pool,
                    &ingest_reservations
                ),
                Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
            ));
            drop(pressure);
            assert_eq!(pool.reserved(), 0);
            let mut state = super::super::ingest::WorkerKeyState::new_with_plan(
                &aggs,
                &scatter_spec,
                Some(&pool),
                plan,
            )
            .expect("worker");
            let mut slot = AccSlot::init(&AggKind::CountStar);
            slot.add_count(5);
            state.push_flushed_parts(vec![
                FlushedPart {
                    keys: vec![42],
                    accs: vec![slot],
                    depot: None,
                },
                FlushedPart {
                    keys: vec![43],
                    accs: vec![slot],
                    depot: None,
                },
            ]);
            let mut charge = TrackedReservation::new("worker payload", &pool);
            charge
                .sync_exact(state.allocated_bytes() - state.scatter_preadmit_bytes())
                .expect("payload");
            ingest_reservations
                .push_reservation(charge)
                .expect("worker slot");
            let worker = super::super::ingest::WorkerState::FixedU64 {
                schema: fixed_schema.clone(),
                state,
            };
            let mut data = super::super::assemble_ingest_partitions(
                vec![worker],
                &layout,
                &aggs,
                &store,
                plan.num_partitions(),
                &pool,
                &ingest_reservations,
            )
            .expect("assemble maximum fanout");
            assert!(pool.reserved() >= lane_bytes);
            let num_out = 4usize;
            // Each output has just one physical row, even with a large LIMIT.
            let top_k = TopKSpec {
                limit: 1_000_000,
                sort_cols: Arc::from([TopKSortCol {
                    output_col: 1,
                    descending: true,
                    nulls_first: false,
                }]),
            };
            let merge_grant =
                super::MergeAdmission::acquire(&mut data, &aggs, Some(&top_k), &pool, num_out)
                    .expect("admit 4 owners");
            assert!(pool.reserved() > 0, "phase grant must be live");

            let runtime = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("runtime");
            let context =
                SessionContext::new_with_config_rt(SessionConfig::new(), runtime).task_ctx();
            let source =
                Arc::new(VortexSource::new(
                    datafusion_datasource::TableSchema::from(Arc::new(Schema::new(vec![
                        Field::new("k", DataType::Int64, false),
                    ]))),
                    vortex::session::VortexSession::empty(),
                ));
            let exec = Arc::new(VortexAggregateExec::from_spec(VortexAggregateSpec {
                file_scan_config: FileScanConfigBuilder::new(
                    ObjectStoreUrl::local_filesystem(),
                    source.clone(),
                )
                .build(),
                vortex_source: source,
                needed_scan_cols: vec![0],
                computed_cols: Vec::new(),
                layout: KeyLayout::FixedU64(fixed_schema),
                aggs,
                scatter_spec,
                output_mode: AggregateOutputMode::Final,
                having: Vec::new(),
                top_k: Some(top_k),
                unordered_limit: None,
                output_partitions: num_out,
                output_schema,
            }));
            let retained_ingest = Arc::new(IngestOutput {
                borrowed_dicts: frozen_dicts,
                worker_arenas: Vec::new(),
                partition_plan: plan,
                data,
                total_rows: 2,
                ingest_reservations,
                merge_grant,
            });

            assert!(exec.ingest.set(Mutex::new(Ok(retained_ingest))).is_ok());
            let mut streams: Vec<_> = (0..num_out)
                .map(|part| exec.execute(part, Arc::clone(&context)).expect("execute"))
                .collect();
            if refuse_output {
                let pressure = super::MemoryConsumer::new("remaining space").register(&pool);
                pressure
                    .try_grow((8 << 20) - pool.reserved())
                    .expect("fill after ingest");
                let result = streams.remove(0).try_collect::<Vec<_>>().await;
                assert!(matches!(
                    result,
                    Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
                ));
                drop(pressure);
                assert_eq!(pool.reserved(), 0);
                assert!(exec.ingest.get().is_some());
                continue;
            }
            let row = |batch: &RecordBatch| {
                assert_eq!(batch.num_rows(), 1);
                let value = |idx| {
                    batch
                        .column(idx)
                        .as_any()
                        .downcast_ref::<arrow::array::Int64Array>()
                        .expect("integer")
                        .value(0)
                };
                (value(0), value(1))
            };
            let mut first = streams.remove(0);
            let batch = first
                .try_next()
                .await
                .expect("partition zero")
                .expect("row");
            assert_eq!(row(&batch), (42, 5));
            if !early_drop {
                assert!(first.try_next().await.expect("EOF").is_none());
            }
            drop((batch, first));
            assert!(pool.reserved() > 0, "unstarted owners retain the grant");
            if drain {
                let mut rows = Vec::new();
                for stream in streams {
                    let batches = stream.try_collect::<Vec<_>>().await.expect("EOF");
                    rows.extend(batches.iter().map(row));
                }
                assert_eq!(rows, [(43, 5)]);
                assert!(!exec.aborted.load(std::sync::atomic::Ordering::Acquire));
            } else {
                drop(streams);
            }
            assert_eq!(pool.reserved(), 0);
            assert!(exec.ingest.get().is_some());
        }
    }

    #[test]
    fn merge_admission_funds_all_populated_concurrent_stripes_in_single_batch() {
        use super::super::key_layout::FixedKeySchema;
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        use std::sync::Barrier;

        const NUM_PARTS: usize = 16;
        const NUM_STRIPES: usize = 8;
        const KEYS_PER_PART: usize = 512;

        let aggs = [AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("n", DataType::Int64, false),
        ]));
        let plan = PartitionPlan::with_bits(4);
        assert_eq!(plan.num_partitions(), NUM_PARTS);

        let build_partitions = || {
            let schema = FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
                .expect("fixed u64 key schema");
            let parts = (0..NUM_PARTS)
                .map(|p| {
                    let base = (p as u64) * (KEYS_PER_PART as u64);
                    let keys: Vec<u64> = (0..KEYS_PER_PART as u64).map(|i| base + i).collect();
                    let accs = vec![AccSlot { lo: 1, hi: 0 }; KEYS_PER_PART];
                    Mutex::new(Some(PartitionInput {
                        flushed: vec![FlushedPart {
                            keys,
                            accs,
                            depot: None,
                        }],
                        ..Default::default()
                    }))
                })
                .collect();
            IngestPartitions::FixedU64 { schema, parts }
        };

        // Phase A: verify 8 populated stripes packed into 1 batch can all charge
        // their full per-owner share simultaneously without grant exhaustion.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
            let mut data = build_partitions();
            let admission =
                super::MergeAdmission::acquire(&mut data, &aggs, None, &pool, NUM_STRIPES)
                    .expect("admit 8 concurrent stripes");
            assert_eq!(
                admission.batches.len(),
                1,
                "all 16 partitions should pack into one batch on a 64 MiB pool"
            );
            let grants: Vec<_> = (0..NUM_STRIPES)
                .map(|_| admission.worker().expect("claim stripe grant"))
                .collect();
            assert_eq!(grants[0].active_owners(), NUM_STRIPES);
            let owner_bytes = grants[0].owner_share().bytes();
            assert!(owner_bytes > 0);
            assert_eq!(grants[0].admitted_bytes(), owner_bytes * NUM_STRIPES);

            let mut reservations: Vec<TrackedReservation> = grants
                .iter()
                .map(|grant| TrackedReservation::within_grant(Arc::clone(grant)))
                .collect();
            for res in &mut reservations {
                res.sync_exact(owner_bytes)
                    .expect("all 8 concurrent stripes must fit inside the admitted grant");
            }
            assert_eq!(grants[0].charged_bytes(), owner_bytes * NUM_STRIPES);
            drop(reservations);
            drop(grants);
            drop(admission);
            assert_eq!(pool.reserved(), 0);
        }

        // Phase B: run all 8 output workers concurrently through
        // `aggregate_output_partition_with_cancel` synchronized at a barrier.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
            let mut data = build_partitions();
            let merge_grant =
                super::MergeAdmission::acquire(&mut data, &aggs, None, &pool, NUM_STRIPES)
                    .expect("admit 8 concurrent stripes");
            assert_eq!(merge_grant.batches.len(), 1);
            let frozen_dicts =
                super::super::german_str::SharedBorrowedDictRegistry::new(&pool, false)
                    .freeze()
                    .expect("freeze empty dicts");
            let ingest = IngestOutput {
                borrowed_dicts: frozen_dicts,
                worker_arenas: Vec::new(),
                partition_plan: plan,
                data,
                total_rows: (NUM_PARTS * KEYS_PER_PART) as u64,
                ingest_reservations: IngestReservationPool::default(),
                merge_grant,
            };

            let barrier = Barrier::new(NUM_STRIPES);
            let total_rows: usize = std::thread::scope(|s| {
                let handles: Vec<_> = (0..NUM_STRIPES)
                    .map(|out_part| {
                        let ingest = &ingest;
                        let aggs = &aggs;
                        let scatter_spec = &scatter_spec;
                        let output_schema = &output_schema;
                        let pool = &pool;
                        let barrier = &barrier;
                        s.spawn(move || {
                            barrier.wait();
                            super::aggregate_output_partition_with_cancel(
                                super::MergeRunRequest {
                                    out_part,
                                    num_out_parts: NUM_STRIPES,
                                    ingest,
                                    aggs,
                                    scatter_spec,
                                    mode: AggregateOutputMode::Final,
                                    having: &[],
                                    top_k: None,
                                    output_schema,
                                    memory_pool: pool,
                                },
                                None,
                            )
                            .expect("concurrent stripe merge must succeed")
                            .total_rows()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("worker thread"))
                    .sum()
            });
            assert_eq!(total_rows, NUM_PARTS * KEYS_PER_PART);
            drop(ingest);
            assert_eq!(pool.reserved(), 0);
        }
    }

    #[test]
    fn merge_admission_preserves_originating_error_for_unstarted_siblings() {
        use super::super::key_layout::FixedKeySchema;
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::execution::memory_pool::GreedyMemoryPool;

        const NUM_STRIPES: usize = 4;
        const POOL_LIMIT: usize = 8 << 20;

        let aggs = [AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("n", DataType::Int64, false),
        ]));
        let plan = PartitionPlan::with_bits(2);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(POOL_LIMIT));
        let schema = FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
            .expect("fixed u64 key schema");
        let parts = (0..NUM_STRIPES)
            .map(|p| {
                Mutex::new(Some(PartitionInput {
                    flushed: vec![FlushedPart {
                        keys: vec![p as u64 + 1],
                        accs: vec![AccSlot { lo: 1, hi: 0 }],
                        depot: None,
                    }],
                    ..Default::default()
                }))
            })
            .collect();
        let mut data = IngestPartitions::FixedU64 { schema, parts };
        let merge_grant =
            super::MergeAdmission::acquire(&mut data, &aggs, None, &pool, NUM_STRIPES)
                .expect("admit 4 stripes");
        let frozen_dicts = super::super::german_str::SharedBorrowedDictRegistry::new(&pool, false)
            .freeze()
            .expect("freeze empty dicts");
        let ingest = IngestOutput {
            borrowed_dicts: frozen_dicts,
            worker_arenas: Vec::new(),
            partition_plan: plan,
            data,
            total_rows: NUM_STRIPES as u64,
            ingest_reservations: IngestReservationPool::default(),
            merge_grant,
        };

        // Exhaust all remaining pool headroom so worker 0 fails during output
        // emission with ResourcesExhausted before any sibling starts.
        let pressure = super::MemoryConsumer::new("exhaust remaining pool").register(&pool);
        pressure
            .try_grow(POOL_LIMIT - pool.reserved())
            .expect("fill remaining headroom");

        let err0 = super::aggregate_output_partition_with_cancel(
            super::MergeRunRequest {
                out_part: 0,
                num_out_parts: NUM_STRIPES,
                ingest: &ingest,
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                output_schema: &output_schema,
                memory_pool: &pool,
            },
            None,
        )
        .expect_err("worker 0 must fail when output memory is exhausted");
        let msg0 = match err0 {
            datafusion::error::DataFusionError::ResourcesExhausted(msg) => msg,
            other => panic!("expected ResourcesExhausted from worker 0, got {other:?}"),
        };

        // Unstarted siblings' phase grant must be retired immediately on failure.
        drop(pressure);
        assert_eq!(pool.reserved(), 0);

        // Unstarted siblings calling worker() after worker 0's failure must
        // observe the originating error rather than "merge phase already drained".
        for sibling in 1..NUM_STRIPES {
            let err = super::aggregate_output_partition_with_cancel(
                super::MergeRunRequest {
                    out_part: sibling,
                    num_out_parts: NUM_STRIPES,
                    ingest: &ingest,
                    aggs: &aggs,
                    scatter_spec: &scatter_spec,
                    mode: AggregateOutputMode::Final,
                    having: &[],
                    top_k: None,
                    output_schema: &output_schema,
                    memory_pool: &pool,
                },
                None,
            )
            .expect_err("unstarted sibling must observe originating failure");
            match err {
                datafusion::error::DataFusionError::ResourcesExhausted(msg) => {
                    assert_eq!(msg, msg0);
                }
                other => panic!(
                    "sibling {sibling} should preserve originating ResourcesExhausted error, got {other:?}"
                ),
            }
            assert_eq!(pool.reserved(), 0);
        }

        drop(ingest);
        assert_eq!(pool.reserved(), 0);
    }
}
