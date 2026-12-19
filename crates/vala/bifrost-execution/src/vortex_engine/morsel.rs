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
#[cfg(test)]
use datafusion::error::DataFusionError;
use datafusion::error::Result as DataFusionResult;
#[cfg(test)]
use tokio_util::sync::CancellationToken;

/// Returns the scheduled byte span of `file`, saturated to `usize::MAX`: its
/// explicit [`FileRange`] length when present; for a row window (a
/// [`VortexAccessPlan`] with row ranges) the object's share of its planned
/// rows out of the file's row-count statistic, or zero without that
/// statistic, so the windows of one file sum to at most its size rather
/// than its size once per window; otherwise its full `object_meta.size`.
#[inline]
#[must_use]
pub(crate) fn file_scanned_bytes(file: &PartitionedFile) -> usize {
    let size = file.object_meta.size;
    let bytes_u64 = match &file.range {
        Some(range) if range.end >= range.start => (range.end - range.start).cast_unsigned(),
        Some(_) => size,
        None => row_window_bytes(file, size).unwrap_or(size),
    };
    usize::try_from(bytes_u64).unwrap_or(usize::MAX)
}

/// Returns `size` prorated by the rows `file`'s [`VortexAccessPlan`] row
/// ranges plan out of its row-count statistic, zero when that statistic is
/// missing or zero, or `None` without row ranges.
fn row_window_bytes(file: &PartitionedFile, size: u64) -> Option<u64> {
    let ranges = file.extensions.get::<VortexAccessPlan>()?.row_ranges()?;
    let Some(total) = file
        .statistics
        .as_ref()
        .and_then(|s| s.num_rows.get_value().copied())
        .and_then(|rows| u64::try_from(rows).ok())
        .filter(|&rows| rows > 0)
    else {
        return Some(0);
    };
    let rows: u64 = ranges.iter().map(|r| r.end.saturating_sub(r.start)).sum();
    let share = u128::from(size) * u128::from(rows.min(total)) / u128::from(total);
    Some(u64::try_from(share).unwrap_or(size))
}
use datafusion::physical_expr::PhysicalSortExpr;
use datafusion::scalar::ScalarValue;
use vortex_datafusion::VortexAccessPlan;

use crate::fused::memory::FusedReservation;
#[cfg(test)]
use crate::fused::test_support::{
    ClaimGuard, ExecutionLifecycleObserver, WorkerGuard, active_execution_lifecycle_observer,
};
use crate::fused::top_k_scan::PartSortEvidence;

/// Extension wrapper keeping a test [`ClaimGuard`] alive on a claimed
/// [`PartitionedFile`] until the scan stream finishes or is dropped.
#[cfg(test)]
struct ClaimGuardExt {
    /// Held claim guard decremented when the last file/morsel clone drops.
    _guard: Arc<ClaimGuard>,
}

/// Attaches `guard` onto `morsel` and `morsel.file.extensions` via a shared
/// [`Arc<ClaimGuard>`] so the claim stays live across scan opening and
/// streaming and settles to zero as soon as both drop.
#[cfg(test)]
fn with_claim_guard(mut morsel: Morsel, guard: Option<ClaimGuard>) -> Morsel {
    let Some(guard) = guard else {
        return morsel;
    };
    let shared = Arc::new(guard);
    morsel.file.extensions.insert(ClaimGuardExt {
        _guard: Arc::clone(&shared),
    });
    Morsel {
        group_idx: morsel.group_idx,
        file: morsel.file,
        units: morsel.units,
        _claim_guard: Some(shared),
    }
}

/// Newly published slot claim returned by [`MorselScheduler::begin_claim`].
struct StartedClaim {
    /// Segment index owning `[lo..hi)`.
    seg_idx: usize,
    /// Inclusive first unit of the published claim.
    lo: u32,
    /// Exclusive upper unit of the published claim.
    hi: u32,
    /// Active per-execution claim guard when a test observer is attached.
    #[cfg(test)]
    claim_guard: Option<ClaimGuard>,
}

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

