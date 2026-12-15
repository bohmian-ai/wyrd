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
use crate::oracle::vortex_scan::oracle_vortex_session;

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

    use crate::oracle::fused::test_support::ActiveWorkerGuard;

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
    use crate::oracle::fused::test_support::{PeakTrackingPool, count_thread_allocations};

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
    assert!(declined);
    assert_eq!(slots[0].remaining(), 0);
    assert!(try_split_from_slots(&slots, usize::MAX, probe_now_ns, 0).is_none());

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

/// Verifies bounded contiguous coalescing (`next_coalesced_for_worker`) cuts
/// 18-file ClickBench-scale stream constructions into `1,500..=3,100`, leaves
/// `ScanCache` unattached so resident V2 sync rebinding stays eligible, never
/// crosses segment boundaries, preserves `VortexAccessPlan` selections, and
/// covers every row/byte exactly once under concurrent stealing and pruning.
///
/// # Panics
///
/// Panics if scan counts exceed the coalescing target, `ScanCache` is attached,
/// selections are dropped, or any unit/row is skipped or duplicated.
#[test]
fn coalesced_morsel_advancement_cuts_scans_and_preserves_stealing_and_pruning() {
    use std::sync::Mutex;
    type FileRanges = HashMap<String, Vec<(i64, i64)>>;

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let source = Arc::new(VortexSource::new(
        Arc::clone(&schema).into(),
        oracle_vortex_session(),
    ));
    let granules_per_file: u64 = 680;
    let rows_per_file: usize = usize::try_from(granules_per_file * 8_192).expect("fits usize");
    let file_size: u64 = 512 * 1024 * 1024;
    let mut stats = datafusion::common::Statistics::new_unknown(&schema);
    stats.num_rows = datafusion::common::stats::Precision::Exact(rows_per_file);
    let shared_stats = Arc::new(stats);
    let files: Vec<PartitionedFile> = (0..18_usize)
        .map(|i| {
            PartitionedFile::new(format!("hits_{i:02}.vortex"), file_size)
                .with_statistics(Arc::clone(&shared_stats))
        })
        .collect();
    let cfg = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://coalesce-18f").expect("parse url"),
        Arc::clone(&source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(files)])
    .build();

    let sched = Arc::new(MorselScheduler::new(&cfg, 16).with_split_floor_ns(0));
    let by_file: Arc<Mutex<FileRanges>> = Arc::new(Mutex::new(HashMap::new()));
    let total_scans = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|s| {
        for w in 0..16_usize {
            let sched = Arc::clone(&sched);
            let by_file = Arc::clone(&by_file);
            let total_scans = Arc::clone(&total_scans);
            s.spawn(move || {
                while let Some(m) = sched.next_coalesced_for_worker(w, COALESCED_SCAN_GRANULES) {
                    assert!(
                        m.file
                            .extensions
                            .get::<vortex::layout::scan::v2::ScanCache>()
                            .is_none(),
                        "morsel must leave ScanCache unattached for V2 template + sync rebind"
                    );
                    let r = m.file.range.expect("byte range set");
                    if w % 4 == 0 {
                        sched.record_skipped_for_worker(w, m.units);
                    }
                    by_file
                        .lock()
                        .expect("lock")
                        .entry(m.file.object_meta.location.to_string())
                        .or_default()
                        .push((r.start, r.end));
                    total_scans.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });
    let scans = total_scans.load(Ordering::Relaxed);
    assert!(
        (1_500..=3_100).contains(&scans),
        "expected coalesced scans in 1,500..=3,100 across 18x680 granules, got {scans}"
    );
    let per_file = by_file.lock().expect("lock");
    assert_eq!(per_file.len(), 18);
    for i in 0..18_usize {
        let name = format!("hits_{i:02}.vortex");
        let ranges = per_file.get(&name).expect("file covered").clone();
        assert_contiguous_byte_coverage(ranges, file_size);
    }

    // Verify RowRange selection preservation + stealing with zero skips/dups.
    assert_row_range_selection_coalescing(source);
}

/// Verifies `VortexAccessPlan` row-range selection preservation, hard segment
/// boundaries, and exact contiguous coverage under multi-worker coalescing.
///
/// # Panics
///
/// Panics if selections are lost, ranges cross segment edges, or any row is
/// skipped or duplicated.
fn assert_row_range_selection_coalescing(source: Arc<VortexSource>) {
    use std::sync::Mutex;

    let selection = vortex::scan::selection::Selection::IncludeByIndex(
        vortex::scan::strict_sorted_buffer::StrictSortedBuffer::try_new(
            vortex::buffer::Buffer::from_iter([0_u64, 5, 10]),
        )
        .expect("strictly sorted"),
    );
    let mut sel_file = PartitionedFile::new("sel.vortex", 32 * 1024 * 1024);
    sel_file.extensions.insert(
        VortexAccessPlan::default()
            .with_row_ranges(vec![0..100_000, 200_000..300_000])
            .with_selection(selection),
    );
    let sel_cfg = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://coalesce-sel").expect("parse url"),
        source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![sel_file])])
    .build();
    let sel_sched = Arc::new(MorselScheduler::new(&sel_cfg, 4).with_split_floor_ns(0));
    let row_ranges = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
    std::thread::scope(|s| {
        for w in 0..4_usize {
            let sel_sched = Arc::clone(&sel_sched);
            let row_ranges = Arc::clone(&row_ranges);
            s.spawn(move || {
                while let Some(m) = sel_sched.next_coalesced_for_worker(w, COALESCED_SCAN_GRANULES)
                {
                    let plan = m
                        .file
                        .extensions
                        .get::<VortexAccessPlan>()
                        .expect("access plan preserved");
                    assert!(
                        matches!(
                            plan.selection(),
                            Some(vortex::scan::selection::Selection::IncludeByIndex(idx))
                                if idx.as_slice() == [0_u64, 5, 10]
                        ),
                        "access plan selection must be preserved verbatim"
                    );
                    let r = plan.row_range().expect("row range");
                    assert!(
                        (r.end <= 100_000) || (r.start >= 200_000 && r.end <= 300_000),
                        "coalesced range {r:?} must not cross segment boundary"
                    );
                    row_ranges.lock().expect("lock").push((r.start, r.end));
                }
            });
        }
    });
    let mut got = row_ranges.lock().expect("lock").clone();
    got.sort_unstable();
    let (seg1, seg2): (Vec<_>, Vec<_>) = got.into_iter().partition(|(_, e)| *e <= 100_000);
    for (seg, expected_lo, expected_hi) in [(seg1, 0_u64, 100_000_u64), (seg2, 200_000, 300_000)] {
        assert_eq!(seg.first().expect("non-empty").0, expected_lo);
        for pair in seg.windows(2) {
            assert_eq!(pair[0].1, pair[1].0);
        }
        assert_eq!(seg.last().expect("non-empty").1, expected_hi);
    }
}
