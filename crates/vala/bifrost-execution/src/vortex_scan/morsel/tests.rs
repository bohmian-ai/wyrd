//! Unit and concurrency tests for [`super::MorselScheduler`].

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use arrow::datatypes::{DataType, Field, Schema};
use datafusion::datasource::object_store::ObjectStoreUrl;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{
    GreedyMemoryPool, MemoryLimit, MemoryPool, MemoryReservation,
};
use vortex_datafusion::VortexSource;

use super::*;
use crate::vortex_scan::oracle_vortex_session;

/// Test-only [`MemoryPool`] whose refusal path returns an empty
/// `ResourcesExhausted(String::new())` with zero heap allocations so
/// `count_thread_allocations` can verify zero-allocation pre-admission refusal.
#[derive(Debug)]
struct ZeroAllocTightPool {
    /// Hard byte ceiling enforced by `try_grow`.
    limit: usize,
    /// Currently reserved bytes.
    used: AtomicUsize,
}

impl ZeroAllocTightPool {
    /// Creates a zero-allocation tight pool capped at `limit` bytes.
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

/// Verifies row-range claim splitting and serial/parallel coverage on `file`.
///
/// # Panics
///
/// Panics if row-range claims fail to split or cover `50_000..150_000` contiguously.
fn assert_row_range_claim_contract(
    mut file: PartitionedFile,
    config: &impl Fn(PartitionedFile) -> FileScanConfig,
) {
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

/// A row window charges its prorated share of the object when the file
/// carries a row-count statistic and nothing without one, so a file's
/// windows never charge its whole size once per window.
///
/// # Panics
///
/// Panics when a row window charges anything other than its share.
#[test]
fn row_window_scanned_bytes_never_charge_the_whole_object() {
    let mut file = PartitionedFile::new("rows.vortex", 1_000);
    file.extensions
        .insert(VortexAccessPlan::default().with_row_range(0..25));
    assert_eq!(file_scanned_bytes(&file), 0, "no row count charges nothing");
    let mut stats = datafusion::common::Statistics::new_unknown(&Schema::empty());
    stats.num_rows = datafusion::common::stats::Precision::Exact(100);
    let file = file.with_statistics(Arc::new(stats));
    assert_eq!(file_scanned_bytes(&file), 250, "a quarter of the rows");
}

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
    let file = PartitionedFile::new("regions.vortex", 3 * 1024 * 1024);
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

    assert_row_range_claim_contract(file, &config);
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

/// Asserts that `ranges` contiguously tile `0..file_size` with zero gaps or overlaps.
///
/// # Panics
///
/// Panics if `ranges` is empty or does not tile `0..file_size` contiguously.
fn assert_contiguous_byte_coverage(mut ranges: Vec<(i64, i64)>, file_size: u64) {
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

/// Proves adaptive atomic-CAS claiming and running-claim tail splitting
/// under live multi-worker overlap using `ActiveWorkerGuard` and a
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

    use tokio::sync::Barrier;

    use crate::fused::test_support::ActiveWorkerGuard;

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let source = Arc::new(VortexSource::new(
        Arc::clone(&schema).into(),
        oracle_vortex_session(),
    ));
    let file_size: u64 = 128 * 1024 * 1024;
    let mut stats = datafusion::common::Statistics::new_unknown(&schema);
    stats.num_rows = datafusion::common::stats::Precision::Exact(32 * 8_192);
    let file = PartitionedFile::new("skewed.vortex", file_size).with_statistics(Arc::new(stats));
    let cfg = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://morsel-split").expect("parse url"),
        source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![file])])
    .build();

    let scheduler = Arc::new(MorselScheduler::new(&cfg, 2).with_split_floor_ns(0));
    assert_eq!(u64::from(scheduler.total_units()), file_size);
    assert_eq!(scheduler.startup_claim_size(), scheduler.total_units() / 8);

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

    let (b0, a0, p0, out0) = (
        Arc::clone(&barrier),
        Arc::clone(&active),
        Arc::clone(&peak),
        Arc::clone(&claimed_ranges),
    );
    let h0 = tokio::spawn(async move {
        let _guard = ActiveWorkerGuard::enter(a0, &p0);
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

    let (sched1, b1, a1, p1, out1, stolen1) = (
        Arc::clone(&scheduler),
        Arc::clone(&barrier),
        Arc::clone(&active),
        Arc::clone(&peak),
        Arc::clone(&claimed_ranges),
        Arc::clone(&w1_stolen),
    );
    let h1 = tokio::spawn(async move {
        let _guard = ActiveWorkerGuard::enter(a1, &p1);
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
        "expected live 2-worker overlap"
    );
    assert!(
        w1_stolen.load(Ordering::SeqCst) >= 1,
        "worker 1 must execute at least 1 unit stolen from worker 0's running claim"
    );
    let ranges = claimed_ranges.lock().expect("lock").clone();
    assert_contiguous_byte_coverage(ranges, file_size);
}

/// Builds a multi-range `FileScanConfig` fixture with long paths and partition
/// metadata for [`MorselScheduler::try_new_reserved`] accounting tests.
fn build_reserved_accounting_fixture(file_count: usize) -> (FileScanConfig, usize, usize) {
    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let source = Arc::new(VortexSource::new(
        Arc::clone(&schema).into(),
        oracle_vortex_session(),
    ));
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
    (cfg, total_path_bytes, total_partition_bytes)
}

/// Asserts that `try_new_reserved` refuses at `total_needed - 1` with zero
/// allocations and admits at `total_needed` while sharing one `Arc<PartitionedFile>`
/// across each file's row ranges.
///
/// # Panics
///
/// Panics if refusal allocates or exact admission duplicates file metadata or leaks.
fn assert_reserved_boundary_and_arc_sharing(
    cfg: &FileScanConfig,
    workers: usize,
    seed_bytes: usize,
    total_needed: usize,
    file_count: usize,
    ranges_per_file: usize,
) {
    use crate::fused::test_support::{PeakTrackingPool, count_thread_allocations};

    let zero_alloc_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocTightPool::new(total_needed - 1));
    let mut zero_alloc_res = FusedReservation::new("morsel-zero-alloc", &zero_alloc_pool);
    let (zero_alloc_result, allocs) = count_thread_allocations(|| {
        MorselScheduler::try_new_reserved(cfg, workers, seed_bytes, &mut zero_alloc_res)
    });
    assert!(matches!(
        zero_alloc_result,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(
        allocs, 0,
        "refused try_new_reserved must perform zero heap allocations"
    );
    assert_eq!(zero_alloc_res.reserved(), 0);
    drop(zero_alloc_res);
    assert_eq!(zero_alloc_pool.reserved(), 0);

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(total_needed - 1));
    let mut tight_res = FusedReservation::new("morsel-tight", &tight_pool);
    let Err(err) = MorselScheduler::try_new_reserved(cfg, workers, seed_bytes, &mut tight_res)
    else {
        panic!("pool 1 byte below scheduling footprint must refuse");
    };
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_res.reserved(), 0);
    drop(tight_res);
    assert_eq!(tight_pool.reserved(), 0);

    let exact_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(total_needed));
    let exact_pool = Arc::new(PeakTrackingPool::new(exact_inner));
    let exact_dyn: Arc<dyn MemoryPool> = exact_pool.clone();
    let mut exact_res = FusedReservation::new("morsel-exact", &exact_dyn);
    let scheduler = MorselScheduler::try_new_reserved(cfg, workers, seed_bytes, &mut exact_res)
        .expect("exact-fit pool must admit scheduling vectors");
    assert_eq!(exact_res.reserved(), total_needed);
    assert_eq!(exact_pool.peak_reserved(), total_needed);
    assert_eq!(scheduler.segments.len(), file_count * ranges_per_file);
    assert_eq!(scheduler.segments.capacity(), file_count * ranges_per_file);
    assert_eq!(scheduler.slots.capacity(), workers);
    for file_idx in 0..file_count {
        let base = file_idx * ranges_per_file;
        let first = &scheduler.segments[base].base_file;
        assert_eq!(Arc::strong_count(first), ranges_per_file);
        for offset in 1..ranges_per_file {
            assert!(Arc::ptr_eq(
                first,
                &scheduler.segments[base + offset].base_file
            ));
        }
    }
    drop(scheduler);
    drop(exact_res);
    assert_eq!(exact_pool.reserved(), 0);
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
    let file_count = 64_usize;
    let ranges_per_file = 3_usize;
    let expected_segments = file_count * ranges_per_file;
    let (cfg, total_path_bytes, total_partition_bytes) =
        build_reserved_accounting_fixture(file_count);

    let workers = 16_usize;
    let seed_bytes = workers * size_of::<(usize, RunningClaim)>();
    let sched_bytes = MorselScheduler::estimated_bytes(&cfg, workers);
    let total_needed = sched_bytes + seed_bytes;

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
        sched_bytes.saturating_sub(single_worker_bytes) >= (workers - 1) * min_single_file_bytes,
        "estimated_bytes must scale with workers"
    );
    assert!(total_path_bytes >= file_count * 512);

    assert_reserved_boundary_and_arc_sharing(
        &cfg,
        workers,
        seed_bytes,
        total_needed,
        file_count,
        ranges_per_file,
    );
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

    assert_eq!(slot.remaining_ns(1_000_000), Some(666_666));
    slot.record_skipped(50);
    assert_eq!(slot.remaining_ns(1_000_000), Some(4_000_000));
    slot.record_skipped(10);
    assert_eq!(slot.remaining_ns(1_000_000), Some(40_000_000));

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

    let high_floor = MorselScheduler::new(&cfg, 2).with_split_floor_ns(u128::from(u64::MAX / 4));
    high_floor.slots[0].granule.store(1, Ordering::Relaxed);
    high_floor.slots[0].started_ns.store(0, Ordering::Relaxed);
    high_floor.slots[0].install(0, 100);
    assert_eq!(high_floor.slots[0].advance(20), Some((0, 20)));
    assert!(
        high_floor.try_split_running(1).is_none(),
        "try_split_running must decline when remaining_ns / 2 < split_floor_ns"
    );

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

