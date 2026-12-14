/// Verifies small dictionary Top-K grouped merge under `pool`.
fn assert_small_dict_topk(
    pool: &Arc<dyn MemoryPool>,
    arena: Arc<ByteArena>,
    plan: PartitionPlan,
    top: super::DistinctTopKSpec,
) {
    use super::{DictCodeRef, DictDistinctPair, DictDistinctPartitionChunks, DictRegistry};

    let codes = [1_i64, 2, 2]
        .map(|v| DictDistinctPair::new(DictCodeRef::NULL, v, super::mix_u64(v.cast_unsigned())));
    let dict = super::run_dict_grouped_merge(
        vec![vec![]],
        vec![vec![Some(DictDistinctPartitionChunks::I64(vec![
            codes.to_vec(),
        ]))]],
        super::TrackedReservation::new("test indices", pool),
        super::GroupedMergeSpec {
            rider_kinds: Arc::new(vec![]),
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            effective_top_k: Some(top),
            partition_plan: plan,
            payload: super::PayloadStats::default(),
        },
        super::GroupedMergeResources {
            arena,
            memory_pool: Arc::clone(pool),
            ingest_pool: Arc::new(super::IngestReservationPool::default()),
            cpu_budget: 1,
            cancel: None,
            diagnostics: None,
        },
        Arc::new(DictRegistry::for_worker(0)),
    )
    .expect("small dictionary Top-K");
    assert_eq!(
        (dict.0.len(), dict.0[0].distinct_counts.as_slice()),
        (1, [2].as_slice())
    );
    drop(dict);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies small Top-K typed & dictionary grouped merges against both
/// `UnboundedMemoryPool` and `256 KiB` `GreedyMemoryPool`, plus ordinary
/// `grouped_merge_grant` fallback sizing.
fn assert_small_topk_and_fallback_grant(hasher: &LocalByteHasher) {
    use super::{DistinctPair, IngestReservationPool};
    use crate::oracle::fused::merge::Int64GroupKey;
    use datafusion::execution::memory_pool::UnboundedMemoryPool;

    let top = super::DistinctTopKSpec {
        limit: 1_000_000,
        offset: 0,
        order_by: super::DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: None,
    };
    let pools: [Arc<dyn MemoryPool>; 2] = [
        Arc::new(UnboundedMemoryPool::default()),
        Arc::new(GreedyMemoryPool::new(256 << 10)),
    ];
    for pool in pools {
        let arena = Arc::new(ByteArena::new());
        let plan = PartitionPlan::with_bits(3);
        let pairs = [1_i64, 2, 2]
            .map(|v| DistinctPair::from_key_val(Int64GroupKey(Some(7)), v, &arena, hasher));
        let typed = super::run_grouped_merge(
            vec![vec![]],
            vec![vec![Some(DistinctPartitionChunks::I64(vec![
                pairs.to_vec(),
            ]))]],
            super::TrackedReservation::new("test indices", &pool),
            super::GroupedMergeSpec {
                rider_kinds: Arc::new(vec![]),
                num_distincts: 1,
                mode: AggregateOutputMode::Single,
                effective_top_k: Some(top),
                partition_plan: plan,
                payload: super::PayloadStats::default(),
            },
            super::GroupedMergeResources {
                arena: Arc::clone(&arena),
                memory_pool: Arc::clone(&pool),
                ingest_pool: Arc::new(IngestReservationPool::default()),
                cpu_budget: 1,
                cancel: None,
                diagnostics: None,
            },
        )
        .expect("small typed Top-K");
        assert_eq!(
            (typed.0.len(), typed.0[0].distinct_counts.as_slice()),
            (1, [2].as_slice())
        );
        drop(typed);
        assert_eq!(pool.reserved(), 0);
        assert_small_dict_topk(&pool, arena, plan, top);
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 10));
    let fallback = super::grouped_merge_grant(
        &pool,
        &[(1024, 0, ())],
        8,
        |n| n * 32,
        (|n| n * 64, 0),
        None,
    )
    .expect("ordinary fallback");
    assert_eq!(
        (fallback.share.owner_count(), fallback.share.bytes()),
        (1, 128 << 10)
    );
    drop(fallback);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies tight-pool multi-chunk owner fold completes with zero growth and
/// zero rescatter.
fn assert_tight_pool_zero_growth_owner_fold(hasher: &LocalByteHasher) {
    use std::collections::HashSet;

    use crate::oracle::fused::distinct::{
        DedupContext, DistinctPair, reset_distinct_fold_telemetry, snapshot_distinct_fold_telemetry,
    };
    use crate::oracle::fused::merge::Int64GroupKey;

    reset_distinct_fold_telemetry();
    let arena = ByteArena::new();
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024));
    let mut chunks: Vec<Vec<DistinctPair<Int64GroupKey, i64>>> = Vec::with_capacity(4);
    let mut expected: HashMap<i64, HashSet<i64>> = HashMap::new();
    for w in 0..4i64 {
        let mut chunk = Vec::with_capacity(16_384);
        for i in 0..16_384i64 {
            let (g, v) = ((i + w) % 64, (i * 17 + w * 3) % 4_096);
            chunk.push(DistinctPair::from_key_val(
                Int64GroupKey(Some(g)),
                v,
                &arena,
                hasher,
            ));
            expected.entry(g).or_default().insert(v);
        }
        chunks.push(chunk);
    }
    let ctx = DedupContext {
        arena: &arena,
        hasher,
        memory_pool: &tight_pool,
        ingest_res: None,
        max_dedup_threads: 4,
        cancel: None,
        partition_plan: PartitionPlan::with_bits(7),
        owner_share: test_owner_share(&tight_pool, 2),
        phase_grant: None,
        workers_probe: None,
    };
    let mut got: HashMap<i64, u64> = HashMap::new();
    DistinctPartitionChunks::I64(chunks)
        .dedup_counts(&ctx, |k, c| {
            *got.entry(k.0.expect("non-null")).or_default() += c;
            Ok(())
        })
        .expect("tight-pool multi-chunk owner fold");
    let snap = snapshot_distinct_fold_telemetry();
    assert_eq!(
        (
            snap.owner_table_growth_events,
            snap.first_scatter_input_records
        ),
        (0, 0)
    );
    assert_eq!(got.len(), expected.len());
    for (g, vals) in &expected {
        assert_eq!(got[g], u64::try_from(vals.len()).expect("fits"));
    }
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies runtime `PartitionPlan` sizing, disjoint 8-way `SubSplitFilter`
/// routing + H2 decorrelation, and tight-pool zero-growth / zero-rescatter
/// owner folding. Returns the 100M-row `PartitionPlan`.
fn assert_partition_plan_routing_and_zero_growth(hasher: &LocalByteHasher) -> PartitionPlan {
    use std::collections::HashSet;

    use crate::oracle::hash_partition::{SubSplitFilter, T1_DEFAULT_BYTES, TABLE_HASH_ROTATE_LEFT};

    let plan_absent = PartitionPlan::for_estimate(0, 32, 4, 64 * 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!(
        (plan_absent.num_partitions, plan_absent.opened_bits),
        (16, 4)
    );
    let plan_small = PartitionPlan::for_estimate(1_000, 32, 1, 64 * 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!((plan_small.num_partitions, plan_small.opened_bits), (8, 3));
    let plan_width8 = PartitionPlan::for_estimate(1_000, 32, 8, 64 * 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!(plan_width8.num_partitions, 64);
    let narrow = PartitionPlan::for_estimate(100_000_000, 32, 7, 16 << 20, T1_DEFAULT_BYTES);
    assert_eq!(narrow.num_partitions, 512);
    let plan_100m = PartitionPlan::for_estimate(100_000_000, 32, 16, 16 << 20, T1_DEFAULT_BYTES);
    assert_eq!(plan_100m.num_partitions, 256);
    assert!(plan_100m.num_partitions.is_power_of_two() && plan_100m.block_records(32) > 0);
    let plan_overflow =
        PartitionPlan::for_estimate(u64::MAX, u64::MAX, 16, 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!(
        (
            plan_overflow.planned_bits,
            plan_overflow.num_partitions,
            plan_overflow.opened_bits
        ),
        (11, 64, 6)
    );

    let root_filter = SubSplitFilter::root(plan_100m.radix_shift());
    let mut part_counts = vec![0usize; plan_100m.num_partitions];
    for i in 0..10_000u64 {
        let h = i
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(17)
            .wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let p = plan_100m.partition_for_hash(h);
        assert!(p < plan_100m.num_partitions);
        part_counts[p] += 1;
        let mut lvl1_hits = 0usize;
        for c1 in 0..8u64 {
            let f1 = root_filter.refine_child(c1);
            if f1.matches(h) {
                lvl1_hits += 1;
                let lvl2_hits = (0..8u64)
                    .filter(|&c2| f1.refine_child(c2).matches(h))
                    .count();
                assert_eq!(lvl2_hits, 1);
            }
        }
        assert_eq!(lvl1_hits, 1);
    }
    assert_eq!(part_counts.iter().sum::<usize>(), 10_000);

    let f1_0 = root_filter.refine_child(0);
    let h2_tags: HashSet<u8> = (0..512u64)
        .map(|i| {
            let h = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) << (plan_100m.radix_shift() + 3);
            assert_eq!(plan_100m.partition_for_hash(h), 0);
            assert!(f1_0.matches(h));
            (h.rotate_left(TABLE_HASH_ROTATE_LEFT) >> 57) as u8
        })
        .collect();
    assert!(h2_tags.len() >= 64);

    assert_tight_pool_zero_growth_owner_fold(hasher);
    plan_100m
}

/// Builds the Dictionary + Arrow Utf8 pair of batches for
/// [`assert_mixed_dict_arrow_and_empty_merge_parity`].
fn build_mixed_dict_and_plain_batches() -> (RecordBatch, RecordBatch) {
    let dict_schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new(
            "val",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            true,
        ),
    ]));
    let plain_schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new("val", DataType::Utf8, true),
    ]));
    let dict_batch = RecordBatch::try_new(
        dict_schema,
        vec![
            Arc::new(StringArray::from(vec![
                Some("g1"),
                Some("g1"),
                Some("g1"),
                Some("g2"),
                None,
                None,
            ])),
            Arc::new(
                vec![
                    Some("alpha"),
                    Some("alpha"),
                    Some(""),
                    None,
                    Some("alpha"),
                    Some("beta"),
                ]
                .into_iter()
                .collect::<DictionaryArray<Int32Type>>(),
            ),
        ],
    )
    .expect("dict batch");
    let plain_batch = RecordBatch::try_new(
        plain_schema,
        vec![
            Arc::new(StringArray::from(vec![
                Some("g1"),
                Some("g1"),
                Some("g2"),
                Some("g2"),
                None,
            ])),
            Arc::new(StringArray::from(vec![
                Some("alpha"),
                Some("gamma"),
                Some("delta"),
                Some(""),
                Some("beta"),
            ])),
        ],
    )
    .expect("plain batch");
    (dict_batch, plain_batch)
}