/// Returns the rows `file` schedules without IO: the sum of its normalized
/// [`VortexAccessPlan`] row ranges (all of them, not only a single range),
/// else `None` for a selection-only plan or a byte [`FileRange`] (whose rows
/// the whole-file statistic does not describe), else the whole-file
/// row-count statistic.
#[must_use]
pub(crate) fn planned_file_rows(file: &PartitionedFile) -> Option<u64> {
    if let Some(plan) = file.extensions.get::<VortexAccessPlan>() {
        if let Some(ranges) = plan.row_ranges() {
            return Some(ranges.iter().map(|r| r.end.saturating_sub(r.start)).sum());
        }
        if plan.selection().is_some() {
            return None;
        }
    }
    if file.range.is_some() {
        return None;
    }
    file.statistics
        .as_ref()
        .and_then(|s| s.num_rows.get_value().copied())
        .map(|r| u64::try_from(r).unwrap_or(u64::MAX))
}

/// One contiguous scan unit executed directly by a single worker.
#[derive(Debug, Clone)]
pub(crate) struct Morsel {
    /// Original `file_group` index (passed to `VortexSource::open_scan_batches` for metrics).
    pub(crate) group_idx: usize,
    /// `PartitionedFile` narrowed to this morsel's contiguous byte or row range.
    pub(crate) file: PartitionedFile,
    /// Number of scheduler units spanned by this morsel (`hi - lo`).
    pub(crate) units: u32,
    /// Shared per-execution claim guard when a test observer is attached.
    #[cfg(test)]
    _claim_guard: Option<Arc<ClaimGuard>>,
}

impl Morsel {
    /// Returns the rows this morsel schedules per [`planned_file_rows`], or
    /// `0` when they are unknown without IO.
    #[must_use]
    pub(crate) fn scheduled_rows(&self) -> u64 {
        planned_file_rows(&self.file).unwrap_or(0)
    }

    /// Constructs a [`Morsel`] covering `units` scheduler units of `file`
    /// without attaching a scheduler claim guard.
    #[must_use]
    pub(crate) const fn new(group_idx: usize, file: PartitionedFile, units: u32) -> Self {
        Self {
            group_idx,
            file,
            units,
            #[cfg(test)]
            _claim_guard: None,
        }
    }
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

/// Projection and dictionary binding identity attached to a [`PartitionedFile`]
/// so [`MorselScheduler`] only coalesces adjacent spans sharing the same file,
/// partition, projection, and dictionary binding.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaimCoalesceBinding {
    /// Stable projection identifier for the scan.
    pub(crate) projection_id: u64,
    /// Stable dictionary binding identifier for the span.
    pub(crate) dict_binding_id: u64,
}

