//! Lock-free adaptive atomic-CAS contiguous-morsel scheduler over
//! [`FileScanConfig`].
//!
//! Instead of pre-materializing fixed per-worker mutex deques,
//! [`MorselScheduler`] partitions each file's existing [`FileRange`] or
//! [`VortexAccessPlan`] into fine-grained contiguous units bounded by hard file
//! edges and hands out ranges through a single atomic CAS cursor:
//!
//! 1. **Width-dependent startup claim**: computes `startup_claim_units` from
//!    total units and active worker width (`clamp(total / (4 * width), 1, 64)`)
//!    so small scans fan out immediately across all workers while large scans
//!    amortize claiming overhead.
//! 2. **Hard boundary clipping**: no claim ever crosses a file or access-plan
//!    row-range boundary.
//! 3. **Running-claim splitting**: workers using [`MorselScheduler::claim_for_worker`]
//!    publish their active `(cur, end)` window in a lock-free single-word
//!    [`AtomicU64`] slot; when the global cursor drains, idle workers
//!    atomically CAS-split the tail half `[mid..end)` of the busiest running
//!    claim with zero mutexes and zero overlap.
//!
//! Existing [`MorselScheduler::try_new_reserved`], [`MorselScheduler::pop_pilot`], and
//! [`MorselScheduler::next_for_worker`] callers remain fully compatible.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use datafusion::datasource::listing::{FileRange, PartitionedFile};
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::Result as DataFusionResult;

/// Returns the scheduled byte span of `file`: its explicit [`FileRange`] length
/// when present, otherwise its full `object_meta.size` (saturated to `usize::MAX`).
#[inline]
#[must_use]
pub(crate) fn file_scanned_bytes(file: &PartitionedFile) -> usize {
    let bytes_u64 = match &file.range {
        Some(range) if range.end >= range.start => (range.end - range.start).cast_unsigned(),
        _ => file.object_meta.size,
    };
    usize::try_from(bytes_u64).unwrap_or(usize::MAX)
}
use datafusion::physical_expr::PhysicalSortExpr;
use datafusion::scalar::ScalarValue;
use vortex_datafusion::VortexAccessPlan;

use crate::oracle::fused::memory::FusedReservation;

/// Minimum byte span for splitting a `PartitionedFile` into multiple byte-range units.
const MIN_BYTE_MORSEL_SIZE: i64 = 4 * 1024 * 1024;

/// Minimum row span for splitting a `VortexAccessPlan` row range into multiple units.
const MIN_ROW_MORSEL_SIZE: u64 = 262_144;

/// Upper bound on width-dependent startup claim size in units.
const MAX_STARTUP_CLAIM_UNITS: u64 = 64;

/// Computes the width-dependent startup claim size in atomic units:
/// `clamp(total_units / (4 * width), floor, bound.max(floor))` (about four
/// claims per worker from scan geometry alone).
#[must_use]
pub(crate) const fn startup_claim_units(
    total_units: u64,
    worker_count: usize,
    floor: u64,
    bound: u64,
) -> u64 {
    let w = if worker_count == 0 {
        1
    } else {
        worker_count as u64
    };
    let c = total_units / (4 * w);
    let hi = if bound > floor { bound } else { floor };
    if c < floor {
        floor
    } else if c > hi {
        hi
    } else {
        c
    }
}

/// One contiguous scan unit executed directly by a single worker.
#[derive(Debug, Clone)]
pub(crate) struct Morsel {
    /// Original `file_group` index (passed to `VortexSource::open_scan_batches` for metrics).
    pub(crate) group_idx: usize,
    /// `PartitionedFile` narrowed to this morsel's contiguous byte or row range.
    pub(crate) file: PartitionedFile,
}

/// Geometry of one contiguous file or row-range segment inside [`MorselScheduler`].
enum SegmentKind {
    /// Single indivisible unit (small file or selection-only `VortexAccessPlan`).
    WholeFile,
    /// Contiguous byte-range partition `[start..end)` divided into uniform `step`-byte units.
    ByteRange { start: i64, end: i64, step: i64 },
    /// Contiguous `VortexAccessPlan` row-range partition `[start..end)` divided into uniform
    /// `step`-row units (preserving any existing `selection` on `base_file`).
    RowRange { start: u64, end: u64, step: u64 },
}

/// One physical file (or row-range slice of a file) owning global unit indices
/// `[unit_start..unit_end)`.
struct ClaimSegment {
    /// Original `file_group` index for metrics attribution.
    group_idx: usize,
    /// Shared base `PartitionedFile` carrying the file-shared `ScanCache` and
    /// any original `VortexAccessPlan` selection so multi-segment files do not
    /// duplicate owned paths, partition values, or extensions across segments.
    base_file: Arc<PartitionedFile>,
    /// Inclusive first global unit index belonging to this segment.
    unit_start: u32,
    /// Exclusive upper global unit index (hard claim boundary).
    unit_end: u32,
    /// Byte/row mapping for unit indices inside `[unit_start..unit_end)`.
    kind: SegmentKind,
}

impl ClaimSegment {
    /// Materializes one contiguous [`Morsel`] covering global unit range
    /// `[lo..hi)` within `[self.unit_start..self.unit_end)`.
    fn materialize(&self, lo: u32, hi: u32) -> Morsel {
        debug_assert!(lo >= self.unit_start && lo < hi && hi <= self.unit_end);
        let rel_lo = u64::from(lo - self.unit_start);
        let rel_hi = u64::from(hi - self.unit_start);
        let mut sub_file = self.base_file.as_ref().clone();
        match self.kind {
            SegmentKind::WholeFile => {}
            SegmentKind::ByteRange { start, end, step } => {
                let lo_i64 = i64::try_from(rel_lo).unwrap_or(0);
                let hi_i64 = i64::try_from(rel_hi).unwrap_or(1);
                let byte_start = start.saturating_add(lo_i64.saturating_mul(step)).min(end);
                let byte_end = start.saturating_add(hi_i64.saturating_mul(step)).min(end);
                sub_file.range = Some(FileRange {
                    start: byte_start,
                    end: byte_end,
                });
            }
            SegmentKind::RowRange { start, end, step } => {
                let row_start = start.saturating_add(rel_lo.saturating_mul(step)).min(end);
                let row_end = start.saturating_add(rel_hi.saturating_mul(step)).min(end);
                let selection = self
                    .base_file
                    .extensions
                    .get::<VortexAccessPlan>()
                    .and_then(|p| p.selection().cloned());
                let mut sub_plan = VortexAccessPlan::default().with_row_range(row_start..row_end);
                if let Some(sel) = selection {
                    sub_plan = sub_plan.with_selection(sel);
                }
                sub_file.extensions.insert(sub_plan);
            }
        }
        Morsel {
            group_idx: self.group_idx,
            file: sub_file,
        }
    }
}

/// Lock-free active-claim slot for one worker.
///
/// Packs `(cur: u32, end: u32)` into one [`AtomicU64`] (`(cur << 32) | end`) so
/// owner unit advancement and idle-peer tail splitting linearize on a single
/// atomic CAS with zero mutexes and zero overlap.
struct ActiveClaimSlot {
    state: AtomicU64,
}

