/// Verifies parallel partition scheduling for
/// heavy grouped `COUNT(DISTINCT)` + ordinary riders:
/// - Zipf heavy-hitter fixture (1 heavy group with ~70% of rows + 64 small
///   groups + `NULL` group + all-`NULL`-distinct group, `cpu_budget = 4`).
/// - Checks parallel admission for independent populated partitions.
/// - Asserts exact row-by-row parity (distinct counts + `COUNT(*)`, `SUM`,
///   `MIN`, `MAX`, `AVG` riders) against both single-threaded
///   `FusedDistinctAggregator` and ordinary DataFusion SQL execution.
/// - Verifies Top-K pushdown (`LIMIT 5 OFFSET 1`), `Partial` -> `Final`
///   mode, and tight-pool OOM refusal all preserve exactness and
///   `pool.reserved() == 0`.
#[tokio::test]
async fn skewed_grouped_merge_parity_topk_partial_oom() {
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;

    use datafusion::arrow::array::{Array, Float64Array, Int64Array};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::arrow::record_batch::RecordBatch;
    use datafusion::datasource::MemTable;
    use datafusion::prelude::SessionContext;

    use super::super::merge::{DistinctTopKOrderBy, DistinctTopKSpec, RiderKind};
    use super::super::spec::AggregateOutputMode;
    use super::{
        DistinctColSpec, DistinctValKind, FusedDistinctAggregator, FusedDistinctSpec,
        GroupedMergeDiagnostics, RiderColSpec, merge_workers_parallel_impl,
    };

    type RowTuple = (i64, i64, Option<i64>, Option<i64>, Option<i64>, Option<u64>);

    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, true),
        Field::new("d", DataType::Int64, true),
        Field::new("m", DataType::Int64, true),
    ]));

    // Build 4 worker batches:
    // - Heavy group `229`: 14,000 rows (~70%), 4,000 unique `d` values + NULL `d`s.
    // - 64 small groups `1..=64`: 5,760 rows (90 rows each, spanning partitions).
    // - NULL group: 160 rows (mixed non-null and NULL `d`s).
    // - Group `999`: 80 rows with 100% NULL `d`s (rider-only group, distinct count == 0).
    let mut all_g: Vec<Option<i64>> = Vec::with_capacity(20_000);
    let mut all_d: Vec<Option<i64>> = Vec::with_capacity(20_000);
    let mut all_m: Vec<Option<i64>> = Vec::with_capacity(20_000);

    for i in 0..14_000_i64 {
        all_g.push(Some(229));
        if i % 25 == 0 {
            all_d.push(None);
        } else {
            all_d.push(Some((i * 131 + 17) % 4_000));
        }
        all_m.push(if i % 19 == 0 {
            None
        } else {
            Some((i % 100) - 30)
        });
    }
    for g in 1..=64_i64 {
        for j in 0..90_i64 {
            all_g.push(Some(g));
            if j % 15 == 0 {
                all_d.push(None);
            } else {
                all_d.push(Some((g * 1_000) + ((j * 7) % 37)));
            }
            all_m.push(Some(g * 10 + j));
        }
    }
    for j in 0..160_i64 {
        all_g.push(None);
        all_d.push(if j % 5 == 0 { None } else { Some(j % 41) });
        all_m.push(if j % 7 == 0 { None } else { Some(j - 50) });
    }
    for j in 0..80_i64 {
        all_g.push(Some(999));
        all_d.push(None);
        all_m.push(Some(j + 1));
    }

    // Split interleaved across 4 worker batches so every worker sees heavy + small groups.
    let mut worker_batches: Vec<RecordBatch> = Vec::with_capacity(4);
    for w in 0..4usize {
        let mut g_col = Vec::new();
        let mut d_col = Vec::new();
        let mut m_col = Vec::new();
        for idx in (w..all_g.len()).step_by(4) {
            g_col.push(all_g[idx]);
            d_col.push(all_d[idx]);
            m_col.push(all_m[idx]);
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(g_col)),
                Arc::new(Int64Array::from(d_col)),
                Arc::new(Int64Array::from(m_col)),
            ],
        )
        .expect("worker batch");
        worker_batches.push(batch);
    }

    let make_spec = |output_mode: AggregateOutputMode| FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![
            RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Sum {
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                },
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Min {
                    data_type: DataType::Int64,
                },
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Max {
                    data_type: DataType::Int64,
                },
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Avg {
                    input_type: DataType::Int64,
                },
            },
        ],
        output_mode,
    };

    let extract_map = |batches: &[RecordBatch]| -> HashMap<Option<i64>, RowTuple> {
        let mut map = HashMap::new();
        for b in batches {
            let g = b
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("grp");
            let cd = b
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cd");
            let cs = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cs");
            let sum = b
                .column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum");
            let min = b
                .column(4)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("min");
            let max = b
                .column(5)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("max");
            let avg = b
                .column(6)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("avg");
            for r in 0..b.num_rows() {
                let key = if g.is_null(r) { None } else { Some(g.value(r)) };
                let avg_bits = if avg.is_null(r) {
                    None
                } else {
                    Some((avg.value(r) * 1_000_000.0).round().to_bits())
                };
                let prev = map.insert(
                    key,
                    (
                        cd.value(r),
                        cs.value(r),
                        if sum.is_null(r) {
                            None
                        } else {
                            Some(sum.value(r))
                        },
                        if min.is_null(r) {
                            None
                        } else {
                            Some(min.value(r))
                        },
                        if max.is_null(r) {
                            None
                        } else {
                            Some(max.value(r))
                        },
                        avg_bits,
                    ),
                );
                assert!(prev.is_none(), "duplicate group key {key:?}");
            }
        }
        map
    };

    // 1. Reference oracle: ordinary DataFusion SQL execution.
    let df_ctx = SessionContext::new();
    let mem_table =
        MemTable::try_new(Arc::clone(&schema), vec![worker_batches.clone()]).expect("mem");
    df_ctx
        .register_table("t", Arc::new(mem_table))
        .expect("reg");
    let df_batches = df_ctx
        .sql("SELECT grp, COUNT(DISTINCT d), COUNT(*), SUM(m), MIN(m), MAX(m), AVG(m) FROM t GROUP BY grp")
        .await
        .expect("sql")
        .collect()
        .await
        .expect("collect df");
    let expected_df = extract_map(&df_batches);
    assert_eq!(expected_df.len(), 67); // 229 + 1..=64 + NULL + 999
    assert_eq!(expected_df.get(&Some(999)).expect("999").0, 0);

    // 2. Single-threaded FusedDistinctAggregator baseline.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let mut single_agg = FusedDistinctAggregator::new(
        make_spec(AggregateOutputMode::Single),
        Arc::clone(&pool),
        None,
    );
    for b in &worker_batches {
        single_agg.ingest_batch(b).expect("single ingest");
    }
    let single_out = single_agg.finish_final().expect("single finish");
    let expected_single = extract_map(&[single_out]);
    assert_eq!(expected_single, expected_df);
    assert_eq!(pool.reserved(), 0);

    // 3. Parallel grouped merge with four available workers.
    let build_workers = |mode: AggregateOutputMode, p: &Arc<dyn MemoryPool>| {
        let spec = make_spec(mode);
        let mut ws = Vec::with_capacity(4);
        for (w, b) in worker_batches.iter().enumerate() {
            let mut agg = FusedDistinctAggregator::new_for_worker(
                spec.clone(),
                Arc::clone(p),
                None,
                u32::try_from(w).expect("w fits u32"),
            );
            agg.ingest_batch(b).expect("worker ingest");
            ws.push(agg);
        }
        ws
    };

    let diag = Arc::new(GroupedMergeDiagnostics::default());
    let (par_out, par_res) = merge_workers_parallel_impl(
        make_spec(AggregateOutputMode::Single),
        build_workers(AggregateOutputMode::Single, &pool),
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
        Some(Arc::clone(&diag)),
    )
    .await
    .expect("skew parallel merge");
    assert!(diag.partitions.load(Ordering::Relaxed) >= 2);
    assert_eq!(
        diag.owners.load(Ordering::Relaxed),
        diag.partitions.load(Ordering::Relaxed).min(4)
    );
    let got_par = extract_map(&[par_out]);
    assert_eq!(got_par, expected_df);
    drop(par_res);
    assert_eq!(pool.reserved(), 0);

    // 4. Top-K pushdown (ORDER BY COUNT(DISTINCT d) DESC, grp ASC NULLS LAST LIMIT 5 OFFSET 1).
    let top_k = DistinctTopKSpec {
        limit: 5,
        offset: 1,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let topk_diag = Arc::new(GroupedMergeDiagnostics::default());
    let (topk_out, topk_res) = merge_workers_parallel_impl(
        make_spec(AggregateOutputMode::Single),
        build_workers(AggregateOutputMode::Single, &pool),
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        Some(top_k),
        Some(Arc::clone(&topk_diag)),
    )
    .await
    .expect("skew top-k merge");
    assert!(topk_diag.partitions.load(Ordering::Relaxed) >= 1);
    let df_topk_batches = df_ctx
        .sql(
            "SELECT grp, COUNT(DISTINCT d) AS cd, COUNT(*), SUM(m), MIN(m), MAX(m), AVG(m) \
             FROM t GROUP BY grp ORDER BY cd DESC NULLS LAST, grp ASC NULLS LAST LIMIT 5 OFFSET 1",
        )
        .await
        .expect("df topk sql")
        .collect()
        .await
        .expect("df topk collect");
    assert_eq!(topk_out.num_rows(), 5);
    assert_eq!(extract_map(&[topk_out]), extract_map(&df_topk_batches));
    drop(topk_res);
    assert_eq!(pool.reserved(), 0);

    // 5. Partial mode with parallel partition owners. Verify
    //    exact deduplicated value sets and rider parity against
    //    single-threaded Partial output.
    let (partial_ref_out, partial_ref_res) = merge_workers_parallel_impl(
        make_spec(AggregateOutputMode::Partial),
        build_workers(AggregateOutputMode::Partial, &pool),
        AggregateOutputMode::Partial,
        Arc::clone(&pool),
        1,
        None,
        None,
        None,
    )
    .await
    .expect("ref partial merge");
    let partial_diag = Arc::new(GroupedMergeDiagnostics::default());
    let (partial_out, partial_res) = merge_workers_parallel_impl(
        make_spec(AggregateOutputMode::Partial),
        build_workers(AggregateOutputMode::Partial, &pool),
        AggregateOutputMode::Partial,
        Arc::clone(&pool),
        4,
        None,
        None,
        Some(Arc::clone(&partial_diag)),
    )
    .await
    .expect("skew partial merge");
    assert!(partial_diag.partitions.load(Ordering::Relaxed) >= 1);

    let extract_partial_sets = |b: &RecordBatch| -> HashMap<Option<i64>, (Vec<i64>, i64)> {
        let g = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("grp");
        let list = b
            .column(1)
            .as_any()
            .downcast_ref::<datafusion::arrow::array::ListArray>()
            .expect("distinct list");
        let cs = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cs");
        let mut out = HashMap::new();
        for r in 0..b.num_rows() {
            let key = if g.is_null(r) { None } else { Some(g.value(r)) };
            let mut vals = Vec::new();
            if !list.is_null(r) {
                let arr = list.value(r);
                let i64s = arr.as_any().downcast_ref::<Int64Array>().expect("list i64");
                for idx in 0..i64s.len() {
                    assert!(
                        !i64s.is_null(idx),
                        "partial distinct list must exclude NULLs"
                    );
                    vals.push(i64s.value(idx));
                }
            }
            vals.sort_unstable();
            let before_dedup = vals.len();
            vals.dedup();
            assert_eq!(
                vals.len(),
                before_dedup,
                "partial distinct list for group {key:?} must contain no duplicates"
            );
            assert!(out.insert(key, (vals, cs.value(r))).is_none());
        }
        out
    };
    assert_eq!(
        extract_partial_sets(&partial_out),
        extract_partial_sets(&partial_ref_out)
    );
    drop(partial_out);
    drop(partial_res);
    drop(partial_ref_out);
    drop(partial_ref_res);
    assert_eq!(pool.reserved(), 0);

    // 6. Tight-pool refusal during grouped merge.
    //    ingest succeeds on `pool`, then merge runs against a tight
    //    `GreedyMemoryPool` that rejects merge allocations
    //    cleanly with `ResourcesExhausted` and zero leaked bytes in either pool.
    let mut saw_oom = false;
    for cap_bytes in [8 * 1024usize, 64 * 1024, 256 * 1024, 512 * 1024] {
        let tight_merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap_bytes));
        let ws = build_workers(AggregateOutputMode::Single, &pool);
        match merge_workers_parallel_impl(
            make_spec(AggregateOutputMode::Single),
            ws,
            AggregateOutputMode::Single,
            Arc::clone(&tight_merge_pool),
            4,
            None,
            None,
            None,
        )
        .await
        {
            Err(DataFusionError::ResourcesExhausted(_)) => {
                saw_oom = true;
                assert_eq!(
                    tight_merge_pool.reserved(),
                    0,
                    "tight_merge_pool.reserved() must be 0 after skew merge OOM at cap={cap_bytes}"
                );
                assert_eq!(
                    pool.reserved(),
                    0,
                    "ingest pool.reserved() must be 0 after skew merge OOM at cap={cap_bytes}"
                );
            }
            Ok((b, r)) => {
                drop(b);
                drop(r);
                assert_eq!(tight_merge_pool.reserved(), 0);
                assert_eq!(pool.reserved(), 0);
            }
            Err(other) => panic!("unexpected non-OOM error at cap={cap_bytes}: {other}"),
        }
    }
    assert!(
        saw_oom,
        "expected at least one tight pool cap to trigger ResourcesExhausted during skew merge"
    );

    // 7. Partial mode with variable-length Utf8 distinct values (non-zero
    //    `extra_heap_bytes`) to verify continuous reservation handoff in
    //    grouped folds on both success and tight-pool refusal.
    let utf8_schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, true),
        Field::new("s", DataType::Utf8, true),
    ]));
    let mut utf8_batches = Vec::with_capacity(4);
    for w in 0..4usize {
        let mut gs = Vec::new();
        let mut ss = Vec::new();
        for i in 0..1_500usize {
            gs.push(Some(229i64));
            ss.push(Some(format!(
                "heavy-payload-value-with-heap-bytes-{:04}",
                (i + w * 37) % 600
            )));
        }
        for g in 1..=32i64 {
            for j in 0..20usize {
                gs.push(Some(g));
                ss.push(Some(format!("small-grp-{g}-val-{}", j % 10)));
            }
        }
        utf8_batches.push(
            RecordBatch::try_new(
                Arc::clone(&utf8_schema),
                vec![
                    Arc::new(Int64Array::from(gs)),
                    Arc::new(datafusion::arrow::array::StringArray::from(ss)),
                ],
            )
            .expect("utf8 batch"),
        );
    }
    let utf8_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: vec![RiderColSpec {
            col_idx: None,
            kind: RiderKind::CountStar,
        }],
        output_mode: AggregateOutputMode::Partial,
    };
    let build_utf8_workers = |p: &Arc<dyn MemoryPool>| {
        utf8_batches
            .iter()
            .enumerate()
            .map(|(w, b)| {
                let mut agg = FusedDistinctAggregator::new_for_worker(
                    utf8_spec.clone(),
                    Arc::clone(p),
                    None,
                    u32::try_from(w).expect("w fits"),
                );
                agg.ingest_batch(b).expect("utf8 ingest");
                agg
            })
            .collect::<Vec<_>>()
    };
    let utf8_diag = Arc::new(GroupedMergeDiagnostics::default());
    let (utf8_out, utf8_res) = merge_workers_parallel_impl(
        utf8_spec.clone(),
        build_utf8_workers(&pool),
        AggregateOutputMode::Partial,
        Arc::clone(&pool),
        4,
        None,
        None,
        Some(Arc::clone(&utf8_diag)),
    )
    .await
    .expect("utf8 partial skew merge");
    assert!(utf8_diag.partitions.load(Ordering::Relaxed) >= 1);
    assert_eq!(
        utf8_diag.owners.load(Ordering::Relaxed),
        utf8_diag.partitions.load(Ordering::Relaxed).min(4)
    );
    assert_eq!(utf8_out.num_rows(), 33);
    drop(utf8_out);
    drop(utf8_res);
    assert_eq!(pool.reserved(), 0);

    let mut saw_utf8_oom = false;
    for cap_bytes in [32 * 1024usize, 128 * 1024, 256 * 1024] {
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap_bytes));
        match merge_workers_parallel_impl(
            utf8_spec.clone(),
            build_utf8_workers(&pool),
            AggregateOutputMode::Partial,
            Arc::clone(&tight_pool),
            4,
            None,
            None,
            None,
        )
        .await
        {
            Err(DataFusionError::ResourcesExhausted(_)) => {
                saw_utf8_oom = true;
                assert_eq!(tight_pool.reserved(), 0);
                assert_eq!(pool.reserved(), 0);
            }
            Ok((b, r)) => {
                drop(b);
                drop(r);
                assert_eq!(tight_pool.reserved(), 0);
                assert_eq!(pool.reserved(), 0);
            }
            Err(other) => panic!("unexpected error in utf8 partial OOM sweep: {other}"),
        }
    }
    assert!(saw_utf8_oom, "expected OOM on tight utf8 partial pool");
}

