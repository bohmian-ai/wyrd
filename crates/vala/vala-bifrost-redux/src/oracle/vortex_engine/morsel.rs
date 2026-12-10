//! Work-stealing contiguous-morsel scheduler over `FileScanConfig`.
//!
//! Instead of spawning separate producer and consumer pools over a shared MPMC
//! channel (which bounces batches across cores and breaks per-worker
//! `DictValuesCache` and sort-order RLE locality), [`MorselScheduler`] assigns
//! contiguous sub-ranges of each `file_group` to `W` pinned worker deques.
//!
//! Each worker:
//! 1. Pops from the **front** of its own local deque (preserving sequential
//!    file order, dictionary locality, and consecutive-key RLE).
//! 2. When its local deque drains, scans lock-free [`AtomicUsize`] peer lengths
//!    and **steals from the back** of the fullest non-empty peer deque,
//!    saturating all cores under sorted-column filter skew without locking
//!    every peer deque.
//!
//! Existing [`FileRange`] and [`VortexAccessPlan`] constraints are strictly
//! preserved and intersected.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use datafusion::datasource::listing::{FileRange, PartitionedFile};
use datafusion::datasource::physical_plan::FileScanConfig;
use vortex_datafusion::VortexAccessPlan;

/// Minimum byte span for splitting a `PartitionedFile` into multiple byte-range morsels.
const MIN_BYTE_MORSEL_SIZE: i64 = 4 * 1024 * 1024;

/// Minimum row span for splitting a `VortexAccessPlan` row range into multiple morsels.
const MIN_ROW_MORSEL_SIZE: u64 = 262_144;

/// Target number of contiguous sub-morsels per worker so work-stealing can
/// rebalance filter skew without excessive file-open overhead.
const TARGET_MORSELS_PER_WORKER: usize = 6;

/// One contiguous scan unit executed directly by a single pinned worker.
#[derive(Debug, Clone)]
pub(crate) struct Morsel {
    /// Original `file_group` index (passed to `VortexSource::open_scan_batches` for metrics).
    pub(crate) group_idx: usize,
    /// `PartitionedFile` narrowed to this morsel's contiguous byte or row range.
    pub(crate) file: PartitionedFile,
}

/// Work-stealing scheduler owning `W` per-worker local morsel deques and
/// lock-free length hints for victim selection.
pub(crate) struct MorselScheduler {
    deques: Vec<Mutex<VecDeque<Morsel>>>,
    lengths: Vec<AtomicUsize>,
}

impl MorselScheduler {
    /// Builds a [`MorselScheduler`] with `worker_count` deques from `file_scan_config`.
    ///
    /// Preserves all existing [`FileRange`] and [`VortexAccessPlan`] constraints.
    #[must_use]
    pub(crate) fn new(file_scan_config: &FileScanConfig, worker_count: usize) -> Self {
        let workers = worker_count.max(1);
        let mut per_worker: Vec<VecDeque<Morsel>> = (0..workers).map(|_| VecDeque::new()).collect();

        let total_files: usize = file_scan_config
            .file_groups
            .iter()
            .map(|fg| fg.files().len())
            .sum();
        let target_total_morsels = workers.saturating_mul(TARGET_MORSELS_PER_WORKER);
        let splits_per_file = if total_files == 0 {
            1
        } else {
            target_total_morsels.div_ceil(total_files).max(1)
        };

        for (group_idx, fg) in file_scan_config.file_groups.iter().enumerate() {
            let worker_idx = group_idx % workers;
            for file in fg.files() {
                // One query-scoped ScanCache per physical file shared across all of its
                // morsels; dropped automatically when the last morsel of that file finishes.
                let scan_cache = vortex::layout::scan::v2::ScanCache::default();
                for mut sub_file in split_partitioned_file(file, splits_per_file) {
                    sub_file.extensions.insert(scan_cache.clone());
                    per_worker[worker_idx].push_back(Morsel {
                        group_idx,
                        file: sub_file,
                    });
                }
            }
        }

        rebalance_initial_deques(&mut per_worker);

        let lengths = per_worker
            .iter()
            .map(|dq| AtomicUsize::new(dq.len()))
            .collect();
        let deques = per_worker.into_iter().map(Mutex::new).collect();
        Self { deques, lengths }
    }

    /// Pops the first available morsel (used by the unordered-LIMIT pilot before
    /// launching all workers).
    pub(crate) fn pop_pilot(&self) -> Option<Morsel> {
        for (idx, dq) in self.deques.iter().enumerate() {
            if self.lengths[idx].load(Ordering::Relaxed) == 0 {
                continue;
            }
            if let Ok(mut guard) = dq.lock()
                && let Some(m) = guard.pop_front()
            {
                self.lengths[idx].store(guard.len(), Ordering::Relaxed);
                return Some(m);
            }
        }
        None
    }

