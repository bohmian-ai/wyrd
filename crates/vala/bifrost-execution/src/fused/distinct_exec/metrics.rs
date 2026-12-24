//! Execution telemetry counters for fused `COUNT(DISTINCT)` with ordinary
//! aggregate riders.
//!
//! Workers accumulate counts locally and flush once per worker or owner stage
//! so hot probe loops perform zero per-row atomics.

use std::sync::atomic::{AtomicU64, Ordering};

/// Point-in-time snapshot of all 14 distinct-operator execution counters.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DistinctMetricsSnapshot {
    /// Total rows received from input tiles/batches before selection filtering.
    pub input_rows: u64,
    /// Qualifying rows admitted after selection/filter masks.
    pub qualifying_rows: u64,
    /// Duplicate pairs absorbed locally before emitting to partition backing.
    pub local_duplicate_hits: u64,
    /// Compact pairs emitted into partition backing after local suppression.
    pub emitted_pairs: u64,
    /// Total partition rows/pairs assigned across merge owners.
    pub owner_partition_rows: u64,
    /// Total admitted partition payload bytes assigned across merge owners.
    pub owner_partition_bytes: u64,
    /// Maximum single-owner scratch capacity (bytes) provisioned across active owners.
    pub owner_scratch_capacity: u64,
    /// Number of times an owner reused already-allocated scratch across leaves or partitions.
    pub owner_scratch_reuses: u64,
    /// Peak distinct-pair occupancy observed in an owner dedup table.
    pub dedup_occupancy: u64,
    /// Number of bounded pair-insertion failures that triggered refinement.
    pub bounded_insert_failures: u64,
    /// Number of disjoint-routing-bit subdivision retries executed.
    pub subdivision_retries: u64,
    /// Total qualifying row contributions applied to ordinary rider accumulators.
    pub rider_contributions: u64,
    /// Number of pairs physically rescattered during merge.
    #[cfg(test)]
    pub rescattered_pairs: u64,
    /// Maximum estimated records in any single partition during merge dispatch.
    pub max_partition_records: u64,
    /// Whether group-hash routing (`1`) or full pair routing (`0`) was selected.
    pub group_routed: u64,
    /// Whether runtime skew resplit (`resplit_skewed_group_stores`) ran (`1`) or not (`0`).
    pub resplit_triggered: u64,
    /// Number of bounded region-growth retries executed during two-round owner merge.
    pub region_growth_retries: u64,
    /// Widest pair record, in `u64` words, any ingest worker of the
    /// execution emitted.
    pub pair_record_words: u64,
    /// Records two-round owners spilled to their Round-2 stores.
    #[cfg(test)]
    pub round2_spilled_records: u64,
    /// Words two-round owners replayed from their Round-2 stores.
    #[cfg(test)]
    pub round2_replayed_words: u64,
}

/// Atomic telemetry collector shared across workers and merge owners of one
/// [`super::FusedDistinctRidersExec`] execution.
///
/// Only the 7 counters read by [`Self::work_diag_counts`] compile in
/// production; the 10 snapshot-only counters are compiled under `#[cfg(test)]`.
#[derive(Debug, Default)]
pub(crate) struct DistinctExecutionMetrics {
    #[cfg(test)]
    input_rows: AtomicU64,
    #[cfg(test)]
    qualifying_rows: AtomicU64,
    #[cfg(test)]
    local_duplicate_hits: AtomicU64,
    emitted_pairs: AtomicU64,
    #[cfg(test)]
    owner_partition_rows: AtomicU64,
    #[cfg(test)]
    owner_partition_bytes: AtomicU64,
    #[cfg(test)]
    owner_scratch_capacity: AtomicU64,
    #[cfg(test)]
    owner_scratch_reuses: AtomicU64,
    #[cfg(test)]
    dedup_occupancy: AtomicU64,
    bounded_insert_failures: AtomicU64,
    subdivision_retries: AtomicU64,
    #[cfg(test)]
    rider_contributions: AtomicU64,
    #[cfg(test)]
    pub(crate) rescattered_pairs: AtomicU64,
    max_partition_records: AtomicU64,
    group_routed: AtomicU64,
    resplit_triggered: AtomicU64,
    region_growth_retries: AtomicU64,
    #[cfg(test)]
    pair_record_words: AtomicU64,
    #[cfg(test)]
    round2_spilled_records: AtomicU64,
    #[cfg(test)]
    round2_replayed_words: AtomicU64,
}

/// Converts `usize` to `u64`, saturating at `u64::MAX`.
#[inline]
fn to_u64(v: usize) -> u64 {
    u64::try_from(v).unwrap_or(u64::MAX)
}