/// Proves that forced 64-bit `pair_hash` collisions inside a heavy grouped
/// partition never falsely merge distinct `(group_key, val)` pairs and never
/// double-count ordinary riders across both `Single` and `Partial` modes,
/// with `pool.reserved() == 0`.
#[tokio::test]
async fn skew_heavy_partition_forced_hash_collision_exactness() {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::Ordering;

    use super::super::merge::{
        ByteArena, IngestReservationPool, Int64GroupKey, RiderChunk, RiderKind, RiderState,
    };
    use super::super::spec::AggregateOutputMode;
    use super::{
        DistinctPair, DistinctPartitionChunks, GroupedMergeDiagnostics, run_grouped_merge,
    };

    const COLLIDING_HASH: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let plan = PartitionPlan::with_bits(5);
    let num_parts = plan.num_partitions();

    for mode in [AggregateOutputMode::Single, AggregateOutputMode::Partial] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let arena = Arc::new(ByteArena::new());
        let ingest_pool = Arc::new(IngestReservationPool::default());
        let rider_kinds = Arc::new(vec![
            RiderKind::CountStar,
            RiderKind::Sum {
                input_type: DataType::Int64,
                output_type: DataType::Int64,
            },
        ]);

        let mut part_riders: Vec<Vec<RiderChunk<Int64GroupKey>>> =
            (0..num_parts).map(|_| Vec::new()).collect();
        let mut part_distincts: Vec<Vec<Option<DistinctPartitionChunks<Int64GroupKey>>>> =
            (0..num_parts).map(|_| vec![None]).collect();

        // Partition 0 (heavy): group 229 has 2,000 unique values repeated 3x = 6,000 pairs,
        // ALL sharing COLLIDING_HASH, plus rider rows split across 2 worker chunks.
        let mut heavy_pairs = Vec::with_capacity(6_000);
        for _dup in 0..3 {
            for v in 0..2_000_i64 {
                heavy_pairs.push(DistinctPair::new(
                    Int64GroupKey(Some(229)),
                    v,
                    COLLIDING_HASH,
                ));
            }
        }
        part_distincts[0][0] = Some(DistinctPartitionChunks::I64(vec![heavy_pairs]));
        part_riders[0].push(RiderChunk {
            keys: vec![Int64GroupKey(Some(229))],
            riders: vec![
                RiderState::Count(3_000),
                RiderState::SumI64 {
                    sum: 10_000,
                    has_value: true,
                },
            ],
            num_riders: 2,
            depot: None,
        });
        part_riders[0].push(RiderChunk {
            keys: vec![Int64GroupKey(Some(229))],
            riders: vec![
                RiderState::Count(3_000),
                RiderState::SumI64 {
                    sum: 20_000,
                    has_value: true,
                },
            ],
            num_riders: 2,
            depot: None,
        });

        // Partitions 1..=16 (small): 4 small groups per partition (64 small groups total).
        for p in 1..=16usize {
            let mut pairs = Vec::new();
            let mut keys = Vec::new();
            let mut riders = Vec::new();
            for offset in 0..4_i64 {
                let g = i64::try_from(p).expect("fits") * 10 + offset;
                keys.push(Int64GroupKey(Some(g)));
                riders.push(RiderState::Count(20));
                riders.push(RiderState::SumI64 {
                    sum: g * 100,
                    has_value: true,
                });
                for v in 0..10_i64 {
                    pairs.push(DistinctPair::new(Int64GroupKey(Some(g)), v, COLLIDING_HASH));
                    pairs.push(DistinctPair::new(Int64GroupKey(Some(g)), v, COLLIDING_HASH));
                }
            }
            part_distincts[p][0] = Some(DistinctPartitionChunks::I64(vec![pairs]));
            part_riders[p].push(RiderChunk {
                keys,
                riders,
                num_riders: 2,
                depot: None,
            });
        }

        let diag = Arc::new(GroupedMergeDiagnostics::default());
        let (groups, reservations) = run_grouped_merge(
            part_riders,
            part_distincts,
            super::TrackedReservation::new("test indices", &pool),
            super::GroupedMergeSpec {
                rider_kinds,
                num_distincts: 1,
                mode,
                effective_top_k: None,
                partition_plan: plan,
                payload: super::PayloadStats::default(),
            },
            super::GroupedMergeResources {
                arena: Arc::clone(&arena),
                memory_pool: Arc::clone(&pool),
                ingest_pool: Arc::clone(&ingest_pool),
                cpu_budget: 4,
                cancel: None,
                diagnostics: Some(Arc::clone(&diag)),
            },
        )
        .expect("forced collision skew merge");

        assert_eq!(diag.partitions.load(Ordering::Relaxed), 17);
        assert_eq!(diag.owners.load(Ordering::Relaxed), 4);
        assert_eq!(groups.len(), 65);

        let mut by_key: HashMap<i64, _> = HashMap::new();
        for g in groups {
            let k = g.key.0.expect("non-null");
            assert!(by_key.insert(k, g).is_none());
        }

        let heavy = by_key.get(&229).expect("heavy group 229");
        assert!(matches!(heavy.riders[0], RiderState::Count(6_000)));
        assert!(matches!(
            heavy.riders[1],
            RiderState::SumI64 {
                sum: 30_000,
                has_value: true
            }
        ));
        if mode.is_partial() {
            let set: HashSet<i64> = heavy.distinct_values[0]
                .iter()
                .map(|sc| match sc {
                    super::DistinctScalar::I64(v) => *v,
                    other => panic!("expected I64 scalar, got {other:?}"),
                })
                .collect();
            assert_eq!(set.len(), 2_000);
            assert_eq!(heavy.distinct_values[0].len(), 2_000);
        } else {
            assert_eq!(heavy.distinct_counts[0], 2_000);
        }

        for p in 1..=16_i64 {
            for offset in 0..4_i64 {
                let gk = p * 10 + offset;
                let row = by_key.get(&gk).expect("small group");
                assert!(matches!(row.riders[0], RiderState::Count(20)));
                assert!(matches!(
                    row.riders[1],
                    RiderState::SumI64 {
                        sum,
                        has_value: true
                    } if sum == gk * 100
                ));
                if mode.is_partial() {
                    assert_eq!(row.distinct_values[0].len(), 10);
                } else {
                    assert_eq!(row.distinct_counts[0], 10);
                }
            }
        }

        drop(by_key);
        drop(reservations);
        drop(ingest_pool);
        assert_eq!(pool.reserved(), 0);
    }
}