/// Borrowed span coordinates returned by [`RunningClaim::next_span_meta`]
/// without cloning `PartitionedFile` or `Extensions`.
#[cfg(any(test, feature = "test-support"))]
pub(crate) struct ClaimSpanMeta<'a> {
    /// Object path of the claimed file segment.
    pub(crate) location: &'a str,
    /// Owning `file_groups` index.
    pub(crate) group_idx: usize,
    /// Optional explicit row or byte range for this span.
    pub(crate) range: Option<(u64, u64)>,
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

    /// Returns `true` when `file` schedules as one indivisible
    /// [`SegmentKind::WholeFile`] unit: once `segment_count` physical
    /// segments fill the round of `workers`, subdividing an unplanned file
    /// that fits one granule only repeats its open and preparation on
    /// several workers without adding parallelism.
    fn stays_whole(file: &PartitionedFile, segment_count: usize, workers: usize) -> bool {
        segment_count >= workers
            && file.extensions.get::<VortexAccessPlan>().is_none()
            && file_scanned_bytes(file) as u64 <= Self::granule_bytes(file)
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

    /// Computes the [`ClaimSpanMeta`] coordinates for global unit span
    /// `[lo..hi)` within `[self.unit_start..self.unit_end)` without cloning
    /// `base_file` or `Extensions`.
    #[cfg(any(test, feature = "test-support"))]
    fn span_meta(&self, lo: u32, hi: u32) -> ClaimSpanMeta<'_> {
        debug_assert!(lo >= self.unit_start && lo < hi && hi <= self.unit_end);
        let rel_lo = u64::from(lo - self.unit_start);
        let rel_hi = u64::from(hi - self.unit_start);
        let range = match self.kind {
            SegmentKind::WholeFile | SegmentKind::CoalescedFile => self
                .base_file
                .extensions
                .get::<VortexAccessPlan>()
                .and_then(VortexAccessPlan::row_range)
                .map(|r| (r.start, r.end))
                .or_else(|| {
                    self.base_file.range.as_ref().map(|r| {
                        (
                            u64::try_from(r.start.max(0)).unwrap_or(0),
                            u64::try_from(r.end.max(0)).unwrap_or(0),
                        )
                    })
                }),
            SegmentKind::ByteRange { start, end, step } => {
                let lo_i64 = i64::try_from(rel_lo).unwrap_or(0);
                let hi_i64 = i64::try_from(rel_hi).unwrap_or(1);
                let byte_start = start.saturating_add(lo_i64.saturating_mul(step)).min(end);
                let byte_end = start.saturating_add(hi_i64.saturating_mul(step)).min(end);
                Some((
                    u64::try_from(byte_start.max(0)).unwrap_or(0),
                    u64::try_from(byte_end.max(0)).unwrap_or(0),
                ))
            }
            SegmentKind::RowRange { start, end, step } => {
                let row_start = start.saturating_add(rel_lo.saturating_mul(step)).min(end);
                let row_end = start.saturating_add(rel_hi.saturating_mul(step)).min(end);
                Some((row_start, row_end))
            }
        };
        ClaimSpanMeta {
            location: self.base_file.object_meta.location.as_ref(),
            group_idx: self.group_idx,
            range,
        }
    }

    /// Returns the rows global unit range `[lo..hi)` schedules on a
    /// [`SegmentKind::RowRange`] segment (clipped to its end), or `None` when
    /// the segment's units are bytes or whole files.
    fn scheduled_rows(&self, lo: u32, hi: u32) -> Option<u64> {
        let SegmentKind::RowRange { start, end, step } = self.kind else {
            return None;
        };
        let row_at = |unit: u32| {
            let rel = u64::from(unit.saturating_sub(self.unit_start));
            start.saturating_add(rel.saturating_mul(step)).min(end)
        };
        Some(row_at(hi) - row_at(lo))
    }

    /// Materializes one contiguous [`Morsel`] covering global unit range
    /// `[lo..hi)` within `[self.unit_start..self.unit_end)`.
    ///
    /// # Panics
    ///
    /// Debug builds panic if `[lo..hi)` is empty or leaves the segment.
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
            #[cfg(test)]
            _claim_guard: None,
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

/// Maximum rows [`RunningClaim::next_scan_morsel`] coalesces into one
/// contiguous morsel (matching `VORTEX_EXECUTION_BATCH_ROWS`).
pub(crate) const MAX_COALESCED_CLAIM_ROWS: u64 = 65_536;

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
    /// Units [`Self::next_scan_morsel`] coalesces per morsel, fixed by the
    /// claim's first morsel: `None` until then, `Some(0)` when its windows
    /// cannot coalesce.
    coalesce_units: Option<u32>,
    #[cfg(test)]
    _claim_guard: Option<ClaimGuard>,
}

impl RunningClaim {
    /// Atomically advances this running claim and returns the next contiguous
    /// [`Morsel`], or `None` once all units in this claim have been consumed
    /// (or split away by an idle peer).
    pub(crate) fn next_morsel(&self) -> Option<Morsel> {
        self.scheduler.advance_owner(self.slot_idx)
    }

    /// Returns the next contiguous morsel of this claim, coalescing
    /// non-selective row or byte windows up to [`MAX_COALESCED_CLAIM_ROWS`]
    /// rows (or eight byte units) when `coalesce` holds. Each call reserves
    /// only the units it returns, so the unstarted suffix stays stealable and
    /// a cancelled worker leaves it with the scheduler. Callers pass
    /// `coalesce = false` under a scan limit, where whole granules bound how
    /// far a scan reads past the limit.
    pub(crate) fn next_scan_morsel(&mut self, coalesce: bool) -> Option<Morsel> {
        if !coalesce {
            return self.next_morsel();
        }
        match self.coalesce_units {
            Some(0) => self.next_morsel(),
            Some(units) => self.next_coalesced_morsel_bounded(units),
            None => {
                let mut first = self.next_morsel()?;
                self.coalesce_units = Some(self.coalesce_first_morsel(&mut first));
                Some(first)
            }
        }
    }

