//! Shared safe-Rust bounded [`OwnerFold`] supporting one-round aggregation,
//! two-round `COUNT(DISTINCT)` (ordinary pair path with shared Round-2 [`T1`]
//! and observed-only dense index with multi-depth replay suppression and full
//! invalid-domain recovery), tagged multi-argument distinct, Top-K reduction,
//! and bounded-interval cancellation polling.

use std::ops::ControlFlow;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "owner_work.rs"]
mod work;
#[cfg(test)]
pub(crate) use work::TABLE_RETRIES;
pub(crate) use work::fill_threshold;
use work::{OwnerWork, SubState, floor_pow2, table_cap_for, table_groups};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryLimit, MemoryPool};
use tokio_util::sync::CancellationToken;

use crate::resources::memory::TrackedReservation;

use super::dense::{DENSE_W_POS, DenseAreaMeta, DenseOutcome};
use super::probe::{
    CountCandidates, LeafCandidates, ResultSink, TableProbe, fold_pairs_direct_to_acc,
    reduce_count_candidates, reduce_src_into_result,
};
use super::region::{
    OWNER_HDR_BYTES, OwnedOutput, OwnerPlan, OwnerRegion, RUN_OFF, RegionLayout, ResultForm,
    TABLE_HDR_BYTES,
};
use super::t1::{
    BlockSink, MachineFacts, PARTITION_MIN_BITS, PARTITION_SLICE, T1, T1BypassPolicy, T1Plan,
    T1PushOutcome, T1State, T1View, partition_bits,
};
use super::topk::{
    CANCEL_POLL_INTERVAL, CancelFlag, CancelPoll, CountTopConfig, KeyTieCmp, OwnerHeader,
    sort_count_topk, unpack_u32_pair,
};
#[cfg(test)]
use super::topk::{KeyTopConfig, sort_key_topk};
use super::{RecordDesc, set_record_valid};
use crate::storage::dictionary::key::{MAX_ROUTE_BITS, route_and_full};

/// Maximum dense span encodable in the 23-bit span field (`2^23`).
pub(crate) const DENSE_SPAN_MAX: u64 = 1 << 23;

/// Tabulated `round(b * ln(2) * 2^16)` for `b = 0..=20`.
const LN_P_Q16: [u64; 21] = [
    0, 45_426, 90_852, 136_278, 181_704, 227_130, 272_557, 317_983, 363_409, 408_835, 454_261,
    499_687, 545_113, 590_539, 635_965, 681_391, 726_817, 772_244, 817_670, 863_096, 908_522,
];

/// Returns whether a dense round-1 domain of `span` entries with
/// `slot_bytes`-byte accumulators pays off for `rows` input rows within `grant`.
#[inline]
#[must_use]
pub(crate) const fn dense_pays(span: u64, slot_bytes: u64, rows: u64, grant: u64) -> bool {
    const SPAN_PER_ROW: u64 = 64;
    span > 0
        && span <= rows.saturating_mul(SPAN_PER_ROW)
        && span.saturating_mul(4 + slot_bytes) <= grant
}

/// Estimates the maximum number of groups held by the fullest of `owners`
/// parallel owners (`mean + sqrt(2 * mean * ln(owners_pow2))`).
#[must_use]
pub(crate) fn owner_share(groups: u64, owners: u32) -> u64 {
    if owners <= 1 {
        return groups;
    }
    let mean = groups.div_ceil(u64::from(owners));
    let log_idx = (owners.next_power_of_two().trailing_zeros() as usize).min(20);
    let ln = u128::from(LN_P_Q16[log_idx]);
    let excess = ((2 * u128::from(mean) * ln) >> 16).isqrt();
    let excess_u64 = u64::try_from(excess).unwrap_or(u64::MAX).saturating_add(1);
    mean.saturating_add(excess_u64).min(groups)
}

/// Caller-owned partition reference in an immutable Round-1 replay schedule
/// bound to [`OwnerFold`].
#[derive(Clone, Copy)]
pub(crate) struct PartitionEntry<'a> {
    /// Partition index within `0..(1 << plan.pbits)`.
    pub(crate) partition: u32,
    /// Immutable block input providing this partition's records.
    pub(crate) input: &'a dyn PartitionInput,
}

/// Bounded caller-owned Round-2 block sink and replayable partition input.
pub(crate) trait Round2Spill: BlockSink + PartitionInput {}

impl<T: BlockSink + PartitionInput> Round2Spill for T {}

/// Replayable immutable partition block input consumed by [`OwnerFold`].
pub(crate) trait PartitionInput {
    /// Returns the estimated number of records in `partition`.
    fn estimated_records(&self, partition: u32) -> usize;

    /// Visits every immutable block of `partition` in stable order without
    /// copying rows. Returning `ControlFlow::Break(())` stops iteration early.
    ///
    /// # Errors
    ///
    /// Propagates any read, decode, or cancellation error from the block source.
    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()>;
}

/// Simple deterministic [`PartitionInput`] backed by contiguous `u64` blocks.
#[cfg(test)]
pub(crate) use super::distinct::InMemoryPartitionInput;

/// Validates that every scheduled partition index fits `1 << pbits.min(11)`.
fn validate_schedule_parts(pbits: u8, schedule: &[PartitionEntry<'_>]) -> DataFusionResult<()> {
    let max_parts = 1_usize << pbits.min(11);
    for entry in schedule {
        if usize::try_from(entry.partition).is_ok_and(|p| p >= max_parts) {
            return Err(DataFusionError::Plan(format!(
                "partition {} out of range for pbits {pbits}",
                entry.partition
            )));
        }
    }
    Ok(())
}

/// Opens shared [`T1`] over `slices.round2` using `layout.round2_hot_bytes()`
/// and the owner-calculated `spill_bits(max(groups, 1), acc_bytes).max(3)`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `round2` cannot fit the
/// minimum `T1` geometry.
fn open_round2_t1(
    round2: &mut [u64],
    plan: &OwnerPlan,
    hot_bytes: usize,
) -> DataFusionResult<T1State> {
    let acc_desc = &plan.fold.accumulator;
    let r2_pbits = partition_bits(
        u64::try_from(plan.groups).unwrap_or(u64::MAX).max(1),
        u64::try_from(acc_desc.bytes()).unwrap_or(u64::MAX),
        u64::try_from(PARTITION_SLICE).unwrap_or(u64::MAX),
    )
    .max(PARTITION_MIN_BITS);
    let r2_plan = T1Plan {
        machine: MachineFacts::reference(),
        groups: u64::try_from(plan.groups).unwrap_or(u64::MAX),
        width: 1,
        policy: T1BypassPolicy {
            held: true,
            ..T1BypassPolicy::default()
        },
        table_request_override: Some(hot_bytes),
        disable_run_carry: true,
        pinned_partition_bits: Some(r2_pbits),
        ..T1Plan::default()
    };
    let t1 = T1::try_open(round2, acc_desc, r2_plan)?;
    Ok(t1.suspend())
}

#[cfg(test)]
type SubObserver = Box<dyn FnMut(usize, usize, u8, u8)>;

/// Internal classification of bounded owner-fold resource failures used to
/// choose between growing the constrained resource, splitting multi-partition
/// assignments into independent batches, or returning typed exhaustion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnerFailureKind {
    /// Result run payload slice could not hold all completed group records.
    ResultExhausted,
    /// Working hash table capacity or 63-bit route depth saturated.
    TableSaturated,
    /// Fixed `MAX_RUNS` (2,048) run directory entries were exhausted.
    DirectoryExhausted,
    /// Memory pool refused region admission or allocator capacity exceeded grant.
    ReservationRefused,
}

/// Target mode for Round-1 leaf reduction inside [`OwnerExec`].
enum Round1Target {
    /// One-round owner reducing directly into `slices.result`.
    FinalResult,
    /// Two-round Round-1 pushing deduplicated pairs into `round2_t1`.
    Round2T1,
}

/// Group-colocation and joint pair/accumulator table admission mode.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ColocationMode {
    /// Pair-routed or separate Round-1/Round-2 tables.
    Separate,
    /// Group-colocated with joint pair + direct accumulator table budgeting.
    DirectJoint,
    /// Group-colocated after joint admission declined, preserving full pair capacity.
    DirectOrdinary,
}

impl ColocationMode {
    #[inline]
    const fn is_colocated(self) -> bool {
        !matches!(self, Self::Separate)
    }
}

/// Mutable execution state for [`OwnerFold`], separated from immutable
/// [`OwnerPlan`] so prepared descriptors are borrowed without cloning and
/// Round-1 replay schedules stay bound to caller-owned storage.
struct OwnerExec<'a> {
    region: OwnerRegion,
    cancel: CancelFlag,
    header: OwnerHeader,
    dense: Option<DenseAreaMeta>,
    colocation: ColocationMode,
    round2_t1: Option<T1State>,
    round2_pbits: u8,
    round2_flushed: bool,
    round2_flushes: u64,
    domain_missed: bool,
    schedule: &'a [PartitionEntry<'a>],
    schedule_cursor: usize,
    round2_spill: Option<&'a mut dyn Round2Spill>,
    key_tie_cmp: KeyTieCmp,
    cancel_ops: usize,
    table_dirty_words: usize,
    direct_obs: (usize, usize),
    last_failure: Option<OwnerFailureKind>,
    work: Option<OwnerWork>,
    #[cfg(test)]
    sort_trip_polls: Option<usize>,
    #[cfg(test)]
    last_sort_polls: usize,
    #[cfg(test)]
    sub_observer: Option<SubObserver>,
}

/// Bounded partition reduction owner operating over a single [`OwnerRegion`].
pub(crate) struct OwnerFold<'a> {
    plan: OwnerPlan,
    exec: OwnerExec<'a>,
}

impl<'a> OwnerFold<'a> {
    /// Opens a bounded one-round [`OwnerFold`] (or empty-schedule two-round probe) over `region`.
    /// # Errors
    /// Returns [`DataFusionError`] if `plan` is invalid, `cancel` fired, or region init fails.
    pub(crate) fn try_open(
        plan: OwnerPlan,
        region: OwnerRegion,
        cancel: CancellationToken,
    ) -> DataFusionResult<Self> {
        let cancel = CancelFlag::new(cancel);
        Self::try_open_with(plan, region, &[], None, false, false, cancel)
    }