/// Helper building an uncached [`RetainedFlatDict`] from UTF-8 string slices.
pub(super) fn make_test_flat_dict(
    entries: &[&str],
) -> crate::storage::file_cache::RetainedFlatDict {
    use crate::storage::file_cache::{FlatDict, RetainedFlatDict, UncachedFlatDictReservation};
    use vortex::buffer::Buffer;

    let mut offsets = Vec::with_capacity(entries.len() + 1);
    let mut bytes = Vec::new();
    offsets.push(0u32);
    for s in entries {
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("test dict fits in u32"));
    }
    RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: Buffer::from_iter(offsets),
            bytes,
            is_binary: false,
            is_sorted: false,
            empty_code: entries
                .iter()
                .position(|s| s.is_empty())
                .map(|p| u32::try_from(p).expect("index fits in u32")),
        },
        reservation: None,
    }))
}

/// Verifies Target 1 global full-dictionary zero-copy 16-byte
/// `(val_hash, dict_id, code)` deduplication across:
/// - `ingest_global_full_dict` and `ingest_global_full_cached_varbinview`
///   with zero `ByteArena` byte copies (`arena_len_bytes() == 0`),
/// - cross-dictionary duplicates across multiple parallel workers,
/// - SQL `NULL` exclusion,
/// - forced hash collisions resolving exact bytes from `DictRegistry`,
/// - `Partial` mode string materialization + `Partial -> Final` parity,
/// - mixed dictionary + non-dictionary fallback, and
/// - tight memory pool OOM refusal settling `pool.reserved() == 0`.
#[tokio::test]
async fn global_full_dict_zero_copy_dedup_cross_dict_nulls_collisions_partial_and_oom() {
    use super::GlobalDictEntry;
    use crate::storage::CachedDecodedVarBinView;
    use std::collections::HashSet;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::mask::Mask;

    assert_eq!(size_of::<GlobalDictEntry>(), 16);

    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::Bytes,
            data_type: DataType::Utf8,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

    // 1. Cross-dict duplicates + NULLs across two parallel workers (FlatDict + CachedDecodedVarBinView).
    let dict_a = make_test_flat_dict(&[
        "https://example.org/a",
        "https://example.org/shared-1",
        "https://example.org/b",
    ]);
    let dict_b = make_test_flat_dict(&[
        "https://example.org/shared-1",
        "https://example.org/c",
        "https://example.org/shared-2",
    ]);
    let vbv_c = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_nullable_str([
            Some("https://example.org/shared-2"),
            None,
            Some("https://example.org/d"),
            None,
        ]),
    ));
    let mask_c = Mask::from_iter([true, false, true, false]);

    let mut w0 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 0);
    let mut w1 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 1);

    w0.ingest_global_full_dict(0, &dict_a, 1_000)
        .expect("w0 dict_a");
    w0.ingest_global_full_cached_varbinview(0, &vbv_c, &mask_c, None, 0, 500)
        .expect("w0 vbv_c");
    w1.ingest_global_full_dict(0, &dict_b, 800)
        .expect("w1 dict_b");

    // Zero bytes copied into ByteArena on both workers!
    assert_eq!(w0.arena_len_bytes(), 0);
    assert_eq!(w1.arena_len_bytes(), 0);

    let (batch, res) = merge_workers_parallel(
        spec.clone(),
        vec![w0, w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("parallel global dict merge");
    let count = batch
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 count")
        .value(0);
    assert_eq!(
        count, 6,
        "expected 6 distinct non-null URLs across dict_a, dict_b, and vbv_c"
    );
    drop(batch);
    drop(res);
    assert_eq!(pool.reserved(), 0);

    // 2. Partial mode materializes exact deduplicated strings and matches Single.
    let mut pw0 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 0);
    let mut pw1 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 1);
    pw0.ingest_global_full_dict(0, &dict_a, 1_000)
        .expect("pw0 dict_a");
    pw0.ingest_global_full_cached_varbinview(0, &vbv_c, &mask_c, None, 0, 500)
        .expect("pw0 vbv_c");
    pw1.ingest_global_full_dict(0, &dict_b, 800)
        .expect("pw1 dict_b");
    assert_eq!(pw0.arena_len_bytes(), 0);
    assert_eq!(pw1.arena_len_bytes(), 0);

    let (p_batch, p_res) = merge_workers_parallel(
        spec.clone(),
        vec![pw0, pw1],
        AggregateOutputMode::Partial,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("parallel global dict partial merge");
    let list_arr = p_batch
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::ListArray>()
        .expect("list array");
    let vals = list_arr.value(0);
    let str_arr = vals
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8 items");
    let got: HashSet<&str> = (0..str_arr.len()).map(|i| str_arr.value(i)).collect();
    let expected: HashSet<&str> = [
        "https://example.org/a",
        "https://example.org/b",
        "https://example.org/c",
        "https://example.org/d",
        "https://example.org/shared-1",
        "https://example.org/shared-2",
    ]
    .into_iter()
    .collect();
    assert_eq!(got, expected);
    assert_eq!(str_arr.len(), 6);
    drop(p_batch);
    drop(p_res);
    assert_eq!(pool.reserved(), 0);

    // 3. Forced hash collisions across two separate VarBinView dictionaries.
    let coll_a = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(["collision-payload-alpha", "collision-payload-beta"]),
    ));
    let coll_b = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(["collision-payload-beta", "collision-payload-gamma"]),
    ));
    let same_hash = [0x1234_5678_9ABC_DEF0u64; 2];
    let mut c0 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 0);
    let mut c1 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 1);
    c0.ingest_global_full_cached_varbinview(
        0,
        &coll_a,
        &Mask::AllTrue(2),
        Some(&same_hash),
        0,
        100,
    )
    .expect("c0");
    c1.ingest_global_full_cached_varbinview(
        0,
        &coll_b,
        &Mask::AllTrue(2),
        Some(&same_hash),
        0,
        100,
    )
    .expect("c1");
    assert_eq!(c0.arena_len_bytes(), 0);
    assert_eq!(c1.arena_len_bytes(), 0);
    let (c_batch, c_res) = merge_workers_parallel(
        spec.clone(),
        vec![c0, c1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        2,
        None,
        None,
    )
    .await
    .expect("collision merge");
    assert_eq!(
        c_batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0),
        3,
        "forced hash collisions across dicts must resolve exact bytes and keep all 3 unique strings"
    );
    drop(c_batch);
    drop(c_res);
    assert_eq!(pool.reserved(), 0);

    // 4. Mixed full-dict + non-dict Arrow batch deduplicates across representations.
    let mut mix_agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&pool), None);
    mix_agg
        .ingest_global_full_dict(0, &dict_a, 300)
        .expect("mix dict_a");
    let arrow_batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)])),
        vec![Arc::new(StringArray::from(vec![
            Some("https://example.org/shared-1"),
            None,
            Some("https://example.org/arrow-only"),
        ]))],
    )
    .expect("arrow batch");
    mix_agg.ingest_batch(&arrow_batch).expect("mix arrow");
    let (mix_out, mix_res) = mix_agg.finish_final_with_reservation().expect("mix finish");
    assert_eq!(
        mix_out
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0),
        4
    );
    drop(mix_out);
    drop(mix_res);
    assert_eq!(pool.reserved(), 0);

    // 5. Tight OOM pool refuses admission cleanly and settles pool.reserved() == 0.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut oom_agg = FusedDistinctAggregator::new(spec, Arc::clone(&tiny_pool), None);
    let err = oom_agg
        .ingest_global_full_dict(0, &dict_a, 100)
        .expect_err("512 B pool must reject global dict stream allocation");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(oom_agg);
    assert_eq!(tiny_pool.reserved(), 0);
}

