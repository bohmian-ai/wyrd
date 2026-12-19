//! Bounded [`OwnerRegion`] + [`OwnerFold`] merge driver over worker
//! [`WorkerPartitions`] for [`super::FusedDistinctRidersExec`].

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use arrow::record_batch::RecordBatch;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryLimit, MemoryPool};
use tokio_util::sync::CancellationToken;

use crate::oracle::engine::RecordDesc;
use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::fold_record;
use crate::oracle::engine::region::{
    OWNER_TABLE_CAP_DEFAULT, OwnedOutput, OwnerPlan, OwnerRegion, RegionLayout, ResultForm,
};
use crate::oracle::engine::resident::{EnginePartitionInput, WorkerPartitions};
use crate::oracle::engine::t1::{BlockSink, PARTITION_MIN_BITS, partition_bits};
use crate::oracle::engine::topk::{
    CANCEL_POLL_INTERVAL, CancelFlag, check_cancel, unpack_u32_pair,
};
use crate::oracle::fused::memory::{FusedReservation, abort_and_drain_join_set};
use crate::resources::memory::{RegionDepot, TrackedReservation};

pub(super) mod entry_runs;
mod final_emit;

use entry_runs::EntryRunSet;
use final_emit::{emit_empty_final_batch, emit_final_distinct_batch};

use super::ingest::WorkerIngestResult;
use super::metrics::DistinctExecutionMetrics;
use super::output::{emit_partial_output_batch, visit_owned_output_records};
use super::plan::{DistinctEngineLayout, GroupRiderTable, TextPart};

use crate::oracle::engine::owner::{
    OwnerFold, PartitionEntry, PartitionInput, fill_threshold, fold_one_round_with_recovery,
    owner_share,
};
use crate::storage::dictionary::key::{KeyHash, MAX_ROUTE_BITS, SUB_SPLIT_BITS};

/// Maximum doubling retries when initial bounded region sizing underestimates
/// distinct groups while memory-pool headroom remains available.
const MAX_REGION_GROWTH_RETRIES: usize = 5;

/// Partitioning and cardinality shape shared across parallel owner stages.
#[derive(Clone, Copy)]
struct MergeShape {
    pbits: u8,
    num_parts: usize,
    owners: usize,
    est_groups: u64,
    total_rows: u64,
}

/// Partition input multiplexing all workers' [`BlockStore`]s for a given
/// partition without copying blocks.
pub(crate) struct CombinedBlockStores<'a> {
    pub(crate) stores: &'a [BlockStore],
}

impl PartitionInput for CombinedBlockStores<'_> {
    fn estimated_records(&self, partition: u32) -> usize {
        self.stores
            .iter()
            .map(|s| s.estimated_records(partition))
            .sum()
    }

    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        for store in self.stores {
            let mut stopped = false;
            store.visit_partition(partition, &mut |block| {
                let flow = visitor(block)?;
                if matches!(flow, ControlFlow::Break(())) {
                    stopped = true;
                }
                Ok(flow)
            })?;
            if stopped {
                break;
            }
        }
        Ok(())
    }
}

/// Phase-1 records an owner stage reads: every distinct worker's retained
/// [`WorkerPartitions`], or the pair-routed [`BlockStore`]s owners built
/// when a skewed partition was resplit.
pub(crate) enum MergeStores {
    /// Finished workers' spilled blocks and resident `T1` records.
    Workers(Vec<WorkerPartitions>),
    /// Owner-built stores of a skew resplit.
    Owned(Vec<BlockStore>),
}

impl MergeStores {
    /// Returns the number of worker outputs or owner-built stores.
    fn len(&self) -> usize {
        match self {
            Self::Workers(workers) => workers.len(),
            Self::Owned(stores) => stores.len(),
        }
    }

    /// Returns a [`PartitionInput`] over sources `range`, reading resident
    /// worker records under `desc` and polling `cancel` while walking them.
    /// `cancel` is the merge's shared flag, so building an input never
    /// spawns a cancellation watcher.
    ///
    /// # Panics
    ///
    /// Panics if `range` is out of bounds; callers pass ranges below
    /// [`Self::len`].
    fn input<'a>(
        &'a self,
        range: std::ops::Range<usize>,
        desc: &'a RecordDesc,
        cancel: &'a CancelFlag,
    ) -> MergeInput<'a> {
        match self {
            Self::Workers(workers) => {
                MergeInput::Workers(EnginePartitionInput::new(&workers[range], desc, cancel))
            }
            Self::Owned(stores) => MergeInput::Owned(CombinedBlockStores {
                stores: &stores[range],
            }),
        }
    }

    /// Returns a [`PartitionInput`] over every source, as [`Self::input`].
    fn all<'a>(&'a self, desc: &'a RecordDesc, cancel: &'a CancelFlag) -> MergeInput<'a> {
        self.input(0..self.len(), desc, cancel)
    }
}

/// [`PartitionInput`] over a range of one [`MergeStores`].
enum MergeInput<'a> {
    /// Worker partitions read in place.
    Workers(EnginePartitionInput<'a>),
    /// Owner-built stores.
    Owned(CombinedBlockStores<'a>),
}

impl PartitionInput for MergeInput<'_> {
    fn estimated_records(&self, partition: u32) -> usize {
        match self {
            Self::Workers(input) => input.estimated_records(partition),
            Self::Owned(input) => input.estimated_records(partition),
        }
    }

    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        match self {
            Self::Workers(input) => input.visit_partition(partition, visitor),
            Self::Owned(input) => input.visit_partition(partition, visitor),
        }
    }
}

/// Computes available pool headroom in bytes (`usize::MAX` if infinite).
#[inline]
fn pool_available_bytes(pool: &Arc<dyn MemoryPool>) -> usize {
    match pool.memory_limit() {
        MemoryLimit::Finite(limit) => limit.saturating_sub(pool.reserved()),
        MemoryLimit::Infinite | MemoryLimit::Unknown => usize::MAX,
    }
}

/// Per-owner telemetry collected from [`OwnerFold`] completion and retries.
#[derive(Clone, Copy, Default)]
pub(crate) struct OwnerFoldStats {
    pub(crate) cap_bytes: usize,
    pub(crate) scratch_reuses: u64,
    pub(crate) groups_folded: u64,
    pub(crate) records_folded: u64,
    pub(crate) insert_failures: u64,
    /// Actual `OwnerFold` radix subdivision steps (`depth > 0`), tracked
    /// separately from region-growth retries.
    pub(crate) sub_retries: u64,
    pub(crate) region_growth_retries: u64,
    pub(crate) max_heap_len: usize,
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) dense_r1_converted: bool,
    /// Records the successful two-round attempt spilled to its Round-2 store.
    #[cfg(test)]
    pub(crate) round2_spilled_records: u64,
    /// Words the successful two-round attempt replayed from that store.
    #[cfg(test)]
    pub(crate) round2_replayed_words: u64,
}

/// Summary telemetry returned from [`execute_engine_merge`] to scan probes.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy, Default)]
pub(crate) struct MergeProbeStats {
    pub(crate) unique_pairs: usize,
    pub(crate) groups_folded: usize,
    pub(crate) winner_strings: usize,
    pub(crate) max_worker_heap_len: usize,
    pub(crate) max_final_heap_len: usize,
}

#[cfg(not(any(test, feature = "test-support")))]
#[derive(Clone, Copy, Default)]
pub(crate) struct MergeProbeStats;