/// Verifies empty-input canonical merges for both global and grouped specs.
async fn assert_empty_canonical_merges() {
    for &is_grouped in &[false, true] {
        let spec = FusedDistinctSpec {
            group_cols: is_grouped
                .then_some((0, DataType::Int64))
                .into_iter()
                .collect(),
            distincts: vec![DistinctColSpec {
                col_idx: usize::from(is_grouped),
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![],
            output_mode: AggregateOutputMode::Single,
        };
        for &width in &[1usize, 4usize] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
            let (out, res) = merge_workers_parallel(
                spec.clone(),
                Vec::new(),
                AggregateOutputMode::Single,
                Arc::clone(&pool),
                width,
                None,
                None,
            )
            .await
            .expect("empty merge");
            assert_eq!(out.num_rows(), 0);
            drop(res);
            assert_eq!(pool.reserved(), 0);
        }
    }
}

/// Verifies width-1 vs width-4 parity for mixed Dictionary + Arrow Utf8 (Q28
/// shape) in `Single` and `Partial` modes, plus empty-input canonical merges.
async fn assert_mixed_dict_arrow_and_empty_merge_parity(fanout_plan: PartitionPlan) {
    let (dict_batch, plain_batch) = build_mixed_dict_and_plain_batches();

    for mode in [AggregateOutputMode::Single, AggregateOutputMode::Partial] {
        let spec = FusedDistinctSpec {
            group_cols: vec![(0, DataType::Utf8)],
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Utf8,
                val_kind: DistinctValKind::Bytes,
            }],
            riders: vec![],
            output_mode: mode,
        };
        let mut outs = Vec::new();
        for width in [1usize, 4usize] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let mut w0 = FusedDistinctAggregator::new_for_worker_with_plan(
                spec.clone(),
                Arc::clone(&pool),
                None,
                0,
                fanout_plan,
            );
            let mut w1 = FusedDistinctAggregator::new_for_worker_with_plan(
                spec.clone(),
                Arc::clone(&pool),
                None,
                1,
                fanout_plan,
            );
            w0.ingest_batch(&dict_batch).expect("ingest dict");
            w1.ingest_batch(&plain_batch).expect("ingest plain");
            let (out, res) = merge_workers_parallel(
                spec.clone(),
                vec![w0, w1],
                mode,
                Arc::clone(&pool),
                width,
                None,
                None,
            )
            .await
            .expect("merge mixed");
            drop(res);
            assert_eq!(pool.reserved(), 0);
            outs.push(out);
        }
        assert_eq!((outs[0].num_rows(), outs[1].num_rows()), (3, 3));
        if mode == AggregateOutputMode::Single {
            let to_map = |b: &RecordBatch| -> HashMap<Option<String>, i64> {
                let g = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("grp");
                let c = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt");
                (0..b.num_rows())
                    .map(|r| ((!g.is_null(r)).then(|| g.value(r).to_owned()), c.value(r)))
                    .collect()
            };
            let m1 = to_map(&outs[0]);
            assert_eq!(m1, to_map(&outs[1]));
            assert_eq!(
                (
                    m1[&Some("g1".to_owned())],
                    m1[&Some("g2".to_owned())],
                    m1[&None]
                ),
                (3, 2, 2)
            );
        }
    }
    assert_empty_canonical_merges().await;
}

/// Verifies width-1 vs width-4 parity for 32,768-row nullable `Int64` inputs
/// under `fanout_plan` (`> 64` partitions).
async fn assert_int64_null_large_fanout_parity(fanout_plan: PartitionPlan) {
    use std::collections::HashSet;

    let int_schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, true),
        Field::new("val", DataType::Int64, true),
    ]));
    let n_rows = 32_768usize;
    let (mut grps, mut vals) = (Vec::with_capacity(n_rows), Vec::with_capacity(n_rows));
    let mut expected: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
    for i in 0..n_rows {
        let g = (!i.is_multiple_of(97)).then(|| i64::try_from(i % 256).expect("fits"));
        let v = (!i.is_multiple_of(101)).then(|| i64::try_from((i * 31) % 512).expect("fits"));
        grps.push(g);
        vals.push(v);
        let entry = expected.entry(g).or_default();
        if let Some(vv) = v {
            entry.insert(vv);
        }
    }
    let int_batch = RecordBatch::try_new(
        int_schema,
        vec![
            Arc::new(Int64Array::from(grps)),
            Arc::new(Int64Array::from(vals)),
        ],
    )
    .expect("int batch");
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![],
        output_mode: AggregateOutputMode::Single,
    };
    let mut maps = Vec::new();
    for width in [1usize, 4usize] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let chunk = int_batch.num_rows() / 4;
        let workers = (0..4usize)
            .map(|w| {
                let mut agg = FusedDistinctAggregator::new_for_worker_with_plan(
                    spec.clone(),
                    Arc::clone(&pool),
                    None,
                    u32::try_from(w).expect("fits"),
                    fanout_plan,
                );
                agg.ingest_batch(&int_batch.slice(w * chunk, chunk))
                    .expect("ingest int");
                agg
            })
            .collect();
        let (out, res) = merge_workers_parallel(
            spec.clone(),
            workers,
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            width,
            None,
            None,
        )
        .await
        .expect("merge int");
        drop(res);
        assert_eq!(pool.reserved(), 0);
        let g_col = out
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("grp");
        let c_col = out
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        let map: HashMap<Option<i64>, i64> = (0..out.num_rows())
            .map(|r| ((!g_col.is_null(r)).then(|| g_col.value(r)), c_col.value(r)))
            .collect();
        maps.push(map);
    }
    assert_eq!(maps[0], maps[1]);
    assert_eq!(maps[0].len(), expected.len());
    for (k, s) in &expected {
        assert_eq!(maps[0][k], i64::try_from(s.len()).expect("fits"));
    }
}

