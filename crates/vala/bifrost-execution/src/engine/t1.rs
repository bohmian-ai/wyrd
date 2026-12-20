//! Shared safe-Rust phase-1 table (`T1`), partition block chains, home-eviction
//! probing, adaptive bypass transitions, and window run-collapse carry.

use std::ops::ControlFlow;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use tokio_util::sync::CancellationToken;

use super::distinct::{
    acc_key_eq, acc_key_hashes, fold_pair_into_distinct_accumulator,
    init_distinct_accumulator_in_place,
};
use super::topk::{CANCEL_POLL_INTERVAL, CancelPoll, check_cancel};
use super::{DistinctDesc, RecordDesc, fold_record};
use crate::storage::dictionary::key::{KeyHash, PARTITION_MAX_BITS, route_and_full};

/// Default phase-1 table size (`512 KiB`) on the reference machine or when L2
/// size is undetected.
pub(crate) const T1_DEFAULT_BYTES: usize = 512 << 10;

/// Maximum phase-1 fit table ceiling (`512 KiB`).
pub(crate) const T1_FIT_MAX_BYTES: usize = 512 << 10;

/// Minimum slots when sizing a phase-1 table with a known group estimate.
pub(crate) const T1_MIN_SLOTS: usize = 1024;

/// Phase-1 metadata header size (`160` bytes).
pub(crate) const T1_HDR_BYTES: usize = 160;

/// Side-word bytes reserved after partition/open-slot arrays (`24` bytes).
pub(crate) const T1_SIDE_BYTES: usize = 24;

/// Maximum block size (`32 KiB`) before subtracting [`BLOCK_STAGGER`].
pub(crate) const BLOCK_BYTES: usize = 32 << 10;

/// Block stagger (`64` bytes), yielding a `32,704`-byte full block.
pub(crate) const BLOCK_STAGGER: usize = 64;

/// Chain fullness threshold below which blocks halve to 8-per-chain.
pub(crate) const BLOCK_FULL_CHAIN: usize = 6;

/// Minimum halved block size (`8 KiB`) eligible for 8-per-chain sizing.
pub(crate) const BLOCK_HALVED_MIN: usize = 8 << 10;

/// Reference partition slice (`512 KiB`).
pub(crate) const PARTITION_SLICE: usize = 512 << 10;

/// Default partition exponent (`4` bits = `16` partitions) when unhinted.
pub(crate) const PARTITION_DEFAULT_BITS: u8 = 4;

/// Minimum partition exponent (`3` bits = `8` partitions).
pub(crate) const PARTITION_MIN_BITS: u8 = 3;

/// Minimum partition exponent (`6` bits = `64` partitions) at wide worker counts.
pub(crate) const PARTITION_WIDE_MIN_BITS: u8 = 6;

/// Worker width threshold (`8`) activating wide partition floors and eager
/// estimated bypass.
pub(crate) const PARTITION_WIDE_WIDTH: u16 = 8;

/// Partition exponent (`6`) pinned for arm runs.
pub(crate) const ARM_RUN_PBITS: u8 = 6;

/// Eviction threshold (`64`) confirming an estimated bypass when half full.
pub(crate) const EST_CONFIRM_EVICTIONS: u64 = 64;

/// Observed-bypass insert window multiplier (`4` turns of the table).
pub(crate) const ADAPT_TURNS: u64 = 4;

/// Unknown-estimate and narrow-width estimated bypass factor (`8`).
pub(crate) const ADAPT_FACTOR: u64 = 8;

/// Maximum record byte width eligible for observed runtime bypass.
const OBSERVE_MAX_RECORD_BYTES: usize = 256;

const NO_BLOCK: u32 = u32::MAX;
/// `opened` marker: the opened-slot list overflowed, so walks scan the table.
pub(super) const OPENED_OVER: u32 = u32::MAX;
const HEAD_EMPTY: u64 = 0;
const HEAD_SHIFT: u32 = 32;

const T1_FLAG_BYPASS: u8 = 1;
const T1_FLAG_HOLD: u8 = 2;
const T1_FLAG_EST: u8 = 4;
const T1_FLAG_RESERVED: u8 = 16;
const T1_FLAG_LAID: u8 = 128;

/// Machine cache topology facts governing phase-1 sizing and partition re-cutting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MachineFacts {
    /// Per-core L2 cache share in bytes, or `None` if undetected.
    pub(crate) l2_share_bytes: Option<usize>,
    /// Partition slice target in bytes (`512 KiB` on the reference machine).
    pub(crate) partition_slice_bytes: usize,
}

impl Default for MachineFacts {
    fn default() -> Self {
        Self::reference()
    }
}

impl MachineFacts {
    /// Reference machine (`2 MiB` L2 share, `512 KiB` partition slice).
    #[must_use]
    pub(crate) const fn reference() -> Self {
        Self {
            l2_share_bytes: Some(2 << 20),
            partition_slice_bytes: PARTITION_SLICE,
        }
    }

    /// Machine with an explicit or undetected L2 share and matching slice.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_l2(l2_share_bytes: Option<usize>) -> Self {
        let probe = Self {
            l2_share_bytes,
            partition_slice_bytes: 0,
        };
        Self {
            l2_share_bytes,
            partition_slice_bytes: t1_default_bytes(&probe),
        }
    }
}

/// Computes `floor_pow2(x.max(1))`.
#[inline]
#[must_use]
const fn floor_pow2_usize(x: usize) -> usize {
    if x <= 1 {
        1
    } else {
        1_usize << (usize::BITS - 1 - x.leading_zeros())
    }
}

/// Computes the default phase-1 table bytes `D = floor_pow2(max(L2_share, 64 KiB) / 4)`,
/// falling back to `512 KiB` when L2 is undetected.
#[inline]
#[must_use]
pub(crate) const fn t1_default_bytes(machine: &MachineFacts) -> usize {
    match machine.l2_share_bytes {
        Some(l2) => {
            let share = if l2 < (64 << 10) { 64 << 10 } else { l2 };
            floor_pow2_usize(share / 4)
        }
        None => T1_DEFAULT_BYTES,
    }
}

/// Computes the fit-adjusted open ceiling (`t1_open_bytes`) for `groups` of
/// `rec`-byte records on `machine`.
#[inline]
#[must_use]
pub(crate) fn t1_open_bytes(groups: u64, rec: usize, machine: &MachineFacts) -> usize {
    let d = t1_default_bytes(machine);
    if rec == 0 || groups == 0 || groups > (1_u64 << 40) {
        return d;
    }
    if groups == (d / rec) as u64 {
        return d;
    }
    let Some(doubled) = groups.checked_mul(2) else {
        return d;
    };
    let Some(slots) = doubled.checked_next_power_of_two() else {
        return d;
    };
    let Ok(slots_usize) = usize::try_from(slots) else {
        return d;
    };
    let Some(fit) = slots_usize.checked_mul(rec) else {
        return d;
    };
    if fit > d && fit <= d.max(T1_FIT_MAX_BYTES) {
        fit
    } else {
        d
    }
}

/// Computes the initial phase-1 table request in bytes (`t1_bytes`).
#[inline]
#[must_use]
pub(crate) fn t1_request_bytes(groups: u64, rec: usize, machine: &MachineFacts) -> usize {
    if groups == 0 {
        return t1_default_bytes(machine);
    }
    let open = t1_open_bytes(groups, rec, machine);
    let slots = groups
        .saturating_mul(ADAPT_FACTOR)
        .checked_next_power_of_two()
        .unwrap_or(u64::MAX);
    let req_u64 = slots.max(T1_MIN_SLOTS as u64).saturating_mul(rec as u64);
    usize::try_from(req_u64).map_or(open, |r| r.min(open))
}

/// Computes reference partition bits from `rows` and `record_bytes` over `slice`.
#[inline]
#[must_use]
pub(crate) fn partition_bits(rows: u64, record_bytes: u64, slice: u64) -> u8 {
    if rows == 0 {
        return PARTITION_DEFAULT_BITS;
    }
    let eff_slice = if slice == 0 { 1 } else { slice };
    let parts = rows.saturating_mul(record_bytes).div_ceil(eff_slice);
    let bits = parts
        .checked_next_power_of_two()
        .and_then(|p| u8::try_from(p.trailing_zeros()).ok())
        .unwrap_or(PARTITION_MAX_BITS);
    bits.clamp(PARTITION_MIN_BITS, PARTITION_MAX_BITS)
}

/// Re-cuts reference `bits` to `slice` bytes within `[3, 11]`.
#[inline]
#[must_use]
pub(crate) fn machine_bits(bits: u8, slice: usize) -> u8 {
    if slice == 0 || slice == PARTITION_SLICE {
        return bits;
    }
    let ref_log = PARTITION_SLICE.ilog2().cast_signed();
    let slice_log = slice.ilog2().cast_signed();
    let adjusted = i32::from(bits) + ref_log - slice_log;
    u8::try_from(adjusted.clamp(i32::from(PARTITION_MIN_BITS), i32::from(PARTITION_MAX_BITS)))
        .unwrap_or(PARTITION_MIN_BITS)
}

/// Caps `bits` so at least four blocks per partition fit beside `t1_default` in `share`.
#[inline]
#[must_use]
pub(crate) const fn granted_bits(bits: u8, share: usize, t1_default: usize) -> u8 {
    if share == 0 {
        return bits;
    }
    let room = share.saturating_sub(t1_default) as u64;
    let mut b = bits;
    while b > PARTITION_MIN_BITS && ((BLOCK_BYTES as u64) << b) > room {
        b -= 1;
    }
    b
}

/// Computes minimum partition bits up to `bits` so each partition's expected
/// `groups` fit in `share`.
#[inline]
#[must_use]
pub(crate) const fn fit_bits(bits: u8, groups: u64, rec: usize, share: usize) -> u8 {
    if groups == 0 || rec == 0 || share == 0 || bits <= PARTITION_MIN_BITS {
        return bits;
    }
    let mut k = PARTITION_MIN_BITS;
    while k < bits {
        let per = groups >> k;
        let slots = (if per == 0 { 1 } else { per }).saturating_mul(2);
        match slots.checked_next_power_of_two() {
            Some(n) if n.saturating_mul(rec as u64) <= share as u64 => break,
            _ => k += 1,
        }
    }
    k
}

/// Applies worker-width and arm-run partition floors.
#[inline]
#[must_use]
pub(crate) const fn opened_bits(bits: u8, width: u16, arm_run: bool) -> u8 {
    if arm_run {
        ARM_RUN_PBITS
    } else if width >= PARTITION_WIDE_WIDTH && bits < PARTITION_WIDE_MIN_BITS {
        PARTITION_WIDE_MIN_BITS
    } else {
        bits
    }
}

/// Selects the byte cut governing `fold_bits` for laid vs unlaid shares.
#[inline]
#[must_use]
pub(crate) const fn open_cut(reserve: usize, laid: bool, share: usize) -> usize {
    if laid {
        if share != 0 { share } else { reserve }
    } else {
        share
    }
}