impl MergeProbeStats {
    /// Returns the telemetry of a merge that folded nothing.
    const fn empty() -> Self {
        #[cfg(any(test, feature = "test-support"))]
        let stats = Self {
            unique_pairs: 0,
            groups_folded: 0,
            winner_strings: 0,
            max_worker_heap_len: 0,
            max_final_heap_len: 0,
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let stats = Self;
        stats
    }
}

/// Extracts `(groups_folded, records_folded, emitted_len)` from an [`OwnedOutput`]
/// header (`OwnerHeader`).
fn read_owned_output_stats(out: &OwnedOutput) -> (u64, u64, usize) {
    let words = out.words();
    if words.len() < 6 {
        return (0, 0, 0);
    }
    let (len, _) = unpack_u32_pair(words[0]);
    (words[4], words[5], len as usize)
}

/// Measures `(assigned_records, max_part_records)` across `parts` from `input`.
fn measure_partition_input(input: &impl PartitionInput, parts: &[u32]) -> (usize, usize) {
    let mut assigned = 0_usize;
    let mut max_part = 0_usize;
    for &p in parts {
        let n = input.estimated_records(p);
        assigned = assigned.saturating_add(n);
        max_part = max_part.max(n);
    }
    (assigned, max_part)
}

/// Opens a two-round [`OwnerRegion`] at `*region_bytes`, backing off `plan.groups`
/// and `region_bytes` on `ResourcesExhausted` down to `floor_bytes`.
fn open_two_round_region_with_backoff(
    plan: &mut OwnerPlan,
    region_bytes: &mut usize,
    floor_bytes: usize,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<OwnerRegion> {
    let mut attempts = 0_usize;
    loop {
        let res = TrackedReservation::new("DistinctTwoRoundOwner", pool);
        match OwnerRegion::try_open(res, *region_bytes, plan) {
            Ok(region) => return Ok(region),
            Err(DataFusionError::ResourcesExhausted(msg)) if attempts < 24 => {
                let prev = *region_bytes;
                if plan.owners > 1 && plan.groups > 16 {
                    plan.groups = (plan.groups / 2).max(16);
                }
                let cur_min = plan.min_bytes()?.max(floor_bytes);
                let shrunk = if prev > cur_min {
                    let step = if plan.owners > 1 {
                        prev / (plan.owners * 2).clamp(2, 4)
                    } else {
                        (prev * 3) / 4
                    };
                    step.max(cur_min).min(prev - 1)
                } else {
                    let next_min = if plan.groups > 16 {
                        plan.groups = (plan.groups / 2).max(16);
                        plan.min_bytes()?.max(floor_bytes)
                    } else {
                        cur_min
                    };
                    let cand = ((prev * 3) / 4).max(next_min);
                    if cand >= prev {
                        return Err(DataFusionError::ResourcesExhausted(msg));
                    }
                    cand
                };
                *region_bytes = shrunk;
                attempts += 1;
            }
            Err(other) => return Err(other),
        }
    }
}

/// Attaches a subdivision/reread observer to `fold` in test builds.
#[cfg(test)]
fn attach_fold_sub_observer(fold: &mut OwnerFold<'_>) -> (Arc<AtomicU64>, Arc<AtomicU64>) {
    let obs_fail = Arc::new(AtomicU64::new(0));
    let obs_sub = Arc::new(AtomicU64::new(0));
    let f_ref = Arc::clone(&obs_fail);
    let s_ref = Arc::clone(&obs_sub);
    fold.set_sub_observer(move |_, _, depth, reread| {
        if depth > 0 {
            s_ref.fetch_add(1, AtomicOrdering::Relaxed);
        }
        if depth > 0 || reread > 0 {
            f_ref.fetch_add(1, AtomicOrdering::Relaxed);
        }
    });
    (obs_fail, obs_sub)
}

/// Folds `parts` through shared [`fold_one_round_with_recovery`] and collects
/// the emitted [`OwnedOutput`] batches alongside aggregated [`OwnerFoldStats`].
fn fold_one_round_batches(
    plan: &OwnerPlan,
    input: &impl PartitionInput,
    parts: &[u32],
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(Vec<OwnedOutput>, OwnerFoldStats)> {
    let mut outputs = Vec::new();
    let mut stats = OwnerFoldStats::default();
    let mut batch_count = 0_usize;
    let mut on_out = |out: OwnedOutput| {
        let (groups_folded, records_folded, max_heap_len) = read_owned_output_stats(&out);
        stats.cap_bytes = stats.cap_bytes.max(out.reserved_bytes());
        stats.groups_folded += groups_folded;
        stats.records_folded += records_folded;
        stats.max_heap_len = stats.max_heap_len.max(max_heap_len);
        batch_count += 1;
        outputs.push(out);
        Ok(())
    };
    #[cfg(test)]
    {
        let sub_counts = (AtomicU64::new(0), AtomicU64::new(0));
        crate::oracle::engine::owner::fold_one_round_with_recovery_observed(
            "DistinctOneRoundOwner",
            plan,
            input,
            parts,
            (pool, cancel),
            &sub_counts,
            &mut on_out,
        )?;
        stats.insert_failures = sub_counts.0.load(AtomicOrdering::Relaxed);
        stats.sub_retries = sub_counts.1.load(AtomicOrdering::Relaxed);
    }
    #[cfg(not(test))]
    let _ = &mut on_out;
    #[cfg(not(test))]
    fold_one_round_with_recovery(
        "DistinctOneRoundOwner",
        plan,
        input,
        parts,
        pool,
        cancel,
        on_out,
    )?;
    stats.scratch_reuses = u64::try_from(parts.len().saturating_sub(batch_count)).unwrap_or(0);
    Ok((outputs, stats))
}

/// Computes the initial two-round region byte budget via
/// [`OwnerPlan::execution_bytes`] and whether joint direct pair+accumulator
/// table capacity was admitted, adjusting `plan.groups` down to `16` when
/// needed to fit tight per-owner pool shares.
fn initial_two_round_region_bytes(
    plan: &mut OwnerPlan,
    input: &impl PartitionInput,
    parts: &[u32],
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(usize, bool)> {
    let pair_bytes = plan.fold.record.bytes().max(1);
    let (assigned_records, max_part_records) = measure_partition_input(input, parts);
    let base_target_bytes = plan.execution_bytes(
        assigned_records.saturating_mul(pair_bytes),
        max_part_records.saturating_mul(pair_bytes),
    )?;
    let avail = pool_available_bytes(pool);
    let share = avail / plan.owners.max(1);
    let (target_bytes, joint_admitted) =
        if crate::oracle::engine::distinct::is_joint_direct_eligible(plan) {
            let joint = crate::oracle::engine::distinct::joint_direct_region_bytes(
                plan,
                max_part_records,
                base_target_bytes,
            )?;
            if joint <= share {
                (joint, true)
            } else {
                (base_target_bytes, false)
            }
        } else {
            (base_target_bytes, false)
        };
    while plan.groups > 16 && plan.min_bytes()? > share {
        plan.groups = (plan.groups / 2).max(16);
    }
    let min_bytes = plan.min_bytes()?;
    if min_bytes > avail {
        return Err(DataFusionError::ResourcesExhausted(format!(
            "insufficient memory pool headroom ({avail} B) for owner region min ({min_bytes} B)"
        )));
    }
    Ok((
        target_bytes.min(share.max(min_bytes)).max(min_bytes),
        joint_admitted,
    ))
}

/// Returns the next enlarged region byte size when growing from `region_bytes`
/// expands the specific resource identified by `failure`.
fn next_productive_two_round_bytes(
    plan: &OwnerPlan,
    region_bytes: usize,
    prev_layout: RegionLayout,
    failure: Option<crate::oracle::engine::owner::OwnerFailureKind>,
    pool: &Arc<dyn MemoryPool>,
) -> Option<usize> {
    let avail_now = pool_available_bytes(pool);
    let step_grow = region_bytes
        .saturating_mul(2)
        .max(region_bytes.saturating_add(4096));
    let next_bytes = step_grow.min(avail_now);
    (next_bytes > region_bytes
        && crate::oracle::engine::owner::recovery_growth_helps(
            plan,
            prev_layout,
            next_bytes,
            failure,
        ))
    .then_some(next_bytes)
}

/// Opens either a group-colocated or general two-round [`OwnerFold`].
fn open_owner_fold_two_round<'a>(
    plan: OwnerPlan,
    region: OwnerRegion,
    schedule: &'a [PartitionEntry<'a>],
    spill: &'a mut BlockStore,
    cancel: CancellationToken,
) -> DataFusionResult<OwnerFold<'a>> {
    let use_colocated = plan
        .fold
        .distinct
        .as_ref()
        .is_some_and(|d| d.group_words > 0 && plan.fold.record.route_words <= d.group_words);
    if use_colocated {
        OwnerFold::try_open_group_colocated(plan, region, schedule, Some(spill), cancel)
    } else {
        OwnerFold::try_open_two_round(plan, region, schedule, Some(spill), cancel)
    }
}

/// Owner-major partition directory shared by every owner task of one merge
/// phase: one admitted allocation replaces a partition list per owner.
struct OwnerPartitionDirectory {
    /// Partitions grouped by owner (`p % owners`), ascending within an owner;
    /// `starts[o]..starts[o + 1]` spans owner `o`'s partitions.
    parts: Vec<u32>,
    starts: Vec<usize>,
    /// Charge for `parts` and `starts`, released after both drop.
    _res: TrackedReservation,
}

impl OwnerPartitionDirectory {
    /// Admits and builds the directory of `num_parts` partitions striped
    /// across `owners` (at least one).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the
    /// directory, or [`DataFusionError::Plan`] if `num_parts` exceeds `u32`.
    fn try_new(
        num_parts: usize,
        owners: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Arc<Self>> {
        let owners = owners.max(1);
        let mut res = TrackedReservation::new("DistinctOwnerPartitions", pool);
        let n = u32::try_from(num_parts)
            .map_err(|_| DataFusionError::Plan(format!("{num_parts} partitions exceed u32")))?;
        let (mut parts, mut starts) = (Vec::new(), Vec::new());
        res.reserve_list(&mut parts, num_parts)?;
        res.reserve_list(&mut starts, owners + 1)?;
        for owner in 0..owners {
            starts.push(parts.len());
            parts.extend((0..n).skip(owner).step_by(owners));
        }
        starts.push(parts.len());
        Ok(Arc::new(Self {
            parts,
            starts,
            _res: res,
        }))
    }

    /// Returns owner `owner`'s partitions.
    ///
    /// # Panics
    ///
    /// Panics if `owner` is not below the directory's owner count.
    fn owner(&self, owner: usize) -> &[u32] {
        &self.parts[self.starts[owner]..self.starts[owner + 1]]
    }
}

/// Executes a two-round [`OwnerFold`] over `parts` with a bounded [`BlockStore`]
/// Round-2 spill store and bounded retry when growing the region expands the
/// region's result, table, or Round-2 capacity.
///
/// # Errors
///
/// Returns an error if query cancellation fires, memory admission or region
/// growth exhausts `pool`, Round-1/Round-2 folding or spill replay fails, or
/// the owner plan is invalid.
pub(crate) fn fold_two_round_with_retry(
    mut plan: OwnerPlan,
    input: &impl PartitionInput,
    parts: &[u32],
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(OwnedOutput, OwnerFoldStats)> {
    let (mut region_bytes, mut joint_admitted) =
        initial_two_round_region_bytes(&mut plan, input, parts, pool)?;
    let admitted_joint_bytes = region_bytes;
    let mut floor_bytes = 0_usize;
    let mut attempt = 0_usize;
    let mut total_insert_failures = 0_u64;
    #[cfg(test)]
    let mut total_sub_retries = 0_u64;
    #[cfg(not(test))]
    let total_sub_retries = 0_u64;
    let mut total_region_growth_retries = 0_u64;
    let mut schedule_res = TrackedReservation::new("DistinctTwoRoundSchedule", pool);
    let mut schedule: Vec<PartitionEntry<'_>> = Vec::new();
    schedule_res.reserve_list(&mut schedule, parts.len())?;
    schedule.extend(parts.iter().map(|&p| PartitionEntry {
        partition: p,
        input,
    }));
    let r2_parts = 1_usize << plan.pbits.clamp(3, 11);
    let acc_words = plan.fold.accumulator.words();

    loop {
        check_cancel(cancel)?;
        let region =
            open_two_round_region_with_backoff(&mut plan, &mut region_bytes, floor_bytes, pool)?;
        let prev_layout = *region.layout();
        let spill_res = TrackedReservation::new("DistinctTwoRoundSpill", pool);
        let mut spill = BlockStore::new(r2_parts, acc_words, spill_res)?;
        let mut fold =
            open_owner_fold_two_round(plan.clone(), region, &schedule, &mut spill, cancel.clone())?;
        if !joint_admitted || region_bytes < admitted_joint_bytes {
            joint_admitted = false;
            fold.disable_joint_direct();
        }
        #[cfg(test)]
        let (obs_fail, obs_sub) = attach_fold_sub_observer(&mut fold);
        let fold_res = match fold.fold_scheduled() {
            Ok(()) => fold.finish_with_failure(),
            Err(err) => Err((err, fold.last_failure())),
        };
        #[cfg(test)]
        {
            total_insert_failures += obs_fail.load(AtomicOrdering::Relaxed);
            total_sub_retries += obs_sub.load(AtomicOrdering::Relaxed);
        }
        match fold_res {
            Ok(out) => {
                let (groups_folded, records_folded, max_heap_len) = read_owned_output_stats(&out);
                return Ok((
                    out,
                    OwnerFoldStats {
                        cap_bytes: region_bytes,
                        scratch_reuses: u64::try_from(parts.len().saturating_sub(1)).unwrap_or(0),
                        groups_folded,
                        records_folded,
                        insert_failures: total_insert_failures,
                        sub_retries: total_sub_retries,
                        region_growth_retries: total_region_growth_retries,
                        max_heap_len,
                        #[cfg(test)]
                        round2_spilled_records: u64::try_from(spill.total_records())
                            .unwrap_or(u64::MAX),
                        #[cfg(test)]
                        round2_replayed_words: spill.replayed_words(),
                        #[cfg(any(test, feature = "test-support"))]
                        dense_r1_converted: false,
                    },
                ));
            }
            Err((DataFusionError::ResourcesExhausted(msg), failure_kind))
                if attempt < MAX_REGION_GROWTH_RETRIES =>
            {
                drop(spill);
                total_insert_failures += 1;
                let Some(next_bytes) = next_productive_two_round_bytes(
                    &plan,
                    region_bytes,
                    prev_layout,
                    failure_kind,
                    pool,
                ) else {
                    return Err(DataFusionError::ResourcesExhausted(msg));
                };
                total_region_growth_retries += 1;
                floor_bytes = region_bytes.saturating_add(4096).max(plan.min_bytes()?);
                region_bytes = next_bytes;
                attempt += 1;
            }
            Err((other, _)) => return Err(other),
        }
    }
}

/// Executes the complete merge phase over `workers` using [`OwnerFold`] +
/// [`OwnerRegion`] + [`T1`], returning the emitted [`RecordBatch`] and its
/// live output [`FusedReservation`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, pool exhaustion, or Arrow
/// batch construction failure.
pub(crate) async fn execute_engine_merge(
    layout: Arc<DistinctEngineLayout>,
    workers: Vec<WorkerIngestResult>,
    target_partitions: usize,
    pool: Arc<dyn MemoryPool>,
    cancel: CancellationToken,
    metrics: Option<Arc<DistinctExecutionMetrics>>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    let (batch, res, _) = execute_engine_merge_with_stats(
        layout,
        workers,
        target_partitions,
        pool,
        cancel,
        metrics,
        false,
    )
    .await?;
    Ok((batch, res))
}

/// Collected worker partitions, text parts/reservations, and totals prepared for merge.
struct CollectedWorkerInputs {
    stores: MergeStores,
    /// Distinct resident fingerprint runs pinned by any worker.
    runs: EntryRunSet,
    group_riders: Option<GroupRiderTable>,
    text_parts: Vec<Vec<TextPart>>,
    text_reservations: Vec<FusedReservation>,
    partial_arg_reps: HashMap<[u64; 2], u64>,
    total_records: usize,
}

/// Unpacks finished worker ingest outputs, merges separated group-local rider
/// tables, pins each worker's resident fingerprint runs once in a set
/// charged to `pool`, and records owner assignment metrics: `total_records`
/// counts run identities as logical records, while the assigned bytes count
/// their actual 16 bytes.
///
/// # Errors
///
/// Returns [`DataFusionError`] when merging group rider tables fails or the
/// query pool refuses the merged run set's growth.
///
/// # Panics
///
/// Never panics.
fn collect_worker_inputs(
    layout: &DistinctEngineLayout,
    workers: Vec<WorkerIngestResult>,
    pool: &Arc<dyn MemoryPool>,
    metrics: Option<&DistinctExecutionMetrics>,
) -> DataFusionResult<CollectedWorkerInputs> {
    let mut stores = Vec::with_capacity(workers.len());
    let mut runs = EntryRunSet::new("DistinctEntryRuns", pool);
    let mut merged_group_riders: Option<GroupRiderTable> = None;
    let mut text_parts: Vec<Vec<TextPart>> = Vec::with_capacity(workers.len());
    let mut text_reservations = Vec::with_capacity(workers.len());
    let mut partial_arg_reps: HashMap<[u64; 2], u64> = HashMap::new();
    let mut total_records = 0_usize;
    let mut total_bytes = 0_usize;
    let track_partial_reps = layout.spec.output_mode.is_partial() && layout.has_bytes_distinct;

    for w in workers {
        total_records = total_records.saturating_add(w.emitted_pairs);
        total_bytes = total_bytes.saturating_add(w.partition_bytes);
        stores.push(w.partitions);
        runs.absorb(w.entry_runs)?;
        if let Some(w_gr) = w.group_riders {
            match &mut merged_group_riders {
                Some(acc) => acc.merge_from(w_gr)?,
                None => merged_group_riders = Some(w_gr),
            }
        }
        text_parts.push(w.text_parts);
        text_reservations.push(w.text_res);
        if track_partial_reps {
            for (k, v) in w.partial_arg_reps {
                partial_arg_reps.entry(k).or_insert(v);
            }
        }
    }
    total_records = total_records.saturating_add(runs.records());
    total_bytes = total_bytes.saturating_add(runs.logical_bytes());
    if let Some(m) = metrics {
        m.record_owner_assignment(total_records, total_bytes);
    }
    Ok(CollectedWorkerInputs {
        stores: MergeStores::Workers(stores),
        runs,
        group_riders: merged_group_riders,
        text_parts,
        text_reservations,
        partial_arg_reps,
        total_records,
    })
}

/// Builds test-only [`MergeProbeStats`] from completed final merge telemetry.
#[cfg(any(test, feature = "test-support"))]
fn build_merge_probe_stats(
    unique_non_null_pairs: usize,
    agg_stats: OwnerFoldStats,
    winner_rows: usize,
) -> MergeProbeStats {
    MergeProbeStats {
        unique_pairs: if unique_non_null_pairs > 0 {
            unique_non_null_pairs
        } else {
            usize::try_from(agg_stats.records_folded).unwrap_or(usize::MAX)
        },
        groups_folded: usize::try_from(agg_stats.groups_folded).unwrap_or(usize::MAX),
        winner_strings: winner_rows,
        max_worker_heap_len: agg_stats.max_heap_len,
        max_final_heap_len: winner_rows,
    }
}

fn build_merge_shape(
    layout: &DistinctEngineLayout,
    total_records: usize,
    target_partitions: usize,
    pbits: u8,
) -> MergeShape {
    let num_parts = 1_usize << pbits;
    let total_rows = u64::try_from(total_records).unwrap_or(u64::MAX);
    let est_groups = layout
        .est_groups
        .unwrap_or_else(|| (total_rows / 4).max(16))
        .min(total_rows.max(1))
        .max(1);
    MergeShape {
        pbits,
        num_parts,
        owners: target_partitions.min(num_parts).max(1),
        est_groups,
        total_rows,
    }
}

/// Emits the merge output for workers that produced no pair records.
///
/// Partial output always carries its list/accumulator state columns, even for
/// an empty partition, so the Final consumer can merge it. Final output keeps
/// occupied group riders (groups whose distinct arguments were all `NULL`) and
/// otherwise emits the empty Final batch.
///
/// # Errors
///
/// Returns [`DataFusionError`] when building the batch fails, its memory is
/// refused, or the query is cancelled.
fn emit_empty_merge_output(
    layout: &Arc<DistinctEngineLayout>,
    group_riders: Option<GroupRiderTable>,
    text_parts: &[Vec<TextPart>],
    partial_arg_reps: &HashMap<[u64; 2], u64>,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    if layout.spec.output_mode.is_partial() {
        drop(group_riders);
        return emit_partial_output_batch(
            layout,
            Vec::new(),
            text_parts,
            partial_arg_reps,
            pool,
            cancel,
        );
    }
    if group_riders
        .as_ref()
        .is_some_and(|gr| gr.occupied_count() > 0)
    {
        return emit_final_distinct_batch(
            layout,
            Vec::new(),
            ResultForm::Runs,
            group_riders,
            text_parts,
            pool,
            cancel,
        );
    }
    drop(group_riders);
    emit_empty_final_batch(layout, text_parts, pool, cancel)
}

/// Executes [`execute_engine_merge`] while optionally collecting test probe stats.
pub(crate) async fn execute_engine_merge_with_stats(
    layout: Arc<DistinctEngineLayout>,
    workers: Vec<WorkerIngestResult>,
    target_partitions: usize,
    pool: Arc<dyn MemoryPool>,
    cancel: CancellationToken,
    metrics: Option<Arc<DistinctExecutionMetrics>>,
    collect_probe_stats: bool,
) -> DataFusionResult<(RecordBatch, FusedReservation, MergeProbeStats)> {
    check_cancel(&cancel)?;
    let pbits = workers.first().map_or(PARTITION_MIN_BITS, |w| w.pbits);
    // `text_reservations` binds before `text_parts` so every exit, including
    // `?` early returns, destroys the parts before releasing their charge.
    let CollectedWorkerInputs {
        stores,
        runs,
        group_riders,
        text_reservations,
        text_parts,
        partial_arg_reps,
        total_records,
    } = collect_worker_inputs(&layout, workers, &pool, metrics.as_deref())?;

    if total_records == 0 {
        drop((stores, runs));
        let (batch, out_res) = emit_empty_merge_output(
            &layout,
            group_riders,
            &text_parts,
            &partial_arg_reps,
            &pool,
            &cancel,
        )?;
        drop((text_parts, text_reservations));
        return Ok((batch, out_res, MergeProbeStats::empty()));
    }

    let shape = build_merge_shape(&layout, total_records, target_partitions, pbits);
    // One lock-free flag (and at most one watcher task) for the whole merge;
    // owner tasks share clones of it.
    let merge_cancel = CancelFlag::new(cancel.clone());
    if !runs.is_empty() && !entry_runs::admits(&layout, pbits) {
        return Err(DataFusionError::Internal(
            "fingerprint runs reached a merge that is not a plain identity DISTINCT".to_owned(),
        ));
    }

    if layout.spec.output_mode.is_partial() {
        drop(group_riders);
        let (outputs, _) = run_partial_dedup_owners(
            Arc::clone(&layout),
            Arc::new(stores),
            shape,
            &pool,
            &merge_cancel,
            metrics.as_deref(),
        )
        .await?;
        let (batch, out_res) = emit_partial_output_batch(
            &layout,
            outputs,
            &text_parts,
            &partial_arg_reps,
            &pool,
            &cancel,
        )?;
        drop((text_parts, text_reservations));
        return Ok((batch, out_res, MergeProbeStats::empty()));
    }

    if layout.group_words == 0 && layout.spec.distincts.len() == 1 && layout.riders.is_empty() {
        drop(group_riders);
        return run_global_single_distinct_scalar(
            &layout,
            stores,
            runs,
            shape,
            &pool,
            &merge_cancel,
            metrics.as_deref(),
        )
        .await;
    }

    let (outputs, form, agg_stats, unique_non_null_pairs) = dispatch_final_merge_owners(
        &layout,
        stores,
        shape,
        &pool,
        &merge_cancel,
        metrics.as_deref(),
        collect_probe_stats,
    )
    .await?;

    let (batch, out_res) = emit_final_distinct_batch(
        &layout,
        outputs,
        form,
        group_riders,
        &text_parts,
        &pool,
        &cancel,
    )?;
    drop((text_parts, text_reservations));
    #[cfg(any(test, feature = "test-support"))]
    let probe_stats = build_merge_probe_stats(unique_non_null_pairs, agg_stats, batch.num_rows());
    #[cfg(not(any(test, feature = "test-support")))]
    let probe_stats = {
        let _ = (agg_stats, unique_non_null_pairs);
        MergeProbeStats
    };
    Ok((batch, out_res, probe_stats))
}

/// Decides whether group-routed partition loads `part_recs` (assigned to
/// `owners` round-robin, `p % owners`) are skewed enough to re-split pairs by
/// pair hash instead of folding each group whole on its owner.
///
/// Skew holds when one partition carries at least half of all records, or when
/// some partition overflows one owner table (`table_cap` records) while its
/// own owner carries more than twice the mean owner load. Each oversized
/// partition is judged against the owner that folds it: an overloaded owner
/// holding only table-sized partitions folds them in turn, and an oversized
/// partition on a lightly loaded owner is subdivided by group hash there, so
/// neither re-splits.
fn group_partitions_skewed(part_recs: &[usize], owners: usize, table_cap: usize) -> bool {
    let total: usize = part_recs.iter().sum();
    let max_part = part_recs.iter().copied().max().unwrap_or(0);
    if owners < 2 || total < 16_384 || max_part < 8_192 {
        return false;
    }
    if max_part.saturating_mul(2) >= total {
        return true;
    }
    let mut owner_load = vec![0_usize; owners];
    for (p, &recs) in part_recs.iter().enumerate() {
        owner_load[p % owners] += recs;
    }
    let hot_load = total.saturating_mul(2);
    part_recs.iter().enumerate().any(|(p, &recs)| {
        recs > table_cap && owner_load[p % owners].saturating_mul(owners) > hot_load
    })
}

/// Dispatches final (`Single`/`Final`) owner merging across two-round or
/// pair-routed two-stage paths.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) when
/// two-round owner folding, skewed-store resplit, or pair-routed two-stage
/// merging fails, including query cancellation, spill failure, or a memory
/// pool that cannot satisfy a reservation.
async fn dispatch_final_merge_owners(
    layout: &Arc<DistinctEngineLayout>,
    stores: MergeStores,
    shape: MergeShape,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancelFlag,
    metrics: Option<&DistinctExecutionMetrics>,
    collect_probe_stats: bool,
) -> DataFusionResult<(Vec<OwnedOutput>, ResultForm, OwnerFoldStats, usize)> {
    let is_group_routed =
        layout.group_words > 0 && layout.fold.record.route_words == layout.group_words;
    let all = stores.all(&layout.fold.record, cancel);
    let part_recs =
        (0..shape.num_parts).map(|p| all.estimated_records(u32::try_from(p).unwrap_or(0)));
    // Re-split shards by worker store, so one store gains no parallelism and its
    // heavy partition folds through owner subdivision recovery instead. Only
    // that check needs per-partition loads; other shapes keep just the maximum.
    let (max_part_recs, skewed_group_partitions) =
        if is_group_routed && stores.len() > 1 && shape.owners > 1 {
            let loads: Vec<usize> = part_recs.collect();
            let owner_table_cap = ((1_usize << 20) / layout.fold.record.bytes().max(8)).max(8_192);
            (
                loads.iter().copied().max().unwrap_or(0),
                group_partitions_skewed(&loads, shape.owners, owner_table_cap),
            )
        } else {
            (part_recs.max().unwrap_or(0), false)
        };
    if let Some(m) = metrics {
        m.record_route_shape(is_group_routed, skewed_group_partitions, max_part_recs);
    }

    #[cfg(any(test, feature = "test-support"))]
    let unique_non_null_pairs =
        if collect_probe_stats && layout.group_cols.len() == 2 && layout.has_bytes_group {
            count_unique_non_null_pairs(layout, &stores, shape.num_parts)
        } else {
            0
        };
    #[cfg(not(any(test, feature = "test-support")))]
    let unique_non_null_pairs = {
        let _ = collect_probe_stats;
        0
    };

    let (outputs, form, agg_stats) =
        if shape.owners == 1 || (is_group_routed && !skewed_group_partitions) {
            let (outs, stats) = run_two_round_owners(
                Arc::clone(layout),
                Arc::new(stores),
                shape,
                pool,
                cancel,
                metrics,
            )
            .await?;
            (outs, layout.final_result_form(), stats)
        } else if skewed_group_partitions {
            let pair_stores = resplit_skewed_group_stores(
                Arc::clone(layout),
                Arc::new(stores),
                shape,
                pool,
                cancel,
                metrics,
            )
            .await?;
            run_parallel_pair_routed_two_stage(
                Arc::clone(layout),
                Arc::new(MergeStores::Owned(pair_stores)),
                shape,
                pool,
                cancel,
                metrics,
            )
            .await?
        } else {
            run_parallel_pair_routed_two_stage(
                Arc::clone(layout),
                Arc::new(stores),
                shape,
                pool,
                cancel,
                metrics,
            )
            .await?
        };
    Ok((outputs, form, agg_stats, unique_non_null_pairs))
}

#[cfg(any(test, feature = "test-support"))]
fn count_unique_non_null_pairs(
    layout: &DistinctEngineLayout,
    stores: &MergeStores,
    num_parts: usize,
) -> usize {
    #[derive(Eq)]
    enum StackPairKey {
        Inline { len: usize, words: [u64; 8] },
        Heap(Vec<u64>),
    }
    impl StackPairKey {
        fn as_slice(&self) -> &[u64] {
            match self {
                Self::Inline { len, words } => &words[..*len],
                Self::Heap(v) => v.as_slice(),
            }
        }
    }
    impl PartialEq for StackPairKey {
        fn eq(&self, other: &Self) -> bool {
            self.as_slice() == other.as_slice()
        }
    }
    impl std::hash::Hash for StackPairKey {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            self.as_slice().hash(state);
        }
    }

    let pair_desc = &layout.fold.record;
    let distinct = layout.fold.distinct.as_ref().expect("distinct desc");
    let pw = pair_desc.words();
    let kw = pair_desc.key_words;
    let cancel = CancelFlag::new(CancellationToken::new());
    let stores = [stores.all(pair_desc, &cancel)];
    let mut est_records = 0usize;
    for store in &stores {
        for p in 0..num_parts {
            let _ = store.visit_partition(u32::try_from(p).unwrap_or(0), &mut |block| {
                est_records = est_records.saturating_add(block.len() / pw);
                Ok(ControlFlow::Continue(()))
            });
        }
    }
    let mut seen: std::collections::HashSet<StackPairKey> =
        std::collections::HashSet::with_capacity(est_records);
    for store in &stores {
        for p in 0..num_parts {
            let _ = store.visit_partition(u32::try_from(p).unwrap_or(0), &mut |block| {
                for rec in block.chunks_exact(pw) {
                    if let Ok((_, flagged)) =
                        crate::oracle::engine::distinct::extract_pair_tag_and_flag(rec, distinct)
                        && !flagged
                    {
                        let key = if kw <= 8 {
                            let mut words = [0u64; 8];
                            words[..kw].copy_from_slice(&rec[..kw]);
                            StackPairKey::Inline { len: kw, words }
                        } else {
                            StackPairKey::Heap(rec[..kw].to_vec())
                        };
                        seen.insert(key);
                    }
                }
                Ok(ControlFlow::Continue(()))
            });
        }
    }
    seen.len()
}

/// Runs one-round `PairDesc` deduplication in parallel across `owners` for `Partial` mode.
///
/// # Errors
///
/// Propagates owner-directory reservation, fold, join, or cancellation errors.
async fn run_partial_dedup_owners(
    layout: Arc<DistinctEngineLayout>,
    stores: Arc<MergeStores>,
    shape: MergeShape,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancelFlag,
    metrics: Option<&DistinctExecutionMetrics>,
) -> DataFusionResult<(Vec<OwnedOutput>, OwnerFoldStats)> {
    let plan = layout.one_round_owner_plan(
        layout.fold.record.clone(),
        64,
        Some(shape.total_rows),
        shape.pbits,
        ResultForm::Runs,
        shape.owners,
    );
    let dir = OwnerPartitionDirectory::try_new(shape.num_parts, shape.owners, pool)?;
    let mut join_set = tokio::task::JoinSet::new();
    for owner_id in 0..shape.owners {
        let dir_o = Arc::clone(&dir);
        let plan_o = plan.clone();
        let stores_o = Arc::clone(&stores);
        let layout_o = Arc::clone(&layout);
        let pool_o = Arc::clone(pool);
        let cancel_o = cancel.clone();
        join_set.spawn_blocking(move || {
            let parts = dir_o.owner(owner_id);
            let input = stores_o.all(&layout_o.fold.record, &cancel_o);
            fold_one_round_batches(&plan_o, &input, parts, &pool_o, cancel_o.token())
        });
    }
    collect_owner_outputs(&mut join_set, cancel.token(), metrics).await
}

/// Runs `OwnerFold::try_open_two_round` directly in parallel across disjoint
/// group-routed partition slices.
///
/// # Errors
///
/// Propagates owner-directory reservation, fold, join, or cancellation errors.
async fn run_two_round_owners(
    layout: Arc<DistinctEngineLayout>,
    stores: Arc<MergeStores>,
    shape: MergeShape,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancelFlag,
    metrics: Option<&DistinctExecutionMetrics>,
) -> DataFusionResult<(Vec<OwnedOutput>, OwnerFoldStats)> {
    let owners_u32 = u32::try_from(shape.owners).unwrap_or(u32::MAX);
    let per_owner_groups = usize::try_from(owner_share(shape.est_groups, owners_u32))
        .unwrap_or(16)
        .max(16);
    let plan = layout.two_round_owner_plan(
        per_owner_groups,
        Some(shape.total_rows),
        shape.pbits,
        shape.owners,
    );
    let dir = OwnerPartitionDirectory::try_new(shape.num_parts, shape.owners, pool)?;
    let mut join_set = tokio::task::JoinSet::new();
    for owner_id in 0..shape.owners {
        let dir_o = Arc::clone(&dir);
        let mut plan_o = plan.clone();
        let stores_o = Arc::clone(&stores);
        let layout_o = Arc::clone(&layout);
        let pool_o = Arc::clone(pool);
        let cancel_o = cancel.clone();
        join_set.spawn_blocking(move || {
            let parts = dir_o.owner(owner_id);
            let input = stores_o.all(&layout_o.fold.record, &cancel_o);
            match fold_two_round_with_retry(
                plan_o.clone(),
                &input,
                parts,
                &pool_o,
                cancel_o.token(),
            ) {
                Ok((out, stats)) => Ok((vec![out], stats)),
                Err(DataFusionError::ResourcesExhausted(_))
                    if plan_o.fold.record.route_words < plan_o.fold.record.key_words =>
                {
                    plan_o.fold.record.route_words = plan_o.fold.record.key_words;
                    let (out, stats) = fold_two_round_with_retry(
                        plan_o,
                        &input,
                        parts,
                        &pool_o,
                        cancel_o.token(),
                    )?;
                    Ok((vec![out], stats))
                }
                Err(err) => Err(err),
            }
        });
    }
    collect_owner_outputs(&mut join_set, cancel.token(), metrics).await
}

/// Recursive radix state for [`fold_plain_distinct_sub`].
#[derive(Clone, Copy)]
struct PlainSubState {
    partition: u32,
    depth: u8,
    reread: u8,
    sub: u64,
    est: usize,
    groups: usize,
}

impl PlainSubState {
    #[inline]
    const fn root(partition: u32, est: usize, groups: usize) -> Self {
        Self {
            partition,
            depth: 0,
            reread: 0,
            sub: 0,
            est,
            groups,
        }
    }
}

/// Scratch-table layout of one plain distinct owner, fixed by its record.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PlainTable {
    /// Occupancy bitset plus one key word per slot
    /// ([`probe_plain_int_partition`]).
    CompactInt,
    /// Two-word `[lo, hi]` identity slots with the zero identity held apart
    /// ([`entry_runs::probe_pair_partition`]).
    Pair,
    /// Whole records with a non-zero sentinel word
    /// ([`probe_plain_distinct_partition`]).
    Records,
}

impl PlainTable {
    /// Returns the table layout of `layout`'s plain owner, whose distinct
    /// argument's NULL flag is `null_flag`.
    ///
    /// # Panics
    ///
    /// Never panics.
    fn of(layout: &DistinctEngineLayout, null_flag: Option<(usize, u32)>) -> Self {
        let desc = &layout.fold.record;
        if layout.group_cols.is_empty()
            && desc.words() == 3
            && desc.key_words == 2
            && desc.sentinel() == 2
            && null_flag == Some((1, 0))
        {
            Self::CompactInt
        } else if entry_runs::pair_identity(layout) {
            Self::Pair
        } else {
            Self::Records
        }
    }

