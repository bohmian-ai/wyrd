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
    use std::collections::HashSet;

    use crate::oracle::fused::distinct::{
        BoundedPairInsert, DedupContext, DistinctDedupScratch, DistinctOwnerFilter, DistinctPair,
        OwnerFoldConfig, fold_owner_region_subsplit, reset_distinct_fold_telemetry,
        snapshot_distinct_fold_telemetry,
    };
    use crate::oracle::fused::merge::{ArenaStr, Int64GroupKey};
    use crate::oracle::fused::test_support::PeakTrackingPool;
    use crate::oracle::hash_partition::{SubSplitFilter, T1_DEFAULT_BYTES, TABLE_HASH_ROTATE_LEFT};
    use crate::oracle::memory::{MergePhaseGrant, TrackedReservation};

    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    crate::oracle::vortex_engine::merge::assert_merge_grant_settlement();
    {
        use super::{
            DictCodeRef, DictDistinctPair, DictDistinctPartitionChunks, DictRegistry,
            IngestReservationPool,
        };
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
                .map(|v| DistinctPair::from_key_val(Int64GroupKey(Some(7)), v, &arena, &hasher));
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
            assert_eq!(typed.0.len(), 1);
            assert_eq!(typed.0[0].distinct_counts, [2]);
            drop(typed);
            assert_eq!(pool.reserved(), 0);
            let codes = [1_i64, 2, 2].map(|v| {
                DictDistinctPair::new(DictCodeRef::NULL, v, super::mix_u64(v.cast_unsigned()))
            });
            let dict = super::run_dict_grouped_merge(
                vec![vec![]],
                vec![vec![Some(DictDistinctPartitionChunks::I64(vec![
                    codes.to_vec(),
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
                    arena,
                    memory_pool: Arc::clone(&pool),
                    ingest_pool: Arc::new(IngestReservationPool::default()),
                    cpu_budget: 1,
                    cancel: None,
                    diagnostics: None,
                },
                Arc::new(DictRegistry::for_worker(0)),
            )
            .expect("small dictionary Top-K");
            assert_eq!(dict.0.len(), 1);
            assert_eq!(dict.0[0].distinct_counts, [2]);
            drop(dict);
            assert_eq!(pool.reserved(), 0);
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
        assert_eq!(fallback.share.owner_count(), 1);
        assert_eq!(fallback.share.bytes(), 128 << 10);
        drop(fallback);
        assert_eq!(pool.reserved(), 0);
    }

    // =========================================================================
    // 1. Runtime PartitionPlan sizing (absent, small, 100M-row, overflow, width>=8)
    // =========================================================================
    let plan_absent = PartitionPlan::for_estimate(0, 32, 4, 64 * 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!(plan_absent.num_partitions, 16);
    assert_eq!(plan_absent.opened_bits, 4);

    let plan_small = PartitionPlan::for_estimate(1_000, 32, 1, 64 * 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!(plan_small.num_partitions, 8);
    assert_eq!(plan_small.opened_bits, 3);

    let plan_width8 = PartitionPlan::for_estimate(1_000, 32, 8, 64 * 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!(plan_width8.num_partitions, 64);

    // At width 7, fitting a merge table in 16 MiB requires 512 partitions.
    let narrow = PartitionPlan::for_estimate(100_000_000, 32, 7, 16 << 20, T1_DEFAULT_BYTES);
    assert_eq!(narrow.num_partitions, 512);

    // After the phase-1 table, 15.5 MiB fits 256 full blocks but not 512.
    let plan_100m = PartitionPlan::for_estimate(100_000_000, 32, 16, 16 << 20, T1_DEFAULT_BYTES);
    assert_eq!(plan_100m.num_partitions, 256);
    assert!(plan_100m.num_partitions.is_power_of_two());
    assert!(plan_100m.block_records(32) > 0);

    let plan_overflow =
        PartitionPlan::for_estimate(u64::MAX, u64::MAX, 16, 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!(plan_overflow.planned_bits, 11);
    assert_eq!(plan_overflow.num_partitions, 64);
    assert_eq!(plan_overflow.opened_bits, 6);

    // =========================================================================
    // 2. Disjoint, complete hash routing compatible with table_hash H1/H2
    // =========================================================================
    let root_filter = SubSplitFilter::root(plan_100m.radix_shift());
    let mut part_counts = vec![0usize; plan_100m.num_partitions];
    let mut p0_hashes = Vec::new();
    for i in 0..10_000u64 {
        let h = i
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(17)
            .wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let p = plan_100m.partition_for_hash(h);
        assert!(p < plan_100m.num_partitions);
        part_counts[p] += 1;
        if p == 0 {
            p0_hashes.push(h);
        }
        let mut lvl1_hits = 0usize;
        for c1 in 0..8u64 {
            let f1 = root_filter.refine_child(c1);
            if f1.matches(h) {
                lvl1_hits += 1;
                let mut lvl2_hits = 0usize;
                for c2 in 0..8u64 {
                    let f2 = f1.refine_child(c2);
                    if f2.matches(h) {
                        lvl2_hits += 1;
                    }
                }
                assert_eq!(
                    lvl2_hits, 1,
                    "depth-2 8-way routing must be disjoint+complete"
                );
            }
        }
        assert_eq!(
            lvl1_hits, 1,
            "depth-1 8-way routing must be disjoint+complete"
        );
    }
    assert_eq!(part_counts.iter().sum::<usize>(), 10_000);
    // Verify table_hash H2 tag diversity for hashes sharing partition 0 + child 0.
    let f1_0 = root_filter.refine_child(0);
    let mut h2_tags: HashSet<u8> = HashSet::new();
    for i in 0..512u64 {
        // Construct hashes with identical low routing bits (partition 0, child 0)
        // and varying upper bits.
        let h = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) << (plan_100m.radix_shift() + 3);
        assert_eq!(plan_100m.partition_for_hash(h), 0);
        assert!(f1_0.matches(h));
        h2_tags.insert((h.rotate_left(TABLE_HASH_ROTATE_LEFT) >> 57) as u8);
    }
    assert!(
        h2_tags.len() >= 64,
        "table_hash H2 tags must stay decorrelated from routing bits (got {} unique tags)",
        h2_tags.len()
    );

    // =========================================================================
    // 3. Zero full pair re-scatter, zero owner-table growth after fitting init,
    //    zero repeated hash computation for carried hashes under tight pool
    // =========================================================================
    {
        reset_distinct_fold_telemetry();
        let arena = ByteArena::new();
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024));
        let fanout_plan = PartitionPlan::with_bits(7); // 128 partitions > 64
        let mut chunks: Vec<Vec<DistinctPair<Int64GroupKey, i64>>> = Vec::with_capacity(4);
        let mut expected: HashMap<i64, HashSet<i64>> = HashMap::new();
        for w in 0..4i64 {
            let mut chunk = Vec::with_capacity(16_384);
            for i in 0..16_384i64 {
                let g = (i + w) % 64;
                let v = (i * 17 + w * 3) % 4_096;
                chunk.push(DistinctPair::from_key_val(
                    Int64GroupKey(Some(g)),
                    v,
                    &arena,
                    &hasher,
                ));
                expected.entry(g).or_default().insert(v);
            }
            chunks.push(chunk);
        }
        let ctx = DedupContext {
            arena: &arena,
            hasher: &hasher,
            memory_pool: &tight_pool,
            ingest_res: None,
            max_dedup_threads: 4,
            cancel: None,
            partition_plan: fanout_plan,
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
            .expect("tight-pool multi-chunk owner fold must succeed");
        let snap = snapshot_distinct_fold_telemetry();

        assert_eq!(
            snap.owner_table_growth_events, 0,
            "pre-sized owner dedup table must never grow after fitting init"
        );
        assert_eq!(
            snap.first_scatter_input_records, 0,
            "fold re-entered ingest scatter"
        );
        assert_eq!(got.len(), expected.len());
        for (g, vals) in &expected {
            assert_eq!(got[g], u64::try_from(vals.len()).expect("fits"));
        }
        assert_eq!(tight_pool.reserved(), 0);
    }

    // =========================================================================
    // 4. Width-1 vs multi-owner exact parity across dictionary, mixed dict/Arrow
    //    (Q28 shape), integer, string, NULL, collision, empty-input, Partial/Single
    // =========================================================================
    {
        let fanout_plan = PartitionPlan::with_bits(7); // 128 partitions > 64

        // 4a. Mixed Dictionary + Arrow Utf8 (Q28 shape) with NULLs & empty strings
        //     across Single and Partial modes, width 1 vs width 4.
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
            let run_mixed = |width: usize| {
                let spec_c = spec.clone();
                let b0 = dict_batch.clone();
                let b1 = plain_batch.clone();
                async move {
                    let pool: Arc<dyn MemoryPool> =
                        Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
                    let mut w0 = FusedDistinctAggregator::new_for_worker_with_plan(
                        spec_c.clone(),
                        Arc::clone(&pool),
                        None,
                        0,
                        fanout_plan,
                    );
                    let mut w1 = FusedDistinctAggregator::new_for_worker_with_plan(
                        spec_c.clone(),
                        Arc::clone(&pool),
                        None,
                        1,
                        fanout_plan,
                    );
                    w0.ingest_batch(&b0).expect("ingest dict");
                    w1.ingest_batch(&b1).expect("ingest plain");
                    let (out, res) = merge_workers_parallel(
                        spec_c,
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
                    out
                }
            };
            let out_w1 = run_mixed(1).await;
            let out_w4 = run_mixed(4).await;
            assert_eq!(out_w1.num_rows(), 3);
            assert_eq!(out_w4.num_rows(), 3);
            if mode == AggregateOutputMode::Single {
                let to_map = |b: &RecordBatch| {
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
                    let mut m = HashMap::new();
                    for r in 0..b.num_rows() {
                        let key = (!g.is_null(r)).then(|| g.value(r).to_owned());
                        m.insert(key, c.value(r));
                    }
                    m
                };
                let m1 = to_map(&out_w1);
                let m4 = to_map(&out_w4);
                assert_eq!(m1, m4, "width-1 vs width-4 mixed dict/Arrow parity");
                assert_eq!(m1[&Some("g1".to_owned())], 3); // alpha, "", gamma
                assert_eq!(m1[&Some("g2".to_owned())], 2); // delta, ""
                assert_eq!(m1[&None], 2); // alpha, beta
            }
        }

        // 4b. Integer (Int64) + NULLs + large fanout (> 64) width-1 vs width-4 parity
        {
            let int_schema = Arc::new(Schema::new(vec![
                Field::new("grp", DataType::Int64, true),
                Field::new("val", DataType::Int64, true),
            ]));
            let n_rows = 32_768usize;
            let mut grps = Vec::with_capacity(n_rows);
            let mut vals = Vec::with_capacity(n_rows);
            let mut expected: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
            for i in 0..n_rows {
                let g = if i % 97 == 0 {
                    None
                } else {
                    Some(i64::try_from(i % 256).expect("fits"))
                };
                let v = if i % 101 == 0 {
                    None
                } else {
                    Some(i64::try_from((i * 31) % 512).expect("fits"))
                };
                grps.push(g);
                vals.push(v);
                if let Some(vv) = v {
                    expected.entry(g).or_default().insert(vv);
                } else {
                    expected.entry(g).or_default();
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
            let run_int = |width: usize| {
                let spec_c = spec.clone();
                let b = int_batch.clone();
                async move {
                    let pool: Arc<dyn MemoryPool> =
                        Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
                    let mut workers = Vec::with_capacity(4);
                    let chunk = b.num_rows() / 4;
                    for w in 0..4usize {
                        let mut agg = FusedDistinctAggregator::new_for_worker_with_plan(
                            spec_c.clone(),
                            Arc::clone(&pool),
                            None,
                            u32::try_from(w).expect("fits"),
                            fanout_plan,
                        );
                        agg.ingest_batch(&b.slice(w * chunk, chunk))
                            .expect("ingest int");
                        workers.push(agg);
                    }
                    let (out, res) = merge_workers_parallel(
                        spec_c,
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
                    let mut map = HashMap::new();
                    for r in 0..out.num_rows() {
                        let k = (!g_col.is_null(r)).then(|| g_col.value(r));
                        map.insert(k, c_col.value(r));
                    }
                    map
                }
            };
            let w1 = run_int(1).await;
            let w4 = run_int(4).await;
            assert_eq!(w1, w4, "width-1 vs width-4 Int64+NULL parity");
            assert_eq!(w1.len(), expected.len());
            for (k, s) in &expected {
                assert_eq!(w1[k], i64::try_from(s.len()).expect("fits"));
            }
        }

        // 4c. Empty-input execution through canonical merge (grouped & global, width 1 & 4)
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

    // =========================================================================
    // 5. Duplicates at capacity succeed without growth; genuinely oversized
    //    records & route-bit exhaustion fail with ResourcesExhausted before mutation
    // =========================================================================
    {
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

        // Fill to exact capacity `cap`.
        for i in 0..cap {
            let p = DistinctPair::from_key_val(
                Int64GroupKey(Some(0)),
                i64::try_from(i).expect("fits"),
                &arena,
                &hasher,
            );
            let outcome = dedup
                .try_insert_pair_bounded(p, cap, &arena, &mut tracked, 0)
                .expect("insert within cap");
            assert_eq!(outcome, BoundedPairInsert::Inserted);
        }
        // Duplicates at capacity MUST succeed without growth.
        for i in 0..cap {
            let p = DistinctPair::from_key_val(
                Int64GroupKey(Some(0)),
                i64::try_from(i).expect("fits"),
                &arena,
                &hasher,
            );
            let outcome = dedup
                .try_insert_pair_bounded(p, cap, &arena, &mut tracked, 0)
                .expect("duplicate at capacity must succeed");
            assert_eq!(outcome, BoundedPairInsert::Duplicate);
        }
        // New distinct pair past capacity MUST report Overflow without growth.
        let overflow_pair = DistinctPair::from_key_val(
            Int64GroupKey(Some(0)),
            i64::try_from(cap + 1).expect("fits"),
            &arena,
            &hasher,
        );
        let overflow = dedup
            .try_insert_pair_bounded(overflow_pair, cap, &arena, &mut tracked, 0)
            .expect("overflow probe");
        assert_eq!(overflow, BoundedPairInsert::Overflow);
        assert_eq!(dedup.seen.len(), cap);
        assert_eq!(dedup.allocated_bytes(), init_alloc);
        assert_eq!(
            snapshot_distinct_fold_telemetry().owner_table_growth_events,
            0
        );
        drop(dedup);
        drop(tracked);

        // 5b. Genuinely oversized Partial record fails BEFORE mutating output.
        let mut big_arena = ByteArena::new();
        let oversized_bytes = vec![b'X'; 128 * 1024];
        let big_ref = big_arena
            .push_bytes(&oversized_bytes, &hasher)
            .expect("intern big");
        let big_pair =
            DistinctPair::from_key_val(Int64GroupKey(Some(1)), big_ref, &big_arena, &hasher);
        let big_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let mut big_tracked = TrackedReservation::new("contract_100m::oversized", &big_pool);
        let mut big_dedup = DistinctDedupScratch::<Int64GroupKey, ArenaStr>::with_capacity(64);
        big_tracked
            .sync_exact(big_dedup.allocated_bytes())
            .expect("reserve big_dedup");
        let mut big_acc = 0usize;
        let mut mutated = 0usize;
        let big_cfg = OwnerFoldConfig {
            arena: &big_arena,
            hasher: &hasher,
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
        .expect_err("oversized Partial byte value must return ResourcesExhausted");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(mutated, 0, "oversized record must fail before mutation");
        drop(big_dedup);
        drop(big_tracked);
        assert_eq!(big_pool.reserved(), 0);

        // 5c. Route-bit exhaustion on forced identical 64-bit hashes fails BEFORE mutation.
        let colliding_hash: u64 = 0x5555_AAAA_5555_AAAA;
        let col_pairs: Vec<DistinctPair<Int64GroupKey, i64>> = (0..128i64)
            .map(|v| DistinctPair::new(Int64GroupKey(Some(1)), v, colliding_hash))
            .collect();
        let col_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let mut col_tracked = TrackedReservation::new("contract_100m::collide", &col_pool);
        let mut col_dedup = DistinctDedupScratch::<Int64GroupKey, i64>::with_capacity(32);
        col_tracked
            .sync_exact(col_dedup.allocated_bytes())
            .expect("reserve col_dedup");
        let mut col_acc = 0usize;
        let mut col_mutated = 0usize;
        let col_cfg = OwnerFoldConfig {
            arena: &arena,
            hasher: &hasher,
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
        .expect_err("route-bit exhaustion must return ResourcesExhausted");
        assert!(matches!(col_err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(
            col_mutated, 0,
            "route-bit exhaustion must fail before mutation"
        );
        drop(col_dedup);
        drop(col_tracked);
        assert_eq!(col_pool.reserved(), 0);
    }

    // =========================================================================
    // 6. Live concurrent owners stay within admitted MergePhaseGrant bytes;
    //    cancellation and error settle all reservations to zero
    // =========================================================================
    {
        let grant_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024));
        let grant = MergePhaseGrant::acquire(
            &grant_pool,
            "contract_100m::concurrent_grant",
            4,
            0,
            Some(256 * 1024),
        )
        .expect("acquire 4-owner grant");
        let admitted = grant.admitted_bytes();
        let share_bytes = grant.owner_share().bytes();
        assert_eq!(admitted, share_bytes * 4);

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
            // Resume every owner before asserting so a failure cannot strand a thread.
            barrier.wait();
            assert_eq!(charged, grant.admitted_bytes());
            assert!(matches!(extra, Err(DataFusionError::ResourcesExhausted(_))));
        });
        assert_eq!(grant.charged_bytes(), 0);
        drop(grant);
        assert_eq!(grant_pool.reserved(), 0);

        // Cancellation settles all reservations to 0.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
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
        .expect("cancelled merge must fail");
        assert!(matches!(cancel_err, DataFusionError::Execution(_)));
        assert_eq!(cancel_pool.reserved(), 0);

        // Tight-pool error settles all reservations to 0.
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
        .expect("512-byte merge pool must refuse with ResourcesExhausted");
        assert!(matches!(oom_err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(oom_pool.reserved(), 0);
    }

    // =========================================================================
    // 7. Production merge entry-point proofs:
    //    - Concrete record widths on FusedDistinctSpec
    //    - Width-one grouped execution on 100M rows with a hot group
    //    - 2,048-partition DictOwnerRuns max fanout with exact 1x source visits
    //    - Live MergePhaseGrant shared by concurrent TrackedReservation::within_grant
    //      and real production merge_workers_parallel
    //    - Active mid-fold cancellation settling all reservations to 0
    //    - vortex_engine heap SWWC scratch OOM refusal before allocation
    // =========================================================================
    {
        // 7a. Concrete planned_record_width_bytes matches physical layouts.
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
                    .expect("full domain");
            }
            if fallback {
                let values: arrow::array::ArrayRef =
                    Arc::new(arrow::array::StringArray::from(vec!["b", "c"]));
                worker
                    .ingest_batch(&RecordBatch::try_from_iter([("v", values)]).expect("plain"))
                    .expect("fallback");
            }
            assert_eq!(
                worker.physical_plan().num_partitions(),
                if full { 32 } else { 64 }
            );
            let result = worker.finish_final().expect("physical merge");
            assert_eq!(result.num_rows(), 1);
            assert_eq!(
                result
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("count")
                    .value(0),
                expected
            );
        }
        assert_eq!(pool.reserved(), 0);
        let dict_grouped_spec = FusedDistinctSpec {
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
        assert_eq!(
            dict_grouped_spec.planned_record_width_bytes(),
            24,
            "dict-grouped fixed distinct pairs are 24 bytes"
        );
        let typed_grouped_spec = FusedDistinctSpec {
            group_cols: vec![(0, DataType::Int64)],
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![],
            output_mode: AggregateOutputMode::Single,
        };
        assert_eq!(
            typed_grouped_spec.planned_record_width_bytes(),
            u64::try_from(size_of::<DistinctPair<Int64GroupKey, i64>>()).expect("fits")
        );

        for (ty, width) in [
            (
                DataType::Utf8,
                dict_grouped_spec.planned_record_width_bytes(),
            ),
            (
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Int64)),
                typed_grouped_spec.planned_record_width_bytes(),
            ),
        ] {
            let spec = FusedDistinctSpec {
                group_cols: vec![(0, ty)],
                ..typed_grouped_spec.clone()
            };
            assert_eq!(spec.planned_record_width_bytes(), width);
        }

        // 7b. Ingest 100M rows and verify both distinct counts and every rider contribution.
        reset_distinct_fold_telemetry();
        let w1_pool_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let w1_tracker = Arc::new(PeakTrackingPool::new(w1_pool_inner));
        let w1_pool: Arc<dyn MemoryPool> = w1_tracker.clone();
        let w1_plan = PartitionPlan::with_bits(3); // 8 partitions -> ~40K pairs/partition > 32,768
        let w1_spec = FusedDistinctSpec {
            group_cols: vec![(0, DataType::Int64)],
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![RiderColSpec {
                col_idx: Some(1),
                kind: RiderKind::Sum {
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                },
            }],
            output_mode: AggregateOutputMode::Single,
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
            w1_plan,
        );
        w1_agg.ingest_batch(&w1_batch).expect("ingest w1 batch");
        // Exercise 100M actual input rows without retaining a 100M-row fixture.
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
            1, // width-1!
            None,
            None,
        )
        .await
        .expect("width-1 grouped merge > 32,768 pairs must succeed");
        let (folds, splits, visits) = super::owner_region_distinct_metrics();
        assert!(folds > 0);
        assert_eq!(splits, 0);
        assert_eq!(
            visits, source_pairs,
            "visit every retained pair exactly once"
        );

        let mut got_w1: HashMap<i64, (i64, i64)> = HashMap::new();
        {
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
            for i in 0..w1_rb.num_rows() {
                got_w1.insert(gs.value(i), (dc.value(i), sm.value(i)));
            }
        }
        assert_eq!(got_w1.len(), expected_w1.len());
        for (g, (set, sum)) in &expected_w1 {
            assert_eq!(
                got_w1[g],
                (i64::try_from(set.len()).expect("fits"), *sum),
                "group {g} mismatch on width-1 > 32K pair fold"
            );
        }
        drop(w1_res);
        assert_eq!(w1_pool.reserved(), 0);

        // 7c. 2,048-partition max fanout on DictOwnerRuns asserts exact 1x source
        //     visits (NOT 64x) and exact count_owner_run_entries_for_partition.
        {
            use crate::oracle::fused::distinct::{
                count_owner_run_entries_for_partition, owner_run_raw_visits,
                reset_owner_run_raw_visits, visit_owner_run_entries_for_partition,
            };
            use crate::oracle::fused::merge::owner_runs::DictOwnerRuns;
            use crate::storage::file_cache::{
                FlatDict, RetainedFlatDict, UncachedFlatDictReservation,
            };

            let num_dict_entries = 4_096usize;
            let mut offsets = Vec::with_capacity(num_dict_entries + 1);
            let mut bytes = Vec::new();
            offsets.push(0u32);
            let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(num_dict_entries);
            for idx in 0..num_dict_entries {
                let s = format!("url_{idx:05}");
                bytes.extend_from_slice(s.as_bytes());
                offsets.push(u32::try_from(bytes.len()).expect("fits in u32"));
                let h = hasher.hash_bytes(s.as_bytes());
                pairs.push((h, u32::try_from(idx).expect("fits")));
            }
            let flat = FlatDict {
                offsets: offsets.into(),
                bytes,
                is_sorted: false,
                empty_code: None,
                is_binary: false,
            };
            let retained_flat = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
                flat,
                reservation: None,
            }));
            let run = Arc::new(DictOwnerRuns::from_forced_hashes_for_test(
                &retained_flat,
                &pairs,
            ));
            let owner_runs = vec![(0u32, run)];
            let plan_2048 = PartitionPlan::with_bits(11);
            assert_eq!(plan_2048.num_partitions(), 2_048);

            reset_owner_run_raw_visits();
            let mut counted_total = 0usize;
            let mut visited_total = 0usize;
            for part_idx in 0..plan_2048.num_partitions() {
                let c = count_owner_run_entries_for_partition(part_idx, plan_2048, &owner_runs);
                counted_total += c;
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
                        visited_total += 1;
                        Ok(std::ops::ControlFlow::Continue(()))
                    },
                )
                .expect("visit owner run partition");
            }
            assert_eq!(
                counted_total, num_dict_entries,
                "2,048-partition count must sum to exact 1x entries ({num_dict_entries}), not 64x"
            );
            assert_eq!(
                visited_total, num_dict_entries,
                "2,048-partition visitation must emit exact 1x entries"
            );
            assert_eq!(
                owner_run_raw_visits(),
                num_dict_entries,
                "2,048-partition DictOwnerRuns scan must visit each entry exactly 1x, not 64x"
            );
        }

        // Reusable scratch and group tables share one phase reservation.
        {
            use super::PartitionMergeContext;
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
            let grant = Arc::new(
                super::acquire_distinct_merge_grant(&pool, "heavy", 2, None).expect("grant"),
            );
            let mut arena = ByteArena::new();
            let value = arena
                .push_bytes(&vec![1; 128 << 10], &hasher)
                .expect("payload");
            let plan = PartitionPlan::with_bits(3);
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
            let pairs = (0..8192_i64)
                .map(|v| DistinctPair::from_key_val(Int64GroupKey(Some(1)), v, &arena, &hasher))
                .collect();
            let columns = vec![(0, DistinctPartitionChunks::I64(vec![pairs]))];
            let mut scratch = super::GroupFoldScratch::new(&columns, ctx.owner_share);
            let a = super::super::merge::merge_partition(&mut scratch, vec![], columns, &ctx)
                .expect("typed owner");
            assert!(grant.charged_bytes() > 0);
            drop(scratch);
            assert_eq!(grant.charged_bytes(), 0);
            assert_eq!(a.groups[0].distinct_counts, [8192]);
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
                .map(|v| DistinctPair::from_key_val(Int64GroupKey(Some(v)), v, &arena, &hasher))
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
            assert_eq!(merged.groups.len(), 1);
            assert_eq!(super::SCRATCH_BUILDS.get(), 1);
            drop(merged);
            assert_eq!(grant.charged_bytes(), 0);

            // Leave room for the scratch and table, but not for the owned string.
            let mut sibling = TrackedReservation::within_grant(Arc::clone(&grant));
            sibling
                .sync_exact(grant.admitted_bytes() - (64 << 10))
                .expect("sibling");
            let payload =
                DistinctPair::from_key_val(Int64GroupKey(Some(1)), value, &arena, &hasher);
            super::SCALAR_COPIES.set(0);
            let refused = super::super::merge::merge_partition_with_threshold(
                vec![],
                vec![(
                    0,
                    DistinctPartitionChunks::Bytes(vec![vec![payload, payload]]),
                )],
                &PartitionMergeContext {
                    mode: AggregateOutputMode::Partial,
                    ..ctx
                },
                1,
            );
            assert!(matches!(
                refused,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert_eq!(super::SCALAR_COPIES.get(), 0);
            assert_eq!(grant.charged_bytes(), sibling.reserved_bytes());
            drop(sibling);
            let admitted = super::super::merge::merge_partition_with_threshold(
                vec![],
                vec![(
                    0,
                    DistinctPartitionChunks::Bytes(vec![vec![payload, payload]]),
                )],
                &PartitionMergeContext {
                    mode: AggregateOutputMode::Partial,
                    ..ctx
                },
                1,
            )
            .expect("admitted partial payload");
            assert_eq!(super::SCALAR_COPIES.get(), 1);
            assert_eq!(admitted.groups[0].distinct_values[0].len(), 1);
            drop(admitted);
            assert_eq!(grant.charged_bytes(), 0);
            drop(grant);
            assert_eq!(pool.reserved(), 0);
        }

        {
            use super::{
                DictCodeRef, DictDistinctPair, DictDistinctPartitionChunks, DictRegistry,
                IngestBudget, IngestReservationPool,
            };
            /// One occupied dictionary column in the merge schedule.
            type Column = (usize, DictDistinctPartitionChunks);
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
            let labels: Vec<_> = (0..8192).map(|v| format!("g{v}")).collect();
            let flat = make_test_flat_dict(&labels.iter().map(String::as_str).collect::<Vec<_>>());
            let mut dicts = DictRegistry::for_worker(0);
            let mut registry = TrackedReservation::new("dictionary", &pool);
            let id = dicts
                .register_flat(&flat, &mut IngestBudget::new(&mut registry, 0))
                .expect("dictionary");
            let mut pairs = Vec::new();
            for i in 0..8192 {
                let key = DictCodeRef::new(id, i);
                let mut hash_scratch = super::DictComparisonScratch::new();
                let hash = dicts
                    .try_hash_ref(key, &hasher, &mut hash_scratch)
                    .expect("hash");
                for v in 0..=i64::from(i == 7001) {
                    pairs.push(DictDistinctPair::new(
                        key,
                        v,
                        super::combine_pair_hash(hash, super::mix_u64(v.cast_unsigned())),
                    ));
                }
            }
            let top = super::DistinctTopKSpec {
                limit: 1,
                offset: 0,
                order_by: super::DistinctTopKOrderBy::DistinctCount(0),
                descending: true,
                nulls_first: false,
                key_tie_break: Some((false, false)),
            };
            for mode in [AggregateOutputMode::Single, AggregateOutputMode::Partial] {
                let grant = Arc::new(
                    super::acquire_distinct_merge_grant(
                        &pool,
                        "dictionary splits",
                        1,
                        Some(128 << 10),
                    )
                    .expect("grant"),
                );
                let arena = ByteArena::new();
                let ctx = super::DictMergeContext {
                    rider_kinds: &[],
                    num_distincts: 1,
                    mode,
                    arena: &arena,
                    dicts: &dicts,
                    hasher: &hasher,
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
                let mut leaves = 0;
                let mut groups = 0;
                let mut distinct = 0;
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
                assert!(leaves > 8, "must descend beyond the first eight children");
                assert!(super::SOURCE_RUN.take().expect("dictionary passes").1 > 1);
                assert_eq!((groups, distinct), (8192, 8193));
                assert_eq!(super::SCRATCH_BUILDS.get(), 1);
                assert_eq!(grant.charged_bytes(), 0);
            }
            let diag = Arc::new(super::GroupedMergeDiagnostics::default());
            // One sized partition and its populated column coexist with the grant.
            let schedule = size_of::<(usize, usize, (Vec<super::DictRiderChunk>, Vec<Column>))>()
                + size_of::<Column>();
            let available = ((1 << 20) - pool.reserved() - schedule) / 2;
            let result = super::run_dict_grouped_merge(
                vec![vec![]],
                vec![vec![Some(DictDistinctPartitionChunks::I64(vec![pairs]))]],
                super::TrackedReservation::new("test indices", &pool),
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
                    memory_pool: Arc::clone(&pool),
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
            assert_eq!(result.0.len(), 1);
            assert_eq!(result.0[0].key, DictCodeRef::new(id, 7001));
            assert_eq!(result.0[0].distinct_counts, [2]);
            drop((result, registry));
            assert_eq!(pool.reserved(), 0);
        }

        // 7e. Active mid-fold cancellation (triggered while folding is actively
        //     in progress, NOT pre-cancelled) settles all reservations to 0.
        {
            let mid_cancel = CancellationToken::new();
            // Tight 512 KiB pool forces multi-leaf 8-way subdivision so
            // `mid_cancel.cancel()` fires mid-fold after early leaves emit and
            // aborts subsequent leaves before completion.
            let mid_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024));
            let mid_arena = ByteArena::new();
            let mid_pairs: Vec<DistinctPair<Int64GroupKey, i64>> = (0..65_536i64)
                .map(|i| {
                    DistinctPair::from_key_val(Int64GroupKey(Some(i % 128)), i, &mid_arena, &hasher)
                })
                .collect();
            let grant = Arc::new(
                super::acquire_distinct_merge_grant(&mid_pool, "cancel", 1, None)
                    .expect("live grant"),
            );
            let mid_ctx = DedupContext {
                arena: &mid_arena,
                hasher: &hasher,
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
                .expect_err("active mid-fold cancellation must abort folding");
            assert!(matches!(mid_err, DataFusionError::Execution(_)));
            assert!(
                emitted_before_cancel >= 2,
                "cancellation must fire during active folding, not before start"
            );
            assert_eq!(grant.charged_bytes(), 0);
            drop(grant);
            assert_eq!(
                mid_pool.reserved(),
                0,
                "mid-fold cancellation must settle all reservations to 0"
            );
        }

        // 7f. vortex_engine heap SWWC scratch refuses admission BEFORE allocation
        //     and settles reservations to 0.
        {
            use crate::oracle::vortex_engine::agg_state::{AggKind, ScatterSpec};
            use crate::oracle::vortex_engine::ingest::WorkerKeyState;

            let directory = 128
                * (2 * size_of::<Vec<u8>>()
                    + size_of::<crate::oracle::vortex_engine::partitions::PartitionScatter<u64>>());
            let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(directory + 128));
            let wide_plan = PartitionPlan::with_bits(7); // 128 partitions > SWWC_MAX_BUCKETS (64)
            let aggs = [AggKind::CountStar];
            let scatter_spec = ScatterSpec::build(&aggs);
            let mut state = WorkerKeyState::<u64>::new_with_plan(
                &aggs,
                &scatter_spec,
                Some(&tiny_pool),
                wide_plan,
            )
            .expect("only directories fit")
            .with_l2_max_entries(0);
            let keys: Vec<u64> = (0..1_024u64).collect();
            let hashes = state.scatter_fixed_count_only_runs(&keys);
            assert_eq!(
                hashes, 0,
                "heap SWWC admission refusal must return immediately before hashing/allocating"
            );
            assert!(
                state.has_oom_err(),
                "heap SWWC admission refusal must record deferred ResourcesExhausted"
            );
            drop(state);
            assert_eq!(
                tiny_pool.reserved(),
                0,
                "heap SWWC OOM refusal must settle all reservations to 0"
            );
        }
    }
}

/// Every successive allocation uses the same aligned payload, even on a long chain.
#[test]
fn successive_scatter_blocks_follow_pool_budget() {
    let plan = PartitionPlan::with_bits(3);
    let mut stream = super::GlobalDictStream::new(plan);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut reservation = super::TrackedReservation::new("scatter", &pool);
    let mut budget = super::IngestBudget::new(&mut reservation, 0);
    stream.prepare_stage(&mut budget).expect("directories");
    let block = vec![super::GlobalDictEntry::ZERO; 32_704 / 16];
    for _ in 0..8 {
        stream
            .try_push_burst(0, &block, &mut budget)
            .expect("block");
        assert_eq!(stream.active_parts[0].capacity(), block.len());
    }
    assert_eq!(stream.completed_parts[0].len(), 7);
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
        assert!(slab.capacity() >= slab.len());
        assert_eq!(slab.capacity() % records, 0);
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
    assert_eq!(diag.partitions.load(Ordering::Relaxed), 1);
    assert_eq!(diag.owners.load(Ordering::Relaxed), 1);
    assert_eq!(diag.scratch_builds.load(Ordering::Relaxed), 1);
    assert_eq!(result.0.len(), 1);
    assert_eq!(result.0[0].distinct_counts, [4096]);
    drop((result, reservation));
    assert_eq!(pool.reserved(), 0);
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
    let worker = |id| {
        FusedDistinctAggregator::for_estimate(
            spec.clone(),
            Arc::clone(&pool),
            None,
            id,
            1_000_000,
            1,
            0,
        )
    };
    for (encoded_count, ordinary, widen, width) in [
        (1_u32, false, false, 1),
        (1, false, false, 2),
        (0, true, false, 2),
        (1, true, false, 2),
        (1, true, true, 2),
        (5, true, true, 2),
    ] {
        let before = super::BLOCK_WRITES.load(std::sync::atomic::Ordering::Relaxed);
        let mut workers = Vec::new();
        for id in 0..encoded_count {
            let mut encoded = worker(id);
            encoded
                .ingest_tile(
                    3,
                    &[
                        Some(TileColumn::DictFlatU32 {
                            dict: &dict,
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
            assert_eq!(encoded.physical_plan().num_partitions(), 64);
            assert_eq!(encoded.arena_len_bytes(), 0);
            assert_eq!(encoded.total_scattered_pairs(), 3);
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
                assert_eq!(live, encoded.allocated_bytes() + backing);
                assert_eq!(encoded.ingest_reservation.reserved(), live);
                encoded.compact = streams;
                assert_eq!(encoded.physical_plan().num_partitions(), 64);
                assert_eq!(encoded.arena_len_bytes(), 0);
                assert_eq!(
                    encoded.total_scattered_pairs(),
                    0,
                    "no second staged scatter"
                );
            }
            workers.push(encoded);
        }
        if ordinary {
            let mut decoded = worker(encoded_count);
            decoded.ingest_batch(&batch).expect("ordinary");
            assert_eq!(decoded.physical_plan().num_partitions(), 128);
            assert_eq!(decoded.total_scattered_pairs(), 3);
            workers.push(decoded);
        }
        if widen {
            let slots = encoded_count as usize;
            let bytes = slots * size_of::<Vec<super::TypedDictDistinctStream>>();
            for limit in [bytes - 1, bytes] {
                let budget: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
                let mut charge = super::TrackedReservation::new("compact directory", &budget);
                let result = FusedDistinctAggregator::compact_directory(&workers, &mut charge);
                if limit == bytes {
                    let directory = result.expect("exact directory");
                    assert_eq!(directory.capacity(), slots);
                    assert_eq!(budget.reserved(), bytes);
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
            let mode = AggregateOutputMode::Single;
            let retained = super::merge_workers_to_retained(
                spec.clone(),
                workers,
                mode,
                Arc::clone(&pool),
                width,
                None,
                None,
                None,
            )
            .expect("dictionary groups");
            let super::RetainedMergeGroups::Dict(groups) = &retained.groups else {
                panic!("expected dictionary output")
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
            let bytes =
                super::estimate_dict_merged_batch_bytes(&spec, mode, &retained.dicts, groups, None)
                    .expect("output estimate");
            let mut pressure = super::TrackedReservation::new("emission pressure", &pool);
            pressure
                .sync_exact(limit - live - bytes + 1)
                .expect("one byte short");
            let emit = || {
                super::emit_dict_merged_batch(
                    &spec,
                    mode,
                    &retained.dicts,
                    groups,
                    &pool,
                    None,
                    None,
                )
            };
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
        };
        assert_eq!(
            super::BLOCK_WRITES.load(std::sync::atomic::Ordering::Relaxed) - before,
            3 * (encoded_count as usize + usize::from(ordinary)),
            "only the original ingest writes may reach partition blocks"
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