    /// Extends `first` with the claim's next adjacent units up to
    /// [`MAX_COALESCED_CLAIM_ROWS`] rows for a selection-free row window, or
    /// up to eight byte units for a byte window, returning the units each
    /// later morsel of the claim coalesces (`0` disables coalescing).
    fn coalesce_first_morsel(&self, first: &mut Morsel) -> u32 {
        if let Some(plan) = first.file.extensions.get::<VortexAccessPlan>() {
            if plan.selection().is_some() {
                return 0;
            }
            let Some(r) = plan.row_range() else {
                return 0;
            };
            let first_rows = r.end.saturating_sub(r.start);
            if first_rows == 0 {
                return 0;
            }
            let rows_per_unit = (first_rows / u64::from(first.units).max(1)).max(1);
            let target_units = u32::try_from(
                (MAX_COALESCED_CLAIM_ROWS / rows_per_unit).max(u64::from(first.units)),
            )
            .unwrap_or(u32::MAX);
            let extra_units =
                u32::try_from(MAX_COALESCED_CLAIM_ROWS.saturating_sub(first_rows) / rows_per_unit)
                    .unwrap_or(u32::MAX);
            if extra_units > 0
                && let Some(next) = self.next_coalesced_morsel_bounded(extra_units)
                && let Some(next_r) = next
                    .file
                    .extensions
                    .get::<VortexAccessPlan>()
                    .and_then(VortexAccessPlan::row_range)
            {
                first
                    .file
                    .extensions
                    .insert(VortexAccessPlan::default().with_row_range(r.start..next_r.end));
                first.units = first.units.saturating_add(next.units);
            }
            return target_units;
        }
        let Some(fr) = first.file.range.clone().filter(|_| first.units >= 1) else {
            return 0;
        };
        let target_units = first.units.saturating_mul(8);
        let extra_units = target_units.saturating_sub(first.units);
        if extra_units > 0
            && let Some(next) = self.next_coalesced_morsel_bounded(extra_units)
            && let Some(next_fr) = next.file.range.as_ref()
            && next_fr.start == fr.end
        {
            first.file.range = Some(FileRange {
                start: fr.start,
                end: next_fr.end,
            });
            first.units = first.units.saturating_add(next.units);
        }
        target_units
    }

