//! Execution telemetry counters for fused `COUNT(DISTINCT)` with ordinary
//! aggregate riders.
//!
//! Workers accumulate counts in local plain integers and flush once per worker
//! or completed owner merge so the hot loops perform zero per-row atomics.

use std::sync::atomic::{AtomicU64, Ordering};

/// Point-in-time snapshot of all 14 distinct-operator execution counters.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DistinctMetricsSnapshot {
    /// Total rows received from input tiles/batches before selection filtering.
    pub input_rows: u64,
    /// Qualifying rows admitted after selection/filter masks.
    pub qualifying_rows: u64,
    /// Duplicate pairs absorbed locally (consecutive-run cache + `LocalDedupFront`)
    /// before emitting to partition backing.
    pub local_duplicate_hits: u64,
    /// Compact pairs emitted into partition backing after local duplicate suppression.
    pub emitted_pairs: u64,
    /// Total partition rows/pairs assigned across merge owners.
    pub owner_partition_rows: u64,
    /// Total admitted partition payload bytes assigned across merge owners.
    pub owner_partition_bytes: u64,
    /// Maximum single-owner pair scratch capacity (bytes) provisioned across
    /// active layouts.
    pub owner_scratch_capacity: u64,
    /// Number of times an owner reused an already-allocated `PairScratch`
    /// across completed leaves or partitions.
    pub owner_scratch_reuses: u64,
    /// Peak distinct-pair occupancy observed in an owner dedup table.
    pub dedup_occupancy: u64,
    /// Number of bounded pair-insertion failures that triggered refinement.
    pub bounded_insert_failures: u64,
    /// Number of disjoint-routing-bit subdivision retries executed.
    pub subdivision_retries: u64,
    /// Total qualifying row contributions applied to ordinary rider accumulators
    /// before DISTINCT suppression.
    pub rider_contributions: u64,
    /// Number of hash-table rehashes (index growths/promotions) performed during
    /// owner dedup.
    pub rehashes: u64,
    /// Number of pairs physically rescattered into new destination buffers during
    /// merge (`0` for borrowed sub-split replay).
    pub rescattered_pairs: u64,
}

/// Atomic telemetry collector shared across workers and merge owners of one
/// [`crate::oracle::fused::distinct_exec::FusedDistinctRidersExec`] execution.
#[derive(Debug, Default)]
pub(crate) struct DistinctExecutionMetrics {
    /// Total input rows read before selection filtering.
    input_rows: AtomicU64,
    /// Qualifying rows surviving selection/filter masks.
    qualifying_rows: AtomicU64,
    /// Duplicate pairs suppressed locally before scatter.
    local_duplicate_hits: AtomicU64,
    /// Pairs emitted into partition backing.
    emitted_pairs: AtomicU64,
    /// Total partition rows/pairs assigned to merge owners.
    owner_partition_rows: AtomicU64,
    /// Total admitted partition payload bytes assigned to merge owners.
    owner_partition_bytes: AtomicU64,
    /// Peak single-owner pair scratch capacity in bytes.
    owner_scratch_capacity: AtomicU64,
    /// Count of owner pair-scratch reuses across leaves/partitions.
    owner_scratch_reuses: AtomicU64,
    /// Peak distinct-pair occupancy observed in an owner dedup table.
    dedup_occupancy: AtomicU64,
    /// Count of bounded pair-insertion failures.
    bounded_insert_failures: AtomicU64,
    /// Count of disjoint-routing-bit subdivision retries.
    subdivision_retries: AtomicU64,
    /// Total qualifying row contributions applied to ordinary riders.
    rider_contributions: AtomicU64,
    /// Count of owner dedup hash-table rehashes.
    rehashes: AtomicU64,
    /// Count of physically rescattered pairs during merge.
    rescattered_pairs: AtomicU64,
}

/// Converts `usize` to `u64` saturating at `u64::MAX`.
#[inline]
fn to_u64(v: usize) -> u64 {
    u64::try_from(v).unwrap_or(u64::MAX)
}

impl DistinctExecutionMetrics {
    /// Records ingest-phase worker counters in one batch update.
    pub(crate) fn record_ingest(
        &self,
        input_rows: usize,
        qualifying_rows: usize,
        local_duplicate_hits: usize,
        emitted_pairs: usize,
        rider_contributions: usize,
    ) {
        self.input_rows
            .fetch_add(to_u64(input_rows), Ordering::Relaxed);
        self.qualifying_rows
            .fetch_add(to_u64(qualifying_rows), Ordering::Relaxed);
        self.local_duplicate_hits
            .fetch_add(to_u64(local_duplicate_hits), Ordering::Relaxed);
        self.emitted_pairs
            .fetch_add(to_u64(emitted_pairs), Ordering::Relaxed);
        self.rider_contributions
            .fetch_add(to_u64(rider_contributions), Ordering::Relaxed);
    }
}