/// Writes two 32,768-row sorted Vortex files and pushes down `k >= 200_000`
/// so all granules of `pruned.vortex` zone-map prune to zero batches.
///
/// # Panics
///
/// Panics if writing Vortex files or pushing down the predicate fails.
async fn build_pruned_skip_scan_fixture() -> (
    Arc<dyn datafusion::object_store::ObjectStore>,
    Arc<VortexSource>,
    FileScanConfig,
) {
    use datafusion::config::ConfigOptions;
    use datafusion::datasource::physical_plan::FileSource as _;
    use datafusion::object_store::ObjectStoreExt as _;
    use datafusion::object_store::memory::InMemory;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::scalar::ScalarValue;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, StructArray};
    use vortex::file::WriteOptionsSessionExt as _;

    let session = oracle_vortex_session();
    let store: Arc<dyn datafusion::object_store::ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
    let mut files = Vec::new();
    for (name, base) in [("pruned.vortex", 0_i64), ("kept.vortex", 100_000_i64)] {
        let vals: Vec<i64> = (base..base + 32_768).collect();
        let vx = StructArray::try_from_iter([("k", PrimitiveArray::from_iter(vals).into_array())])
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

    let pruning_pred: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(BinaryExpr::new(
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
    (store, source, cfg)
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
    use futures_util::StreamExt as _;

    let (store, source, cfg) = build_pruned_skip_scan_fixture().await;
    let sched = MorselScheduler::new(&cfg, 3).with_split_floor_ns(0);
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

    for _ in 0..2 {
        let _ = sched.next_for_worker(1).expect("w1 morsel");
    }
    assert!(
        sched.slots[0].skipped.load(Ordering::Relaxed) > 0,
        "production scan loop must record skipped units on slot 0"
    );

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

    slots[0].set_started_ns(started_ns);
    let gen0 = slots[0].install(0, 100);
    assert_eq!(
        try_split_from_slots(&slots, usize::MAX, probe_now_ns, 1),
        Some((50, 100))
    );
    assert_eq!(slots[0].state_range(), (0, 50));
    assert_eq!(slots[0].remaining(), 50);
    slots[0].clear_if_owned(gen0, 0, 100);
    assert_eq!(slots[0].remaining(), 0);
    assert!(try_split_from_slots(&slots, usize::MAX, probe_now_ns, 0).is_none());

    slots[0].set_started_ns(started_ns);
    let gen1 = slots[0].install(0, 100);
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
        slots[0].clear_if_owned(gen1, 0, 100);
        phase.store(2, Ordering::Release);
        h.join().expect("peer thread joins cleanly")
    });
    assert!(declined);
    assert_eq!(slots[0].remaining(), 0);
    assert!(try_split_from_slots(&slots, usize::MAX, probe_now_ns, 0).is_none());

    let barrier = std::sync::Barrier::new(2);
    for _ in 0..64 {
        slots[0].set_started_ns(started_ns);
        let gen_loop = slots[0].install(0, 100);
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
            slots[0].clear_if_owned(gen_loop, 0, 100);
            h.join().expect("racing peer thread joins cleanly")
        });
        if let Some((lo, hi)) = split {
            assert!(lo < hi && hi <= 100);
            for u in lo..hi {
                owned[u as usize] += 1;
            }
        }
        assert_eq!(owned, [1u8; 100]);
        assert_eq!(slots[0].remaining(), 0);
        assert!(try_split_from_slots(&slots, usize::MAX, probe_now_ns, 0).is_none());
    }
}

