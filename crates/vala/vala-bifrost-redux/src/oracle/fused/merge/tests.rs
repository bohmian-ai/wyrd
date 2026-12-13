use std::collections::HashMap;
use std::sync::Arc;

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

use crate::oracle::fused::distinct::{
    DistinctPartitionChunks, DistinctSwwcStage, DistinctWorkerStream,
};
use crate::oracle::fused::spec::AggregateOutputMode;

use super::{
    BYTE_HASHER_SEED, ByteArena, Int64GroupKey, MergeGroupKey, PartitionMergeContext,
    TrackedReservation, merge_partition_with_threshold, merge_partition_with_thresholds,
};

/// A single group fits the root despite overflowing the pair table.
/// The retained spine and its reservation slot must fit together.
#[test]
fn grouped_grant_keeps_fitting_root_and_admits_output() {
    use super::MergedGroup;
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = super::PartitionPlan::with_bits(5);
    let key = Int64GroupKey(Some(7));
    let hash = key.hash_key(&arena, &hasher);
    let working = 128 * 1024;
    let peak = working
        + super::vec_growth_bytes_for(&Vec::<MergedGroup<Int64GroupKey>>::new(), 1)
        + size_of::<u64>()
        + size_of::<TrackedReservation>();
    for limit in [peak, peak - 1] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        {
            let mut stream = DistinctWorkerStream::new(plan, false);
            let mut stage = DistinctSwwcStage::new(plan);
            for value in 0..4096_i64 {
                stage.push(
                    key,
                    hash,
                    value,
                    super::mix_u64(value.cast_unsigned()),
                    &arena,
                    &mut stream,
                );
            }
            stage.flush(&mut stream);
            let chunks = std::mem::take(&mut stream.finish()[plan.partition_for_hash(hash)]);
            let input = vec![(0, DistinctPartitionChunks::I64(chunks))];
            let grant = Arc::new(
                super::MergePhaseGrant::acquire(&pool, "nested", 1, 0, Some(working))
                    .expect("grant"),
            );
            let ctx = PartitionMergeContext {
                rider_kinds: &[],
                num_distincts: 1,
                mode: AggregateOutputMode::Single,
                arena: &arena,
                hasher: &hasher,
                memory_pool: &pool,
                ingest_res: None,
                max_dedup_threads: 2,
                cancel: None,
                top_k: None,
                partition_plan: plan,
                owner_share: grant.owner_share(),
                phase_grant: Some(&grant),
            };
            let mut scratch = super::GroupFoldScratch::new(&input, ctx.owner_share);
            let result = super::merge_partition(&mut scratch, Vec::new(), input, &ctx);
            drop(scratch);
            if limit == peak {
                let merged = result.expect("exact fit");
                assert!(!merged.split_diagnostics().used_parallel);
                assert_eq!(merged.split_diagnostics().radix_splits, 0);
                assert_eq!(merged.groups.len(), 1);
                assert_eq!(merged.groups[0].distinct_counts, [4096]);
            } else {
                assert!(matches!(
                    result,
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
            }
            assert_eq!(grant.charged_bytes(), 0);
        }
        assert_eq!(pool.reserved(), 0);
    }
}

/// Heap payloads move, but both slot arrays must fit during extraction.
#[test]
fn top_k_extraction_admits_winner_slots_before_popping() {
    use super::{BoundedTopKHeap, DistinctTopKOrderBy, DistinctTopKSpec, MergedGroup};
    let arena = ByteArena::new();
    let spec = DistinctTopKSpec {
        limit: 8,
        offset: 0,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: None,
    };
    let retained = 8 * (BoundedTopKHeap::<Int64GroupKey>::entry_bytes() + size_of::<u64>());
    let overlap = 8 * size_of::<MergedGroup<Int64GroupKey>>();
    for extra in [0, overlap - 1, overlap] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(retained + extra));
        let mut res = TrackedReservation::new("winners", &pool);
        let mut heap =
            BoundedTopKHeap::try_new(spec, &arena, 8, retained, &mut res, 0).expect("heap");
        for n in 0..8 {
            heap.try_offer(
                MergedGroup {
                    key: Int64GroupKey(Some(n)),
                    distinct_counts: vec![n.cast_unsigned()],
                    distinct_values: vec![],
                    riders: vec![],
                },
                &mut res,
                0,
            )
            .expect("offer");
        }
        assert_eq!(pool.reserved(), retained);
        let result = heap.try_into_sorted_groups(&mut res, None);
        if extra == overlap {
            let groups = result.expect("exact overlap");
            assert_eq!(groups.len(), 8);
            assert_eq!(groups[0].distinct_counts, [7]);
        } else {
            assert!(matches!(
                result,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
        }
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }
}

/// Proves [`TrackedReservation::sync`] admits any positive growth delta
/// immediately (never deferring sub-1 MiB growth) and rejects growth beyond
/// a tight pool limit right away.
#[test]
fn tracked_reservation_sync_admits_positive_growth_immediately() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut res = TrackedReservation::new("test_sync_immediate", &pool);

    res.sync(64).expect("initial 64 B fits");
    assert_eq!(res.reserved_bytes(), 64);
    assert_eq!(pool.reserved(), 64);

    // Positive delta of 64 B (< MEMORY_SYNC_GRANULARITY = 1 MiB) must be
    // admitted immediately, never deferred.
    res.sync(128).expect("128 B fits");
    assert_eq!(res.reserved_bytes(), 128);
    assert_eq!(pool.reserved(), 128);

    res.sync(512).expect("512 B fits");
    assert_eq!(res.reserved_bytes(), 512);
    assert_eq!(pool.reserved(), 512);

    // Growing by 1 byte past the 512 B pool must fail immediately.
    let err = res
        .sync(513)
        .expect_err("513 B must immediately fail with ResourcesExhausted");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(res.reserved_bytes(), 512);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Four groups then one more fit only if the original spine is released too soon.
#[test]
fn recursive_leaf_spines_must_coexist() {
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = super::PartitionPlan::with_bits(3);
    let root = super::SubSplitFilter::root(plan.radix_shift());
    let mut chunk = super::RiderChunk::new(0);
    for (route, count) in [(0, 4), (1, 1)] {
        chunk.keys.extend(
            (0..)
                .map(|n| Int64GroupKey(Some(n)))
                .filter(|k| {
                    let h = k.hash_key(&arena, &hasher);
                    plan.partition_for_hash(h) == 0 && root.refine_child(route).matches(h)
                })
                .take(count),
        );
    }
    let mut table = super::MergeTable::with_capacity(4, &[], 1, false);
    let limit = table.allocated_bytes()
        + 9 * size_of::<super::MergedGroup<Int64GroupKey>>()
        + 5 * size_of::<u64>();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    {
        let grant = Arc::new(
            super::MergePhaseGrant::acquire(&pool, "leaves", 1, 0, Some(limit)).expect("grant"),
        );
        let ctx = PartitionMergeContext {
            rider_kinds: &[],
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            arena: &arena,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            max_dedup_threads: 1,
            cancel: None,
            top_k: None,
            partition_plan: plan,
            owner_share: grant.owner_share(),
            phase_grant: Some(&grant),
        };
        let mut groups = Vec::new();
        let mut diag = super::MergeSplitDiagnostics::default();
        let mut tracked = TrackedReservation::within_grant(Arc::clone(&grant));
        let result = super::fold_grouped_source_runs_subsplit(
            &[chunk],
            &[],
            (root, 4, 0),
            &ctx,
            &mut super::SourceFoldSink {
                scratch: &mut super::GroupFoldScratch::new(&[], ctx.owner_share),
                table: &mut table,
                heap: None,
                groups: &mut groups,
                groups_bytes: &mut 0,
                tracked: &mut tracked,
                split_diag: &mut diag,
            },
        );
        assert!(matches!(
            result,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(diag.radix_splits, 1);
        assert_eq!((groups.len(), groups.capacity()), (4, 4));
        assert!(groups.iter().all(|g| g.distinct_counts == [0]));
    }
    assert_eq!(pool.reserved(), 0);
}

/// The fifth scalar must be refused before materializing its payload.
#[test]
fn partial_group_requires_both_value_buffers() {
    let mut table = super::MergeTable::with_capacity(1, &[], 1, true);
    let limit = table.allocated_bytes() + 8 * size_of::<super::DistinctScalar>() + 5;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let mut tracked = TrackedReservation::new("partial", &pool);
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    table
        .try_probe_or_insert(
            Int64GroupKey(None),
            0,
            &[],
            &arena,
            &hasher,
            &mut tracked,
            0,
        )
        .expect("group");
    for n in 0..4 {
        table
            .try_add_distinct_value(
                0,
                0,
                (1, || super::DistinctScalar::Bytes(vec![n])),
                &mut tracked,
                0,
            )
            .expect("first four");
    }
    let before = table.allocated_bytes();
    let result =
        table.try_add_distinct_value(0, 0, (1, || panic!("unadmitted scalar")), &mut tracked, 0);
    assert!(matches!(
        result,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(table.allocated_bytes(), before);
    assert_eq!(tracked.reserved(), before);
    drop((table, tracked));
    assert_eq!(pool.reserved(), 0);
}

/// Wide leaves reuse the dense lookup without growing the fitted table.
#[test]
fn dense_lookup_survives_leaf_drains() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut tracked = TrackedReservation::new("wide leaves", &pool);
    let mut table = super::MergeTable::with_capacity(128, &[], 1, false);
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    super::table::GROUP_GROWTH.set(0);
    for offset in [0, 64, 0] {
        for key in offset..offset + 128 {
            table
                .try_fold_distinct_one(
                    Int64GroupKey(Some(key)),
                    0,
                    &[],
                    &arena,
                    &hasher,
                    &mut tracked,
                    0,
                )
                .expect("bounded leaf");
        }
        let warm = table.allocated_bytes();
        let groups = table
            .try_drain_groups(&mut tracked, 0, None)
            .expect("drain");
        assert_eq!(groups.len(), 128);
        assert!(groups.iter().all(|g| g.distinct_counts == [1]));
        assert_eq!(table.allocated_bytes(), warm);
    }
    assert_eq!(super::table::GROUP_GROWTH.get(), 0);
}

/// Proves `merge_partition_with_threshold` checks the sum of rider and pair counts
/// (so rider-less high-distinct-pair inputs with `total_rows == 0` cannot
/// bypass the split guard) and recursively splits oversized sub-buckets
/// cleanly while settling all reservations to 0.
#[test]
fn high_distinct_pairs_with_zero_rider_rows_triggers_recursive_radix_split() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    // Build one partition's distinct stream with ZERO rider rows and
    // 4,096 distinct pairs across 256 groups (16 unique values per group).
    // With `direct_threshold = 32` and 64 sub-buckets (~64 pairs/bucket),
    // BOTH the initial partition AND level-1 sub-buckets exceed the
    // threshold, exercising recursive radix splitting.
    let plan = super::PartitionPlan::with_bits(5);
    let mut grant =
        crate::oracle::memory::MergePhaseGrant::acquire(&pool, "test_recursive_split", 1, 0, None)
            .expect("grant");
    let owner_share = grant.owner_share();
    grant.release_grant();
    let mut stream: DistinctWorkerStream<Int64GroupKey, i64> =
        DistinctWorkerStream::new(plan, false);
    let mut stage = DistinctSwwcStage::new(plan);
    let mut expected: HashMap<i64, u64> = HashMap::new();
    let mut group_id = 0_i64;
    let mut emitted_groups = 0usize;
    while emitted_groups < 256 {
        let gk = Int64GroupKey(Some(group_id));
        let gh = gk.hash_key(&arena, &hasher);
        // Route all test groups into partition 0 so one partition owns all pairs.
        if gh.trailing_zeros() >= 5 {
            for v in 0..16_i64 {
                let vh = super::mix_u64(v.cast_unsigned());
                stage.push(gk, gh, v, vh, &arena, &mut stream);
                // Duplicate pair to verify exact dedup across recursive splits.
                if v % 4 == 0 {
                    stage.push(gk, gh, v, vh, &arena, &mut stream);
                }
            }
            expected.insert(group_id, 16);
            emitted_groups += 1;
        }
        group_id += 1;
    }
    stage.flush(&mut stream);
    let mut parts = stream.finish();
    let part0 = std::mem::take(&mut parts[0]);
    assert!(!part0.is_empty());
    let distinct_chunks = vec![(0usize, DistinctPartitionChunks::I64(part0))];

    let ctx = PartitionMergeContext {
        rider_kinds: &[],
        num_distincts: 1,
        mode: AggregateOutputMode::Single,
        arena: &arena,
        hasher: &hasher,
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        top_k: None,
        partition_plan: plan,
        owner_share,
        phase_grant: None,
    };

    // A terminal route can accept duplicates but cannot admit a 33rd group.
    let mut table = super::MergeTable::with_capacity(32, &[], 1, false);
    let mut tracked = TrackedReservation::new("terminal route", &pool);
    let mut scratch = super::GroupFoldScratch::new(&distinct_chunks, owner_share);
    super::table::GROUP_GROWTH.set(0);
    let result = super::fold_grouped_source_runs_subsplit(
        &[],
        &distinct_chunks,
        (super::SubSplitFilter::root_with_limit(5, 5), 32, 0),
        &ctx,
        &mut super::SourceFoldSink {
            scratch: &mut scratch,
            table: &mut table,
            heap: None,
            groups: &mut Vec::new(),
            groups_bytes: &mut 0,
            tracked: &mut tracked,
            split_diag: &mut super::MergeSplitDiagnostics::default(),
        },
    );
    assert!(matches!(
        result,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(super::table::GROUP_GROWTH.get(), 0);
    drop((tracked, scratch, table));

    // Zero rider rows (`rider_chunks = vec![]`), `direct_threshold = 32`.
    // Bounded source-run owner folding refines 8-way via `SubSplitFilter`
    // with zero physical pair scatter.
    let merged = merge_partition_with_threshold(Vec::new(), distinct_chunks, &ctx, 32)
        .expect("bounded source-run owner fold must succeed");
    assert_eq!(super::table::GROUP_GROWTH.get(), 0);
    let diag = merged.split_diagnostics();
    assert!(
        diag.radix_splits >= 1 && diag.max_split_depth >= 1,
        "expected bounded 8-way SubSplitFilter refinement with zero rider rows, got {diag:?}"
    );
    assert!(
        diag.max_leaf_table_cap <= 64,
        "leaf MergeTable capacity must stay bounded after owner-fold refinement, got {diag:?}"
    );
    let (groups, reservations) = merged.into_parts();
    assert_eq!(groups.len(), 256);
    for g in &groups {
        let key = g.key.0.expect("non-null group key");
        assert_eq!(g.distinct_counts, vec![expected[&key]]);
    }
    drop(reservations);
    assert_eq!(pool.reserved(), 0);
}

/// Proves [`table_hash`] preserves full 7-bit `FlatTagTable` H2 SIMD tag
/// entropy (`th >> 57`) and low H1 bucket-index uniformity (`th & mask`)
/// across partition bits (`0..5`), depth-1 sub-buckets (`5..11`), and
/// depth-2..4 recursive splits (`11..29`).
#[test]
fn table_hash_preserves_full_h2_entropy_and_h1_uniformity_across_radix_splits() {
    use super::{MAX_ROUTE_BIT_END, PartitionPlan, SubSplitFilter, table_hash};

    let plan = PartitionPlan::with_bits(11);
    let radix_shift = plan.radix_shift();
    let fanout_bits = 3u32;
    let max_used_bit = radix_shift + 4 * fanout_bits;
    assert!(
        max_used_bit <= MAX_ROUTE_BIT_END,
        "all 8-way SubSplitFilter bits 0..{max_used_bit} must stay below MAX_ROUTE_BIT_END={MAX_ROUTE_BIT_END}"
    );

    let depth1_filter = SubSplitFilter::root(radix_shift);
    assert!(depth1_filter.can_refine());

    // Fix ingest partition + depth-1 + depth-2 8-way sub-split bits, then
    // sweep H2 source bits (`33..40`) and low H1 source bits (`40..50`) and
    // prove all 128 H2 tags and all 1,024 H1 buckets are hit without
    // perturbing the partition or sub-split routing.
    for &(part, d1, d2) in &[(0_u64, 0_u64, 0_u64), (17, 5, 7), (31, 7, 3)] {
        let fixed_radix = part | (d1 << radix_shift) | (d2 << (radix_shift + fanout_bits));
        let f1 = depth1_filter.refine_child(d1);
        let f2 = f1.refine_child(d2);

        let mut seen_h2 = [false; 128];
        for h2_src in 0_u64..128 {
            let h = fixed_radix | (h2_src << 33) | (0x000A_BCDE_u64 << 40);
            assert_eq!(h & 2047, part);
            assert!(f1.matches(h));
            assert!(f2.matches(h));
            let th = table_hash(h);
            assert_eq!(th, crate::oracle::vortex_engine::german_str::table_hash(h));
            seen_h2[usize::try_from(th >> 57).expect("h2 fits")] = true;
        }
        assert!(
            seen_h2.iter().all(|&s| s),
            "all 128 FlatTagTable H2 tags must remain reachable within (part={part}, d1={d1}, d2={d2})"
        );

        let mut seen_h1 = [false; 1_024];
        for h1_src in 0_u64..1_024 {
            let h = fixed_radix | (0x55_u64 << 33) | (h1_src << 40);
            assert_eq!(h & 2047, part);
            assert!(f1.matches(h));
            assert!(f2.matches(h));
            let th = table_hash(h);
            assert_eq!(th, crate::oracle::vortex_engine::german_str::table_hash(h));
            seen_h1[usize::try_from(th & 1_023).expect("h1 fits")] = true;
        }
        assert!(
            seen_h1.iter().all(|&s| s),
            "all 1,024 low FlatTagTable H1 buckets must remain reachable within (part={part}, d1={d1}, d2={d2})"
        );
    }
}

/// Proves [`flat_tag_table_allocation_bytes`] and
/// [`MergeTable::estimate_capacity_bytes`] match actual
/// `FlatTagTable::<u32>::with_capacity(cap).allocation_size()` and
/// `MergeTable::with_capacity` at power-of-two and load-factor boundaries.
#[test]
fn flat_tag_table_and_merge_table_capacity_estimates_match_exact_boundaries() {
    use arrow::datatypes::DataType;
    use datafusion::physical_expr_common::binary_view_map::FlatTagTable;

    use super::table::MergeTable;
    use super::{RiderKind, flat_tag_table_allocation_bytes};

    let riders = [
        RiderKind::Sum {
            input_type: DataType::Int64,
            output_type: DataType::Int64,
        },
        RiderKind::CountStar,
    ];
    for cap in [0_usize, 1, 13, 12_289, 16_384] {
        let actual_table = FlatTagTable::<u32>::with_capacity(cap).allocation_size();
        assert_eq!(
            flat_tag_table_allocation_bytes(cap),
            actual_table,
            "flat_tag_table_allocation_bytes({cap}) must match FlatTagTable::with_capacity({cap}).allocation_size()"
        );

        for collect_values in [false, true] {
            let estimated = MergeTable::<Int64GroupKey>::estimate_capacity_bytes(
                cap,
                riders.len(),
                2,
                collect_values,
            );
            let actual =
                MergeTable::<Int64GroupKey>::with_capacity(cap, &riders, 2, collect_values)
                    .allocated_bytes();
            assert_eq!(
                estimated, actual,
                "MergeTable::estimate_capacity_bytes({cap}, collect_values={collect_values}) must match actual allocated_bytes"
            );
        }
    }
}

/// Tight-pool regression test combining recursive radix splitting
/// (`radix_splits > 0`) with [`DistinctTopKSpec`] Top-K across both serial
/// and parallel radix-merge paths.
///
/// Verifies that leaf admission includes the live [`BoundedTopKHeap`]'s
/// allocated bytes from the very first bucket (never initialized to `0`),
/// returning `ResourcesExhausted` with 0 residual reservation when the pool
/// cannot fit both the live Top-K heap and leaf merge structures.
///
/// # Panics
///
/// Panics if setup fails or the result or memory contract is violated.
#[test]
fn radix_split_with_top_k_includes_heap_bytes_in_leaf_admission_under_tight_pool() {
    use crate::oracle::fused::test_support::PeakTrackingPool;

    use super::{BoundedTopKHeap, DistinctTopKOrderBy, DistinctTopKSpec};

    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    // Build 256 groups in partition 0 with distinct counts 1..=256 so Top-K
    // order is strictly deterministic and `direct_threshold = 32` triggers
    // radix splitting (`radix_splits > 0`).
    let build_part0 = || {
        let plan = super::PartitionPlan::with_bits(5);
        let mut stream: DistinctWorkerStream<Int64GroupKey, i64> =
            DistinctWorkerStream::new(plan, false);
        let mut stage = DistinctSwwcStage::new(plan);
        let mut expected: Vec<(i64, u64)> = Vec::new();
        let mut group_id = 0_i64;
        let mut emitted_groups = 0usize;
        while emitted_groups < 256 {
            let gk = Int64GroupKey(Some(group_id));
            let gh = gk.hash_key(&arena, &hasher);
            if gh.trailing_zeros() >= 5 {
                let uniq = (emitted_groups % 32) + 1;
                for v in 0..uniq {
                    let v_i64 = i64::try_from(v).expect("fits");
                    let vh = super::mix_u64(v_i64.cast_unsigned());
                    stage.push(gk, gh, v_i64, vh, &arena, &mut stream);
                }
                expected.push((group_id, u64::try_from(uniq).expect("fits")));
                emitted_groups += 1;
            }
            group_id += 1;
        }
        stage.flush(&mut stream);
        let mut parts = stream.finish();
        let part0 = std::mem::take(&mut parts[0]);
        assert!(!part0.is_empty());
        (
            vec![(0usize, DistinctPartitionChunks::I64(part0))],
            expected,
        )
    };

    // Large-enough Top-K limit so the initial heap allocation
    // is a meaningful fraction of the merge peak (~20+ KiB).
    let top_k = DistinctTopKSpec {
        limit: 128,
        offset: 0,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: None,
    };
    let heap_init_bytes = BoundedTopKHeap::<Int64GroupKey>::entry_bytes() * top_k.keep_count();
    assert!(
        heap_init_bytes > 0,
        "Top-K heap initial container bytes must be non-zero"
    );

    // 1. Generous pool: both serial (`max_dedup_threads = 1`) and parallel
    //    (`max_dedup_threads = 2`) radix-merge paths must trigger
    //    `radix_splits > 0`, return exact Top-K winners, and settle to 0.
    let mut serial_peak = 0usize;
    for &threads in &[1usize, 2usize] {
        let tracker = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            64 * 1024 * 1024,
        ))));
        let pool: Arc<dyn MemoryPool> = tracker.clone();
        let (distinct_chunks, mut expected) = build_part0();
        expected.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        expected.truncate(top_k.limit);

        let plan = super::PartitionPlan::with_bits(5);
        let mut grant = crate::oracle::memory::MergePhaseGrant::acquire(
            &pool,
            "test_topk_split",
            threads,
            0,
            Some(heap_init_bytes.max(32 * 1024)),
        )
        .expect("grant");
        let owner_share = grant.owner_share();
        grant.release_grant();
        let ctx = PartitionMergeContext {
            rider_kinds: &[],
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            arena: &arena,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            max_dedup_threads: threads,
            cancel: None,
            top_k: Some(top_k),
            partition_plan: plan,
            owner_share,
            phase_grant: None,
        };
        let merged = merge_partition_with_thresholds(Vec::new(), distinct_chunks, &ctx, 32, 32)
            .expect("bounded source-run owner fold + Top-K merge must succeed on generous pool");
        let diag = merged.split_diagnostics();
        assert!(
            diag.radix_splits > 0,
            "threads={threads}: expected bounded owner-fold splits > 0, got {diag:?}"
        );
        assert_eq!(
            diag.used_parallel,
            threads > 1,
            "threads={threads}: expected used_parallel={}, got {diag:?}",
            threads > 1
        );
        assert!(
            diag.min_leaf_base_bytes
                .is_some_and(|b| b >= heap_init_bytes),
            "threads={threads}: every leaf admission must include live Top-K heap bytes ({heap_init_bytes}), got {:?}",
            diag.min_leaf_base_bytes
        );
        let (groups, reservations) = merged.into_parts();
        assert_eq!(groups.len(), top_k.limit);
        let actual: Vec<(i64, u64)> = groups
            .iter()
            .map(|g| (g.key.0.expect("non-null key"), g.distinct_counts[0]))
            .collect();
        assert_eq!(actual, expected, "threads={threads}: Top-K output mismatch");
        if threads == 1 {
            serial_peak = tracker.peak_reserved();
        }
        drop(reservations);
        assert_eq!(pool.reserved(), 0);
    }

    // 2. Tight pool strictly below `serial_peak` (specifically by half of
    //    `heap_init_bytes`, so omitting the live heap from leaf admission
    //    would falsely slip under the limit): BOTH serial and parallel
    //    radix-merge paths must refuse with `ResourcesExhausted` and settle
    //    to 0.
    assert!(
        serial_peak > heap_init_bytes,
        "serial_peak ({serial_peak}) must exceed heap_init_bytes ({heap_init_bytes})"
    );
    let tight_limit = serial_peak.saturating_sub(heap_init_bytes / 2);
    for &threads in &[1usize, 2usize] {
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
        let (distinct_chunks, _) = build_part0();
        let plan = super::PartitionPlan::with_bits(5);
        let mut grant = crate::oracle::memory::MergePhaseGrant::acquire(
            &tight_pool,
            "test_topk_tight",
            threads,
            0,
            None,
        )
        .expect("grant");
        let owner_share = grant.owner_share();
        grant.release_grant();
        let ctx = PartitionMergeContext {
            rider_kinds: &[],
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            arena: &arena,
            hasher: &hasher,
            memory_pool: &tight_pool,
            ingest_res: None,
            max_dedup_threads: threads,
            cancel: None,
            top_k: Some(top_k),
            partition_plan: plan,
            owner_share,
            phase_grant: None,
        };
        let err = merge_partition_with_thresholds(Vec::new(), distinct_chunks, &ctx, 32, 32)
            .expect_err("tight pool below heap + leaf merge peak must return ResourcesExhausted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "threads={threads}: expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "threads={threads}: all reservations must settle to 0 after tight-pool OOM"
        );
    }
}

/// Verifies [`ByteArena::growth_bytes_for`] matches exact `next_cap - old_cap`
/// deltas across initial [`oracle_region_depot`] lease and subsequent
/// in-place growths, and [`RiderChunk::with_capacity`] never exceeds
/// `cap * row_bytes` while [`RiderChunk::with_pooled_capacity`] matches
/// [`RiderChunk::estimate_pooled_capacity_bytes`].
#[test]
fn byte_arena_overlap_and_rider_chunk_bounded_capacity() {
    let mut arena = ByteArena::new();
    // Initial allocation >= REGION_MIN leases from oracle_region_depot (old_cap == 0).
    let init_growth = arena.growth_bytes_for(super::REGION_MIN);
    assert_eq!(init_growth, super::REGION_MIN);
    let chunk_4k = vec![b'a'; super::REGION_MIN];
    let _ = arena
        .push_bytes_with_hash(&chunk_4k, 1)
        .expect("push 4 KiB");
    assert_eq!(arena.allocated_bytes(), super::REGION_MIN);

    // Subsequent 1-byte append grows in-place (4 KiB -> 8 KiB); delta is exact
    // `next_cap - old_cap` (4 KiB), avoiding budget over-accumulation.
    let next_growth = arena.growth_bytes_for(1);
    assert_eq!(
        next_growth,
        super::REGION_MIN,
        "subsequent ByteArena growth delta must be exact next_cap - old_cap"
    );
    let _ = arena.push_bytes_with_hash(b"b", 2).expect("push 1 B");
    assert_eq!(arena.allocated_bytes(), 2 * super::REGION_MIN);

    // RiderChunk::with_capacity for non-power-of-two cap must never exceed
    // exact `cap * row_bytes`, while with_pooled_capacity matches estimate.
    let cap = 300; // 300 * 16 = 4800 B (between 4 KiB and 8 KiB)
    let bounded = super::RiderChunk::<Int64GroupKey>::with_capacity(cap, 1);
    let exact_bound = cap * (size_of::<Int64GroupKey>() + size_of::<super::RiderState>());
    assert!(
        bounded.allocated_bytes() <= exact_bound,
        "RiderChunk::with_capacity ({}) must not exceed exact row bound ({exact_bound})",
        bounded.allocated_bytes()
    );
    let pooled = super::RiderChunk::<Int64GroupKey>::with_pooled_capacity(cap, 1);
    assert_eq!(
        pooled.allocated_bytes(),
        super::RiderChunk::<Int64GroupKey>::estimate_pooled_capacity_bytes(cap, 1)
    );
}
