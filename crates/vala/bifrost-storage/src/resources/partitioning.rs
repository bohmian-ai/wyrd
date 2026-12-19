//! Oracle partition sizing: how many execution partitions a query runs with,
//! from the pod's CPU and the bytes it scans.
//!
//! The resource plan resolves one [`OraclePartitioning`] and hands it to the
//! Oracle leader and the Scribe follower, so both size by the same CPU cap and
//! bytes per partition.

use num_traits::ToPrimitive;

use crate::resources::BifrostResourceError;

/// Fewest execution partitions any admitted Oracle query receives.
///
/// A single partition removes intra-query parallelism entirely, so even a one-core pod
/// plans two.
pub const ORACLE_MIN_TARGET_PARTITIONS: usize = 2;

/// Computes the `DataFusion` target partitions for one Oracle session.
///
/// A fully local scan runs one
/// partition per core because it has no IO latency to hide, and each remote
/// byte raises that linearly toward four partitions per core so remote reads
/// overlap. The pinned file count plays no part here; a Parquet leaf splits
/// its files by byte range into these partitions, capped at the row groups
/// left after file pruning when their footers are known. Memory plays no
/// part: the query's limit bounds only what the partitions may hold.
///
/// # Errors
///
/// Returns [`BifrostResourceError::InvalidPlan`] for zero CPU or non-finite or
/// out-of-range locality, and an overflow error for checked `cpu * 4` overflow.
pub fn oracle_target_partitions(
    effective_cpu: usize,
    local_ratio: f64,
) -> Result<usize, BifrostResourceError> {
    if effective_cpu == 0 || !local_ratio.is_finite() || !(0.0..=1.0).contains(&local_ratio) {
        return Err(BifrostResourceError::InvalidPlan {
            detail: "Oracle partition inputs must have positive CPU and locality in [0, 1]"
                .to_owned(),
        });
    }
    let query_threads = effective_cpu
        .checked_mul(4)
        .ok_or_else(crate::resources::accounting_overflow)?;
    let remote_span = query_threads - effective_cpu;
    let remote_partitions = remote_span
        .to_f64()
        .map(|span| (span * (1.0 - local_ratio)).trunc())
        .and_then(|partitions| partitions.to_usize())
        .ok_or_else(crate::resources::accounting_overflow)?;
    let partitions = effective_cpu
        .checked_add(remote_partitions)
        .ok_or_else(crate::resources::accounting_overflow)?;
    Ok(partitions.max(ORACLE_MIN_TARGET_PARTITIONS))
}

/// Default scanned bytes that earn one Oracle execution partition.
///
/// The same order as `ClickHouse`'s 24 MiB minimum for a concurrent read, and
/// between `DataFusion`'s 10 MiB file-split minimum and Trino's 32–64 MiB
/// splits: below it, a partition's fixed per-query cost (task, repartition
/// buffers, metrics) outweighs the decode work it takes over. Deployments
/// override it through
/// [`BifrostResourcePolicy::oracle_partition_scan_bytes`](crate::resources::BifrostResourcePolicy::oracle_partition_scan_bytes).
pub const ORACLE_PARTITION_SCAN_BYTES: u64 = 24 * 1024 * 1024;

/// The one owner of how many partitions an Oracle query, or the live
/// fragment it dispatches, executes with.
///
/// Resolved once from the pod's [`ResourcePlan`](crate::resources::ResourcePlan) and shared by the Oracle
/// leader and the Scribe follower, so both size by the same CPU cap and the
/// same bytes per partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OraclePartitioning {
    /// The pod's effective CPU, which caps a query's partitions.
    effective_cpu: usize,
    /// Scanned bytes that earn one partition; always positive.
    scan_bytes_per_partition: u64,
}

impl OraclePartitioning {
    /// Builds the sizing for a pod of `effective_cpu` cores where every
    /// `scan_bytes_per_partition` scanned bytes earn one partition.
    ///
    /// [`ResourcePlan::oracle_partitioning`](crate::resources::ResourcePlan::oracle_partitioning) is the production constructor;
    /// focused tests that compose no resource plan call this directly.
    #[must_use]
    pub const fn new(effective_cpu: usize, scan_bytes_per_partition: u64) -> Self {
        Self {
            effective_cpu,
            scan_bytes_per_partition,
        }
    }

    /// Returns the most partitions a query plans with for input of
    /// `local_ratio` locality; see [`oracle_target_partitions`].
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::InvalidPlan`] for zero CPU or locality
    /// outside `[0, 1]`, and an overflow error for an unrepresentable CPU
    /// count.
    pub fn target_partitions(&self, local_ratio: f64) -> Result<usize, BifrostResourceError> {
        oracle_target_partitions(self.effective_cpu, local_ratio)
    }

    /// Returns the partitions a scan of `scan_bytes` earns, at least one and
    /// at most `cap`.
    ///
    /// One partition per `scan_bytes_per_partition` started: a point lookup
    /// or small aggregate runs as one stream with no fan-out, and a scan large
    /// enough to keep every core busy keeps `cap`. One partition also leaves
    /// the distributed planner no exchange to cut, so a small scan stays
    /// local.
    #[must_use]
    pub fn scan_partitions(&self, scan_bytes: u64, cap: usize) -> usize {
        let chunks = scan_bytes.div_ceil(self.scan_bytes_per_partition);
        usize::try_from(chunks)
            .unwrap_or(usize::MAX)
            .clamp(1, cap.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Partitions follow the CPU/locality tuples and ignore memory.
    #[test]
    fn oracle_partition_count_follows_cpu_and_locality() {
        assert_eq!(oracle_target_partitions(8, 0.0).expect("remote"), 32);
        assert_eq!(oracle_target_partitions(8, 0.5).expect("mixed"), 20);
        assert_eq!(oracle_target_partitions(8, 1.0).expect("local"), 8);
        assert!(oracle_target_partitions(usize::MAX, 0.0).is_err());
        assert!(oracle_target_partitions(0, 0.0).is_err());
        assert!(oracle_target_partitions(8, f64::NAN).is_err());
    }

    /// Every query keeps the minimum partition floor.
    #[test]
    fn partition_count_never_falls_below_the_floor() {
        assert_eq!(
            oracle_target_partitions(1, 1.0).expect("single-core local scan"),
            ORACLE_MIN_TARGET_PARTITIONS
        );
    }
}