/// Verifies duplicates at capacity succeed without growth, oversized Partial
/// Verifies oversized `Partial` byte values and forced-collision route-bit
/// exhaustion both fail before mutation with zero residual reservations.
fn assert_oversized_and_route_exhaustion(
    plan_100m: PartitionPlan,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) {
    use crate::oracle::fused::distinct::{
        DistinctDedupScratch, DistinctOwnerFilter, DistinctPair, OwnerFoldConfig,
        fold_owner_region_subsplit,
    };
    use crate::oracle::fused::merge::{ArenaStr, Int64GroupKey};
    use crate::oracle::memory::TrackedReservation;

    let mut big_arena = ByteArena::new();
    let big_ref = big_arena
        .push_bytes(&vec![b'X'; 128 * 1024], hasher)
        .expect("intern big");
    let big_pair = DistinctPair::from_key_val(Int64GroupKey(Some(1)), big_ref, &big_arena, hasher);
    let big_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let mut big_tracked = TrackedReservation::new("contract_100m::oversized", &big_pool);
    let mut big_dedup = DistinctDedupScratch::<Int64GroupKey, ArenaStr>::with_capacity(64);
    big_tracked
        .sync_exact(big_dedup.allocated_bytes())
        .expect("reserve");
    let (mut big_acc, mut mutated) = (0usize, 0usize);
    let big_cfg = OwnerFoldConfig {
        arena: &big_arena,
        hasher,
        cancel: None,
        max_pair_slots: 64,
        filter_by_group_hash: false,
        partial_region_bytes: Some(64 * 1024),
    };
    let err = fold_owner_region_subsplit(
        &[vec![big_pair]],
        DistinctOwnerFilter::root(plan_100m.radix_shift()),
        &big_cfg,
        &mut big_dedup,
        &mut big_tracked,
        &mut big_acc,
        &mut |_, _, _| {
            mutated += 1;
            Ok(0)
        },
    )
    .expect_err("oversized Partial byte value");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)) && mutated == 0);
    drop((big_dedup, big_tracked));
    assert_eq!(big_pool.reserved(), 0);

    let colliding_hash: u64 = 0x5555_AAAA_5555_AAAA;
    let col_pairs: Vec<_> = (0..128i64)
        .map(|v| DistinctPair::new(Int64GroupKey(Some(1)), v, colliding_hash))
        .collect();
    let col_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let mut col_tracked = TrackedReservation::new("contract_100m::collide", &col_pool);
    let mut col_dedup = DistinctDedupScratch::<Int64GroupKey, i64>::with_capacity(32);
    col_tracked
        .sync_exact(col_dedup.allocated_bytes())
        .expect("reserve");
    let (mut col_acc, mut col_mutated) = (0usize, 0usize);
    let col_cfg = OwnerFoldConfig {
        arena,
        hasher,
        cancel: None,
        max_pair_slots: 32,
        filter_by_group_hash: false,
        partial_region_bytes: None,
    };
    let col_err = fold_owner_region_subsplit(
        &[col_pairs],
        DistinctOwnerFilter::root(plan_100m.radix_shift()),
        &col_cfg,
        &mut col_dedup,
        &mut col_tracked,
        &mut col_acc,
        &mut |_, _, _| {
            col_mutated += 1;
            Ok(0)
        },
    )
    .expect_err("route-bit exhaustion");
    assert!(matches!(col_err, DataFusionError::ResourcesExhausted(_)) && col_mutated == 0);
    drop((col_dedup, col_tracked));
    assert_eq!(col_pool.reserved(), 0);
}

/// byte values fail before mutation, and forced-collision route-bit exhaustion
/// fails before mutation with zero residual reservations.
fn assert_capacity_oversized_and_route_exhaustion(
    plan_100m: PartitionPlan,
    hasher: &LocalByteHasher,
) {
    use crate::oracle::fused::distinct::{
        BoundedPairInsert, DistinctDedupScratch, DistinctPair, reset_distinct_fold_telemetry,
        snapshot_distinct_fold_telemetry,
    };
    use crate::oracle::fused::merge::Int64GroupKey;
    use crate::oracle::memory::TrackedReservation;

    reset_distinct_fold_telemetry();
    let arena = ByteArena::new();
    let cap = 64usize;
    let mut dedup = DistinctDedupScratch::<Int64GroupKey, i64>::with_capacity(cap);
    let init_alloc = dedup.allocated_bytes();
    let mut tracked = TrackedReservation::new(
        "contract_100m::dup_at_cap",
        &(Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024)) as Arc<dyn MemoryPool>),
    );
    tracked.sync_exact(init_alloc).expect("reserve init");
    for i in 0..cap {
        let p = DistinctPair::from_key_val(
            Int64GroupKey(Some(0)),
            i64::try_from(i).expect("fits"),
            &arena,
            hasher,
        );
        assert_eq!(
            dedup
                .try_insert_pair_bounded(p, cap, &arena, &mut tracked, 0)
                .expect("insert"),
            BoundedPairInsert::Inserted
        );
    }
    for i in 0..cap {
        let p = DistinctPair::from_key_val(
            Int64GroupKey(Some(0)),
            i64::try_from(i).expect("fits"),
            &arena,
            hasher,
        );
        assert_eq!(
            dedup
                .try_insert_pair_bounded(p, cap, &arena, &mut tracked, 0)
                .expect("dup"),
            BoundedPairInsert::Duplicate
        );
    }
    let overflow_pair = DistinctPair::from_key_val(
        Int64GroupKey(Some(0)),
        i64::try_from(cap + 1).expect("fits"),
        &arena,
        hasher,
    );
    assert_eq!(
        dedup
            .try_insert_pair_bounded(overflow_pair, cap, &arena, &mut tracked, 0)
            .expect("overflow"),
        BoundedPairInsert::Overflow
    );
    assert_eq!(
        (dedup.seen.len(), dedup.allocated_bytes()),
        (cap, init_alloc)
    );
    assert_eq!(
        snapshot_distinct_fold_telemetry().owner_table_growth_events,
        0
    );
    drop((dedup, tracked));
    assert_oversized_and_route_exhaustion(plan_100m, &arena, hasher);
}

/// Verifies concurrent `MergePhaseGrant` bounding across 4 owners.
fn assert_four_owner_concurrent_grant() {
    use crate::oracle::memory::MergePhaseGrant;

    let grant_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024));
    let grant = MergePhaseGrant::acquire(
        &grant_pool,
        "contract_100m::concurrent_grant",
        4,
        0,
        Some(256 * 1024),
    )
    .expect("acquire 4-owner grant");
    let share_bytes = grant.owner_share().bytes();
    assert_eq!(grant.admitted_bytes(), share_bytes * 4);

    let barrier = std::sync::Barrier::new(5);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let charge = grant.try_charge_within_grant(share_bytes);
                barrier.wait();
                barrier.wait();
                charge.expect("charge owner share within grant");
                grant.release_within_grant(share_bytes);
            });
        }
        barrier.wait();
        let charged = grant.charged_bytes();
        let extra = grant.try_charge_within_grant(1);
        barrier.wait();
        assert_eq!(charged, grant.admitted_bytes());
        assert!(matches!(extra, Err(DataFusionError::ResourcesExhausted(_))));
    });
    assert_eq!(grant.charged_bytes(), 0);
    drop(grant);
    assert_eq!(grant_pool.reserved(), 0);
}