/// Computes effective partition bits `fold_bits` for a [`T1Plan`].
#[inline]
#[must_use]
pub(crate) fn fold_bits(plan: &T1Plan, limit_bytes: usize, rec_bytes: usize) -> u8 {
    if let Some(pinned) = plan.pinned_partition_bits {
        return pinned.clamp(PARTITION_MIN_BITS, PARTITION_MAX_BITS);
    }
    let raw = if plan.table_request_override.is_some() {
        plan.partition_bits
            .unwrap_or(PARTITION_DEFAULT_BITS)
            .clamp(PARTITION_MIN_BITS, PARTITION_MAX_BITS)
    } else {
        match plan.partition_bits {
            Some(b) if b >= PARTITION_DEFAULT_BITS => b.min(PARTITION_MAX_BITS),
            _ => PARTITION_DEFAULT_BITS,
        }
    };
    let cut = open_cut(plan.reserve_bytes, plan.laid, plan.share_cut_bytes);
    let share = if cut != 0 { cut } else { limit_bytes };
    let b = machine_bits(raw, plan.machine.partition_slice_bytes);
    let d = plan
        .table_request_override
        .unwrap_or_else(|| t1_default_bytes(&plan.machine));
    let granted = granted_bits(b, share, d);
    let capped = if plan.width < PARTITION_WIDE_WIDTH && plan.table_request_override.is_none() {
        fit_bits(b, plan.groups, rec_bytes, share).max(granted)
    } else {
        granted
    };
    opened_bits(capped, plan.width, plan.arm_run)
}

/// Bypass policy flags controlling declared/held/hosted execution in [`T1Plan`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct T1BypassPolicy {
    /// Declared append-only bypass mode.
    pub(crate) declared_bypass: bool,
    /// Held mode (defers initial bypass; still eligible for observed bypass).
    pub(crate) held: bool,
    /// Hosted-aggregate state mode (excluded from runtime bypass).
    pub(crate) hosted: bool,
}

/// Minimum per-worker `T1` phase storage allocation (`32 KiB`).
pub(crate) const T1_PHASE_MIN_BYTES: usize = 32 << 10;

/// Maximum row-derived per-worker `T1` phase storage target (`32 MiB`).
const T1_PHASE_MAX_BYTES: usize = 32 << 20;

/// Fewest whole records a pool block must hold for a partition chain to be
/// effective (`2`): a one-record block flushes on every record its partition
/// receives, so [`T1PhasePlan::fit_open_bytes`] lowers partition bits or
/// raises the opening rather than open such a geometry.
pub(crate) const T1_MIN_BLOCK_RECS: usize = 2;

/// Phase-level worker `T1` geometry derived from machine cache topology,
/// concurrency width, record layout, and per-worker memory grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct T1PhasePlan {
    /// Planned [`T1Plan`] carrying `pinned_partition_bits: Some(common_pbits)`
    /// so every participating worker opens identical partition routing.
    pub(crate) t1_plan: T1Plan,
    /// Target per-worker `T1` storage allocation in bytes (8-byte aligned).
    pub(crate) worker_storage_bytes: usize,
    /// Shared radix partition exponent (`1 << common_pbits` partitions).
    pub(crate) common_pbits: u8,
    /// Smallest `T1` storage (bytes, 8-byte aligned) a worker may open under
    /// [`Self::t1_plan`]: [`Self::worker_storage_bytes`] from
    /// [`T1Plan::plan_phase`], refitted to the opening
    /// [`Self::fit_open_bytes`] chose. Admission backoff never opens less,
    /// so no worker reopens the pinned bits with one-record blocks.
    pub(crate) min_open_bytes: usize,
}

impl T1PhasePlan {
    /// Whether a worker opening `bytes` of `T1` storage under
    /// [`Self::t1_plan`] gives every partition chain blocks of at least
    /// [`T1_MIN_BLOCK_RECS`] records.
    fn multi_record(&self, desc: &RecordDesc, bytes: usize) -> bool {
        compute_t1_geometry(bytes, desc, &self.t1_plan)
            .is_ok_and(|geo| geo.block_recs >= T1_MIN_BLOCK_RECS)
    }

    /// Splits the 8-byte-aligned openings `lo..=hi` into ascending
    /// `(start, end)` runs that share one hash-table capacity and one
    /// blocks-per-chain divisor.
    ///
    /// The table capacity of an opening of `limit` bytes doubles to `c` once
    /// `limit >= meta + 2 * c * rec`, and each doubling takes `c * rec / 2`
    /// bytes from the block pool. Between doublings the pool grows byte for
    /// byte with the opening, and a run also ends just below the first
    /// opening whose pool reaches [`halved_pool_bytes`], where
    /// [`block_size_for`] halves blocks to eight per chain. Inside a run
    /// [`T1Geometry::block_recs`] therefore only grows with the opening, so
    /// a run's `end` holds the most records per block within that run. A
    /// capacity the hot-table request caps never doubles; splitting there
    /// anyway only adds a run.
    fn capacity_runs<'d>(
        &self,
        desc: &'d RecordDesc,
        lo: usize,
        hi: usize,
    ) -> impl Iterator<Item = (usize, usize)> + use<'d> {
        let (rec, plan) = (desc.bytes().max(1), self.t1_plan);
        let parts = 1_usize << fold_bits(&plan, lo, rec);
        let meta = T1_HDR_BYTES + 12 * parts;
        let (mut cap, mut start) = (4_usize, (lo <= hi).then_some(lo));
        std::iter::from_fn(move || {
            let run_start = start?;
            let mut step = meta.saturating_add(cap.saturating_mul(2 * rec));
            while step <= run_start {
                cap = cap.saturating_mul(2);
                step = meta.saturating_add(cap.saturating_mul(2 * rec));
            }
            let cap_end = ((step - 1) & !7).min(hi);
            // Table, side words, and carry scratch (`pool_off - table_off`)
            // stay fixed across the run, so the pool is the opening less
            // `meta` and those bytes.
            let end = compute_t1_geometry(cap_end, desc, &plan)
                .ok()
                .map(|geo| {
                    let fixed = geo.pool_off - geo.table_off;
                    (meta + fixed + halved_pool_bytes(parts) + 7) & !7
                })
                .filter(|&halved| run_start < halved && halved <= cap_end)
                .map_or(cap_end, |halved| halved - 8);
            start = (end < hi).then_some(end + 8);
            Some((run_start, end))
        })
    }

    /// Fits the phase to a worker opening of `open_bytes` of `T1` storage (at
    /// most [`Self::worker_storage_bytes`]) so every partition chain block
    /// holds at least [`T1_MIN_BLOCK_RECS`] records, and records the fitted
    /// opening as [`Self::min_open_bytes`].
    ///
    /// The common partition bits drop first, stopping at
    /// [`PARTITION_MIN_BITS`]; when even that geometry gives one-record blocks
    /// (wide records), the opening rises to the smallest opening up to
    /// [`Self::worker_storage_bytes`] that fits. Block capacity falls where
    /// the hash table doubles or blocks halve to eight per chain, so the
    /// search walks [`Self::capacity_runs`]
    /// and bisects inside the first run whose largest opening fits. When no
    /// opening fits, [`Self::min_open_bytes`] keeps the requested opening and
    /// [`Self::admit_open_bytes`] refuses every candidate.
    ///
    /// Every worker and downstream owner keeps one compatible geometry, and
    /// workers open small first-batch-sized storage instead of the storage
    /// their full fanout would need: fewer partitions cost owner merge work,
    /// while one-record blocks would flush on every record.
    pub(crate) fn fit_open_bytes(&mut self, desc: &RecordDesc, open_bytes: usize) {
        let requested = open_bytes.min(self.worker_storage_bytes) & !7;
        while !self.multi_record(desc, requested) && self.common_pbits > PARTITION_MIN_BITS {
            self.common_pbits -= 1;
            self.t1_plan.pinned_partition_bits = Some(self.common_pbits);
        }
        self.fit_backoff_floor(desc, requested);
    }

    /// Lowers [`Self::min_open_bytes`] toward `floor_bytes` without reducing
    /// [`Self::common_pbits`], preserving the planned partition fanout while
    /// finding the smallest multi-record backoff opening up to
    /// [`Self::worker_storage_bytes`].
    pub(crate) fn fit_backoff_floor(&mut self, desc: &RecordDesc, floor_bytes: usize) {
        let requested = floor_bytes.min(self.worker_storage_bytes) & !7;
        let fitted = self
            .capacity_runs(desc, requested, self.worker_storage_bytes & !7)
            .find(|&(_, end)| self.multi_record(desc, end))
            .map_or(requested, |(mut lo, mut hi)| {
                if self.multi_record(desc, lo) {
                    return lo;
                }
                while hi - lo > 8 {
                    let mid = (lo + (hi - lo) / 2) & !7;
                    if self.multi_record(desc, mid) {
                        hi = mid;
                    } else {
                        lo = mid;
                    }
                }
                hi
            });
        self.min_open_bytes = fitted;
    }

    /// Returns the `T1` storage (bytes, 8-byte aligned) a worker opens for a
    /// candidate of `bytes`, or `None` when [`Self::min_open_bytes`] itself
    /// gives one-record blocks (no opening [`Self::fit_open_bytes`] tried
    /// fits, so the worker must refuse admission).
    ///
    /// The candidate is clamped to [`Self::min_open_bytes`] through
    /// [`Self::worker_storage_bytes`] and lowered to the largest opening
    /// between the two that keeps multi-record blocks: the largest fitting
    /// run end of [`Self::capacity_runs`].
    ///
    /// Block capacity is not monotonic in storage size: doubling the hash
    /// table shrinks the block pool and a larger pool can halve blocks to
    /// eight per chain, so every admission candidate, initial or
    /// backoff, passes through here. The pinned partition bits never change,
    /// so every worker keeps the phase's routing.
    pub(crate) fn admit_open_bytes(&self, desc: &RecordDesc, bytes: usize) -> Option<usize> {
        let lo = self.min_open_bytes;
        if !self.multi_record(desc, lo) {
            return None;
        }
        let hi = (bytes.min(self.worker_storage_bytes) & !7).max(lo);
        self.capacity_runs(desc, lo, hi)
            .map(|(_, end)| end)
            .filter(|&end| self.multi_record(desc, end))
            .last()
            .or(Some(lo))
    }
}

/// Planner inputs controlling [`T1`] sizing, partitioning, and bypass policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct T1Plan {
    /// Machine L2 and partition slice facts.
    pub(crate) machine: MachineFacts,
    /// Estimated distinct groups (`0` when unknown).
    pub(crate) groups: u64,
    /// Active worker concurrency width.
    pub(crate) width: u16,
    /// Optional raw IR partition exponent (`None` or `Some(0)` defaults to `4`).
    pub(crate) partition_bits: Option<u8>,
    /// Bypass policy controlling declared, held, and hosted modes.
    pub(crate) policy: T1BypassPolicy,
    /// Whether this producer executes an arm run (`ARM_RUN_PBITS = 6`).
    pub(crate) arm_run: bool,
    /// Optional total reservation size when larger than initial committed storage.
    pub(crate) reserve_bytes: usize,
    /// Whether the region started laid out against a larger reservation.
    pub(crate) laid: bool,
    /// Optional section share cut overriding `limit` in `fold_bits`.
    pub(crate) share_cut_bytes: usize,
    /// Optional explicit hot-table request (used by owner Round-2 shared `T1`).
    pub(crate) table_request_override: Option<usize>,
    /// Disables reserving `desc.words()` of run-carry scratch inside storage.
    pub(crate) disable_run_carry: bool,
    /// Pins exact partition bits directly without machine/grant/fit recutting.
    pub(crate) pinned_partition_bits: Option<u8>,
}