    /// Pops the next contiguous morsel for `worker_idx`:
    /// first from `worker_idx`'s own front, then lock-free scanning peer lengths
    /// and stealing from the back of the fullest non-empty peer deque.
    pub(crate) fn next_for_worker(&self, worker_idx: usize) -> Option<Morsel> {
        // 1. Fast path: pop from own local front (preserves sequential locality).
        if self.lengths[worker_idx].load(Ordering::Relaxed) > 0
            && let Ok(mut own) = self.deques[worker_idx].lock()
            && let Some(morsel) = own.pop_front()
        {
            self.lengths[worker_idx].store(own.len(), Ordering::Relaxed);
            return Some(morsel);
        }

        // 2. Lock-free scan of peer lengths to pick the fullest victim.
        let n = self.deques.len();
        let mut best_victim: Option<(usize, usize)> = None;
        for offset in 1..n {
            let victim = (worker_idx + offset) % n;
            let len = self.lengths[victim].load(Ordering::Relaxed);
            if len > best_victim.map_or(0, |(_, bl)| bl) {
                best_victim = Some((victim, len));
            }
        }
        if let Some((victim, _)) = best_victim
            && let Ok(mut guard) = self.deques[victim].lock()
            && let Some(stolen) = guard.pop_back()
        {
            self.lengths[victim].store(guard.len(), Ordering::Relaxed);
            return Some(stolen);
        }

        // 3. Fallback sweep over any remaining non-zero peer.
        for offset in 1..n {
            let victim = (worker_idx + offset) % n;
            if self.lengths[victim].load(Ordering::Relaxed) == 0 {
                continue;
            }
            if let Ok(mut guard) = self.deques[victim].lock()
                && let Some(stolen) = guard.pop_back()
            {
                self.lengths[victim].store(guard.len(), Ordering::Relaxed);
                return Some(stolen);
            }
        }
        None
    }
}

/// Splits one [`PartitionedFile`] into up to `max_splits` contiguous sub-morsels
/// while strictly preserving any existing [`FileRange`] and [`VortexAccessPlan`].
fn split_partitioned_file(file: &PartitionedFile, max_splits: usize) -> Vec<PartitionedFile> {
    if max_splits <= 1 {
        return vec![file.clone()];
    }

    if let Some(plan) = file.extensions.get::<VortexAccessPlan>() {
        if let Some(row_ranges) = plan.row_ranges() {
            if row_ranges.is_empty() {
                return Vec::new();
            }
            let selection = plan.selection().cloned();
            let mut out = Vec::new();
            for range in row_ranges {
                let total_rows = range.end.saturating_sub(range.start);
                if total_rows == 0 {
                    continue;
                }
                let pieces = usize::try_from(total_rows / MIN_ROW_MORSEL_SIZE)
                    .unwrap_or(max_splits)
                    .clamp(1, max_splits);
                let step = total_rows.div_ceil(pieces as u64);
                let mut cur = range.start;
                while cur < range.end {
                    let next = (cur + step).min(range.end);
                    let mut sub_plan = VortexAccessPlan::default().with_row_range(cur..next);
                    if let Some(sel) = &selection {
                        sub_plan = sub_plan.with_selection(sel.clone());
                    }
                    let mut sub_file = file.clone();
                    sub_file.extensions.insert(sub_plan);
                    out.push(sub_file);
                    cur = next;
                }
            }
            return out;
        }
        if plan.selection().is_some() {
            return vec![file.clone()];
        }
    }

    let file_size = i64::try_from(file.object_meta.size).unwrap_or(0);
    let (start, end) = match &file.range {
        Some(r) => (r.start.max(0), r.end.min(file_size)),
        None => (0, file_size),
    };
    let span = end.saturating_sub(start);
    if span < MIN_BYTE_MORSEL_SIZE * 2 {
        return vec![file.clone()];
    }

    let pieces = usize::try_from(span / MIN_BYTE_MORSEL_SIZE)
        .unwrap_or(max_splits)
        .clamp(1, max_splits);
    let pieces_i64 = i64::try_from(pieces).unwrap_or(1);
    let step = (span + pieces_i64 - 1) / pieces_i64;

    let mut out = Vec::with_capacity(pieces);
    let mut cur = start;
    while cur < end {
        let next = (cur + step).min(end);
        let mut sub_file = file.clone();
        sub_file.range = Some(FileRange {
            start: cur,
            end: next,
        });
        out.push(sub_file);
        cur = next;
    }
    out
}

/// Ensures initially empty worker deques receive contiguous chunks from loaded
/// deques when `file_groups.len() < worker_count`.
fn rebalance_initial_deques(deques: &mut [VecDeque<Morsel>]) {
    if deques.len() <= 1 {
        return;
    }
    while let Some(dst) = deques.iter().position(VecDeque::is_empty) {
        let Some(src) = deques
            .iter()
            .enumerate()
            .filter(|(_, d)| d.len() >= 2)
            .max_by_key(|(_, d)| d.len())
            .map(|(i, _)| i)
        else {
            break;
        };
        if let Some(m) = deques[src].pop_back() {
            deques[dst].push_back(m);
        } else {
            break;
        }
    }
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
}