/// Per-owner fold telemetry batch flushed into [`DistinctExecutionMetrics`].
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::oracle::fused) struct OwnerFoldTelemetry {
    /// Maximum combined scratch table capacity (bytes) allocated by one owner
    /// across its simultaneously active layouts.
    pub(in crate::oracle::fused) scratch_capacity: usize,
    /// Number of times this owner reused existing scratch across leaves.
    pub(in crate::oracle::fused) scratch_reuses: u64,
    /// Peak distinct-pair occupancy observed in the owner's dedup table.
    pub(in crate::oracle::fused) dedup_occupancy: usize,
    /// Number of bounded pair-insertion failures observed.
    pub(in crate::oracle::fused) bounded_insert_failures: u64,
    /// Number of disjoint-bit subdivision retries executed.
    pub(in crate::oracle::fused) subdivision_retries: u64,
    /// Number of dedup-table rehashes observed.
    pub(in crate::oracle::fused) rehashes: u64,
    /// Number of pairs physically rescattered into merge-side destination buffers.
    pub(in crate::oracle::fused) rescattered_pairs: u64,
}

impl OwnerFoldTelemetry {
    /// Merges a child or prior-phase telemetry batch into `self`, preserving
    /// peak gauges (`max`) and summing monotonic event counters.
    pub(in crate::oracle::fused) fn merge_from(&mut self, other: Self) {
        self.scratch_capacity = self.scratch_capacity.max(other.scratch_capacity);
        self.scratch_reuses = self.scratch_reuses.saturating_add(other.scratch_reuses);
        self.dedup_occupancy = self.dedup_occupancy.max(other.dedup_occupancy);
        self.bounded_insert_failures = self
            .bounded_insert_failures
            .saturating_add(other.bounded_insert_failures);
        self.subdivision_retries = self
            .subdivision_retries
            .saturating_add(other.subdivision_retries);
        self.rehashes = self.rehashes.saturating_add(other.rehashes);
        self.rescattered_pairs = self
            .rescattered_pairs
            .saturating_add(other.rescattered_pairs);
    }

    /// Returns `true` when any gauge or counter in this batch is non-zero.
    #[inline]
    #[must_use]
    pub(in crate::oracle::fused) const fn is_non_empty(&self) -> bool {
        self.scratch_capacity > 0
            || self.scratch_reuses > 0
            || self.dedup_occupancy > 0
            || self.bounded_insert_failures > 0
            || self.subdivision_retries > 0
            || self.rehashes > 0
            || self.rescattered_pairs > 0
    }
}

impl DistinctExecutionMetrics {
    /// Records scheduled owner-partition volume (`rows` and admitted `bytes`).
    pub(crate) fn record_owner_assignment(&self, rows: usize, bytes: usize) {
        self.owner_partition_rows
            .fetch_add(to_u64(rows), Ordering::Relaxed);
        self.owner_partition_bytes
            .fetch_add(to_u64(bytes), Ordering::Relaxed);
    }

    /// Records owner scratch capacity, reuse count, occupancy, bounded insert
    /// failures, subdivision retries, rehashes, and rescattered pairs.
    pub(super) fn record_owner_fold(&self, delta: OwnerFoldTelemetry) {
        self.owner_scratch_capacity
            .fetch_max(to_u64(delta.scratch_capacity), Ordering::Relaxed);
        self.owner_scratch_reuses
            .fetch_add(delta.scratch_reuses, Ordering::Relaxed);
        self.dedup_occupancy
            .fetch_max(to_u64(delta.dedup_occupancy), Ordering::Relaxed);
        self.bounded_insert_failures
            .fetch_add(delta.bounded_insert_failures, Ordering::Relaxed);
        self.subdivision_retries
            .fetch_add(delta.subdivision_retries, Ordering::Relaxed);
        self.rehashes.fetch_add(delta.rehashes, Ordering::Relaxed);
        self.rescattered_pairs
            .fetch_add(delta.rescattered_pairs, Ordering::Relaxed);
    }
}

impl DistinctExecutionMetrics {
    /// Captures a point-in-time [`DistinctMetricsSnapshot`] of all 14 counters.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn snapshot(&self) -> DistinctMetricsSnapshot {
        DistinctMetricsSnapshot {
            input_rows: self.input_rows.load(Ordering::Relaxed),
            qualifying_rows: self.qualifying_rows.load(Ordering::Relaxed),
            local_duplicate_hits: self.local_duplicate_hits.load(Ordering::Relaxed),
            emitted_pairs: self.emitted_pairs.load(Ordering::Relaxed),
            owner_partition_rows: self.owner_partition_rows.load(Ordering::Relaxed),
            owner_partition_bytes: self.owner_partition_bytes.load(Ordering::Relaxed),
            owner_scratch_capacity: self.owner_scratch_capacity.load(Ordering::Relaxed),
            owner_scratch_reuses: self.owner_scratch_reuses.load(Ordering::Relaxed),
            dedup_occupancy: self.dedup_occupancy.load(Ordering::Relaxed),
            bounded_insert_failures: self.bounded_insert_failures.load(Ordering::Relaxed),
            subdivision_retries: self.subdivision_retries.load(Ordering::Relaxed),
            rider_contributions: self.rider_contributions.load(Ordering::Relaxed),
            rehashes: self.rehashes.load(Ordering::Relaxed),
            rescattered_pairs: self.rescattered_pairs.load(Ordering::Relaxed),
        }
    }
}