impl T1Plan {
    /// Computes grant-aware shared `T1` fanout (`machine_bits`, `granted_bits`,
    /// `fit_bits`, `opened_bits`) and per-worker storage sizing once for a phase.
    ///
    /// Storage is row-derived, capped at [`T1_PHASE_MAX_BYTES`] and the
    /// worker's grant share (half of `per_worker_grant`, aligned down to whole
    /// 4 KiB pages because checkout charges page-rounded backing), and the
    /// common partition bits are those that storage admits with
    /// multi-record blocks ([`T1PhasePlan::fit_open_bytes`] at the target).
    /// Callers that open less storage refit the bits to their opening.
    ///
    /// Fanout follows groups, not rows: the reference bits are [`partition_bits`]
    /// of `est_groups` capped at `est_rows`, unknown groups (`0`) fall back to
    /// `est_rows`, and unknown rows (`0`) keep the default fanout.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `per_worker_grant`
    /// cannot satisfy minimum `T1` metadata, table slots, and one pool block.
    pub(crate) fn plan_phase(
        desc: &RecordDesc,
        est_rows: u64,
        est_groups: u64,
        width: u16,
        per_worker_grant: usize,
        facts: MachineFacts,
    ) -> DataFusionResult<T1PhasePlan> {
        let rec = desc.bytes().max(1);
        let eff_width = width.max(1);
        let budget = (per_worker_grant / 2) & !(crate::resources::memory::REGION_MIN - 1);
        if budget < T1_PHASE_MIN_BYTES {
            return Err(DataFusionError::ResourcesExhausted(format!(
                "insufficient per-worker grant ({per_worker_grant} B) for T1 storage"
            )));
        }
        let ideal = if est_rows == 0 {
            (8 << 20).max(t1_open_bytes(est_groups, rec, &facts).saturating_mul(4))
        } else {
            let per_worker_rows = est_rows.div_ceil(u64::from(eff_width));
            let row_bytes = usize::try_from(per_worker_rows)
                .unwrap_or(usize::MAX)
                .saturating_mul(rec);
            if est_rows <= 16_384 {
                let per_worker_groups = est_groups.div_ceil(u64::from(eff_width));
                t1_request_bytes(per_worker_groups, rec, &facts)
                    .saturating_add(32 << 10)
                    .max(64 << 10)
            } else {
                row_bytes.clamp(2 << 20, T1_PHASE_MAX_BYTES)
            }
        };
        let worker_storage_bytes = (ideal.min(budget).max(T1_PHASE_MIN_BYTES)) & !7;
        let raw_pbits = (est_rows > 0).then(|| {
            let groups = Some(est_groups)
                .filter(|&g| g > 0)
                .map_or(est_rows, |g| g.min(est_rows));
            partition_bits(groups, rec as u64, PARTITION_SLICE as u64)
        });
        let mut plan = Self {
            machine: facts,
            groups: est_groups,
            width: eff_width,
            partition_bits: raw_pbits,
            ..Self::default()
        };
        let mut common_pbits = fold_bits(&plan, budget, rec);
        loop {
            plan.pinned_partition_bits = Some(common_pbits);
            if compute_t1_geometry(worker_storage_bytes, desc, &plan).is_ok() {
                break;
            }
            if common_pbits <= PARTITION_MIN_BITS {
                compute_t1_geometry(worker_storage_bytes, desc, &plan)?;
                break;
            }
            common_pbits -= 1;
        }
        let mut phase = T1PhasePlan {
            t1_plan: plan,
            worker_storage_bytes,
            common_pbits,
            min_open_bytes: worker_storage_bytes,
        };
        phase.fit_open_bytes(desc, worker_storage_bytes);
        Ok(phase)
    }
}

/// Non-allocating push outcome when pushing into a fixed-storage [`T1`]
/// without an external spill sink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum T1PushOutcome {
    /// Record was inserted, folded, or buffered inside `T1`'s own storage.
    Ok,
    /// `T1`'s pool is full and requires a caller-owned flush or replay pass.
    PoolFull,
}

impl From<bool> for T1PushOutcome {
    /// Maps a pool append result (`true` = appended) to its outcome.
    fn from(appended: bool) -> Self {
        if appended { Self::Ok } else { Self::PoolFull }
    }
}

/// Bounded consumer receiving flushed partition chains from [`T1`].
pub(crate) trait BlockSink {
    /// Consumes `count` contiguous records (`count * desc.words()` words) from
    /// partition `part`.
    ///
    /// # Errors
    ///
    /// Propagates any write, spill, or reservation error immediately.
    fn flush_block(&mut self, part: u32, records: &[u64], count: usize) -> DataFusionResult<()>;

    /// Announces that the flushes which follow deliver `words` words in
    /// total, so a sink that sizes fresh backing storage can fit them rather
    /// than open a default-sized chunk. Advisory: a later call replaces the
    /// previous announcement, and sinks that do not size storage ignore it.
    fn expect_words(&mut self, _words: usize) {}
}

/// Safe-Rust block geometry computed during [`T1::try_open`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct T1Geometry {
    /// Partition exponent (`parts = 1 << pbits`).
    pub(crate) pbits: u8,
    /// Number of partitions (`1 << pbits`).
    pub(crate) parts: usize,
    /// Power-of-two table slot capacity (`>= 2`).
    pub(crate) cap: usize,
    /// Maximum tracked opened-slot indices before overflowing to `OPENED_OVER`.
    pub(crate) open_cap: usize,
    /// Byte stride of one pool block.
    pub(crate) block_bytes: usize,
    /// Word stride of one pool block (`block_bytes / 8`).
    pub(crate) block_words: usize,
    /// Maximum whole records fitting in one pool block.
    pub(crate) block_recs: usize,
    /// Number of pool blocks currently available in `pool_words`.
    pub(crate) nblocks: usize,
    /// Number of chain links reserved in metadata (`>= nblocks`).
    pub(crate) reserved_blocks: usize,
    /// Byte offset of `table_words` inside `storage`.
    pub(crate) table_off: usize,
    /// Byte offset of `side_words` inside `storage`.
    pub(crate) side_off: usize,
    /// Byte offset of `carry_words` inside `storage`.
    pub(crate) carry_off: usize,
    /// Length of `carry_words` in `u64` words (`0` when run carry is disabled).
    pub(crate) carry_words: usize,
    /// Byte offset of `pool_words` inside `storage`.
    pub(crate) pool_off: usize,
    /// Initial bypass/reservation mode flags.
    pub(crate) flags: u8,
}

/// Suspendable scalar state for resuming a [`T1`] instance over a region slice
/// without re-initializing metadata or table slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct T1State {
    /// Fixed geometry computed at open.
    pub(crate) geo: T1Geometry,
    /// Whether hosted-aggregate mode excludes runtime bypass.
    pub(crate) hosted: bool,
    /// Current count of occupied slots in `table_words`.
    pub(crate) len: usize,
    /// Next unallocated block index in `0..geo.nblocks`.
    pub(crate) next_block: u32,
    /// Count of recorded opened slots, or `OPENED_OVER` on overflow.
    pub(crate) opened: u32,
    /// Count of records currently buffered in `pool_words`.
    pub(crate) buffered: u64,
    /// Cumulative new key insertions into `table_words`.
    pub(crate) inserts: u64,
    /// Cumulative home-slot evictions from `table_words`.
    pub(crate) evictions: u64,
    /// Cumulative pool flushes completed.
    pub(crate) flushes: u64,
    /// `inserts` watermark at the start of the current observed-bypass window.
    pub(crate) win_at: u64,
    /// `evictions` watermark at the start of the current observed-bypass window.
    pub(crate) win_ev: u64,
    /// Diagnostic count of run-carry key comparisons.
    pub(crate) run_key_comparisons: u64,
    /// Diagnostic count of closed runs flushed from carry scratch.
    pub(crate) run_closes: u64,
    /// Diagnostic count of straight-path row pushes.
    pub(crate) straight_pushes: u64,
}

impl T1State {
    /// State of a table freshly opened over `geo`: no slots, blocks, or counts.
    const fn opened(geo: T1Geometry, hosted: bool) -> Self {
        Self {
            geo,
            hosted,
            len: 0,
            next_block: 0,
            opened: 0,
            buffered: 0,
            inserts: 0,
            evictions: 0,
            flushes: 0,
            win_at: 0,
            win_ev: 0,
            run_key_comparisons: 0,
            run_closes: 0,
            straight_pushes: 0,
        }
    }
}

/// Smallest block pool (bytes) at which [`block_size_for`] sizes eight
/// blocks per partition chain instead of four (`8 * parts *
/// BLOCK_HALVED_MIN`), below the full-chain cut.
const fn halved_pool_bytes(parts: usize) -> usize {
    parts.saturating_mul(8).saturating_mul(BLOCK_HALVED_MIN)
}

/// Computes the block size (`max(rec, floor(min(full, pool / (per * parts)) / rec) * rec)`).
#[inline]
fn block_size_for(pool: usize, parts: usize, rec: usize) -> usize {
    let full = BLOCK_BYTES - BLOCK_STAGGER;
    let per: usize = if pool < BLOCK_FULL_CHAIN.saturating_mul(parts).saturating_mul(full)
        && pool >= halved_pool_bytes(parts)
    {
        8
    } else {
        4
    };
    let div = per.saturating_mul(parts).max(1);
    let target = full.min(pool / div);
    ((target / rec) * rec).max(rec)
}

/// Computes `T1Geometry` and validates that `limit` holds metadata, table,
/// side words, optional carry scratch, and at least one pool block.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `limit` is smaller than
/// required metadata, table slots, carry scratch, or a single pool block.
fn compute_t1_geometry(
    limit: usize,
    desc: &RecordDesc,
    plan: &T1Plan,
) -> DataFusionResult<T1Geometry> {
    let rec = desc.bytes();
    let pbits = fold_bits(plan, limit, rec);
    let parts = 1_usize << pbits;
    let meta = T1_HDR_BYTES + 12 * parts;
    let avail = limit.checked_sub(meta).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(format!(
            "T1 storage ({limit} B) smaller than metadata ({meta} B)"
        ))
    })?;

    let request = plan
        .table_request_override
        .unwrap_or_else(|| t1_request_bytes(plan.groups, rec, &plan.machine));
    let slots_budget = request.min(avail / 2);
    let cap = floor_pow2_usize((slots_budget / rec).max(2));
    let open_cap = (cap / 8).max(2);
    let side = 4 * cap + 4 * open_cap + T1_SIDE_BYTES;
    let carry_words = if plan.disable_run_carry {
        0
    } else {
        desc.words()
    };
    let carry_bytes = carry_words * 8;
    let fixed = cap
        .checked_mul(rec)
        .and_then(|t| t.checked_add(side))
        .and_then(|t| t.checked_add(carry_bytes))
        .ok_or_else(|| DataFusionError::ResourcesExhausted("T1 fixed bytes overflow".to_owned()))?;
    if fixed.checked_add(2 * rec).is_none_or(|need| need > avail) {
        return Err(DataFusionError::ResourcesExhausted(format!(
            "T1 share ({avail} B) too small for {cap} slots of {rec} B"
        )));
    }
    let pool_avail = avail - fixed;
    let mut block_bytes = block_size_for(pool_avail, parts, rec);
    let reserve = plan.reserve_bytes.max(limit);
    if plan.laid && reserve > limit {
        let res_pool = reserve.saturating_sub(meta).saturating_sub(fixed);
        let lay = block_size_for(res_pool, parts, rec);
        let words = 4 * (reserve / (lay + 4)) + 8;
        if lay > block_bytes && pool_avail >= words + 4 * (lay + 4) {
            block_bytes = lay;
        }
    }

    let (nblocks, reserved_blocks, mut flags) =
        compute_block_counts(limit, reserve, meta, fixed, pool_avail, block_bytes);
    if nblocks == 0 {
        return Err(DataFusionError::ResourcesExhausted(
            "T1 pool has zero blocks".to_owned(),
        ));
    }
    if plan.laid {
        flags |= T1_FLAG_LAID;
    }

    let table_off = (meta + 4 * reserved_blocks + 7) & !7;
    let side_off = table_off + cap * rec;
    let carry_off = side_off + side;
    let pool_off = carry_off + carry_bytes;
    if pool_off + nblocks * block_bytes > limit {
        return Err(DataFusionError::ResourcesExhausted(
            "T1 pool exceeds storage bounds".to_owned(),
        ));
    }
    let block_words = block_bytes / 8;
    validate_packed_pool(nblocks, block_words)?;
    flags |= compute_initial_bypass_flags(plan, rec, cap);

    Ok(T1Geometry {
        pbits,
        parts,
        cap,
        open_cap,
        block_bytes,
        block_words,
        block_recs: block_bytes / rec,
        nblocks,
        reserved_blocks,
        table_off,
        side_off,
        carry_off,
        carry_words,
        pool_off,
        flags,
    })
}