impl DistinctExecutionMetrics {
    /// Records ingest-phase worker counters in one batch update.
    pub(crate) fn record_ingest(
        &self,
        #[cfg(test)] input_rows: usize,
        #[cfg(test)] qualifying_rows: usize,
        #[cfg(test)] local_duplicate_hits: usize,
        emitted_pairs: usize,
        #[cfg(test)] rider_contributions: usize,
    ) {
        self.emitted_pairs
            .fetch_add(to_u64(emitted_pairs), Ordering::Relaxed);
        #[cfg(test)]
        {
            self.input_rows
                .fetch_add(to_u64(input_rows), Ordering::Relaxed);
            self.qualifying_rows
                .fetch_add(to_u64(qualifying_rows), Ordering::Relaxed);
            self.local_duplicate_hits
                .fetch_add(to_u64(local_duplicate_hits), Ordering::Relaxed);
            self.rider_contributions
                .fetch_add(to_u64(rider_contributions), Ordering::Relaxed);
        }
    }

    /// Records the pair record width, in `u64` words, one ingest worker
    /// executed with; the snapshot keeps the widest.
    #[cfg(test)]
    pub(crate) fn record_pair_record_words(&self, words: usize) {
        self.pair_record_words
            .fetch_max(to_u64(words), Ordering::Relaxed);
    }

    /// Records scheduled owner-partition volume (`rows` and admitted `bytes`).
    #[cfg(test)]
    pub(crate) fn record_owner_assignment(&self, rows: usize, bytes: usize) {
        self.owner_partition_rows
            .fetch_add(to_u64(rows), Ordering::Relaxed);
        self.owner_partition_bytes
            .fetch_add(to_u64(bytes), Ordering::Relaxed);
    }

    /// Records owner telemetry counters: bounded failures, subdivision retries,
    /// region-growth retries, and, in tests, scratch/occupancy/Round-2 counters.
    pub(crate) fn record_owner_telemetry(&self, stats: &super::merge::OwnerFoldStats) {
        self.bounded_insert_failures
            .fetch_add(stats.insert_failures, Ordering::Relaxed);
        self.subdivision_retries
            .fetch_add(stats.sub_retries, Ordering::Relaxed);
        self.region_growth_retries
            .fetch_add(stats.region_growth_retries, Ordering::Relaxed);
        #[cfg(test)]
        {
            self.owner_scratch_capacity
                .fetch_max(to_u64(stats.cap_bytes), Ordering::Relaxed);
            self.owner_scratch_reuses
                .fetch_add(stats.scratch_reuses, Ordering::Relaxed);
            self.dedup_occupancy
                .fetch_max(stats.groups_folded, Ordering::Relaxed);
            self.round2_spilled_records
                .fetch_add(stats.round2_spilled_records, Ordering::Relaxed);
            self.round2_replayed_words
                .fetch_add(stats.round2_replayed_words, Ordering::Relaxed);
        }
    }

    /// Records route selection, runtime resplit activation, and peak partition
    /// record estimate observed during merge dispatch.
    pub(crate) fn record_route_shape(
        &self,
        group_routed: bool,
        resplit_triggered: bool,
        max_partition_records: usize,
    ) {
        self.group_routed
            .store(u64::from(group_routed), Ordering::Relaxed);
        self.resplit_triggered
            .store(u64::from(resplit_triggered), Ordering::Relaxed);
        self.max_partition_records
            .fetch_max(to_u64(max_partition_records), Ordering::Relaxed);
    }

    /// Reads `(emitted_pairs, max_partition_records, group_routed,
    /// resplit_triggered, bounded_insert_failures, subdivision_retries,
    /// region_growth_retries)` for work-diagnostics emission.
    pub(crate) fn work_diag_counts(&self) -> (u64, u64, u64, u64, u64, u64, u64) {
        (
            self.emitted_pairs.load(Ordering::Relaxed),
            self.max_partition_records.load(Ordering::Relaxed),
            self.group_routed.load(Ordering::Relaxed),
            self.resplit_triggered.load(Ordering::Relaxed),
            self.bounded_insert_failures.load(Ordering::Relaxed),
            self.subdivision_retries.load(Ordering::Relaxed),
            self.region_growth_retries.load(Ordering::Relaxed),
        )
    }

    /// Captures a point-in-time [`DistinctMetricsSnapshot`] of all counters.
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
            rescattered_pairs: self.rescattered_pairs.load(Ordering::Relaxed),
            max_partition_records: self.max_partition_records.load(Ordering::Relaxed),
            group_routed: self.group_routed.load(Ordering::Relaxed),
            resplit_triggered: self.resplit_triggered.load(Ordering::Relaxed),
            region_growth_retries: self.region_growth_retries.load(Ordering::Relaxed),
            pair_record_words: self.pair_record_words.load(Ordering::Relaxed),
            round2_spilled_records: self.round2_spilled_records.load(Ordering::Relaxed),
            round2_replayed_words: self.round2_replayed_words.load(Ordering::Relaxed),
        }
    }
}
