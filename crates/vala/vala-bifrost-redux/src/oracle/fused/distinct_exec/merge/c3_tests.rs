//! Unit tests for distinct merge owners, resplitting, and batcher parking.

use datafusion::execution::memory_pool::GreedyMemoryPool;

use super::*;
use crate::oracle::engine::t1::BlockSink;
use crate::oracle::fused::distinct_exec::spec::{
    DistinctColSpec, DistinctValKind, FusedDistinctSpec,
};
use crate::oracle::fused::spec::AggregateOutputMode;

#[test]
fn compact_int_plain_distinct_owner_handles_zero_nulls_and_multi_partitions() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::I64,
            data_type: arrow::datatypes::DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = DistinctEngineLayout::try_new(&spec, None, false).expect("layout");
    let mut store = BlockStore::new(4, 3, TrackedReservation::new("bs", &pool)).expect("bs");
    // Partition 0: 0, 0 (dup), -7, NULL ([0, 1, 1]) -> 2 distinct non-null
    store
        .flush_block(
            0,
            &[0, 0, 1, 0, 0, 1, (-7_i64).cast_unsigned(), 0, 1, 0, 1, 1],
            4,
        )
        .expect("p0");
    // Partition 2: 0 (must not leak from p0!), 42 -> 2 distinct non-null
    store
        .flush_block(2, &[0, 0, 1, 42, 0, 1, 42, 0, 1], 3)
        .expect("p2");
    let shape = MergeShape {
        pbits: 2,
        num_parts: 4,
        owners: 1,
        est_groups: 16,
        total_rows: 7,
    };
    let cancel = CancellationToken::new();
    let (cnt, stats) = count_plain_distinct_owner(
        &layout,
        &MergeStores::Owned(vec![store]),
        &[0, 1, 2, 3],
        shape,
        &pool,
        &cancel,
    )
    .expect("count");
    assert_eq!(cnt, 4);
    assert_eq!(stats.groups_folded, 4);
    assert_eq!(stats.scratch_reuses, 3);
}

#[test]
fn resplit_part_batcher_respects_tight_pool_and_releases_to_zero() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 << 10));
    let mut store = BlockStore::new(16, 4, TrackedReservation::new("rbs", &pool)).expect("bs");
    let mut batcher = ResplitPartBatcher::try_new(16, 4, "batcher_tight", &pool).expect("batcher");
    for i in 0..4_000_u64 {
        let part = u32::try_from(i % 16).unwrap_or(0);
        batcher
            .push(part, &[i, i + 1, 0, 1], &mut store)
            .expect("push");
        assert!(pool.reserved() <= (512 << 10));
    }
    batcher
        .flush_all(&mut store, &CancellationToken::new())
        .expect("flush");
    drop(batcher);
    assert_eq!(store.total_records(), 4_000);
    drop(store);
    assert_eq!(pool.reserved(), 0);
}

/// A resplit batcher reopened with the same shape reuses the staging slab
/// its predecessor parked instead of zero-filling a fresh one: the reopen
/// is exactly one depot hit and no miss, and the slab still holds the
/// predecessor's staged words. Records staged over the dirty slab still
/// reach the store exactly once, and the pool settles to zero.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn resplit_part_batcher_reuses_parked_slab_across_resplits() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut store =
        BlockStore::new(16, 4, TrackedReservation::new("rbs_reuse", &pool)).expect("bs");
    // An isolated depot keeps concurrent tests' checkouts out of the deltas.
    let depot = Arc::new(RegionDepot::with_max_bytes(4 << 30));
    for round in 0..2_u64 {
        let before = depot.stats();
        let mut batcher =
            ResplitPartBatcher::try_new_in(16, 4, "batcher_reuse", &pool, Arc::clone(&depot))
                .expect("batcher");
        assert_eq!(batcher.batch_recs, ResplitPartBatcher::MAX_BATCH_RECS);
        if round == 1 {
            let after = depot.stats();
            assert_eq!((after.hits, after.misses), (before.hits + 1, before.misses));
            assert!(batcher.data.iter().any(|&w| w != 0), "dirty slab reused");
        }
        for k in round * 1_000..(round + 1) * 1_000 {
            let part = u32::try_from(k % 16).unwrap_or(0);
            batcher
                .push(part, &[k, k + 1, 0, 1], &mut store)
                .expect("push");
        }
        batcher
            .flush_all(&mut store, &CancellationToken::new())
            .expect("flush");
    }
    let mut keys = Vec::new();
    for p in 0..16 {
        store
            .visit_partition(p, &mut |w: &[u64]| {
                keys.extend(w.as_chunks::<4>().0.iter().map(|r| (r[0], r[1])));
                Ok(ControlFlow::Continue(()))
            })
            .expect("visit");
    }
    keys.sort_unstable();
    assert_eq!(keys, (0..2_000).map(|k| (k, k + 1)).collect::<Vec<_>>());
    drop(store);
    assert_eq!(pool.reserved(), 0);
}