    /// Returns the bytes one record of `desc` occupies when sizing this
    /// table: 16 for a `[lo, hi]` slot, else the record's bytes.
    ///
    /// # Panics
    ///
    /// Never panics.
    fn slot_bytes(self, desc: &RecordDesc) -> usize {
        if self == Self::Pair {
            16
        } else {
            desc.bytes().max(8)
        }
    }
}

/// Shared immutable context for [`probe_plain_distinct_partition`] and
/// [`fold_plain_distinct_sub`].
struct PlainDistinctCtx<'a, P: PartitionInput> {
    desc: &'a RecordDesc,
    null_flag: Option<(usize, u32)>,
    pbits: u8,
    input: &'a P,
    /// Resident fingerprint runs folded after `input`'s records into a
    /// [`PlainTable::Pair`] table.
    runs: &'a EntryRunSet,
    cancel: &'a CancelFlag,
}

/// Probes `ctx.input` for `sub` into `table[..cap * rw]` (`rw`-word records
/// with a non-zero sentinel word), skipping NULL-argument pairs and returning
/// `(filled, table_len, observed_n)`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or a failed partition visit.
///
/// # Panics
///
/// Panics if `table` holds fewer than `cap * rw` words.
fn probe_plain_distinct_partition<P: PartitionInput>(
    table: &mut [u64],
    table_dirty: &mut bool,
    ctx: &PlainDistinctCtx<'_, P>,
    sub: PlainSubState,
    cap: usize,
) -> DataFusionResult<(bool, usize, usize)> {
    let rw = ctx.desc.words();
    let kw = ctx.desc.key_words;
    let route_words = ctx.desc.route_words;
    let sentinel = ctx.desc.sentinel();
    let cap_bits = cap.trailing_zeros();
    let mask = cap - 1;
    let full_at = fill_threshold(cap);
    let used_bits = u32::from(ctx.pbits) + u32::from(sub.depth) * SUB_SPLIT_BITS;
    let pbits_u32 = u32::from(ctx.pbits);

    if *table_dirty {
        table[..cap * rw].fill(0);
    }
    *table_dirty = true;
    let mut table_len = 0_usize;
    let mut observed_n = 0_usize;
    let mut filled = false;
    let mut processed = 0_usize;

    ctx.input.visit_partition(sub.partition, &mut |block| {
        for rec in block.chunks_exact(rw) {
            if processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
                ctx.cancel.check_hot(processed)?;
            }
            processed += 1;
            if let Some((fw, bit)) = ctx.null_flag
                && ((rec[fw] >> bit) & 1) != 0
            {
                continue;
            }
            let full_hash = if sub.depth == 0 {
                KeyHash::of(&rec[..kw])
            } else if route_words >= kw {
                let h = KeyHash::of(&rec[..kw]);
                if h.sub(pbits_u32, u32::from(sub.depth)) != sub.sub {
                    continue;
                }
                h
            } else {
                let route_hash = KeyHash::of(&rec[..route_words]);
                if route_hash.sub(pbits_u32, u32::from(sub.depth)) != sub.sub {
                    continue;
                }
                KeyHash::of(&rec[..kw])
            };
            let mut slot = full_hash.home(cap_bits, used_bits);
            for _ in 0..cap {
                let off = slot * rw;
                if table[off + sentinel] == 0 {
                    if table_len >= full_at {
                        filled = true;
                        return Ok(ControlFlow::Break(()));
                    }
                    table[off..off + rw].copy_from_slice(rec);
                    table_len += 1;
                    observed_n += 1;
                    break;
                }
                if table[off..off + kw] == rec[..kw] {
                    observed_n += 1;
                    break;
                }
                slot = (slot + 1) & mask;
            }
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok((filled, table_len, observed_n))
}

/// Compact Q04-style probe for 3-word `[key, flags, 1]` integer distinct pairs
/// using a bitset occupancy prefix (`occ`) + 1-word `keys[slot]` inside `table`.
///
/// Only the `occ` bitset (`cap / 64` words) is cleared between partitions,
/// leaving stale key words uninitialized safely until their bit is set.
fn probe_plain_int_partition<P: PartitionInput>(
    table: &mut [u64],
    table_dirty: &mut bool,
    ctx: &PlainDistinctCtx<'_, P>,
    sub: PlainSubState,
    cap: usize,
) -> DataFusionResult<(bool, usize, usize)> {
    let occ_words = (cap / 64).max(1);
    let (occ, keys) = table.split_at_mut(occ_words);
    if *table_dirty {
        occ.fill(0);
    }
    *table_dirty = true;
    let keys = &mut keys[..cap];
    let route_words = ctx.desc.route_words;
    let cap_bits = cap.trailing_zeros();
    let mask = cap - 1;
    let full_at = fill_threshold(cap);
    let used_bits = u32::from(ctx.pbits) + u32::from(sub.depth) * SUB_SPLIT_BITS;
    let pbits_u32 = u32::from(ctx.pbits);

    let mut table_len = 0_usize;
    let mut observed_n = 0_usize;
    let mut filled = false;
    let mut processed = 0_usize;

    ctx.input.visit_partition(sub.partition, &mut |block| {
        for rec in block.as_chunks::<3>().0 {
            if processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
                ctx.cancel.check_hot(processed)?;
            }
            processed += 1;
            if (rec[1] & 1) != 0 {
                continue;
            }
            let full_hash = if sub.depth == 0 {
                KeyHash::of(&rec[..2])
            } else if route_words >= 2 {
                let h = KeyHash::of(&rec[..2]);
                if h.sub(pbits_u32, u32::from(sub.depth)) != sub.sub {
                    continue;
                }
                h
            } else {
                let route_hash = KeyHash::of(&rec[..route_words]);
                if route_hash.sub(pbits_u32, u32::from(sub.depth)) != sub.sub {
                    continue;
                }
                KeyHash::of(&rec[..2])
            };
            let key = rec[0];
            let mut slot = full_hash.home(cap_bits, used_bits);
            for _ in 0..cap {
                let word_idx = slot >> 6;
                let bit_mask = 1_u64 << (slot & 63);
                if (occ[word_idx] & bit_mask) == 0 {
                    if table_len >= full_at {
                        filled = true;
                        return Ok(ControlFlow::Break(()));
                    }
                    occ[word_idx] |= bit_mask;
                    keys[slot] = key;
                    table_len += 1;
                    observed_n += 1;
                    break;
                }
                if keys[slot] == key {
                    observed_n += 1;
                    break;
                }
                slot = (slot + 1) & mask;
            }
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok((filled, table_len, observed_n))
}

/// Deduplicates one partition (subdividing when `table` saturates) and
/// returns the non-null unique record count without emitting `Runs`.
fn fold_plain_distinct_sub<P: PartitionInput>(
    table: &mut [u64],
    table_dirty: &mut bool,
    kind: PlainTable,
    ctx: &PlainDistinctCtx<'_, P>,
    sub: PlainSubState,
    stats: &mut OwnerFoldStats,
) -> DataFusionResult<u64> {
    ctx.cancel.check_boundary()?;
    let fit = if kind == PlainTable::CompactInt {
        let max_slots = (table.len().saturating_mul(64) / 65).max(1);
        let p2 = max_slots.next_power_of_two() >> usize::from(!max_slots.is_power_of_two());
        if p2 + (p2 / 64).max(1) <= table.len() {
            p2
        } else {
            p2 >> 1
        }
    } else {
        let slot_words = if kind == PlainTable::Pair {
            2
        } else {
            ctx.desc.words()
        };
        let slots = table.len() / slot_words;
        slots.next_power_of_two() >> usize::from(!slots.is_power_of_two())
    };
    let cap = sub
        .groups
        .saturating_mul(2)
        .checked_next_power_of_two()
        .unwrap_or(fit)
        .max(64)
        .min(fit);
    if cap < 2 {
        return Err(DataFusionError::ResourcesExhausted(
            "plain distinct owner table capacity below 2".to_owned(),
        ));
    }

    let (filled, table_len, observed_n) = match kind {
        PlainTable::CompactInt => probe_plain_int_partition(table, table_dirty, ctx, sub, cap)?,
        PlainTable::Pair => entry_runs::probe_pair_partition(table, table_dirty, ctx, sub, cap)?,
        PlainTable::Records => probe_plain_distinct_partition(table, table_dirty, ctx, sub, cap)?,
    };
    if !filled {
        stats.records_folded += u64::try_from(observed_n).unwrap_or(u64::MAX);
        return Ok(u64::try_from(table_len).unwrap_or(u64::MAX));
    }

    stats.insert_failures += 1;
    if sub.groups < sub.est && sub.reread == 0 {
        return fold_plain_distinct_sub(
            table,
            table_dirty,
            kind,
            ctx,
            PlainSubState {
                reread: 1,
                groups: sub.est,
                ..sub
            },
            stats,
        );
    }
    let next_bits = u32::from(ctx.pbits) + (u32::from(sub.depth) + 1) * SUB_SPLIT_BITS;
    if next_bits > MAX_ROUTE_BITS {
        return Err(DataFusionError::ResourcesExhausted(
            "plain distinct owner exhausted 63-bit route depth".to_owned(),
        ));
    }
    stats.sub_retries += 1;
    let child_groups = observed_n / 8 + 1;
    let child_est = (sub.est / 8 + 1).max(child_groups);
    let mut sum = 0_u64;
    for branch in 0..8_u64 {
        let child = PlainSubState {
            partition: sub.partition,
            depth: sub.depth + 1,
            reread: 0,
            sub: (sub.sub << 3) | branch,
            est: child_est,
            groups: child_groups,
        };
        sum += fold_plain_distinct_sub(table, table_dirty, kind, ctx, child, stats)?;
    }
    Ok(sum)
}

/// Allocates a bounded `Vec<u64>` backing table up to `ideal_bytes` with backoff
/// down to `floor_bytes` against `pool`.
fn alloc_plain_distinct_table(
    ideal_bytes: usize,
    floor_bytes: usize,
    owners: usize,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(Vec<u64>, FusedReservation, usize)> {
    let avail = pool_available_bytes(pool);
    let share = avail / owners.max(1);
    let mut table_bytes = match pool.memory_limit() {
        MemoryLimit::Finite(_) => ideal_bytes.min(share).max(floor_bytes),
        MemoryLimit::Infinite | MemoryLimit::Unknown => ideal_bytes,
    };

    let mut res = FusedReservation::new("DistinctGlobalScalarOwner", pool);
    loop {
        match res.sync_exact(table_bytes) {
            Ok(()) => break,
            Err(DataFusionError::ResourcesExhausted(_)) if table_bytes > floor_bytes => {
                let next =
                    DistinctEngineLayout::align_u64_words_len((table_bytes / 2).max(floor_bytes))
                        * 8;
                table_bytes = if next >= table_bytes {
                    floor_bytes
                } else {
                    next
                };
            }
            Err(err) => return Err(err),
        }
    }
    let mut table = Vec::new();
    table.try_reserve_exact(table_bytes / 8).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!("scalar owner alloc failed: {e}"))
    })?;
    table.resize(table_bytes / 8, 0);
    Ok((table, res, table_bytes))
}

/// [`count_plain_owner`] over block stores alone.
///
/// # Errors
///
/// Returns [`DataFusionError`] as [`count_plain_owner`] does.
///
/// # Panics
///
/// Panics as [`count_plain_owner`] does.
#[cfg(test)]
fn count_plain_distinct_owner(
    layout: &DistinctEngineLayout,
    stores: &MergeStores,
    parts: &[u32],
    shape: MergeShape,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(u64, OwnerFoldStats)> {
    let runs = EntryRunSet::new("DistinctEntryRuns", pool);
    let cancel = CancelFlag::new(cancel.clone());
    count_plain_owner(layout, stores, &runs, parts, shape, pool, &cancel)
}

/// Deduplicates `parts` of `stores` and `runs` in one scratch table and
/// returns this owner's scalar non-null distinct count plus telemetry.
///
/// Each partition's load counts its block records and its run identities
/// alike, so the table is sized and the partition scheduled even when only
/// runs feed it. A [`PlainTable::Pair`] owner sizes 16-byte `[lo, hi]` slots. Loads are recomputed
/// rather than stored, so sizing allocates nothing, and `cancel` is polled
/// per partition and per run while sizing and folding.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, a refused or exhausted owner
/// table, or an incompatible run geometry.
///
/// # Panics
///
/// Never panics: the identity table is sized from the counted loads.
fn count_plain_owner(
    layout: &DistinctEngineLayout,
    stores: &MergeStores,
    runs: &EntryRunSet,
    parts: &[u32],
    shape: MergeShape,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancelFlag,
) -> DataFusionResult<(u64, OwnerFoldStats)> {
    let input = stores.all(&layout.fold.record, cancel);
    let load = |p: u32| -> DataFusionResult<usize> {
        cancel.check_hot(0)?;
        Ok(input.estimated_records(p) + runs.partition_records(p, shape.pbits, cancel)?)
    };
    let (mut assigned, mut max_part) = (0_usize, 0_usize);
    for &p in parts {
        let part_load = load(p)?;
        assigned += part_load;
        max_part = max_part.max(part_load);
    }
    if assigned == 0 {
        return Ok((0, OwnerFoldStats::default()));
    }
    let desc = &layout.fold.record;
    let null_flag = layout
        .fold
        .distinct
        .as_ref()
        .and_then(|d| d.flags_word.zip(d.null_argument_bit));
    let kind = PlainTable::of(layout, null_flag);
    let compact_int = kind == PlainTable::CompactInt;
    let rec_bytes = kind.slot_bytes(desc);
    let min_bytes = if compact_int {
        DistinctEngineLayout::align_u64_words_len(65 * 8) * 8
    } else {
        DistinctEngineLayout::align_u64_words_len(64_usize.saturating_mul(rec_bytes)) * 8
    };
    let ideal_slots = max_part
        .saturating_mul(2)
        .max(64)
        .checked_next_power_of_two()
        .unwrap_or(usize::MAX);
    let raw_ideal_bytes = if compact_int {
        ideal_slots
            .saturating_add((ideal_slots / 64).max(1))
            .saturating_mul(8)
    } else {
        ideal_slots.saturating_mul(rec_bytes)
    };
    let root_cap_bytes = if shape.pbits < 11 {
        4_usize << 20
    } else {
        OWNER_TABLE_CAP_DEFAULT
    };
    let ideal_bytes = DistinctEngineLayout::align_u64_words_len(
        raw_ideal_bytes.min(root_cap_bytes).max(min_bytes),
    ) * 8;
    let floor_bytes = if compact_int {
        3 * 8
    } else {
        DistinctEngineLayout::align_u64_words_len(2_usize.saturating_mul(rec_bytes)) * 8
    };
    let (mut table, res, table_bytes) =
        alloc_plain_distinct_table(ideal_bytes, floor_bytes, shape.owners, pool)?;

    let mut stats = OwnerFoldStats {
        cap_bytes: table_bytes,
        scratch_reuses: u64::try_from(parts.len().saturating_sub(1)).unwrap_or(0),
        ..OwnerFoldStats::default()
    };
    let mut owner_count = 0_u64;
    let cap_cap = if shape.pbits >= 11 {
        usize::MAX
    } else {
        (1_usize << 20) / rec_bytes
    };
    let ctx = PlainDistinctCtx {
        desc,
        null_flag,
        pbits: shape.pbits,
        input: &input,
        runs,
        cancel,
    };
    let mut table_dirty = false;
    for &p in parts {
        let est = load(p)?;
        if est == 0 {
            continue;
        }
        let root_g = est.min(cap_cap);
        owner_count += fold_plain_distinct_sub(
            &mut table,
            &mut table_dirty,
            kind,
            &ctx,
            PlainSubState::root(p, est, root_g),
            &mut stats,
        )?;
    }
    stats.groups_folded = owner_count;
    drop(table);
    drop(res);
    Ok((owner_count, stats))
}

/// Fast path for global single `COUNT(DISTINCT x)` with zero riders (Q04, Q05):
/// each parallel owner counts non-null unique records per partition and sums
/// the scalar counts across owners with zero pair `Runs` materialization,
/// zero second `T1`, and zero second group hash table. Resident fingerprint
/// `runs` fold into each partition's table beside its block records.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] before any owner spawns
/// when the query pool refuses the owner partition directory, and
/// [`DataFusionError`] when an owner fails or panics, the count overflows
/// `i64`, or the output batch is refused.
///
/// # Panics
///
/// Panics if called outside a Tokio runtime context, where
/// [`tokio::task::JoinSet::spawn_blocking`] panics.
async fn run_global_single_distinct_scalar(
    layout: &Arc<DistinctEngineLayout>,
    stores: MergeStores,
    runs: EntryRunSet,
    shape: MergeShape,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancelFlag,
    metrics: Option<&DistinctExecutionMetrics>,
) -> DataFusionResult<(RecordBatch, FusedReservation, MergeProbeStats)> {
    let stores = Arc::new(stores);
    let runs = Arc::new(runs);
    let dir = OwnerPartitionDirectory::try_new(shape.num_parts, shape.owners, pool)?;
    let mut join_set = tokio::task::JoinSet::new();
    for owner_id in 0..shape.owners {
        let dir_o = Arc::clone(&dir);
        let layout_o = Arc::clone(layout);
        let stores_o = Arc::clone(&stores);
        let runs_o = Arc::clone(&runs);
        let pool_o = Arc::clone(pool);
        let cancel_o = cancel.clone();
        join_set.spawn_blocking(move || {
            let parts = dir_o.owner(owner_id);
            count_plain_owner(
                &layout_o, &stores_o, &runs_o, parts, shape, &pool_o, &cancel_o,
            )
        });
    }

    let mut total_count = 0_u64;
    let mut total_stats = OwnerFoldStats::default();
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok((cnt, stats))) => {
                if let Some(m) = metrics {
                    m.record_owner_telemetry(&stats);
                }
                total_count += cnt;
                total_stats.cap_bytes = total_stats.cap_bytes.max(stats.cap_bytes);
                total_stats.scratch_reuses += stats.scratch_reuses;
                total_stats.groups_folded += stats.groups_folded;
                total_stats.records_folded += stats.records_folded;
                total_stats.insert_failures += stats.insert_failures;
                total_stats.sub_retries += stats.sub_retries;
            }
            Ok(Err(e)) => {
                cancel.token().cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(e);
            }
            Err(e) => {
                cancel.token().cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "plain distinct owner join error: {e}"
                )));
            }
        }
    }
    drop((stores, runs));

    let schema = Arc::new(arrow::datatypes::Schema::new(vec![
        arrow::datatypes::Field::new("d", arrow::datatypes::DataType::Int64, false),
    ]));
    let empty_for_offset = layout.top_k.is_some_and(|tk| tk.offset >= 1);
    let col: arrow::array::ArrayRef = if empty_for_offset {
        arrow::array::new_empty_array(&arrow::datatypes::DataType::Int64)
    } else {
        let val = i64::try_from(total_count).map_err(|_| {
            DataFusionError::Execution("global distinct count overflows i64".to_owned())
        })?;
        Arc::new(arrow::array::Int64Array::from(vec![val]))
    };
    let batch = RecordBatch::try_new(schema, vec![col])
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    let mut out_res = FusedReservation::new("DistinctOutputBatch", pool);
    out_res.sync_exact(batch.get_array_memory_size())?;

    #[cfg(any(test, feature = "test-support"))]
    let probe_stats = MergeProbeStats {
        unique_pairs: usize::try_from(total_count).unwrap_or(usize::MAX),
        groups_folded: 1,
        winner_strings: batch.num_rows(),
        max_worker_heap_len: 0,
        max_final_heap_len: batch.num_rows(),
    };
    #[cfg(not(any(test, feature = "test-support")))]
    let probe_stats = MergeProbeStats;
    Ok((batch, out_res, probe_stats))
}