/// Verifies concurrent `MergePhaseGrant` bounding across 4 owners, pre-cancelled
/// merge settlement, and 512-byte merge pool OOM settlement.
async fn assert_concurrent_grant_cancel_and_oom(plan_100m: PartitionPlan) {
    assert_four_owner_concurrent_grant();

    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![],
        output_mode: AggregateOutputMode::Single,
    };
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("grp", DataType::Int64, false),
            Field::new("val", DataType::Int64, false),
        ])),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
            Arc::new(Int64Array::from(vec![10, 20, 30, 40])),
        ],
    )
    .expect("cancel batch");

    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut w = FusedDistinctAggregator::new_for_worker_with_plan(
        spec.clone(),
        Arc::clone(&cancel_pool),
        None,
        0,
        plan_100m,
    );
    w.ingest_batch(&batch).expect("ingest cancel batch");
    let cancel_err = merge_workers_parallel(
        spec.clone(),
        vec![w],
        AggregateOutputMode::Single,
        Arc::clone(&cancel_pool),
        2,
        Some(&cancel),
        None,
    )
    .await
    .err()
    .expect("cancelled merge");
    assert!(matches!(cancel_err, DataFusionError::Execution(_)));
    assert_eq!(cancel_pool.reserved(), 0);

    let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut w_ok = FusedDistinctAggregator::new_for_worker_with_plan(
        spec.clone(),
        Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024)),
        None,
        0,
        plan_100m,
    );
    w_ok.ingest_batch(&batch).expect("ingest oom batch");
    let oom_err = merge_workers_parallel(
        spec,
        vec![w_ok],
        AggregateOutputMode::Single,
        Arc::clone(&oom_pool),
        2,
        None,
        None,
    )
    .await
    .err()
    .expect("512-byte merge pool");
    assert!(matches!(oom_err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(oom_pool.reserved(), 0);
}

/// Verifies output batch parity for [`assert_100m_width1_ingest`].
fn assert_100m_width1_output(
    w1_rb: &RecordBatch,
    expected_w1: &HashMap<i64, (std::collections::HashSet<i64>, i64)>,
) {
    let gs = w1_rb
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("grp");
    let dc = w1_rb
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let sm = w1_rb
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    let got_w1: HashMap<i64, (i64, i64)> = (0..w1_rb.num_rows())
        .map(|i| (gs.value(i), (dc.value(i), sm.value(i))))
        .collect();
    assert_eq!(got_w1.len(), expected_w1.len());
    for (g, (set, sum)) in expected_w1 {
        assert_eq!(got_w1[g], (i64::try_from(set.len()).expect("fits"), *sum));
    }
}

/// Verifies width-1 grouped execution over 100M ingested rows with a hot group.
async fn assert_100m_width1_ingest(typed_grouped: FusedDistinctSpec) {
    use crate::oracle::fused::distinct::reset_distinct_fold_telemetry;
    use crate::oracle::fused::test_support::PeakTrackingPool;
    use std::collections::HashSet;

    reset_distinct_fold_telemetry();
    let w1_pool: Arc<dyn MemoryPool> = Arc::new(PeakTrackingPool::new(Arc::new(
        GreedyMemoryPool::new(64 * 1024 * 1024),
    )));
    let w1_spec = FusedDistinctSpec {
        riders: vec![RiderColSpec {
            col_idx: Some(1),
            kind: RiderKind::Sum {
                input_type: DataType::Int64,
                output_type: DataType::Int64,
            },
        }],
        ..typed_grouped
    };
    let n_rows = 320_000i64;
    let grp_vals: Vec<i64> = (0..n_rows).map(|i| i % 256).collect();
    let dist_vals: Vec<i64> = (0..n_rows).map(|i| (i * 131 + 7) % 100_000).collect();
    let mut expected_w1: HashMap<i64, (HashSet<i64>, i64)> = HashMap::new();
    for (&g, &v) in grp_vals.iter().zip(&dist_vals) {
        let e = expected_w1.entry(g).or_default();
        e.0.insert(v);
        e.1 += v;
    }
    let w1_batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("grp", DataType::Int64, false),
            Field::new("val", DataType::Int64, false),
        ])),
        vec![
            Arc::new(Int64Array::from(grp_vals)),
            Arc::new(Int64Array::from(dist_vals)),
        ],
    )
    .expect("w1 batch");
    let mut w1_agg = FusedDistinctAggregator::new_for_worker_with_plan(
        w1_spec.clone(),
        Arc::clone(&w1_pool),
        None,
        0,
        PartitionPlan::with_bits(3),
    );
    w1_agg.ingest_batch(&w1_batch).expect("ingest w1 batch");
    let repeated = RecordBatch::try_new(
        w1_batch.schema(),
        vec![
            Arc::new(Int64Array::from(vec![0; 996_800])),
            Arc::new(Int64Array::from(vec![7; 996_800])),
        ],
    )
    .expect("skew batch");
    for _ in 0..100 {
        w1_agg
            .ingest_batch(&repeated)
            .expect("ingest repeated hot group");
    }
    expected_w1.get_mut(&0).expect("hot group").1 += 99_680_000 * 7;
    assert_eq!(w1_agg.consumed_rows(), 100_000_000);
    let source_pairs = w1_agg.total_scattered_pairs();
    assert!(source_pairs >= 320_000);
    super::reset_owner_region_distinct_metrics();
    let (w1_rb, w1_res) = merge_workers_parallel(
        w1_spec,
        vec![w1_agg],
        AggregateOutputMode::Single,
        Arc::clone(&w1_pool),
        1,
        None,
        None,
    )
    .await
    .expect("width-1 grouped merge");
    let (folds, splits, visits) = super::owner_region_distinct_metrics();
    assert!(folds > 0 && splits == 0 && visits == source_pairs);
    assert_100m_width1_output(&w1_rb, &expected_w1);
    drop(w1_res);
    assert_eq!(w1_pool.reserved(), 0);
}

/// Verifies `FusedDistinctSpec::planned_record_width_bytes` and width-1
/// grouped execution over 100M ingested rows with a hot group.
async fn assert_record_widths_and_100m_width1_ingest() {
    use crate::oracle::fused::distinct::DistinctPair;
    use crate::oracle::fused::merge::Int64GroupKey;

    let plain = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: vec![],
        output_mode: AggregateOutputMode::Single,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
    for (full, fallback, expected) in [(true, false, 2), (false, true, 2), (true, true, 3)] {
        let mut worker = FusedDistinctAggregator::for_estimate(
            plain.clone(),
            Arc::clone(&pool),
            None,
            0,
            1_000_000,
            1,
            128 << 20,
        );
        if full {
            worker
                .ingest_global_full_dict(0, &make_test_flat_dict(&["a", "b"]), 1_000_000)
                .expect("full");
        }
        if fallback {
            let values: arrow::array::ArrayRef = Arc::new(StringArray::from(vec!["b", "c"]));
            worker
                .ingest_batch(&RecordBatch::try_from_iter([("v", values)]).expect("plain"))
                .expect("fallback");
        }
        assert_eq!(
            worker.physical_plan().num_partitions(),
            if full { 32 } else { 64 }
        );
        let result = worker.finish_final().expect("physical merge");
        assert_eq!(
            (
                result.num_rows(),
                result
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt")
                    .value(0)
            ),
            (1, expected)
        );
    }
    assert_eq!(pool.reserved(), 0);

    let dict_grouped = FusedDistinctSpec {
        group_cols: vec![(
            0,
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
        )],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![],
        output_mode: AggregateOutputMode::Single,
    };
    let typed_grouped = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        ..dict_grouped.clone()
    };
    assert_eq!(dict_grouped.planned_record_width_bytes(), 24);
    assert_eq!(
        typed_grouped.planned_record_width_bytes(),
        u64::try_from(size_of::<DistinctPair<Int64GroupKey, i64>>()).expect("fits")
    );
    for (ty, width) in [
        (DataType::Utf8, dict_grouped.planned_record_width_bytes()),
        (
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Int64)),
            typed_grouped.planned_record_width_bytes(),
        ),
    ] {
        assert_eq!(
            FusedDistinctSpec {
                group_cols: vec![(0, ty)],
                ..typed_grouped.clone()
            }
            .planned_record_width_bytes(),
            width
        );
    }

    assert_100m_width1_ingest(typed_grouped).await;
}