impl ActiveClaimSlot {
    /// Creates an empty (idle) active-claim slot.
    const fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
        }
    }

    /// Packs `(cur, end)` into a single 64-bit atomic word.
    #[inline]
    const fn pack(cur: u32, end: u32) -> u64 {
        ((cur as u64) << 32) | (end as u64)
    }

    /// Unpacks `(cur, end)` from a 64-bit atomic word.
    #[inline]
    const fn unpack(raw: u64) -> (u32, u32) {
        let [e0, e1, e2, e3, c0, c1, c2, c3] = raw.to_le_bytes();
        (
            u32::from_le_bytes([c0, c1, c2, c3]),
            u32::from_le_bytes([e0, e1, e2, e3]),
        )
    }

    /// Installs a freshly claimed `[lo..hi)` interval into this worker's slot.
    #[inline]
    fn install(&self, lo: u32, hi: u32) {
        self.state.store(Self::pack(lo, hi), Ordering::Release);
    }

    /// Atomically advances `cur` by up to `step` units, returning the claimed
    /// `[cur..next)` sub-range or `None` if the claim is exhausted.
    #[inline]
    fn advance(&self, step: u32) -> Option<(u32, u32)> {
        let step = step.max(1);
        loop {
            let raw = self.state.load(Ordering::Acquire);
            let (cur, end) = Self::unpack(raw);
            if cur >= end {
                return None;
            }
            let next = cur.saturating_add(step).min(end);
            if self
                .state
                .compare_exchange_weak(
                    raw,
                    Self::pack(next, end),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Some((cur, next));
            }
        }
    }

    /// Atomically splits the upper half `[mid..end)` off a running claim with
    /// at least 2 remaining units, leaving `[cur..mid)` (`>= 1` unit) for the
    /// owner.
    #[inline]
    fn try_split(&self) -> Option<(u32, u32)> {
        loop {
            let raw = self.state.load(Ordering::Acquire);
            let (cur, end) = Self::unpack(raw);
            let rem = end.saturating_sub(cur);
            if rem < 2 {
                return None;
            }
            let mid = cur + rem / 2;
            if self
                .state
                .compare_exchange_weak(
                    raw,
                    Self::pack(cur, mid),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Some((mid, end));
            }
        }
    }

    /// Returns the approximate number of remaining units in this slot.
    #[inline]
    fn remaining(&self) -> u32 {
        let (cur, end) = Self::unpack(self.state.load(Ordering::Acquire));
        end.saturating_sub(cur)
    }

    /// Clears this slot if its current active range still lies within
    /// `[claim_lo..=claim_hi]` (preventing a late drop from clearing a newer
    /// claim installed on the same slot).
    #[inline]
    fn clear_if_owned(&self, claim_lo: u32, claim_hi: u32) {
        loop {
            let raw = self.state.load(Ordering::Acquire);
            let (cur, end) = Self::unpack(raw);
            if cur >= end || cur < claim_lo || end > claim_hi {
                return;
            }
            if self
                .state
                .compare_exchange_weak(raw, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
    }
}

/// Active worker claim returned by [`MorselScheduler::claim_for_worker`].
///
/// Yields contiguous [`Morsel`] sub-ranges from its lock-free slot while
/// allowing idle peers to atomically split any unstarted tail units when the
/// global cursor drains. Dropping clears any unconsumed remainder on its slot.
pub(crate) struct RunningClaim {
    scheduler: Arc<MorselScheduler>,
    slot_idx: usize,
    seg_idx: usize,
    claim_lo: u32,
    claim_hi: u32,
}

impl RunningClaim {
    /// Atomically advances this running claim and returns the next contiguous
    /// [`Morsel`], or `None` once all units in this claim have been consumed
    /// (or split away by an idle peer).
    #[cfg(test)]
    pub(crate) fn next_morsel(&self) -> Option<Morsel> {
        let step = if self.scheduler.slots.len() <= 1 {
            u32::MAX
        } else {
            1
        };
        let (lo, hi) = self.scheduler.slots[self.slot_idx].advance(step)?;
        Some(self.scheduler.segments[self.seg_idx].materialize(lo, hi))
    }

    /// Atomically consumes all remaining unstarted units of this running claim
    /// as a single contiguous [`Morsel`] so the worker opens the file and
    /// builds one scan per claim rather than once per atomic unit.
    pub(crate) fn take_coalesced_morsel(&self) -> Option<Morsel> {
        let (lo, hi) = self.scheduler.slots[self.slot_idx].advance(u32::MAX)?;
        Some(self.scheduler.segments[self.seg_idx].materialize(lo, hi))
    }

    /// Returns the number of unstarted units currently remaining in this claim.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn remaining_units(&self) -> u32 {
        self.scheduler.slots[self.slot_idx].remaining()
    }
}

impl Drop for RunningClaim {
    fn drop(&mut self) {
        self.scheduler.slots[self.slot_idx].clear_if_owned(self.claim_lo, self.claim_hi);
    }
}

/// Lock-free adaptive atomic-CAS morsel scheduler with width-dependent startup
/// claiming, hard file-boundary clipping, and running-claim tail splitting.
pub(crate) struct MorselScheduler {
    segments: Vec<ClaimSegment>,
    total_units: u32,
    next_unit: AtomicU32,
    startup_units: u32,
    slots: Vec<ActiveClaimSlot>,
}

impl MorselScheduler {
    /// Estimates the retained scheduling-structure heap footprint (in bytes)
    /// for [`MorselScheduler`] (`segments`, `slots`, shared per-file
    /// [`Arc<PartitionedFile>`] clones with their owned path/partition/extension
    /// heap bytes and `ScanCache`, plus `worker_count` live materialized seed
    /// [`PartitionedFile`] clones, and the scheduler struct) without allocating
    /// any vectors or cloning [`PartitionedFile`]s.
    #[must_use]
    pub(crate) fn estimated_bytes(file_scan_config: &FileScanConfig, worker_count: usize) -> usize {
        let workers = worker_count.max(1);
        let (segment_count, owned_file_bytes, max_single_file_bytes) =
            count_segments_and_file_bytes(file_scan_config);
        size_of::<Self>()
            .saturating_add(segment_count.saturating_mul(size_of::<ClaimSegment>()))
            .saturating_add(workers.saturating_mul(size_of::<ActiveClaimSlot>()))
            .saturating_add(owned_file_bytes)
            .saturating_add(workers.saturating_mul(max_single_file_bytes))
    }

    /// Pre-admits the exact byte footprint of [`MorselScheduler`]'s scheduling
    /// vectors (`segments` and `slots`), shared per-file [`Arc<PartitionedFile>`]
    /// heap storage, `worker_count` live materialized seed [`PartitionedFile`]
    /// clones, plus caller-owned `extra_seed_bytes` against `reservation`
    /// BEFORE allocating or populating them, then builds the scheduler with
    /// exact pre-sized capacity.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `reservation`'s memory pool cannot admit the scheduling vectors, owned
    /// file metadata, and seed storage before allocation.
    pub(crate) fn try_new_reserved(
        file_scan_config: &FileScanConfig,
        worker_count: usize,
        extra_seed_bytes: usize,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<Self> {
        let workers = worker_count.max(1);
        let (segment_count, owned_file_bytes, max_single_file_bytes) =
            count_segments_and_file_bytes(file_scan_config);
        let scheduler_bytes = size_of::<Self>()
            .saturating_add(segment_count.saturating_mul(size_of::<ClaimSegment>()))
            .saturating_add(workers.saturating_mul(size_of::<ActiveClaimSlot>()))
            .saturating_add(owned_file_bytes)
            .saturating_add(workers.saturating_mul(max_single_file_bytes));
        let needed_bytes = scheduler_bytes.saturating_add(extra_seed_bytes);
        let target_bytes = reservation.reserved().saturating_add(needed_bytes);
        reservation.sync_exact(target_bytes)?;
        Ok(Self::build_with_capacity(
            file_scan_config,
            workers,
            segment_count,
        ))
    }

    /// Estimates the conservative peak scheduling-structure heap footprint (in
    /// bytes) for [`MorselScheduler::try_new_per_file_reserved`] (including
    /// temporary split-range coalescing workspace when any entry carries a byte
    /// [`FileRange`]) without allocating any vectors or cloning
    /// [`PartitionedFile`]s.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn estimated_per_file_bytes(
        file_scan_config: &FileScanConfig,
        worker_count: usize,
    ) -> usize {
        let workers = worker_count.max(1);
        let (
            file_count,
            max_segment_count,
            owned_file_bytes,
            max_single_file_bytes,
            any_split_range,
        ) = count_per_file_raw_bytes(file_scan_config);
        let retained = size_of::<Self>()
            .saturating_add(max_segment_count.saturating_mul(size_of::<ClaimSegment>()))
            .saturating_add(workers.saturating_mul(size_of::<ActiveClaimSlot>()))
            .saturating_add(owned_file_bytes)
            .saturating_add(workers.saturating_mul(max_single_file_bytes));
        let workspace = if any_split_range {
            coalesce_workspace_bytes(file_count)
        } else {
            0
        };
        retained.saturating_add(workspace)
    }