/// Greedy pool recording, at every release, the bytes the region depot
/// had parked so far: a slab parked before its charge is released shows up
/// in the depot by the time its release arrives.
#[derive(Debug)]
struct ParkOrderPool {
    /// Pool enforcing the test's byte limit.
    inner: GreedyMemoryPool,
    /// `(released bytes, depot returned bytes at release)` per release.
    releases: std::sync::Mutex<Vec<(usize, u64)>>,
    /// Isolated depot the batcher under test parks into.
    depot: Arc<RegionDepot>,
}

impl std::fmt::Display for ParkOrderPool {
    /// Names the pool in memory-pool error messages.
    ///
    /// # Errors
    ///
    /// Returns [`std::fmt::Error`] if the formatter refuses the write.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ParkOrderPool")
    }
}

impl MemoryPool for ParkOrderPool {
    /// Names the pool in memory-pool diagnostics.
    fn name(&self) -> &'static str {
        "ParkOrderPool"
    }
    /// Delegates infallible growth to the inner greedy pool.
    fn grow(&self, r: &datafusion::execution::memory_pool::MemoryReservation, n: usize) {
        self.inner.grow(r, n);
    }
    /// Records `(n, depot returned bytes)` before releasing `n` bytes in
    /// the inner pool, so a test can tell whether a slab was parked first.
    ///
    /// # Panics
    ///
    /// Panics if the release log's mutex is poisoned.
    fn shrink(&self, r: &datafusion::execution::memory_pool::MemoryReservation, n: usize) {
        let parked = self.depot.returned_bytes();
        self.releases.lock().expect("releases").push((n, parked));
        self.inner.shrink(r, n);
    }
    /// Delegates fallible growth to the inner greedy pool.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the inner pool
    /// refuses `n` more bytes.
    fn try_grow(
        &self,
        r: &datafusion::execution::memory_pool::MemoryReservation,
        n: usize,
    ) -> DataFusionResult<()> {
        self.inner.try_grow(r, n)
    }
    /// Reports the inner pool's reserved bytes.
    fn reserved(&self) -> usize {
        self.inner.reserved()
    }
}

/// Under a pool that admits a full staging slab but not its length table,
/// the batcher parks the refused slab before releasing its charge, backs
/// off to a smaller slab, holds that slab's charge while it is live,
/// and on drop parks it before releasing, settling the pool to zero.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn resplit_part_batcher_parks_slab_before_releasing_its_charge() {
    let full_slab = 16 * ResplitPartBatcher::MAX_BATCH_RECS * 4 * size_of::<u64>();
    let inner = GreedyMemoryPool::new(full_slab);
    let depot = Arc::new(RegionDepot::with_max_bytes(4 << 30));
    let order = Arc::new(ParkOrderPool {
        inner,
        releases: std::sync::Mutex::default(),
        depot: Arc::clone(&depot),
    });
    let pool: Arc<dyn MemoryPool> = Arc::clone(&order) as _;
    let start = depot.returned_bytes();
    let batcher =
        ResplitPartBatcher::try_new_in(16, 4, "batcher_park", &pool, depot).expect("batcher");
    assert!((1..ResplitPartBatcher::MAX_BATCH_RECS).contains(&batcher.batch_recs));
    let refused = order.releases.lock().expect("releases").clone();
    let first = refused
        .iter()
        .find(|&&(n, _)| n >= full_slab)
        .expect("refusal");
    assert!(
        first.1 >= start + full_slab as u64,
        "parked before release: {refused:?}"
    );
    let slab = batcher.data.capacity() * size_of::<u64>();
    assert!(pool.reserved() >= slab, "live slab stays charged");
    let before_drop = order.depot.returned_bytes();
    drop(batcher);
    let releases = order.releases.lock().expect("releases").clone();
    let &(n, parked) = releases.last().expect("drop release");
    assert!(
        n >= slab && parked >= before_drop + slab as u64,
        "{releases:?}"
    );
    assert_eq!(pool.reserved(), 0);
}

