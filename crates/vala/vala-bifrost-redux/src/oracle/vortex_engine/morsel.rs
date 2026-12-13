//! Lock-free adaptive atomic-CAS contiguous-morsel scheduler over
//! [`FileScanConfig`].
//!
//! Instead of pre-materializing fixed per-worker mutex deques,
//! [`MorselScheduler`] partitions each file's existing [`FileRange`] or
//! [`VortexAccessPlan`] into fine-grained contiguous units bounded by hard file
//! edges and hands out ranges through a single atomic CAS cursor:
//!
//! 1. **Width-dependent startup claim**: computes `startup_claim_units` from
//!    total units and active worker width (`total / (4 * width), at least one`)
//!    so small scans fan out immediately across all workers while large scans
//!    amortize claiming overhead.
//! 2. **Hard boundary clipping**: no claim ever crosses a file or access-plan
//!    row-range boundary.
//! 3. **Running-claim splitting**: owners publish unopened granules in
//!    one atomic window per worker. Idle workers cut the back half of the
//!    window with the most estimated time left. Out-of-order and filtered
//!    batch lengths never determine physical scan offsets.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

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
use crate::oracle::fused::top_k_scan::PartSortEvidence;

/// Targets four claims per active worker, leaving indivisible units intact.
#[must_use]
fn startup_claim_units(total_units: u32, worker_count: usize) -> u32 {
    let width = u32::try_from(worker_count).unwrap_or(u32::MAX).max(1);
    (total_units / width.saturating_mul(4)).max(1)
}

/// Maps physical rows or bytes onto the packed cursor without exhausting the
/// index space needed by later segments. Only coarsen when the cursor requires it.
///
/// # Panics
///
/// Requires a nonzero span and at least one available cursor position.
fn scan_geometry(span: u64, positions: u32) -> (u32, u64) {
    let step = span.div_ceil(u64::from(positions));
    let units = u32::try_from(span.div_ceil(step)).expect("units fit the cursor share");
    (units, step)
}

/// Default minimum estimated remaining time (in nanoseconds) that the split-off
/// half of a running claim must clear before an idle peer steals it
/// (`remaining_ns / 2 >= split_floor_ns`). Matches the 500 µs photo-finish floor.
pub const DEFAULT_SPLIT_FLOOR_NS: u128 = 500_000;

/// One contiguous scan unit executed directly by a single worker.
#[derive(Debug, Clone)]
pub(crate) struct Morsel {
    /// Original `file_group` index (passed to `VortexSource::open_scan_batches` for metrics).
    pub(crate) group_idx: usize,
    /// `PartitionedFile` narrowed to this morsel's contiguous byte or row range.
    pub(crate) file: PartitionedFile,
    /// Number of scheduler units spanned by this morsel (`hi - lo`).
    pub(crate) units: u32,
}

/// Geometry of one contiguous file or row-range segment inside [`MorselScheduler`].
enum SegmentKind {
    /// Single indivisible unit (small file or selection-only `VortexAccessPlan`).
    WholeFile,
    /// A complete set of byte slices reunited for one physical scan.
    CoalescedFile,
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
    /// Resolves physical pruning size and file cardinality once per claim.
    fn granule_geometry(file: &PartitionedFile) -> (u64, Option<u64>) {
        let index = file
            .extensions
            .get::<PartSortEvidence>()
            .and_then(|ev| ev.prepared_index.as_ref());
        let rows = index
            .map(|idx| u64::from(idx.granule_rows))
            .filter(|&n| n > 0)
            .unwrap_or(crate::vortex::bloom::MAX_ZONE_ROWS as u64);
        let count = index
            .map(|idx| idx.row_count)
            .or_else(|| {
                file.statistics
                    .as_ref()?
                    .num_rows
                    .get_value()
                    .map(|&n| n as u64)
            })
            .filter(|&n| n > 0);
        (rows, count)
    }

    /// Without a row count, keep the reader's coalesced object-storage window together.
    fn granule_bytes(file: &PartitionedFile) -> u64 {
        let (rows, count) = Self::granule_geometry(file);
        count.map_or_else(
            || vortex::io::CoalesceConfig::object_storage().max_size,
            |n| file.object_meta.size.div_ceil(n.div_ceil(rows)),
        )
    }

    /// Maps an independently executable granule to the packed segment cursor.
    fn granule_units(&self) -> u32 {
        let units = match self.kind {
            SegmentKind::WholeFile | SegmentKind::CoalescedFile => 1,
            SegmentKind::RowRange { step, .. } => {
                Self::granule_geometry(&self.base_file).0.div_ceil(step)
            }
            SegmentKind::ByteRange { step, .. } => {
                Self::granule_bytes(&self.base_file).div_ceil(step.cast_unsigned())
            }
        };
        u32::try_from(units).unwrap_or(u32::MAX).max(1)
    }

    /// Materializes one contiguous [`Morsel`] covering global unit range
    /// `[lo..hi)` within `[self.unit_start..self.unit_end)`.
    fn materialize(&self, lo: u32, hi: u32) -> Morsel {
        debug_assert!(lo >= self.unit_start && lo < hi && hi <= self.unit_end);
        let rel_lo = u64::from(lo - self.unit_start);
        let rel_hi = u64::from(hi - self.unit_start);
        let mut sub_file = self.base_file.as_ref().clone();
        match self.kind {
            SegmentKind::WholeFile | SegmentKind::CoalescedFile => {}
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
            units: hi - lo,
        }
    }
}

