/// Multi-block integer distinct chunks, expected group value sets, and total
/// pair count.
type GroupedIntMultiBlockChunks = (
    DistinctPairBuckets<Int64GroupKey, i64>,
    std::collections::HashMap<Option<i64>, std::collections::HashSet<i64>>,
    usize,
);

/// Builds multi-block `Int64GroupKey` test chunks (`42,000` pairs) containing
/// duplicates, SQL `NULL` group keys, and deliberate `pair_hash` collisions.
///
/// # Panics
///
/// Panics if integer fixture conversions fail.
fn grouped_int_build_multi_block_chunks(
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) -> GroupedIntMultiBlockChunks {
    let mut expected_counts: std::collections::HashMap<
        Option<i64>,
        std::collections::HashSet<i64>,
    > = std::collections::HashMap::new();
    let mut chunks: DistinctPairBuckets<Int64GroupKey, i64> = Vec::new();
    let total_blocks = 6usize;
    let pairs_per_block = 7_000usize;
    let collided_hash = 0xDEAD_BEEF_CAFE_1234_u64;

    for b in 0..total_blocks {
        let mut block = Vec::with_capacity(pairs_per_block);
        for i in 0..pairs_per_block {
            let idx = b * pairs_per_block + i;
            let key_opt = if idx.is_multiple_of(137) {
                None
            } else {
                Some(i64::try_from(idx % 64).expect("group fits in i64"))
            };
            let val = if idx < 512 {
                i64::try_from(idx % 128).expect("val fits in i64")
            } else {
                i64::try_from(128 + ((idx * 17) % 1_024)).expect("val fits in i64")
            };
            let key = Int64GroupKey(key_opt);
            let ph = if val < 128 {
                collided_hash
            } else {
                pair_hash(key, val, arena, hasher)
            };
            block.push(DistinctPair {
                pair_hash: ph,
                key,
                val,
            });
            expected_counts.entry(key_opt).or_default().insert(val);
        }
        chunks.push(block);
    }
    (chunks, expected_counts, total_blocks * pairs_per_block)
}

/// Seeds `table` with 64 ordinary rider groups plus one NULL-only group
/// (`999`) and returns the expected rider count map.
///
/// # Panics
///
/// Panics if merging the initial rider chunk fails.
fn grouped_int_seed_single_mode_riders(
    table: &mut MergeTable<Int64GroupKey>,
    merge_ctx: &PartitionMergeContext<'_>,
    table_tracked: &mut TrackedReservation,
) -> std::collections::HashMap<Option<i64>, i64> {
    let mut expected_riders: std::collections::HashMap<Option<i64>, i64> =
        std::collections::HashMap::new();
    let mut rider_keys = Vec::with_capacity(65);
    let mut rider_states = Vec::with_capacity(65);
    for g in 0..64i64 {
        let cnt = g + 1;
        rider_keys.push(Int64GroupKey(Some(g)));
        rider_states.push(RiderState::Count(cnt));
        expected_riders.insert(Some(g), cnt);
    }
    rider_keys.push(Int64GroupKey(Some(999)));
    rider_states.push(RiderState::Count(5));
    expected_riders.insert(Some(999), 5);
    let rider_chunk = RiderChunk {
        keys: rider_keys,
        riders: rider_states,
        num_riders: 1,
        depot: None,
    };
    let mut prev_alloc = table.allocated_bytes();
    table
        .merge_rider_chunk(&rider_chunk, merge_ctx, table_tracked, 0, &mut prev_alloc)
        .expect("merge initial riders");
    expected_riders
}

/// Verifies multi-block `Single`-mode folding with pre-populated riders,
/// NULL-only groups, deliberate collisions, and zero repartition copies.
///
/// # Panics
///
/// Panics if telemetry, distinct counts, rider counts, or pool release fail.
fn grouped_int_assert_single_mode_fold(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) {
    reset_distinct_fold_telemetry();
    reset_owner_region_distinct_metrics();

    let (chunks, expected_counts, total_pairs) =
        grouped_int_build_multi_block_chunks(arena, hasher);
    let rider_kinds = vec![RiderKind::CountStar];
    let merge_ctx = PartitionMergeContext {
        rider_kinds: &rider_kinds,
        num_distincts: 1,
        mode: AggregateOutputMode::Single,
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        top_k: None,
        partition_plan: PartitionPlan::with_bits(5),
        owner_share: test_owner_share(pool, 1),
        phase_grant: None,
    };
    let mut table = MergeTable::<Int64GroupKey>::with_capacity(128, &rider_kinds, 1, false);
    let mut table_tracked = TrackedReservation::new("owner_distinct::table", pool);
    table_tracked
        .sync_exact(table.allocated_bytes())
        .expect("sync initial table");
    let expected_riders =
        grouped_int_seed_single_mode_riders(&mut table, &merge_ctx, &mut table_tracked);

    let mut scratch = PairScratch::new(
        chunks.iter().map(Vec::len).sum(),
        merge_ctx.owner_share.bytes(),
    );
    fold_partition_into_merge_table(
        chunks,
        0,
        &mut table,
        &merge_ctx,
        (&mut table_tracked, 0),
        &mut scratch,
        (512_000, None),
    )
    .expect("bounded owner-region fold succeeds");
    drop(scratch);

    let telem = snapshot_distinct_fold_telemetry();
    let (owner_folds, _subdivs, owner_visits) = owner_region_distinct_metrics();
    assert_eq!(
        telem.routed_records, 0,
        "bounded owner-region fold must copy 0 records into destination buckets"
    );
    assert!(
        owner_folds > 0,
        "bounded owner-region fold path must execute"
    );
    assert_eq!(
        owner_visits, total_pairs,
        "non-overflowing owner fold must visit source chunks exactly once (not 64x)"
    );

    let drained = table
        .try_drain_groups(&mut table_tracked, 0, None)
        .expect("drain folded groups");
    assert_eq!(
        drained.len(),
        expected_counts.len() + 1,
        "all distinct groups plus null-only rider group must be present"
    );
    for g in &drained {
        let exp_distinct = expected_counts
            .get(&g.key.0)
            .map_or(0, |set| u64::try_from(set.len()).expect("fits"));
        assert_eq!(
            g.distinct_counts[0], exp_distinct,
            "exact distinct count mismatch for group {:?}",
            g.key.0
        );
        let exp_rider = expected_riders.get(&g.key.0).copied().unwrap_or(0);
        assert!(
            matches!(g.riders[0], RiderState::Count(c) if c == exp_rider),
            "rider count mismatch for group {:?}: got {:?}, expected {exp_rider}",
            g.key.0,
            g.riders[0]
        );
    }
    drop(drained);
    drop(table);
    table_tracked
        .sync_exact(0)
        .expect("release table reservation");
    assert_eq!(pool.reserved(), 0, "pool must drain to 0 after Single fold");
}

/// Builds 8 blocks of 512 pairs across 2,048 distinct integer groups for
/// tight-capacity subdivision tests.
///
/// # Panics
///
/// Panics if integer conversions fail.
fn grouped_int_build_subdivision_chunks(
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) -> (
    DistinctPairBuckets<Int64GroupKey, i64>,
    std::collections::HashMap<Option<i64>, std::collections::HashSet<i64>>,
) {
    let mut sub_chunks: DistinctPairBuckets<Int64GroupKey, i64> = Vec::new();
    let mut exp_sub: std::collections::HashMap<Option<i64>, std::collections::HashSet<i64>> =
        std::collections::HashMap::new();
    for b in 0..8usize {
        let mut block = Vec::with_capacity(512);
        for i in 0..512usize {
            let idx = b * 512 + i;
            let k = Int64GroupKey(Some(i64::try_from(idx % 2_048).expect("fits")));
            let v = i64::try_from((idx / 2_048) + (idx % 3)).expect("fits");
            block.push(DistinctPair {
                pair_hash: pair_hash(k, v, arena, hasher),
                key: k,
                val: v,
            });
            exp_sub.entry(k.0).or_default().insert(v);
        }
        sub_chunks.push(block);
    }
    (sub_chunks, exp_sub)
}