/// Extracts `(group_idx, start, end)` from a row-range [`Morsel`].
fn morsel_row_span(m: &Morsel) -> (usize, u64, u64) {
    let r = m
        .file
        .extensions
        .get::<VortexAccessPlan>()
        .and_then(VortexAccessPlan::row_range)
        .expect("row range");
    (m.group_idx, r.start, r.end)
}

/// Runs an active scan worker owning `claim` and [`PreparedLaneStorage`] until
/// `cancel` triggers an error, verifying automatic release of both claim and
/// the prepared scratch its first tile decode charged on error return.
///
/// # Errors
///
/// Returns [`DataFusionError`] if the first tile decode fails pool admission
/// or `cancel` fires.
///
/// # Panics
///
/// Panics if the `i64` test lane cannot be opened or a morsel has the wrong size.
fn run_cancellable_worker(
    claim: RunningClaim,
    storage_res: FusedReservation,
    cancel: &CancellationToken,
    ready: &std::sync::atomic::AtomicBool,
) -> DataFusionResult<()> {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};

    use crate::vortex_scan::prepared_lanes::{
        PreparedLaneStorage, PreparedPrimitiveAny, TILE_ROWS,
    };

    let mut ctx = oracle_vortex_session().create_execution_ctx();
    let values = PrimitiveArray::from_iter(0..1_024_i64).into_array();
    let lane = PreparedPrimitiveAny::try_open(values, &[], &mut ctx)
        .expect("open lane")
        .expect("i64 lane");
    let mut storage = PreparedLaneStorage::new(Some(storage_res));
    while let Some(morsel) = claim.next_coalesced_morsel_bounded(1) {
        if cancel.is_cancelled() {
            return Err(DataFusionError::Execution("scan cancelled".to_owned()));
        }
        assert_eq!(morsel.units, 1);
        lane.decode_tile(0..TILE_ROWS, &mut storage)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        assert!(storage.reserved_bytes() > 0);
        ready.store(true, Ordering::Release);
        while !cancel.is_cancelled() {
            std::thread::yield_now();
        }
    }
    Ok(())
}