/// Lock-free active-claim slot for one worker.
///
/// Packs `(cur: u32, end: u32)` into one [`AtomicU64`] (`(cur << 32) | end`) so
/// owner unit advancement and idle-peer tail splitting linearize on a single
/// atomic CAS with zero mutexes and zero overlap.
pub struct ActiveClaimSlot {
    state: AtomicU64,
    /// Units per indivisible owner step. Stable while this claim is live.
    granule: AtomicU64,
    /// Start cursor, skipped unread units, and monotonic timestamp for estimating time still needed.
    origin: AtomicU64,
    skipped: AtomicU64,
    started_ns: AtomicU64,
}

impl Default for ActiveClaimSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl ActiveClaimSlot {
    /// Creates an empty (idle) active-claim slot.
    pub const fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
            granule: AtomicU64::new(1),
            origin: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            started_ns: AtomicU64::new(0),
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
    pub fn install(&self, lo: u32, hi: u32) {
        self.origin.store(u64::from(lo), Ordering::Relaxed);
        self.skipped.store(0, Ordering::Relaxed);
        self.state.store(Self::pack(lo, hi), Ordering::Release);
    }

    /// Sets the indivisible granule step (in units) for the active claim.
    #[inline]
    pub fn set_granule(&self, step: u32) {
        self.granule
            .store(u64::from(step.max(1)), Ordering::Relaxed);
    }

    /// Sets the monotonic start timestamp (in nanoseconds) for the active claim.
    #[inline]
    pub fn set_started_ns(&self, ns: u64) {
        self.started_ns.store(ns, Ordering::Relaxed);
    }

    /// Returns the currently published `(cur, end)` unit range for this slot.
    #[inline]
    pub fn state_range(&self) -> (u32, u32) {
        Self::unpack(self.state.load(Ordering::Acquire))
    }

    /// Records `units` skipped unread (e.g. via zone-map or runtime-filter
    /// pruning) so pacing reflects only units actually read.
    #[inline]
    pub fn record_skipped(&self, units: u32) {
        self.skipped.fetch_add(u64::from(units), Ordering::Relaxed);
    }

    /// Physical step that an idle worker may never subdivide.
    fn step(&self) -> u32 {
        u32::try_from(self.granule.load(Ordering::Relaxed)).unwrap_or(u32::MAX)
    }

    /// Estimates time remaining from elapsed time per read granule.
    ///
    /// Units skipped unread do not lower the per-granule pace; if no units
    /// have been read yet, the full elapsed time paces each remaining granule.
    pub fn remaining_ns(&self, now: u64) -> Option<u128> {
        let (cur, end) = Self::unpack(self.state.load(Ordering::Acquire));
        let step = self.step();
        let left = end.saturating_sub(cur).div_ceil(step);
        if left < 2 {
            return None;
        }
        let taken = u64::from(cur).saturating_sub(self.origin.load(Ordering::Relaxed));
        let skipped = self.skipped.load(Ordering::Relaxed);
        let read = taken
            .saturating_sub(skipped)
            .div_ceil(u64::from(step))
            .max(1);
        let elapsed = now.saturating_sub(self.started_ns.load(Ordering::Relaxed));
        Some(u128::from(left) * u128::from(elapsed) / u128::from(read))
    }