    /// Opens a bounded two-round [`OwnerFold`] binding caller-owned `schedule` and `round2_spill`.
    /// # Errors
    /// Returns [`DataFusionError`] if `plan` is invalid, a partition exceeds `1 << pbits`,
    /// `cancel` fired, or region init fails.
    pub(crate) fn try_open_two_round(
        plan: OwnerPlan,
        region: OwnerRegion,
        schedule: &'a [PartitionEntry<'a>],
        round2_spill: Option<&'a mut dyn Round2Spill>,
        cancel: CancellationToken,
    ) -> DataFusionResult<Self> {
        validate_schedule_parts(plan.pbits, schedule)?;
        let cancel = CancelFlag::new(cancel);
        Self::try_open_with(plan, region, schedule, round2_spill, false, false, cancel)
    }

    /// Opens a bounded distinct [`OwnerFold`] whose `schedule` is colocated by full group key
    /// (`pair_desc.route_words <= distinct.group_words`) for direct Round-1-to-result reduction.
    /// # Errors
    /// Returns [`DataFusionError`] if `plan` lacks a colocated distinct descriptor, a partition
    /// exceeds `1 << pbits`, `cancel` fired, or region init fails.
    pub(crate) fn try_open_group_colocated(
        plan: OwnerPlan,
        region: OwnerRegion,
        schedule: &'a [PartitionEntry<'a>],
        round2_spill: Option<&'a mut dyn Round2Spill>,
        cancel: CancellationToken,
    ) -> DataFusionResult<Self> {
        let distinct = plan.fold.distinct.as_ref().ok_or_else(|| {
            DataFusionError::Plan(
                "try_open_group_colocated requires distinct descriptor".to_owned(),
            )
        })?;
        if distinct.group_words == 0 || plan.fold.record.route_words > distinct.group_words {
            return Err(DataFusionError::Plan(
                "try_open_group_colocated requires group-colocated route_words".to_owned(),
            ));
        }
        validate_schedule_parts(plan.pbits, schedule)?;
        let cancel = CancelFlag::new(cancel);
        Self::try_open_with(plan, region, schedule, round2_spill, false, true, cancel)
    }

    /// Shared constructor binding `schedule`, `round2_spill`, and a reused [`CancelFlag`].
    /// # Errors
    /// Returns [`DataFusionError`] if `plan` is invalid, `cancel` fired, or region init fails.
    fn try_open_with(
        plan: OwnerPlan,
        mut region: OwnerRegion,
        schedule: &'a [PartitionEntry<'a>],
        round2_spill: Option<&'a mut dyn Round2Spill>,
        table_dirty: bool,
        group_colocated: bool,
        cancel: CancelFlag,
    ) -> DataFusionResult<Self> {
        plan.validate()?;
        cancel.check_boundary()?;
        let layout = *region.layout();
        let n_u32 = match plan.result {
            ResultForm::CountTopK { k, .. } => u32::try_from(k).unwrap_or(u32::MAX),
            #[cfg(test)]
            ResultForm::KeyTopK { k } => u32::try_from(k).unwrap_or(u32::MAX),
            ResultForm::Runs => 0,
        };
        let header = OwnerHeader {
            len: 0,
            n: n_u32,
            table_off: u32::try_from(layout.table_byte_offset()).unwrap_or(u32::MAX),
            worst: 0,
            round2_off: u32::try_from(layout.round2_byte_offset()).unwrap_or(0),
            resume: 0,
            total_bytes: 0,
            groups: 0,
            records: 0,
            thr: 0,
            key_lo: i64::MAX,
            key_hi: i64::MIN,
        };
        let region_dirty = region.take_table_dirty_words();
        let table_dirty_words = if table_dirty {
            region.initialized_table_words()
        } else {
            region_dirty
        };

        let (dense, round2_t1, round2_pbits) = if plan.is_two_round() && !group_colocated {
            let slices = region.split();
            header.write_to(slices.result);
            if !slices.marker.is_empty() {
                slices.marker[0] = (u64::try_from(layout.dense_back_bytes()).unwrap_or(0)) << 32;
            }
            let dense = DenseAreaMeta::open(slices.dense, &plan)?;
            let state = open_round2_t1(slices.round2, &plan, layout.round2_hot_bytes())?;
            let pbits = state.geo.pbits;
            (dense, Some(state), pbits)
        } else if layout.table_byte_offset() == layout.result_bytes() {
            header.write_to(region.header_slice_mut());
            (None, None, 0)
        } else {
            let slices = region.split_active_round1(0);
            header.write_to(slices.result);
            if !slices.marker.is_empty() {
                slices.marker[0] = (u64::try_from(layout.dense_back_bytes()).unwrap_or(0)) << 32;
            }
            let dense = DenseAreaMeta::open(slices.dense, &plan)?;
            (dense, None, 0)
        };
        let key_tie_cmp = plan.resolved_key_cmp();

        Ok(Self {
            plan,
            exec: OwnerExec {
                region,
                cancel,
                header,
                dense,
                colocation: if group_colocated {
                    ColocationMode::DirectJoint
                } else {
                    ColocationMode::Separate
                },
                round2_t1,
                round2_pbits,
                round2_flushed: false,
                round2_flushes: 0,
                domain_missed: false,
                schedule,
                schedule_cursor: 0,
                round2_spill,
                key_tie_cmp,
                cancel_ops: 0,
                table_dirty_words,
                direct_obs: (0, 0),
                last_failure: None,
                work: crate::diagnostics::work_diagnostics_enabled().then(OwnerWork::default),
                #[cfg(test)]
                sort_trip_polls: None,
                #[cfg(test)]
                last_sort_polls: 0,
                #[cfg(test)]
                sub_observer: None,
            },
        })
    }

    /// Clears joint pair/accumulator table sizing when joint region admission failed.
    pub(crate) fn disable_joint_direct(&mut self) {
        if self.exec.colocation == ColocationMode::DirectJoint {
            self.exec.colocation = ColocationMode::DirectOrdinary;
        }
    }

    /// Installs a test observer invoked at each subdivision `(est, groups, depth, reread)`.
    #[cfg(test)]
    pub(crate) fn set_sub_observer(
        &mut self,
        observer: impl FnMut(usize, usize, u8, u8) + 'static,
    ) {
        self.exec.sub_observer = Some(Box::new(observer));
    }

    /// Configures deterministic test cancellation after `n` polls inside final
    /// sorting (`sort_count_topk` / `sort_key_topk`).
    #[cfg(test)]
    pub(crate) fn set_sort_trip_after_polls(&mut self, n: Option<usize>) {
        self.exec.sort_trip_polls = n;
    }

    /// Mutably borrows the underlying [`OwnerRegion`] (for tests).
    #[cfg(test)]
    pub(crate) fn region_mut(&mut self) -> &mut OwnerRegion {
        &mut self.exec.region
    }

    /// Borrows the active [`DenseAreaMeta`] if dense mode is active (for tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn dense_meta(&self) -> Option<&DenseAreaMeta> {
        self.exec.dense.as_ref()
    }

    /// Returns whether Round-2 flushed accumulated blocks to `round2_spill` (for tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn round2_flushed(&self) -> bool {
        self.exec.round2_flushed
    }

    /// Returns the cumulative number of Round-2 pool flushes executed (for tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn round2_flushes(&self) -> u64 {
        self.exec.round2_flushes
    }

    /// Folds every remaining entry in the bound two-round replay schedule.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if invoked on a one-round owner, or
    /// propagates any folding, flush, overflow, or cancellation error.
    pub(crate) fn fold_scheduled(&mut self) -> DataFusionResult<()> {
        if !self.plan.is_two_round() {
            self.exec.emit_work(false);
            return Err(DataFusionError::Plan(
                "fold_scheduled requires a two-round owner plan".to_owned(),
            ));
        }
        while self.exec.schedule_cursor < self.exec.schedule.len() {
            if let Err(err) = self.exec.cancel.check_boundary().and_then(|()| {
                self.exec
                    .fold_two_round_entry(&self.plan, self.exec.schedule_cursor)
            }) {
                self.exec.emit_work(false);
                return Err(err);
            }
            self.exec.schedule_cursor += 1;
        }
        Ok(())
    }

    /// Folds all blocks of `partition` from `input`, replaying once on under-sized estimates and
    /// subdividing up to 63 route bits before returning exhaustion. For two-round plans, `partition`
    /// and `input` must match the next entry in the replay schedule bound at
    /// [`Self::try_open_two_round`]; a dense out-of-domain key discards the dense attempt and
    /// replays `schedule[..=cursor]` through ordinary reduction.
    /// # Errors
    /// Returns [`DataFusionError::Plan`] if `partition` exceeds `1 << pbits` or mismatches the
    /// schedule cursor, [`DataFusionError::Execution`] on cancellation or float overflow, and
    /// [`DataFusionError::ResourcesExhausted`] on scratch, spill, or 63-bit route exhaustion.
    pub(crate) fn fold_partition(
        &mut self,
        partition: u32,
        input: &'a impl PartitionInput,
    ) -> DataFusionResult<()> {
        let res = self.fold_partition_inner(partition, input);
        if res.is_err() {
            self.exec.emit_work(false);
        }
        res
    }

    /// Inner body of [`Self::fold_partition`] routing every error through one emit boundary.
    fn fold_partition_inner(
        &mut self,
        partition: u32,
        input: &'a impl PartitionInput,
    ) -> DataFusionResult<()> {
        self.exec.cancel.check_boundary()?;
        self.exec.last_failure = None;
        let max_parts = 1_usize << self.plan.pbits.min(11);
        if usize::try_from(partition).is_ok_and(|p| p >= max_parts) {
            return Err(DataFusionError::Plan(format!(
                "partition {partition} out of range for pbits {}",
                self.plan.pbits
            )));
        }
        if self.plan.is_two_round() {
            let idx = self.exec.schedule_cursor;
            let entry = self.exec.schedule.get(idx).copied().ok_or_else(|| {
                DataFusionError::Plan(
                    "two-round fold_partition exceeded bound replay schedule".to_owned(),
                )
            })?;
            let input_dyn: &dyn PartitionInput = input;
            if entry.partition != partition || !core::ptr::addr_eq(input_dyn, entry.input) {
                return Err(DataFusionError::Plan(format!(
                    "two-round fold_partition ({partition}) mismatched bound schedule entry {idx} ({})",
                    entry.partition
                )));
            }
            self.exec.fold_two_round_entry(&self.plan, idx)?;
            self.exec.schedule_cursor = idx + 1;
            return Ok(());
        }
        let est = input.estimated_records(partition);
        let root_g = self
            .initial_root_groups(
                est,
                table_groups(est, self.plan.pbits, self.plan.fold.record.bytes()),
            )
            .inspect_err(|_| self.exec.last_failure = Some(OwnerFailureKind::TableSaturated))?;
        let state = SubState::root(partition, est, root_g);
        let mut target = Round1Target::FinalResult;
        self.exec
            .fold_sub_ordinary(
                &self.plan,
                state,
                &self.plan.fold.record,
                input,
                &mut target,
            )
            .map(|_| ())
    }

    /// Promotes a clipped one-round ordinary root estimate to `est` when the
    /// already-admitted region fits a strictly larger table covering `est`.
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] if table fit is below 2.
    fn initial_root_groups(&self, est: usize, root_groups: usize) -> DataFusionResult<usize> {
        let p = &self.plan;
        if root_groups == est
            || p.is_two_round()
            || p.table_cap_override.is_some()
            || self.exec.dense.is_some()
            || self.exec.round2_t1.is_some()
        {
            return Ok(root_groups);
        }
        let fit = super::distinct::round1_table_fit(
            false,
            self.exec.region.layout().table_bytes(),
            p.fold.record.words(),
            p.fold.accumulator.words(),
            0,
            0,
        );
        let (base, full) = (table_cap_for(root_groups, fit)?, table_cap_for(est, fit)?);
        let fits = full > base && fill_threshold(full) >= est && est >= fill_threshold(base);
        Ok(if fits { est } else { root_groups })
    }

    /// Finalizes two-round distinct (draining dense/round2 through Round 2)
    /// or sorts final Top-K outputs, returning [`OwnedOutput`].
    ///
    /// # Errors
    ///
    /// Returns the structured [`OwnerFailureKind`] recorded by the most recent
    /// resource exhaustion failure, if any.
    #[must_use]
    pub(crate) const fn last_failure(&self) -> Option<OwnerFailureKind> {
        self.exec.last_failure
    }

    /// Finishes the owner fold, returning `(DataFusionError, Option<OwnerFailureKind>)` on failure.
    /// # Errors
    /// Returns an error on cancellation, float overflow, or Round-2 resource exhaustion.
    pub(crate) fn finish_with_failure(
        mut self,
    ) -> Result<OwnedOutput, (DataFusionError, Option<OwnerFailureKind>)> {
        let res = self.exec.cancel.check_boundary().and_then(|()| {
            if self.plan.is_two_round() {
                self.exec.finish_two_round(&self.plan)?;
            }
            self.finalize_used_words()
        });
        let failure = self.exec.last_failure;
        let mut work = self.exec.work.take();
        let out = res.and_then(|w| self.exec.region.into_output(w));
        if let Some(w) = work.as_mut() {
            w.emit(if out.is_ok() { "ok" } else { "error" }, failure);
        }
        out.map_err(|err| (err, failure))
    }

    /// Finishes the owner fold and returns the [`OwnedOutput`] holding the
    /// result region (keeping its [`TrackedReservation`] live).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, float overflow, or resource
    /// exhaustion during Round 2.
    pub(crate) fn finish(self) -> DataFusionResult<OwnedOutput> {
        self.finish_with_failure().map_err(|(err, _)| err)
    }

    /// Checks the cancellation boundary, then writes the header and sorts any
    /// Top-K result in place, returning the used result words to publish.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation, including a
    /// cancel raised during the final Round-2 read.
    fn finalize_used_words(&mut self) -> DataFusionResult<usize> {
        self.exec.cancel.check_boundary()?;
        let acc_desc = if self.plan.is_two_round() {
            &self.plan.fold.accumulator
        } else {
            &self.plan.fold.record
        };
        let rw = acc_desc.words();
        let mut poll = CancelPoll::with_flag(&self.exec.cancel, 0);
        #[cfg(test)]
        poll.set_trip_after_polls(self.exec.sort_trip_polls);

        let used_words = match self.plan.result {
            ResultForm::Runs => {
                self.exec
                    .header
                    .write_to(self.exec.region.header_slice_mut());
                if self.exec.header.total_bytes == 0 {
                    OWNER_HDR_BYTES / 8
                } else {
                    (RUN_OFF + usize::try_from(self.exec.header.total_bytes).unwrap_or(0)) / 8
                }
            }
            ResultForm::CountTopK { count_slot, .. } => {
                let slices = self.exec.region.split_active_round1(0);
                let key_cmp = &self.exec.key_tie_cmp;
                self.exec.header.write_to(slices.result);
                let cfg = CountTopConfig {
                    desc: acc_desc,
                    count_slot,
                    key_cmp,
                };
                sort_count_topk(slices.result, self.exec.header.len as usize, cfg, &mut poll)?;
                OWNER_HDR_BYTES / 8 + (self.exec.header.len as usize) * rw
            }
            #[cfg(test)]
            ResultForm::KeyTopK { .. } => {
                let slices = self.exec.region.split_active_round1(0);
                let key_cmp = &self.exec.key_tie_cmp;
                self.exec.header.write_to(slices.result);
                let cfg = KeyTopConfig {
                    desc: acc_desc,
                    key_cmp,
                };
                sort_key_topk(slices.result, self.exec.header.len as usize, cfg, &mut poll)?;
                OWNER_HDR_BYTES / 8 + (self.exec.header.len as usize) * rw
            }
        };
        #[cfg(test)]
        {
            self.exec.last_sort_polls = poll.polls();
        }
        Ok(used_words)
    }

    /// Finalizes output into a compact [`OwnedOutput`] when `CountTopK` results
    /// occupy well under half of `region`, returning the backing [`OwnerRegion`]
    /// for reuse across subsequent partition batches.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, Round-2 completion, sorting, or output errors.
    fn finish_recycling(
        mut self,
        label: &'static str,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<(OwnedOutput, Option<OwnerRegion>)> {
        let res = self.exec.cancel.check_boundary().and_then(|()| {
            if self.plan.is_two_round() {
                self.exec.finish_two_round(&self.plan)?;
            }
            self.finalize_used_words()
        });
        let failure = self.exec.last_failure;
        let mut work = self.exec.work.take();
        let out = res.and_then(|used_words| {
            if matches!(self.plan.result, ResultForm::CountTopK { .. })
                && used_words.saturating_mul(4) <= self.exec.region.layout().total_words()
                && let Ok(compact) = self
                    .exec
                    .region
                    .clone_compact_output_and_keep(used_words, TrackedReservation::new(label, pool))
            {
                return Ok((compact, Some(self.exec.region)));
            }
            Ok((self.exec.region.into_output(used_words)?, None))
        });
        if let Some(w) = work.as_mut() {
            w.emit(if out.is_ok() { "ok" } else { "error" }, failure);
        }
        out
    }
}