/// Worker-sharded [`PartitionInput`] view over every `owners`-th worker
/// output of a [`MergeStores`], starting at `owner_id`, used when runtime
/// partition skew splits a hot group-routed partition across parallel owners.
struct ShardedBlockStores<'a> {
    stores: &'a MergeStores,
    desc: &'a RecordDesc,
    /// The merge's shared flag, borrowed by every per-shard input.
    cancel: &'a CancelFlag,
    owner_id: usize,
    owners: usize,
}

impl ShardedBlockStores<'_> {
    /// Returns one single-source input per worker output in this shard.
    fn shards(&self) -> impl Iterator<Item = MergeInput<'_>> {
        (self.owner_id..self.stores.len())
            .step_by(self.owners.max(1))
            .map(|idx| self.stores.input(idx..idx + 1, self.desc, self.cancel))
    }
}

impl PartitionInput for ShardedBlockStores<'_> {
    fn estimated_records(&self, partition: u32) -> usize {
        self.shards().map(|s| s.estimated_records(partition)).sum()
    }

    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        self.shards()
            .try_for_each(|shard| shard.visit_partition(partition, visitor))
    }
}

/// Reservation-backed flat-slab per-partition batcher avoiding 1-record
/// `BlockStore` span fragmentation and per-push governor contention while
/// admitting all retained slab capacity once under [`FusedReservation`].
///
/// The staging slab is checked out of the process [`RegionDepot`] without
/// re-zeroing and parked back on drop, so successive resplits reuse faulted
/// pages. Slab contents are unspecified: every record slot is written by
/// [`Self::push`] before any flush reads it, and per-partition lengths start
/// at zero for each batcher.
///
/// [`RegionDepot`]: crate::resources::memory::RegionDepot
pub(super) struct ResplitPartBatcher {
    data: Vec<u64>,
    lens: Vec<u16>,
    pair_rw: usize,
    batch_recs: usize,
    batch_words: usize,
    /// Region depot `data` is checked out from and parked back into.
    depot: Arc<RegionDepot>,
    /// Charge for `data` and `lens`, declared last so it is released only
    /// after both are freed.
    _res: FusedReservation,
}