    /// Atomically advances `cur` by up to `step` units, returning the claimed
    /// `[cur..next)` sub-range or `None` if the claim is exhausted.
    #[inline]
    pub fn advance(&self, step: u32) -> Option<(u32, u32)> {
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
    pub fn try_split(&self) -> Option<(u32, u32)> {
        loop {
            let raw = self.state.load(Ordering::Acquire);
            let (cur, end) = Self::unpack(raw);
            let step = self.step();
            let rem = end.saturating_sub(cur).div_ceil(step);
            if rem < 2 {
                return None;
            }
            let mid = cur + rem.div_ceil(2) * step;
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
    pub fn remaining(&self) -> u32 {
        let (cur, end) = Self::unpack(self.state.load(Ordering::Acquire));
        end.saturating_sub(cur)
    }

    /// Clears this slot if its current active range still lies within
    /// `[claim_lo..=claim_hi]` (preventing a late drop from clearing a newer
    /// claim installed on the same slot).
    #[inline]
    pub fn clear_if_owned(&self, claim_lo: u32, claim_hi: u32) {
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

/// Selects and atomically splits the peer slot in `slots` (excluding
/// `thief_slot`) with the largest estimated remaining time whose split-off
/// half clears `split_floor_ns`.
///
/// Loops if a racing advancement invalidates the CAS on the chosen victim,
/// returning `None` once no eligible peer remains.
pub fn try_split_from_slots(
    slots: &[ActiveClaimSlot],
    thief_slot: usize,
    now_ns: u64,
    split_floor_ns: u128,
) -> Option<(u32, u32)> {
    loop {
        let (_, victim) = slots
            .iter()
            .enumerate()
            .filter(|(idx, _)| *idx != thief_slot)
            .filter_map(|(_, slot)| {
                let rem = slot.remaining_ns(now_ns)?;
                (rem / 2 >= split_floor_ns).then_some((rem, slot))
            })
            .max_by_key(|&(time, _)| time)?;
        if let Some(split) = victim.try_split() {
            return Some(split);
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
    pub(crate) fn next_morsel(&self) -> Option<Morsel> {
        self.scheduler.advance_owner(self.slot_idx)
    }

    /// Atomically consumes all remaining unstarted units of this running claim
    /// as a single contiguous [`Morsel`] so the worker opens the file and
    /// builds one scan per claim rather than once per atomic unit.
    pub(crate) fn take_coalesced_morsel(&self) -> Option<Morsel> {
        let (lo, hi) = self.scheduler.slots[self.slot_idx].advance(u32::MAX)?;
        Some(self.scheduler.segments[self.seg_idx].materialize(lo, hi))
    }

    /// Records `units` skipped unread on this claim's active slot (e.g. when
    /// zone-map or range pruning yields zero batches for a morsel).
    #[inline]
    pub(crate) fn record_skipped(&self, units: u32) {
        if units > 0 {
            self.scheduler.slots[self.slot_idx].record_skipped(units);
        }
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
    /// Common monotonic time base for comparing active worker pace.
    epoch: Instant,
    /// Minimum estimated remaining time (in nanoseconds) for the split-off half
    /// of a running claim (`remaining_ns / 2 >= split_floor_ns`).
    split_floor_ns: u128,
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
    /// files split into `ceil(worker_count / tail_files)` byte or row ranges.
    /// A file reunited from a complete set of slices remains one scan.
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

    /// Gives each physical segment a share of the packed cursor before splitting work.
    fn build_with_capacity(
        file_scan_config: &FileScanConfig,
        workers: usize,
        segment_count: usize,
    ) -> Self {
        let mut segments = Vec::with_capacity(segment_count);
        let mut total_units = 0_u32;
        let positions = u32::MAX / u32::try_from(segment_count).unwrap_or(u32::MAX).max(1);

        for (group_idx, fg) in file_scan_config.file_groups.iter().enumerate() {
            for file in fg.files() {
                // Once physical files fill the worker round, subdividing a
                // single-granule file only repeats opens and preparation.
                if segment_count >= workers
                    && file.extensions.get::<VortexAccessPlan>().is_none()
                    && file_scanned_bytes(file) as u64 <= ClaimSegment::granule_bytes(file)
                {
                    push_whole_file_segment(
                        group_idx,
                        file.clone(),
                        SegmentKind::WholeFile,
                        &mut segments,
                        &mut total_units,
                    );
                } else {
                    push_file_segments(group_idx, file, positions, &mut segments, &mut total_units);
                }
            }
        }

        // A serial reader has no peer to overlap with a second open.
        let startup_units = if workers == 1 {
            total_units.max(1)
        } else {
            startup_claim_units(total_units, workers)
        };
        let mut slots = Vec::with_capacity(workers);
        slots.resize_with(workers, ActiveClaimSlot::new);

        Self {
            segments,
            total_units,
            next_unit: AtomicU32::new(0),
            startup_units,
            slots,
            epoch: Instant::now(),
            split_floor_ns: DEFAULT_SPLIT_FLOOR_NS,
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
                            let kind = if coalesced.range.is_none() {
                                SegmentKind::CoalescedFile
                            } else {
                                SegmentKind::WholeFile
                            };
                            push_whole_file_segment(
                                group_idx,
                                coalesced,
                                kind,
                                &mut segments,
                                &mut total_units,
                            );
                        }
                        continue;
                    }
                }
                consumed[idx] = true;
                push_whole_file_segment(
                    group_idx,
                    file.clone(),
                    SegmentKind::WholeFile,
                    &mut segments,
                    &mut total_units,
                );
            }
        } else {
            for (group_idx, fg) in file_scan_config.file_groups.iter().enumerate() {
                for file in fg.files() {
                    push_whole_file_segment(
                        group_idx,
                        file.clone(),
                        SegmentKind::WholeFile,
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
            epoch: Instant::now(),
            split_floor_ns: DEFAULT_SPLIT_FLOOR_NS,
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

    /// Elapsed nanoseconds since the scheduler began issuing claims.
    fn now_ns(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    /// Overrides the half-duration split floor (in nanoseconds) for deterministic tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_split_floor_ns(mut self, floor_ns: u128) -> Self {
        self.split_floor_ns = floor_ns;
        self
    }

    /// Cuts only owner-published, unopened granules whose split-off half clears
    /// `self.split_floor_ns`. A racing advancement invalidates the CAS, so a
    /// thief never lands inside a scan in progress.
    fn try_split_running(&self, thief_slot: usize) -> Option<(usize, u32, u32)> {
        let (lo, hi) =
            try_split_from_slots(&self.slots, thief_slot, self.now_ns(), self.split_floor_ns)?;
        Some((self.segment_for_unit(lo)?, lo, hi))
    }

    /// Publishes a cursor claim or a stolen tail using one slot per worker.
    fn begin_claim(&self, slot_idx: usize) -> Option<(usize, u32, u32)> {
        let (seg_idx, lo, hi) = self
            .claim_from_cursor(self.startup_units)
            .or_else(|| self.try_split_running(slot_idx))?;
        let slot = &self.slots[slot_idx];
        let step = if self.slots.len() == 1 || hi - lo == 1 {
            hi - lo
        } else {
            self.segments[seg_idx].granule_units()
        };
        slot.granule.store(u64::from(step), Ordering::Relaxed);
        if hi - lo > step {
            slot.started_ns.store(self.now_ns(), Ordering::Relaxed);
        }
        slot.install(lo, hi);
        Some((seg_idx, lo, hi))
    }

    /// Reserves the next granule before opening it. Only the unread suffix
    /// remains available to idle peers throughout the scan.
    fn advance_owner(&self, slot_idx: usize) -> Option<Morsel> {
        let slot = &self.slots[slot_idx];
        let (lo, hi) = slot.advance(slot.step())?;
        Some(self.segments[self.segment_for_unit(lo)?].materialize(lo, hi))
    }

    /// Pops a width-sized claim clipped to one physical segment (used by
    /// the unordered-LIMIT pilot before launching all workers).
    pub(crate) fn pop_pilot(&self) -> Option<Morsel> {
        let (seg_idx, lo, hi) = self.claim_from_cursor(self.startup_units)?;
        Some(self.segments[seg_idx].materialize(lo, hi))
    }

    /// Continues the worker's active claim or publishes fresh work on drain.
    pub(crate) fn next_for_worker(&self, worker_idx: usize) -> Option<Morsel> {
        let slot_idx = worker_idx % self.slots.len();
        self.advance_owner(slot_idx).or_else(|| {
            self.begin_claim(slot_idx)?;
            self.advance_owner(slot_idx)
        })
    }

    /// Records `units` skipped unread (e.g. via zone-map or range pruning
    /// yielding zero batches) on `worker_idx`'s active claim slot so victim
    /// selection paces remaining granules only from units actually read.
    #[inline]
    pub(crate) fn record_skipped_for_worker(&self, worker_idx: usize, units: u32) {
        if units > 0 {
            let slot_idx = worker_idx % self.slots.len();
            self.slots[slot_idx].record_skipped(units);
        }
    }

    /// Claims a splittable [`RunningClaim`] for `worker_idx` via lock-free
    /// atomic CAS (width-dependent startup claim from the global cursor, or
    /// tail-splitting the busiest running peer claim once the cursor drains).
    pub(crate) fn claim_for_worker(self: &Arc<Self>, worker_idx: usize) -> Option<RunningClaim> {
        let slot_idx = worker_idx % self.slots.len();
        let (seg_idx, lo, hi) = self.begin_claim(slot_idx)?;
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
        if matches!(segments[idx].kind, SegmentKind::CoalescedFile) {
            segments[idx].unit_start = cursor;
            cursor = cursor.saturating_add(1);
            segments[idx].unit_end = cursor;
            idx += 1;
            continue;
        }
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
                        let positions = u32::try_from(slices_per_range).unwrap_or(avail).min(avail);
                        let (unit_count, step) = scan_geometry(total_rows, positions);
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
        if span <= 1 {
            let unit_start = cursor;
            let unit_end = cursor.saturating_add(1);
            cursor = unit_end;
            segments[idx].unit_start = unit_start;
            segments[idx].unit_end = unit_end;
            segments[idx].kind = SegmentKind::WholeFile;
            idx += 1;
            continue;
        }

        let positions = u32::try_from(target_slices).unwrap_or(avail).min(avail);
        let (unit_count, step) = scan_geometry(span.cast_unsigned(), positions);
        let step = i64::try_from(step).unwrap_or(i64::MAX);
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
    kind: SegmentKind,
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
        kind,
    });
}

/// Counts the exact number of [`ClaimSegment`] entries and total retained
/// shared-file heap bytes that [`push_file_segments`] will allocate for
/// `file_scan_config` without allocating.
fn count_segments_and_file_bytes(file_scan_config: &FileScanConfig) -> (usize, usize, usize) {
    let mut segment_count = 0_usize;
    let mut owned_file_bytes = 0_usize;
    let mut max_single_file_bytes = 0_usize;
    for fg in &file_scan_config.file_groups {
        for file in fg.files() {
            let file_segments = count_file_segments(file);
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

/// Counts nonempty access ranges, or one segment for a file without row ranges.
fn count_file_segments(file: &PartitionedFile) -> usize {
    file.extensions
        .get::<VortexAccessPlan>()
        .and_then(|plan| plan.row_ranges())
        .map_or(1, |ranges| {
            ranges.iter().filter(|range| !range.is_empty()).count()
        })
}

/// Appends one or more [`ClaimSegment`] entries for `file`, preserving any
/// existing [`FileRange`] and [`VortexAccessPlan`] and attaching one
/// query-scoped `ScanCache` shared across all claims of that file.
fn push_file_segments(
    group_idx: usize,
    file: &PartitionedFile,
    positions: u32,
    segments: &mut Vec<ClaimSegment>,
    total_units: &mut u32,
) {
    if count_file_segments(file) == 0 {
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
                let (unit_count, step) = scan_geometry(total_rows, positions);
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
    if span <= 1 {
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

    let (unit_count, step) = scan_geometry(span.cast_unsigned(), positions);
    let step = i64::try_from(step).unwrap_or(i64::MAX);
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

    /// Checks that small physical byte and row spans split with execution width.
    ///
    /// # Panics
    ///
    /// Panics if claims fail to scale or escape their access range.
    #[test]
    fn byte_governed_morsel_limit_and_dict_eval_contract() {
        let slot = ActiveClaimSlot::new();
        slot.install(7, 12);
        assert_eq!(slot.try_split(), Some((10, 12)));
        assert_eq!(slot.advance(u32::MAX), Some((7, 10)));

        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
        let source = Arc::new(VortexSource::new(schema.into(), oracle_vortex_session()));
        let config = |file| {
            FileScanConfigBuilder::new(
                ObjectStoreUrl::parse("memory://claims").expect("URL"),
                source.clone(),
            )
            .with_file_groups(vec![FileGroup::new(vec![file])])
            .build()
        };
        let mut file = PartitionedFile::new("regions.vortex", 3 * 1024 * 1024);
        let bytes = config(file.clone());
        let first_span = |width| {
            let claim = MorselScheduler::new(&bytes, width)
                .pop_pilot()
                .expect("byte claim");
            file_scanned_bytes(&claim.file)
        };
        assert_eq!(first_span(1), 3 * 1024 * 1024);
        let mut full_round = bytes.clone();
        full_round.file_groups = (0..4)
            .map(|i| {
                FileGroup::new(vec![PartitionedFile::new(
                    format!("part-{i}.vortex"),
                    50_000 + i,
                )])
            })
            .collect();
        let full = MorselScheduler::new(&full_round, 4);
        for worker in 0..4 {
            let only = full.next_for_worker(worker).expect("one file per worker");
            assert_eq!(only.group_idx, worker);
            assert!(only.file.range.is_none());
        }
        assert!(full.next_for_worker(0).is_none());
        let serial = MorselScheduler::new(&bytes, 1);
        let only = serial.next_for_worker(0).expect("one byte scan");
        assert_eq!(file_scanned_bytes(&only.file), 3 * 1024 * 1024);
        assert!(serial.next_for_worker(0).is_none());
        assert!(first_span(8) > 64);
        assert_eq!(first_span(2), 4 * first_span(8));

        file.extensions
            .insert(VortexAccessPlan::default().with_row_range(50_000..150_000));
        let rows = config(file.clone());
        file.extensions
            .insert(VortexAccessPlan::default().with_row_range(0..8 * 5 * 8_192));
        let parallel = MorselScheduler::new(&config(file), 2).with_split_floor_ns(0);
        for _ in 0..7 {
            parallel.pop_pilot().expect("earlier claim");
        }
        let next_rows = |worker| {
            parallel
                .next_for_worker(worker)
                .and_then(|next| next.file.extensions.get::<VortexAccessPlan>()?.row_range())
        };
        assert_eq!(next_rows(0), Some(286_720..294_912));
        assert_eq!(next_rows(1), Some(311_296..319_488));
        assert_eq!(next_rows(1), Some(319_488..327_680));
        assert_eq!(next_rows(0), Some(294_912..303_104));
        assert_eq!(next_rows(0), Some(303_104..311_296));
        assert_eq!(next_rows(0), None);
        assert_eq!(next_rows(1), None);
        // A slower owner with fewer remaining granules wins over a
        // longer, recently started window.
        let slow = ActiveClaimSlot::new();
        slow.install(0, 4);
        let fast = ActiveClaimSlot::new();
        fast.install(4, 14);
        fast.started_ns.store(99, Ordering::Relaxed);
        assert!(slow.remaining_ns(100) > fast.remaining_ns(100));
        let serial = MorselScheduler::new(&rows, 1);
        let only = serial.next_for_worker(0).expect("one serial scan");
        let plan = only
            .file
            .extensions
            .get::<VortexAccessPlan>()
            .expect("row plan");
        assert_eq!(plan.row_range(), Some(50_000..150_000));
        assert!(serial.next_for_worker(0).is_none());
        let scheduler = MorselScheduler::new(&rows, 8);
        let mut cursor = 50_000;
        let mut claims = 0;
        while let Some(morsel) = scheduler.next_for_worker(0) {
            let plan = morsel
                .file
                .extensions
                .get::<VortexAccessPlan>()
                .expect("access plan");
            let range = &plan.row_ranges().expect("row ranges")[0];
            assert_eq!(range.start, cursor);
            assert!(range.end > range.start && range.end <= 150_000);
            cursor = range.end;
            claims += 1;
        }
        assert!(claims >= 8);
        assert_eq!(cursor, 150_000);
    }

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
        assert_eq!(startup_claim_units(256, 1), 64);
        assert_eq!(startup_claim_units(256, 4), 16);
        assert_eq!(startup_claim_units(256, 16), 4);
        assert_eq!(startup_claim_units(256, 32), 2);
        assert_eq!(startup_claim_units(8, 8), 1);

        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
        let source = Arc::new(VortexSource::new(
            Arc::clone(&schema).into(),
            oracle_vortex_session(),
        ));
        let file_a = 64 * 1024 * 1024;
        let file_b = 64 * 1024 * 1024;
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
        assert_eq!(u64::from(scheduler.total_units()), file_a + file_b);
        assert_eq!(scheduler.startup_claim_size(), scheduler.total_units() / 8);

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
        let file_size: u64 = 128 * 1024 * 1024;
        let mut stats = datafusion::common::Statistics::new_unknown(&schema);
        stats.num_rows = datafusion::common::stats::Precision::Exact(32 * 8_192);
        let file =
            PartitionedFile::new("skewed.vortex", file_size).with_statistics(Arc::new(stats));
        let cfg = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://morsel-split").expect("parse url"),
            source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![file])])
        .build();

        let scheduler = Arc::new(MorselScheduler::new(&cfg, 2).with_split_floor_ns(0));
        assert_eq!(u64::from(scheduler.total_units()), file_size);
        assert_eq!(scheduler.startup_claim_size(), scheduler.total_units() / 8);

        // Drain 7 of the 8 cursor claims into a baseline list, leaving the final
        // claim to be claimed by worker 0 and split by idle worker 1.
        let claimed_ranges = Arc::new(Mutex::new(Vec::<(i64, i64)>::new()));
        for _ in 0..7 {
            let m = scheduler.pop_pilot().expect("pre-drain claim");
            let r = m.file.range.expect("range");
            claimed_ranges.lock().expect("lock").push((r.start, r.end));
        }

        let w0_claim =
            MorselScheduler::claim_for_worker(&scheduler, 0).expect("worker 0 claims final window");
        assert_eq!(w0_claim.remaining_units(), scheduler.startup_claim_size());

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
            // Reserve one physical granule, then meet the thief before draining.
            let first = w0_claim.next_morsel().expect("w0 first unit");
            let r = first.file.range.expect("range");
            assert_eq!(r.end - r.start, 4 * 1024 * 1024);
            out0.lock().expect("lock").push((r.start, r.end));
            b0.wait().await;
            if let Some(m) = w0_claim.take_coalesced_morsel() {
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
            if let Some(m) = stolen_claim.take_coalesced_morsel() {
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

    /// Verifies that `ActiveClaimSlot::remaining_ns` paces remaining granules
    /// strictly by units actually read rather than units skipped unread, and
    /// resets skipped accounting on each newly installed claim.
    ///
    /// # Panics
    ///
    /// Panics if remaining time estimates include skipped units or fail to reset.
    #[test]
    fn active_claim_slot_paces_by_read_units_excluding_skipped() {
        let slot = ActiveClaimSlot::new();
        slot.install(0, 100);
        slot.started_ns.store(0, Ordering::Relaxed);
        assert_eq!(slot.advance(60), Some((0, 60)));

        // All 60 taken units read: 40 remaining * 1 ms / 60 read.
        assert_eq!(slot.remaining_ns(1_000_000), Some(666_666));

        // 50 of 60 units skipped unread: 40 remaining * 1 ms / 10 read.
        slot.record_skipped(50);
        assert_eq!(slot.remaining_ns(1_000_000), Some(4_000_000));

        // All 60 units skipped unread: 40 remaining * 1 ms / max(0, 1).
        slot.record_skipped(10);
        assert_eq!(slot.remaining_ns(1_000_000), Some(40_000_000));

        // Installing a fresh claim resets the skipped counter.
        slot.install(0, 100);
        slot.started_ns.store(0, Ordering::Relaxed);
        assert_eq!(slot.advance(60), Some((0, 60)));
        assert_eq!(slot.remaining_ns(1_000_000), Some(666_666));
    }

    /// Verifies that [`MorselScheduler::try_split_running`] enforces the
    /// half-duration floor (`remaining_ns / 2 >= split_floor_ns`), declining
    /// short-remaining claims below the floor and splitting once the floor is
    /// cleared.
    ///
    /// # Panics
    ///
    /// Panics if a claim below the floor is split or a claim clearing the floor
    /// is declined.
    #[test]
    fn try_split_running_declines_claims_below_half_duration_floor() {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let source = Arc::new(VortexSource::new(
            Arc::clone(&schema).into(),
            oracle_vortex_session(),
        ));
        let file = PartitionedFile::new("floor.vortex", 64 * 1024 * 1024)
            .with_extension(Arc::new(VortexAccessPlan::default().with_row_range(0..100)));
        let cfg = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://morsel-floor").expect("parse url"),
            source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![file])])
        .build();

        // High floor declines splitting a running claim with short remaining time.
        let high_floor =
            MorselScheduler::new(&cfg, 2).with_split_floor_ns(u128::from(u64::MAX / 4));
        high_floor.slots[0].granule.store(1, Ordering::Relaxed);
        high_floor.slots[0].started_ns.store(0, Ordering::Relaxed);
        high_floor.slots[0].install(0, 100);
        assert_eq!(high_floor.slots[0].advance(20), Some((0, 20)));
        assert!(
            high_floor.try_split_running(1).is_none(),
            "try_split_running must decline when remaining_ns / 2 < split_floor_ns"
        );

        // Once the floor is cleared, the same running claim is split cleanly.
        let zero_floor = MorselScheduler::new(&cfg, 2).with_split_floor_ns(0);
        zero_floor.slots[0].granule.store(1, Ordering::Relaxed);
        zero_floor.slots[0].started_ns.store(0, Ordering::Relaxed);
        zero_floor.slots[0].install(0, 100);
        assert_eq!(zero_floor.slots[0].advance(20), Some((0, 20)));
        let split = zero_floor
            .try_split_running(1)
            .expect("claim clearing the half-duration floor must split");
        assert_eq!((split.1, split.2), (60, 100));
    }

    /// Verifies through a real Vortex scan with zone-map/predicate pruning that
    /// empty (skipped) morsels call [`MorselScheduler::record_skipped_for_worker`]
    /// and raise the worker's estimated remaining time so `try_split_running`
    /// selects that worker as the split victim over an unskipped peer.
    ///
    /// # Panics
    ///
    /// Panics if Vortex scan setup fails, pruned granules yield batches, or
    /// victim selection ignores skipped-unit pacing.
    #[tokio::test]
    async fn production_scan_skipped_morsels_pace_victim_selection() {
        use datafusion::config::ConfigOptions;
        use datafusion::datasource::physical_plan::FileSource as _;
        use datafusion::object_store::ObjectStoreExt as _;
        use datafusion::object_store::memory::InMemory;
        use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
        use datafusion::scalar::ScalarValue;
        use futures_util::StreamExt as _;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, StructArray};
        use vortex::file::WriteOptionsSessionExt as _;

        let session = oracle_vortex_session();
        let store: Arc<dyn datafusion::object_store::ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));

        // Write 2 Vortex files of 32,768 sorted rows each (4 granules of 8,192 rows).
        // File A has k in [0..32_768); File B has k in [100_000..132_768).
        // Filter `k >= 200_000` zone-map prunes every granule of File A (0 batches).
        let mut files = Vec::new();
        for (name, base) in [("pruned.vortex", 0_i64), ("kept.vortex", 100_000_i64)] {
            let vals: Vec<i64> = (base..base + 32_768).collect();
            let vx =
                StructArray::try_from_iter([("k", PrimitiveArray::from_iter(vals).into_array())])
                    .expect("struct array")
                    .into_array();
            let mut bytes = Vec::new();
            session
                .write_options()
                .write(&mut bytes, vx.to_array_stream())
                .await
                .expect("write vortex");
            let len = u64::try_from(bytes.len()).expect("u64 len");
            let path = datafusion::object_store::path::Path::from(name);
            store.put(&path, bytes.into()).await.expect("put file");
            let pf = PartitionedFile::new(name, len).with_extension(Arc::new(
                VortexAccessPlan::default().with_row_range(0..32_768),
            ));
            files.push(pf);
        }

        // Pruning predicate: k >= 200_000 (prunes all granules of pruned.vortex).
        let pruning_pred: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
            Arc::new(BinaryExpr::new(
                Arc::new(Column::new("k", 0)),
                datafusion::logical_expr::Operator::GtEq,
                Arc::new(Literal::new(ScalarValue::Int64(Some(200_000)))),
            ));
        let base_source = VortexSource::new(Arc::clone(&schema).into(), session);
        let pushed = base_source
            .try_pushdown_filters(vec![pruning_pred], &ConfigOptions::default())
            .expect("pushdown")
            .updated_node
            .expect("updated VortexSource");
        let source = Arc::new(
            (&*pushed as &dyn Any)
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .clone(),
        );
        let cfg = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://morsel-skip-scan").expect("parse url"),
            Arc::clone(&source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(files)])
        .build();

        // 3 workers: worker 0 scans pruned.vortex (file 0), worker 1 scans kept.vortex (file 1),
        // worker 2 is the idle thief that calls try_split_running(2).
        let sched = MorselScheduler::new(&cfg, 3).with_split_floor_ns(0);
        // Install full-file claims on slots 0 and 1 with identical elapsed time and granule size.
        let seg0_lo = sched.segments[0].unit_start;
        let seg0_hi = sched.segments[0].unit_end;
        let seg1_lo = sched.segments[1].unit_start;
        let seg1_hi = sched.segments[1].unit_end;
        let granule = ((seg0_hi - seg0_lo) / 4).max(1);
        sched.next_unit.store(sched.total_units, Ordering::Release);
        sched.slots[0]
            .granule
            .store(u64::from(granule), Ordering::Relaxed);
        sched.slots[0].started_ns.store(0, Ordering::Relaxed);
        sched.slots[0].install(seg0_lo, seg0_hi);
        sched.slots[1]
            .granule
            .store(u64::from(granule), Ordering::Relaxed);
        sched.slots[1].started_ns.store(0, Ordering::Relaxed);
        sched.slots[1].install(seg1_lo, seg1_hi);

        // Worker 0 advances two granules through the real Vortex scan; both are
        // zone-map pruned (0 batches) and recorded via `record_skipped_for_worker`.
        for _ in 0..2 {
            let morsel = sched.next_for_worker(0).expect("w0 morsel");
            let units = morsel.units;
            let mut stream = source
                .open_scan_batches(Arc::clone(&store), &cfg, morsel.group_idx, morsel.file)
                .expect("open")
                .await
                .expect("stream");
            let mut batches = 0usize;
            while let Some(item) = stream.next().await {
                let _ = item.expect("batch");
                batches += 1;
            }
            assert_eq!(batches, 0, "zone-map predicate must prune granule");
            sched.record_skipped_for_worker(0, units);
        }

        // Worker 1 advances the same two granules without skips (simulating read granules).
        for _ in 0..2 {
            let _ = sched.next_for_worker(1).expect("w1 morsel");
        }
        assert!(
            sched.slots[0].skipped.load(Ordering::Relaxed) > 0,
            "production scan loop must record skipped units on slot 0"
        );

        // Both workers have identical remaining granules and elapsed time, but
        // worker 0 skipped its first 2 granules unread (higher remaining_ns) while
        // worker 1 read 2 granules. Worker 2 must pick worker 0 as the split victim.
        let (victim_seg, split_lo, split_hi) =
            sched.try_split_running(2).expect("thief must split victim");
        assert_eq!(
            victim_seg, 0,
            "victim selection must prefer slot 0 whose skipped units did not lower its pace"
        );
        assert!(split_lo < split_hi && split_lo >= seg0_lo && split_hi <= seg0_hi);
    }

    /// Verifies that finishing a live split-eligible claim via `clear_if_owned`
    /// while a peer concurrently probes `try_split_from_slots` with elapsed
    /// time above the floor cleanly settles the finish-vs-split race and leaves
    /// the slot idle without stranding the peer or leaking state.
    #[test]
    fn concurrent_finish_declines_live_split_and_leaves_slot_idle() {
        let slots = [ActiveClaimSlot::new()];
        let started_ns = 1_000_000u64;
        let probe_now_ns = started_ns + 10_000_000;
        let phase = std::sync::atomic::AtomicU8::new(0);

        // 0. Live claim with `now_ns > started_ns` reaches `victim.try_split()`,
        //    returns `Some((50, 100))`, and subsequent `clear_if_owned` clears the
        //    truncated `[0, 50)` range cleanly.
        slots[0].set_started_ns(started_ns);
        slots[0].install(0, 100);
        assert_eq!(
            try_split_from_slots(&slots, usize::MAX, probe_now_ns, 1),
            Some((50, 100))
        );
        assert_eq!(slots[0].state_range(), (0, 50));
        assert_eq!(slots[0].remaining(), 50);
        slots[0].clear_if_owned(0, 100);
        assert_eq!(slots[0].remaining(), 0);
        assert!(try_split_from_slots(&slots, usize::MAX, probe_now_ns, 0).is_none());

        // 1. Peer observes live claim that passes elapsed > 0 and rem / 2 >= 1;
        //    owner finishes via clear_if_owned before split, declining the probe.
        slots[0].set_started_ns(started_ns);
        slots[0].install(0, 100);
        let declined = std::thread::scope(|s| {
            let h = s.spawn(|| {
                let mut saw_live_eligible = false;
                loop {
                    if slots[0].remaining() > 0
                        && slots[0]
                            .remaining_ns(probe_now_ns)
                            .is_some_and(|rem| rem / 2 >= 1)
                    {
                        saw_live_eligible = true;
                        let _ = phase.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
                    }
                    if phase.load(Ordering::Acquire) >= 2 {
                        let split = try_split_from_slots(&slots, usize::MAX, probe_now_ns, 1);
                        let direct = slots[0].try_split();
                        return saw_live_eligible && split.is_none() && direct.is_none();
                    }
                    std::thread::yield_now();
                }
            });
            while phase.load(Ordering::Acquire) < 1 {
                std::thread::yield_now();
            }
            slots[0].clear_if_owned(0, 100);
            phase.store(2, Ordering::Release);
            h.join().expect("peer thread joins cleanly")
        });
        assert!(
            declined,
            "peer must observe live split-eligible claim and see split declined after finish"
        );
        assert_eq!(slots[0].remaining(), 0);
        assert!(try_split_from_slots(&slots, usize::MAX, probe_now_ns, 0).is_none());

        // 2. Real concurrent race: owner advances and finishes via `clear_if_owned`
        //    while peer calls `try_split_from_slots`, preserving exact-once ownership
        //    over `0..100` with zero overlap and zero dropped units.
        let barrier = std::sync::Barrier::new(2);
        for _ in 0..64 {
            slots[0].set_started_ns(started_ns);
            slots[0].install(0, 100);
            let mut owned = [0u8; 100];
            let split = std::thread::scope(|s| {
                let h = s.spawn(|| {
                    barrier.wait();
                    try_split_from_slots(&slots, usize::MAX, probe_now_ns, 1)
                });
                barrier.wait();
                while let Some((lo, hi)) = slots[0].advance(1) {
                    for u in lo..hi {
                        owned[u as usize] += 1;
                    }
                }
                slots[0].clear_if_owned(0, 100);
                h.join().expect("racing peer thread joins cleanly")
            });
            if let Some((lo, hi)) = split {
                assert!(lo < hi && hi <= 100, "invalid split range ({lo}, {hi})");
                for u in lo..hi {
                    owned[u as usize] += 1;
                }
            }
            assert_eq!(
                owned, [1u8; 100],
                "every unit must be owned exactly once with zero overlap or drops"
            );
            assert_eq!(slots[0].remaining(), 0);
            assert!(try_split_from_slots(&slots, usize::MAX, probe_now_ns, 0).is_none());
        }
    }
}