impl OwnerExec<'_> {
    /// Polls cancellation at a subdivision step inside a claimed partition via
    /// lock-free [`CancelFlag::check_hot`]; the persistent `cancel_ops` counter
    /// bounds full token checks across consecutive short subdivisions.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when cancelled.
    fn poll_sub_cancel(&mut self) -> DataFusionResult<()> {
        self.cancel_ops = self.cancel_ops.wrapping_add(1);
        self.cancel.check_hot(self.cancel_ops)
    }

    /// Executes Round 1 for `self.schedule[idx]`, recovering via full ordinary
    /// replay over `self.schedule[..=idx]` if dense mode hits an out-of-domain key.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, overflow, spill failure, or
    /// 63-bit route exhaustion.
    fn fold_two_round_entry(&mut self, plan: &OwnerPlan, idx: usize) -> DataFusionResult<()> {
        let entry = self.schedule[idx];
        let est = entry.input.estimated_records(entry.partition);
        if self.fold_round1_partition(plan, entry.partition, est, entry.input)?
            == DenseOutcome::InvalidDomain
        {
            self.recover_and_replay_ordinary(plan, idx)?;
        }
        Ok(())
    }

    /// Executes Round 1 for `partition` (dense identity fold or ordinary pair
    /// fold into Round 2 / dense area).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, float overflow, tag out of
    /// bounds, or 63-bit route exhaustion.
    fn fold_round1_partition(
        &mut self,
        plan: &OwnerPlan,
        partition: u32,
        est: usize,
        input: &dyn PartitionInput,
    ) -> DataFusionResult<DenseOutcome> {
        let pair_desc = &plan.fold.record;
        let identity_dense =
            !self.domain_missed && self.dense.as_ref().is_some_and(|d| d.identity_eligible);
        if identity_dense {
            let root_g = table_groups(est, plan.pbits, 16);
            let state = SubState::root(partition, est, root_g);
            let outcome = self.fold_sub_dense_ident(plan, state, input)?;
            if outcome == DenseOutcome::InvalidDomain {
                return Ok(DenseOutcome::InvalidDomain);
            }
            let slices = self.region.split_active_round1(0);
            DenseAreaMeta::reset_partition_fills(slices.dense);
            return Ok(DenseOutcome::Ok);
        }
        let root_g = table_groups(est, plan.pbits, pair_desc.bytes());
        let state = SubState::root(partition, est, root_g);
        let mut target = Round1Target::Round2T1;
        self.fold_sub_ordinary(plan, state, pair_desc, input, &mut target)
    }

    /// Emits the optional owner diagnostic summary once with authoritative failure state.
    fn emit_work(&mut self, ok: bool) {
        if let Some(w) = self.work.as_mut() {
            w.emit(if ok { "ok" } else { "error" }, self.last_failure);
        }
    }

    /// Discards the entire failed dense attempt and replays `schedule[..=up_to_idx]`
    /// from its original inputs through ordinary reduction with fresh state.
    ///
    /// # Errors
    ///
    /// Propagates any cancellation, overflow, spill failure, or resource
    /// exhaustion during ordinary replay.
    fn recover_and_replay_ordinary(
        &mut self,
        plan: &OwnerPlan,
        up_to_idx: usize,
    ) -> DataFusionResult<()> {
        if let Some(work) = self.work.as_mut() {
            work.record_dense_domain_replay();
        }
        self.domain_missed = true;
        self.dense = None;
        self.round2_flushed = false;
        self.round2_flushes = 0;
        self.header.len = 0;
        self.header.worst = 0;
        self.header.resume = 0;
        self.header.total_bytes = 0;
        self.header.groups = 0;
        self.header.records = 0;
        self.header.thr = 0;
        self.header.key_lo = i64::MAX;
        self.header.key_hi = i64::MIN;
        self.direct_obs = (0, 0);

        let hot_bytes = self.region.layout().round2_hot_bytes();
        let colocated = self.colocation.is_colocated();
        let slices = if colocated {
            self.region.split_active_round1(0)
        } else {
            self.region.split()
        };
        self.header.write_to(slices.result);
        if !slices.marker.is_empty() {
            slices.marker[0] = 0;
        }
        slices.dense.fill(0);
        self.round2_t1 = if colocated {
            None
        } else {
            let state = open_round2_t1(slices.round2, plan, hot_bytes)?;
            self.round2_pbits = state.geo.pbits;
            Some(state)
        };

        let pair_desc = &plan.fold.record;
        for i in 0..=up_to_idx {
            let entry = self.schedule[i];
            let est = entry.input.estimated_records(entry.partition);
            let root_g = table_groups(est, plan.pbits, pair_desc.bytes());
            let state = SubState::root(entry.partition, est, root_g);
            let mut target = Round1Target::Round2T1;
            let _ = self.fold_sub_ordinary(plan, state, pair_desc, entry.input, &mut target)?;
        }
        Ok(())
    }

    /// Recursive 1-round / Round-1 pair-table subdivision loop.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, float overflow, or 63-bit
    /// route exhaustion.
    fn fold_sub_ordinary(
        &mut self,
        plan: &OwnerPlan,
        state: SubState,
        desc: &RecordDesc,
        input: &dyn PartitionInput,
        target: &mut Round1Target,
    ) -> DataFusionResult<DenseOutcome> {
        self.poll_sub_cancel()?;
        #[cfg(test)]
        if let Some(obs) = self.sub_observer.as_mut() {
            obs(state.est, state.groups, state.depth, state.reread);
        }
        let table_bytes = self.region.layout().table_bytes();
        let direct_joint = self.colocation == ColocationMode::DirectJoint
            && self.dense.is_none()
            && self.round2_t1.is_none()
            && matches!(target, Round1Target::Round2T1);
        let fit = super::distinct::round1_table_fit(
            direct_joint,
            table_bytes,
            desc.words(),
            plan.fold.accumulator.words(),
            self.direct_obs.0,
            self.direct_obs.1,
        );
        let cap = table_cap_for(state.groups, fit)
            .inspect_err(|_| self.last_failure = Some(OwnerFailureKind::TableSaturated))?;

        let final_result = matches!(target, Round1Target::FinalResult);
        let (filled, observed_n, table_len, cands) =
            self.fill_table_from_input(plan, state, (cap, fit), desc, input, final_result)?;

        if filled {
            if state.should_reread() {
                return self.fold_sub_ordinary(plan, state.into_reread(), desc, input, target);
            }
            if state.next_used_bits(plan.pbits) > MAX_ROUTE_BITS {
                self.last_failure = Some(OwnerFailureKind::TableSaturated);
                return Err(DataFusionError::ResourcesExhausted(
                    "owner fold exhausted 63-bit route depth".to_owned(),
                ));
            }
            for s in 0..8_u64 {
                if self.fold_sub_ordinary(plan, state.child(s, observed_n), desc, input, target)?
                    == DenseOutcome::InvalidDomain
                {
                    return Ok(DenseOutcome::InvalidDomain);
                }
            }
            return Ok(DenseOutcome::Ok);
        }

        self.poll_sub_cancel()?;
        match target {
            Round1Target::FinalResult => {
                self.reduce_final_table(plan, cap, table_len, desc, cands)?;
                Ok(DenseOutcome::Ok)
            }
            Round1Target::Round2T1 => {
                if self.colocation.is_colocated()
                    && self.dense.is_none()
                    && self.round2_t1.is_none()
                    && self.try_reduce_round1_direct(plan, cap, table_len, state, desc)?
                {
                    return Ok(DenseOutcome::Ok);
                }
                self.reduce_round1_table(plan, cap, desc)
            }
        }
    }

    /// Probes and folds `input` records for `state` into `slices.table`,
    /// returning `(filled, observed_n, table_len, candidates)`.
    ///
    /// When `final_result` reduces a count Top-K leaf, slot ids that reach the
    /// heap threshold are recorded in the spare table words after the table
    /// (marked dirty for later tables); `candidates` is `None` when the scan
    /// must reduce the leaf instead.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, input read error, or float
    /// accumulation overflow.
    fn fill_table_from_input(
        &mut self,
        plan: &OwnerPlan,
        state: SubState,
        (cap, fit): (usize, usize),
        desc: &RecordDesc,
        input: &dyn PartitionInput,
        final_result: bool,
    ) -> DataFusionResult<(bool, usize, usize, Option<LeafCandidates>)> {
        let (used_bits, need_words) = (state.used_bits(plan.pbits), cap * desc.words());
        let spare_words = (self.region.layout().table_bytes() / 8).saturating_sub(need_words);
        let room = CountCandidates::room(plan.result, &self.header, cap, spare_words);
        let room = if final_result { room } else { 0 };
        let dirty_prefix = need_words.min(self.table_dirty_words);
        self.table_dirty_words = self.table_dirty_words.max(need_words + room);
        self.region.clear_dirty_table(desc, dirty_prefix);
        let slices = self.region.split_round1_with_scratch(need_words, room);
        let (table, spare) = slices.table.split_at_mut(need_words);
        let pure_dedup = self.dense.is_none()
            && desc.riding_slots() == 0
            && desc.validity.is_none()
            && desc.slots.len() <= 1;
        let mut probe = TableProbe {
            table,
            desc,
            cancel: &self.cancel,
            cap,
            full_at: fill_threshold(cap),
            used_bits,
            pbits: plan.pbits,
            depth: state.depth,
            sub: state.sub,
            pure_dedup,
            table_len: 0,
            observed_n: 0,
            filled: false,
            processed: 0,
            ops: 0,
            cand: CountCandidates::open(plan.result, desc, &self.header, spare),
        };
        let track_work = self.work.is_some();
        let mut input_words = 0_usize;
        let visit_res = input.visit_partition(state.partition, &mut |block| {
            if track_work {
                input_words = input_words.saturating_add(block.len());
            }
            probe.visit_block(block)
        });
        let (probe_ops, filled, observed_n, table_len) =
            (probe.ops, probe.filled, probe.observed_n, probe.table_len);
        if let Some(w) = self.work.as_mut() {
            w.record_visit(
                state,
                cap,
                fit,
                input_words,
                probe_ops,
                filled && visit_res.is_ok(),
            );
        }
        visit_res?;
        let cands = probe.cand.finish(table_len);
        Ok((filled, observed_n, table_len, cands))
    }

    /// Dense identity-fold subdivision loop for Round 1 (`[ri + 1, arg]`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, float overflow, or 63-bit
    /// route exhaustion.
    fn fold_sub_dense_ident(
        &mut self,
        plan: &OwnerPlan,
        state: SubState,
        input: &dyn PartitionInput,
    ) -> DataFusionResult<DenseOutcome> {
        self.poll_sub_cancel()?;
        #[cfg(test)]
        if let Some(obs) = self.sub_observer.as_mut() {
            obs(state.est, state.groups, state.depth, state.reread);
        }
        let table_bytes = self.region.layout().table_bytes();
        let fit = floor_pow2(table_bytes.saturating_sub(TABLE_HDR_BYTES) / 16);
        let cap = table_cap_for(state.groups, fit)
            .inspect_err(|_| self.last_failure = Some(OwnerFailureKind::TableSaturated))?;
        let used_bits = state.used_bits(plan.pbits);
        let full_at = fill_threshold(cap);
        let (filled, observed_n, outcome) =
            self.fill_dense_ident_from_input(plan, state, used_bits, (cap, fit), full_at, input)?;
        if outcome == DenseOutcome::InvalidDomain {
            return Ok(DenseOutcome::InvalidDomain);
        }

        if filled {
            if state.should_reread() {
                return self.fold_sub_dense_ident(plan, state.into_reread(), input);
            }
            if state.next_used_bits(plan.pbits) > MAX_ROUTE_BITS {
                self.last_failure = Some(OwnerFailureKind::TableSaturated);
                return Err(DataFusionError::ResourcesExhausted(
                    "dense fold exhausted 63-bit route depth".to_owned(),
                ));
            }
            for s in 0..8_u64 {
                if self.fold_sub_dense_ident(plan, state.child(s, observed_n), input)?
                    == DenseOutcome::InvalidDomain
                {
                    return Ok(DenseOutcome::InvalidDomain);
                }
            }
        }
        Ok(DenseOutcome::Ok)
    }

    /// Probes 2-word identities `[ri + 1, arg]` and initializes/folds observed
    /// dense accumulators only when `stream_pos >= quiet_threshold`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, missing descriptors, input
    /// failure, or float overflow.
    fn fill_dense_ident_from_input(
        &mut self,
        plan: &OwnerPlan,
        state: SubState,
        used_bits: u32,
        (cap, fit): (usize, usize),
        full_at: usize,
        input: &dyn PartitionInput,
    ) -> DataFusionResult<(bool, usize, DenseOutcome)> {
        let pair_rw = plan.fold.record.words();
        let pair_kw = plan.fold.record.key_words;
        let route_words = plan.fold.record.route_words;
        let pbits = u32::from(plan.pbits);
        let dense_meta = self
            .dense
            .as_ref()
            .ok_or_else(|| DataFusionError::Plan("missing dense metadata".to_owned()))?;
        let need_words = cap * 2;
        let dirty_prefix = need_words.min(self.table_dirty_words);
        self.table_dirty_words = self.table_dirty_words.max(need_words);
        let slices = self.region.split_active_round1(need_words);
        let table = &mut slices.table[..need_words];
        if dirty_prefix > 0 {
            table[..dirty_prefix].fill(0);
        }
        DenseAreaMeta::set_ident(slices.dense, true);

        let mut ctx = DenseIdentProbe {
            table,
            dense: slices.dense,
            dense_meta,
            fold: &plan.fold,
            cancel: &self.cancel,
            cap,
            full_at,
            used_bits,
            table_len: 0,
            observed_n: 0,
            ops: 0,
            records: &mut self.header.records,
        };
        let mut filled = false;
        let mut domain_miss = false;
        let mut processed = 0_usize;
        let track_work = self.work.is_some();
        let mut input_words = 0_usize;

        let visit_res = input.visit_partition(state.partition, &mut |block| {
            if track_work {
                input_words = input_words.saturating_add(block.len());
            }
            let nrecs = block.len() / pair_rw;
            let quiet = DenseAreaMeta::quiet_records(ctx.dense, state.depth, state.reread);
            for (i, rec) in block.chunks_exact(pair_rw).enumerate() {
                if processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    ctx.cancel.check_hot(processed)?;
                }
                processed += 1;
                let (route_hash, full_hash) = route_and_full(&rec[..pair_kw], route_words);
                if state.depth > 0 && route_hash.sub(pbits, u32::from(state.depth)) != state.sub {
                    continue;
                }
                match ctx.probe_record(rec, full_hash, i >= quiet)? {
                    DenseProbeStep::InsertedOrFolded => {}
                    DenseProbeStep::TableFull => {
                        filled = true;
                        DenseAreaMeta::advance_stream(ctx.dense, state.depth, nrecs, Some(i));
                        return Ok(ControlFlow::Break(()));
                    }
                    DenseProbeStep::InvalidDomain => {
                        domain_miss = true;
                        return Ok(ControlFlow::Break(()));
                    }
                }
            }
            DenseAreaMeta::advance_stream(ctx.dense, state.depth, nrecs, None);
            Ok(ControlFlow::Continue(()))
        });
        let (observed_n, probe_ops) = (ctx.observed_n, ctx.ops);
        if let Some(w) = self.work.as_mut() {
            w.record_visit(
                state,
                cap,
                fit,
                input_words,
                probe_ops,
                filled && !domain_miss && visit_res.is_ok(),
            );
        }
        visit_res?;
        if domain_miss {
            return Ok((false, observed_n, DenseOutcome::InvalidDomain));
        }
        if !filled {
            slices.dense[DENSE_W_POS] = 0;
        }
        Ok((filled, observed_n, DenseOutcome::Ok))
    }

    /// Flushes `self.header` (retaining `resume`), flushes accumulated Round-2
    /// blocks from `round2_t1` to `round2_spill`, and returns the updated
    /// [`T1State`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if no `round2_spill` sink
    /// was bound, or propagates any cancellation or spill error immediately.
    fn flush_round2_pool(
        &mut self,
        acc_desc: &RecordDesc,
        r2_state: T1State,
    ) -> DataFusionResult<T1State> {
        let Some(spill) = self.round2_spill.as_deref_mut() else {
            self.round2_t1 = Some(r2_state);
            self.last_failure = Some(OwnerFailureKind::ReservationRefused);
            return Err(DataFusionError::ResourcesExhausted(
                "round2 T1 pool exhausted without caller-owned spill store".to_owned(),
            ));
        };
        let slices = self.region.split();
        self.header.write_to(slices.result);
        let mut r2_t1 = match T1::resume(slices.round2, acc_desc, r2_state) {
            Ok(t) => t,
            Err(e) => {
                self.round2_t1 = Some(r2_state);
                return Err(e);
            }
        };
        let flush_res = r2_t1.flush_pool_only_with_cancel(spill, self.cancel.token());
        let next_state = r2_t1.suspend();
        if let Err(e) = flush_res {
            self.round2_t1 = Some(next_state);
            return Err(e);
        }
        self.round2_flushed = true;
        self.round2_flushes = next_state.flushes;
        Ok(next_state)
    }

    /// Reduces Round-1 deduplicated pair table into either `DenseArea` or
    /// shared Round-2 `T1`, retaining the pending pair index in
    /// `self.header.resume` and flushing accumulated Round-2 blocks to
    /// `round2_spill` before retrying on `PoolFull`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, out-of-bounds tag, float
    /// overflow, spill failure, or unrecoverable pool exhaustion.
    fn reduce_round1_table(
        &mut self,
        plan: &OwnerPlan,
        cap: usize,
        pair_desc: &RecordDesc,
    ) -> DataFusionResult<DenseOutcome> {
        let distinct = plan
            .fold
            .distinct
            .as_ref()
            .ok_or_else(|| DataFusionError::Plan("missing distinct descriptor".to_owned()))?;
        let rw = pair_desc.words();
        let sentinel = pair_desc.sentinel();

        if let Some(dense_meta) = &self.dense {
            let slices = self.region.split_active_round1(cap * rw);
            for (idx, rec) in slices.table[..cap * rw].chunks_exact(rw).enumerate() {
                if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    self.cancel.check_hot(idx)?;
                }
                if rec[sentinel] == 0 {
                    continue;
                }
                self.header.records += 1;
                if dense_meta.note_pair(slices.dense, rec, &plan.fold, true)?
                    == DenseOutcome::InvalidDomain
                {
                    return Ok(DenseOutcome::InvalidDomain);
                }
            }
            return Ok(DenseOutcome::Ok);
        }

        let acc_desc = &plan.fold.accumulator;
        let mut r2_state = self.ensure_round2_t1(plan)?;
        let mut idx = self.header.resume as usize;
        let mut flushed_for_idx = false;

        while idx < cap {
            if idx.is_multiple_of(CANCEL_POLL_INTERVAL)
                && let Err(e) = self.cancel.check_hot(idx)
            {
                self.round2_t1 = Some(r2_state);
                return Err(e);
            }
            let outcome = {
                let slices = self.region.split();
                let off = idx * rw;
                let pair = &slices.table[off..off + rw];
                if pair[sentinel] == 0 {
                    idx += 1;
                    flushed_for_idx = false;
                    continue;
                }
                let mut r2_t1 = match T1::resume(slices.round2, acc_desc, r2_state) {
                    Ok(t) => t,
                    Err(e) => {
                        self.round2_t1 = Some(r2_state);
                        return Err(e);
                    }
                };
                let push_res =
                    r2_t1.try_push_distinct_pair(pair, pair_desc, distinct, self.cancel.token());
                r2_state = r2_t1.suspend();
                push_res
            };
            match outcome {
                Ok(T1PushOutcome::Ok) => {
                    self.header.records += 1;
                    idx += 1;
                    flushed_for_idx = false;
                }
                Ok(T1PushOutcome::PoolFull) => {
                    if flushed_for_idx {
                        self.round2_t1 = Some(r2_state);
                        return Err(DataFusionError::ResourcesExhausted(
                            "round2 T1 pool exhausted even after flush".to_owned(),
                        ));
                    }
                    self.header.resume = u32::try_from(idx).unwrap_or(u32::MAX);
                    r2_state = self.flush_round2_pool(acc_desc, r2_state)?;
                    flushed_for_idx = true;
                }
                Err(e) => {
                    self.round2_t1 = Some(r2_state);
                    return Err(e);
                }
            }
        }
        self.header.resume = 0;
        self.header.write_to(self.region.split().result);
        self.round2_t1 = Some(r2_state);
        Ok(DenseOutcome::Ok)
    }

    /// Lazily ensures `round2_t1` is initialized in `slices.round2`, opening
    /// it only when ordinary or fallback Round-2 execution is required.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if Round-2 `T1` geometry cannot fit `slices.round2`.
    fn ensure_round2_t1(&mut self, plan: &OwnerPlan) -> DataFusionResult<T1State> {
        if let Some(state) = self.round2_t1.take() {
            return Ok(state);
        }
        let hot_bytes = self.region.layout().round2_hot_bytes();
        let state = open_round2_t1(self.region.round2_mut(), plan, hot_bytes)?;
        self.round2_pbits = state.geo.pbits;
        Ok(state)
    }

    /// Attempts direct Round-1-to-result reduction for group-colocated leaf
    /// `state` (`slices.table[..cap * pair_rw]`) without touching `round2`.
    ///
    /// Returns `Ok(true)` if every pair folded cleanly into scratch accumulator
    /// slots and was emitted to `slices.result`, or `Ok(false)` to fall back to
    /// [`Self::reduce_round1_table`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on missing descriptors, cancellation,
    /// float overflow, or result buffer exhaustion.
    fn try_reduce_round1_direct(
        &mut self,
        plan: &OwnerPlan,
        cap: usize,
        occupied_pairs: usize,
        state: SubState,
        pair_desc: &RecordDesc,
    ) -> DataFusionResult<bool> {
        let distinct = plan
            .fold
            .distinct
            .as_ref()
            .ok_or_else(|| DataFusionError::Plan("missing distinct descriptor".to_owned()))?;
        let (acc_desc, pair_rw) = (&plan.fold.accumulator, pair_desc.words());
        let (acc_rw, pair_words_used) = (acc_desc.words(), cap * pair_rw);
        let table_words = self.region.layout().table_bytes() / 8;
        let slack_acc_cap = floor_pow2(table_words.saturating_sub(pair_words_used) / acc_rw.max(1));
        let max_acc_cap = cap.min(slack_acc_cap);
        let mut acc_cap = super::distinct::select_direct_acc_cap(
            cap,
            occupied_pairs,
            slack_acc_cap,
            self.direct_obs.0,
            self.direct_obs.1,
        );
        if acc_cap < 2 {
            return Ok(false);
        }
        let groups_before = self.header.groups;
        self.region
            .ensure_result_room(self.header.total_bytes, occupied_pairs * acc_rw);
        loop {
            let acc_words_need = acc_cap * acc_rw;
            let total_need = pair_words_used + acc_words_need;
            let dirty_end = total_need.min(self.table_dirty_words);
            self.table_dirty_words = self.table_dirty_words.max(total_need);
            let slices = self.region.split_active_round1(total_need);
            let (src_table, rest) = slices.table.split_at_mut(pair_words_used);
            let acc_table = &mut rest[..acc_words_need];
            if dirty_end > pair_words_used {
                acc_table[..dirty_end - pair_words_used].fill(0);
            }
            if fold_pairs_direct_to_acc(
                &plan.fold,
                distinct,
                src_table,
                cap,
                acc_table,
                state.used_bits(plan.pbits),
                &self.cancel,
            )? {
                self.header.records += u64::try_from(cap).unwrap_or(0);
                let mut sink = ResultSink {
                    header: &mut self.header,
                    last_failure: &mut self.last_failure,
                    cancel_ops: &mut self.cancel_ops,
                    result: slices.result,
                };
                reduce_src_into_result(
                    plan,
                    acc_desc,
                    &self.cancel,
                    &self.key_tie_cmp,
                    &mut sink,
                    acc_table,
                )?;
                let obs_g =
                    usize::try_from(self.header.groups.saturating_sub(groups_before)).unwrap_or(0);
                super::distinct::accumulate_direct_obs(
                    &mut self.direct_obs.0,
                    &mut self.direct_obs.1,
                    obs_g,
                    occupied_pairs,
                );
                return Ok(true);
            }
            if acc_cap >= max_acc_cap {
                return Ok(false);
            }
            acc_cap = max_acc_cap;
        }
    }

    /// Reduces a folded table (`table[..cap * rw]`) holding `live` occupied
    /// slots into `slices.result`, from the leaf's count Top-K candidate list
    /// in the words after the table when `cands` is `Some`, else by scanning
    /// every slot.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or run-directory/result
    /// capacity exhaustion.
    fn reduce_final_table(
        &mut self,
        plan: &OwnerPlan,
        cap: usize,
        live: usize,
        desc: &RecordDesc,
        cands: Option<LeafCandidates>,
    ) -> DataFusionResult<()> {
        let len = cap * desc.words();
        let ids = cands.map_or(0, |c| c.ids);
        let emit_words = live * desc.words();
        self.region
            .ensure_result_room(self.header.total_bytes, emit_words);
        let slices = self.region.split_active_round1(len + ids);
        let table = &mut slices.table[..len + ids];
        let mut sink = ResultSink {
            header: &mut self.header,
            last_failure: &mut self.last_failure,
            cancel_ops: &mut self.cancel_ops,
            result: slices.result,
        };
        let (cancel, key_cmp) = (&self.cancel, &self.key_tie_cmp);
        match cands {
            Some(c) => reduce_count_candidates(plan, desc, cancel, key_cmp, &mut sink, table, c),
            None => reduce_src_into_result(plan, desc, cancel, key_cmp, &mut sink, table),
        }
    }

    /// Completes Round 1 (appending dense accumulators into Round-2 `T1` with
    /// flush/resume, inserting the empty global distinct row when needed, and
    /// draining Round-2 `T1` into `round2_spill` if any flush occurred) and
    /// folds every Round-2 partition through `fold_round2_sub`, or reduces
    /// directly into `slices.result` when groups are colocated.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, float overflow, spill failure,
    /// or Round-2 exhaustion.
    fn finish_two_round(&mut self, plan: &OwnerPlan) -> DataFusionResult<()> {
        let acc_desc = &plan.fold.accumulator;
        let acc_words = acc_desc.words();

        if self.colocation.is_colocated()
            && let Some(dense_meta) = self.dense.take()
        {
            let dense_words = self.region.layout().dense_back_bytes() / 8;
            self.region
                .ensure_result_room(self.header.total_bytes, dense_words);
            let slices = self.region.split_active_round1(0);
            let n = DenseAreaMeta::groups(slices.dense) as usize;
            if !slices.marker.is_empty() {
                slices.marker[0] = 0;
            }
            if n > 0 {
                let start = dense_meta.idx_words;
                let end = start + n * acc_words;
                let src = &slices.dense[start..end];
                reduce_src_into_result(
                    plan,
                    acc_desc,
                    &self.cancel,
                    &self.key_tie_cmp,
                    &mut ResultSink {
                        header: &mut self.header,
                        last_failure: &mut self.last_failure,
                        cancel_ops: &mut self.cancel_ops,
                        result: slices.result,
                    },
                    src,
                )?;
            }
            if self.round2_t1.is_none() {
                return Ok(());
            }
        } else if let Some(dense_meta) = self.dense.take() {
            self.finish_dense_round2(dense_meta, acc_desc, acc_words)?;
        }

        if self.colocation.is_colocated() && self.round2_t1.is_none() {
            return Ok(());
        }

        if acc_desc.key_words == 0 && self.header.records == 0 {
            self.push_empty_global_distinct(acc_desc, acc_words)?;
        }

        if self.round2_flushed {
            self.drain_round2_to_spill(acc_desc)?;
        }

        let r2_state = self
            .round2_t1
            .ok_or_else(|| DataFusionError::Plan("missing round2 T1 state".to_owned()))?;
        let r2_parts = r2_state.geo.parts;
        let r2_pbits = r2_state.geo.pbits;
        for part in 0..r2_parts {
            self.poll_sub_cancel()?;
            let part_u32 = u32::try_from(part).unwrap_or(0);
            let (est, definitely_empty) = if self.round2_flushed {
                let spill = self.round2_spill.as_deref().ok_or_else(|| {
                    DataFusionError::Plan("missing round2 spill store".to_owned())
                })?;
                (spill.estimated_records(part_u32), false)
            } else {
                let slices = self.region.split();
                let mut poll = CancelPoll::with_flag(&self.cancel, self.cancel_ops);
                let exact = T1View::from_state(slices.round2, acc_desc, &r2_state)?
                    .partition_record_count(part_u32, &mut poll)?;
                self.cancel_ops = poll.ops();
                (exact, exact == 0)
            };
            if definitely_empty {
                continue;
            }
            let root_g = table_groups(est, r2_pbits, acc_desc.bytes());
            let state = SubState::root(part_u32, est, root_g);
            self.fold_round2_sub(state, r2_pbits, plan, acc_desc)?;
        }
        Ok(())
    }

    /// Inserts the empty global `COUNT(DISTINCT)` accumulator when zero groups
    /// were observed, flushing and retrying once if `round2_t1`'s pool fills.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on spill failure, cancellation, or
    /// unrecoverable pool exhaustion.
    fn push_empty_global_distinct(
        &mut self,
        acc_desc: &RecordDesc,
        acc_words: usize,
    ) -> DataFusionResult<()> {
        let mut r2_state = self
            .round2_t1
            .take()
            .ok_or_else(|| DataFusionError::Plan("missing round2 T1 state".to_owned()))?;
        let mut flushed = false;
        loop {
            let outcome = {
                let slices = self.region.split();
                let empty_acc = &mut slices.table[..acc_words];
                empty_acc.fill(0);
                empty_acc[acc_desc.sentinel()] = 1;
                set_record_valid(acc_desc, empty_acc, 0);
                let mut r2_t1 = match T1::resume(slices.round2, acc_desc, r2_state) {
                    Ok(t) => t,
                    Err(e) => {
                        self.round2_t1 = Some(r2_state);
                        return Err(e);
                    }
                };
                let push_res = r2_t1.try_push_no_flush(empty_acc, self.cancel.token());
                r2_state = r2_t1.suspend();
                push_res
            };
            match outcome {
                Ok(T1PushOutcome::Ok) => break,
                Ok(T1PushOutcome::PoolFull) => {
                    if flushed {
                        self.round2_t1 = Some(r2_state);
                        return Err(DataFusionError::ResourcesExhausted(
                            "round2 T1 pool exhausted on empty global distinct".to_owned(),
                        ));
                    }
                    r2_state = self.flush_round2_pool(acc_desc, r2_state)?;
                    flushed = true;
                }
                Err(e) => {
                    self.round2_t1 = Some(r2_state);
                    return Err(e);
                }
            }
        }
        self.round2_t1 = Some(r2_state);
        Ok(())
    }

    /// Drains all remaining live slots and buffered blocks from `round2_t1` into
    /// `round2_spill` once at least one Round-2 flush occurred.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on missing spill store, cancellation, or
    /// flush failure.
    fn drain_round2_to_spill(&mut self, acc_desc: &RecordDesc) -> DataFusionResult<()> {
        let r2_state = self
            .round2_t1
            .take()
            .ok_or_else(|| DataFusionError::Plan("missing round2 T1 state".to_owned()))?;
        let Some(spill) = self.round2_spill.as_deref_mut() else {
            self.round2_t1 = Some(r2_state);
            return Err(DataFusionError::ResourcesExhausted(
                "round2 drain requires caller-owned spill store".to_owned(),
            ));
        };
        let slices = self.region.split();
        let mut r2_t1 = match T1::resume(slices.round2, acc_desc, r2_state) {
            Ok(t) => t,
            Err(e) => {
                self.round2_t1 = Some(r2_state);
                return Err(e);
            }
        };
        let drain_res = r2_t1.flush_and_drain_with_cancel(spill, self.cancel.token());
        let next_state = r2_t1.suspend();
        self.round2_flushes = next_state.flushes;
        self.round2_t1 = Some(next_state);
        drain_res
    }

    /// Appends every observed dense accumulator from `slices.dense` into
    /// `round2_t1`'s group-hash partition buffers, retaining the pending dense
    /// index in `self.header.resume` (and dense header `appended`), flushing
    /// accumulated blocks to `round2_spill`, and retrying once on `PoolFull`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, spill failure, or
    /// unrecoverable pool exhaustion.
    fn finish_dense_round2(
        &mut self,
        dense_meta: DenseAreaMeta,
        acc_desc: &RecordDesc,
        acc_words: usize,
    ) -> DataFusionResult<()> {
        let n = DenseAreaMeta::groups(self.region.split().dense) as usize;
        if n > 0 {
            let mut r2_state = self
                .round2_t1
                .take()
                .ok_or_else(|| DataFusionError::Plan("missing round2 T1 state".to_owned()))?;
            let mut i = DenseAreaMeta::appended(self.region.split().dense) as usize;
            let mut flushed_for_idx = false;

            while i < n {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL)
                    && let Err(e) = self.cancel.check_hot(i)
                {
                    self.round2_t1 = Some(r2_state);
                    return Err(e);
                }
                let outcome = {
                    let slices = self.region.split();
                    let off = dense_meta.idx_words + i * acc_words;
                    let acc = &slices.dense[off..off + acc_words];
                    let mut r2_t1 = match T1::resume(slices.round2, acc_desc, r2_state) {
                        Ok(t) => t,
                        Err(e) => {
                            self.round2_t1 = Some(r2_state);
                            return Err(e);
                        }
                    };
                    let push_res = r2_t1.try_append_record_no_flush(acc);
                    r2_state = r2_t1.suspend();
                    push_res
                };
                match outcome {
                    Ok(T1PushOutcome::Ok) => {
                        i += 1;
                        flushed_for_idx = false;
                    }
                    Ok(T1PushOutcome::PoolFull) => {
                        if flushed_for_idx {
                            self.round2_t1 = Some(r2_state);
                            return Err(DataFusionError::ResourcesExhausted(
                                "round2 T1 pool exhausted during dense append even after flush"
                                    .to_owned(),
                            ));
                        }
                        let i_u32 = u32::try_from(i).unwrap_or(u32::MAX);
                        DenseAreaMeta::set_appended(self.region.split().dense, i_u32);
                        self.header.resume = i_u32;
                        r2_state = self.flush_round2_pool(acc_desc, r2_state)?;
                        flushed_for_idx = true;
                    }
                    Err(e) => {
                        self.round2_t1 = Some(r2_state);
                        return Err(e);
                    }
                }
            }
            let n_u32 = u32::try_from(n).unwrap_or(u32::MAX);
            let slices = self.region.split();
            DenseAreaMeta::set_appended(slices.dense, n_u32);
            if !slices.marker.is_empty() {
                slices.marker[0] = 0;
            }
            self.header.resume = 0;
            self.header.write_to(slices.result);
            self.round2_t1 = Some(r2_state);
        } else {
            let slices = self.region.split();
            if !slices.marker.is_empty() {
                slices.marker[0] = 0;
            }
        }
        Ok(())
    }

    /// Recursive Round-2 partition reduction reading from `round2_spill` (when
    /// flushed) or directly from [`T1View`] over `slices.round2`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, float overflow, or 63-bit
    /// route exhaustion.
    fn fold_round2_sub(
        &mut self,
        state: SubState,
        r2_pbits: u8,
        plan: &OwnerPlan,
        acc_desc: &RecordDesc,
    ) -> DataFusionResult<()> {
        self.poll_sub_cancel()?;
        let rw = acc_desc.words();
        let rec_bytes = acc_desc.bytes();
        let table_bytes = self.region.layout().table_bytes();
        let fit = floor_pow2(table_bytes.saturating_sub(TABLE_HDR_BYTES) / rec_bytes.max(1));
        let cap = table_cap_for(state.groups, fit)
            .inspect_err(|_| self.last_failure = Some(OwnerFailureKind::TableSaturated))?;
        let full_at = fill_threshold(cap);
        let used_bits = state.used_bits(r2_pbits);
        let need_words = cap * rw;
        let dirty_prefix = need_words.min(self.table_dirty_words);
        self.table_dirty_words = self.table_dirty_words.max(need_words);
        self.region.clear_dirty_table(acc_desc, dirty_prefix);
        let track_work = self.work.is_some();
        let mut input_words = 0_usize;
        let (visit_res, filled, observed_n, live, probe_ops) = {
            let slices = self.region.split();
            let table = &mut slices.table[..need_words];

            let mut probe = TableProbe {
                table,
                desc: acc_desc,
                cancel: &self.cancel,
                cap,
                full_at,
                used_bits,
                pbits: r2_pbits,
                depth: state.depth,
                sub: state.sub,
                pure_dedup: false,
                table_len: 0,
                observed_n: 0,
                filled: false,
                processed: 0,
                ops: 0,
                cand: CountCandidates::none(),
            };
            let visit_res = if self.round2_flushed {
                let spill = self.round2_spill.as_deref().ok_or_else(|| {
                    DataFusionError::Plan("missing round2 spill store".to_owned())
                })?;
                self.cancel.check_boundary()?;
                spill.visit_partition(state.partition, &mut |block| {
                    if track_work {
                        input_words = input_words.saturating_add(block.len());
                    }
                    probe.visit_block(block)
                })
            } else {
                let r2_state = self
                    .round2_t1
                    .ok_or_else(|| DataFusionError::Plan("missing round2 T1 state".to_owned()))?;
                let view = T1View::from_state(slices.round2, acc_desc, &r2_state)?;
                let mut poll = CancelPoll::with_flag(&self.cancel, self.cancel_ops);
                let res = view.visit_partition(state.partition, &mut poll, &mut |block| {
                    if track_work {
                        input_words = input_words.saturating_add(block.len());
                    }
                    probe.visit_block(block)
                });
                self.cancel_ops = poll.ops();
                res
            };
            (
                visit_res,
                probe.filled,
                probe.observed_n,
                probe.table_len,
                probe.ops,
            )
        };
        if let Some(w) = self.work.as_mut() {
            w.record_visit(
                state,
                cap,
                fit,
                input_words,
                probe_ops,
                filled && visit_res.is_ok(),
            );
        }
        visit_res?;

        if filled {
            if state.should_reread() {
                return self.fold_round2_sub(state.into_reread(), r2_pbits, plan, acc_desc);
            }
            if state.next_used_bits(r2_pbits) > MAX_ROUTE_BITS {
                self.last_failure = Some(OwnerFailureKind::TableSaturated);
                return Err(DataFusionError::ResourcesExhausted(
                    "round2 fold exhausted 63-bit route depth".to_owned(),
                ));
            }
            for s in 0..8_u64 {
                self.fold_round2_sub(state.child(s, observed_n), r2_pbits, plan, acc_desc)?;
            }
            return Ok(());
        }
        self.reduce_final_table(plan, cap, live, acc_desc, None)
    }
}