    /// Pre-admits scheduling vectors, shared per-file [`Arc<PartitionedFile>`]
    /// heap storage, temporary split-range coalescing workspace, and caller
    /// `extra_seed_bytes` against `reservation` BEFORE allocating, then builds
    /// a per-file coalesced [`MorselScheduler`] and reconciles `reservation`
    /// down to the retained footprint once coalescing finishes.
    ///
    /// Contiguous or overlapping byte [`FileRange`] slices of the same physical
    /// file coalesce into a single physical file entry, while disconnected byte
    /// ranges or explicit [`VortexAccessPlan`] range selections are preserved
    /// verbatim. When `worker_count >= 2` and the coalesced file count is not
    /// an exact multiple of `worker_count` (including `0 < num_files < worker_count`),
    /// the first `(num_files / worker_count) * worker_count` files remain
    /// indivisible [`SegmentKind::WholeFile`] units and the remaining tail
    /// files are split into `ceil(worker_count / tail_files)` intra-file
    /// byte-range or row-range sub-morsels so all workers stay saturated during
    /// the final scan wave.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `reservation`'s memory pool cannot admit the scheduling vectors,
    /// temporary coalescing workspace, owned file metadata, and seed storage
    /// before allocation.
    pub(crate) fn try_new_per_file_reserved(
        file_scan_config: &FileScanConfig,
        worker_count: usize,
        extra_seed_bytes: usize,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<Self> {
        let workers = worker_count.max(1);
        let (
            raw_file_count,
            max_segment_count,
            raw_owned_bytes,
            max_single_file_bytes,
            any_split_range,
        ) = count_per_file_raw_bytes(file_scan_config);
        let base_reserved = reservation.reserved();
        let scheduler_bytes = size_of::<Self>()
            .saturating_add(max_segment_count.saturating_mul(size_of::<ClaimSegment>()))
            .saturating_add(workers.saturating_mul(size_of::<ActiveClaimSlot>()))
            .saturating_add(raw_owned_bytes)
            .saturating_add(workers.saturating_mul(max_single_file_bytes));
        let workspace_bytes = if any_split_range {
            coalesce_workspace_bytes(raw_file_count)
        } else {
            0
        };
        let retained_bytes = scheduler_bytes.saturating_add(extra_seed_bytes);
        let peak_bytes = base_reserved
            .saturating_add(retained_bytes)
            .saturating_add(workspace_bytes);
        reservation.sync_exact(peak_bytes)?;
        let sched = Self::build_per_file_with_capacity(
            file_scan_config,
            workers,
            raw_file_count,
            max_segment_count,
            any_split_range,
        );
        if workspace_bytes > 0 {
            let settled_bytes = base_reserved.saturating_add(retained_bytes);
            let _ = reservation.sync_exact(settled_bytes);
        }
        Ok(sched)
    }

    /// Builds a [`MorselScheduler`] for `worker_count` workers from
    /// `file_scan_config` without pre-admitting memory against a
    /// [`FusedReservation`].
    ///
    /// Restricted to unit tests; production callers must use
    /// [`MorselScheduler::try_new_reserved`] so scheduling vectors are
    /// pre-admitted against the query `MemoryPool` before allocation.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(file_scan_config: &FileScanConfig, worker_count: usize) -> Self {
        let workers = worker_count.max(1);
        let (segment_count, _, _) = count_segments_and_file_bytes(file_scan_config);
        Self::build_with_capacity(file_scan_config, workers, segment_count)
    }

    /// Populates `segments` and `slots` with exact pre-computed capacities.
    fn build_with_capacity(
        file_scan_config: &FileScanConfig,
        workers: usize,
        segment_count: usize,
    ) -> Self {
        let mut segments = Vec::with_capacity(segment_count);
        let mut total_units = 0_u32;

        for (group_idx, fg) in file_scan_config.file_groups.iter().enumerate() {
            for file in fg.files() {
                push_file_segments(group_idx, file, &mut segments, &mut total_units);
            }
        }

        let startup =
            startup_claim_units(u64::from(total_units), workers, 1, MAX_STARTUP_CLAIM_UNITS);
        let startup_units = u32::try_from(startup).unwrap_or(1).max(1);
        let mut slots = Vec::with_capacity(workers);
        slots.resize_with(workers, ActiveClaimSlot::new);

        Self {
            segments,
            total_units,
            next_unit: AtomicU32::new(0),
            startup_units,
            slots,
        }
    }

    /// Populates [`SegmentKind::WholeFile`] segments for coalesced physical
    /// files and splits any remainder tail files (`whole_files..num_files`)
    /// into intra-file sub-morsels when `workers >= 2` and
    /// `num_files % workers != 0`.
    fn build_per_file_with_capacity(
        file_scan_config: &FileScanConfig,
        workers: usize,
        raw_file_count: usize,
        max_segment_count: usize,
        any_split_range: bool,
    ) -> Self {
        let mut segments = Vec::with_capacity(max_segment_count);
        let mut total_units = 0_u32;

        if any_split_range {
            let mut entries: Vec<(usize, &PartitionedFile)> = Vec::with_capacity(raw_file_count);
            for (group_idx, fg) in file_scan_config.file_groups.iter().enumerate() {
                for file in fg.files() {
                    entries.push((group_idx, file));
                }
            }
            let mut ranged_by_path: HashMap<&str, Vec<usize>> = HashMap::new();
            for (idx, (_, file)) in entries.iter().enumerate() {
                if file.range.is_some() && file.extensions.get::<VortexAccessPlan>().is_none() {
                    ranged_by_path
                        .entry(file.object_meta.location.as_ref())
                        .or_default()
                        .push(idx);
                }
            }
            let mut consumed = vec![false; entries.len()];
            for (idx, &(group_idx, file)) in entries.iter().enumerate() {
                if consumed[idx] {
                    continue;
                }
                if file.range.is_some()
                    && file.extensions.get::<VortexAccessPlan>().is_none()
                    && let Some(indices) = ranged_by_path.get(file.object_meta.location.as_ref())
                    && indices.len() > 1
                {
                    let file_size = file.object_meta.size;
                    let size_i64 = i64::try_from(file_size).unwrap_or(i64::MAX);
                    let mut ranges: Vec<(i64, i64)> = Vec::with_capacity(indices.len());
                    let mut eligible_indices: Vec<usize> = Vec::with_capacity(indices.len());
                    for &entry_idx in indices {
                        if consumed[entry_idx] {
                            continue;
                        }
                        let candidate = entries[entry_idx].1;
                        if candidate.object_meta.size == file_size
                            && candidate.partition_values == file.partition_values
                            && let Some(ref r) = candidate.range
                        {
                            let s = r.start.max(0);
                            let e = r.end.min(size_i64);
                            if e > s {
                                ranges.push((s, e));
                            }
                            eligible_indices.push(entry_idx);
                        }
                    }
                    if eligible_indices.len() > 1 {
                        for entry_idx in eligible_indices {
                            consumed[entry_idx] = true;
                        }
                        ranges.sort_unstable();
                        let mut merged: Vec<(i64, i64)> = Vec::with_capacity(ranges.len());
                        for (s, e) in ranges {
                            if let Some(last) = merged.last_mut()
                                && s <= last.1
                            {
                                last.1 = last.1.max(e);
                            } else {
                                merged.push((s, e));
                            }
                        }
                        for (s, e) in merged {
                            let mut coalesced = file.clone();
                            coalesced.range = if s == 0 && e == size_i64 {
                                None
                            } else {
                                Some(FileRange { start: s, end: e })
                            };
                            push_whole_file_segment(
                                group_idx,
                                coalesced,
                                &mut segments,
                                &mut total_units,
                            );
                        }
                        continue;
                    }
                }
                consumed[idx] = true;
                push_whole_file_segment(group_idx, file.clone(), &mut segments, &mut total_units);
            }
        } else {
            for (group_idx, fg) in file_scan_config.file_groups.iter().enumerate() {
                for file in fg.files() {
                    push_whole_file_segment(
                        group_idx,
                        file.clone(),
                        &mut segments,
                        &mut total_units,
                    );
                }
            }
        }

        let num_files = segments.len();
        if workers >= 2 && num_files > 0 && !num_files.is_multiple_of(workers) {
            let whole_files = (num_files / workers) * workers;
            let tail_files = num_files - whole_files;
            let target_slices = workers.div_ceil(tail_files);
            split_tail_segments(&mut segments, whole_files, target_slices, &mut total_units);
        }

        let mut slots = Vec::with_capacity(workers);
        slots.resize_with(workers, ActiveClaimSlot::new);

        Self {
            segments,
            total_units,
            next_unit: AtomicU32::new(0),
            startup_units: 1,
            slots,
        }
    }