impl ResplitPartBatcher {
    /// Target per-worker staging slab budget (4 MiB) before scaling `batch_recs`
    /// down for high partition counts; memory-pool pressure halves further down
    /// to unbuffered (`batch_recs == 0`) rather than failing or thrashing mid-push.
    const TARGET_SLAB_BYTES: usize = 4 << 20;
    const MAX_BATCH_RECS: usize = 64;

    /// Opens a batcher staging up to [`Self::MAX_BATCH_RECS`] records of
    /// `pair_rw` words for each of `num_parts` partitions, charging the
    /// reused or freshly allocated slab plus its length table to `pool`
    /// before use and halving the per-partition batch on refusal down to
    /// unbuffered pass-through.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] for any pool failure other than
    /// [`DataFusionError::ResourcesExhausted`], which only shrinks the batch.
    pub(super) fn try_new(
        num_parts: usize,
        pair_rw: usize,
        label: &str,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        Self::try_new_in(
            num_parts,
            pair_rw,
            label,
            pool,
            RegionDepot::governing(pool),
        )
    }

    /// [`Self::try_new`] checking out from and parking into `depot`.
    ///
    /// # Errors
    ///
    /// See [`Self::try_new`].
    fn try_new_in(
        num_parts: usize,
        pair_rw: usize,
        label: &str,
        pool: &Arc<dyn MemoryPool>,
        depot: Arc<RegionDepot>,
    ) -> DataFusionResult<Self> {
        let mut res = FusedReservation::new(label, pool);
        let lens_bytes = num_parts.saturating_mul(size_of::<u16>());
        let max_u16_recs = usize::from(u16::MAX) / pair_rw.max(1);
        let per_rec_words = num_parts.saturating_mul(pair_rw);
        let mut batch_recs = if per_rec_words == 0 {
            0
        } else {
            (Self::TARGET_SLAB_BYTES / per_rec_words.saturating_mul(size_of::<u64>()))
                .clamp(1, Self::MAX_BATCH_RECS)
                .min(max_u16_recs)
        };
        let mut data = Vec::new();
        while batch_recs > 0 {
            match depot
                .try_take_initialized_u64_vec(batch_recs.saturating_mul(per_rec_words), &mut res)
                .and_then(|buf| {
                    let bytes = buf.capacity().saturating_mul(size_of::<u64>());
                    match res.sync_exact(bytes.saturating_add(lens_bytes)) {
                        Ok(()) => Ok(buf),
                        Err(err) => {
                            depot.put_initialized_u64_vec(buf);
                            res.sync_exact(0)?;
                            Err(err)
                        }
                    }
                }) {
                Ok(buf) => {
                    data = buf;
                    break;
                }
                Err(DataFusionError::ResourcesExhausted(_)) => batch_recs /= 2,
                Err(err) => return Err(err),
            }
        }
        let lens = if batch_recs == 0 {
            Vec::new()
        } else {
            vec![0; num_parts]
        };
        Ok(Self {
            data,
            lens,
            pair_rw,
            batch_recs,
            batch_words: batch_recs.saturating_mul(pair_rw),
            depot,
            _res: res,
        })
    }