/// Computes `(nblocks, reserved_blocks, reservation_flags)` for `compute_t1_geometry`.
fn compute_block_counts(
    limit: usize,
    reserve: usize,
    meta: usize,
    fixed: usize,
    pool_avail: usize,
    block_bytes: usize,
) -> (usize, usize, u8) {
    let mut nblocks = pool_avail / (block_bytes + 4);
    let align_pad = (meta + 4 * nblocks).wrapping_neg() & 7;
    if nblocks * (block_bytes + 4) + align_pad > pool_avail {
        nblocks = nblocks.saturating_sub(1);
    }
    let (mut reserved_blocks, mut flags) = (nblocks, 0_u8);
    if reserve > limit {
        let words_for = |n: usize| (((meta + 4 * n + 7) & !7) - meta) / 4;
        let fits = |n: usize| {
            let w = words_for(n);
            meta + 4 * w + 8 + fixed + w * block_bytes <= reserve
        };
        let mut n = reserve.saturating_sub(meta + fixed + 8) / (block_bytes + 4);
        while n > nblocks && !fits(n) {
            n -= 1;
        }
        let fit = n > nblocks && fits(n);
        let nw = words_for(n);
        let start = ((meta + 4 * nw + 7) & !7) + fixed;
        let n0 = limit.saturating_sub(start) / block_bytes;
        if fit && nw > nblocks && n0 >= 1 {
            reserved_blocks = nw;
            nblocks = n0.min(nblocks);
            flags |= T1_FLAG_RESERVED;
        }
    }
    (nblocks, reserved_blocks, flags)
}

/// Computes initial `T1_FLAG_HOLD`, `T1_FLAG_BYPASS`, and `T1_FLAG_EST`.
fn compute_initial_bypass_flags(plan: &T1Plan, rec: usize, cap: usize) -> u8 {
    if plan.policy.held {
        return T1_FLAG_HOLD;
    }
    let raw_bits = match plan.partition_bits {
        None | Some(0) => PARTITION_DEFAULT_BITS,
        Some(b) => b.min(PARTITION_MAX_BITS),
    };
    let d = t1_default_bytes(&plan.machine) as u64;
    let unknown_bypass = plan.groups == 0
        && ((1_u64 << raw_bits).saturating_mul(d))
            > ADAPT_FACTOR
                .saturating_mul(d.min(2_u64.saturating_mul(cap as u64).saturating_mul(rec as u64)));
    if plan.policy.declared_bypass || (!plan.policy.hosted && unknown_bypass) {
        return T1_FLAG_BYPASS;
    }
    let est_load = if plan.width >= PARTITION_WIDE_WIDTH {
        1
    } else {
        ADAPT_FACTOR
    };
    if !plan.policy.hosted && plan.groups > est_load.saturating_mul(cap as u64) {
        return T1_FLAG_EST;
    }
    0
}

/// Read-only view of [`T1`] metadata, table slots, and buffered pool chains
/// inside an immutable `&[u64]` slice.
pub(crate) struct T1View<'a> {
    desc: &'a RecordDesc,
    geo: T1Geometry,
    meta_words: &'a [u64],
    /// Table slots (`cap * desc.words()` words).
    pub(super) table_words: &'a [u64],
    /// Packed `parts_of[cap]` and `opened_list[open_cap]` `u32` words.
    pub(super) side_words: &'a [u64],
    pool_words: &'a [u64],
    opened: u32,
}

impl<'a> T1View<'a> {
    /// Borrows an immutable view over `storage` matching `state`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `storage` is shorter
    /// than required by `state.geo`.
    pub(crate) fn from_state(
        storage: &'a [u64],
        desc: &'a RecordDesc,
        state: &T1State,
    ) -> DataFusionResult<Self> {
        let geo = state.geo;
        let meta_len = geo.table_off / 8;
        let table_len = geo.cap * desc.words();
        let side_len = (geo.carry_off - geo.side_off) / 8;
        let carry_len = geo.carry_words;
        let pool_len = geo.nblocks * geo.block_words;
        let need = meta_len + table_len + side_len + carry_len + pool_len;
        if storage.len() < need {
            return Err(DataFusionError::ResourcesExhausted(
                "T1 storage slice shorter than saved geometry".to_owned(),
            ));
        }
        let (meta_words, rest) = storage.split_at(meta_len);
        let (table_words, rest) = rest.split_at(table_len);
        let (side_words, rest) = rest.split_at(side_len);
        let (_, rest) = rest.split_at(carry_len);
        let (pool_words, _) = rest.split_at(pool_len);
        Ok(Self {
            desc,
            geo,
            meta_words,
            table_words,
            side_words,
            pool_words,
            opened: state.opened,
        })
    }