/// Outcome of probing a single dense-identity pair `[ri + 1, arg]` into
/// [`DenseIdentProbe`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum DenseProbeStep {
    /// Pair was inserted into the identity table or folded into an existing slot.
    InsertedOrFolded,
    /// Identity table reached its fill threshold and requires reread/split.
    TableFull,
    /// Group key fell outside `[lo, lo + span)`, requiring full ordinary replay.
    InvalidDomain,
}

/// Identity-mode Round-1 probe deduplicating 2-word `[ri + 1, arg]` identities
/// in `slices.table` and forwarding unsuppressed pairs to [`DenseAreaMeta`].
struct DenseIdentProbe<'a> {
    table: &'a mut [u64],
    dense: &'a mut [u64],
    dense_meta: &'a DenseAreaMeta,
    fold: &'a super::FoldDesc,
    cancel: &'a CancelFlag,
    cap: usize,
    full_at: usize,
    used_bits: u32,
    table_len: usize,
    observed_n: usize,
    ops: usize,
    records: &'a mut u64,
}

impl DenseIdentProbe<'_> {
    /// Probes one identity-eligible pair record into `self.table` and updates
    /// the dense accumulator area when `unsuppressed` is true.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, out-of-bounds tag, or
    /// float overflow.
    fn probe_record(
        &mut self,
        rec: &[u64],
        full_hash: crate::storage::dictionary::key::KeyHash,
        unsuppressed: bool,
    ) -> DataFusionResult<DenseProbeStep> {
        let Some(ri) = self.dense_meta.resolve_slot_index(rec) else {
            DenseAreaMeta::set_bad(self.dense);
            return Ok(DenseProbeStep::InvalidDomain);
        };
        let flagged = match (
            self.dense_meta.flags_word,
            self.dense_meta.null_argument_bit,
        ) {
            (Some(fw), Some(bit)) => ((rec[fw] >> bit) & 1) != 0,
            _ => false,
        };
        if flagged {
            self.observed_n += 1;
            if unsuppressed {
                *self.records += 1;
                if self
                    .dense_meta
                    .note_pair(self.dense, rec, self.fold, false)?
                    == DenseOutcome::InvalidDomain
                {
                    return Ok(DenseProbeStep::InvalidDomain);
                }
            }
            return Ok(DenseProbeStep::InsertedOrFolded);
        }
        let id = (ri as u64) + 1;
        let cap_bits = self.cap.trailing_zeros();
        let mask = self.cap - 1;
        let mut slot = full_hash.home(cap_bits, self.used_bits);
        for step in 0..self.cap {
            if step > 0 && step.is_multiple_of(CANCEL_POLL_INTERVAL) {
                self.cancel.check_hot(step)?;
            }
            self.ops = self.ops.saturating_add(1);
            let off = slot * 2;
            if self.table[off] == 0 {
                if self.table_len >= self.full_at {
                    return Ok(DenseProbeStep::TableFull);
                }
                self.table[off] = id;
                self.table[off + 1] = rec[1];
                self.table_len += 1;
                self.observed_n += 1;
                if unsuppressed {
                    *self.records += 1;
                    if self
                        .dense_meta
                        .note_pair(self.dense, rec, self.fold, true)?
                        == DenseOutcome::InvalidDomain
                    {
                        return Ok(DenseProbeStep::InvalidDomain);
                    }
                }
                return Ok(DenseProbeStep::InsertedOrFolded);
            }
            if self.table[off] == id && self.table[off + 1] == rec[1] {
                self.observed_n += 1;
                if unsuppressed
                    && self
                        .dense_meta
                        .note_pair(self.dense, rec, self.fold, false)?
                        == DenseOutcome::InvalidDomain
                {
                    return Ok(DenseProbeStep::InvalidDomain);
                }
                return Ok(DenseProbeStep::InsertedOrFolded);
            }
            slot = (slot + 1) & mask;
        }
        Ok(DenseProbeStep::InsertedOrFolded)
    }
}