    /// Stages `pair` for partition `part`, flushing that partition's full
    /// batch into `out` (or `pair` alone when unbuffered).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] when `out` cannot grow.
    ///
    /// # Panics
    ///
    /// Panics if `part` is outside the batcher's partition count or `pair`
    /// is not `pair_rw` words.
    pub(super) fn push(
        &mut self,
        part: u32,
        pair: &[u64],
        out: &mut BlockStore,
    ) -> DataFusionResult<()> {
        if self.batch_words == 0 {
            return out.flush_block(part, pair, 1);
        }
        let p = part as usize;
        let base = p * self.batch_words;
        let len = usize::from(self.lens[p]);
        self.data[base + len..base + len + self.pair_rw].copy_from_slice(pair);
        let new_len = len + self.pair_rw;
        if new_len >= self.batch_words {
            out.flush_block(part, &self.data[base..base + new_len], self.batch_recs)?;
            self.lens[p] = 0;
        } else {
            self.lens[p] = u16::try_from(new_len).unwrap_or(u16::MAX);
        }
        Ok(())
    }

    /// Flushes every partially filled partition batch into `out`, checking
    /// `cancel` before each partition flush.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or when `out` cannot grow.
    pub(super) fn flush_all(
        &mut self,
        out: &mut BlockStore,
        cancel: &CancellationToken,
    ) -> DataFusionResult<()> {
        if self.batch_words == 0 {
            return Ok(());
        }
        for (p_idx, slot_len) in self.lens.iter_mut().enumerate() {
            let len = usize::from(*slot_len);
            if len > 0 {
                check_cancel(cancel)?;
                let base = p_idx * self.batch_words;
                let n = len / self.pair_rw;
                out.flush_block(
                    u32::try_from(p_idx).unwrap_or(0),
                    &self.data[base..base + len],
                    n,
                )?;
                *slot_len = 0;
            }
        }
        Ok(())
    }
}