/// Verifies serial 8-way overflow subdivision under `max_pair_slots = 64` with
/// bounded per-leaf memory and exact counts.
///
/// # Panics
///
/// Panics if subdivision metrics, reservation bounds, or counts fail.
fn grouped_int_assert_serial_subdivision(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    sub_chunks: &DistinctPairBuckets<Int64GroupKey, i64>,
    exp_sub: &std::collections::HashMap<Option<i64>, std::collections::HashSet<i64>>,
) {
    reset_distinct_fold_telemetry();
    reset_owner_region_distinct_metrics();
    let mut dedup = DistinctDedupScratch::<Int64GroupKey, i64>::new();
    let mut sub_tracked = TrackedReservation::new("owner_distinct::subdiv", pool);
    let mut acc_bytes = 0usize;
    let mut peak_leaf_reserved = 0usize;
    let mut max_leaf_groups = 0usize;
    let mut got_sub: std::collections::HashMap<Option<i64>, u64> = std::collections::HashMap::new();
    let sub_cfg = OwnerFoldConfig {
        arena,
        hasher,
        cancel: None,
        max_pair_slots: 64,
        filter_by_group_hash: false,
        partial_region_bytes: None,
    };
    fold_owner_region_subsplit(
        sub_chunks,
        DistinctOwnerFilter::root(PartitionPlan::with_bits(5).radix_shift()),
        &sub_cfg,
        &mut dedup,
        &mut sub_tracked,
        &mut acc_bytes,
        &mut |pairs, tr, dedup_bytes| {
            let mut leaf_counts = LocalGroupCounts::new();
            for &entry in pairs {
                leaf_counts.try_add_one(entry.key, arena, hasher, tr, dedup_bytes)?;
            }
            max_leaf_groups = max_leaf_groups.max(leaf_counts.keys.len());
            peak_leaf_reserved = peak_leaf_reserved.max(tr.reserved());
            leaf_counts.emit_into(None, |k, cnt| {
                *got_sub.entry(k.0).or_default() += cnt;
                Ok(())
            })?;
            tr.sync_exact(dedup_bytes)?;
            Ok(0)
        },
    )
    .expect("subdivided bounded owner fold succeeds");
    let (sub_folds, sub_splits, sub_visits) = owner_region_distinct_metrics();
    assert!(
        sub_splits > 0 && sub_folds > 1,
        "tight bounded cap must trigger 8-way split refinement (sub_splits={sub_splits}, sub_folds={sub_folds})"
    );
    assert!(
        max_leaf_groups <= 64,
        "per-leaf accumulator must never exceed max_pair_slots (max_leaf_groups={max_leaf_groups})"
    );
    assert!(
        peak_leaf_reserved <= 96 * 1024,
        "per-leaf emission must keep peak pair+accumulator reservation strictly bounded (peak={peak_leaf_reserved})"
    );
    assert!(
        sub_visits <= 128 * 4_096,
        "subdivided owner fold must stay within bounded reread budget (visits={sub_visits})"
    );
    assert_eq!(got_sub.len(), exp_sub.len());
    for (k, set) in exp_sub {
        assert_eq!(got_sub[k], u64::try_from(set.len()).expect("fits"));
    }
    drop(dedup);
    sub_tracked.sync_exact(0).expect("release sub reservation");
    assert_eq!(pool.reserved(), 0);
}

/// Verifies parallel (`num_workers = 4`) high-cardinality subdivision with
/// bounded per-worker leaf memory.
///
/// # Panics
///
/// Panics if parallel fanout, leaf bounds, or counts fail.
fn grouped_int_assert_parallel_subdivision(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    sub_chunks: &DistinctPairBuckets<Int64GroupKey, i64>,
    exp_sub: &std::collections::HashMap<Option<i64>, std::collections::HashSet<i64>>,
) {
    let sub_cfg = OwnerFoldConfig {
        arena,
        hasher,
        cancel: None,
        max_pair_slots: 64,
        filter_by_group_hash: false,
        partial_region_bytes: None,
    };
    let par_probe = AtomicUsize::new(0);
    let par_ctx = DedupContext {
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 4,
        cancel: None,
        partition_plan: PartitionPlan::with_bits(5),
        owner_share: test_owner_share(pool, 1),
        phase_grant: None,
        workers_probe: Some(&par_probe),
    };
    let par_got: Mutex<std::collections::HashMap<Option<i64>, u64>> =
        Mutex::new(std::collections::HashMap::new());
    let par_max_leaf_groups = AtomicUsize::new(0);
    let par_peak_reserved = AtomicUsize::new(0);
    let _ = run_parallel_owner_region_dedup(
        sub_chunks,
        &sub_cfg,
        &par_ctx,
        LocalGroupCounts::<Int64GroupKey>::new,
        |acc, k, _v, tr, base_plus_dedup| {
            acc.try_add_one(k, arena, hasher, tr, base_plus_dedup)?;
            Ok(acc.allocated_bytes())
        },
        |leaf_counts, tr| {
            par_max_leaf_groups.fetch_max(leaf_counts.keys.len(), Ordering::SeqCst);
            par_peak_reserved.fetch_max(tr.reserved(), Ordering::SeqCst);
            let mut map = par_got.lock().expect("par_got lock");
            leaf_counts.emit_into(None, |k, cnt| {
                *map.entry(k.0).or_default() += cnt;
                Ok(())
            })
        },
    )
    .expect("parallel subdivided bounded owner fold succeeds");
    assert!(par_probe.load(Ordering::SeqCst) > 1);
    assert!(par_max_leaf_groups.load(Ordering::SeqCst) <= 64);
    assert!(par_peak_reserved.load(Ordering::SeqCst) <= 96 * 1024);
    let par_got = par_got.into_inner().expect("par_got inner");
    assert_eq!(par_got.len(), exp_sub.len());
    for (k, set) in exp_sub {
        assert_eq!(par_got[k], u64::try_from(set.len()).expect("fits"));
    }
    assert_eq!(pool.reserved(), 0);
}