/// Maximum doubling growth retries during bounded one-round owner recovery.
const MAX_RECOVERY_GROWTH_RETRIES: usize = 6;

/// Returns remaining headroom in `pool` (`usize::MAX` for infinite/unknown pools).
#[inline]
fn pool_available_bytes(pool: &Arc<dyn MemoryPool>) -> usize {
    match pool.memory_limit() {
        MemoryLimit::Finite(limit) => limit.saturating_sub(pool.reserved()),
        MemoryLimit::Infinite | MemoryLimit::Unknown => usize::MAX,
    }
}

/// Computes `(held_bytes, max_part_bytes, total_records)` across `parts`.
fn measure_partition_bytes(
    plan: &OwnerPlan,
    input: &dyn PartitionInput,
    parts: &[u32],
) -> (usize, usize, usize) {
    let rec_bytes = plan.fold.record.bytes().max(1);
    let mut total_recs = 0_usize;
    let mut max_recs = 0_usize;
    for &p in parts {
        let est = input.estimated_records(p);
        total_recs = total_recs.saturating_add(est);
        max_recs = max_recs.max(est);
    }
    (
        total_recs.saturating_mul(rec_bytes),
        max_recs.saturating_mul(rec_bytes),
        total_recs,
    )
}

/// Opens an [`OwnerRegion`] at `*region_bytes`, backing off down to `floor_bytes`
/// on `ResourcesExhausted` so tight/unknown pools admit the largest fitting region.
/// Storage is borrowed from the depot governing `pool`, and `*region_bytes`
/// reports the size actually opened.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if admission still fails at
/// `floor_bytes` or after 16 back-offs, and any other open error unchanged.
fn open_recovery_region(
    label: &'static str,
    plan: &OwnerPlan,
    region_bytes: &mut usize,
    floor_bytes: usize,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<OwnerRegion> {
    use crate::resources::memory::{RegionDepot, TrackedReservation};

    let depot = RegionDepot::governing(pool);
    let mut attempts = 0_usize;
    loop {
        let res = TrackedReservation::new(label, pool);
        match OwnerRegion::try_open_governed(res, *region_bytes, plan, Some(Arc::clone(&depot))) {
            Ok(region) => return Ok(region),
            Err(DataFusionError::ResourcesExhausted(msg))
                if attempts < 16 && *region_bytes > floor_bytes =>
            {
                let shrunk = ((*region_bytes * 3) / 4).max(floor_bytes);
                if shrunk >= *region_bytes {
                    return Err(DataFusionError::ResourcesExhausted(msg));
                }
                *region_bytes = shrunk;
                attempts += 1;
            }
            Err(other) => return Err(other),
        }
    }
}

/// Returns `true` when growing `prev_layout` to `next_bytes` expands the resource
/// constrained by `failure`.
pub(crate) fn recovery_growth_helps(
    plan: &OwnerPlan,
    prev_layout: RegionLayout,
    next_bytes: usize,
    failure: Option<OwnerFailureKind>,
) -> bool {
    let Ok(next_layout) = RegionLayout::try_new(next_bytes, plan) else {
        return false;
    };
    match failure {
        Some(OwnerFailureKind::ResultExhausted) => {
            next_layout.result_bytes() > prev_layout.result_bytes()
        }
        Some(OwnerFailureKind::TableSaturated | OwnerFailureKind::DirectoryExhausted) => {
            next_layout.table_bytes() > prev_layout.table_bytes()
                || (plan.is_two_round()
                    && next_layout.round2_hot_bytes() > prev_layout.round2_hot_bytes())
        }
        Some(OwnerFailureKind::ReservationRefused) | None => false,
    }
}

/// Derives a proportional sub-batch [`OwnerPlan`] when splitting `parts` into smaller
/// independent partition batches.
fn split_batch_plan(plan: &OwnerPlan, sub_recs: usize, total_recs: usize) -> OwnerPlan {
    let mut sub = plan.clone();
    if plan.groups > 64 {
        sub.groups = plan
            .groups
            .saturating_mul(sub_recs)
            .checked_div(total_recs)
            .map_or((plan.groups / 2).max(64), |g| g.max(64));
    }
    sub
}

/// Returns the contiguous slice of completed result records (`N * rw` words)
/// carried in `words` for `form`, along with the count of groups pruned by
/// [`ResultForm::CountTopK`] inside [`OwnerFold`].
#[must_use]
pub(crate) fn owned_result_records(words: &[u64], form: ResultForm, rw: usize) -> (&[u64], usize) {
    if words.len() < OWNER_HDR_BYTES / 8 {
        return (&[], 0);
    }
    match form {
        ResultForm::CountTopK { .. } => {
            let (kept_len, _) = unpack_u32_pair(words[0]);
            let kept = kept_len as usize;
            let total_groups = usize::try_from(words[4]).unwrap_or(0);
            let dropped = total_groups.saturating_sub(kept);
            if kept == 0 {
                return (&[], dropped);
            }
            let start = OWNER_HDR_BYTES / 8;
            let end = start.saturating_add(kept.saturating_mul(rw));
            (words.get(start..end).unwrap_or(&[]), dropped)
        }
        ResultForm::Runs => {
            let total_bytes = usize::try_from(words[3]).unwrap_or(0);
            if total_bytes == 0 {
                return (&[], 0);
            }
            let start = RUN_OFF / 8;
            let end = (RUN_OFF + total_bytes) / 8;
            (words.get(start..end).unwrap_or(&[]), 0)
        }
        #[cfg(test)]
        ResultForm::KeyTopK { .. } => (&[], 0),
    }
}

/// Bundled invariant context for recursive batch recovery across split partitions.
struct RecoveryCtx<'a, I> {
    label: &'static str,
    input: &'a I,
    pool: &'a Arc<dyn MemoryPool>,
    cancel: CancelFlag,
    reusable_region: std::cell::RefCell<Option<OwnerRegion>>,
    #[cfg(test)]
    sub_counts: Option<(
        &'a std::sync::atomic::AtomicU64,
        &'a std::sync::atomic::AtomicU64,
    )>,
}