/// Verifies cancelling an active worker owning [`PreparedLaneStorage`] clears
/// active scheduler slots and automatically releases prepared storage on error.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn cancelled_claim_releases_prepared_storage() {
    let cfg = row_window_cfg(&[("cancel.vortex", 65_536)]).expect("config");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut sched_res = FusedReservation::new("morsel-cancel-sched", &pool);
    let sched = Arc::new(
        MorselScheduler::try_new_reserved(&cfg, 2, 0, &mut sched_res).expect("admit scheduler"),
    );
    let cancel = CancellationToken::new();
    let ready = std::sync::atomic::AtomicBool::new(false);
    let worker_res = FusedReservation::new("morsel-cancel-storage", &pool);
    let claim = Arc::clone(&sched).claim_for_worker(0).expect("claim");
    let worker_res_after = std::thread::scope(|s| {
        let h = s.spawn(|| run_cancellable_worker(claim, worker_res, &cancel, &ready));
        while !ready.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        assert!(pool.reserved() > sched_res.reserved());
        assert_eq!(sched.active_slot_count(), 1);
        cancel.cancel();
        let err = h.join().expect("worker joins").expect_err("must cancel");
        assert!(matches!(err, DataFusionError::Execution(_)));
        pool.reserved()
    });
    assert_eq!(worker_res_after, sched_res.reserved());
    assert_eq!(sched.active_slot_count(), 0);
    drop((sched, sched_res));
    assert_eq!(pool.reserved(), 0, "cancel must leave zero bytes");
}