impl Drop for ResplitPartBatcher {
    /// Parks the staging slab in its region depot for the next
    /// resplit (or frees it when the depot declines it); field drop order
    /// then frees `lens` before `res` releases the charge covering both, so
    /// the pool never admits either allocation's bytes while it is live.
    fn drop(&mut self) {
        self.depot
            .put_initialized_u64_vec(std::mem::take(&mut self.data));
    }
}

/// Splits runtime-skewed group-routed worker [`BlockStore`]s across owners by
/// worker store shard, deduplicating pairs per shard and repartitioning by full
/// pair key so pair-routed Round 1 + Round 2 execute without collapsing onto 1
/// thread and without double-counting pairs present in multiple stores.
/// Each owner folds its shard on a blocking task and stages pairs through a
/// [`ResplitPartBatcher`]; the first failure cancels `cancel` and aborts and
/// drains the remaining owners before returning, so no partial store escapes.
///
/// # Errors
///
/// Propagates owner store and batcher admission, Round-1 fold, cancellation,
/// and block-flush errors, and returns [`DataFusionError::Execution`] when an
/// owner task fails to join.
async fn resplit_skewed_group_stores(
    layout: Arc<DistinctEngineLayout>,
    stores: Arc<MergeStores>,
    shape: MergeShape,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancelFlag,
    metrics: Option<&DistinctExecutionMetrics>,
) -> DataFusionResult<Vec<BlockStore>> {
    let mut pair_desc = layout.fold.record.clone();
    pair_desc.route_words = pair_desc.key_words;
    let r1_plan = layout.one_round_owner_plan(
        pair_desc,
        64,
        Some(shape.total_rows),
        shape.pbits,
        ResultForm::Runs,
        shape.owners,
    );
    let dir = OwnerPartitionDirectory::try_new(shape.num_parts, 1, pool)?;
    let mut join_set = tokio::task::JoinSet::new();
    for owner_id in 0..shape.owners {
        let dir_o = Arc::clone(&dir);
        let layout_o = Arc::clone(&layout);
        let plan_o = r1_plan.clone();
        let stores_o = Arc::clone(&stores);
        let pool_o = Arc::clone(pool);
        let cancel_o = cancel.clone();
        join_set.spawn_blocking(move || {
            let parts = dir_o.owner(0);
            let input = ShardedBlockStores {
                stores: &stores_o,
                desc: &layout_o.fold.record,
                cancel: &cancel_o,
                owner_id,
                owners: shape.owners,
            };
            let pair_rw = layout_o.fold.record.words();
            let kw = layout_o.fold.record.key_words;
            let pbits = u32::from(shape.pbits);
            let mut out_store = BlockStore::new(
                shape.num_parts,
                pair_rw,
                TrackedReservation::new("DistinctSkewResplit", &pool_o),
            )?;
            let mut batcher = ResplitPartBatcher::try_new(
                shape.num_parts,
                pair_rw,
                "DistinctSkewResplitBatch",
                &pool_o,
            )?;
            let mut stats = OwnerFoldStats::default();
            fold_one_round_with_recovery(
                "DistinctSkewResplitOwner",
                &plan_o,
                &input,
                parts,
                &pool_o,
                cancel_o.token(),
                |r1_out| {
                    let (g, r, mh) = read_owned_output_stats(&r1_out);
                    stats.cap_bytes = stats.cap_bytes.max(r1_out.reserved_bytes());
                    stats.groups_folded += g;
                    stats.records_folded += r;
                    stats.max_heap_len = stats.max_heap_len.max(mh);
                    visit_owned_output_records(
                        &r1_out,
                        ResultForm::Runs,
                        pair_rw,
                        cancel_o.token(),
                        |pair| {
                            let part = KeyHash::of(&pair[..kw]).partition(pbits);
                            batcher.push(part, pair, &mut out_store)
                        },
                    )
                },
            )?;
            batcher.flush_all(&mut out_store, cancel_o.token())?;
            Ok((out_store, stats))
        });
    }
    let mut pair_stores = Vec::with_capacity(shape.owners);
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok((store, stats))) => {
                if let Some(m) = metrics {
                    m.record_owner_telemetry(&stats);
                }
                pair_stores.push(store);
            }
            Ok(Err(e)) => {
                cancel.token().cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(e);
            }
            Err(e) => {
                cancel.token().cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "skew resplit join error: {e}"
                )));
            }
        }
    }
    Ok(pair_stores)
}