/// Verifies 2,048-partition `DictOwnerRuns` exact 1x visits across every partition.
fn assert_owner_runs_2048_exact_visits(hasher: &LocalByteHasher) {
    use crate::oracle::fused::distinct::{
        count_owner_run_entries_for_partition, owner_run_raw_visits, reset_owner_run_raw_visits,
        visit_owner_run_entries_for_partition,
    };
    use crate::oracle::fused::merge::owner_runs::DictOwnerRuns;
    use crate::storage::file_cache::{FlatDict, RetainedFlatDict, UncachedFlatDictReservation};

    let num_dict_entries = 4_096usize;
    let mut offsets = Vec::with_capacity(num_dict_entries + 1);
    let mut bytes = Vec::new();
    offsets.push(0u32);
    let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(num_dict_entries);
    for idx in 0..num_dict_entries {
        let s = format!("url_{idx:05}");
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("fits"));
        pairs.push((
            hasher.hash_bytes(s.as_bytes()),
            u32::try_from(idx).expect("fits"),
        ));
    }
    let retained_flat = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: offsets.into(),
            bytes,
            is_sorted: false,
            empty_code: None,
            is_binary: false,
        },
        reservation: None,
    }));
    let owner_runs = vec![(
        0u32,
        Arc::new(DictOwnerRuns::from_forced_hashes_for_test(
            &retained_flat,
            &pairs,
        )),
    )];
    let plan_2048 = PartitionPlan::with_bits(11);
    assert_eq!(plan_2048.num_partitions(), 2_048);
    reset_owner_run_raw_visits();
    let (mut counted, mut visited) = (0usize, 0usize);
    for part_idx in 0..plan_2048.num_partitions() {
        let c = count_owner_run_entries_for_partition(part_idx, plan_2048, &owner_runs);
        counted += c;
        if c == 0 {
            continue;
        }
        let _ = visit_owner_run_entries_for_partition(
            part_idx,
            plan_2048,
            &owner_runs,
            None,
            |entry| {
                assert_eq!(plan_2048.partition_for_hash(entry.val_hash), part_idx);
                visited += 1;
                Ok(std::ops::ControlFlow::Continue(()))
            },
        )
        .expect("visit owner run partition");
    }
    assert_eq!(
        (counted, visited, owner_run_raw_visits()),
        (num_dict_entries, num_dict_entries, num_dict_entries)
    );
}