/// Builds a scan over one row-windowed file per `(path, rows)`, each in its
/// own file group.
///
/// # Errors
///
/// Returns an error if the object store URL does not parse.
fn row_window_cfg(files: &[(&str, u64)]) -> DataFusionResult<FileScanConfig> {
    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let source = Arc::new(VortexSource::new(schema.into(), oracle_vortex_session()));
    let groups = files
        .iter()
        .map(|&(path, rows)| {
            FileGroup::new(vec![
                PartitionedFile::new(path, 64 << 20)
                    .with_extension(VortexAccessPlan::default().with_row_range(0..rows)),
            ])
        })
        .collect();
    Ok(FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://morsel-scan")?,
        source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(groups)
    .build())
}

/// Coalesced claim morsels cap at [`MAX_COALESCED_CLAIM_ROWS`] rows, and an
/// uncoalesced claim keeps one 8,192-unit granule per morsel.
///
/// # Errors
///
/// Returns an error if the scan configuration, a claim, or a morsel is
/// missing.
///
/// # Panics
///
/// Panics if a morsel's span or unit count differs.
#[test]
fn next_scan_morsel_caps_coalesced_rows_and_keeps_granules_uncoalesced()
-> Result<(), Box<dyn std::error::Error>> {
    let sched = Arc::new(MorselScheduler::new(
        &row_window_cfg(&[("a.vortex", 600_000)])?,
        2,
    ));
    let mut c0 = MorselScheduler::claim_for_worker(&sched, 0).ok_or("c0")?;
    let m1 = c0.next_scan_morsel(true).ok_or("m1")?;
    let (_, lo, hi) = morsel_row_span(&m1);
    assert_eq!((hi - lo, m1.units), (MAX_COALESCED_CLAIM_ROWS, 65_536));
    let m2 = c0.next_scan_morsel(true).ok_or("m2")?;
    assert_eq!(morsel_row_span(&m2).1, hi, "the claim stays contiguous");
    let mut c1 = MorselScheduler::claim_for_worker(&sched, 1).ok_or("c1")?;
    assert_eq!(c1.next_scan_morsel(false).ok_or("m3")?.units, 8_192);
    Ok(())
}

/// One `(group, start, end)` row span a claim morsel covers.
type RowSpan = (usize, u64, u64);

/// Drives `workers` round-robin over `sched` through coalesced claim
/// morsels, as scan workers do, until every claim drains. Worker
/// `cancelled` stops after its second morsel and drops its claim; its
/// unstarted remainder is returned as lost spans. Returns every read and
/// lost `(group, start, end)` span and the claims taken by stealing.
fn drive_claims(
    sched: &Arc<MorselScheduler>,
    workers: usize,
    cancelled: Option<usize>,
) -> (Vec<RowSpan>, Vec<RowSpan>, usize) {
    let (mut read, mut lost, mut steals) = (Vec::new(), Vec::new(), 0);
    let mut claims: Vec<Option<RunningClaim>> = (0..workers).map(|_| None).collect();
    let mut done = vec![false; workers];
    let mut taken = vec![0_usize; workers];
    while done.iter().any(|d| !d) {
        for w in 0..workers {
            if done[w] {
                continue;
            }
            if cancelled == Some(w) && taken[w] == 2 {
                if let Some(claim) = claims[w].take() {
                    let (cur, end) = sched.slots[claim.slot_idx].state_range();
                    if cur < end {
                        let rest = sched.segments[claim.seg_idx].materialize(cur, end);
                        lost.push(morsel_row_span(&rest));
                    }
                }
                done[w] = true;
                continue;
            }
            let next = claims[w].as_mut().and_then(|c| c.next_scan_morsel(true));
            if let Some(morsel) = next {
                read.push(morsel_row_span(&morsel));
                taken[w] += 1;
                continue;
            }
            let stealing = sched.next_unit.load(Ordering::Acquire) >= sched.total_units;
            claims[w] = MorselScheduler::claim_for_worker(sched, w);
            steals += usize::from(stealing && claims[w].is_some());
            done[w] = claims[w].is_none();
        }
    }
    (read, lost, steals)
}