    /// Atomically advances this running claim using the same lock-free slot
    /// transition as [`Self::next_morsel`] and returns the next span's
    /// [`ClaimSpanMeta`] coordinates without allocating a cloned
    /// [`PartitionedFile`].
    #[cfg(feature = "test-support")]
    #[must_use]
    pub(crate) fn next_span_meta(&self) -> Option<ClaimSpanMeta<'_>> {
        let slot = &self.scheduler.slots[self.slot_idx];
        let (lo, hi) = slot.advance(slot.step())?;
        let seg_idx = self.scheduler.segment_for_unit(lo)?;
        Some(self.scheduler.segments[seg_idx].span_meta(lo, hi))
    }

    /// Atomically advances up to `max_units` contiguous units (`>= 1`) of this
    /// running claim into one bounded [`Morsel`], preserving any unstarted tail
    /// units in the slot for idle peers to steal.
    pub(crate) fn next_coalesced_morsel_bounded(&self, max_units: u32) -> Option<Morsel> {
        let step = max_units.max(1);
        let (lo, hi) = self.scheduler.slots[self.slot_idx].advance(step)?;
        Some(self.scheduler.segments[self.seg_idx].materialize(lo, hi))
    }

    /// Atomically advances one bounded [`Morsel`] capped at `max_rows` (for
    /// [`SegmentKind::RowRange`]) or `max_bytes` (for [`SegmentKind::ByteRange`]),
    /// preserving any unstarted tail units in the active slot for peer stealing.
    pub(crate) fn next_bounded_morsel(&self, max_rows: u64, max_bytes: u64) -> Option<Morsel> {
        let max_units = match self.scheduler.segments[self.seg_idx].kind {
            SegmentKind::RowRange { step, .. } => {
                u32::try_from((max_rows.max(1) / step.max(1)).max(1)).unwrap_or(u32::MAX)
            }
            SegmentKind::ByteRange { step, .. } => {
                let s = step.cast_unsigned().max(1);
                u32::try_from((max_bytes.max(1) / s).max(1)).unwrap_or(u32::MAX)
            }
            SegmentKind::WholeFile | SegmentKind::CoalescedFile => 1,
        };
        self.next_coalesced_morsel_bounded(max_units)
    }

    /// Atomically advances up to `max_units` contiguous units (`>= 1`) while
    /// polling `cancel` before claiming; on cancellation, clears any unstarted
    /// remainder from the active slot immediately.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is already cancelled.
    #[cfg(test)]
    pub(crate) fn next_coalesced_morsel_cancellable(
        &self,
        max_units: u32,
        cancel: &CancellationToken,
    ) -> DataFusionResult<Option<Morsel>> {
        if cancel.is_cancelled() {
            self.scheduler.slots[self.slot_idx].clear_if_owned(self.claim_lo, self.claim_hi);
            return Err(DataFusionError::Execution(
                "morsel claim cancelled".to_owned(),
            ));
        }
        Ok(self.next_coalesced_morsel_bounded(max_units))
    }

    /// Atomically advances up to `max_units` contiguous units (`>= 1`) and
    /// returns the span's [`ClaimSpanMeta`] without cloning [`PartitionedFile`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn next_coalesced_span_meta(&self, max_units: u32) -> Option<ClaimSpanMeta<'_>> {
        let step = max_units.max(1);
        let (lo, hi) = self.scheduler.slots[self.slot_idx].advance(step)?;
        let seg_idx = self.scheduler.segment_for_unit(lo)?;
        Some(self.scheduler.segments[seg_idx].span_meta(lo, hi))
    }

    /// Atomically consumes all remaining unstarted units of this running claim
    /// as a single contiguous [`Morsel`] so the worker opens the file and
    /// builds one scan per claim rather than once per atomic unit.
    pub(crate) fn take_coalesced_morsel(&self) -> Option<Morsel> {
        self.next_coalesced_morsel_bounded(u32::MAX)
    }

    /// Records `units` skipped unread on this claim's active slot (e.g. when
    /// zone-map or range pruning yields zero batches for a morsel).
    #[inline]
    pub(crate) fn record_skipped(&self, units: u32) {
        if units > 0 {
            self.scheduler.slots[self.slot_idx].record_skipped(units);
        }
    }

    /// Returns the rows this claim was scheduled over when its segment is a
    /// row range (all its granules, including any a peer later splits away),
    /// or `None` when its units are bytes or whole files.
    #[must_use]
    pub(crate) fn scheduled_rows(&self) -> Option<u64> {
        self.scheduler.segments[self.seg_idx].scheduled_rows(self.claim_lo, self.claim_hi)
    }

    /// Returns the number of unstarted units currently remaining in this claim.
    #[cfg(any(test, feature = "test-support"))]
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
    /// Per-execution test observer bound when this scheduler was created.
    #[cfg(test)]
    observer: Option<ExecutionLifecycleObserver>,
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

    /// Pre-admits scheduling structures against `reservation` and builds a
    /// [`MorselScheduler`] that partitions eligible whole files with known row
    /// counts (`resolve_rows`) into dynamic [`SegmentKind::RowRange`] claims,
    /// preserving existing [`VortexAccessPlan`] and [`FileRange`] boundaries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` refuses
    /// the scheduling footprint before allocation.
    pub(crate) fn try_new_row_partitioned_reserved(
        file_scan_config: &FileScanConfig,
        worker_count: usize,
        extra_seed_bytes: usize,
        reservation: &mut FusedReservation,
        mut resolve_rows: impl FnMut(&PartitionedFile) -> Option<u64>,
    ) -> DataFusionResult<Self> {
        let workers = worker_count.max(1);
        let (segment_count, owned_file_bytes, max_single_file_bytes) =
            count_segments_and_file_bytes(file_scan_config);
        let scheduler_bytes = size_of::<Self>()
            .saturating_add(segment_count.saturating_mul(size_of::<ClaimSegment>()))
            .saturating_add(workers.saturating_mul(size_of::<ActiveClaimSlot>()))
            .saturating_add(owned_file_bytes)
            .saturating_add(workers.saturating_mul(max_single_file_bytes));
        let target_bytes = reservation
            .reserved()
            .saturating_add(scheduler_bytes.saturating_add(extra_seed_bytes));
        reservation.sync_exact(target_bytes)?;
        Ok(Self::build_row_partitioned_with_capacity(
            file_scan_config,
            workers,
            segment_count,
            &mut resolve_rows,
        ))
    }

    /// Builds [`ClaimSegment`]s preferring [`SegmentKind::RowRange`] whenever
    /// `resolve_rows` yields a known row count for an unsplit whole file,
    /// except that a file [`ClaimSegment::stays_whole`] keeps is one
    /// [`SegmentKind::WholeFile`] unit, opened by exactly one worker.
    fn build_row_partitioned_with_capacity(
        file_scan_config: &FileScanConfig,
        workers: usize,
        segment_count: usize,
        resolve_rows: &mut impl FnMut(&PartitionedFile) -> Option<u64>,
    ) -> Self {
        let mut segments = Vec::with_capacity(segment_count);
        let mut total_units = 0_u32;
        let positions = u32::MAX / u32::try_from(segment_count).unwrap_or(u32::MAX).max(1);

        for (group_idx, fg) in file_scan_config.file_groups.iter().enumerate() {
            for file in fg.files() {
                if ClaimSegment::stays_whole(file, segment_count, workers) {
                    push_whole_file_segment(
                        group_idx,
                        file.clone(),
                        SegmentKind::WholeFile,
                        &mut segments,
                        &mut total_units,
                    );
                } else if file.range.is_none()
                    && file.extensions.get::<VortexAccessPlan>().is_none()
                    && let Some(row_count) = resolve_rows(file)
                    && row_count > 0
                {
                    let scan_cache = vortex::layout::scan::v2::ScanCache::default();
                    let mut base_file = file.clone();
                    base_file.extensions.insert(scan_cache);
                    let (unit_count, step) = scan_geometry(row_count, positions);
                    let unit_start = total_units;
                    let unit_end = unit_start.saturating_add(unit_count);
                    total_units = unit_end;
                    segments.push(ClaimSegment {
                        group_idx,
                        base_file: Arc::new(base_file),
                        unit_start,
                        unit_end,
                        kind: SegmentKind::RowRange {
                            start: 0,
                            end: row_count,
                            step,
                        },
                    });
                } else {
                    push_file_segments(group_idx, file, positions, &mut segments, &mut total_units);
                }
            }
        }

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
            #[cfg(test)]
            observer: active_execution_lifecycle_observer(),
        }
    }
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

    /// Pre-admits scheduling structures against `reservation`, builds the
    /// scheduler, and coalesces adjacent eligible spans from the same file,
    /// partition, projection, and [`ClaimCoalesceBinding`] up to
    /// `max_coalesced_units` while preserving work-stealing and cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` refuses
    /// the scheduling footprint before allocation.
    #[cfg(test)]
    pub(crate) fn try_new_coalesced_reserved(
        file_scan_config: &FileScanConfig,
        worker_count: usize,
        max_coalesced_units: u32,
        extra_seed_bytes: usize,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<Self> {
        let mut sched = Self::try_new_reserved(
            file_scan_config,
            worker_count,
            extra_seed_bytes,
            reservation,
        )?;
        coalesce_adjacent_eligible_segments(&mut sched.segments, max_coalesced_units.max(1));
        sched.total_units = sched.segments.last().map_or(0, |s| s.unit_end);
        sched.startup_units = if sched.slots.len() <= 1 {
            sched.total_units.max(1)
        } else {
            startup_claim_units(sched.total_units, sched.slots.len())
        };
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
                if ClaimSegment::stays_whole(file, segment_count, workers) {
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
            #[cfg(test)]
            observer: active_execution_lifecycle_observer(),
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
            coalesce_split_range_segments(
                file_scan_config,
                raw_file_count,
                &mut segments,
                &mut total_units,
            );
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
            #[cfg(test)]
            observer: active_execution_lifecycle_observer(),
        }
    }

    /// Enters a worker lifecycle guard on this scheduler's attached test
    /// observer, if one was active when the scheduler was constructed.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn enter_worker(&self) -> Option<WorkerGuard> {
        self.observer
            .as_ref()
            .map(ExecutionLifecycleObserver::enter_worker)
    }

    /// Enters a scheduler-claim lifecycle guard on this scheduler's attached
    /// test observer, if one was active when the scheduler was constructed.
    #[cfg(test)]
    #[must_use]
    fn enter_claim(&self) -> Option<ClaimGuard> {
        self.observer
            .as_ref()
            .map(ExecutionLifecycleObserver::enter_claim)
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
    fn begin_claim(&self, slot_idx: usize) -> Option<StartedClaim> {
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
        Some(StartedClaim {
            seg_idx,
            lo,
            hi,
            #[cfg(test)]
            claim_guard: self.enter_claim(),
        })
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
        let morsel = self.segments[seg_idx].materialize(lo, hi);
        #[cfg(test)]
        let morsel = with_claim_guard(morsel, self.enter_claim());
        Some(morsel)
    }

    /// Continues the worker's active claim or publishes fresh work on drain.
    pub(crate) fn next_for_worker(&self, worker_idx: usize) -> Option<Morsel> {
        let slot_idx = worker_idx % self.slots.len();
        if let Some(morsel) = self.advance_owner(slot_idx) {
            #[cfg(test)]
            let morsel = with_claim_guard(morsel, self.enter_claim());
            return Some(morsel);
        }
        let started = self.begin_claim(slot_idx)?;
        let morsel = self.advance_owner(slot_idx)?;
        #[cfg(not(test))]
        let _ = started;
        #[cfg(test)]
        let morsel = with_claim_guard(morsel, started.claim_guard);
        Some(morsel)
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

    /// Returns the number of worker slots currently holding an active running
    /// claim with unstarted units (test-only helper).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub(crate) fn active_slot_count(&self) -> usize {
        self.slots.iter().filter(|s| s.remaining() > 0).count()
    }

    /// Claims a splittable [`RunningClaim`] for `worker_idx` via lock-free
    /// atomic CAS (width-dependent startup claim from the global cursor, or
    /// tail-splitting the busiest running peer claim once the cursor drains).
    pub(crate) fn claim_for_worker(self: &Arc<Self>, worker_idx: usize) -> Option<RunningClaim> {
        let slot_idx = worker_idx % self.slots.len();
        let started = self.begin_claim(slot_idx)?;
        Some(RunningClaim {
            scheduler: Arc::clone(self),
            slot_idx,
            seg_idx: started.seg_idx,
            claim_lo: started.lo,
            claim_hi: started.hi,
            coalesce_units: None,
            #[cfg(test)]
            _claim_guard: started.claim_guard,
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

/// Merges overlapping or contiguous byte `ranges` for `file` and appends
/// the resulting [`SegmentKind::CoalescedFile`] or [`SegmentKind::WholeFile`]
/// segments.
fn push_coalesced_ranges(
    group_idx: usize,
    file: &PartitionedFile,
    size_i64: i64,
    mut ranges: Vec<(i64, i64)>,
    segments: &mut Vec<ClaimSegment>,
    total_units: &mut u32,
) {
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
        push_whole_file_segment(group_idx, coalesced, kind, segments, total_units);
    }
}

/// Coalesces multiple split-range entries referring to the same physical file
/// and appends all resulting per-file segments.
fn coalesce_split_range_segments(
    file_scan_config: &FileScanConfig,
    raw_file_count: usize,
    segments: &mut Vec<ClaimSegment>,
    total_units: &mut u32,
) {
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
                push_coalesced_ranges(group_idx, file, size_i64, ranges, segments, total_units);
                continue;
            }
        }
        consumed[idx] = true;
        push_whole_file_segment(
            group_idx,
            file.clone(),
            SegmentKind::WholeFile,
            segments,
            total_units,
        );
    }
}