/// Output callback mode for [`fold_batch_with_recovery`].
enum RecoveryOutput<'a> {
    Owned(&'a mut dyn FnMut(OwnedOutput) -> DataFusionResult<()>),
    Borrowed(&'a mut dyn FnMut(&[u64]) -> DataFusionResult<()>),
}

impl RecoveryOutput<'_> {
    /// Reborrows the callback so recursive sibling splits share one sink.
    fn reborrow(&mut self) -> RecoveryOutput<'_> {
        match self {
            Self::Owned(cb) => RecoveryOutput::Owned(&mut **cb),
            Self::Borrowed(cb) => RecoveryOutput::Borrowed(&mut **cb),
        }
    }
}

/// Folds `parts` in bounded one-round [`OwnerFold`] batches, retrying region growth
/// only when it expands the constrained resource, and splitting oversized
/// multi-partition assignments into independent batches consumed via `on_output`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, invalid plan descriptors, float
/// overflow, or typed [`DataFusionError::ResourcesExhausted`] with zero retained
/// reservations when no productive recovery exists.
pub(crate) fn fold_one_round_with_recovery(
    label: &'static str,
    plan: &OwnerPlan,
    input: &impl PartitionInput,
    parts: &[u32],
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
    mut on_output: impl FnMut(OwnedOutput) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let ctx = RecoveryCtx {
        label,
        input,
        pool,
        cancel: CancelFlag::new(cancel.clone()),
        reusable_region: std::cell::RefCell::new(None),
        #[cfg(test)]
        sub_counts: None,
    };
    fold_batch_with_recovery(
        &ctx,
        plan,
        parts,
        false,
        RecoveryOutput::Owned(&mut on_output),
    )
}