/// Verifies partial scalar-copy refusal before allocation and recovery once
/// sibling grant headroom returns.
fn assert_partial_scalar_copy_refusal_and_recovery(
    ctx: &super::PartitionMergeContext<'_>,
    grant: &Arc<crate::oracle::memory::MergePhaseGrant>,
    value: crate::oracle::fused::merge::ArenaStr,
) {
    use crate::oracle::fused::distinct::DistinctPair;
    use crate::oracle::fused::merge::Int64GroupKey;
    use crate::oracle::memory::TrackedReservation;

    let mut sibling = TrackedReservation::within_grant(Arc::clone(grant));
    sibling
        .sync_exact(grant.admitted_bytes() - (64 << 10))
        .expect("sibling");
    let payload = DistinctPair::from_key_val(Int64GroupKey(Some(1)), value, ctx.arena, ctx.hasher);
    super::SCALAR_COPIES.set(0);
    let partial_ctx = super::PartitionMergeContext {
        mode: AggregateOutputMode::Partial,
        ..*ctx
    };
    let refused = super::super::merge::merge_partition_with_threshold(
        vec![],
        vec![(
            0,
            DistinctPartitionChunks::Bytes(vec![vec![payload, payload]]),
        )],
        &partial_ctx,
        1,
    );
    assert!(matches!(
        refused,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(
        (super::SCALAR_COPIES.get(), grant.charged_bytes()),
        (0, sibling.reserved_bytes())
    );
    drop(sibling);
    let admitted = super::super::merge::merge_partition_with_threshold(
        vec![],
        vec![(
            0,
            DistinctPartitionChunks::Bytes(vec![vec![payload, payload]]),
        )],
        &partial_ctx,
        1,
    )
    .expect("admitted partial payload");
    assert_eq!(
        (
            super::SCALAR_COPIES.get(),
            admitted.groups[0].distinct_values[0].len()
        ),
        (1, 1)
    );
    drop(admitted);
}

/// Verifies 2,048-partition `DictOwnerRuns` exact 1x visits, phase-grant
/// scratch reuse, and partial scalar-copy refusal before allocation.
fn assert_owner_runs_2048_and_phase_grant_reuse(hasher: &LocalByteHasher) {
    use super::PartitionMergeContext;
    use crate::oracle::fused::distinct::DistinctPair;
    use crate::oracle::fused::merge::Int64GroupKey;

    assert_owner_runs_2048_exact_visits(hasher);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let grant =
        Arc::new(super::acquire_distinct_merge_grant(&pool, "heavy", 2, None).expect("grant"));
    let mut arena = ByteArena::new();
    let value = arena
        .push_bytes(&vec![1; 128 << 10], hasher)
        .expect("payload");
    let ctx = PartitionMergeContext {
        rider_kinds: &[],
        num_distincts: 1,
        mode: AggregateOutputMode::Single,
        arena: &arena,
        hasher,
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        top_k: None,
        partition_plan: PartitionPlan::with_bits(3),
        owner_share: grant.owner_share(),
        phase_grant: Some(&grant),
    };
    let pairs: Vec<_> = (0..8192_i64)
        .map(|v| DistinctPair::from_key_val(Int64GroupKey(Some(1)), v, &arena, hasher))
        .collect();
    let columns = vec![(0, DistinctPartitionChunks::I64(vec![pairs]))];
    let mut scratch = super::GroupFoldScratch::new(&columns, ctx.owner_share);
    let a = super::super::merge::merge_partition(&mut scratch, vec![], columns, &ctx)
        .expect("typed owner");
    assert!(grant.charged_bytes() > 0);
    drop(scratch);
    assert_eq!(
        (
            grant.charged_bytes(),
            a.groups[0].distinct_counts.as_slice()
        ),
        (0, [8192].as_slice())
    );
    assert!(pool.reserved() > grant.admitted_bytes());
    drop(a);

    let top = super::DistinctTopKSpec {
        limit: 1,
        offset: 0,
        order_by: super::DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let grouped: Vec<_> = (0..1024_i64)
        .map(|v| DistinctPair::from_key_val(Int64GroupKey(Some(v)), v, &arena, hasher))
        .collect();
    super::SCRATCH_BUILDS.set(0);
    super::SOURCE_RUN.set(Some((grouped.as_ptr().addr(), 0)));
    let merged = super::super::merge::merge_partition_with_threshold(
        vec![],
        vec![(0, DistinctPartitionChunks::I64(vec![grouped]))],
        &PartitionMergeContext {
            top_k: Some(top),
            ..ctx
        },
        32,
    )
    .expect("recursive fold");
    assert!(super::SOURCE_RUN.take().expect("typed passes").1 > 1);
    assert!(merged.split_diag.max_split_depth >= 2);
    assert_eq!((merged.groups.len(), super::SCRATCH_BUILDS.get()), (1, 1));
    drop(merged);
    assert_eq!(grant.charged_bytes(), 0);

    assert_partial_scalar_copy_refusal_and_recovery(&ctx, &grant, value);
    drop(grant);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies bounded dictionary Top-K leaf draining under a constrained pool.
fn assert_bounded_dict_topk_drain(
    pool: &Arc<dyn MemoryPool>,
    dicts: super::DictRegistry,
    id: u32,
    pairs: Vec<super::DictDistinctPair<i64>>,
) {
    use super::{DictCodeRef, DictDistinctPartitionChunks, IngestReservationPool};

    type Column = (usize, DictDistinctPartitionChunks);
    let top = super::DistinctTopKSpec {
        limit: 1,
        offset: 0,
        order_by: super::DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let diag = Arc::new(super::GroupedMergeDiagnostics::default());
    let schedule = size_of::<(usize, usize, (Vec<super::DictRiderChunk>, Vec<Column>))>()
        + size_of::<Column>();
    let available = ((1 << 20) - pool.reserved() - schedule) / 2;
    let result = super::run_dict_grouped_merge(
        vec![vec![]],
        vec![vec![Some(DictDistinctPartitionChunks::I64(vec![pairs]))]],
        super::TrackedReservation::new("test indices", pool),
        super::GroupedMergeSpec {
            rider_kinds: Arc::new(vec![]),
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            effective_top_k: Some(top),
            partition_plan: PartitionPlan::with_bits(3),
            payload: super::PayloadStats::default(),
        },
        super::GroupedMergeResources {
            arena: Arc::new(ByteArena::new()),
            memory_pool: Arc::clone(pool),
            ingest_pool: Arc::new(IngestReservationPool::default()),
            cpu_budget: 1,
            cancel: None,
            diagnostics: Some(Arc::clone(&diag)),
        },
        Arc::new(dicts),
    )
    .expect("bounded dictionary top one");
    assert_eq!(
        diag.dict_grant_bytes.load(Ordering::Relaxed),
        available & !(crate::oracle::memory::REGION_MIN - 1)
    );
    assert!(diag.dict_top_k_leaves.load(Ordering::Relaxed) > 1);
    assert_eq!(
        (
            result.0.len(),
            result.0[0].key,
            result.0[0].distinct_counts.as_slice()
        ),
        (1, DictCodeRef::new(id, 7001), [2].as_slice())
    );
}

/// Verifies active mid-fold cancellation and `vortex_engine` heap SWWC
/// admission refusal before allocation.
fn assert_mid_fold_cancel_and_swwc_oom(hasher: &LocalByteHasher) {
    use crate::oracle::fused::distinct::{DedupContext, DistinctPair};
    use crate::oracle::fused::merge::Int64GroupKey;
    use crate::oracle::vortex_engine::agg_state::{AggKind, ScatterSpec};
    use crate::oracle::vortex_engine::ingest::WorkerKeyState;

    let mid_cancel = CancellationToken::new();
    let mid_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024));
    let mid_arena = ByteArena::new();
    let mid_pairs: Vec<_> = (0..65_536i64)
        .map(|i| DistinctPair::from_key_val(Int64GroupKey(Some(i % 128)), i, &mid_arena, hasher))
        .collect();
    let grant = Arc::new(
        super::acquire_distinct_merge_grant(&mid_pool, "cancel", 1, None).expect("live grant"),
    );
    let mid_ctx = DedupContext {
        arena: &mid_arena,
        hasher,
        memory_pool: &mid_pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: Some(&mid_cancel),
        partition_plan: PartitionPlan::with_bits(4),
        owner_share: grant.owner_share(),
        phase_grant: Some(&grant),
        workers_probe: None,
    };
    let mut emitted_before_cancel = 0usize;
    let mid_err = DistinctPartitionChunks::I64(vec![mid_pairs])
        .dedup_counts(&mid_ctx, |_k, _c| {
            emitted_before_cancel += 1;
            if emitted_before_cancel == 2 {
                assert!(grant.charged_bytes() > 0);
                mid_cancel.cancel();
            }
            Ok(())
        })
        .expect_err("active mid-fold cancellation");
    assert!(matches!(mid_err, DataFusionError::Execution(_)) && emitted_before_cancel >= 2);
    assert_eq!(grant.charged_bytes(), 0);
    drop(grant);
    assert_eq!(mid_pool.reserved(), 0);

    let directory = 128
        * (2 * size_of::<Vec<u8>>()
            + size_of::<crate::oracle::vortex_engine::partitions::PartitionScatter<u64>>());
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(directory + 128));
    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let mut state = WorkerKeyState::<u64>::new_with_plan(
        &aggs,
        &scatter_spec,
        Some(&tiny_pool),
        PartitionPlan::with_bits(7),
    )
    .expect("only directories fit")
    .with_l2_max_entries(0);
    let keys: Vec<u64> = (0..1_024u64).collect();
    assert_eq!(state.scatter_fixed_count_only_runs(&keys), 0);
    assert!(state.has_oom_err());
    drop(state);
    assert_eq!(tiny_pool.reserved(), 0);
}

/// Verifies bounded recursive dictionary folding, bounded dictionary Top-K
/// leaf draining, active mid-fold cancellation, and `vortex_engine` heap SWWC
/// admission refusal before allocation.
fn assert_bounded_dict_leaves_mid_cancel_and_swwc_oom(hasher: &LocalByteHasher) {
    use super::{
        DictCodeRef, DictDistinctPair, DictDistinctPartitionChunks, DictRegistry, IngestBudget,
    };
    use crate::oracle::memory::TrackedReservation;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let labels: Vec<_> = (0..8192).map(|v| format!("g{v}")).collect();
    let flat = make_test_flat_dict(&labels.iter().map(String::as_str).collect::<Vec<_>>());
    let mut dicts = DictRegistry::for_worker(0);
    let mut registry = TrackedReservation::new("dictionary", &pool);
    let id = dicts
        .register_flat(&flat, &mut IngestBudget::new(&mut registry, 0))
        .expect("dict");
    let mut pairs = Vec::new();
    for i in 0..8192 {
        let key = DictCodeRef::new(id, i);
        let mut hs = super::DictComparisonScratch::new();
        let hash = dicts.try_hash_ref(key, hasher, &mut hs).expect("hash");
        for v in 0..=i64::from(i == 7001) {
            pairs.push(DictDistinctPair::new(
                key,
                v,
                super::combine_pair_hash(hash, super::mix_u64(v.cast_unsigned())),
            ));
        }
    }
    for mode in [AggregateOutputMode::Single, AggregateOutputMode::Partial] {
        let grant = Arc::new(
            super::acquire_distinct_merge_grant(&pool, "dictionary splits", 1, Some(128 << 10))
                .expect("grant"),
        );
        let arena = ByteArena::new();
        let ctx = super::DictMergeContext {
            rider_kinds: &[],
            num_distincts: 1,
            mode,
            arena: &arena,
            dicts: &dicts,
            hasher,
            memory_pool: &pool,
            ingest_res: None,
            cancel: None,
            owner_share: grant.owner_share(),
            phase_grant: Some(&grant),
            diagnostics: None,
        };
        let source = pairs.clone();
        super::SOURCE_RUN.set(Some((source.as_ptr().addr(), 0)));
        super::SCRATCH_BUILDS.set(0);
        let (mut leaves, mut groups, mut distinct) = (0usize, 0usize, 0u64);
        let mut seen = vec![false; labels.len()];
        super::merge_dict_partition(
            vec![],
            vec![(0, DictDistinctPartitionChunks::I64(vec![source]))],
            &ctx,
            PartitionPlan::with_bits(3),
            &mut super::DictFoldScratch::from_sizes(
                [0, pairs.len(), 0, 0],
                ctx.owner_share.bytes() / 2,
            ),
            |batch| {
                leaves += 1;
                groups += batch.len();
                for group in batch {
                    let code = group.key.code as usize;
                    assert!(!std::mem::replace(&mut seen[code], true));
                    let count = if mode.is_partial() {
                        group.distinct_values[0].len() as u64
                    } else {
                        group.distinct_counts[0]
                    };
                    assert_eq!(count, 1 + u64::from(code == 7001));
                    distinct += count;
                }
                Ok(())
            },
        )
        .expect("recursive dictionary fold");
        assert!(leaves > 8 && super::SOURCE_RUN.take().expect("passes").1 > 1);
        assert_eq!(
            (
                groups,
                distinct,
                super::SCRATCH_BUILDS.get(),
                grant.charged_bytes()
            ),
            (8192, 8193, 1, 0)
        );
    }

    assert_bounded_dict_topk_drain(&pool, dicts, id, pairs);
    drop(registry);
    assert_eq!(pool.reserved(), 0);

    assert_mid_fold_cancel_and_swwc_oom(hasher);
}

/// Realistic-scale contract test for runtime-partitioned bounded DISTINCT
/// owner folding:
///
/// 1. Runtime `PartitionPlan` sizing for absent estimates, small/large/100M-row
///    and overflow inputs, narrow fit, wide grant and width floor.
/// 2. Disjoint, complete hash routing compatible with `table_hash` H1/H2
///    layout across multi-level 8-way `SubSplitFilter` refinement.
/// 3. Zero full physical pair re-scatter on subdivision, zero owner-table
///    growth after fitting init, and zero repeated hash computation for
///    carried hashes.
/// 4. Width-1 vs multi-owner exact parity across dictionary, mixed
///    dictionary/Arrow (Q28 shape), integer, string, NULL, forced-collision,
///    empty-input, and `Partial` / `Single` output modes (including fanout > 64
///    realistic-scale folding).
/// 5. Duplicates at capacity succeed without growth; genuinely oversized
///    records and route-bit exhaustion fail with `ResourcesExhausted` before
///    mutation.
/// 6. Live concurrent owners stay within admitted `MergePhaseGrant` bytes;
///    cancellation and error settle all reservations to zero.
/// 7. Ingest 100M rows, account for simultaneous heavy tables, reuse scratch,
///    refuse partial copies before allocation and drain bounded dictionary Top-K leaves.
///
/// # Panics
///
/// Panics when any result or measured work exceeds its contract.
#[tokio::test]
async fn runtime_partition_distinct_owner_fold_100m_rows() {
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    crate::oracle::vortex_engine::merge::assert_merge_grant_settlement();
    assert_small_topk_and_fallback_grant(&hasher);
    let plan_100m = assert_partition_plan_routing_and_zero_growth(&hasher);
    let fanout_plan = PartitionPlan::with_bits(7);
    assert_mixed_dict_arrow_and_empty_merge_parity(fanout_plan).await;
    assert_int64_null_large_fanout_parity(fanout_plan).await;
    assert_capacity_oversized_and_route_exhaustion(plan_100m, &hasher);
    assert_concurrent_grant_cancel_and_oom(plan_100m).await;
    assert_record_widths_and_100m_width1_ingest().await;
    assert_owner_runs_2048_and_phase_grant_reuse(&hasher);
    assert_bounded_dict_leaves_mid_cancel_and_swwc_oom(&hasher);
}

/// Every successive scatter slab allocates an exact `1..=8` block multiple
/// bounded by the pool budget, starting at one block on an empty partition.
#[test]
fn successive_scatter_blocks_follow_pool_budget() {
    let plan = PartitionPlan::with_bits(3);
    let mut stream = super::GlobalDictStream::new(plan);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut reservation = super::TrackedReservation::new("scatter", &pool);
    let mut budget = super::IngestBudget::new(&mut reservation, 0);
    stream.prepare_stage(&mut budget).expect("directories");
    let block = vec![super::GlobalDictEntry::ZERO; 32_704 / 16];
    for i in 0..9 {
        stream
            .try_push_burst(0, &block, &mut budget)
            .expect("block");
        let cap = stream.active_parts[0].capacity();
        if i == 0 {
            assert_eq!(cap, block.len(), "initial slab starts at 1 block");
        } else {
            assert_eq!(cap % block.len(), 0);
            assert!((block.len()..=block.len() * 8).contains(&cap));
        }
    }
    assert!(
        !stream.completed_parts[0].is_empty(),
        "sustained bursts must archive completed slabs"
    );
    assert_eq!(stream.completed_parts[0][0].capacity(), block.len());
    let total_entries: usize = stream.completed_parts[0].iter().map(Vec::len).sum::<usize>()
        + stream.active_parts[0].len();
    assert_eq!(total_entries, 9 * block.len());
    assert!(stream.allocated_bytes() <= budget.reservation.reserved());
}

/// Two overflow levels must revisit the same cached entries on every child pass.
#[test]
fn global_dictionary_overflow_revisits_original_run() {
    use crate::oracle::fused::merge::owner_runs::DictOwnerRuns;
    let labels: Vec<_> = (0..64).map(|i| format!("value-{i}")).collect();
    let flat = make_test_flat_dict(&labels.iter().map(String::as_str).collect::<Vec<_>>());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut reservation = super::TrackedReservation::new("dictionary", &pool);
    let mut dicts = super::DictRegistry::for_worker(0);
    let id = dicts
        .register_flat(&flat, &mut super::IngestBudget::new(&mut reservation, 0))
        .expect("register");
    let plan = PartitionPlan::with_bits(11);
    let hashes: Vec<_> = (0..64u32)
        .map(|code| (u64::from(code) << plan.radix_shift(), code))
        .collect();
    let run = Arc::new(DictOwnerRuns::from_forced_hashes_for_test(&flat, &hashes));
    let share = test_owner_share(&pool, 1);
    let bytes = super::GlobalDictDedupScratch::estimate_capacity_bytes(4);
    let ctx = super::DedupContext {
        arena: &ByteArena::new(),
        hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: plan,
        owner_share: share.remaining(share.bytes() - bytes),
        phase_grant: None,
        workers_probe: None,
    };
    super::SOURCE_RUN.set(Some((run.partition(0).as_ptr().addr(), 0)));
    let count = super::dedup_global_dict_with_owner_runs(
        0,
        &[(id, run)],
        vec![],
        &dicts,
        &ctx,
        &mut super::PairScratch::new(usize::MAX, ctx.owner_share.bytes()),
        None,
    )
    .expect("recursive fold");
    assert_eq!(count, 64);
    assert_eq!(
        super::SOURCE_RUN.take().expect("source visits").1,
        1 + 8 + 64
    );
}

/// A skewed dictionary chain spans multiple slabs but needs one pair table.
#[test]
fn dictionary_worker_reuses_scratch_across_slabs() {
    use super::{
        DictCodeRef, DictDistinctPair, DictDistinctPartitionChunks, DictDistinctWorkerStream,
        DictRegistry, GroupedMergeDiagnostics, IngestReservationPool,
    };
    let plan = PartitionPlan::with_bits(3);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut reservation = super::TrackedReservation::new("dictionary scatter", &pool);
    let mut budget = super::IngestBudget::new(&mut reservation, 0);
    let mut stream = DictDistinctWorkerStream::<i64>::new(plan);
    stream.prepare_stage(&mut budget).expect("directories");
    let records = 32_704 / size_of::<DictDistinctPair<i64>>();
    for i in 0..(records * 12) {
        let v = i64::try_from(i % 4096).expect("small value");
        let pair = DictDistinctPair::new(DictCodeRef::NULL, v, super::mix_u64(v.cast_unsigned()));
        stream
            .try_push_burst(0, &[pair], &mut budget)
            .expect("scatter");
        let slab = &stream.active_parts[0];
        assert!(slab.capacity() >= slab.len() && slab.capacity().is_multiple_of(records));
    }
    let mut runs = stream.finish();
    assert!(runs[0].len() < 12);
    let diag = Arc::new(GroupedMergeDiagnostics::default());
    let result = super::run_dict_grouped_merge(
        vec![vec![]],
        vec![vec![Some(DictDistinctPartitionChunks::I64(
            std::mem::take(&mut runs[0]),
        ))]],
        super::TrackedReservation::new("test indices", &pool),
        super::GroupedMergeSpec {
            rider_kinds: Arc::new(vec![]),
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            effective_top_k: None,
            partition_plan: plan,
            payload: super::PayloadStats::default(),
        },
        super::GroupedMergeResources {
            arena: Arc::new(ByteArena::new()),
            memory_pool: Arc::clone(&pool),
            ingest_pool: Arc::new(IngestReservationPool::default()),
            cpu_budget: 4,
            cancel: None,
            diagnostics: Some(Arc::clone(&diag)),
        },
        Arc::new(DictRegistry::for_worker(0)),
    )
    .expect("merge");
    assert_eq!(
        (
            diag.partitions.load(Ordering::Relaxed),
            diag.owners.load(Ordering::Relaxed),
            diag.scratch_builds.load(Ordering::Relaxed),
        ),
        (1, 1, 1)
    );
    assert_eq!(
        (result.0.len(), result.0[0].distinct_counts.as_slice()),
        (1, [4096].as_slice())
    );
    drop((result, reservation));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies exact `compact_directory` reservation accounting under `bytes - 1`
/// and `bytes` pool limits when widening retained dictionary workers.
fn assert_compact_directory_boundary_budget(
    workers: &[FusedDistinctAggregator],
    encoded_count: u32,
) {
    let slots = encoded_count as usize;
    let bytes = slots * size_of::<Vec<super::TypedDictDistinctStream>>();
    for limit in [bytes - 1, bytes] {
        let budget: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let mut charge = super::TrackedReservation::new("compact directory", &budget);
        let result = FusedDistinctAggregator::compact_directory(workers, &mut charge);
        if limit == bytes {
            let directory = result.expect("exact directory");
            assert_eq!((directory.capacity(), budget.reserved()), (slots, bytes));
        } else {
            assert!(matches!(
                result,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
        }
        drop(charge);
        assert_eq!(budget.reserved(), 0);
    }
}

/// Runs dictionary-only retained merge and verifies emission-pressure OOM
/// refusal one byte below estimate, followed by exact emission.
fn merge_and_emit_retained_dict_with_pressure(
    spec: &FusedDistinctSpec,
    workers: Vec<FusedDistinctAggregator>,
    pool: &Arc<dyn MemoryPool>,
    limit: usize,
    width: usize,
) -> (RecordBatch, crate::oracle::fused::merge::TrackedReservation) {
    let mode = AggregateOutputMode::Single;
    let retained = super::merge_workers_to_retained(
        super::MergeParallelConfig::for_test(spec.clone(), mode, Arc::clone(pool), width),
        workers,
    )
    .expect("dictionary groups");
    let super::RetainedMergeGroups::Dict(groups) = &retained.groups else {
        panic!("expected dictionary output");
    };
    let super::RetainedMergeOutput {
        _group_reservations: reservations,
        _arena_reservation: ingest_slots,
        ..
    } = &retained;
    let slots = reservations.capacity();
    assert!(slots > 0);
    let live = retained.arena.allocated_bytes()
        + retained.dicts.allocated_bytes()
        + super::dict_merged_groups_bytes(groups)
        + (slots + ingest_slots.capacity()) * size_of::<super::TrackedReservation>();
    assert_eq!(pool.reserved(), live);
    let bytes = super::estimate_dict_merged_batch_bytes(spec, mode, &retained.dicts, groups, None)
        .expect("output estimate");
    let mut pressure = super::TrackedReservation::new("emission pressure", pool);
    pressure
        .sync_exact(limit - live - bytes + 1)
        .expect("one byte short");
    let emit =
        || super::emit_dict_merged_batch(spec, mode, &retained.dicts, groups, pool, None, None);
    assert!(matches!(
        emit(),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    drop(pressure);
    assert_eq!(pool.reserved(), live);
    let (batch, output_charge) = emit().expect("emit");
    assert_eq!(pool.reserved(), live + batch.get_array_memory_size());
    drop(retained);
    (batch, output_charge)
}

/// Builds one dictionary-encoded worker and optionally widens it to arena
/// layout while verifying retained-pair reservation parity.
fn build_encoded_string_layout_worker(
    spec: &FusedDistinctSpec,
    pool: &Arc<dyn MemoryPool>,
    dict: &crate::storage::file_cache::RetainedFlatDict,
    id: u32,
    widen: bool,
) -> FusedDistinctAggregator {
    let mut encoded = FusedDistinctAggregator::for_estimate(
        spec.clone(),
        Arc::clone(pool),
        None,
        id,
        1_000_000,
        1,
        0,
    );
    encoded
        .ingest_tile(
            3,
            &[
                Some(TileColumn::DictFlatU32 {
                    dict,
                    codes: PrimitiveTile {
                        values: &[0, 0, 1],
                        validity: TileValidity::AllValid,
                    },
                }),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &[1, 2, 4],
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("dictionary");
    assert_eq!(
        (
            encoded.physical_plan().num_partitions(),
            encoded.arena_len_bytes(),
            encoded.total_scattered_pairs()
        ),
        (64, 0, 3)
    );
    if widen {
        encoded
            .ensure_arena_grouped()
            .expect("widen retained pairs");
        let live = encoded.allocated_bytes();
        let streams = std::mem::take(&mut encoded.compact);
        let backing = streams.capacity() * size_of::<super::TypedDictDistinctStream>()
            + streams
                .iter()
                .map(super::TypedDictDistinctStream::allocated_bytes)
                .sum::<usize>();
        assert_eq!(
            (live, encoded.ingest_reservation.reserved()),
            (encoded.allocated_bytes() + backing, live)
        );
        encoded.compact = streams;
        assert_eq!(
            (
                encoded.physical_plan().num_partitions(),
                encoded.arena_len_bytes(),
                encoded.total_scattered_pairs()
            ),
            (64, 0, 0)
        );
    }
    encoded
}

/// Mixed string workers must merge at the arena width with one initial scatter.
#[tokio::test]
async fn runtime_partition_distinct_owner_fold_string_layouts() {
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let limit = 16 << 20;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let dict = make_test_flat_dict(&["alpha", "beta"]);
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("g", DataType::Utf8, true),
            Field::new("v", DataType::Int64, true),
        ])),
        vec![
            Arc::new(StringArray::from(vec!["alpha", "alpha", "beta"])),
            Arc::new(Int64Array::from(vec![2, 3, 4])),
        ],
    )
    .expect("string tile");
    for (encoded_count, ordinary, widen, width) in [
        (1_u32, false, false, 1),
        (1, false, false, 2),
        (0, true, false, 2),
        (1, true, false, 2),
        (1, true, true, 2),
        (5, true, true, 2),
    ] {
        let before = super::BLOCK_WRITES.load(Ordering::Relaxed);
        let mut workers: Vec<_> = (0..encoded_count)
            .map(|id| build_encoded_string_layout_worker(&spec, &pool, &dict, id, widen))
            .collect();
        if ordinary {
            let mut decoded = FusedDistinctAggregator::for_estimate(
                spec.clone(),
                Arc::clone(&pool),
                None,
                encoded_count,
                1_000_000,
                1,
                0,
            );
            decoded.ingest_batch(&batch).expect("ordinary");
            assert_eq!(
                (
                    decoded.physical_plan().num_partitions(),
                    decoded.total_scattered_pairs()
                ),
                (128, 3)
            );
            workers.push(decoded);
        }
        if widen {
            assert_compact_directory_boundary_budget(&workers, encoded_count);
        }
        let (output, charge) = if ordinary {
            merge_workers_parallel(
                spec.clone(),
                workers,
                AggregateOutputMode::Single,
                Arc::clone(&pool),
                width,
                None,
                None,
            )
            .await
            .expect("group merge")
        } else {
            merge_and_emit_retained_dict_with_pressure(&spec, workers, &pool, limit, width)
        };
        assert_eq!(
            super::BLOCK_WRITES.load(Ordering::Relaxed) - before,
            3 * (encoded_count as usize + usize::from(ordinary))
        );
        assert_eq!(output.num_rows(), 2);
        let keys = output
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let counts = output
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("counts");
        let groups: HashMap<_, _> = (0..2).map(|i| (keys.value(i), counts.value(i))).collect();
        assert_eq!(
            groups["alpha"],
            if encoded_count > 0 && ordinary { 3 } else { 2 }
        );
        assert_eq!(groups["beta"], 1);
        drop((output, charge));
        assert_eq!(pool.reserved(), 0);
    }
}