/// Replaces `segments[idx]` with one or more [`SegmentKind::RowRange`] segments
/// derived from `row_ranges`, returning the number of segments inserted (`0` if
/// `row_ranges` has no non-empty range or `cursor` is exhausted).
fn split_row_range_tail_segment(
    segments: &mut Vec<ClaimSegment>,
    idx: usize,
    row_ranges: &[std::ops::Range<u64>],
    target_slices: usize,
    cursor: &mut u32,
) -> usize {
    let non_empty_count = row_ranges.iter().filter(|r| r.end > r.start).count();
    if non_empty_count == 0 {
        return 0;
    }
    let group_idx = segments[idx].group_idx;
    let base_file = Arc::clone(&segments[idx].base_file);
    let slices_per_range = target_slices.div_ceil(non_empty_count).max(1);
    let mut inserted = 0_usize;
    for range in row_ranges {
        let total_rows = range.end.saturating_sub(range.start);
        if total_rows == 0 {
            continue;
        }
        let avail = u32::MAX.saturating_sub(*cursor);
        if avail == 0 {
            break;
        }
        let positions = u32::try_from(slices_per_range).unwrap_or(avail).min(avail);
        let (unit_count, step) = scan_geometry(total_rows, positions);
        let unit_start = *cursor;
        let unit_end = (*cursor).saturating_add(unit_count);
        *cursor = unit_end;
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
    inserted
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
        let base_file = Arc::clone(&segments[idx].base_file);

        if let Some(plan) = base_file.extensions.get::<VortexAccessPlan>() {
            if let Some(row_ranges) = plan.row_ranges() {
                let inserted = split_row_range_tail_segment(
                    segments,
                    idx,
                    row_ranges,
                    target_slices,
                    &mut cursor,
                );
                if inserted > 0 {
                    idx += inserted;
                    continue;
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

/// Returns `true` when `lhs` and `rhs` belong to the same file, partition,
/// projection, and dictionary binding so adjacent spans may coalesce.
#[cfg(test)]
fn segments_share_binding(lhs: &ClaimSegment, rhs: &ClaimSegment) -> bool {
    if lhs.group_idx != rhs.group_idx {
        return false;
    }
    let lf = &lhs.base_file;
    let rf = &rhs.base_file;
    if lf.object_meta.location != rf.object_meta.location
        || lf.object_meta.size != rf.object_meta.size
        || lf.object_meta.e_tag != rf.object_meta.e_tag
        || lf.object_meta.version != rf.object_meta.version
        || lf.partition_values != rf.partition_values
    {
        return false;
    }
    let l_bind = lf.extensions.get::<ClaimCoalesceBinding>().copied();
    let r_bind = rf.extensions.get::<ClaimCoalesceBinding>().copied();
    if l_bind != r_bind {
        return false;
    }
    let l_sel = lf
        .extensions
        .get::<VortexAccessPlan>()
        .and_then(VortexAccessPlan::selection)
        .is_some();
    let r_sel = rf
        .extensions
        .get::<VortexAccessPlan>()
        .and_then(VortexAccessPlan::selection)
        .is_some();
    !l_sel && !r_sel
}

/// Attempts to merge `rhs` into `lhs` when both are adjacent, share binding and
/// file/partition identity, and stay within `max_units`.
#[cfg(test)]
fn try_merge_adjacent_segment(lhs: &mut ClaimSegment, rhs: &ClaimSegment, max_units: u32) -> bool {
    if !segments_share_binding(lhs, rhs) {
        return false;
    }
    let lhs_units = lhs.unit_end.saturating_sub(lhs.unit_start);
    let rhs_units = rhs.unit_end.saturating_sub(rhs.unit_start);
    let Some(merged_units) = lhs_units.checked_add(rhs_units) else {
        return false;
    };
    if merged_units > max_units {
        return false;
    }
    match (&mut lhs.kind, &rhs.kind) {
        (
            SegmentKind::RowRange {
                end: lhs_end,
                step: lhs_step,
                ..
            },
            SegmentKind::RowRange {
                start: rhs_start,
                end: rhs_end,
                step: rhs_step,
            },
        ) if *lhs_end == *rhs_start && *lhs_step == *rhs_step => {
            *lhs_end = *rhs_end;
            lhs.unit_end = lhs.unit_start.saturating_add(merged_units);
            true
        }
        (
            SegmentKind::ByteRange {
                end: lhs_end,
                step: lhs_step,
                ..
            },
            SegmentKind::ByteRange {
                start: rhs_start,
                end: rhs_end,
                step: rhs_step,
            },
        ) if *lhs_end == *rhs_start && *lhs_step == *rhs_step => {
            *lhs_end = *rhs_end;
            lhs.unit_end = lhs.unit_start.saturating_add(merged_units);
            true
        }
        _ => false,
    }
}

/// Coalesces adjacent eligible spans in-place up to `max_units`, renumbering
/// contiguous global unit ranges `[unit_start..unit_end)`.
#[cfg(test)]
fn coalesce_adjacent_eligible_segments(segments: &mut Vec<ClaimSegment>, max_units: u32) {
    if segments.len() <= 1 {
        return;
    }
    let units0 = segments[0].unit_end.saturating_sub(segments[0].unit_start);
    segments[0].unit_start = 0;
    segments[0].unit_end = units0;
    let mut write_idx = 0_usize;
    for read_idx in 1..segments.len() {
        let (head, tail) = segments.split_at_mut(read_idx);
        if try_merge_adjacent_segment(&mut head[write_idx], &tail[0], max_units) {
            continue;
        }
        write_idx += 1;
        let units = tail[0].unit_end.saturating_sub(tail[0].unit_start);
        let start = head[write_idx - 1].unit_end;
        tail[0].unit_start = start;
        tail[0].unit_end = start.saturating_add(units);
        if write_idx != read_idx {
            segments.swap(write_idx, read_idx);
        }
    }
    segments.truncate(write_idx + 1);
}

#[cfg(test)]
mod tests;