/// Verifies Target 2 grouped dictionary-key `COUNT(DISTINCT)` zero-copy
/// 8-byte `DictCodeRef` deduplication across:
/// - 24-byte `DictDistinctPair<i64>` and zero `ByteArena` byte copies
///   during ingest,
/// - cross-dictionary equal string group keys across parallel workers,
/// - SQL `NULL` group key grouping,
/// - Top-K (`limit`, `offset`, tie-break) + ordinary riders (`COUNT(*)`, `SUM`),
/// - `Partial` mode + `Partial -> Final` parity,
/// - mixed dict + non-dict fallback, and
/// - tight OOM refusal settling `pool.reserved() == 0`.
#[tokio::test]
async fn grouped_dict_key_zero_copy_dedup_cross_dict_nulls_topk_riders_partial_and_oom() {
    use super::super::merge::{DistinctTopKOrderBy, DistinctTopKSpec};
    use super::{DictCodeRef, DictDistinctPair};

    assert_eq!(size_of::<DictCodeRef>(), 8);
    assert_eq!(size_of::<DictDistinctPair<i64>>(), 24);

    let dict1 = make_test_flat_dict(&["alpha", "beta", "gamma"]);
    let dict2 = make_test_flat_dict(&["gamma", "alpha", "delta"]);

    // 1. Riderless Q13 shape: `SELECT SearchPhrase, COUNT(DISTINCT UserID) ... ORDER BY count DESC LIMIT 3`
    let q13_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

    // Worker 0 on dict1:
    // alpha -> {1, 2}, beta -> {10}, gamma -> {100, 200, 300}, NULL -> {7, 8}
    let w0_codes = [0u32, 0, 1, 2, 2, 2, 0, 0];
    let w0_valid = [true, true, true, true, true, true, false, false];
    let w0_vals = [1i64, 2, 10, 100, 200, 300, 7, 8];

    // Worker 1 on dict2 (code 0 = "gamma", code 1 = "alpha", code 2 = "delta"):
    // gamma -> {300, 400} (total 4), alpha -> {2, 3} (total 3), delta -> {50} (total 1), NULL -> {8, 9} (total 3)
    let w1_codes = [0u32, 0, 1, 1, 2, 0, 0];
    let w1_valid = [true, true, true, true, true, false, false];
    let w1_vals = [300i64, 400, 2, 3, 50, 8, 9];

    let mut w0 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 0);
    let mut w1 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 1);

    w0.ingest_tile(
        w0_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict1,
                codes: PrimitiveTile {
                    values: &w0_codes,
                    validity: TileValidity::Mask(&w0_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w0_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("w0 ingest");
    w1.ingest_tile(
        w1_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict2,
                codes: PrimitiveTile {
                    values: &w1_codes,
                    validity: TileValidity::Mask(&w1_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w1_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("w1 ingest");

    // Zero bytes copied into ByteArena on both workers!
    assert_eq!(w0.arena_len_bytes(), 0);
    assert_eq!(w1.arena_len_bytes(), 0);

    let top_k = DistinctTopKSpec {
        limit: 3,
        offset: 0,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let (batch, res) = merge_workers_parallel(
        q13_spec.clone(),
        vec![w0, w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        Some(top_k),
    )
    .await
    .expect("parallel dict-grouped top-k merge");

    assert_eq!(batch.num_rows(), 3);
    let keys = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8 keys");
    let counts = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 counts");
    // Expected top 3: ("gamma", 4), ("alpha", 3), (NULL, 3) with key ASC NULLS LAST tie-break!
    assert_eq!(keys.value(0), "gamma");
    assert_eq!(counts.value(0), 4);
    assert_eq!(keys.value(1), "alpha");
    assert_eq!(counts.value(1), 3);
    assert!(keys.is_null(2));
    assert_eq!(counts.value(2), 3);
    drop(batch);
    drop(res);
    assert_eq!(pool.reserved(), 0);

    // 1b. Verify `LIMIT 2 OFFSET 1` across multiple partitions & parallel workers:
    // intermediate partition/worker heaps must retain `limit + offset = 3`
    // candidates and apply `OFFSET 1` strictly once at final emission!
    let mut ow0 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 0);
    let mut ow1 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 1);
    ow0.ingest_tile(
        w0_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict1,
                codes: PrimitiveTile {
                    values: &w0_codes,
                    validity: TileValidity::Mask(&w0_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w0_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("ow0 ingest");
    ow1.ingest_tile(
        w1_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict2,
                codes: PrimitiveTile {
                    values: &w1_codes,
                    validity: TileValidity::Mask(&w1_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w1_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("ow1 ingest");
    let top_k_offset = DistinctTopKSpec {
        limit: 2,
        offset: 1,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let (off_batch, off_res) = merge_workers_parallel(
        q13_spec.clone(),
        vec![ow0, ow1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        Some(top_k_offset),
    )
    .await
    .expect("parallel dict-grouped top-k with offset merge");
    assert_eq!(off_batch.num_rows(), 2);
    let off_keys = off_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8 keys");
    let off_counts = off_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 counts");
    // Skipping rank 0 ("gamma", 4) yields ranks 1..3: ("alpha", 3), (NULL, 3).
    assert_eq!(off_keys.value(0), "alpha");
    assert_eq!(off_counts.value(0), 3);
    assert!(off_keys.is_null(1));
    assert_eq!(off_counts.value(1), 3);
    drop(off_batch);
    drop(off_res);
    assert_eq!(pool.reserved(), 0);

    // 2. Grouped dict-key with riders (`COUNT(*)`, `SUM(i64)`) + `Partial` mode parity.
    let rider_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: vec![
            RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Sum {
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                },
            },
        ],
        output_mode: AggregateOutputMode::Single,
    };
    let w0_rider_vals = [10i64, 20, 30, 40, 50, 60, 70, 80];
    let w1_rider_vals = [1i64, 2, 3, 4, 5, 6, 7];

    let mut rw0 =
        FusedDistinctAggregator::new_for_worker(rider_spec.clone(), Arc::clone(&pool), None, 0);
    let mut rw1 =
        FusedDistinctAggregator::new_for_worker(rider_spec.clone(), Arc::clone(&pool), None, 1);

    rw0.ingest_tile(
        w0_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict1,
                codes: PrimitiveTile {
                    values: &w0_codes,
                    validity: TileValidity::Mask(&w0_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w0_vals,
                validity: TileValidity::AllValid,
            })),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w0_rider_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("rw0 ingest");
    rw1.ingest_tile(
        w1_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict2,
                codes: PrimitiveTile {
                    values: &w1_codes,
                    validity: TileValidity::Mask(&w1_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w1_vals,
                validity: TileValidity::AllValid,
            })),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w1_rider_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("rw1 ingest");

    assert_eq!(rw0.arena_len_bytes(), 0);
    assert_eq!(rw1.arena_len_bytes(), 0);

    let (r_batch, r_res) = merge_workers_parallel(
        rider_spec.clone(),
        vec![rw0, rw1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("parallel dict-grouped riders merge");

    let r_keys = r_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let r_dist = r_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let r_cnt = r_batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count*");
    let r_sum = r_batch
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    let mut by_key: HashMap<Option<String>, (i64, i64, i64)> = HashMap::new();
    for i in 0..r_batch.num_rows() {
        let k = (!r_keys.is_null(i)).then(|| r_keys.value(i).to_owned());
        by_key.insert(k, (r_dist.value(i), r_cnt.value(i), r_sum.value(i)));
    }
    assert_eq!(by_key.len(), 5);
    assert_eq!(by_key[&Some("gamma".to_owned())], (4, 5, 153));
    assert_eq!(by_key[&Some("alpha".to_owned())], (3, 4, 37));
    assert_eq!(by_key[&Some("beta".to_owned())], (1, 1, 30));
    assert_eq!(by_key[&Some("delta".to_owned())], (1, 1, 5));
    assert_eq!(by_key[&None], (3, 4, 163));
    drop(r_batch);
    drop(r_res);
    assert_eq!(pool.reserved(), 0);

    // 3. Mixed dict worker + Arrow fallback worker upgrades seamlessly.
    let mut mw0 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 0);
    let mut mw1 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 1);
    mw0.ingest_tile(
        w0_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict1,
                codes: PrimitiveTile {
                    values: &w0_codes,
                    validity: TileValidity::Mask(&w0_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w0_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("mw0 dict");
    let fallback_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("g", DataType::Utf8, true),
            Field::new("v", DataType::Int64, true),
        ])),
        vec![
            Arc::new(StringArray::from(vec![Some("alpha"), None])),
            Arc::new(Int64Array::from(vec![Some(99), Some(7)])),
        ],
    )
    .expect("fallback rb");
    mw1.ingest_batch(&fallback_rb).expect("mw1 arrow");
    let (m_batch, m_res) = merge_workers_parallel(
        q13_spec.clone(),
        vec![mw0, mw1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        2,
        None,
        None,
    )
    .await
    .expect("mixed worker merge");
    let mk = m_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("mk");
    let mc = m_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("mc");
    let mut m_map: HashMap<Option<String>, i64> = HashMap::new();
    for i in 0..m_batch.num_rows() {
        let k = (!mk.is_null(i)).then(|| mk.value(i).to_owned());
        m_map.insert(k, mc.value(i));
    }
    assert_eq!(m_map[&Some("alpha".to_owned())], 3); // {1, 2, 99}
    assert_eq!(m_map[&None], 2); // {7, 8}
    drop(m_batch);
    drop(m_res);
    assert_eq!(pool.reserved(), 0);

    // 4. Tight OOM pool refuses admission cleanly and settles pool.reserved() == 0.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut oom_agg = FusedDistinctAggregator::new(q13_spec, Arc::clone(&tiny_pool), None);
    let err = oom_agg
        .ingest_tile(
            w0_codes.len(),
            &[
                Some(TileColumn::DictFlatU32 {
                    dict: &dict1,
                    codes: PrimitiveTile {
                        values: &w0_codes,
                        validity: TileValidity::Mask(&w0_valid),
                    },
                }),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &w0_vals,
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect_err("512 B pool must reject dict-grouped distinct stream allocation");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(oom_agg);
    assert_eq!(tiny_pool.reserved(), 0);
}

/// Realistic-scale parity test covering adjacent-pair compaction and
/// direct group-slot counting across all four target shapes:
/// - low-cardinality numeric groups with adjacent runs, dense/sparse/null
///   keys, and non-distinct riders (`Q08`/`Q09` shapes),
/// - dictionary-string groups with cross-dictionary identical strings and
///   forced hash collisions (`Q13` shape),
/// - plain string distinct on both dictionary and non-dictionary inputs
///   (`Q05` shape), and
/// - tight memory-pool cache fallback and clean OOM refusal (`reserved() == 0`).
///
/// # Panics
///
/// Panics if any assertion, batch construction, or test merge fails.
#[tokio::test]
async fn distinct_adjacent_compaction_and_direct_group_slot_counts_parity() {
    use super::super::merge::Int64GroupKey;
    use super::{
        DedupContext, DictCodeRef, DictDistinctPair, DictLocalGroupCounts, DictRegistry,
        IngestBudget, LocalGroupCounts, dedup_dict_partition_counts,
    };
    use crate::oracle::vortex_engine::memory::TrackedReservation;
    use datafusion::arrow::array::Float64Array;
    use std::collections::{HashMap, HashSet};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));

    // ---------------------------------------------------------------------
    // 1. Q08 + Q09 shape: low-cardinality numeric groups (dense 0..64,
    //    sparse 50_000..50_008, negative -42, and NULL) with 4x adjacent
    //    `(group, user)` runs, NULL distinct values, and non-distinct riders.
    // ---------------------------------------------------------------------
    let mut g_vals: Vec<i32> = Vec::with_capacity(48_000);
    let mut g_valid: Vec<bool> = Vec::with_capacity(48_000);
    let mut d_vals: Vec<i64> = Vec::with_capacity(48_000);
    let mut d_valid: Vec<bool> = Vec::with_capacity(48_000);
    let mut r_sum_vals: Vec<i64> = Vec::with_capacity(48_000);
    let mut r_avg_vals: Vec<i32> = Vec::with_capacity(48_000);

    let mut expected_distinct: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
    let mut expected_riders: HashMap<Option<i64>, (i64, i64, i64, i64)> = HashMap::new();

    for idx in 0..12_000usize {
        let group_opt: Option<i32> = match idx % 70 {
            0..=59 => Some(i32::try_from(idx % 60).expect("fits i32")),
            60..=66 => Some(50_000 + i32::try_from(idx % 7).expect("fits i32")),
            67 => Some(-42),
            68 => None,
            _ => Some(99), // all-NULL distinct group below
        };
        let distinct_opt: Option<i64> = if group_opt == Some(99) || idx % 17 == 0 {
            None
        } else {
            Some(i64::try_from((idx * 131) % 2_000).expect("fits i64"))
        };
        let rider_sum = i64::try_from((idx % 11) + 1).expect("fits i64");
        let rider_avg = i32::try_from((idx % 20) + 10).expect("fits i32");

        // Emit 4 consecutive identical `(group, distinct)` rows with varying
        // rider contributions to verify adjacent compaction never drops riders.
        for rep in 0..4i64 {
            g_vals.push(group_opt.unwrap_or(0));
            g_valid.push(group_opt.is_some());
            d_vals.push(distinct_opt.unwrap_or(0));
            d_valid.push(distinct_opt.is_some());
            let s_val = rider_sum + rep;
            let a_val = rider_avg + i32::try_from(rep).expect("fits i32");
            r_sum_vals.push(s_val);
            r_avg_vals.push(a_val);

            let g_key = group_opt.map(i64::from);
            let set = expected_distinct.entry(g_key).or_default();
            if let Some(dv) = distinct_opt {
                set.insert(dv);
            }
            let entry = expected_riders.entry(g_key).or_insert((0, 0, 0, 0));
            entry.0 += 1;
            entry.1 += s_val;
            entry.2 += i64::from(a_val);
            entry.3 += 1;
        }
    }

    // 1a. Q08 riderless fused numeric path (AllValid subset proves zero-scratch
    //     fused loop skips adjacent hashes).
    let q08_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int32)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut q08_all_valid_agg =
        FusedDistinctAggregator::new_for_worker(q08_spec.clone(), Arc::clone(&pool), None, 0);
    let q08_av_rows = 8_000usize;
    let q08_av_g: Vec<i32> = (0..q08_av_rows)
        .map(|i| i32::try_from((i / 4) % 32).expect("fits i32"))
        .collect();
    let q08_av_d: Vec<i64> = (0..q08_av_rows)
        .map(|i| i64::try_from((i / 4) % 500).expect("fits i64"))
        .collect();
    q08_all_valid_agg
        .ingest_tile(
            q08_av_rows,
            &[
                Some(TileColumn::I32(PrimitiveTile {
                    values: &q08_av_g,
                    validity: TileValidity::AllValid,
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &q08_av_d,
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("q08 all-valid ingest");
    // 4x adjacent runs: at most 2_000 surviving pairs => <= 4_000 hashes
    // (far below the uncompacted 16_000 group+value hashes).
    assert!(
        q08_all_valid_agg.hashes_computed() <= 4_000,
        "adjacent compaction must skip hashes on consecutive identical pairs, got {}",
        q08_all_valid_agg.hashes_computed()
    );
    let (q08_av_batch, q08_av_res) = merge_workers_parallel(
        q08_spec.clone(),
        vec![q08_all_valid_agg],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("q08 all-valid merge");
    assert_eq!(q08_av_batch.num_rows(), 32);
    drop(q08_av_batch);
    drop(q08_av_res);
    assert_eq!(pool.reserved(), 0);

    // 1b. Q08 nullable 2-worker parallel merge parity.
    let mid = g_vals.len() / 2;
    let mut q08_w0 =
        FusedDistinctAggregator::new_for_worker(q08_spec.clone(), Arc::clone(&pool), None, 0);
    let mut q08_w1 =
        FusedDistinctAggregator::new_for_worker(q08_spec.clone(), Arc::clone(&pool), None, 1);
    q08_w0
        .ingest_tile(
            mid,
            &[
                Some(TileColumn::I32(PrimitiveTile {
                    values: &g_vals[..mid],
                    validity: TileValidity::Mask(&g_valid[..mid]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &d_vals[..mid],
                    validity: TileValidity::Mask(&d_valid[..mid]),
                })),
            ],
        )
        .expect("q08 w0");
    q08_w1
        .ingest_tile(
            g_vals.len() - mid,
            &[
                Some(TileColumn::I32(PrimitiveTile {
                    values: &g_vals[mid..],
                    validity: TileValidity::Mask(&g_valid[mid..]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &d_vals[mid..],
                    validity: TileValidity::Mask(&d_valid[mid..]),
                })),
            ],
        )
        .expect("q08 w1");
    let (q08_batch, q08_res) = merge_workers_parallel(
        q08_spec,
        vec![q08_w0, q08_w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("q08 nullable merge");
    let q08_keys = q08_batch
        .column(0)
        .as_any()
        .downcast_ref::<Int32Array>()
        .expect("q08 keys");
    let q08_cnts = q08_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("q08 counts");
    assert_eq!(q08_batch.num_rows(), expected_distinct.len());
    for i in 0..q08_batch.num_rows() {
        let k = (!q08_keys.is_null(i)).then(|| i64::from(q08_keys.value(i)));
        let exp = i64::try_from(expected_distinct[&k].len()).expect("fits i64");
        assert_eq!(q08_cnts.value(i), exp, "q08 mismatch for group {k:?}");
    }
    drop(q08_batch);
    drop(q08_res);
    assert_eq!(pool.reserved(), 0);

    // 1c. Q09 shape with COUNT(*), SUM, AVG riders across 2 workers.
    let q09_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int32)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: vec![
            RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Sum {
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                },
            },
            RiderColSpec {
                col_idx: Some(3),
                kind: RiderKind::Avg {
                    input_type: DataType::Int32,
                },
            },
        ],
        output_mode: AggregateOutputMode::Single,
    };
    let mut q09_w0 =
        FusedDistinctAggregator::new_for_worker(q09_spec.clone(), Arc::clone(&pool), None, 0);
    let mut q09_w1 =
        FusedDistinctAggregator::new_for_worker(q09_spec.clone(), Arc::clone(&pool), None, 1);
    q09_w0
        .ingest_tile(
            mid,
            &[
                Some(TileColumn::I32(PrimitiveTile {
                    values: &g_vals[..mid],
                    validity: TileValidity::Mask(&g_valid[..mid]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &d_vals[..mid],
                    validity: TileValidity::Mask(&d_valid[..mid]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &r_sum_vals[..mid],
                    validity: TileValidity::AllValid,
                })),
                Some(TileColumn::I32(PrimitiveTile {
                    values: &r_avg_vals[..mid],
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("q09 w0");
    q09_w1
        .ingest_tile(
            g_vals.len() - mid,
            &[
                Some(TileColumn::I32(PrimitiveTile {
                    values: &g_vals[mid..],
                    validity: TileValidity::Mask(&g_valid[mid..]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &d_vals[mid..],
                    validity: TileValidity::Mask(&d_valid[mid..]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &r_sum_vals[mid..],
                    validity: TileValidity::AllValid,
                })),
                Some(TileColumn::I32(PrimitiveTile {
                    values: &r_avg_vals[mid..],
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("q09 w1");
    let (q09_batch, q09_res) = merge_workers_parallel(
        q09_spec,
        vec![q09_w0, q09_w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("q09 merge");
    let q09_keys = q09_batch
        .column(0)
        .as_any()
        .downcast_ref::<Int32Array>()
        .expect("q09 keys");
    let q09_dist = q09_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("q09 distinct");
    let q09_cnt = q09_batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("q09 count*");
    let q09_sum = q09_batch
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("q09 sum");
    let q09_avg = q09_batch
        .column(4)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("q09 avg");
    assert_eq!(q09_batch.num_rows(), expected_distinct.len());
    for i in 0..q09_batch.num_rows() {
        let k = (!q09_keys.is_null(i)).then(|| i64::from(q09_keys.value(i)));
        let exp_d = i64::try_from(expected_distinct[&k].len()).expect("fits i64");
        let (exp_c, exp_s, exp_avg_sum, exp_avg_cnt) = expected_riders[&k];
        assert_eq!(q09_dist.value(i), exp_d, "q09 distinct mismatch for {k:?}");
        assert_eq!(q09_cnt.value(i), exp_c, "q09 count* mismatch for {k:?}");
        assert_eq!(q09_sum.value(i), exp_s, "q09 sum mismatch for {k:?}");
        let exp_avg = (exp_avg_sum as f64) / (exp_avg_cnt as f64);
        assert!(
            (q09_avg.value(i) - exp_avg).abs() < 1e-9,
            "q09 avg mismatch for {k:?}"
        );
    }
    drop(q09_batch);
    drop(q09_res);
    assert_eq!(pool.reserved(), 0);

    // ---------------------------------------------------------------------
    // 2. Direct LocalGroupCounts<Int64GroupKey> slot-cache verification
    //    (normal pool + tight-pool graceful fallback).
    // ---------------------------------------------------------------------
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    {
        let mut tracked = TrackedReservation::new("test::local_group_counts", &pool);
        let mut lgc = LocalGroupCounts::<Int64GroupKey>::new();
        let keys_cycle = [
            Int64GroupKey(Some(3)),
            Int64GroupKey(Some(100)),
            Int64GroupKey(Some(50_005)),
            Int64GroupKey(Some(-7)),
            Int64GroupKey(None),
        ];
        for _ in 0..50 {
            for &k in &keys_cycle {
                lgc.try_add_one(k, &arena, &hasher, &mut tracked, 0)
                    .expect("try_add_one");
            }
        }
        assert!(
            lgc.direct_slot_hits > 200,
            "expected direct dense/sparse/null slot hits, got {}",
            lgc.direct_slot_hits
        );
        lgc.release_caches();
        let mut emitted: HashMap<Option<i64>, u64> = HashMap::new();
        lgc.emit_into(None, |k, c| {
            emitted.insert(k.0, c);
            Ok(())
        })
        .expect("emit_into");
        assert_eq!(emitted.len(), 5);
        for k in keys_cycle {
            assert_eq!(emitted[&k.0], 50);
        }
        tracked.sync_exact(0).expect("release");
    }
    assert_eq!(pool.reserved(), 0);

    // Tight pool refuses 64 KiB dense array and falls back to FlatTagTable.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024));
    {
        let mut tracked = TrackedReservation::new("test::local_group_counts_tight", &tight_pool);
        let mut lgc = LocalGroupCounts::<Int64GroupKey>::new();
        for round in 0..20 {
            for g in 0..10i64 {
                lgc.try_add_one(Int64GroupKey(Some(g)), &arena, &hasher, &mut tracked, 0)
                    .expect("tight pool fallback must succeed");
            }
            let _ = round;
        }
        assert!(
            lgc.dense_failed,
            "8 KiB pool should refuse 64 KiB dense_slots"
        );
        let mut total = 0u64;
        lgc.emit_into(None, |_k, c| {
            total += c;
            Ok(())
        })
        .expect("emit");
        assert_eq!(total, 200);
        tracked.sync_exact(0).expect("release");
    }
    assert_eq!(tight_pool.reserved(), 0);

    // ---------------------------------------------------------------------
    // 3. Q13 shape: dictionary-string groups with identical strings across
    //    different dictionaries + forced pair_hash collisions + slot cache.
    // ---------------------------------------------------------------------
    let dict_a = make_test_flat_dict(&["alpha", "beta", "gamma", "delta"]);
    let dict_b = make_test_flat_dict(&["gamma", "alpha", "epsilon", "beta"]);
    let mut dict_reg = DictRegistry::for_worker(0);
    let mut reg_res = TrackedReservation::new("test::dict_reg", &pool);
    let mut reg_budget = IngestBudget::new(&mut reg_res, 0);
    let id_a = dict_reg
        .register_flat(&dict_a, &mut reg_budget)
        .expect("reg dict_a");
    let id_b = dict_reg
        .register_flat(&dict_b, &mut reg_budget)
        .expect("reg dict_b");

    // Force identical `pair_hash` across distinct strings and cross-dict
    // equivalents to verify collision safety and exact cross-dict merging.
    let forced_collision_hash: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let mut pairs: Vec<DictDistinctPair<i64>> = Vec::new();
    for v in 0..200i64 {
        // "alpha" in dict_a (code 0) and dict_b (code 1)
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_a, 0),
            v,
            forced_collision_hash,
        ));
        // Adjacent duplicate pair (must be skipped)
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_a, 0),
            v,
            forced_collision_hash,
        ));
        // Overlapping + unique values for "alpha" via dict_b
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_b, 1),
            v + 100,
            forced_collision_hash,
        ));
        // "gamma" in dict_a (code 2) and dict_b (code 0)
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_a, 2),
            v,
            forced_collision_hash,
        ));
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_b, 0),
            v,
            forced_collision_hash,
        ));
        // "beta" in dict_a (code 1)
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_a, 1),
            v % 50,
            forced_collision_hash,
        ));
        // SQL NULL group
        pairs.push(DictDistinctPair::new(
            DictCodeRef::NULL,
            v % 25,
            forced_collision_hash,
        ));
    }

    let ctx = DedupContext {
        arena: &arena,
        hasher: &hasher,
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: PartitionPlan::default_plan(),
        owner_share: test_owner_share(&pool, 1),
        phase_grant: None,
        workers_probe: None,
    };
    let mut dict_counts: HashMap<Option<String>, u64> = HashMap::new();
    let mut scratch = super::PairScratch::new(pairs.len(), ctx.owner_share.bytes());
    dedup_dict_partition_counts(
        &[pairs],
        super::DistinctOwnerFilter::root(ctx.partition_plan.radix_shift()),
        &mut scratch,
        &dict_reg,
        &ctx,
        |k, _h, c| {
            let s = if k.is_null() {
                None
            } else {
                Some(String::from_utf8(dict_reg.get_bytes(k).to_vec()).expect("utf8 dict entry"))
            };
            *dict_counts.entry(s).or_insert(0) += c;
            Ok(())
        },
    )
    .expect("dedup_dict_partition_counts");
    drop(scratch);
    assert_eq!(dict_counts[&Some("alpha".to_owned())], 300); // 0..200 U 100..300
    assert_eq!(dict_counts[&Some("gamma".to_owned())], 200); // 0..200
    assert_eq!(dict_counts[&Some("beta".to_owned())], 50); // 0..50
    assert_eq!(dict_counts[&None], 25); // 0..25

    // Verify DictLocalGroupCounts slot_cache_hits fires directly.
    {
        let mut tracked = TrackedReservation::new("test::dict_local_counts", &pool);
        let mut dlc = DictLocalGroupCounts::new();
        let refs = [
            DictCodeRef::new(id_a, 0), // alpha
            DictCodeRef::new(id_a, 1), // beta
            DictCodeRef::new(id_b, 1), // alpha (different dict!)
            DictCodeRef::new(id_b, 0), // gamma
            DictCodeRef::NULL,
        ];
        for _ in 0..40 {
            for &r in &refs {
                let mut cmp_scratch = super::DictComparisonScratch::new();
                dlc.try_add_one(r, &dict_reg, &hasher, &mut cmp_scratch, &mut tracked, 0)
                    .expect("dlc add");
            }
        }
        assert!(
            dlc.slot_cache_hits > 150,
            "expected DictLocalGroupCounts slot cache hits, got {}",
            dlc.slot_cache_hits
        );
        dlc.release_cache();
        let mut out: HashMap<Option<String>, u64> = HashMap::new();
        dlc.emit_into(None, |k, _h, c| {
            let s = if k.is_null() {
                None
            } else {
                Some(String::from_utf8(dict_reg.get_bytes(k).to_vec()).expect("utf8"))
            };
            out.insert(s, c);
            Ok(())
        })
        .expect("dlc emit");
        assert_eq!(out[&Some("alpha".to_owned())], 80); // 40 from dict_a + 40 from dict_b
        assert_eq!(out[&Some("beta".to_owned())], 40);
        assert_eq!(out[&Some("gamma".to_owned())], 40);
        assert_eq!(out[&None], 40);
        tracked.sync_exact(0).expect("release");
    }
    drop(dict_reg);
    drop(reg_res);
    assert_eq!(pool.reserved(), 0);

    // ---------------------------------------------------------------------
    // 4. Q05 shape: plain string distinct (dictionary + non-dictionary)
    //    with heavy adjacent duplicate runs and NULLs.
    // ---------------------------------------------------------------------
    let q05_spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::Bytes,
            data_type: DataType::Utf8,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut q05_w0 =
        FusedDistinctAggregator::new_for_worker(q05_spec.clone(), Arc::clone(&pool), None, 0);
    let mut q05_w1 =
        FusedDistinctAggregator::new_for_worker(q05_spec.clone(), Arc::clone(&pool), None, 1);

    // Worker 0: dictionary tile with 8x adjacent runs + nulls.
    let mut q05_codes = Vec::with_capacity(4_000);
    let mut q05_valid = Vec::with_capacity(4_000);
    for i in 0..500u32 {
        let code = i % 4;
        let is_valid = i % 10 != 0;
        for _ in 0..8 {
            q05_codes.push(code);
            q05_valid.push(is_valid);
        }
    }
    q05_w0
        .ingest_tile(
            q05_codes.len(),
            &[Some(TileColumn::DictFlatU32 {
                dict: &dict_a,
                codes: PrimitiveTile {
                    values: &q05_codes,
                    validity: TileValidity::Mask(&q05_valid),
                },
            })],
        )
        .expect("q05 dict tile");

    // Worker 1: non-dictionary StringArray with adjacent runs + overlap + unique.
    let mut raw_strings: Vec<Option<&str>> = Vec::with_capacity(1_000);
    for _ in 0..200 {
        raw_strings.push(Some("alpha"));
    }
    for _ in 0..200 {
        raw_strings.push(Some("omega"));
    }
    for _ in 0..200 {
        raw_strings.push(None);
    }
    for _ in 0..200 {
        raw_strings.push(Some("zeta"));
    }
    let q05_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("s", DataType::Utf8, true)])),
        vec![Arc::new(StringArray::from(raw_strings))],
    )
    .expect("q05 rb");
    q05_w1.ingest_batch(&q05_rb).expect("q05 non-dict batch");
    // Adjacent-run compaction on non-dict fallback hashes only 3 strings
    // ("alpha", "omega", "zeta"), not 600.
    assert_eq!(q05_w1.hashes_computed(), 3);

    let (q05_batch, q05_res) = merge_workers_parallel(
        q05_spec,
        vec![q05_w0, q05_w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        2,
        None,
        None,
    )
    .await
    .expect("q05 merge");
    let q05_cnt = q05_batch
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("q05 count");
    // {alpha, beta, gamma, delta} U {alpha, omega, zeta} = 6 distinct strings.
    assert_eq!(q05_cnt.value(0), 6);
    drop(q05_batch);
    drop(q05_res);
    assert_eq!(pool.reserved(), 0);
}