    /// Returns the width-dependent startup claim size in atomic units.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn startup_claim_size(&self) -> u32 {
        self.startup_units
    }

    /// Returns the total number of atomic units across all segments.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn total_units(&self) -> u32 {
        self.total_units
    }

    /// Locates the segment owning global unit index `unit` in `O(log segments)`.
    #[inline]
    fn segment_for_unit(&self, unit: u32) -> Option<usize> {
        let idx = self.segments.partition_point(|s| s.unit_end <= unit);
        (idx < self.segments.len()).then_some(idx)
    }

    /// Atomically claims up to `max_units` contiguous units from the global
    /// cursor, clipped to the owning segment's hard boundary.
    fn claim_from_cursor(&self, max_units: u32) -> Option<(usize, u32, u32)> {
        let step = max_units.max(1);
        loop {
            let lo = self.next_unit.load(Ordering::Acquire);
            if lo >= self.total_units {
                return None;
            }
            let seg_idx = self.segment_for_unit(lo)?;
            let seg_end = self.segments[seg_idx].unit_end;
            let hi = lo.saturating_add(step).min(seg_end);
            if self
                .next_unit
                .compare_exchange_weak(lo, hi, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some((seg_idx, lo, hi));
            }
        }
    }

    /// Attempts to atomically split the tail half of the busiest active peer
    /// claim (`remaining >= 2`) for `thief_slot`.
    fn try_split_running(&self, thief_slot: usize) -> Option<(usize, u32, u32)> {
        let n = self.slots.len();
        if n <= 1 {
            return None;
        }
        let mut best: Option<(usize, u32)> = None;
        for offset in 1..n {
            let victim = (thief_slot + offset) % n;
            let rem = self.slots[victim].remaining();
            if rem >= 2 && rem > best.map_or(0, |(_, br)| br) {
                best = Some((victim, rem));
            }
        }
        if let Some((victim, _)) = best
            && let Some((lo, hi)) = self.slots[victim].try_split()
        {
            let seg_idx = self.segment_for_unit(lo)?;
            return Some((seg_idx, lo, hi));
        }
        for offset in 1..n {
            let victim = (thief_slot + offset) % n;
            if self.slots[victim].remaining() < 2 {
                continue;
            }
            if let Some((lo, hi)) = self.slots[victim].try_split() {
                let seg_idx = self.segment_for_unit(lo)?;
                return Some((seg_idx, lo, hi));
            }
        }
        None
    }

    /// Pops one small pilot morsel (1 atomic unit) via lock-free CAS (used by
    /// the unordered-LIMIT pilot before launching all workers).
    pub(crate) fn pop_pilot(&self) -> Option<Morsel> {
        let (seg_idx, lo, hi) = self.claim_from_cursor(1)?;
        Some(self.segments[seg_idx].materialize(lo, hi))
    }

    /// Claims the next contiguous [`Morsel`] for `worker_idx` via lock-free
    /// atomic CAS (using the width-dependent startup claim size clipped to file
    /// boundaries, or splitting a running peer claim if the global cursor is
    /// exhausted).
    pub(crate) fn next_for_worker(&self, worker_idx: usize) -> Option<Morsel> {
        let slot_idx = worker_idx % self.slots.len();
        let (seg_idx, lo, hi) = self
            .claim_from_cursor(self.startup_units)
            .or_else(|| self.try_split_running(slot_idx))?;
        Some(self.segments[seg_idx].materialize(lo, hi))
    }

    /// Claims a splittable [`RunningClaim`] for `worker_idx` via lock-free
    /// atomic CAS (width-dependent startup claim from the global cursor, or
    /// tail-splitting the busiest running peer claim once the cursor drains).
    pub(crate) fn claim_for_worker(self: &Arc<Self>, worker_idx: usize) -> Option<RunningClaim> {
        let slot_idx = worker_idx % self.slots.len();
        let (seg_idx, lo, hi) = self
            .claim_from_cursor(self.startup_units)
            .or_else(|| self.try_split_running(slot_idx))?;
        self.slots[slot_idx].install(lo, hi);
        Some(RunningClaim {
            scheduler: Arc::clone(self),
            slot_idx,
            seg_idx,
            claim_lo: lo,
            claim_hi: hi,
        })
    }
}

/// Estimates the retained heap footprint (in bytes) of one shared
/// [`Arc<PartitionedFile>`] clone created by [`push_file_segments`] without
/// allocating.
///
/// Accounts for the `Arc` inner allocation (`PartitionedFile` plus strong/weak
/// reference counts), owned `ObjectMeta` strings (`location`, `e_tag`,
/// `version`), `partition_values` vector and scalar heap bytes, optional
/// `ordering` vector backing bytes, the cloned `extensions` map backing table,
/// and the per-file `Arc<ScanCache>` inserted into `extensions`.
fn partitioned_file_heap_bytes(file: &PartitionedFile) -> usize {
    const ARC_REFCOUNT_BYTES: usize = 2 * size_of::<usize>();
    const EXT_ENTRY_BYTES: usize =
        size_of::<(TypeId, Arc<dyn Any + Send + Sync>)>().saturating_add(1);
    const SCAN_CACHE_ARC_BYTES: usize =
        size_of::<vortex::layout::scan::v2::ScanCache>().saturating_add(ARC_REFCOUNT_BYTES);

    let arc_file_bytes = size_of::<PartitionedFile>().saturating_add(ARC_REFCOUNT_BYTES);
    let path_bytes = file.object_meta.location.as_ref().len();
    let e_tag_bytes = file.object_meta.e_tag.as_ref().map_or(0, String::len);
    let version_bytes = file.object_meta.version.as_ref().map_or(0, String::len);
    let partition_bytes: usize = file
        .partition_values
        .iter()
        .map(ScalarValue::size)
        .fold(0_usize, usize::saturating_add);
    let ordering_bytes = file
        .ordering
        .as_ref()
        .map_or(0, |o| o.len().saturating_mul(size_of::<PhysicalSortExpr>()));
    let ext_entries = file.extensions.len().saturating_add(1);
    let ext_buckets = ext_entries
        .checked_next_power_of_two()
        .unwrap_or(ext_entries)
        .max(4);
    let ext_map_bytes = ext_buckets.saturating_mul(EXT_ENTRY_BYTES);

    arc_file_bytes
        .saturating_add(path_bytes)
        .saturating_add(e_tag_bytes)
        .saturating_add(version_bytes)
        .saturating_add(partition_bytes)
        .saturating_add(ordering_bytes)
        .saturating_add(ext_map_bytes)
        .saturating_add(SCAN_CACHE_ARC_BYTES)
}

/// Estimates conservative temporary workspace bytes allocated during
/// split-range coalescing (`entries`, `ranged_by_path` map + index vectors,
/// `consumed` flags, and per-file range-merging vectors).
#[inline]
const fn coalesce_workspace_bytes(raw_file_count: usize) -> usize {
    let entries_bytes = raw_file_count.saturating_mul(size_of::<(usize, &PartitionedFile)>());
    let doubled = raw_file_count.saturating_mul(2);
    let map_buckets = if doubled < 4 { 4 } else { doubled };
    let map_bytes = map_buckets
        .saturating_mul(size_of::<(&str, Vec<usize>)>().saturating_add(1))
        .saturating_add(raw_file_count.saturating_mul(size_of::<usize>()));
    let consumed_bytes = raw_file_count.saturating_mul(size_of::<bool>());
    let merge_vecs_bytes = raw_file_count.saturating_mul(
        size_of::<(i64, i64)>()
            .saturating_mul(2)
            .saturating_add(size_of::<usize>()),
    );
    entries_bytes
        .saturating_add(map_bytes)
        .saturating_add(consumed_bytes)
        .saturating_add(merge_vecs_bytes)
}

/// Counts raw input file entries, maximum post-tail-split segment count, owned
/// heap bytes, max single-file heap bytes, and whether any entry carries a byte
/// [`FileRange`] without allocating.
fn count_per_file_raw_bytes(
    file_scan_config: &FileScanConfig,
) -> (usize, usize, usize, usize, bool) {
    let mut file_count = 0_usize;
    let mut max_segment_count = 0_usize;
    let mut owned_file_bytes = 0_usize;
    let mut max_single_file_bytes = 0_usize;
    let mut any_split_range = false;
    for fg in &file_scan_config.file_groups {
        for file in fg.files() {
            let file_bytes = partitioned_file_heap_bytes(file);
            let file_max_segments = file
                .extensions
                .get::<VortexAccessPlan>()
                .and_then(VortexAccessPlan::row_ranges)
                .map_or(1, |ranges| ranges.len().max(1));
            file_count = file_count.saturating_add(1);
            max_segment_count = max_segment_count.saturating_add(file_max_segments);
            owned_file_bytes = owned_file_bytes.saturating_add(file_bytes);
            max_single_file_bytes = max_single_file_bytes.max(file_bytes);
            if file.range.is_some() && file.extensions.get::<VortexAccessPlan>().is_none() {
                any_split_range = true;
            }
        }
    }
    (
        file_count,
        max_segment_count,
        owned_file_bytes,
        max_single_file_bytes,
        any_split_range,
    )
}