/// Runs Round-1 pair-dedup and parallel per-owner `T1` -> `BlockStore` conversion
/// across all `shape.owners` owners without any serial bottleneck.
///
/// # Errors
///
/// Propagates owner-directory reservation, Round-1 dedup or conversion,
/// join, or cancellation errors; remaining owners are aborted and drained.
async fn run_r1_pair_dedup_and_convert_stage(
    layout: &Arc<DistinctEngineLayout>,
    stores: Arc<MergeStores>,
    shape: MergeShape,
    r2_target: (u8, usize),
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancelFlag,
    metrics: Option<&DistinctExecutionMetrics>,
) -> DataFusionResult<Vec<BlockStore>> {
    let (r2_pbits, r2_num_parts) = r2_target;
    let dir = OwnerPartitionDirectory::try_new(shape.num_parts, shape.owners, pool)?;
    let mut r1_set = tokio::task::JoinSet::new();
    for owner_id in 0..shape.owners {
        let dir_o = Arc::clone(&dir);
        let layout_o = Arc::clone(layout);
        let stores_o = Arc::clone(&stores);
        let pool_o = Arc::clone(pool);
        let cancel_o = cancel.clone();
        r1_set.spawn_blocking(move || {
            let parts = dir_o.owner(owner_id);
            let input = stores_o.all(&layout_o.fold.record, &cancel_o);
            super::r1_convert::fold_and_convert_owner_r1(
                &layout_o,
                (shape.pbits, shape.owners),
                &input,
                parts,
                (r2_pbits, r2_num_parts),
                &pool_o,
                cancel_o.token(),
            )
        });
    }

    let mut r2_stores = Vec::with_capacity(shape.owners);
    while let Some(joined) = r1_set.join_next().await {
        match joined {
            Ok(Ok((r2_store_opt, stats))) => {
                if let Some(m) = metrics {
                    m.record_owner_telemetry(&stats);
                }
                if let Some(store) = r2_store_opt {
                    r2_stores.push(store);
                }
            }
            Ok(Err(e)) => {
                cancel.token().cancel();
                abort_and_drain_join_set(&mut r1_set).await;
                return Err(e);
            }
            Err(e) => {
                cancel.token().cancel();
                abort_and_drain_join_set(&mut r1_set).await;
                return Err(DataFusionError::Execution(format!(
                    "owner R1 join error: {e}"
                )));
            }
        }
    }
    Ok(r2_stores)
}

/// Runs pair-routed parallel Round-1 pair dedup + parallel per-owner `T1`/dense
/// re-partition -> parallel Round-2 `OwnerFold` final group fold.
///
/// # Errors
///
/// Propagates Round-1 stage, owner-directory reservation, Round-2 fold,
/// join, or cancellation errors.
async fn run_parallel_pair_routed_two_stage(
    layout: Arc<DistinctEngineLayout>,
    stores: Arc<MergeStores>,
    shape: MergeShape,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancelFlag,
    metrics: Option<&DistinctExecutionMetrics>,
) -> DataFusionResult<(Vec<OwnedOutput>, ResultForm, OwnerFoldStats)> {
    let acc_desc = &layout.fold.accumulator;
    let r2_pbits = if layout.group_words == 0 {
        PARTITION_MIN_BITS
    } else {
        partition_bits(
            shape.est_groups.max(16),
            u64::try_from(acc_desc.bytes()).unwrap_or(64),
            256 * 1024,
        )
        .max(PARTITION_MIN_BITS)
    };
    // Fit the common Round-2 geometry once before dispatch so every owner
    // routes by the same bits and admits multi-record openings under them.
    let r2_pbits = super::r1_convert::r2_accumulator_phase(
        &layout,
        r2_pbits,
        shape.est_groups,
        shape.owners,
        pool,
    )
    .common_pbits;
    let r2_num_parts = 1_usize << r2_pbits;
    let r2_stores = run_r1_pair_dedup_and_convert_stage(
        &layout,
        Arc::clone(&stores),
        shape,
        (r2_pbits, r2_num_parts),
        pool,
        cancel,
        metrics,
    )
    .await?;
    drop(stores);

    if layout.group_words == 0 {
        let outs = fold_global_r2_stores(&layout, &r2_stores, r2_num_parts, pool, cancel.token())?;
        return Ok((
            outs,
            ResultForm::Runs,
            OwnerFoldStats {
                groups_folded: 1,
                ..OwnerFoldStats::default()
            },
        ));
    }

    let r2_stores = Arc::new(r2_stores);
    let r2_owners = shape.owners.min(r2_num_parts).max(1);
    let final_form = layout.final_result_form();
    let r2_plan = layout.one_round_owner_plan(
        acc_desc.clone(),
        64,
        Some(shape.total_rows),
        r2_pbits,
        final_form,
        r2_owners,
    );

    let r2_dir = OwnerPartitionDirectory::try_new(r2_num_parts, r2_owners, pool)?;
    let mut r2_set = tokio::task::JoinSet::new();
    for owner_id in 0..r2_owners {
        let dir_o = Arc::clone(&r2_dir);
        let plan_o = r2_plan.clone();
        let stores_o = Arc::clone(&r2_stores);
        let pool_o = Arc::clone(pool);
        let cancel_o = cancel.clone();
        r2_set.spawn_blocking(move || {
            let parts = dir_o.owner(owner_id);
            let input = CombinedBlockStores { stores: &stores_o };
            fold_one_round_batches(&plan_o, &input, parts, &pool_o, cancel_o.token())
        });
    }
    let (outs, stats) = collect_owner_outputs(&mut r2_set, cancel.token(), metrics).await?;
    Ok((outs, final_form, stats))
}

/// Folds single-group global Round-2 records across all Round-1 workers into
/// a single [`OwnedOutput`].
fn fold_global_r2_stores(
    layout: &DistinctEngineLayout,
    r2_stores: &[BlockStore],
    r2_num_parts: usize,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<Vec<OwnedOutput>> {
    let acc_desc = &layout.fold.accumulator;
    let mut combined = vec![0_u64; acc_desc.words()];
    let mut have = false;
    for store in r2_stores {
        for p in 0..r2_num_parts {
            let p_u32 = u32::try_from(p).unwrap_or(0);
            store.visit_partition(p_u32, &mut |block| {
                for rec in block.chunks_exact(acc_desc.words()) {
                    if have {
                        fold_record(acc_desc, &mut combined, rec)?;
                    } else {
                        combined.copy_from_slice(rec);
                        have = true;
                    }
                }
                Ok(ControlFlow::Continue(()))
            })?;
        }
    }
    let mut final_out_store = Vec::new();
    if have {
        let single_plan =
            layout.one_round_owner_plan(acc_desc.clone(), 1, Some(1), 0, ResultForm::Runs, 1);
        let region_bytes = single_plan.min_bytes()?;
        let region = OwnerRegion::try_open(
            TrackedReservation::new("GlobalDistinctOut", pool),
            region_bytes,
            &single_plan,
        )?;
        let mut single_in = BlockStore::new(
            1,
            acc_desc.words(),
            TrackedReservation::new("GlobalSingleIn", pool),
        )?;
        single_in.flush_block(0, &combined, 1)?;
        let mut fold = OwnerFold::try_open(single_plan, region, cancel.clone())?;
        fold.fold_partition(0, &single_in)?;
        final_out_store.push(fold.finish()?);
    }
    Ok(final_out_store)
}

/// Joins all spawned owner tasks, cancelling siblings on first failure.
async fn collect_owner_outputs(
    join_set: &mut tokio::task::JoinSet<DataFusionResult<(Vec<OwnedOutput>, OwnerFoldStats)>>,
    cancel: &CancellationToken,
    metrics: Option<&DistinctExecutionMetrics>,
) -> DataFusionResult<(Vec<OwnedOutput>, OwnerFoldStats)> {
    let mut out = Vec::new();
    let mut total = OwnerFoldStats::default();
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok((owner_outs, stats))) => {
                if let Some(m) = metrics {
                    m.record_owner_telemetry(&stats);
                }
                total.cap_bytes = total.cap_bytes.max(stats.cap_bytes);
                total.scratch_reuses += stats.scratch_reuses;
                total.groups_folded += stats.groups_folded;
                total.records_folded += stats.records_folded;
                total.insert_failures += stats.insert_failures;
                total.sub_retries += stats.sub_retries;
                total.region_growth_retries += stats.region_growth_retries;
                total.max_heap_len = total.max_heap_len.max(stats.max_heap_len);
                out.extend(owner_outs);
            }
            Ok(Err(e)) => {
                cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(e);
            }
            Err(e) => {
                cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "owner fold join error: {e}"
                )));
            }
        }
    }
    Ok((out, total))
}

#[cfg(test)]
mod c3_tests;