    /// Visits every buffered pool block and live table record belonging to
    /// `partition` without copying or heap allocation, polling `poll` on entry,
    /// at block transitions, and every [`CANCEL_POLL_INTERVAL`] scanned slots.
    /// Each block charges its record capacity and each slot chunk its slot
    /// count, so a caller-owned `poll` persisted across consecutive walks
    /// reaches its full token check after the same work however it is split.
    /// Each live slot is visited once: flush-capable pushes list a slot only
    /// when it first opens (only a partial no-flush drain can relist one).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `poll` observes cancellation
    /// and propagates any error returned by `visitor`.
    pub(crate) fn visit_partition(
        &self,
        partition: u32,
        poll: &mut CancelPoll<'_>,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        poll.poll_now()?;
        let block_recs = self.geo.block_recs;
        if self
            .visit_chain(partition, &mut || poll.charge(block_recs), visitor)?
            .is_break()
        {
            return Ok(());
        }
        if partition as usize >= self.geo.parts {
            return Ok(());
        }
        let rw = self.desc.words();
        let sentinel = self.desc.sentinel();
        let use_list = self.opened != OPENED_OVER;
        let total = if use_list {
            self.opened as usize
        } else {
            self.geo.cap
        };
        for idx in 0..total {
            if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                poll.charge(CANCEL_POLL_INTERVAL.min(total - idx))?;
            }
            let slot = if use_list {
                T1::read_u32(self.side_words, self.geo.cap / 2, idx) as usize
            } else {
                idx
            };
            let off = slot * rw;
            if self.table_words[off + sentinel] == 0 {
                continue;
            }
            if T1::read_u32(self.side_words, 0, slot) == partition
                && matches!(
                    visitor(&self.table_words[off..off + rw])?,
                    ControlFlow::Break(())
                )
            {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Visits `partition`'s buffered pool-chain blocks (table slots excluded)
    /// in chain order, calling `poll` before each block, and returns `Break`
    /// once `visitor` stops. An out-of-range partition visits nothing.
    ///
    /// # Errors
    ///
    /// Propagates `poll` and `visitor` errors.
    pub(crate) fn visit_chain(
        &self,
        partition: u32,
        poll: &mut dyn FnMut() -> DataFusionResult<()>,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<ControlFlow<()>> {
        let p = partition as usize;
        if p >= self.geo.parts || self.first(p) == NO_BLOCK {
            return Ok(ControlFlow::Continue(()));
        }
        let rw = self.desc.words();
        let (last_b, last_recs) = T1::decode_head(self.head(p), self.geo.block_words, rw);
        let mut b = self.first(p);
        while b != NO_BLOCK {
            poll()?;
            let next_b = self.next(b as usize);
            let recs = if next_b == NO_BLOCK && b == last_b {
                last_recs
            } else {
                self.geo.block_recs
            };
            let start = (b as usize) * self.geo.block_words;
            if recs > 0 && visitor(&self.pool_words[start..start + recs * rw])?.is_break() {
                return Ok(ControlFlow::Break(()));
            }
            b = next_b;
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Counts live buffered + table records belonging to `partition`, charging
    /// the walk to the caller-owned `poll` as [`Self::visit_partition`] does.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `poll` observes cancellation.
    pub(crate) fn partition_record_count(
        &self,
        partition: u32,
        poll: &mut CancelPoll<'_>,
    ) -> DataFusionResult<usize> {
        let mut total = 0_usize;
        let rw = self.desc.words();
        self.visit_partition(partition, poll, &mut |slice| {
            total += slice.len() / rw;
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(total)
    }

    /// Counts `partition`'s pool-chain records (table slots excluded) from its
    /// block links, polling `poll` first and charging every
    /// [`CANCEL_POLL_INTERVAL`] links.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `poll` observes cancellation.
    #[cfg(test)]
    pub(crate) fn chain_records(
        &self,
        partition: u32,
        poll: &mut CancelPoll<'_>,
    ) -> DataFusionResult<usize> {
        let p = partition as usize;
        poll.poll_now()?;
        if p >= self.geo.parts || self.first(p) == NO_BLOCK {
            return Ok(0);
        }
        let (mut b, mut full) = (self.first(p), 0_usize);
        while self.next(b as usize) != NO_BLOCK {
            b = self.next(b as usize);
            full += 1;
            if full.is_multiple_of(CANCEL_POLL_INTERVAL) {
                poll.charge(CANCEL_POLL_INTERVAL)?;
            }
        }
        let last_recs = T1::decode_head(self.head(p), self.geo.block_words, self.desc.words()).1;
        Ok(full * self.geo.block_recs + last_recs)
    }

    #[inline]
    fn head(&self, part: usize) -> u64 {
        self.meta_words[(T1_HDR_BYTES / 8) + part]
    }

    #[inline]
    fn chain_base_word(&self) -> usize {
        (T1_HDR_BYTES / 8) + self.geo.parts
    }

    #[inline]
    fn first(&self, part: usize) -> u32 {
        T1::read_u32(self.meta_words, self.chain_base_word(), part)
    }

    #[inline]
    fn next(&self, block: usize) -> u32 {
        T1::read_u32(
            self.meta_words,
            self.chain_base_word(),
            self.geo.parts + block,
        )
    }
}

/// Mutable disjoint view of [`T1`]'s pool chains and block pool used to
/// flush or append records from `table_words` or `carry_words` without
/// intermediate heap allocations.
pub(super) struct T1PoolRef<'a, 'b> {
    pub(super) geo: &'a T1Geometry,
    pub(super) meta_words: &'a mut [u64],
    pub(super) pool_words: &'a mut [u64],
    pub(super) next_block: &'a mut u32,
    pub(super) buffered: &'a mut u64,
    pub(super) flushes: &'a mut u64,
    _marker: std::marker::PhantomData<&'b ()>,
}

impl T1PoolRef<'_, '_> {
    /// Returns the next unlinked pool block without claiming it, or `None`
    /// when the pool is exhausted.
    #[inline]
    fn free_block(&self) -> Option<u32> {
        let nb = *self.next_block;
        ((nb as usize) < self.geo.nblocks).then_some(nb)
    }

    /// Claims free block `nb` (which must equal `next_block`) as `part`'s new
    /// chain tail: terminates its link and attaches it to the chain root when
    /// `part`'s head is `HEAD_EMPTY`, otherwise to the current head block.
    #[inline]
    fn link_block(&mut self, part: u32, nb: u32) {
        let part_idx = part as usize;
        let hdr_words = T1_HDR_BYTES / 8;
        let chain_base = hdr_words + self.geo.parts;
        let head = self.meta_words[hdr_words + part_idx];
        debug_assert_eq!(nb, *self.next_block, "link_block claims next_block");
        *self.next_block = nb + 1;
        T1::write_u32(
            self.meta_words,
            chain_base,
            self.geo.parts + (nb as usize),
            NO_BLOCK,
        );
        let link = if head == HEAD_EMPTY {
            part_idx
        } else {
            self.geo.parts + T1::last_block(head, self.geo.block_words) as usize
        };
        T1::write_u32(self.meta_words, chain_base, link, nb);
    }

    /// Reserves the next `rw`-word slot of `part` through its packed write
    /// head `(remaining_words << 32) | word_offset`, returning `(advanced, off)`.
    /// Never mutates pool links; caller initializes then calls [`Self::publish_slot`].
    #[inline]
    pub(super) fn reserve_packed(&self, part: u32, rw: usize) -> Option<(u64, usize)> {
        let head = self.meta_words[T1_HDR_BYTES / 8 + part as usize];
        if let Some(slot) = T1::advance_head(head, rw) {
            return Some(slot);
        }
        let block = self.free_block()?;
        let off = (block as usize) * self.geo.block_words;
        let fresh = ((self.geo.block_words as u64) << HEAD_SHIFT) | (off as u64);
        T1::advance_head(fresh, rw)
    }

    /// Publishes an initialized `rw`-word slot from [`Self::reserve_packed`],
    /// linking a fresh block when `remaining + rw == block_words`.
    /// # Panics
    /// Panics if `head` is [`HEAD_EMPTY`] when linking a fresh block.
    #[inline]
    pub(super) fn publish_slot(&mut self, part: u32, head: u64, rw: usize) {
        if T1::head_remaining(head) + rw == self.geo.block_words {
            self.link_block(part, T1::last_block(head, self.geo.block_words));
        }
        self.meta_words[T1_HDR_BYTES / 8 + part as usize] = head;
    }

    /// Appends `src` (`N` compile-time-constant words) to `part`'s block chain
    /// as a constant-length copy, so it never dispatches on a runtime width.
    ///
    /// # Panics
    ///
    /// Panics if `src` holds fewer than `N` words.
    #[inline]
    fn try_append_fixed<const N: usize>(&mut self, part: u32, src: &[u64]) -> bool {
        let Some((head, off)) = self.reserve_packed(part, N) else {
            return false;
        };
        self.pool_words[off..off + N].copy_from_slice(&src[..N]);
        self.publish_slot(part, head, N);
        *self.buffered += 1;
        true
    }

    /// Appends `src` (`rw` runtime words) to `part`'s block chain.
    #[inline]
    fn try_append_dyn(&mut self, rw: usize, part: u32, src: &[u64]) -> bool {
        let Some((head, off)) = self.reserve_packed(part, rw) else {
            return false;
        };
        super::t1_batch::copy_t1_words(&mut self.pool_words[off..off + rw], &src[..rw]);
        self.publish_slot(part, head, rw);
        *self.buffered += 1;
        true
    }

    /// Appends `src` (`rw` words) to `part`'s block chain; returns `false` if full.
    #[inline]
    pub(super) fn try_append(&mut self, rw: usize, part: u32, src: &[u64]) -> bool {
        match rw {
            2 => self.try_append_fixed::<2>(part, src),
            3 => self.try_append_fixed::<3>(part, src),
            4 => self.try_append_fixed::<4>(part, src),
            5 => self.try_append_fixed::<5>(part, src),
            6 => self.try_append_fixed::<6>(part, src),
            7 => self.try_append_fixed::<7>(part, src),
            8 => self.try_append_fixed::<8>(part, src),
            _ => self.try_append_dyn(rw, part, src),
        }
    }

    /// Initializes and appends one distinct accumulator directly into `part`'s
    /// pool slot; returns `Ok(false)` if the pool is full.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if initializing the distinct accumulator
    /// fails.
    pub(super) fn try_append_with(
        &mut self,
        rw: usize,
        part: u32,
        init: impl FnOnce(&mut [u64]) -> DataFusionResult<()>,
    ) -> DataFusionResult<bool> {
        let Some((head, off)) = self.reserve_packed(part, rw) else {
            return Ok(false);
        };
        init(&mut self.pool_words[off..off + rw])?;
        self.publish_slot(part, head, rw);
        *self.buffered += 1;
        Ok(true)
    }

    /// Flushes every buffered partition chain to `sink`, unlinking each block
    /// as it succeeds so retry after failure preserves exact-once delivery and
    /// polling `cancel` at partition and block transitions.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates any
    /// error returned by `sink.flush_block`.
    pub(super) fn flush_pool(
        &mut self,
        rw: usize,
        sink: &mut (impl BlockSink + ?Sized),
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        check_opt_cancel(cancel)?;
        let hdr_words = T1_HDR_BYTES / 8;
        let chain_base = hdr_words + self.geo.parts;
        for part in 0..self.geo.parts {
            if part.is_multiple_of(CANCEL_POLL_INTERVAL) {
                check_opt_cancel(cancel)?;
            }
            let mut b = T1::read_u32(self.meta_words, chain_base, part);
            if b == NO_BLOCK {
                continue;
            }
            let (last_block, last_recs) =
                T1::decode_head(self.meta_words[hdr_words + part], self.geo.block_words, rw);
            let part_u32 = u32::try_from(part).expect("part fits in u32");
            while b != NO_BLOCK {
                check_opt_cancel(cancel)?;
                let next_b =
                    T1::read_u32(self.meta_words, chain_base, self.geo.parts + (b as usize));
                let recs = if next_b == NO_BLOCK && b == last_block {
                    last_recs
                } else {
                    self.geo.block_recs
                };
                if recs > 0 {
                    let start = (b as usize) * self.geo.block_words;
                    let slice = &self.pool_words[start..start + recs * rw];
                    sink.flush_block(part_u32, slice, recs)?;
                }
                T1::write_u32(
                    self.meta_words,
                    chain_base,
                    self.geo.parts + (b as usize),
                    NO_BLOCK,
                );
                T1::write_u32(self.meta_words, chain_base, part, next_b);
                if next_b == NO_BLOCK {
                    self.meta_words[hdr_words + part] = HEAD_EMPTY;
                }
                *self.buffered = self.buffered.saturating_sub(recs as u64);
                b = next_b;
            }
        }
        *self.next_block = 0;
        *self.buffered = 0;
        *self.flushes += 1;
        Ok(())
    }
}

/// Safe-Rust phase-1 table (`T1`) operating exclusively over a caller-owned
/// `&mut [u64]` slice without heap allocation.
pub(crate) struct T1<'a> {
    pub(super) desc: &'a RecordDesc,
    pub(super) geo: T1Geometry,
    /// Packed partition heads (`parts` words) followed by packed `first[parts]`
    /// and `next[reserved_blocks]` `u32` words inside `storage`.
    pub(super) meta_words: &'a mut [u64],
    /// Open-addressed hash slots (`cap * desc.words()` words).
    pub(super) table_words: &'a mut [u64],
    /// Packed `parts_of[cap]` and `opened_list[open_cap]` `u32` words.
    side_words: &'a mut [u64],
    /// Admitted run-carry scratch (`carry_words` words) inside `storage`.
    #[cfg(test)]
    carry_words: &'a mut [u64],
    /// Contiguous block pool (`nblocks * block_words` words).
    pub(super) pool_words: &'a mut [u64],
    hosted: bool,
    pub(super) len: usize,
    next_block: u32,
    opened: u32,
    pub(super) buffered: u64,
    pub(super) inserts: u64,
    evictions: u64,
    pub(super) flushes: u64,
    win_at: u64,
    win_ev: u64,
    /// Diagnostic count of run-carry key comparisons.
    run_key_comparisons: u64,
    /// Diagnostic count of closed runs flushed from carry scratch.
    run_closes: u64,
    /// Diagnostic count of straight-path row pushes.
    straight_pushes: u64,
    /// Optional deterministic test hook tripping cancellation on the `n`-th
    /// no-flush drain poll (`1`-based).
    #[cfg(test)]
    drain_trip_after_polls: Option<usize>,
    /// Test-only count of `T1FixedBatch::{push, flush}` invocations on this table.
    #[cfg(test)]
    pub(super) fixed_batch_calls: usize,
    /// Test-only count of `T1::prefetch_home` calls on this table.
    #[cfg(test)]
    pub(super) prefetch_home_calls: std::cell::Cell<usize>,
    /// Test-only count of successful `T1Writer::push_fixed` calls on this table.
    #[cfg(test)]
    pub(super) fixed_push_calls: std::cell::Cell<usize>,
}

impl<'a> T1<'a> {
    /// Opens a [`T1`] phase-1 table over caller-owned `storage` without
    /// additional heap allocation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `storage` is too small
    /// to hold metadata, table slots, side arrays, carry scratch, and at least
    /// one pool block.
    pub(crate) fn try_open(
        storage: &'a mut [u64],
        desc: &'a RecordDesc,
        plan: T1Plan,
    ) -> DataFusionResult<Self> {
        Self::try_open_impl(storage, desc, plan, false)
    }

    /// Opens a [`T1`] over caller-owned, possibly dirty `storage`, initializing
    /// only the state the opened mode reads before writing: `table_words` are
    /// cleared unless `already_zeroed` or `T1` opens in bypass mode (bypass
    /// never probes the table and never leaves bypass), while `side_words`
    /// (`parts_of` and `opened_list`) are never cleared because every entry is
    /// written when its slot is occupied or listed, before any read.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `storage` is too small
    /// to hold metadata, table slots, side arrays, carry scratch, and at least
    /// one pool block.
    pub(super) fn try_open_impl(
        storage: &'a mut [u64],
        desc: &'a RecordDesc,
        plan: T1Plan,
        already_zeroed: bool,
    ) -> DataFusionResult<Self> {
        let limit = storage.len().checked_mul(8).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("T1 storage byte length overflow".to_owned())
        })?;
        let geo = compute_t1_geometry(limit, desc, &plan)?;
        let mut t = Self::resume(storage, desc, T1State::opened(geo, plan.policy.hosted))?;
        if !already_zeroed && (geo.flags & T1_FLAG_BYPASS) == 0 {
            t.table_words.fill(0);
        }
        #[cfg(test)]
        if !already_zeroed {
            t.carry_words.fill(0);
        }
        t.init_pool_metadata();
        Ok(t)
    }

    /// Resumes a suspended [`T1`] over `storage` from `state` without clearing
    /// metadata or table slots.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `storage` is shorter
    /// than required by `state.geo`.
    pub(crate) fn resume(
        storage: &'a mut [u64],
        desc: &'a RecordDesc,
        state: T1State,
    ) -> DataFusionResult<Self> {
        let geo = state.geo;
        let meta_words_len = geo.table_off / 8;
        let table_words_len = geo.cap * desc.words();
        let side_words_len = (geo.carry_off - geo.side_off) / 8;
        let carry_words_len = geo.carry_words;
        validate_packed_pool(geo.nblocks, geo.block_words)?;
        let pool_words_len = geo.nblocks * geo.block_words;
        let need =
            meta_words_len + table_words_len + side_words_len + carry_words_len + pool_words_len;
        if storage.len() < need {
            return Err(DataFusionError::ResourcesExhausted(
                "T1 storage slice shorter than saved geometry".to_owned(),
            ));
        }

        let (meta_words, rest) = storage.split_at_mut(meta_words_len);
        let (table_words, rest) = rest.split_at_mut(table_words_len);
        let (side_words, rest) = rest.split_at_mut(side_words_len);
        let (carry_words, rest) = rest.split_at_mut(carry_words_len);
        #[cfg(not(test))]
        let _ = carry_words;
        let (pool_words, _) = rest.split_at_mut(pool_words_len);
        Ok(Self {
            desc,
            geo,
            meta_words,
            table_words,
            side_words,
            #[cfg(test)]
            carry_words,
            pool_words,
            hosted: state.hosted,
            len: state.len,
            next_block: state.next_block,
            opened: state.opened,
            buffered: state.buffered,
            inserts: state.inserts,
            evictions: state.evictions,
            flushes: state.flushes,
            win_at: state.win_at,
            win_ev: state.win_ev,
            run_key_comparisons: state.run_key_comparisons,
            run_closes: state.run_closes,
            straight_pushes: state.straight_pushes,
            #[cfg(test)]
            drain_trip_after_polls: None,
            #[cfg(test)]
            fixed_batch_calls: 0,
            #[cfg(test)]
            prefetch_home_calls: std::cell::Cell::new(0),
            #[cfg(test)]
            fixed_push_calls: std::cell::Cell::new(0),
        })
    }

    /// Suspends `self` into a copyable [`T1State`], releasing the mutable borrow
    /// on caller storage while preserving all table and pool contents.
    #[must_use]
    pub(crate) fn suspend(self) -> T1State {
        T1State {
            geo: self.geo,
            hosted: self.hosted,
            len: self.len,
            next_block: self.next_block,
            opened: self.opened,
            buffered: self.buffered,
            inserts: self.inserts,
            evictions: self.evictions,
            flushes: self.flushes,
            win_at: self.win_at,
            win_ev: self.win_ev,
            run_key_comparisons: self.run_key_comparisons,
            run_closes: self.run_closes,
            straight_pushes: self.straight_pushes,
        }
    }

    /// Initializes partition write heads (`HEAD_EMPTY`) and chain roots
    /// (`NO_BLOCK`).
    ///
    /// Per-block `next` links are write-before-read: [`T1PoolRef::link_block`]
    /// terminates every block as it joins a chain, and chain walks only visit
    /// linked blocks, so stale links in recycled storage are never observed.
    fn init_pool_metadata(&mut self) {
        let hdr_words = T1_HDR_BYTES / 8;
        for part in 0..self.geo.parts {
            self.meta_words[hdr_words + part] = HEAD_EMPTY;
            self.set_first(part, NO_BLOCK);
        }
    }

    /// Returns `(threshold, delta)` for advancing a packed write head by `rw` words.
    #[inline]
    pub(super) const fn head_step(rw: usize) -> (u64, u64) {
        let threshold = (rw as u64) << HEAD_SHIFT;
        (threshold, (rw as u64).wrapping_sub(threshold))
    }

    /// Reads the low 32-bit pool word offset from a packed write head.
    #[inline]
    pub(super) const fn head_offset(head: u64) -> usize {
        let bs = head.to_le_bytes();
        u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]]) as usize
    }

    /// Reads the high 32-bit remaining word count from a packed write head.
    #[inline]
    pub(super) const fn head_remaining(head: u64) -> usize {
        let bs = head.to_le_bytes();
        u32::from_le_bytes([bs[4], bs[5], bs[6], bs[7]]) as usize
    }

    /// Returns `(advanced_head, word_offset)` if `head` holds at least `rw` words.
    #[inline]
    pub(super) const fn advance_head(head: u64, rw: usize) -> Option<(u64, usize)> {
        let (threshold, delta) = Self::head_step(rw);
        if head >= threshold {
            Some((head.wrapping_add(delta), Self::head_offset(head)))
        } else {
            None
        }
    }

    /// Returns the last written block index of a non-empty packed write head.
    /// # Panics
    /// Panics if `head` is [`HEAD_EMPTY`], `block_words == 0`, or the block exceeds `u32::MAX`.
    #[inline]
    pub(super) fn last_block(head: u64, block_words: usize) -> u32 {
        u32::try_from((Self::head_offset(head) - 1) / block_words).expect("block fits in u32")
    }

    /// Decodes a non-empty packed write head into `(block_idx, recs_used)`.
    /// # Panics
    /// Panics if `head` is [`HEAD_EMPTY`] or `block_words`/`rw` is zero.
    #[inline]
    pub(super) fn decode_head(head: u64, block_words: usize, rw: usize) -> (u32, usize) {
        let used = (block_words - Self::head_remaining(head)) / rw;
        (Self::last_block(head, block_words), used)
    }

    /// Reads the `idx`-th packed `u32` from `words[base_word..]`.
    ///
    /// # Panics
    ///
    /// Panics if `base_word + idx / 2 >= words.len()`.
    #[inline]
    pub(crate) fn read_u32(words: &[u64], base_word: usize, idx: usize) -> u32 {
        let w = words[base_word + idx / 2];
        let bs = w.to_le_bytes();
        if idx.is_multiple_of(2) {
            u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])
        } else {
            u32::from_le_bytes([bs[4], bs[5], bs[6], bs[7]])
        }
    }

    /// Writes `val` to the `idx`-th packed `u32` slot in `words[base_word..]`,
    /// preserving the sibling 32-bit lane.
    ///
    /// # Panics
    ///
    /// Panics if `base_word + idx / 2 >= words.len()`.
    #[inline]
    pub(crate) fn write_u32(words: &mut [u64], base_word: usize, idx: usize, val: u32) {
        let w = &mut words[base_word + idx / 2];
        if idx.is_multiple_of(2) {
            *w = (*w & 0xffff_ffff_0000_0000) | u64::from(val);
        } else {
            *w = (*w & 0x0000_0000_ffff_ffff) | (u64::from(val) << 32);
        }
    }

    /// Returns the starting word offset of packed `first`/`next` chain links in
    /// `self.meta_words`.
    #[inline]
    fn chain_base_word(&self) -> usize {
        (T1_HDR_BYTES / 8) + self.geo.parts
    }

    /// Sets the head block index for partition `part`.
    ///
    /// # Panics
    ///
    /// Panics if `part >= self.geo.parts`.
    #[inline]
    fn set_first(&mut self, part: usize, block: u32) {
        let base = self.chain_base_word();
        Self::write_u32(self.meta_words, base, part, block);
    }

    /// Returns the partition index recorded for occupied table `slot`.
    ///
    /// # Panics
    ///
    /// Panics if `slot >= self.geo.cap`.
    #[inline]
    pub(super) fn part_of_slot(&self, slot: usize) -> u32 {
        Self::read_u32(self.side_words, 0, slot)
    }

    /// Records `part` as the partition owning table `slot`.
    ///
    /// # Panics
    ///
    /// Panics if `slot >= self.geo.cap`.
    #[inline]
    pub(super) fn set_part_of_slot(&mut self, slot: usize, part: u32) {
        Self::write_u32(self.side_words, 0, slot, part);
    }

    /// Returns the `idx`-th table slot index recorded in `opened_list`.
    ///
    /// # Panics
    ///
    /// Panics if `idx >= self.geo.open_cap`.
    #[inline]
    fn opened_slot(&self, idx: usize) -> u32 {
        Self::read_u32(self.side_words, self.geo.cap / 2, idx)
    }

    /// Stores `slot` at entry `idx` of `opened_list`.
    ///
    /// # Panics
    ///
    /// Panics if `idx >= self.geo.open_cap` or `self.geo.cap / 2 + idx / 2 >= self.side_words.len()`.
    #[inline]
    fn set_opened_slot(&mut self, idx: usize, slot: u32) {
        Self::write_u32(self.side_words, self.geo.cap / 2, idx, slot);
    }

    /// Appends `slot` to `opened_list` while capacity remains, otherwise marks
    /// `opened = OPENED_OVER` so drains scan the full table.
    ///
    /// # Panics
    ///
    /// Panics if `slot` or `opened + 1` exceeds `u32::MAX`.
    #[inline]
    pub(super) fn note_open(&mut self, slot: usize) {
        let n = self.opened as usize;
        if n < self.geo.open_cap {
            self.set_opened_slot(n, u32::try_from(slot).expect("slot fits in u32"));
            self.opened = u32::try_from(n + 1).expect("opened fits in u32");
        } else {
            self.opened = OPENED_OVER;
        }
    }

    /// Appends `src` (`desc.words()` words) to partition `part`'s block chain;
    /// returns `false` when the block pool is exhausted.
    pub(super) fn try_append_record(&mut self, part: u32, src: &[u64]) -> bool {
        let rw = self.desc.words();
        self.pool_ref().try_append(rw, part, src)
    }

    /// Flushes every buffered partition chain to `sink`, unlinking each block
    /// as it succeeds so retry after failure preserves exact-once delivery and
    /// polling `cancel` at partition and block transitions.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates any
    /// error returned by `sink.flush_block` immediately without losing or
    /// duplicating unlinked blocks.
    pub(super) fn flush_pool(
        &mut self,
        sink: &mut (impl BlockSink + ?Sized),
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let rw = self.desc.words();
        self.pool_ref().flush_pool(rw, sink, cancel)
    }

    /// Flushes currently buffered pool chains to `sink` without draining live
    /// table slots, polling `cancel` across partition and block transitions.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates any
    /// error returned by `sink.flush_block`.
    pub(crate) fn flush_pool_only_with_cancel(
        &mut self,
        sink: &mut (impl BlockSink + ?Sized),
        cancel: &CancellationToken,
    ) -> DataFusionResult<()> {
        self.flush_pool(sink, Some(cancel))
    }

    /// Flushes currently buffered pool chains to `sink` without draining live
    /// table slots.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `sink.flush_block`.
    #[cfg(test)]
    pub(crate) fn flush_pool_only(&mut self, sink: &mut impl BlockSink) -> DataFusionResult<()> {
        self.flush_pool(sink, None)
    }

    /// Drains all live table slots directly into partition buffers, flushing on
    /// pool exhaustion and continuing until the table is empty while polling
    /// `cancel` within every [`CANCEL_POLL_INTERVAL`] visited slots.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates any
    /// error from `sink.flush_block`.
    fn drain_all(
        &mut self,
        sink: &mut (impl BlockSink + ?Sized),
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        check_opt_cancel(cancel)?;
        if self.len == 0 {
            self.opened = 0;
            return Ok(());
        }
        let rw = self.desc.words();
        let sentinel = self.desc.sentinel();
        let use_list = self.opened != OPENED_OVER;
        let mut idx = 0_usize;
        let mut visited = 0_usize;
        let total = if use_list {
            self.opened as usize
        } else {
            self.geo.cap
        };
        while idx < total {
            if visited.is_multiple_of(CANCEL_POLL_INTERVAL) {
                check_opt_cancel(cancel)?;
            }
            visited += 1;
            let slot = if use_list {
                self.opened_slot(idx) as usize
            } else {
                idx
            };
            let off = slot * rw;
            if self.table_words[off + sentinel] == 0 {
                idx += 1;
                continue;
            }
            let part = self.part_of_slot(slot);
            if !self.append_table_slot(part, off, rw) {
                self.flush_pool(sink, cancel)?;
                continue;
            }
            self.table_words[off + sentinel] = 0;
            self.len -= 1;
            idx += 1;
        }
        self.opened = 0;
        Ok(())
    }

    /// Polls `cancel` during no-flush draining, firing an optional test trip
    /// after `drain_trip_after_polls` polls.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    #[inline]
    fn poll_drain_cancel(
        &self,
        cancel: &CancellationToken,
        polls: &mut usize,
    ) -> DataFusionResult<()> {
        let _ = polls;
        #[cfg(test)]
        {
            *polls += 1;
            if let Some(target) = self.drain_trip_after_polls
                && *polls >= target
            {
                cancel.cancel();
            }
        }
        check_cancel(cancel)
    }

    /// Attempts to drain all live table slots into `pool_words` without calling
    /// any external spill sink, polling `cancel` at entry and within every
    /// [`CANCEL_POLL_INTERVAL`] visited slots (including vacant slots).
    ///
    /// Returns `Ok(false)` if `pool_words` fills before draining completes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    fn try_drain_to_pool_no_flush(&mut self, cancel: &CancellationToken) -> DataFusionResult<bool> {
        let mut polls = 0_usize;
        self.poll_drain_cancel(cancel, &mut polls)?;
        if self.len == 0 {
            self.opened = 0;
            return Ok(true);
        }
        let rw = self.desc.words();
        let sentinel = self.desc.sentinel();
        let use_list = self.opened != OPENED_OVER;
        let total = if use_list {
            self.opened as usize
        } else {
            self.geo.cap
        };
        for idx in 0..total {
            if idx > 0 && idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                self.poll_drain_cancel(cancel, &mut polls)?;
            }
            let slot = if use_list {
                self.opened_slot(idx) as usize
            } else {
                idx
            };
            let off = slot * rw;
            if self.table_words[off + sentinel] == 0 {
                continue;
            }
            let part = self.part_of_slot(slot);
            if !self.append_table_slot(part, off, rw) {
                return Ok(false);
            }
            self.table_words[off + sentinel] = 0;
            self.len -= 1;
        }
        self.opened = 0;
        Ok(true)
    }

    /// Evaluates the strict `> 95%` observed-eviction bypass predicate once every
    /// `4 * max(cap, 1024)` inserts.
    #[inline]
    fn observe_window(&mut self) -> bool {
        let win = ADAPT_TURNS * (self.geo.cap.max(T1_MIN_SLOTS) as u64);
        if self.inserts - self.win_at < win {
            return false;
        }
        let hot = (self.evictions - self.win_ev) * 20 > win * 19;
        self.win_at = self.inserts;
        self.win_ev = self.evictions;
        hot
    }

    /// Validates `record.len() == self.desc.words()` and returns `self.desc.words()`.
    #[inline]
    fn check_record_len(&self, record: &[u64]) -> DataFusionResult<usize> {
        let rw = self.desc.words();
        if record.len() != rw {
            return Err(DataFusionError::Plan(format!(
                "record length {} does not match descriptor words {rw}",
                record.len()
            )));
        }
        Ok(rw)
    }

    /// Computes only the partition routing index without computing `full_hash`.
    #[inline]
    pub(super) fn route_part(&self, key: &[u64]) -> u32 {
        let route_hash = KeyHash::of(&key[..self.desc.route_words.min(key.len())]);
        route_hash.partition(u32::from(self.geo.pbits))
    }

    /// Inserts or folds one complete `u64` record into the phase-1 table or
    /// bypass buffers, flushing to `sink` when pool blocks run out.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `record` has the wrong word length, if
    /// floating-point accumulation overflows, if `sink` fails, or if the pool
    /// cannot accept a single record after flushing.
    pub(crate) fn push(
        &mut self,
        record: &[u64],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        self.push_cancellable(record, sink, None)
    }

    /// [`Self::push`] that polls `cancel` at every pool flush, table drain,
    /// and eviction the insert triggers, so replaying callers stop promptly.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `cancel` triggers during a flush or
    /// drain, or on any [`Self::push`] failure.
    pub(crate) fn push_cancellable(
        &mut self,
        record: &[u64],
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        self.check_record_len(record)?;
        let kw = self.desc.key_words;
        if self.is_bypass() {
            let part = self.route_part(&record[..kw]);
            return self.append_with_flush(part, record, sink, cancel);
        }
        let (route_hash, full_hash) = route_and_full(&record[..kw], self.desc.route_words);
        self.push_with_hashes(record, route_hash, full_hash, sink, cancel)
    }

    /// Internal push accepting precomputed `(route_hash, full_hash)` so run
    /// carry can reuse multiword image hashes without re-hashing; `cancel` is
    /// polled at every flush, drain, and eviction.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, float overflow, `sink`
    /// failure, or unrecoverable pool exhaustion.
    pub(super) fn push_with_hashes(
        &mut self,
        record: &[u64],
        route_hash: KeyHash,
        full_hash: KeyHash,
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let rw = self.desc.words();
        let kw = self.desc.key_words;
        let part = route_hash.partition(u32::from(self.geo.pbits));

        if self.is_bypass() {
            return self.append_with_flush(part, record, sink, cancel);
        }

        let cap = self.geo.cap;
        let cap_bits = cap.trailing_zeros();
        let mask = cap - 1;
        let home = full_hash.home(cap_bits, 0);
        let next = (home + 1) & mask;
        let sentinel = self.desc.sentinel();

        for slot in [home, next] {
            let off = slot * rw;
            if self.table_words[off + sentinel] == 0 {
                super::t1_batch::copy_t1_words(&mut self.table_words[off..off + rw], record);
                self.set_part_of_slot(slot, part);
                self.note_open(slot);
                self.len += 1;
                self.inserts += 1;
                return Ok(());
            }
            if super::t1_batch::eq_t1_words(&self.table_words[off..off + kw], &record[..kw]) {
                return fold_record(self.desc, &mut self.table_words[off..off + rw], record);
            }
        }

        if self.is_est() && self.evictions >= EST_CONFIRM_EVICTIONS && 2 * self.len >= cap {
            self.drain_all(sink, cancel)?;
            self.geo.flags = (self.geo.flags & !T1_FLAG_EST) | T1_FLAG_BYPASS;
            return self.append_with_flush(part, record, sink, cancel);
        }

        // Both home and neighbor hold other keys: evict the home occupant.
        let home_off = home * rw;
        let home_part = self.part_of_slot(home);
        self.evict_slot(home_off, home_part, sink, cancel)?;

        let can_observe =
            self.desc.bytes() <= OBSERVE_MAX_RECORD_BYTES && !self.is_est() && !self.hosted;
        self.inserts += 1;
        if can_observe && self.observe_window() {
            self.drain_all(sink, cancel)?;
            self.geo.flags |= T1_FLAG_BYPASS;
            return self.append_with_flush(part, record, sink, cancel);
        }

        super::t1_batch::copy_t1_words(&mut self.table_words[home_off..home_off + rw], record);
        self.set_part_of_slot(home, part);
        self.len += 1;
        Ok(())
    }

    /// Folds one deduplicated Round-1 `pair` directly into Round-2 `T1`
    /// without intermediate accumulator or key scratch buffers, returning
    /// [`T1PushOutcome::PoolFull`] if the in-region block pool fills.
    ///
    /// Propagates `cancel` into no-flush table draining when estimated or
    /// observed bypass triggers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `cancel` triggers during draining, if
    /// `pair` carries an out-of-bounds tag, or if a floating-point rider
    /// overflows.
    pub(crate) fn try_push_distinct_pair(
        &mut self,
        pair: &[u64],
        pair_desc: &RecordDesc,
        distinct: &DistinctDesc,
        cancel: &CancellationToken,
    ) -> DataFusionResult<T1PushOutcome> {
        let rw = self.desc.words();
        let kw = self.desc.key_words;
        let (route_hash, full_hash) = acc_key_hashes(pair, self.desc, distinct);
        let part = route_hash.partition(u32::from(self.geo.pbits));

        let acc_desc = self.desc;
        if self.is_bypass() {
            let appended = self.pool_ref().try_append_with(rw, part, |dst| {
                init_distinct_accumulator_in_place(pair, pair_desc, acc_desc, distinct, dst)
            })?;
            return Ok(T1PushOutcome::from(appended));
        }

        let cap = self.geo.cap;
        let cap_bits = cap.trailing_zeros();
        let mask = cap - 1;
        let home = full_hash.home(cap_bits, 0);
        let next = (home + 1) & mask;
        let sentinel = self.desc.sentinel();

        for slot in [home, next] {
            let off = slot * rw;
            if self.table_words[off + sentinel] == 0 {
                init_distinct_accumulator_in_place(
                    pair,
                    pair_desc,
                    self.desc,
                    distinct,
                    &mut self.table_words[off..off + rw],
                )?;
                self.set_part_of_slot(slot, part);
                self.note_open(slot);
                self.len += 1;
                self.inserts += 1;
                return Ok(T1PushOutcome::Ok);
            }
            if acc_key_eq(&self.table_words[off..off + kw], pair, self.desc, distinct) {
                fold_pair_into_distinct_accumulator(
                    pair,
                    pair_desc,
                    self.desc,
                    distinct,
                    &mut self.table_words[off..off + rw],
                )?;
                return Ok(T1PushOutcome::Ok);
            }
        }

        if self.is_est() && self.evictions >= EST_CONFIRM_EVICTIONS && 2 * self.len >= cap {
            if !self.try_drain_to_pool_no_flush(cancel)? {
                return Ok(T1PushOutcome::PoolFull);
            }
            self.geo.flags = (self.geo.flags & !T1_FLAG_EST) | T1_FLAG_BYPASS;
            let appended = self.pool_ref().try_append_with(rw, part, |dst| {
                init_distinct_accumulator_in_place(pair, pair_desc, acc_desc, distinct, dst)
            })?;
            return Ok(T1PushOutcome::from(appended));
        }

        let home_off = home * rw;
        let home_part = self.part_of_slot(home);
        if !self.try_evict_slot_no_flush(home_off, home_part) {
            return Ok(T1PushOutcome::PoolFull);
        }

        let can_observe =
            self.desc.bytes() <= OBSERVE_MAX_RECORD_BYTES && !self.is_est() && !self.hosted;
        self.inserts += 1;
        if can_observe && self.observe_window() {
            if !self.try_drain_to_pool_no_flush(cancel)? {
                return Ok(T1PushOutcome::PoolFull);
            }
            self.geo.flags |= T1_FLAG_BYPASS;
            let appended = self.pool_ref().try_append_with(rw, part, |dst| {
                init_distinct_accumulator_in_place(pair, pair_desc, acc_desc, distinct, dst)
            })?;
            return Ok(T1PushOutcome::from(appended));
        }

        init_distinct_accumulator_in_place(
            pair,
            pair_desc,
            self.desc,
            distinct,
            &mut self.table_words[home_off..home_off + rw],
        )?;
        self.set_part_of_slot(home, part);
        self.len += 1;
        Ok(T1PushOutcome::Ok)
    }

    /// Appends one already-constructed `record` directly to its group-hash
    /// partition buffer without probing `table_words` or flushing, returning
    /// [`T1PushOutcome::PoolFull`] if the in-region pool fills.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `record.len() != self.desc.words()`.
    pub(crate) fn try_append_record_no_flush(
        &mut self,
        record: &[u64],
    ) -> DataFusionResult<T1PushOutcome> {
        self.check_record_len(record)?;
        let part = self.route_part(&record[..self.desc.key_words]);
        Ok(T1PushOutcome::from(self.try_append_record(part, record)))
    }

    /// Pushes one already-constructed accumulator `record` into Round-2 `T1`
    /// without invoking an external spill sink, returning
    /// [`T1PushOutcome::PoolFull`] when the in-region pool fills.
    ///
    /// Propagates `cancel` into no-flush table draining when estimated or
    /// observed bypass triggers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `cancel` triggers during draining, if
    /// `record` mismatches `self.desc`, or if floating-point accumulation
    /// overflows.
    pub(crate) fn try_push_no_flush(
        &mut self,
        record: &[u64],
        cancel: &CancellationToken,
    ) -> DataFusionResult<T1PushOutcome> {
        let rw = self.check_record_len(record)?;
        let kw = self.desc.key_words;
        if self.is_bypass() {
            let part = self.route_part(&record[..kw]);
            return Ok(T1PushOutcome::from(self.try_append_record(part, record)));
        }
        let (route_hash, full_hash) = route_and_full(&record[..kw], self.desc.route_words);
        let part = route_hash.partition(u32::from(self.geo.pbits));

        let cap = self.geo.cap;
        let cap_bits = cap.trailing_zeros();
        let mask = cap - 1;
        let home = full_hash.home(cap_bits, 0);
        let next = (home + 1) & mask;
        let sentinel = self.desc.sentinel();

        for slot in [home, next] {
            let off = slot * rw;
            if self.table_words[off + sentinel] == 0 {
                super::t1_batch::copy_t1_words(&mut self.table_words[off..off + rw], record);
                self.set_part_of_slot(slot, part);
                self.note_open(slot);
                self.len += 1;
                self.inserts += 1;
                return Ok(T1PushOutcome::Ok);
            }
            if super::t1_batch::eq_t1_words(&self.table_words[off..off + kw], &record[..kw]) {
                fold_record(self.desc, &mut self.table_words[off..off + rw], record)?;
                return Ok(T1PushOutcome::Ok);
            }
        }

        if self.is_est() && self.evictions >= EST_CONFIRM_EVICTIONS && 2 * self.len >= cap {
            if !self.try_drain_to_pool_no_flush(cancel)? {
                return Ok(T1PushOutcome::PoolFull);
            }
            self.geo.flags = (self.geo.flags & !T1_FLAG_EST) | T1_FLAG_BYPASS;
            return Ok(T1PushOutcome::from(self.try_append_record(part, record)));
        }

        let home_off = home * rw;
        let home_part = self.part_of_slot(home);
        if !self.try_evict_slot_no_flush(home_off, home_part) {
            return Ok(T1PushOutcome::PoolFull);
        }

        let can_observe =
            self.desc.bytes() <= OBSERVE_MAX_RECORD_BYTES && !self.is_est() && !self.hosted;
        self.inserts += 1;
        if can_observe && self.observe_window() {
            if !self.try_drain_to_pool_no_flush(cancel)? {
                return Ok(T1PushOutcome::PoolFull);
            }
            self.geo.flags |= T1_FLAG_BYPASS;
            return Ok(T1PushOutcome::from(self.try_append_record(part, record)));
        }

        super::t1_batch::copy_t1_words(&mut self.table_words[home_off..home_off + rw], record);
        self.set_part_of_slot(home, part);
        self.len += 1;
        Ok(T1PushOutcome::Ok)
    }

    /// Borrows a disjoint [`T1PoolRef`] over `self`'s block pool.
    #[inline]
    pub(super) fn pool_ref(&mut self) -> T1PoolRef<'_, 'a> {
        T1PoolRef {
            geo: &self.geo,
            meta_words: self.meta_words,
            pool_words: self.pool_words,
            next_block: &mut self.next_block,
            buffered: &mut self.buffered,
            flushes: &mut self.flushes,
            _marker: std::marker::PhantomData,
        }
    }

    /// Appends table slot `off..off + rw` into `part`'s block chain without flushing.
    #[inline]
    fn append_table_slot(&mut self, part: u32, off: usize, rw: usize) -> bool {
        T1PoolRef {
            geo: &self.geo,
            meta_words: self.meta_words,
            pool_words: self.pool_words,
            next_block: &mut self.next_block,
            buffered: &mut self.buffered,
            flushes: &mut self.flushes,
            _marker: std::marker::PhantomData,
        }
        .try_append(rw, part, &self.table_words[off..off + rw])
    }

    /// Evicts slot at `off..off + rw` into `pool_words` without flushing;
    /// returns `false` if `pool_words` is full.
    fn try_evict_slot_no_flush(&mut self, off: usize, home_part: u32) -> bool {
        let rw = self.desc.words();
        if !self.append_table_slot(home_part, off, rw) {
            return false;
        }
        self.table_words[off + self.desc.sentinel()] = 0;
        self.len -= 1;
        self.evictions += 1;
        true
    }

    /// Evicts slot at `off..off + rw` directly to `home_part`'s chain, flushing
    /// and retrying once on pool exhaustion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if flushing fails or the pool remains
    /// exhausted after flushing.
    fn evict_slot(
        &mut self,
        off: usize,
        home_part: u32,
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let rw = self.desc.words();
        if !self.append_table_slot(home_part, off, rw) {
            self.flush_pool(sink, cancel)?;
            if !self.append_table_slot(home_part, off, rw) {
                return Err(DataFusionError::ResourcesExhausted(
                    "T1 block pool exhausted during eviction".to_owned(),
                ));
            }
        }
        self.table_words[off + self.desc.sentinel()] = 0;
        self.len -= 1;
        self.evictions += 1;
        Ok(())
    }

    /// Returns the words a full drain hands its sink: every live table slot
    /// plus every record buffered in the block pool.
    fn pending_words(&self) -> usize {
        let buffered = usize::try_from(self.buffered).unwrap_or(usize::MAX);
        self.len
            .saturating_add(buffered)
            .saturating_mul(self.desc.words())
    }

    /// Drains all live table slots and flushes every buffered partition chain
    /// to `sink` while polling `cancel` and keeping `self` alive so failed
    /// flushes can be retried with exact-once guarantees.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates any
    /// flush or pool-exhaustion error from draining or flushing.
    pub(crate) fn flush_and_drain_with_cancel(
        &mut self,
        sink: &mut (impl BlockSink + ?Sized),
        cancel: &CancellationToken,
    ) -> DataFusionResult<()> {
        sink.expect_words(self.pending_words());
        self.drain_all(sink, Some(cancel))?;
        self.flush_pool(sink, Some(cancel))
    }

    /// Drains all live table slots and flushes every buffered partition chain
    /// to `sink` while keeping `self` alive so failed flushes can be retried
    /// with exact-once guarantees.
    ///
    /// # Errors
    ///
    /// Propagates any flush or pool-exhaustion error from draining or flushing.
    pub(crate) fn flush_and_drain(&mut self, sink: &mut impl BlockSink) -> DataFusionResult<()> {
        sink.expect_words(self.pending_words());
        self.drain_all(sink, None)?;
        self.flush_pool(sink, None)
    }

    /// Drains all live table slots and flushes every buffered partition chain
    /// to `sink`.
    ///
    /// # Errors
    ///
    /// Propagates any flush or pool-exhaustion error from draining or flushing.
    pub(crate) fn finish(mut self, sink: &mut impl BlockSink) -> DataFusionResult<()> {
        self.flush_and_drain(sink)
    }

    /// Returns `true` when `T1` is currently in append-only bypass mode.
    #[inline]
    #[must_use]
    pub(crate) const fn is_bypass(&self) -> bool {
        (self.geo.flags & T1_FLAG_BYPASS) != 0
    }

    /// Returns `true` when `T1` is awaiting estimated-bypass confirmation.
    #[inline]
    #[must_use]
    pub(crate) const fn is_est(&self) -> bool {
        (self.geo.flags & T1_FLAG_EST) != 0
    }

    /// Returns `true` when `T1` opened in held mode (deferring initial bypass).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn is_held(&self) -> bool {
        (self.geo.flags & T1_FLAG_HOLD) != 0
    }

    /// Returns the fixed [`T1Geometry`] computed at open.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn geometry(&self) -> T1Geometry {
        self.geo
    }

    /// Returns the power-of-two table slot capacity.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn cap(&self) -> usize {
        self.geo.cap
    }

    /// Returns the number of currently occupied table slots.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    /// Returns the cumulative number of home-slot evictions from the table.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn evictions(&self) -> u64 {
        self.evictions
    }

    /// Returns the cumulative number of completed pool flushes.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn flushes(&self) -> u64 {
        self.flushes
    }

    /// Returns test count of `T1::prefetch_home` calls.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn prefetch_home_calls(&self) -> usize {
        self.prefetch_home_calls.get()
    }

    /// Configures deterministic test cancellation on the `n`-th poll (`1`-based)
    /// inside [`Self::try_drain_to_pool_no_flush`].
    #[cfg(test)]
    pub(crate) fn set_drain_trip_after_polls(&mut self, n: Option<usize>) {
        self.drain_trip_after_polls = n;
    }
}