/// Splits the remainder tail files in `segments[whole_files..]` into
/// `target_slices` intra-file byte-range or [`VortexAccessPlan`] row-range
/// sub-morsels so all workers remain saturated during the final scan wave while
/// keeping `segments[..whole_files]` as indivisible [`SegmentKind::WholeFile`]
/// units.
fn split_tail_segments(
    segments: &mut Vec<ClaimSegment>,
    whole_files: usize,
    target_slices: usize,
    total_units: &mut u32,
) {
    if target_slices <= 1 || whole_files >= segments.len() {
        return;
    }
    let mut cursor = segments[whole_files].unit_start;
    let mut idx = whole_files;
    while idx < segments.len() {
        let group_idx = segments[idx].group_idx;
        let base_file = Arc::clone(&segments[idx].base_file);

        if let Some(plan) = base_file.extensions.get::<VortexAccessPlan>() {
            if let Some(row_ranges) = plan.row_ranges() {
                let non_empty_count = row_ranges.iter().filter(|r| r.end > r.start).count();
                if non_empty_count > 0 {
                    let slices_per_range = target_slices.div_ceil(non_empty_count).max(1);
                    let mut inserted = 0_usize;
                    for range in row_ranges {
                        let total_rows = range.end.saturating_sub(range.start);
                        if total_rows == 0 {
                            continue;
                        }
                        let avail = u32::MAX.saturating_sub(cursor);
                        if avail == 0 {
                            break;
                        }
                        let max_row_slices = if total_rows < MIN_ROW_MORSEL_SIZE * 2 {
                            1
                        } else {
                            (total_rows / MIN_ROW_MORSEL_SIZE).max(1)
                        };
                        let desired = u64::try_from(slices_per_range).unwrap_or(u64::MAX).max(1);
                        let clamped = desired.min(max_row_slices);
                        let step = total_rows.div_ceil(clamped).max(1);
                        let raw_units = total_rows.div_ceil(step).max(1);
                        let unit_count = u32::try_from(raw_units).unwrap_or(avail).clamp(1, avail);
                        let unit_start = cursor;
                        let unit_end = cursor.saturating_add(unit_count);
                        cursor = unit_end;
                        let seg = ClaimSegment {
                            group_idx,
                            base_file: Arc::clone(&base_file),
                            unit_start,
                            unit_end,
                            kind: SegmentKind::RowRange {
                                start: range.start,
                                end: range.end,
                                step,
                            },
                        };
                        if inserted == 0 {
                            segments[idx] = seg;
                        } else {
                            segments.insert(idx + inserted, seg);
                        }
                        inserted += 1;
                    }
                    if inserted > 0 {
                        idx += inserted;
                        continue;
                    }
                }
            }
            if plan.selection().is_some() {
                let Some(unit_end) = cursor.checked_add(1) else {
                    segments.truncate(idx);
                    break;
                };
                segments[idx].unit_start = cursor;
                segments[idx].unit_end = unit_end;
                segments[idx].kind = SegmentKind::WholeFile;
                cursor = unit_end;
                idx += 1;
                continue;
            }
        }

        let file_size = i64::try_from(base_file.object_meta.size).unwrap_or(0);
        let (start, end) = match &base_file.range {
            Some(r) => (r.start.max(0), r.end.min(file_size)),
            None => (0, file_size),
        };
        let span = end.saturating_sub(start);
        let avail = u32::MAX.saturating_sub(cursor);
        if avail == 0 {
            segments.truncate(idx);
            break;
        }
        if span < MIN_BYTE_MORSEL_SIZE * 2 {
            let unit_start = cursor;
            let unit_end = cursor.saturating_add(1);
            cursor = unit_end;
            segments[idx].unit_start = unit_start;
            segments[idx].unit_end = unit_end;
            segments[idx].kind = SegmentKind::WholeFile;
            idx += 1;
            continue;
        }

        let span_u64 = span.cast_unsigned();
        let max_byte_slices = (span_u64 / MIN_BYTE_MORSEL_SIZE.cast_unsigned()).max(1);
        let desired = u64::try_from(target_slices).unwrap_or(u64::MAX).max(1);
        let clamped = desired.min(max_byte_slices);
        let step_u64 = span_u64.div_ceil(clamped).max(1);
        let raw_units = span_u64.div_ceil(step_u64).max(1);
        let step = i64::try_from(step_u64).unwrap_or(i64::MAX);
        let unit_count = u32::try_from(raw_units).unwrap_or(avail).clamp(1, avail);
        let unit_start = cursor;
        let unit_end = cursor.saturating_add(unit_count);
        cursor = unit_end;
        segments[idx].unit_start = unit_start;
        segments[idx].unit_end = unit_end;
        segments[idx].kind = if unit_count > 1 {
            SegmentKind::ByteRange { start, end, step }
        } else {
            SegmentKind::WholeFile
        };
        idx += 1;
    }
    *total_units = cursor;
}

/// Appends one indivisible [`SegmentKind::WholeFile`] segment for `file` with a
/// fresh query-scoped `ScanCache`.
fn push_whole_file_segment(
    group_idx: usize,
    mut file: PartitionedFile,
    segments: &mut Vec<ClaimSegment>,
    total_units: &mut u32,
) {
    let Some(unit_end) = total_units.checked_add(1) else {
        return;
    };
    let unit_start = *total_units;
    *total_units = unit_end;
    let scan_cache = vortex::layout::scan::v2::ScanCache::default();
    file.extensions.insert(scan_cache);
    segments.push(ClaimSegment {
        group_idx,
        base_file: Arc::new(file),
        unit_start,
        unit_end,
        kind: SegmentKind::WholeFile,
    });
}

/// Counts the exact number of [`ClaimSegment`] entries and total retained
/// shared-file heap bytes that [`push_file_segments`] will allocate for
/// `file_scan_config` without allocating.
fn count_segments_and_file_bytes(file_scan_config: &FileScanConfig) -> (usize, usize, usize) {
    let mut total_units = 0_u32;
    let mut segment_count = 0_usize;
    let mut owned_file_bytes = 0_usize;
    let mut max_single_file_bytes = 0_usize;
    for fg in &file_scan_config.file_groups {
        for file in fg.files() {
            let file_segments = count_file_segments(file, &mut total_units);
            if file_segments > 0 {
                let file_bytes = partitioned_file_heap_bytes(file);
                segment_count = segment_count.saturating_add(file_segments);
                owned_file_bytes = owned_file_bytes.saturating_add(file_bytes);
                max_single_file_bytes = max_single_file_bytes.max(file_bytes);
            }
        }
    }
    (segment_count, owned_file_bytes, max_single_file_bytes)
}

/// Counts the exact number of [`ClaimSegment`] entries for one `file`,
/// advancing `total_units` identically to [`push_file_segments`] without
/// allocating.
fn count_file_segments(file: &PartitionedFile, total_units: &mut u32) -> usize {
    if let Some(plan) = file.extensions.get::<VortexAccessPlan>() {
        if let Some(row_ranges) = plan.row_ranges() {
            let mut count = 0_usize;
            for range in row_ranges {
                let total_rows = range.end.saturating_sub(range.start);
                if total_rows == 0 {
                    continue;
                }
                let avail = u32::MAX.saturating_sub(*total_units);
                if avail == 0 {
                    return count;
                }
                let raw_units = (total_rows / MIN_ROW_MORSEL_SIZE).max(1);
                let unit_count = u32::try_from(raw_units).unwrap_or(avail).clamp(1, avail);
                *total_units = total_units.saturating_add(unit_count);
                count = count.saturating_add(1);
            }
            return count;
        }
        if plan.selection().is_some() {
            let Some(unit_end) = total_units.checked_add(1) else {
                return 0;
            };
            *total_units = unit_end;
            return 1;
        }
    }

    let file_size = i64::try_from(file.object_meta.size).unwrap_or(0);
    let (start, end) = match &file.range {
        Some(r) => (r.start.max(0), r.end.min(file_size)),
        None => (0, file_size),
    };
    let span = end.saturating_sub(start);
    if span < MIN_BYTE_MORSEL_SIZE * 2 {
        let Some(unit_end) = total_units.checked_add(1) else {
            return 0;
        };
        *total_units = unit_end;
        return 1;
    }

    let avail = u32::MAX.saturating_sub(*total_units);
    if avail == 0 {
        return 0;
    }
    let raw_units = (span / MIN_BYTE_MORSEL_SIZE).max(1);
    let unit_count = u32::try_from(raw_units).unwrap_or(avail).clamp(1, avail);
    *total_units = total_units.saturating_add(unit_count);
    1
}