/// Verifies a single hot group under `filter_by_group_hash: true` refines
/// cleanly by `pair_hash` without exhausting hash bits.
///
/// # Panics
///
/// Panics if subdivision fails or distinct count mismatches `2,048`.
fn grouped_int_assert_hot_group_subdivision(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) {
    let mut hot_chunks: DistinctPairBuckets<Int64GroupKey, i64> = Vec::new();
    let hot_key = Int64GroupKey(Some(42));
    for b in 0..4usize {
        let mut block = Vec::with_capacity(512);
        for i in 0..512usize {
            let v = i64::try_from(b * 512 + i).expect("fits");
            block.push(DistinctPair {
                pair_hash: pair_hash(hot_key, v, arena, hasher),
                key: hot_key,
                val: v,
            });
        }
        hot_chunks.push(block);
    }
    let hot_cfg = OwnerFoldConfig {
        arena,
        hasher,
        cancel: None,
        max_pair_slots: 64,
        filter_by_group_hash: true,
        partial_region_bytes: None,
    };
    let hot_got: Mutex<std::collections::HashMap<Option<i64>, u64>> =
        Mutex::new(std::collections::HashMap::new());
    let hot_ctx = DedupContext {
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 4,
        cancel: None,
        partition_plan: PartitionPlan::with_bits(5),
        owner_share: test_owner_share(pool, 1),
        phase_grant: None,
        workers_probe: None,
    };
    let _ = run_parallel_owner_region_dedup(
        &hot_chunks,
        &hot_cfg,
        &hot_ctx,
        LocalGroupCounts::<Int64GroupKey>::new,
        |acc, k, _v, tr, base_plus_dedup| {
            acc.try_add_one(k, arena, hasher, tr, base_plus_dedup)?;
            Ok(acc.allocated_bytes())
        },
        |leaf_counts, _tr| {
            let mut map = hot_got.lock().expect("hot_got lock");
            leaf_counts.emit_into(None, |k, cnt| {
                *map.entry(k.0).or_default() += cnt;
                Ok(())
            })
        },
    )
    .expect("single hot group must subdivide cleanly by pair_hash");
    let hot_got = hot_got.into_inner().expect("hot_got inner");
    assert_eq!(hot_got.len(), 1);
    assert_eq!(hot_got[&Some(42)], 2_048);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies multi-partition stream routing across runtime partitions folds
/// with exact counts and zero reservation leak.
///
/// # Panics
///
/// Panics if counts or pool release fail.
fn grouped_int_assert_multi_partition_routing(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) {
    reset_distinct_fold_telemetry();
    reset_owner_region_distinct_metrics();
    let mut stream =
        DistinctWorkerStream::<Int64GroupKey, i64>::new(PartitionPlan::with_bits(5), false);
    let mut exp_multi: std::collections::HashMap<Option<i64>, std::collections::HashSet<i64>> =
        std::collections::HashMap::new();
    for p_idx in 0..4usize {
        let mut burst = Vec::with_capacity(64);
        for j in 0..64i64 {
            let k = Int64GroupKey(Some(i64::try_from(p_idx).expect("fits") * 100 + (j % 8)));
            let v = j % 16;
            burst.push(DistinctPair {
                pair_hash: pair_hash(k, v, arena, hasher),
                key: k,
                val: v,
            });
            exp_multi.entry(k.0).or_default().insert(v);
        }
        stream.push_burst(p_idx, &burst);
    }
    let finished_parts = stream.finish();
    let mut got_multi: std::collections::HashMap<Option<i64>, u64> =
        std::collections::HashMap::new();
    let dedup_ctx = DedupContext {
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: PartitionPlan::with_bits(5),
        owner_share: test_owner_share(pool, 1),
        phase_grant: None,
        workers_probe: None,
    };
    for part_chunks in finished_parts {
        if part_chunks.is_empty() {
            continue;
        }
        DistinctPartitionChunks::I64(part_chunks)
            .dedup_counts(&dedup_ctx, |k, cnt| {
                *got_multi.entry(k.0).or_default() += cnt;
                Ok(())
            })
            .expect("multi-partition dedup succeeds");
    }
    assert_eq!(got_multi.len(), exp_multi.len());
    for (k, set) in &exp_multi {
        assert_eq!(got_multi[k], u64::try_from(set.len()).expect("fits"));
    }
    assert_eq!(pool.reserved(), 0);
}

/// Verifies governed OOM refusal before the first scratch allocation under a
/// 64-byte pool.
///
/// # Panics
///
/// Panics if OOM is not returned, capacity mutates, or reservations leak.
fn grouped_int_assert_tiny_pool_oom(
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    sub_chunks: &DistinctPairBuckets<Int64GroupKey, i64>,
) {
    let sub_cfg = OwnerFoldConfig {
        arena,
        hasher,
        cancel: None,
        max_pair_slots: 64,
        filter_by_group_hash: false,
        partial_region_bytes: None,
    };
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let mut oom_tracked = TrackedReservation::new("owner_distinct::oom", &tiny_pool);
    let mut oom_dedup = DistinctDedupScratch::<Int64GroupKey, i64>::new();
    let cap_before_oom = oom_dedup.seen.capacity();
    let mut oom_acc_bytes = 0usize;
    let oom_err = fold_owner_region_subsplit(
        sub_chunks,
        DistinctOwnerFilter::root(PartitionPlan::with_bits(5).radix_shift()),
        &sub_cfg,
        &mut oom_dedup,
        &mut oom_tracked,
        &mut oom_acc_bytes,
        &mut |_, _, _| Ok(0),
    )
    .expect_err("64-byte pool must refuse bounded owner fold before first allocation");
    assert!(matches!(oom_err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(
        oom_dedup.seen.capacity(),
        cap_before_oom,
        "OOM refusal must leave vector capacity unchanged before allocation"
    );
    drop(oom_dedup);
    drop(oom_tracked);
    assert_eq!(
        tiny_pool.reserved(),
        0,
        "OOM refusal must release all reservations cleanly to 0"
    );
}

/// Verifies `split_owner_region_pair_cap` keeps retained pair + accumulator
/// bytes `<= TEST_TIGHT_OWNER_REGION_BYTES` across 8-way splits.
///
/// # Panics
///
/// Panics if retained leaf bytes exceed 2 MiB or counts diverge.
fn grouped_int_assert_tight_2mib_single_bound(arena: &ByteArena, hasher: &LocalByteHasher) {
    let region_cap =
        split_owner_region_pair_cap::<Int64GroupKey, i64>(TEST_TIGHT_OWNER_REGION_BYTES)
            .expect("2 MiB fits");
    let total_region_pairs = region_cap * 2 + 1_024;
    let mut region_block = Vec::with_capacity(total_region_pairs);
    let mut region_exp: std::collections::HashMap<Option<i64>, std::collections::HashSet<i64>> =
        std::collections::HashMap::new();
    for i in 0..total_region_pairs {
        let g = Some(i64::try_from(i % 257).expect("fits"));
        let v = i64::try_from(i).expect("fits");
        let gk = Int64GroupKey(g);
        let gh = gk.hash_key(arena, hasher);
        let ph = combine_pair_hash(gh, mix_u64(v.cast_unsigned()));
        region_block.push(DistinctPair {
            key: gk,
            val: v,
            pair_hash: ph,
        });
        region_exp.entry(g).or_default().insert(v);
    }
    let region_chunks = vec![region_block];
    let region_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut region_tracked =
        TrackedReservation::new("owner_distinct::default_2mib_bound", &region_pool);
    let mut region_dedup = DistinctDedupScratch::<Int64GroupKey, i64>::new();
    let mut region_acc_bytes = 0usize;
    let mut max_retained_leaf_bytes = 0usize;
    let mut region_got: std::collections::HashMap<Option<i64>, u64> =
        std::collections::HashMap::new();
    let region_cfg = OwnerFoldConfig {
        arena,
        hasher,
        cancel: None,
        max_pair_slots: region_cap,
        filter_by_group_hash: false,
        partial_region_bytes: None,
    };
    fold_owner_region_subsplit(
        &region_chunks,
        DistinctOwnerFilter::root(PartitionPlan::with_bits(5).radix_shift()),
        &region_cfg,
        &mut region_dedup,
        &mut region_tracked,
        &mut region_acc_bytes,
        &mut |pairs, tr, dedup_bytes| {
            let mut leaf_counts = LocalGroupCounts::<Int64GroupKey>::new();
            for &entry in pairs {
                leaf_counts.try_add_one(entry.key, arena, hasher, tr, dedup_bytes)?;
            }
            let retained = dedup_bytes.saturating_add(leaf_counts.allocated_bytes());
            max_retained_leaf_bytes = max_retained_leaf_bytes.max(retained);
            leaf_counts.emit_into(None, |k, c| {
                *region_got.entry(k.0).or_default() += c;
                Ok(())
            })?;
            tr.sync_exact(dedup_bytes)?;
            Ok(0)
        },
    )
    .expect("default 2 MiB bounded owner fold succeeds");
    assert!(
        max_retained_leaf_bytes <= TEST_TIGHT_OWNER_REGION_BYTES,
        "retained pair + leaf accumulator bytes ({max_retained_leaf_bytes}) must stay <= TEST_TIGHT_OWNER_REGION_BYTES ({TEST_TIGHT_OWNER_REGION_BYTES})"
    );
    assert_eq!(region_got.len(), region_exp.len());
    for (k, set) in &region_exp {
        assert_eq!(region_got[k], u64::try_from(set.len()).expect("fits"));
    }
    drop(region_dedup);
    drop(region_tracked);
    assert_eq!(region_pool.reserved(), 0);
}

/// Verifies a single large partition starts with exactly one owner in
/// [`run_grouped_merge`] and produces exact counts with clean release.
///
/// # Panics
///
/// Panics if diagnostics, counts, or memory release fail.
fn grouped_int_assert_heavy_single_owner_merge(hasher: &LocalByteHasher) {
    let heavy_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let heavy_arena = Arc::new(ByteArena::new());
    let heavy_ingest = Arc::new(IngestReservationPool::default());
    let rider_kinds = Arc::new(vec![RiderKind::CountStar]);
    let heavy_plan = PartitionPlan::with_bits(5);
    let part_riders: Vec<Vec<RiderChunk<Int64GroupKey>>> = (0..heavy_plan.num_partitions())
        .map(|_| Vec::new())
        .collect();
    let mut part_distincts: Vec<Vec<Option<DistinctPartitionChunks<Int64GroupKey>>>> = (0
        ..heavy_plan.num_partitions())
        .map(|_| vec![None])
        .collect();
    let heavy_pairs_n =
        split_owner_region_pair_cap::<Int64GroupKey, i64>(TEST_TIGHT_OWNER_REGION_BYTES)
            .expect("2 MiB fits")
            + 4_096;
    let mut heavy_pairs = Vec::with_capacity(heavy_pairs_n);
    let mut heavy_exp: std::collections::HashMap<Option<i64>, std::collections::HashSet<i64>> =
        std::collections::HashMap::new();
    for i in 0..heavy_pairs_n {
        let g = Some(i64::try_from(i % 19).expect("fits"));
        let v = i64::try_from(i).expect("fits");
        let gk = Int64GroupKey(g);
        let gh = gk.hash_key(&heavy_arena, hasher);
        let ph = combine_pair_hash(gh, mix_u64(v.cast_unsigned()));
        heavy_pairs.push(DistinctPair {
            key: gk,
            val: v,
            pair_hash: ph,
        });
        heavy_exp.entry(g).or_default().insert(v);
    }
    part_distincts[0][0] = Some(DistinctPartitionChunks::I64(vec![heavy_pairs]));
    let diag = Arc::new(GroupedMergeDiagnostics::default());
    let (groups, reservations) = run_grouped_merge(
        part_riders,
        part_distincts,
        TrackedReservation::new("test indices", &heavy_pool),
        GroupedMergeSpec {
            rider_kinds,
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            effective_top_k: None,
            partition_plan: heavy_plan,
            payload: PayloadStats::default(),
        },
        GroupedMergeResources {
            arena: Arc::clone(&heavy_arena),
            memory_pool: Arc::clone(&heavy_pool),
            ingest_pool: Arc::clone(&heavy_ingest),
            cpu_budget: 4,
            cancel: None,
            diagnostics: Some(Arc::clone(&diag)),
        },
    )
    .expect("heavy partition per-leaf streaming merge succeeds");
    assert_eq!(diag.partitions.load(Ordering::Relaxed), 1);
    assert_eq!(diag.owners.load(Ordering::Relaxed), 1);
    assert_eq!(groups.len(), heavy_exp.len());
    for g in &groups {
        assert_eq!(
            g.distinct_counts[0],
            u64::try_from(heavy_exp[&g.key.0].len()).expect("fits")
        );
    }
    drop(groups);
    drop(reservations);
    assert_eq!(heavy_pool.reserved(), 0);
}

/// Verifies `split_owner_region_partial_pair_cap` keeps `i64` `Partial` leaf
/// storage (`dedup + LocalGroupValues`) within 2 MiB under 1:1 unique groups.
///
/// # Panics
///
/// Panics if retained leaf bytes exceed 2 MiB or emitted sets mismatch.
fn grouped_int_assert_partial_i64_2mib_bound(arena: &ByteArena, hasher: &LocalByteHasher) {
    let partial_cap =
        split_owner_region_partial_pair_cap::<Int64GroupKey, i64>(TEST_TIGHT_OWNER_REGION_BYTES)
            .expect("2 MiB fits");
    let total_partial_pairs = partial_cap * 2 + 512;
    let mut partial_block = Vec::with_capacity(total_partial_pairs);
    let mut partial_exp: std::collections::HashMap<Option<i64>, std::collections::HashSet<i64>> =
        std::collections::HashMap::new();
    for i in 0..total_partial_pairs {
        let g = Some(i64::try_from(i).expect("fits"));
        let v = i64::try_from(i * 3 + 1).expect("fits");
        let gk = Int64GroupKey(g);
        let gh = gk.hash_key(arena, hasher);
        let ph = combine_pair_hash(gh, mix_u64(v.cast_unsigned()));
        partial_block.push(DistinctPair {
            key: gk,
            val: v,
            pair_hash: ph,
        });
        partial_exp.entry(g).or_default().insert(v);
    }
    let partial_chunks = vec![partial_block];
    let partial_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut partial_tracked =
        TrackedReservation::new("owner_distinct::partial_2mib_bound", &partial_pool);
    let mut partial_dedup = DistinctDedupScratch::<Int64GroupKey, i64>::new();
    let mut partial_acc_bytes = 0usize;
    let mut max_retained_partial_bytes = 0usize;
    let mut partial_got: std::collections::HashMap<Option<i64>, std::collections::HashSet<i64>> =
        std::collections::HashMap::new();
    let partial_cfg = OwnerFoldConfig {
        arena,
        hasher,
        cancel: None,
        max_pair_slots: partial_cap,
        filter_by_group_hash: false,
        partial_region_bytes: Some(TEST_TIGHT_OWNER_REGION_BYTES),
    };
    fold_owner_region_subsplit(
        &partial_chunks,
        DistinctOwnerFilter::root(PartitionPlan::with_bits(5).radix_shift()),
        &partial_cfg,
        &mut partial_dedup,
        &mut partial_tracked,
        &mut partial_acc_bytes,
        &mut |pairs, tr, dedup_bytes| {
            let mut leaf_vals = LocalGroupValues::<Int64GroupKey>::new();
            for &entry in pairs {
                leaf_vals.try_add_value(entry.key, entry.val, arena, hasher, tr, dedup_bytes)?;
            }
            let retained = dedup_bytes.saturating_add(leaf_vals.allocated_bytes());
            max_retained_partial_bytes = max_retained_partial_bytes.max(retained);
            for (gk, scalars) in leaf_vals.keys.into_iter().zip(leaf_vals.values) {
                for sc in scalars {
                    let DistinctScalar::I64(v) = sc else {
                        panic!("expected i64 scalar");
                    };
                    partial_got.entry(gk.0).or_default().insert(v);
                }
            }
            tr.sync_exact(dedup_bytes)?;
            Ok(0)
        },
    )
    .expect("default 2 MiB Partial bounded owner fold succeeds");
    assert!(
        max_retained_partial_bytes <= TEST_TIGHT_OWNER_REGION_BYTES,
        "retained Partial pair + LocalGroupValues bytes ({max_retained_partial_bytes}) must stay <= TEST_TIGHT_OWNER_REGION_BYTES ({TEST_TIGHT_OWNER_REGION_BYTES})"
    );
    assert_eq!(partial_got, partial_exp);
    drop(partial_dedup);
    drop(partial_tracked);
    assert_eq!(partial_pool.reserved(), 0);
}

/// Verifies payload-aware 8-way subdivision for 4 KiB byte values in `Partial`
/// mode keeps every leaf `<= 2 MiB` and preserves exact byte sets.
///
/// # Panics
///
/// Panics if subdivision does not trigger, leaf bytes exceed 2 MiB, or values
/// mismatch.
fn grouped_int_assert_partial_bytes_2mib_bound(hasher: &LocalByteHasher, bytes_partial_cap: usize) {
    let mut bytes_arena = ByteArena::new();
    let mut bytes_block = Vec::with_capacity(1_000);
    let mut bytes_exp: std::collections::HashMap<Option<i64>, std::collections::HashSet<Vec<u8>>> =
        std::collections::HashMap::new();
    for i in 0..1_000usize {
        let g = Some(i64::try_from(i % 13).expect("fits"));
        let gk = Int64GroupKey(g);
        let gh = gk.hash_key(&bytes_arena, hasher);
        let mut payload = vec![b'a' + u8::try_from(i % 26).expect("fits"); 4_096];
        payload[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let val_ref = bytes_arena
            .push_bytes(&payload, hasher)
            .expect("intern 4 KiB bytes");
        let vh = val_ref.hash_val(&bytes_arena, hasher);
        let ph = combine_pair_hash(gh, vh);
        bytes_block.push(DistinctPair {
            key: gk,
            val: val_ref,
            pair_hash: ph,
        });
        bytes_exp.entry(g).or_default().insert(payload);
    }
    let bytes_chunks = vec![bytes_block];
    let bytes_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut bytes_tracked =
        TrackedReservation::new("owner_distinct::bytes_partial_2mib", &bytes_pool);
    let mut bytes_dedup = DistinctDedupScratch::<Int64GroupKey, ArenaStr>::new();
    let mut bytes_acc_bytes = 0usize;
    let mut max_retained_bytes_partial = 0usize;
    let mut bytes_leaf_count = 0usize;
    let mut bytes_got: std::collections::HashMap<Option<i64>, std::collections::HashSet<Vec<u8>>> =
        std::collections::HashMap::new();
    let bytes_cfg = OwnerFoldConfig {
        arena: &bytes_arena,
        hasher,
        cancel: None,
        max_pair_slots: bytes_partial_cap,
        filter_by_group_hash: false,
        partial_region_bytes: Some(TEST_TIGHT_OWNER_REGION_BYTES),
    };
    fold_owner_region_subsplit(
        &bytes_chunks,
        DistinctOwnerFilter::root(PartitionPlan::with_bits(5).radix_shift()),
        &bytes_cfg,
        &mut bytes_dedup,
        &mut bytes_tracked,
        &mut bytes_acc_bytes,
        &mut |pairs, tr, dedup_bytes| {
            bytes_leaf_count += 1;
            let mut leaf_vals = LocalGroupValues::<Int64GroupKey>::new();
            for &entry in pairs {
                leaf_vals.try_add_value(
                    entry.key,
                    entry.val,
                    &bytes_arena,
                    hasher,
                    tr,
                    dedup_bytes,
                )?;
            }
            let retained = dedup_bytes.saturating_add(leaf_vals.allocated_bytes());
            max_retained_bytes_partial = max_retained_bytes_partial.max(retained);
            for (gk, scalars) in leaf_vals.keys.into_iter().zip(leaf_vals.values) {
                for sc in scalars {
                    let DistinctScalar::Bytes(b) = sc else {
                        panic!("expected bytes scalar");
                    };
                    bytes_got.entry(gk.0).or_default().insert(b);
                }
            }
            tr.sync_exact(dedup_bytes)?;
            Ok(0)
        },
    )
    .expect("byte-valued Partial bounded owner fold succeeds");
    assert!(
        bytes_leaf_count > 1,
        "4 MiB of byte payloads must subdivide into multiple <= 2 MiB leaves"
    );
    assert!(
        max_retained_bytes_partial <= TEST_TIGHT_OWNER_REGION_BYTES,
        "retained byte-valued Partial leaf bytes ({max_retained_bytes_partial}) must stay <= TEST_TIGHT_OWNER_REGION_BYTES ({TEST_TIGHT_OWNER_REGION_BYTES})"
    );
    assert_eq!(bytes_got, bytes_exp);
    drop(bytes_dedup);
    drop(bytes_tracked);
    assert_eq!(bytes_pool.reserved(), 0);
}

/// Verifies a single oversized (`> 2 MiB`) byte value in `Partial` mode fails
/// with `ResourcesExhausted` and releases all reservations cleanly.
///
/// # Panics
///
/// Panics if the oversized value is admitted or reservations leak.
fn grouped_int_assert_partial_oversized_refusal(
    hasher: &LocalByteHasher,
    bytes_partial_cap: usize,
) {
    let mut oversized_arena = ByteArena::new();
    let huge_payload = vec![b'x'; TEST_TIGHT_OWNER_REGION_BYTES + 1];
    let huge_ref = oversized_arena
        .push_bytes(&huge_payload, hasher)
        .expect("intern huge bytes");
    let huge_gk = Int64GroupKey(Some(7));
    let huge_ph = combine_pair_hash(
        huge_gk.hash_key(&oversized_arena, hasher),
        huge_ref.hash_val(&oversized_arena, hasher),
    );
    let huge_chunks = vec![vec![DistinctPair {
        key: huge_gk,
        val: huge_ref,
        pair_hash: huge_ph,
    }]];
    let huge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut huge_tracked = TrackedReservation::new("owner_distinct::oversized_single", &huge_pool);
    let mut huge_dedup = DistinctDedupScratch::<Int64GroupKey, ArenaStr>::new();
    let mut huge_acc = 0usize;
    let huge_cfg = OwnerFoldConfig {
        arena: &oversized_arena,
        hasher,
        cancel: None,
        max_pair_slots: bytes_partial_cap,
        filter_by_group_hash: false,
        partial_region_bytes: Some(TEST_TIGHT_OWNER_REGION_BYTES),
    };
    let huge_err = fold_owner_region_subsplit(
        &huge_chunks,
        DistinctOwnerFilter::root(PartitionPlan::with_bits(5).radix_shift()),
        &huge_cfg,
        &mut huge_dedup,
        &mut huge_tracked,
        &mut huge_acc,
        &mut |_, _, _| Ok(0),
    )
    .expect_err("single > 2 MiB byte value must fail with ResourcesExhausted");
    assert!(matches!(huge_err, DataFusionError::ResourcesExhausted(_)));
    drop(huge_dedup);
    drop(huge_tracked);
    assert_eq!(huge_pool.reserved(), 0);
}

/// Verifies mixed short (16 B) + large (512 KiB) values keep child leaf
/// retained bytes `<= 2 MiB` even after parent dedup capacity grows.
///
/// # Panics
///
/// Panics if retained leaf bytes exceed 2 MiB or reservations leak.
fn grouped_int_assert_partial_mixed_short_large(
    hasher: &LocalByteHasher,
    bytes_partial_cap: usize,
) {
    let mut mixed_arena = ByteArena::new();
    let mut mixed_block = Vec::with_capacity(4_100);
    for i in 0..4_096usize {
        let gk = Int64GroupKey(Some(i64::try_from(i % 32).expect("fits")));
        let gh = gk.hash_key(&mixed_arena, hasher);
        let mut short_b = [b's'; 16];
        short_b[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let v = mixed_arena
            .push_bytes(&short_b, hasher)
            .expect("intern short");
        let ph = combine_pair_hash(gh, v.hash_val(&mixed_arena, hasher));
        mixed_block.push(DistinctPair {
            key: gk,
            val: v,
            pair_hash: ph,
        });
    }
    for j in 0..4usize {
        let gk = Int64GroupKey(Some(99));
        let gh = gk.hash_key(&mixed_arena, hasher);
        let mut large_b = vec![b'L'; 512 * 1024];
        large_b[..8].copy_from_slice(&(j as u64).to_le_bytes());
        let v = mixed_arena
            .push_bytes(&large_b, hasher)
            .expect("intern large");
        let ph = combine_pair_hash(gh, v.hash_val(&mixed_arena, hasher));
        mixed_block.push(DistinctPair {
            key: gk,
            val: v,
            pair_hash: ph,
        });
    }
    let mixed_chunks = vec![mixed_block];
    let mixed_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut mixed_tracked = TrackedReservation::new("owner_distinct::mixed_cap_aware", &mixed_pool);
    let mut mixed_dedup = DistinctDedupScratch::<Int64GroupKey, ArenaStr>::new();
    let mut mixed_acc = 0usize;
    let mut max_mixed_retained = 0usize;
    let mixed_cfg = OwnerFoldConfig {
        arena: &mixed_arena,
        hasher,
        cancel: None,
        max_pair_slots: bytes_partial_cap,
        filter_by_group_hash: false,
        partial_region_bytes: Some(TEST_TIGHT_OWNER_REGION_BYTES),
    };
    fold_owner_region_subsplit(
        &mixed_chunks,
        DistinctOwnerFilter::root(PartitionPlan::with_bits(5).radix_shift()),
        &mixed_cfg,
        &mut mixed_dedup,
        &mut mixed_tracked,
        &mut mixed_acc,
        &mut |pairs, tr, dedup_bytes| {
            let mut leaf_vals = LocalGroupValues::<Int64GroupKey>::new();
            for &entry in pairs {
                leaf_vals.try_add_value(
                    entry.key,
                    entry.val,
                    &mixed_arena,
                    hasher,
                    tr,
                    dedup_bytes,
                )?;
            }
            max_mixed_retained =
                max_mixed_retained.max(dedup_bytes.saturating_add(leaf_vals.allocated_bytes()));
            tr.sync_exact(dedup_bytes)?;
            Ok(0)
        },
    )
    .expect("mixed short+large Partial fold succeeds");
    assert!(
        max_mixed_retained <= TEST_TIGHT_OWNER_REGION_BYTES,
        "capacity-aware mixed child leaf retained bytes ({max_mixed_retained}) must stay <= TEST_TIGHT_OWNER_REGION_BYTES ({TEST_TIGHT_OWNER_REGION_BYTES})"
    );
    drop(mixed_dedup);
    drop(mixed_tracked);
    assert_eq!(mixed_pool.reserved(), 0);
}

/// Verifies a near-2-MiB value followed by 2,048 empty values across distinct
/// groups subdivides cleanly in generic `Partial` folding.
///
/// # Panics
///
/// Panics if retained leaf bytes exceed 2 MiB or reservations leak.
fn grouped_int_assert_partial_near_limit_generic(
    near_arena: &ByteArena,
    near_ref: ArenaStr,
    empty_ref: ArenaStr,
    hasher: &LocalByteHasher,
    bytes_partial_cap: usize,
    near_pool: &Arc<dyn MemoryPool>,
) {
    let mut near_block = Vec::with_capacity(2_049);
    let g0 = Int64GroupKey(Some(0));
    near_block.push(DistinctPair {
        key: g0,
        val: near_ref,
        pair_hash: combine_pair_hash(
            g0.hash_key(near_arena, hasher),
            near_ref.hash_val(near_arena, hasher),
        ),
    });
    for i in 1..=2_048i64 {
        let gk = Int64GroupKey(Some(i));
        near_block.push(DistinctPair {
            key: gk,
            val: empty_ref,
            pair_hash: combine_pair_hash(
                gk.hash_key(near_arena, hasher),
                empty_ref.hash_val(near_arena, hasher),
            ),
        });
    }
    let near_chunks = vec![near_block];
    let mut near_tracked = TrackedReservation::new("owner_distinct::near_limit_empty", near_pool);
    let mut near_dedup = DistinctDedupScratch::<Int64GroupKey, ArenaStr>::new();
    let mut near_acc = 0usize;
    let mut max_near_retained = 0usize;
    let near_cfg = OwnerFoldConfig {
        arena: near_arena,
        hasher,
        cancel: None,
        max_pair_slots: bytes_partial_cap,
        filter_by_group_hash: false,
        partial_region_bytes: Some(TEST_TIGHT_OWNER_REGION_BYTES),
    };
    fold_owner_region_subsplit(
        &near_chunks,
        DistinctOwnerFilter::root(PartitionPlan::with_bits(5).radix_shift()),
        &near_cfg,
        &mut near_dedup,
        &mut near_tracked,
        &mut near_acc,
        &mut |pairs, tr, dedup_bytes| {
            let mut leaf_vals = LocalGroupValues::<Int64GroupKey>::new();
            for &entry in pairs {
                leaf_vals.try_add_value(
                    entry.key,
                    entry.val,
                    near_arena,
                    hasher,
                    tr,
                    dedup_bytes,
                )?;
            }
            max_near_retained =
                max_near_retained.max(dedup_bytes.saturating_add(leaf_vals.allocated_bytes()));
            tr.sync_exact(dedup_bytes)?;
            Ok(0)
        },
    )
    .expect("near-limit + empty generic Partial fold succeeds");
    assert!(
        max_near_retained <= TEST_TIGHT_OWNER_REGION_BYTES,
        "generic near-limit + empty leaf ({max_near_retained}) must stay <= 2 MiB"
    );
    drop(near_dedup);
    drop(near_tracked);
    assert_eq!(near_pool.reserved(), 0);
}

/// Builds a 2,049-entry dictionary and near-limit + empty
/// [`DictDistinctPair<ArenaStr>`] block for dictionary `Partial` bound checks.
///
/// # Panics
///
/// Panics if dictionary registration or hashing fails.
fn grouped_int_build_near_limit_dict_fixture(
    near_arena: &ByteArena,
    near_ref: ArenaStr,
    empty_ref: ArenaStr,
    hasher: &LocalByteHasher,
    near_pool: &Arc<dyn MemoryPool>,
) -> (
    DictRegistry,
    TrackedReservation,
    Vec<Vec<DictDistinctPair<ArenaStr>>>,
) {
    let mut dict_reg = DictRegistry::for_worker(0);
    let mut reg_res = TrackedReservation::new("owner_distinct::near_limit_dict_reg", near_pool);
    let mut reg_budget = IngestBudget::new(&mut reg_res, 0);
    let mut dict_offsets = Vec::with_capacity(2_050);
    let mut dict_bytes = Vec::new();
    dict_offsets.push(0u32);
    for i in 0..2_049usize {
        let label = format!("g{i:04}");
        dict_bytes.extend_from_slice(label.as_bytes());
        dict_offsets.push(u32::try_from(dict_bytes.len()).expect("dict bytes fit in u32"));
    }
    let flat_dict = RetainedFlatDict::Uncached(Arc::new(
        crate::storage::file_cache::UncachedFlatDictReservation {
            flat: crate::storage::file_cache::FlatDict {
                offsets: vortex::buffer::Buffer::from_iter(dict_offsets),
                bytes: dict_bytes,
                is_binary: false,
                is_sorted: false,
                empty_code: None,
            },
            reservation: None,
        },
    ));
    let dict_id = dict_reg
        .register_flat(&flat_dict, &mut reg_budget)
        .expect("register near-limit dict");
    let mut dict_near_block = Vec::with_capacity(2_049);
    let mut hash_scratch = DictComparisonScratch::new();
    let dk0 = DictCodeRef::new(dict_id, 0);
    dict_near_block.push(DictDistinctPair {
        key: dk0,
        val: near_ref,
        pair_hash: combine_pair_hash(
            dict_reg
                .try_hash_ref(dk0, hasher, &mut hash_scratch)
                .expect("hash"),
            near_ref.hash_val(near_arena, hasher),
        ),
    });
    for i in 1..=2_048u32 {
        let dk = DictCodeRef::new(dict_id, i);
        dict_near_block.push(DictDistinctPair {
            key: dk,
            val: empty_ref,
            pair_hash: combine_pair_hash(
                dict_reg
                    .try_hash_ref(dk, hasher, &mut hash_scratch)
                    .expect("hash"),
                empty_ref.hash_val(near_arena, hasher),
            ),
        });
    }
    (dict_reg, reg_res, vec![dict_near_block])
}

/// Verifies a near-2-MiB value followed by 2,048 empty values across distinct
/// dictionary groups subdivides cleanly in dictionary `Partial` folding.
///
/// # Panics
///
/// Panics if retained leaf bytes exceed 2 MiB or reservations leak.
fn grouped_int_assert_partial_near_limit_dict(
    near_arena: &ByteArena,
    near_ref: ArenaStr,
    empty_ref: ArenaStr,
    hasher: &LocalByteHasher,
    near_pool: &Arc<dyn MemoryPool>,
) {
    let (dict_reg, reg_res, dict_near_chunks) = grouped_int_build_near_limit_dict_fixture(
        near_arena, near_ref, empty_ref, hasher, near_pool,
    );
    let mut dict_near_tracked =
        TrackedReservation::new("owner_distinct::dict_near_limit_empty", near_pool);
    let dict_near_cap =
        split_dict_owner_region_partial_pair_cap::<ArenaStr>(TEST_TIGHT_OWNER_REGION_BYTES)
            .expect("2 MiB fits");
    let mut dict_near_dedup = DictDedupScratch::<ArenaStr>::with_capacity(64);
    dict_near_tracked
        .sync_exact(dict_near_dedup.allocated_bytes())
        .expect("reserve dict_near_dedup");
    let mut dict_near_acc = 0usize;
    let mut max_dict_near_retained = 0usize;
    let dict_near_cfg = DictOwnerFoldConfig {
        cfg: OwnerFoldConfig {
            arena: near_arena,
            hasher,
            cancel: None,
            max_pair_slots: dict_near_cap,
            filter_by_group_hash: false,
            partial_region_bytes: Some(TEST_TIGHT_OWNER_REGION_BYTES),
        },
        dicts: &dict_reg,
        slot_cache_bytes: dict_slot_cache_budget_bytes(TEST_TIGHT_OWNER_REGION_BYTES),
    };
    fold_dict_owner_region_subsplit(
        &dict_near_chunks,
        DistinctOwnerFilter::root(PartitionPlan::with_bits(5).radix_shift()),
        &dict_near_cfg,
        &mut dict_near_dedup,
        &mut dict_near_tracked,
        &mut dict_near_acc,
        &mut |pairs, cmp_scratch, tr, dedup_bytes| {
            let mut leaf_vals = DictLocalGroupValues::new();
            for &entry in pairs {
                leaf_vals.try_add_value(entry, &dict_near_cfg, cmp_scratch, tr, dedup_bytes)?;
            }
            max_dict_near_retained =
                max_dict_near_retained.max(dedup_bytes.saturating_add(leaf_vals.allocated_bytes()));
            tr.sync_exact(dedup_bytes)?;
            Ok(0)
        },
    )
    .expect("near-limit + empty dict Partial fold succeeds");
    assert!(
        max_dict_near_retained <= TEST_TIGHT_OWNER_REGION_BYTES,
        "dict near-limit + empty leaf ({max_dict_near_retained}) must stay <= 2 MiB"
    );
    drop(dict_near_dedup);
    drop(dict_near_tracked);
    drop(dict_reg);
    drop(reg_res);
    assert_eq!(near_pool.reserved(), 0);
}

/// Verifies tight-pool pre-admission refusal in grouped `Partial` streaming:
/// a 64 KiB byte value under a 16 KiB pool refuses with `ResourcesExhausted`
/// before calling `to_scalar()`.
///
/// # Panics
///
/// Panics if scalar allocation occurs or reservations fail to drain to 0.
fn grouped_int_assert_tight_partial_pre_admission_refusal(hasher: &LocalByteHasher) {
    let mut oom_bytes_arena = ByteArena::new();
    let big_payload = vec![b'z'; 64 * 1024];
    let big_ref = oom_bytes_arena
        .push_bytes(&big_payload, hasher)
        .expect("intern 64 KiB bytes");
    let big_gk = Int64GroupKey(Some(1));
    let big_ph = combine_pair_hash(
        big_gk.hash_key(&oom_bytes_arena, hasher),
        big_ref.hash_val(&oom_bytes_arena, hasher),
    );
    let big_pair = DistinctPair {
        key: big_gk,
        val: big_ref,
        pair_hash: big_ph,
    };
    let tight_partial_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024));
    let grant = Arc::new(
        acquire_distinct_merge_grant(&tight_partial_pool, "typed owner", 1, None).expect("grant"),
    );
    let tight_ctx = PartitionMergeContext {
        rider_kinds: &[],
        num_distincts: 1,
        mode: AggregateOutputMode::Partial,
        arena: &oom_bytes_arena,
        hasher,
        memory_pool: &tight_partial_pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        top_k: None,
        partition_plan: PartitionPlan::with_bits(5),
        owner_share: grant.owner_share(),
        phase_grant: Some(&grant),
    };
    SCALAR_COPIES.set(0);
    let refused = super::super::merge::merge_partition_with_threshold(
        vec![],
        vec![(0, DistinctPartitionChunks::Bytes(vec![vec![big_pair]]))],
        &tight_ctx,
        1,
    );
    assert!(matches!(
        refused,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(SCALAR_COPIES.get(), 0);
    assert_eq!(grant.charged_bytes(), 0);
    drop(grant);
    assert_eq!(tight_partial_pool.reserved(), 0);
}

/// Verifies that grouped integer `COUNT(DISTINCT)` folds multiple blocks
/// and partitions directly into bounded owner storage without destination
/// repartition copies, covering duplicates, NULL group keys, forced hash
/// collisions, rider aggregates, overflow subdivision, refusal before
/// allocation, and complete reservation release.
///
/// # Panics
///
/// Panics if any bounded owner-region invariant, distinct count, or memory
/// pool release check fails.
#[test]
fn grouped_integer_distinct_uses_bounded_owner_storage_without_repartition_copies() {
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    grouped_int_assert_single_mode_fold(&pool, &arena, &hasher);

    let (sub_chunks, exp_sub) = grouped_int_build_subdivision_chunks(&arena, &hasher);
    grouped_int_assert_serial_subdivision(&pool, &arena, &hasher, &sub_chunks, &exp_sub);
    grouped_int_assert_parallel_subdivision(&pool, &arena, &hasher, &sub_chunks, &exp_sub);
    grouped_int_assert_hot_group_subdivision(&pool, &arena, &hasher);
    grouped_int_assert_multi_partition_routing(&pool, &arena, &hasher);
    grouped_int_assert_tiny_pool_oom(&arena, &hasher, &sub_chunks);
    grouped_int_assert_tight_2mib_single_bound(&arena, &hasher);
    grouped_int_assert_heavy_single_owner_merge(&hasher);

    grouped_int_assert_partial_i64_2mib_bound(&arena, &hasher);
    let bytes_partial_cap = split_owner_region_partial_pair_cap::<Int64GroupKey, ArenaStr>(
        TEST_TIGHT_OWNER_REGION_BYTES,
    )
    .expect("2 MiB fits");
    grouped_int_assert_partial_bytes_2mib_bound(&hasher, bytes_partial_cap);
    grouped_int_assert_partial_oversized_refusal(&hasher, bytes_partial_cap);
    grouped_int_assert_partial_mixed_short_large(&hasher, bytes_partial_cap);

    let mut near_arena = ByteArena::new();
    let near_limit_payload = vec![b'N'; TEST_TIGHT_OWNER_REGION_BYTES - 128 * 1024];
    let near_ref = near_arena
        .push_bytes(&near_limit_payload, &hasher)
        .expect("intern near-limit bytes");
    let empty_ref = near_arena
        .push_bytes(b"", &hasher)
        .expect("intern empty bytes");
    let near_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    grouped_int_assert_partial_near_limit_generic(
        &near_arena,
        near_ref,
        empty_ref,
        &hasher,
        bytes_partial_cap,
        &near_pool,
    );
    grouped_int_assert_partial_near_limit_dict(
        &near_arena,
        near_ref,
        empty_ref,
        &hasher,
        &near_pool,
    );
    grouped_int_assert_tight_partial_pre_admission_refusal(&hasher);
}

/// Builds a 3-entry [`DictRegistry`] (`grp_a`, `grp_b`, `grp_c`) and returns
/// `(registry, reservation, dict_id)` for small-grant partial dict merge tests.
fn build_three_group_dict_registry(
    pool: &Arc<dyn MemoryPool>,
) -> (DictRegistry, TrackedReservation, u32) {
    let mut dicts = DictRegistry::for_worker(0);
    let mut reg_res = TrackedReservation::new("dict_partial_32k_reg", pool);
    let mut reg_budget = IngestBudget::new(&mut reg_res, 0);
    let flat_dict = RetainedFlatDict::Uncached(Arc::new(
        crate::storage::file_cache::UncachedFlatDictReservation {
            flat: crate::storage::file_cache::FlatDict {
                offsets: vortex::buffer::Buffer::from_iter([0_u32, 5, 10, 15]),
                bytes: b"grp_agrp_bgrp_c".to_vec(),
                is_binary: false,
                is_sorted: false,
                empty_code: None,
            },
            reservation: None,
        },
    ));
    let dict_id = dicts
        .register_flat(&flat_dict, &mut reg_budget)
        .expect("register dict values");
    (dicts, reg_res, dict_id)
}

/// Verifies `Partial` dictionary distinct execution carries one cache-eligibility
/// decision across sizing, leaf admission, and lazy slot-cache construction:
/// single-pair and multi-group execution succeed under a 32 KiB owner share
/// while a concurrent sibling holds the other 32 KiB of the same 64 KiB
/// [`MergePhaseGrant`], without overcharging 49,152 B or touching sibling credit,
/// and settle all reservations to zero on drop.
#[test]
fn partial_dict_single_pair_under_32k_with_concurrent_sibling_settles() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = PartitionPlan::with_bits(3);
    let dict_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let (dicts, reg_res, dict_id) = build_three_group_dict_registry(&dict_pool);

    let build_pair = |code: u32, val: i64| {
        let key = DictCodeRef::new(dict_id, code);
        let gh = dicts
            .try_hash_ref(key, &hasher, &mut DictComparisonScratch::new())
            .expect("hash key");
        let ph = combine_pair_hash(gh, val.hash_val(&arena, &hasher));
        DictDistinctPair::new(key, val, ph)
    };

    for (case_name, pairs) in [
        ("single_pair", vec![build_pair(0, 77_i64)]),
        (
            "multi_group_omits_lazy_cache",
            vec![
                build_pair(0, 77_i64),
                build_pair(1, 88_i64),
                build_pair(2, 99_i64),
            ],
        ),
    ] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));
        let grant = Arc::new(
            MergePhaseGrant::acquire(&pool, "dict_partial_32k", 2, 0, Some(64 * 1024))
                .expect("64 KiB 2-owner grant"),
        );
        let share = grant.owner_share();
        assert_eq!(share.bytes(), 32 * 1024);
        assert_eq!(dict_slot_cache_budget_bytes(share.bytes()), 0);

        let mut sibling = TrackedReservation::within_grant(Arc::clone(&grant));
        sibling
            .sync_exact(share.bytes())
            .expect("concurrent sibling holds full 32 KiB share");

        let mut scratch =
            DictFoldScratch::with_payload([0, pairs.len(), 0, 0], share.bytes() / 2, 0);
        assert_eq!(scratch.i64s.slot_cache_bytes(true), 0);

        let merge_ctx = DictMergeContext {
            rider_kinds: &[],
            num_distincts: 1,
            mode: AggregateOutputMode::Partial,
            dicts: &dicts,
            arena: &arena,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            owner_share: share,
            phase_grant: Some(&grant),
            cancel: None,
            diagnostics: None,
        };
        let expected_len = pairs.len();
        let mut emitted = Vec::new();
        merge_dict_partition(
            Vec::new(),
            vec![(0, DictDistinctPartitionChunks::I64(vec![pairs]))],
            &merge_ctx,
            plan,
            &mut scratch,
            |groups| {
                emitted.extend(groups);
                Ok(())
            },
        )
        .unwrap_or_else(|e| panic!("{case_name} must succeed under 32 KiB share: {e}"));

        assert_eq!(emitted.len(), expected_len, "{case_name} emitted groups");
        drop(emitted);
        drop(scratch);
        drop(sibling);
        assert_eq!(grant.charged_bytes(), 0, "{case_name} grant settled");
        drop(grant);
        assert_eq!(pool.reserved(), 0, "{case_name} pool settled");
    }

    drop(dicts);
    drop(reg_res);
    assert_eq!(dict_pool.reserved(), 0);
}