/// A batcher opened when the pool has only 512 bytes free backs off below
/// the full batch, charges exactly its slab and length table, stages and
/// flushes every pair once, and settles the pool to zero on drop.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn resplit_part_batcher_backs_off_under_tight_pool_and_releases_to_zero() {
    let cap = 128 << 10;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap));
    let mut store = BlockStore::new(4, 4, TrackedReservation::new("rbs_t", &pool)).expect("bs");
    store.flush_block(0, &[1, 2, 0, 1], 1).expect("warm_0");
    store.flush_block(1, &[1, 2, 0, 1], 1).expect("warm_1");
    store.flush_block(2, &[1, 2, 0, 1], 1).expect("warm_2");
    let mut hold = TrackedReservation::new("filler", &pool);
    hold.sync_exact(cap - pool.reserved() - 512).expect("hold");
    let before = pool.reserved();
    let mut batcher = ResplitPartBatcher::try_new(4, 4, "batcher_backoff", &pool).expect("batcher");
    assert!(batcher.batch_recs < ResplitPartBatcher::MAX_BATCH_RECS);
    let expected_bytes = batcher
        .data
        .capacity()
        .saturating_mul(size_of::<u64>())
        .saturating_add(batcher.lens.capacity().saturating_mul(size_of::<u16>()));
    assert_eq!(pool.reserved() - before, expected_bytes);
    batcher.push(1, &[1, 2, 0, 1], &mut store).expect("p1_a");
    batcher.push(2, &[3, 4, 0, 1], &mut store).expect("p2_a");
    batcher.push(1, &[5, 6, 0, 1], &mut store).expect("p1_b");
    batcher.push(1, &[7, 8, 0, 1], &mut store).expect("p1_c");
    drop(hold);
    batcher
        .flush_all(&mut store, &CancellationToken::new())
        .expect("flush");
    drop(batcher);
    assert_eq!(store.total_records(), 7);
    drop(store);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies the owner-load skew gate keeps evenly spread and moderately
/// skewed group partitions colocated and re-splits only one dominant
/// partition or an oversized partition whose own owner exceeds twice the
/// mean owner load.
#[test]
fn group_partition_skew_tracks_owner_load_not_partition_mean() {
    let even = vec![4_096_usize; 256];
    assert!(!group_partitions_skewed(&even, 16, 32_768));

    let mut moderate = even.clone();
    moderate[7] = 40_000;
    assert!(!group_partitions_skewed(&moderate, 16, 32_768));

    let mut dominant = vec![100_usize; 64];
    dominant[3] = 20_000;
    assert!(group_partitions_skewed(&dominant, 4, 32_768));

    let mut hot_owner = vec![4_500_usize; 8];
    hot_owner[1] = 26_000;
    assert!(group_partitions_skewed(&hot_owner, 4, 8_192));
    assert!(!group_partitions_skewed(&hot_owner, 1, 8_192));
    assert!(group_partitions_skewed(&[8_192, 8_192], 2, 32_768));
}

/// Verifies the gate correlates each oversized partition with its own
/// owner: independent partition and owner maxima on different owners stay
/// colocated, and the strict table-capacity and twice-mean owner-load
/// boundaries each flip the decision by one record.
#[test]
fn group_partition_skew_correlates_oversized_partition_with_its_owner() {
    // Owner 0 holds four table-sized partitions (32,000); owner 1 holds the
    // only oversized partition (9,000) at below-mean load.
    let mut split = vec![0_usize; 13];
    split[1] = 9_000;
    for p in [0, 4, 8, 12] {
        split[p] = 8_000;
    }
    assert!(!group_partitions_skewed(&split, 4, 8_192));

    // Owner 0 = parts 0 and 4; 2 * owner load vs total meets at a = 3,000.
    let with_owner_peer = |a: usize| {
        let mut v = vec![2_000_usize; 8];
        v[0] = 9_000;
        v[4] = a;
        v
    };
    assert!(!group_partitions_skewed(&with_owner_peer(3_000), 4, 8_192));
    assert!(group_partitions_skewed(&with_owner_peer(3_001), 4, 8_192));
    assert!(group_partitions_skewed(&with_owner_peer(3_001), 4, 8_999));
    assert!(!group_partitions_skewed(&with_owner_peer(3_001), 4, 9_000));
}