/// Polls an optional cancellation token without allocating when absent.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is `Some` and triggered.
#[inline]
pub(super) fn check_opt_cancel(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    cancel.map_or(Ok(()), check_cancel)
}

/// Span-scoped fixed-width append writer over one [`T1`] ([`T1::writer`]).
/// Bypass mode costs one route hash, one packed head compare, `rw` stores into
/// the reserved pool slot ([`Self::push_open`]; constant-width with
/// [`Self::push_fixed`]), and one head advance; table mode stays on adaptive
/// [`T1::push_cancellable`] and re-reads bypass state after each push. Block
/// acquisition, flush, and retry run out of line in [`Self::append_cold`].
/// Records count into `T1`'s `buffered` as written: nothing is outstanding at
/// a flush, error, cancellation, or drop.
pub(crate) struct T1Writer<'w, 'a> {
    /// Table receiving every record.
    pub(super) t1: &'w mut T1<'a>,
    /// Token polled by general pushes and cold-path flushes.
    pub(super) cancel: Option<&'w CancellationToken>,
    /// Record width in words (`desc.words()`).
    pub(super) rw: usize,
    /// Leading key words hashed for partition routing.
    pub(super) route_words: usize,
    /// Partition exponent (`geo.pbits`).
    pub(super) pbits: u32,
    /// Whether `t1` is in append-only bypass mode (never reverts).
    pub(super) bypass: bool,
}

/// Validates `nblocks * block_words` fits in `u32`.
/// # Errors
/// Returns [`DataFusionError::ResourcesExhausted`] if it overflows `u32::MAX`.
fn validate_packed_pool(nblocks: usize, block_words: usize) -> DataFusionResult<()> {
    if nblocks
        .checked_mul(block_words)
        .is_none_or(|words| u32::try_from(words).is_err())
    {
        return Err(DataFusionError::ResourcesExhausted(
            "T1 pool exceeds 32-bit packed head offset".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "t1_tests.rs"]
pub(super) mod tests;