/// Asserts `spans` tile each group's `[0, rows)` exactly once.
fn assert_tiles_once(mut spans: Vec<RowSpan>, rows: &[u64]) {
    spans.sort_unstable();
    for (group, &end) in rows.iter().enumerate() {
        let mut next = 0;
        for &(_, lo, hi) in spans.iter().filter(|s| s.0 == group) {
            assert_eq!(lo, next, "group {group} rows are read once, in order");
            next = hi;
        }
        assert_eq!(next, end, "group {group} is fully covered");
    }
}

/// Sixteen workers over two files read every row exactly once through
/// coalesced claim morsels, with idle workers stealing only unstarted
/// suffixes; a worker cancelled mid-claim loses only its own unstarted
/// remainder, which no peer reads.
///
/// # Panics
///
/// Panics when a row is read twice or missed, or no claim is stolen.
///
/// # Errors
///
/// Returns an error if the scan configuration cannot be built.
#[test]
fn coalesced_claims_cover_rows_once_under_stealing_and_cancellation()
-> Result<(), Box<dyn std::error::Error>> {
    let files = [("a.vortex", 8_000_000), ("b.vortex", 3_000_000)];
    let rows = files.map(|(_, rows)| rows);
    for cancelled in [None, Some(5)] {
        let sched =
            Arc::new(MorselScheduler::new(&row_window_cfg(&files)?, 16).with_split_floor_ns(0));
        let (read, lost, steals) = drive_claims(&sched, 16, cancelled);
        assert!(steals > 0, "idle workers steal running suffixes");
        assert_eq!(lost.is_empty(), cancelled.is_none());
        assert!(
            read.iter()
                .all(|&(_, lo, hi)| hi - lo <= MAX_COALESCED_CLAIM_ROWS)
        );
        assert_tiles_once(read.into_iter().chain(lost).collect(), &rows);
    }
    Ok(())
}

/// Verifies that [`MorselScheduler::try_new_row_partitioned_reserved`]
/// coalesces DataFusion's contiguous full-file byte splits back into unsliced
/// whole files before partitioning into dynamic [`SegmentKind::RowRange`]
/// units, and that [`MorselScheduler::try_new_per_file_reserved`] splits
/// coalesced oversized/skewed files rather than leaving a large file on one
/// worker.
#[test]
fn coalesced_large_files_split_across_workers_in_both_schedulers() {
    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let source = Arc::new(VortexSource::new(
        Arc::clone(&schema).into(),
        oracle_vortex_session(),
    ));
    let big_size: u64 = 1_600 * 1024 * 1024;
    let small_size: u64 = 100 * 1024 * 1024;
    let mut groups = Vec::new();
    // Simulate DataFusion byte-splitting one 1.6 GiB file into 4 contiguous ranges
    // alongside 10 small 100 MiB files (11 physical files, 16 workers).
    for chunk in 0..4_i64 {
        let mut pf = PartitionedFile::new("big_00000.vortex".to_owned(), big_size);
        pf.range = Some(FileRange {
            start: chunk * 400 * 1024 * 1024,
            end: (chunk + 1) * 400 * 1024 * 1024,
        });
        groups.push(FileGroup::new(vec![pf]));
    }
    for i in 1..=10_usize {
        groups.push(FileGroup::new(vec![PartitionedFile::new(
            format!("small_{i:02}.vortex"),
            small_size,
        )]));
    }
    let cfg = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://skew-coalesced").expect("parse url"),
        source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(groups)
    .build();

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut per_file_res = FusedReservation::new("skew-per-file", &pool);
    let per_file = MorselScheduler::try_new_per_file_reserved(&cfg, 16, 0, &mut per_file_res)
        .expect("per-file scheduler");
    let mut big_slices = 0_usize;
    let mut small_slices = 0_usize;
    while let Some(m) = per_file.next_for_worker(0) {
        if m.file.object_meta.location.as_ref() == "big_00000.vortex" {
            big_slices += 1;
        } else {
            small_slices += 1;
        }
    }
    assert!(
        big_slices >= 8,
        "coalesced 1.6 GiB skewed file must split across workers (got {big_slices} slices)"
    );
    assert_eq!(
        small_slices, 10,
        "small files under worker share stay whole"
    );
    drop(per_file);
    drop(per_file_res);

    let mut row_res = FusedReservation::new("skew-row-part", &pool);
    let row_sched = Arc::new(
        MorselScheduler::try_new_row_partitioned_reserved(&cfg, 16, 0, &mut row_res, |f| {
            if f.object_meta.location.as_ref() == "big_00000.vortex" {
                Some(30_000_000)
            } else {
                Some(2_000_000)
            }
        })
        .expect("row-partitioned scheduler"),
    );
    let (read, lost, steals) = drive_claims(&row_sched, 16, None);
    assert!(lost.is_empty());
    assert!(steals > 0);
    let big_covered: u64 = read
        .iter()
        .filter(|&&(g, _, _)| g == 0)
        .map(|&(_, lo, hi)| hi - lo)
        .sum();
    assert_eq!(
        big_covered, 30_000_000,
        "coalesced byte-split file must partition by exact row range covering all 30M rows"
    );
    drop(row_sched);
    drop(row_res);
    assert_eq!(pool.reserved(), 0);
}