/// Folds `parts` in bounded one-round [`OwnerFold`] batches while reusing
/// `reusable` across sequential calls, passing borrowed result words to
/// `on_words` without zeroing or reallocating previously initialized output
/// storage.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, invalid plan descriptors, float
/// overflow, or typed [`DataFusionError::ResourcesExhausted`] when no
/// productive recovery exists.
pub(crate) fn fold_one_round_with_recovery_reusing(
    label: &'static str,
    plan: &OwnerPlan,
    input: &impl PartitionInput,
    parts: &[u32],
    budget: (&Arc<dyn MemoryPool>, &CancellationToken),
    reusable: &mut Option<OwnerRegion>,
    mut on_words: impl FnMut(&[u64]) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let ctx = RecoveryCtx {
        label,
        input,
        pool: budget.0,
        cancel: CancelFlag::new(budget.1.clone()),
        reusable_region: std::cell::RefCell::new(reusable.take()),
        #[cfg(test)]
        sub_counts: None,
    };
    let res = fold_batch_with_recovery(
        &ctx,
        plan,
        parts,
        true,
        RecoveryOutput::Borrowed(&mut on_words),
    );
    *reusable = ctx.reusable_region.into_inner();
    res
}

/// Test-only variant of [`fold_one_round_with_recovery`] recording `(reread_or_sub,
/// sub_depth_gt_0)` observations into `sub_counts`.
///
/// # Errors
///
/// Propagates all errors from [`fold_one_round_with_recovery`].
#[cfg(test)]
pub(crate) fn fold_one_round_with_recovery_observed(
    label: &'static str,
    plan: &OwnerPlan,
    input: &impl PartitionInput,
    parts: &[u32],
    budget: (&Arc<dyn MemoryPool>, &CancellationToken),
    sub_counts: &(std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64),
    mut on_output: impl FnMut(OwnedOutput) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let ctx = RecoveryCtx {
        label,
        input,
        pool: budget.0,
        cancel: CancelFlag::new(budget.1.clone()),
        reusable_region: std::cell::RefCell::new(None),
        sub_counts: Some((&sub_counts.0, &sub_counts.1)),
    };
    fold_batch_with_recovery(
        &ctx,
        plan,
        parts,
        false,
        RecoveryOutput::Owned(&mut on_output),
    )
}