/// Appends one or more [`ClaimSegment`] entries for `file`, preserving any
/// existing [`FileRange`] and [`VortexAccessPlan`] and attaching one
/// query-scoped `ScanCache` shared across all claims of that file.
fn push_file_segments(
    group_idx: usize,
    file: &PartitionedFile,
    segments: &mut Vec<ClaimSegment>,
    total_units: &mut u32,
) {
    let mut probe_units = *total_units;
    if count_file_segments(file, &mut probe_units) == 0 {
        return;
    }

    let scan_cache = vortex::layout::scan::v2::ScanCache::default();
    let mut base_file = file.clone();
    base_file.extensions.insert(scan_cache);
    let base_file = Arc::new(base_file);

    if let Some(plan) = file.extensions.get::<VortexAccessPlan>() {
        if let Some(row_ranges) = plan.row_ranges() {
            for range in row_ranges {
                let total_rows = range.end.saturating_sub(range.start);
                if total_rows == 0 {
                    continue;
                }
                let avail = u32::MAX.saturating_sub(*total_units);
                if avail == 0 {
                    return;
                }
                let raw_units = (total_rows / MIN_ROW_MORSEL_SIZE).max(1);
                let unit_count = u32::try_from(raw_units).unwrap_or(avail).clamp(1, avail);
                let step = total_rows.div_ceil(u64::from(unit_count));
                let unit_start = *total_units;
                let unit_end = unit_start.saturating_add(unit_count);
                *total_units = unit_end;
                segments.push(ClaimSegment {
                    group_idx,
                    base_file: Arc::clone(&base_file),
                    unit_start,
                    unit_end,
                    kind: SegmentKind::RowRange {
                        start: range.start,
                        end: range.end,
                        step,
                    },
                });
            }
            return;
        }
        if plan.selection().is_some() {
            let Some(unit_end) = total_units.checked_add(1) else {
                return;
            };
            let unit_start = *total_units;
            *total_units = unit_end;
            segments.push(ClaimSegment {
                group_idx,
                base_file,
                unit_start,
                unit_end,
                kind: SegmentKind::WholeFile,
            });
            return;
        }
    }

    let file_size = i64::try_from(file.object_meta.size).unwrap_or(0);
    let (start, end) = match &file.range {
        Some(r) => (r.start.max(0), r.end.min(file_size)),
        None => (0, file_size),
    };
    let span = end.saturating_sub(start);
    if span < MIN_BYTE_MORSEL_SIZE * 2 {
        let Some(unit_end) = total_units.checked_add(1) else {
            return;
        };
        let unit_start = *total_units;
        *total_units = unit_end;
        segments.push(ClaimSegment {
            group_idx,
            base_file,
            unit_start,
            unit_end,
            kind: SegmentKind::WholeFile,
        });
        return;
    }

    let avail = u32::MAX.saturating_sub(*total_units);
    if avail == 0 {
        return;
    }
    let raw_units = (span / MIN_BYTE_MORSEL_SIZE).max(1);
    let unit_count = u32::try_from(raw_units).unwrap_or(avail).clamp(1, avail);
    let units_i64 = i64::from(unit_count);
    let step = (span + units_i64 - 1) / units_i64;
    let unit_start = *total_units;
    let unit_end = unit_start.saturating_add(unit_count);
    *total_units = unit_end;
    segments.push(ClaimSegment {
        group_idx,
        base_file,
        unit_start,
        unit_end,
        kind: SegmentKind::ByteRange { start, end, step },
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use vortex_datafusion::VortexSource;

    use super::*;
    use crate::oracle::vortex_scan::oracle_vortex_session;

    /// Verifies that a single large file is NOT capped at 16 morsels when
    /// `worker_count = 32`, saturating all 32 workers while preserving exact
    /// contiguous byte-range coverage with zero gaps or overlaps.
    ///
    /// # Panics
    ///
    /// Panics if fewer than 32 workers receive initial work or if byte ranges
    /// fail to tile the file contiguously.
    #[test]
    fn single_large_file_exceeds_sixteen_morsels_for_thirty_two_workers() {
        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
        let source = Arc::new(VortexSource::new(
            Arc::clone(&schema).into(),
            oracle_vortex_session(),
        ));
        let file_size: u64 = 1024 * 1024 * 1024; // 1 GiB
        let cfg = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://morsel-32c").expect("parse url"),
            source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
            "large.vortex",
            file_size,
        )])])
        .build();

        let scheduler = MorselScheduler::new(&cfg, 32);
        let mut ranges: Vec<(i64, i64)> = Vec::new();
        for w in 0..32 {
            let seed = scheduler
                .next_for_worker(w)
                .expect("every 32c worker must receive an initial morsel");
            let r = seed.file.range.expect("byte range set");
            ranges.push((r.start, r.end));
        }
        while let Some(m) = scheduler.next_for_worker(0) {
            let r = m.file.range.expect("byte range set");
            ranges.push((r.start, r.end));
        }
        assert!(
            ranges.len() >= 32,
            "expected >= 32 morsels for 1 GiB file on 32 workers, got {}",
            ranges.len()
        );
        ranges.sort_unstable_by_key(|(s, _)| *s);
        assert_eq!(ranges[0].0, 0);
        for pair in ranges.windows(2) {
            assert_eq!(pair[0].1, pair[1].0, "byte ranges must be contiguous");
        }
        assert_eq!(
            ranges.last().expect("non-empty").1,
            i64::try_from(file_size).expect("fits i64")
        );
    }

    /// Verifies width-dependent [`startup_claim_units`] scaling across worker
    /// widths and hard file-boundary clipping (no claim crosses a file edge).
    ///
    /// # Panics
    ///
    /// Panics if startup claim sizes do not scale inversely with width or if
    /// any claim spans across file boundaries.
    #[test]
    fn startup_claim_units_scales_with_worker_width_and_clips_file_boundaries() {
        assert_eq!(startup_claim_units(256, 1, 1, 64), 64);
        assert_eq!(startup_claim_units(256, 4, 1, 64), 16);
        assert_eq!(startup_claim_units(256, 16, 1, 64), 4);
        assert_eq!(startup_claim_units(256, 32, 1, 64), 2);
        assert_eq!(startup_claim_units(8, 8, 1, 64), 1);

        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
        let source = Arc::new(VortexSource::new(
            Arc::clone(&schema).into(),
            oracle_vortex_session(),
        ));
        let file_a = 64 * 1024 * 1024; // 64 MiB -> 16 units
        let file_b = 64 * 1024 * 1024; // 64 MiB -> 16 units
        let cfg = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://morsel-bounds").expect("parse url"),
            source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![
            PartitionedFile::new("a.vortex", file_a),
            PartitionedFile::new("b.vortex", file_b),
        ])])
        .build();

        let scheduler = MorselScheduler::new(&cfg, 2);
        assert_eq!(scheduler.total_units(), 32);
        assert_eq!(scheduler.startup_claim_size(), 4);

        let mut a_ranges = Vec::new();
        let mut b_ranges = Vec::new();
        while let Some(m) = scheduler.next_for_worker(0) {
            let r = m.file.range.expect("byte range set");
            match m.file.object_meta.location.as_ref() {
                "a.vortex" => a_ranges.push((r.start, r.end)),
                "b.vortex" => b_ranges.push((r.start, r.end)),
                other => panic!("unexpected file {other}"),
            }
        }
        for (ranges, expected_size) in [(&mut a_ranges, file_a), (&mut b_ranges, file_b)] {
            ranges.sort_unstable_by_key(|(s, _)| *s);
            assert_eq!(ranges[0].0, 0);
            for pair in ranges.windows(2) {
                assert_eq!(pair[0].1, pair[1].0);
            }
            assert_eq!(
                ranges.last().expect("non-empty").1,
                i64::try_from(expected_size).expect("fits i64")
            );
        }
    }

    /// Proves adaptive atomic-CAS claiming and running-claim tail splitting
    /// under live multi-worker overlap using [`ActiveWorkerGuard`] and a
    /// [`tokio::sync::Barrier`]: when the global cursor drains while one worker
    /// holds a multi-unit running claim, idle peers atomically split its tail
    /// half with zero gaps and zero overlapping byte ranges.
    ///
    /// # Panics
    ///
    /// Panics if concurrent worker overlap fails, running-claim splitting does
    /// not fire, or byte ranges fail to tile the file exactly once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn running_claim_splitting_rebalances_under_live_multi_worker_overlap() {
        use std::sync::Mutex;
        use std::sync::atomic::AtomicUsize;

        use tokio::sync::Barrier;

        use crate::oracle::fused::test_support::ActiveWorkerGuard;

        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
        let source = Arc::new(VortexSource::new(
            Arc::clone(&schema).into(),
            oracle_vortex_session(),
        ));
        // 128 MiB = 32 units; with 2 workers, startup_claim_size = 32 / 8 = 4 units.
        let file_size: u64 = 128 * 1024 * 1024;
        let cfg = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://morsel-split").expect("parse url"),
            source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
            "skewed.vortex",
            file_size,
        )])])
        .build();

        let scheduler = Arc::new(MorselScheduler::new(&cfg, 2));
        assert_eq!(scheduler.total_units(), 32);
        assert_eq!(scheduler.startup_claim_size(), 4);

        // Drain 7 of the 8 cursor claims into a baseline list, leaving the final
        // 4-unit claim [28..32) to be claimed by worker 0 and split by idle worker 1.
        let claimed_ranges = Arc::new(Mutex::new(Vec::<(i64, i64)>::new()));
        for _ in 0..7 {
            let m = scheduler.next_for_worker(0).expect("pre-drain claim");
            let r = m.file.range.expect("range");
            claimed_ranges.lock().expect("lock").push((r.start, r.end));
        }

        let w0_claim = MorselScheduler::claim_for_worker(&scheduler, 0)
            .expect("worker 0 claims final 4-unit window");
        assert_eq!(w0_claim.remaining_units(), 4);

        let barrier = Arc::new(Barrier::new(2));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let w1_stolen = Arc::new(AtomicUsize::new(0));

        let b0 = Arc::clone(&barrier);
        let a0 = Arc::clone(&active);
        let p0 = Arc::clone(&peak);
        let out0 = Arc::clone(&claimed_ranges);
        let h0 = tokio::spawn(async move {
            let _guard = ActiveWorkerGuard::enter(a0, &p0);
            // Take 1 unit and synchronize so worker 1 steals while worker 0 is live.
            let first = w0_claim.next_morsel().expect("w0 first unit");
            let r = first.file.range.expect("range");
            out0.lock().expect("lock").push((r.start, r.end));
            b0.wait().await;
            while let Some(m) = w0_claim.next_morsel() {
                let r = m.file.range.expect("range");
                out0.lock().expect("lock").push((r.start, r.end));
            }
        });

        let sched1 = Arc::clone(&scheduler);
        let b1 = Arc::clone(&barrier);
        let a1 = Arc::clone(&active);
        let p1 = Arc::clone(&peak);
        let out1 = Arc::clone(&claimed_ranges);
        let stolen1 = Arc::clone(&w1_stolen);
        let h1 = tokio::spawn(async move {
            let _guard = ActiveWorkerGuard::enter(a1, &p1);
            // Global cursor is empty; worker 1 must CAS-split worker 0's running claim.
            let stolen_claim = MorselScheduler::claim_for_worker(&sched1, 1)
                .expect("idle worker 1 must split worker 0's running claim");
            b1.wait().await;
            while let Some(m) = stolen_claim.next_morsel() {
                stolen1.fetch_add(1, Ordering::SeqCst);
                let r = m.file.range.expect("range");
                out1.lock().expect("lock").push((r.start, r.end));
            }
        });

        h0.await.expect("join w0");
        h1.await.expect("join w1");

        assert!(
            peak.load(Ordering::SeqCst) >= 2,
            "expected live 2-worker overlap, got peak={}",
            peak.load(Ordering::SeqCst)
        );
        assert!(
            w1_stolen.load(Ordering::SeqCst) >= 1,
            "worker 1 must execute at least 1 unit stolen from worker 0's running claim"
        );

        let mut ranges = claimed_ranges.lock().expect("lock").clone();
        ranges.sort_unstable_by_key(|(s, _)| *s);
        assert_eq!(ranges[0].0, 0);
        for pair in ranges.windows(2) {
            assert_eq!(
                pair[0].1, pair[1].0,
                "split claims must cover every byte exactly once without gaps or overlaps"
            );
        }
        assert_eq!(
            ranges.last().expect("non-empty").1,
            i64::try_from(file_size).expect("fits i64")
        );
    }

    /// Verifies that [`MorselScheduler::try_new_reserved`] pre-admits the full
    /// scheduling footprint (`segments`, `slots`, shared per-file
    /// [`Arc<PartitionedFile>`] owned path/partition/extension bytes, plus
    /// caller `seeds`) against [`FusedReservation`] BEFORE performing any heap
    /// allocation, shares one [`Arc<PartitionedFile>`] across multi-range
    /// segments of the same file, rejects tight-pool OOM with zero allocations
    /// and zero residual reservation, and settles to zero on drop.
    ///
    /// # Panics
    ///
    /// Panics if `estimated_bytes` under-counts owned allocations, if refused
    /// pre-admission performs any heap allocation, if multi-range segments
    /// duplicate `PartitionedFile`, or if memory does not settle to zero.
    #[test]
    fn try_new_reserved_pre_admits_scheduling_vectors_and_rejects_tight_pool() {
        use std::sync::atomic::AtomicUsize;

        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{
            GreedyMemoryPool, MemoryLimit, MemoryPool, MemoryReservation,
        };

        use crate::oracle::fused::test_support::{PeakTrackingPool, count_thread_allocations};

        /// Test-only [`MemoryPool`] whose refusal path returns an empty
        /// `ResourcesExhausted(String::new())` with zero heap allocations so
        /// [`count_thread_allocations`] can verify that refused pre-admission
        /// performs zero allocations in [`MorselScheduler::try_new_reserved`].
        #[derive(Debug)]
        struct ZeroAllocTightPool {
            limit: usize,
            used: AtomicUsize,
        }

        impl ZeroAllocTightPool {
            const fn new(limit: usize) -> Self {
                Self {
                    limit,
                    used: AtomicUsize::new(0),
                }
            }
        }

        impl std::fmt::Display for ZeroAllocTightPool {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("ZeroAllocTightPool")
            }
        }

        impl MemoryPool for ZeroAllocTightPool {
            fn name(&self) -> &'static str {
                "ZeroAllocTightPool"
            }

            fn grow(&self, _reservation: &MemoryReservation, additional: usize) {
                self.used.fetch_add(additional, Ordering::Relaxed);
            }

            fn shrink(&self, _reservation: &MemoryReservation, shrink: usize) {
                self.used.fetch_sub(shrink, Ordering::Relaxed);
            }

            fn try_grow(
                &self,
                _reservation: &MemoryReservation,
                additional: usize,
            ) -> DataFusionResult<()> {
                let mut current = self.used.load(Ordering::Relaxed);
                loop {
                    let Some(next) = current.checked_add(additional) else {
                        return Err(DataFusionError::ResourcesExhausted(String::new()));
                    };
                    if next > self.limit {
                        return Err(DataFusionError::ResourcesExhausted(String::new()));
                    }
                    match self.used.compare_exchange_weak(
                        current,
                        next,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => return Ok(()),
                        Err(actual) => current = actual,
                    }
                }
            }

            fn reserved(&self) -> usize {
                self.used.load(Ordering::Relaxed)
            }

            fn memory_limit(&self) -> MemoryLimit {
                MemoryLimit::Finite(self.limit)
            }
        }

        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
        let source = Arc::new(VortexSource::new(
            Arc::clone(&schema).into(),
            oracle_vortex_session(),
        ));

        let file_count = 64_usize;
        let ranges_per_file = 3_usize;
        let expected_segments = file_count * ranges_per_file;
        let deep_prefix = "nested_segment/".repeat(36); // 540 bytes
        let mut total_path_bytes = 0_usize;
        let mut total_partition_bytes = 0_usize;

        let files: Vec<PartitionedFile> = (0..file_count)
            .map(|i| {
                let path = format!("warehouse/{deep_prefix}part_{i:03}.vortex");
                assert!(path.len() >= 512, "test path must exceed 512 bytes");
                let region = format!("region_{i:03}_{}", "p".repeat(128));
                let mut file = PartitionedFile::new(path, 16 * 1024 * 1024);
                file.partition_values = vec![
                    ScalarValue::Utf8(Some(region)),
                    ScalarValue::Int64(Some(i64::try_from(i).expect("fits i64"))),
                ];
                file.extensions
                    .insert(VortexAccessPlan::default().with_row_ranges(vec![
                        0..512_000,
                        1_024_000..1_536_000,
                        2_048_000..2_560_000,
                    ]));
                total_path_bytes += file.object_meta.location.as_ref().len();
                total_partition_bytes += file
                    .partition_values
                    .iter()
                    .map(ScalarValue::size)
                    .sum::<usize>();
                file
            })
            .collect();

        let cfg = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://morsel-oom").expect("parse url"),
            source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(files)])
        .build();

        let workers = 16_usize;
        let seed_bytes = workers * size_of::<(usize, RunningClaim)>();
        let sched_bytes = MorselScheduler::estimated_bytes(&cfg, workers);
        let total_needed = sched_bytes + seed_bytes;

        // Non-circular check: `estimated_bytes` must cover the real owned
        // allocations (vector backings + per-file `PartitionedFile` structs +
        // long object paths + partition values + `workers` live materialized
        // seed `PartitionedFile` clones).
        let min_single_file_bytes = size_of::<PartitionedFile>()
            + (total_path_bytes / file_count)
            + (total_partition_bytes / file_count);
        let independent_min_bytes = size_of::<MorselScheduler>()
            + expected_segments * size_of::<ClaimSegment>()
            + workers * size_of::<ActiveClaimSlot>()
            + file_count * size_of::<PartitionedFile>()
            + total_path_bytes
            + total_partition_bytes
            + workers * min_single_file_bytes;
        assert!(
            sched_bytes >= independent_min_bytes,
            "estimated_bytes ({sched_bytes}) must cover owned path/partition/vector + worker seed-clone allocations ({independent_min_bytes})"
        );
        let single_worker_bytes = MorselScheduler::estimated_bytes(&cfg, 1);
        assert!(
            sched_bytes.saturating_sub(single_worker_bytes)
                >= (workers - 1) * min_single_file_bytes,
            "estimated_bytes must scale by >= (workers - 1) * min_single_file_bytes ({} vs {})",
            sched_bytes.saturating_sub(single_worker_bytes),
            (workers - 1) * min_single_file_bytes
        );
        assert!(
            total_path_bytes >= file_count * 512,
            "expected >= 512 bytes per file path, got {total_path_bytes}"
        );

        // Refused pre-admission boundary: zero heap allocations may occur when
        // the pool rejects `try_new_reserved` one byte below `total_needed`.
        let zero_alloc_pool: Arc<dyn MemoryPool> =
            Arc::new(ZeroAllocTightPool::new(total_needed - 1));
        let mut zero_alloc_res = FusedReservation::new("morsel-zero-alloc", &zero_alloc_pool);
        let (zero_alloc_result, allocs) = count_thread_allocations(|| {
            MorselScheduler::try_new_reserved(&cfg, workers, seed_bytes, &mut zero_alloc_res)
        });
        assert!(
            matches!(
                zero_alloc_result,
                Err(DataFusionError::ResourcesExhausted(_))
            ),
            "zero-alloc tight pool must return ResourcesExhausted"
        );
        assert_eq!(
            allocs, 0,
            "refused try_new_reserved must perform zero heap allocations before reservation check"
        );
        assert_eq!(zero_alloc_res.reserved(), 0);
        drop(zero_alloc_res);
        assert_eq!(zero_alloc_pool.reserved(), 0);

        // Standard GreedyMemoryPool one byte below required scheduling bytes
        // must also refuse cleanly with zero residual reservation.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(total_needed - 1));
        let mut tight_res = FusedReservation::new("morsel-tight", &tight_pool);
        let Err(err) = MorselScheduler::try_new_reserved(&cfg, workers, seed_bytes, &mut tight_res)
        else {
            panic!("pool 1 byte below scheduling footprint must refuse");
        };
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(tight_res.reserved(), 0);
        drop(tight_res);
        assert_eq!(tight_pool.reserved(), 0);

        // Exact-fit pool must admit scheduling vectors + owned file metadata +
        // seeds, share one `Arc<PartitionedFile>` across each file's row ranges,
        // and settle cleanly to zero on drop.
        let exact_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(total_needed));
        let exact_pool = Arc::new(PeakTrackingPool::new(exact_inner));
        let exact_dyn: Arc<dyn MemoryPool> = exact_pool.clone();
        let mut exact_res = FusedReservation::new("morsel-exact", &exact_dyn);
        let scheduler =
            MorselScheduler::try_new_reserved(&cfg, workers, seed_bytes, &mut exact_res)
                .expect("exact-fit pool must admit scheduling vectors");
        assert_eq!(exact_res.reserved(), total_needed);
        assert_eq!(exact_pool.peak_reserved(), total_needed);
        assert_eq!(scheduler.segments.len(), expected_segments);
        assert_eq!(scheduler.segments.capacity(), expected_segments);
        assert_eq!(scheduler.slots.capacity(), workers);
        for file_idx in 0..file_count {
            let base = file_idx * ranges_per_file;
            let first = &scheduler.segments[base].base_file;
            assert_eq!(
                Arc::strong_count(first),
                ranges_per_file,
                "all row-range segments of one file must share a single Arc<PartitionedFile>"
            );
            for offset in 1..ranges_per_file {
                assert!(
                    Arc::ptr_eq(first, &scheduler.segments[base + offset].base_file),
                    "segments of the same file must not duplicate PartitionedFile"
                );
            }
        }
        drop(scheduler);
        drop(exact_res);
        assert_eq!(exact_pool.reserved(), 0);
    }

    /// Verifies that [`MorselScheduler::try_new_per_file_reserved`] coalesces
    /// split [`FileRange`] slices of each physical file across `file_groups`
    /// into one whole-file unit per file regardless of file size or worker
    /// count, pre-admits memory via [`MorselScheduler::estimated_per_file_bytes`],
    /// and settles cleanly to zero on drop.
    ///
    /// # Panics
    ///
    /// Panics if split ranges are not coalesced into one unit per file, if
    /// tight-pool pre-admission fails to reject, or if reserved memory leaks.
    #[test]
    fn try_new_per_file_reserved_coalesces_split_file_ranges_and_pre_admits() {
        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
        let source = Arc::new(VortexSource::new(
            Arc::clone(&schema).into(),
            oracle_vortex_session(),
        ));
        let file_size: u64 = 64 * 1024 * 1024; // 64 MiB each
        let mut groups = Vec::new();
        for f_idx in 0..4_usize {
            let path = format!("part_{f_idx}.vortex");
            for chunk in 0..4_i64 {
                let start = chunk * 16 * 1024 * 1024;
                let end = (chunk + 1) * 16 * 1024 * 1024;
                let mut pf = PartitionedFile::new(path.clone(), file_size);
                pf.range = Some(FileRange { start, end });
                groups.push(FileGroup::new(vec![pf]));
            }
        }
        let cfg = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://morsel-per-file").expect("parse url"),
            source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(groups)
        .build();

        let workers = 4_usize;
        let est = MorselScheduler::estimated_per_file_bytes(&cfg, workers);
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est - 1));
        let mut tight_res = FusedReservation::new("per-file-tight", &tight_pool);
        let Err(err) = MorselScheduler::try_new_per_file_reserved(&cfg, workers, 0, &mut tight_res)
        else {
            panic!("tight pool must reject per-file scheduler pre-admission");
        };
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        drop(tight_res);
        assert_eq!(tight_pool.reserved(), 0);

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est));
        let mut res = FusedReservation::new("per-file-exact", &pool);
        let sched = MorselScheduler::try_new_per_file_reserved(&cfg, workers, 0, &mut res)
            .expect("exact pool must admit per-file scheduler");
        assert_eq!(
            sched.total_units(),
            4,
            "16 split FileRanges across 4 files with 4 workers must coalesce to exactly 4 whole-file units"
        );
        let mut seen = Vec::new();
        while let Some(m) = sched.next_for_worker(0) {
            assert!(
                m.file.range.is_none(),
                "full-file contiguous ranges must collapse to unsliced range: None"
            );
            seen.push(m.file.object_meta.location.to_string());
        }
        assert_eq!(seen.len(), 4);
        drop(sched);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }
}