/// Regression for sub-interval re-steal ABA drop: if worker 0 finishes its
/// shrunk claim `[0..500)` after peer 1 stole `[500..1000)`, then calls
/// `claim_for_worker` BEFORE dropping its old `RunningClaim([0..1000))` and
/// re-steals `[750..1000)` back from peer 1, dropping the old claim MUST NOT
/// clear slot 0's newly installed `[750..1000)` claim.
#[test]
fn dropping_exhausted_claim_after_restealing_subinterval_preserves_new_claim() {
    let files = [("single.vortex", 2_000_000_u64)];
    let cfg = row_window_cfg(&files).expect("cfg");
    let sched = Arc::new(MorselScheduler::new(&cfg, 2).with_split_floor_ns(0));

    // Drain cursor so worker 0 holds a large claim and worker 1 steals its upper half.
    let active_0 = MorselScheduler::claim_for_worker(&sched, 0).expect("claim 0");
    let mut extra_claims = Vec::new();
    while sched.next_unit.load(Ordering::Acquire) < sched.total_units {
        if let Some(c) = MorselScheduler::claim_for_worker(&sched, 1) {
            extra_claims.push(c);
        }
    }
    // Re-seed cleanly with a single full claim on slot 0 so worker 1 steals half of it.
    drop(active_0);
    drop(extra_claims);
    let sched = Arc::new(MorselScheduler::new(&cfg, 2).with_split_floor_ns(0));
    sched.next_unit.store(sched.total_units, Ordering::Release);
    let old_gen = sched.slots[0].install(0, 1000);
    let old_claim = RunningClaim {
        scheduler: Arc::clone(&sched),
        slot_idx: 0,
        seg_idx: 0,
        claim_gen: old_gen,
        claim_lo: 0,
        claim_hi: 1000,
        coalesce_units: None,
        _claim_guard: None,
    };
    sched.slots[0].granule.store(1, Ordering::Relaxed);
    sched.slots[0].set_started_ns(0);

    // Worker 1 steals `[500..1000)` from worker 0.
    let worker1_claim = MorselScheduler::claim_for_worker(&sched, 1).expect("worker 1 steals half");
    assert_eq!(sched.slots[0].state_range(), (0, 500));
    assert_eq!(sched.slots[1].state_range(), (500, 1000));
    sched.slots[1].granule.store(1, Ordering::Relaxed);
    sched.slots[1].set_started_ns(0);

    // Worker 0 exhausts `[0..500)`.
    while old_claim.next_morsel().is_some() {}
    assert_eq!(sched.slots[0].remaining(), 0);

    // Worker 0 claims again BEFORE dropping `old_claim`, re-stealing `[750..1000)`
    // (a strict sub-interval of `old_claim`'s original `[0..1000)`!).
    let new_claim = MorselScheduler::claim_for_worker(&sched, 0).expect("worker 0 re-steals");
    assert_eq!(sched.slots[0].state_range(), (750, 1000));

    // Dropping `old_claim` MUST NOT clear `new_claim`'s `[750..1000)`!
    drop(old_claim);
    assert_eq!(
        sched.slots[0].state_range(),
        (750, 1000),
        "dropping exhausted claim must not clear re-stolen sub-interval on same slot"
    );
    assert!(new_claim.next_morsel().is_some());
    drop(new_claim);
    drop(worker1_claim);
}