/// Opens or reuses a recovery [`OwnerRegion`] at `*region_bytes` with backoff down
/// to `floor_bytes`.
fn acquire_recovery_region<I>(
    ctx: &RecoveryCtx<'_, I>,
    plan: &OwnerPlan,
    region_bytes: &mut usize,
    floor_bytes: usize,
    max_share: usize,
) -> DataFusionResult<(OwnerRegion, bool)> {
    if let Some(prev) = ctx.reusable_region.borrow_mut().take() {
        let reopen_bytes =
            if *region_bytes > prev.reserved_bytes() && !matches!(plan.result, ResultForm::Runs) {
                (*region_bytes).max(prev.reserved_bytes().saturating_mul(2).min(max_share))
            } else {
                *region_bytes
            };
        if let Ok(reused) = prev.try_reopen_reusing(reopen_bytes, plan) {
            *region_bytes = reopen_bytes;
            return Ok((reused, true));
        }
    }
    let region = open_recovery_region(ctx.label, plan, region_bytes, floor_bytes, ctx.pool)?;
    Ok((region, false))
}

/// Outcome of a single bounded recovery fold attempt.
struct RecoveryAttempt<'a> {
    fold: OwnerFold<'a>,
    err: Option<(DataFusionError, Option<OwnerFailureKind>)>,
}

/// Runs one open/fold attempt over `parts`, returning the fold state and any partition error.
fn run_recovery_fold_attempt<'a, I: PartitionInput>(
    ctx: &RecoveryCtx<'a, I>,
    plan: &OwnerPlan,
    parts: &[u32],
    region: OwnerRegion,
    reused: bool,
) -> DataFusionResult<RecoveryAttempt<'a>> {
    let (owned, cancel) = (plan.clone(), ctx.cancel.clone());
    let mut fold = OwnerFold::try_open_with(owned, region, &[], None, reused, false, cancel)?;
    #[cfg(test)]
    let sub_arcs = ctx.sub_counts.map(|(fail_c, sub_c)| {
        let (f_arc, s_arc) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let (f_cb, s_cb) = (Arc::clone(&f_arc), Arc::clone(&s_arc));
        fold.set_sub_observer(move |_, _, depth, reread| {
            if depth > 0 {
                s_cb.fetch_add(1, Ordering::Relaxed);
            }
            if depth > 0 || reread > 0 {
                f_cb.fetch_add(1, Ordering::Relaxed);
            }
        });
        (fail_c, sub_c, f_arc, s_arc)
    });
    let mut fold_err: Option<(DataFusionError, Option<OwnerFailureKind>)> = None;
    for &p in parts {
        if let Err(e) = fold.fold_partition(p, ctx.input) {
            fold_err = Some((e, fold.exec.last_failure));
            break;
        }
    }
    #[cfg(test)]
    if let Some((fail_c, sub_c, f_arc, s_arc)) = sub_arcs {
        fail_c.fetch_add(
            f_arc.load(Ordering::Relaxed) + u64::from(fold_err.is_some()),
            Ordering::Relaxed,
        );
        sub_c.fetch_add(s_arc.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    Ok(RecoveryAttempt {
        fold,
        err: fold_err,
    })
}

/// Finalizes a successful recovery fold attempt into `output`, recycling the
/// backing [`OwnerRegion`] when appropriate.
///
/// # Errors
///
/// Propagates cancellation, Round-2 completion, sorting, or callback errors.
fn finish_recovery_output<I>(
    ctx: &RecoveryCtx<'_, I>,
    mut fold: OwnerFold<'_>,
    recycle_for_siblings: bool,
    output: RecoveryOutput<'_>,
) -> DataFusionResult<()> {
    match output {
        RecoveryOutput::Owned(on_output) => {
            if recycle_for_siblings {
                let (out, recycled) = fold.finish_recycling(ctx.label, ctx.pool)?;
                if let Some(reg) = recycled {
                    *ctx.reusable_region.borrow_mut() = Some(reg);
                }
                return on_output(out);
            }
            let out = fold.finish()?;
            on_output(out)
        }
        RecoveryOutput::Borrowed(on_words) => {
            let res = fold
                .exec
                .cancel
                .check_boundary()
                .and_then(|()| {
                    if fold.plan.is_two_round() {
                        fold.exec.finish_two_round(&fold.plan)?;
                    }
                    fold.finalize_used_words()
                })
                .and_then(|used_words| on_words(fold.exec.region.active_words(used_words)));
            fold.exec.emit_work(res.is_ok());
            if res.is_ok() {
                *ctx.reusable_region.borrow_mut() = Some(fold.exec.region);
            }
            res
        }
    }
}

/// Recursive implementation of [`fold_one_round_with_recovery`] over `parts`.
fn fold_batch_with_recovery<I: PartitionInput>(
    ctx: &RecoveryCtx<'_, I>,
    plan: &OwnerPlan,
    parts: &[u32],
    recycle_for_siblings: bool,
    output: RecoveryOutput<'_>,
) -> DataFusionResult<()> {
    ctx.cancel.check_boundary()?;
    if parts.is_empty() {
        return Ok(());
    }
    let (held_bytes, max_part_bytes, total_recs) = measure_partition_bytes(plan, ctx.input, parts);
    let target_bytes = plan.execution_bytes(held_bytes, max_part_bytes)?;
    let min_bytes = plan.min_bytes()?;
    let reusable_bytes = ctx
        .reusable_region
        .borrow()
        .as_ref()
        .map_or(0, OwnerRegion::reserved_bytes);
    let avail = pool_available_bytes(ctx.pool).saturating_add(reusable_bytes);
    if avail < min_bytes {
        drop(ctx.reusable_region.borrow_mut().take());
        if parts.len() > 1 {
            return split_and_fold_batches(ctx, plan, parts, total_recs, output);
        }
        return Err(DataFusionError::ResourcesExhausted(format!(
            "insufficient memory pool headroom ({avail} B) for owner region min ({min_bytes} B)"
        )));
    }

    let share = (avail / plan.owners.max(1)).max(min_bytes);
    let mut region_bytes = target_bytes.min(share).max(min_bytes);
    let mut floor_bytes = min_bytes;
    let mut attempt = 0_usize;

    loop {
        ctx.cancel.check_boundary()?;
        let (region, reused) =
            match acquire_recovery_region(ctx, plan, &mut region_bytes, floor_bytes, share) {
                Ok(pair) => pair,
                Err(DataFusionError::ResourcesExhausted(msg)) => {
                    if parts.len() > 1 {
                        return split_and_fold_batches(ctx, plan, parts, total_recs, output);
                    }
                    return Err(DataFusionError::ResourcesExhausted(msg));
                }
                Err(other) => return Err(other),
            };

        let RecoveryAttempt {
            fold,
            err: fold_err,
        } = run_recovery_fold_attempt(ctx, plan, parts, region, reused)?;
        let prev_layout = *fold.exec.region.layout();
        match fold_err {
            None => return finish_recovery_output(ctx, fold, recycle_for_siblings, output),
            Some((DataFusionError::ResourcesExhausted(msg), failure_kind)) => {
                let prev_region = fold.exec.region;
                let avail_now =
                    pool_available_bytes(ctx.pool).saturating_add(prev_region.reserved_bytes());
                let step_grow = region_bytes
                    .saturating_mul(2)
                    .max(region_bytes.saturating_add(4096));
                let next_bytes = step_grow.min(avail_now);
                let can_grow = attempt < MAX_RECOVERY_GROWTH_RETRIES
                    && next_bytes > region_bytes
                    && recovery_growth_helps(plan, prev_layout, next_bytes, failure_kind);

                let prefer_split =
                    matches!(failure_kind, Some(OwnerFailureKind::DirectoryExhausted))
                        && parts.len() > 1;
                if !prefer_split && can_grow {
                    *ctx.reusable_region.borrow_mut() = Some(prev_region);
                    floor_bytes = region_bytes.saturating_add(4096).min(next_bytes);
                    region_bytes = next_bytes;
                    attempt += 1;
                    continue;
                }
                drop(prev_region);
                if parts.len() > 1
                    && !matches!(failure_kind, Some(OwnerFailureKind::TableSaturated))
                {
                    return split_and_fold_batches(ctx, plan, parts, total_recs, output);
                }
                return Err(DataFusionError::ResourcesExhausted(msg));
            }
            Some((other, _)) => {
                drop(fold);
                return Err(other);
            }
        }
    }
}

/// Splits `parts` into two independent halves and folds/consumes each sequentially.
fn split_and_fold_batches<I: PartitionInput>(
    ctx: &RecoveryCtx<'_, I>,
    plan: &OwnerPlan,
    parts: &[u32],
    total_recs: usize,
    mut output: RecoveryOutput<'_>,
) -> DataFusionResult<()> {
    let mid = parts.len() / 2;
    let (left, right) = parts.split_at(mid);
    let left_recs: usize = left.iter().map(|&p| ctx.input.estimated_records(p)).sum();
    let right_recs = total_recs.saturating_sub(left_recs);
    let left_plan = split_batch_plan(plan, left_recs, total_recs);
    let right_plan = split_batch_plan(plan, right_recs, total_recs);
    fold_batch_with_recovery(ctx, &left_plan, left, true, output.reborrow())?;
    fold_batch_with_recovery(ctx, &right_plan, right, false, output)
}

#[cfg(test)]
#[path = "owner_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "owner_recovery_tests.rs"]
pub(crate) mod recovery_tests;
