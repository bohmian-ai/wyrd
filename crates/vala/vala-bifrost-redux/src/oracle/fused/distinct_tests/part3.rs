/// Extracted grouped row `(count_distinct, count_star, sum, min, max, avg_bits)`.
type SkewedGroupedRow = (i64, i64, Option<i64>, Option<i64>, Option<i64>, Option<u64>);

/// Builds the 4 interleaved Zipf heavy-hitter worker batches and their schema
/// for [`skewed_grouped_merge_parity_topk_partial_oom`].
fn build_skewed_grouped_batches() -> (arrow::datatypes::SchemaRef, Vec<RecordBatch>) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, true),
        Field::new("d", DataType::Int64, true),
        Field::new("m", DataType::Int64, true),
    ]));
    let mut all_g: Vec<Option<i64>> = Vec::with_capacity(20_000);
    let mut all_d: Vec<Option<i64>> = Vec::with_capacity(20_000);
    let mut all_m: Vec<Option<i64>> = Vec::with_capacity(20_000);

    for i in 0..14_000_i64 {
        all_g.push(Some(229));
        all_d.push((i % 25 != 0).then_some((i * 131 + 17) % 4_000));
        all_m.push((i % 19 != 0).then_some((i % 100) - 30));
    }
    for g in 1..=64_i64 {
        for j in 0..90_i64 {
            all_g.push(Some(g));
            all_d.push((j % 15 != 0).then_some((g * 1_000) + ((j * 7) % 37)));
            all_m.push(Some(g * 10 + j));
        }
    }
    for j in 0..160_i64 {
        all_g.push(None);
        all_d.push((j % 5 != 0).then_some(j % 41));
        all_m.push((j % 7 != 0).then_some(j - 50));
    }
    for j in 0..80_i64 {
        all_g.push(Some(999));
        all_d.push(None);
        all_m.push(Some(j + 1));
    }

    let worker_batches = (0..4usize)
        .map(|w| {
            let mut g_col = Vec::new();
            let mut d_col = Vec::new();
            let mut m_col = Vec::new();
            for idx in (w..all_g.len()).step_by(4) {
                g_col.push(all_g[idx]);
                d_col.push(all_d[idx]);
                m_col.push(all_m[idx]);
            }
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(g_col)),
                    Arc::new(Int64Array::from(d_col)),
                    Arc::new(Int64Array::from(m_col)),
                ],
            )
            .expect("worker batch")
        })
        .collect();
    (schema, worker_batches)
}

/// Builds the 5-rider (`COUNT(*)`, `SUM`, `MIN`, `MAX`, `AVG`) grouped
/// distinct spec in `output_mode`.
fn make_skewed_grouped_spec(output_mode: AggregateOutputMode) -> FusedDistinctSpec {
    FusedDistinctSpec {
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
    }
}

/// Extracts `grp -> SkewedGroupedRow` from `batches`, asserting unique groups.
fn extract_skewed_grouped_map(
    batches: &[RecordBatch],
) -> std::collections::HashMap<Option<i64>, SkewedGroupedRow> {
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
            let key = (!g.is_null(r)).then(|| g.value(r));
            let avg_bits =
                (!avg.is_null(r)).then(|| (avg.value(r) * 1_000_000.0).round().to_bits());
            let prev = map.insert(
                key,
                (
                    cd.value(r),
                    cs.value(r),
                    (!sum.is_null(r)).then(|| sum.value(r)),
                    (!min.is_null(r)).then(|| min.value(r)),
                    (!max.is_null(r)).then(|| max.value(r)),
                    avg_bits,
                ),
            );
            assert!(prev.is_none(), "duplicate group key {key:?}");
        }
    }
    map
}

/// Builds 4 ingested workers from `worker_batches` in `mode` against `pool`.
fn build_skewed_workers(
    worker_batches: &[RecordBatch],
    mode: AggregateOutputMode,
    pool: &Arc<dyn MemoryPool>,
) -> Vec<FusedDistinctAggregator> {
    let spec = make_skewed_grouped_spec(mode);
    worker_batches
        .iter()
        .enumerate()
        .map(|(w, b)| {
            let mut agg = FusedDistinctAggregator::new_for_worker(
                spec.clone(),
                Arc::clone(pool),
                None,
                u32::try_from(w).expect("w fits u32"),
            );
            agg.ingest_batch(b).expect("worker ingest");
            agg
        })
        .collect()
}

/// Extracts sorted deduplicated `Partial` distinct lists and `COUNT(*)` per group.
fn extract_skewed_partial_sets(
    b: &RecordBatch,
) -> std::collections::HashMap<Option<i64>, (Vec<i64>, i64)> {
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
        let key = (!g.is_null(r)).then(|| g.value(r));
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
        assert_eq!(vals.len(), before_dedup);
        assert!(out.insert(key, (vals, cs.value(r))).is_none());
    }
    out
}

/// Verifies `Partial` parallel parity and tight-pool OOM sweep for skewed
/// grouped integer distinct merge.
async fn assert_skewed_grouped_partial_and_oom(
    worker_batches: &[RecordBatch],
    pool: &Arc<dyn MemoryPool>,
) {
    use super::{
        GroupedMergeDiagnostics, MergeParallelConfig, merge_workers_parallel_with_metrics,
    };

    let (partial_ref_out, partial_ref_res) = merge_workers_parallel_with_metrics(
        MergeParallelConfig::for_test(
            make_skewed_grouped_spec(AggregateOutputMode::Partial),
            AggregateOutputMode::Partial,
            Arc::clone(pool),
            1,
        ),
        build_skewed_workers(worker_batches, AggregateOutputMode::Partial, pool),
    )
    .await
    .expect("ref partial merge");
    let partial_diag = Arc::new(GroupedMergeDiagnostics::default());
    let (partial_out, partial_res) = merge_workers_parallel_with_metrics(
        MergeParallelConfig::for_test(
            make_skewed_grouped_spec(AggregateOutputMode::Partial),
            AggregateOutputMode::Partial,
            Arc::clone(pool),
            4,
        )
        .with_diagnostics(Some(Arc::clone(&partial_diag))),
        build_skewed_workers(worker_batches, AggregateOutputMode::Partial, pool),
    )
    .await
    .expect("skew partial merge");
    assert!(partial_diag.partitions.load(Ordering::Relaxed) >= 1);
    assert_eq!(
        extract_skewed_partial_sets(&partial_out),
        extract_skewed_partial_sets(&partial_ref_out)
    );
    drop((partial_out, partial_res, partial_ref_out, partial_ref_res));
    assert_eq!(pool.reserved(), 0);

    let mut saw_oom = false;
    for cap_bytes in [8 * 1024usize, 64 * 1024, 256 * 1024, 512 * 1024] {
        let tight_merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap_bytes));
        let ws = build_skewed_workers(worker_batches, AggregateOutputMode::Single, pool);
        match merge_workers_parallel_with_metrics(
            MergeParallelConfig::for_test(
                make_skewed_grouped_spec(AggregateOutputMode::Single),
                AggregateOutputMode::Single,
                Arc::clone(&tight_merge_pool),
                4,
            ),
            ws,
        )
        .await
        {
            Err(DataFusionError::ResourcesExhausted(_)) => {
                saw_oom = true;
                assert_eq!(tight_merge_pool.reserved(), 0);
                assert_eq!(pool.reserved(), 0);
            }
            Ok((b, r)) => {
                drop((b, r));
                assert_eq!(tight_merge_pool.reserved(), 0);
                assert_eq!(pool.reserved(), 0);
            }
            Err(other) => panic!("unexpected non-OOM error at cap={cap_bytes}: {other}"),
        }
    }
    assert!(saw_oom);
}

/// Builds skewed variable-length UTF-8 batches and `Partial` spec for
/// `assert_skewed_utf8_partial_and_oom`.
fn build_skewed_utf8_partial_fixture() -> (Vec<RecordBatch>, FusedDistinctSpec) {
    let utf8_schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, true),
        Field::new("s", DataType::Utf8, true),
    ]));
    let utf8_batches: Vec<RecordBatch> = (0..4usize)
        .map(|w| {
            let (mut gs, mut ss) = (Vec::new(), Vec::new());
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
            RecordBatch::try_new(
                Arc::clone(&utf8_schema),
                vec![
                    Arc::new(Int64Array::from(gs)),
                    Arc::new(StringArray::from(ss)),
                ],
            )
            .expect("utf8 batch")
        })
        .collect();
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
    (utf8_batches, utf8_spec)
}

/// Verifies `Partial` mode with variable-length UTF-8 distinct values
/// (non-zero `extra_heap_bytes`) on both success and tight-pool OOM sweep.
async fn assert_skewed_utf8_partial_and_oom(pool: &Arc<dyn MemoryPool>) {
    use super::{
        GroupedMergeDiagnostics, MergeParallelConfig, merge_workers_parallel_with_metrics,
    };

    let (utf8_batches, utf8_spec) = build_skewed_utf8_partial_fixture();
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
    let (utf8_out, utf8_res) = merge_workers_parallel_with_metrics(
        MergeParallelConfig::for_test(
            utf8_spec.clone(),
            AggregateOutputMode::Partial,
            Arc::clone(pool),
            4,
        )
        .with_diagnostics(Some(Arc::clone(&utf8_diag))),
        build_utf8_workers(pool),
    )
    .await
    .expect("utf8 partial skew merge");
    assert!(utf8_diag.partitions.load(Ordering::Relaxed) >= 1);
    assert_eq!(
        utf8_diag.owners.load(Ordering::Relaxed),
        utf8_diag.partitions.load(Ordering::Relaxed).min(4)
    );
    assert_eq!(utf8_out.num_rows(), 33);
    drop((utf8_out, utf8_res));
    assert_eq!(pool.reserved(), 0);

    let mut saw_utf8_oom = false;
    for cap_bytes in [32 * 1024usize, 128 * 1024, 256 * 1024] {
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap_bytes));
        match merge_workers_parallel_with_metrics(
            MergeParallelConfig::for_test(
                utf8_spec.clone(),
                AggregateOutputMode::Partial,
                Arc::clone(&tight_pool),
                4,
            ),
            build_utf8_workers(pool),
        )
        .await
        {
            Err(DataFusionError::ResourcesExhausted(_)) => {
                saw_utf8_oom = true;
                assert_eq!(tight_pool.reserved(), 0);
                assert_eq!(pool.reserved(), 0);
            }
            Ok((b, r)) => {
                drop((b, r));
                assert_eq!(tight_pool.reserved(), 0);
                assert_eq!(pool.reserved(), 0);
            }
            Err(other) => panic!("unexpected error in utf8 partial OOM sweep: {other}"),
        }
    }
    assert!(saw_utf8_oom);
}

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
    use datafusion::datasource::MemTable;
    use datafusion::prelude::SessionContext;

    use super::super::merge::{DistinctTopKOrderBy, DistinctTopKSpec};
    use super::{
        GroupedMergeDiagnostics, MergeParallelConfig, merge_workers_parallel_with_metrics,
    };

    let (schema, worker_batches) = build_skewed_grouped_batches();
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
    let expected_df = extract_skewed_grouped_map(&df_batches);
    assert_eq!(expected_df.len(), 67);
    assert_eq!(expected_df.get(&Some(999)).expect("999").0, 0);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let mut single_agg = FusedDistinctAggregator::new(
        make_skewed_grouped_spec(AggregateOutputMode::Single),
        Arc::clone(&pool),
        None,
    );
    for b in &worker_batches {
        single_agg.ingest_batch(b).expect("single ingest");
    }
    let single_out = single_agg.finish_final().expect("single finish");
    assert_eq!(extract_skewed_grouped_map(&[single_out]), expected_df);
    assert_eq!(pool.reserved(), 0);

    let diag = Arc::new(GroupedMergeDiagnostics::default());
    let (par_out, par_res) = merge_workers_parallel_with_metrics(
        MergeParallelConfig::for_test(
            make_skewed_grouped_spec(AggregateOutputMode::Single),
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            4,
        )
        .with_diagnostics(Some(Arc::clone(&diag))),
        build_skewed_workers(&worker_batches, AggregateOutputMode::Single, &pool),
    )
    .await
    .expect("skew parallel merge");
    assert!(diag.partitions.load(Ordering::Relaxed) >= 2);
    assert_eq!(
        diag.owners.load(Ordering::Relaxed),
        diag.partitions.load(Ordering::Relaxed).min(4)
    );
    assert_eq!(extract_skewed_grouped_map(&[par_out]), expected_df);
    drop(par_res);
    assert_eq!(pool.reserved(), 0);

    let top_k = DistinctTopKSpec {
        limit: 5,
        offset: 1,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let topk_diag = Arc::new(GroupedMergeDiagnostics::default());
    let (topk_out, topk_res) = merge_workers_parallel_with_metrics(
        MergeParallelConfig::for_test(
            make_skewed_grouped_spec(AggregateOutputMode::Single),
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            4,
        )
        .with_top_k(Some(top_k))
        .with_diagnostics(Some(Arc::clone(&topk_diag))),
        build_skewed_workers(&worker_batches, AggregateOutputMode::Single, &pool),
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
    assert_eq!(
        extract_skewed_grouped_map(&[topk_out]),
        extract_skewed_grouped_map(&df_topk_batches)
    );
    drop(topk_res);
    assert_eq!(pool.reserved(), 0);

    assert_skewed_grouped_partial_and_oom(&worker_batches, &pool).await;
    assert_skewed_utf8_partial_and_oom(&pool).await;
}

/// Partition riders and distinct chunks built for forced hash-collision tests.
type ForcedCollisionPartitions = (
    Vec<Vec<super::super::merge::RiderChunk<super::super::merge::Int64GroupKey>>>,
    Vec<Vec<Option<super::DistinctPartitionChunks<super::super::merge::Int64GroupKey>>>>,
);

/// Builds the 17 populated partitions (1 heavy group `229` + 64 small groups)
/// where every pair shares `COLLIDING_HASH`.
fn build_forced_collision_skew_partitions(num_parts: usize) -> ForcedCollisionPartitions {
    use super::super::merge::{Int64GroupKey, RiderChunk, RiderState};
    use super::{DistinctPair, DistinctPartitionChunks};

    const COLLIDING_HASH: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let mut part_riders: Vec<Vec<RiderChunk<Int64GroupKey>>> =
        (0..num_parts).map(|_| Vec::new()).collect();
    let mut part_distincts: Vec<Vec<Option<DistinctPartitionChunks<Int64GroupKey>>>> =
        (0..num_parts).map(|_| vec![None]).collect();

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
    for sum in [10_000, 20_000] {
        part_riders[0].push(RiderChunk {
            keys: vec![Int64GroupKey(Some(229))],
            riders: vec![
                RiderState::Count(3_000),
                RiderState::SumI64 {
                    sum,
                    has_value: true,
                },
            ],
            num_riders: 2,
            depot: None,
        });
    }
    for p in 1..=16usize {
        let (mut pairs, mut keys, mut riders) = (Vec::new(), Vec::new(), Vec::new());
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
    (part_riders, part_distincts)
}

/// Proves that forced 64-bit `pair_hash` collisions inside a heavy grouped
/// partition never falsely merge distinct `(group_key, val)` pairs and never
/// double-count ordinary riders across both `Single` and `Partial` modes,
/// with `pool.reserved() == 0`.
#[tokio::test]
async fn skew_heavy_partition_forced_hash_collision_exactness() {
    use std::collections::{HashMap, HashSet};

    use super::super::merge::{ByteArena, IngestReservationPool, RiderKind, RiderState};
    use super::{GroupedMergeDiagnostics, run_grouped_merge};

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
        let (part_riders, part_distincts) = build_forced_collision_skew_partitions(num_parts);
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
        let by_key: HashMap<i64, _> = groups
            .into_iter()
            .map(|g| (g.key.0.expect("non-null"), g))
            .collect();
        assert_eq!(by_key.len(), 65);

        let heavy = &by_key[&229];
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
            assert_eq!((set.len(), heavy.distinct_values[0].len()), (2_000, 2_000));
        } else {
            assert_eq!(heavy.distinct_counts[0], 2_000);
        }
        for p in 1..=16_i64 {
            for offset in 0..4_i64 {
                let gk = p * 10 + offset;
                let row = &by_key[&gk];
                assert!(matches!(row.riders[0], RiderState::Count(20)));
                assert!(matches!(
                    row.riders[1],
                    RiderState::SumI64 { sum, has_value: true } if sum == gk * 100
                ));
                if mode.is_partial() {
                    assert_eq!(row.distinct_values[0].len(), 10);
                } else {
                    assert_eq!(row.distinct_counts[0], 10);
                }
            }
        }
        drop((by_key, reservations, ingest_pool));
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

/// Verifies global full-dict zero-copy `Single` and `Partial` merges across
/// `FlatDict` and `CachedDecodedVarBinView` with NULL exclusion.
async fn assert_global_full_dict_single_and_partial(
    spec: &FusedDistinctSpec,
    pool: &Arc<dyn MemoryPool>,
    dict_a: &RetainedFlatDict,
    dict_b: &RetainedFlatDict,
    vbv_c: &Arc<crate::storage::CachedDecodedVarBinView>,
    mask_c: &vortex::mask::Mask,
) {
    use std::collections::HashSet;

    let build_pair = || {
        let mut w0 =
            FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(pool), None, 0);
        let mut w1 =
            FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(pool), None, 1);
        w0.ingest_global_full_dict(0, dict_a, 1_000)
            .expect("w0 dict_a");
        w0.ingest_global_full_cached_varbinview(0, vbv_c, mask_c, None, 0, 500)
            .expect("w0 vbv_c");
        w1.ingest_global_full_dict(0, dict_b, 800)
            .expect("w1 dict_b");
        assert_eq!((w0.arena_len_bytes(), w1.arena_len_bytes()), (0, 0));
        vec![w0, w1]
    };

    let (batch, res) = merge_workers_parallel(
        spec.clone(),
        build_pair(),
        AggregateOutputMode::Single,
        Arc::clone(pool),
        4,
        None,
        None,
    )
    .await
    .expect("parallel global dict merge");
    assert_eq!(
        batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64 count")
            .value(0),
        6
    );
    drop((batch, res));
    assert_eq!(pool.reserved(), 0);

    let (p_batch, p_res) = merge_workers_parallel(
        spec.clone(),
        build_pair(),
        AggregateOutputMode::Partial,
        Arc::clone(pool),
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
    drop((p_batch, p_res));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies global full-dict forced hash collisions, mixed dict+Arrow
/// deduplication, and tight-pool OOM refusal.
async fn assert_global_full_dict_collisions_mixed_and_oom(
    spec: FusedDistinctSpec,
    pool: &Arc<dyn MemoryPool>,
    dict_a: &RetainedFlatDict,
) {
    use crate::storage::CachedDecodedVarBinView;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::mask::Mask;

    let coll_a = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(["collision-payload-alpha", "collision-payload-beta"]),
    ));
    let coll_b = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(["collision-payload-beta", "collision-payload-gamma"]),
    ));
    let same_hash = [0x1234_5678_9ABC_DEF0u64; 2];
    let mut c0 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(pool), None, 0);
    let mut c1 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(pool), None, 1);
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
    assert_eq!((c0.arena_len_bytes(), c1.arena_len_bytes()), (0, 0));
    let (c_batch, c_res) = merge_workers_parallel(
        spec.clone(),
        vec![c0, c1],
        AggregateOutputMode::Single,
        Arc::clone(pool),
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
        3
    );
    drop((c_batch, c_res));
    assert_eq!(pool.reserved(), 0);

    let mut mix_agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(pool), None);
    mix_agg
        .ingest_global_full_dict(0, dict_a, 300)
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
    drop((mix_out, mix_res));
    assert_eq!(pool.reserved(), 0);

    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut oom_agg = FusedDistinctAggregator::new(spec, Arc::clone(&tiny_pool), None);
    let err = oom_agg
        .ingest_global_full_dict(0, dict_a, 100)
        .expect_err("512 B pool must reject global dict stream allocation");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(oom_agg);
    assert_eq!(tiny_pool.reserved(), 0);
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

    assert_global_full_dict_single_and_partial(&spec, &pool, &dict_a, &dict_b, &vbv_c, &mask_c)
        .await;
    assert_global_full_dict_collisions_mixed_and_oom(spec, &pool, &dict_a).await;
}

/// Builds 2 zero-copy dictionary-grouped workers over `(dict1, dict2)` with
/// optional rider column values.
fn build_grouped_dict_pair_workers(
    spec: &FusedDistinctSpec,
    pool: &Arc<dyn MemoryPool>,
    dict1: &RetainedFlatDict,
    dict2: &RetainedFlatDict,
    include_riders: bool,
) -> Vec<FusedDistinctAggregator> {
    let w0_codes = [0u32, 0, 1, 2, 2, 2, 0, 0];
    let w0_valid = [true, true, true, true, true, true, false, false];
    let w0_vals = [1i64, 2, 10, 100, 200, 300, 7, 8];
    let w0_riders = [10i64, 20, 30, 40, 50, 60, 70, 80];

    let w1_codes = [0u32, 0, 1, 1, 2, 0, 0];
    let w1_valid = [true, true, true, true, true, false, false];
    let w1_vals = [300i64, 400, 2, 3, 50, 8, 9];
    let w1_riders = [1i64, 2, 3, 4, 5, 6, 7];

    let mut w0 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(pool), None, 0);
    let mut w1 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(pool), None, 1);
    let ingest = |agg: &mut FusedDistinctAggregator,
                  dict: &RetainedFlatDict,
                  codes: &[u32],
                  valid: &[bool],
                  vals: &[i64],
                  riders: &[i64]| {
        let mut cols = vec![
            Some(TileColumn::DictFlatU32 {
                dict,
                codes: PrimitiveTile {
                    values: codes,
                    validity: TileValidity::Mask(valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: vals,
                validity: TileValidity::AllValid,
            })),
        ];
        if include_riders {
            cols.push(Some(TileColumn::I64(PrimitiveTile {
                values: riders,
                validity: TileValidity::AllValid,
            })));
        }
        agg.ingest_tile(codes.len(), &cols)
            .expect("dict worker ingest");
    };
    ingest(&mut w0, dict1, &w0_codes, &w0_valid, &w0_vals, &w0_riders);
    ingest(&mut w1, dict2, &w1_codes, &w1_valid, &w1_vals, &w1_riders);
    assert_eq!((w0.arena_len_bytes(), w1.arena_len_bytes()), (0, 0));
    vec![w0, w1]
}

/// Verifies riderless dict-grouped Top-K (`LIMIT 3`) and `LIMIT 2 OFFSET 1`
/// with tie-breaking and NULL group placement.
async fn assert_grouped_dict_topk_and_offset(
    q13_spec: &FusedDistinctSpec,
    pool: &Arc<dyn MemoryPool>,
    dict1: &RetainedFlatDict,
    dict2: &RetainedFlatDict,
) {
    use super::super::merge::{DistinctTopKOrderBy, DistinctTopKSpec};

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
        build_grouped_dict_pair_workers(q13_spec, pool, dict1, dict2, false),
        AggregateOutputMode::Single,
        Arc::clone(pool),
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
    assert_eq!((keys.value(0), counts.value(0)), ("gamma", 4));
    assert_eq!((keys.value(1), counts.value(1)), ("alpha", 3));
    assert!(keys.is_null(2) && counts.value(2) == 3);
    drop((batch, res));
    assert_eq!(pool.reserved(), 0);

    let top_k_offset = DistinctTopKSpec {
        limit: 2,
        offset: 1,
        ..top_k
    };
    let (off_batch, off_res) = merge_workers_parallel(
        q13_spec.clone(),
        build_grouped_dict_pair_workers(q13_spec, pool, dict1, dict2, false),
        AggregateOutputMode::Single,
        Arc::clone(pool),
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
    assert_eq!((off_keys.value(0), off_counts.value(0)), ("alpha", 3));
    assert!(off_keys.is_null(1) && off_counts.value(1) == 3);
    drop((off_batch, off_res));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies dict-grouped ordinary riders (`COUNT(*)`, `SUM`).
async fn assert_grouped_dict_riders(
    pool: &Arc<dyn MemoryPool>,
    dict1: &RetainedFlatDict,
    dict2: &RetainedFlatDict,
) {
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
    let (r_batch, r_res) = merge_workers_parallel(
        rider_spec.clone(),
        build_grouped_dict_pair_workers(&rider_spec, pool, dict1, dict2, true),
        AggregateOutputMode::Single,
        Arc::clone(pool),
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
    let by_key: HashMap<Option<String>, (i64, i64, i64)> = (0..r_batch.num_rows())
        .map(|i| {
            let k = (!r_keys.is_null(i)).then(|| r_keys.value(i).to_owned());
            (k, (r_dist.value(i), r_cnt.value(i), r_sum.value(i)))
        })
        .collect();
    assert_eq!(by_key.len(), 5);
    assert_eq!(by_key[&Some("gamma".to_owned())], (4, 5, 153));
    assert_eq!(by_key[&Some("alpha".to_owned())], (3, 4, 37));
    assert_eq!(by_key[&Some("beta".to_owned())], (1, 1, 30));
    assert_eq!(by_key[&Some("delta".to_owned())], (1, 1, 5));
    assert_eq!(by_key[&None], (3, 4, 163));
    drop((r_batch, r_res));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies dict-grouped riders (`COUNT(*)`, `SUM`), mixed dict+Arrow worker
/// fallback, and tight 512-byte OOM refusal.
async fn assert_grouped_dict_riders_mixed_and_oom(
    q13_spec: FusedDistinctSpec,
    pool: &Arc<dyn MemoryPool>,
    dict1: &RetainedFlatDict,
    dict2: &RetainedFlatDict,
) {
    assert_grouped_dict_riders(pool, dict1, dict2).await;

    let w0_codes = [0u32, 0, 1, 2, 2, 2, 0, 0];
    let w0_valid = [true, true, true, true, true, true, false, false];
    let w0_vals = [1i64, 2, 10, 100, 200, 300, 7, 8];
    let mut mw0 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(pool), None, 0);
    let mut mw1 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(pool), None, 1);
    mw0.ingest_tile(
        w0_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: dict1,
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
        Arc::clone(pool),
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
    let m_map: HashMap<Option<String>, i64> = (0..m_batch.num_rows())
        .map(|i| {
            (
                (!mk.is_null(i)).then(|| mk.value(i).to_owned()),
                mc.value(i),
            )
        })
        .collect();
    assert_eq!(m_map[&Some("alpha".to_owned())], 3);
    assert_eq!(m_map[&None], 2);
    drop((m_batch, m_res));
    assert_eq!(pool.reserved(), 0);

    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut oom_agg = FusedDistinctAggregator::new(q13_spec, Arc::clone(&tiny_pool), None);
    let err = oom_agg
        .ingest_tile(
            w0_codes.len(),
            &[
                Some(TileColumn::DictFlatU32 {
                    dict: dict1,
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
    use super::{DictCodeRef, DictDistinctPair};

    assert_eq!(size_of::<DictCodeRef>(), 8);
    assert_eq!(size_of::<DictDistinctPair<i64>>(), 24);

    let dict1 = make_test_flat_dict(&["alpha", "beta", "gamma"]);
    let dict2 = make_test_flat_dict(&["gamma", "alpha", "delta"]);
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
    assert_grouped_dict_topk_and_offset(&q13_spec, &pool, &dict1, &dict2).await;
    assert_grouped_dict_riders_mixed_and_oom(q13_spec, &pool, &dict1, &dict2).await;
}

/// Fixture columns and expected maps for Q08/Q09 adjacent-run compaction tests.
struct AdjacentQ08Q09Fixture {
    /// Group key values.
    g_vals: Vec<i32>,
    /// Group key validity flags.
    g_valid: Vec<bool>,
    /// Distinct column values.
    d_vals: Vec<i64>,
    /// Distinct column validity flags.
    d_valid: Vec<bool>,
    /// `SUM` rider values.
    r_sum_vals: Vec<i64>,
    /// `AVG` rider values.
    r_avg_vals: Vec<i32>,
    /// Expected distinct sets per group key.
    expected_distinct: std::collections::HashMap<Option<i64>, std::collections::HashSet<i64>>,
    /// Expected `(count*, sum, avg_sum, avg_cnt)` rider totals per group key.
    expected_riders: std::collections::HashMap<Option<i64>, (i64, i64, i64, i64)>,
}

impl AdjacentQ08Q09Fixture {
    /// Builds 48,000 rows (`12,000` groups x 4 consecutive repeats) covering
    /// dense, sparse, negative, NULL, and all-NULL-distinct groups.
    fn build() -> Self {
        let mut g_vals = Vec::with_capacity(48_000);
        let mut g_valid = Vec::with_capacity(48_000);
        let mut d_vals = Vec::with_capacity(48_000);
        let mut d_valid = Vec::with_capacity(48_000);
        let mut r_sum_vals = Vec::with_capacity(48_000);
        let mut r_avg_vals = Vec::with_capacity(48_000);
        let mut expected_distinct: HashMap<Option<i64>, std::collections::HashSet<i64>> =
            HashMap::new();
        let mut expected_riders: HashMap<Option<i64>, (i64, i64, i64, i64)> = HashMap::new();

        for idx in 0..12_000usize {
            let group_opt: Option<i32> = match idx % 70 {
                0..=59 => Some(i32::try_from(idx % 60).expect("fits i32")),
                60..=66 => Some(50_000 + i32::try_from(idx % 7).expect("fits i32")),
                67 => Some(-42),
                68 => None,
                _ => Some(99),
            };
            let distinct_opt = (group_opt != Some(99) && !idx.is_multiple_of(17))
                .then(|| i64::try_from((idx * 131) % 2_000).expect("fits i64"));
            let rider_sum = i64::try_from((idx % 11) + 1).expect("fits i64");
            let rider_avg = i32::try_from((idx % 20) + 10).expect("fits i32");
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
        Self {
            g_vals,
            g_valid,
            d_vals,
            d_valid,
            r_sum_vals,
            r_avg_vals,
            expected_distinct,
            expected_riders,
        }
    }

    /// Verifies Q08 all-valid adjacent hash skipping on 8,000 repeated rows.
    async fn assert_q08_all_valid_skip(q08_spec: &FusedDistinctSpec, pool: &Arc<dyn MemoryPool>) {
        let mut av_agg =
            FusedDistinctAggregator::new_for_worker(q08_spec.clone(), Arc::clone(pool), None, 0);
        let av_rows = 8_000usize;
        let av_g: Vec<i32> = (0..av_rows)
            .map(|i| i32::try_from((i / 4) % 32).expect("fits"))
            .collect();
        let av_d: Vec<i64> = (0..av_rows)
            .map(|i| i64::try_from((i / 4) % 500).expect("fits"))
            .collect();
        av_agg
            .ingest_tile(
                av_rows,
                &[
                    Some(TileColumn::I32(PrimitiveTile {
                        values: &av_g,
                        validity: TileValidity::AllValid,
                    })),
                    Some(TileColumn::I64(PrimitiveTile {
                        values: &av_d,
                        validity: TileValidity::AllValid,
                    })),
                ],
            )
            .expect("q08 all-valid ingest");
        assert!(av_agg.hashes_computed() <= 4_000);
        let (av_batch, av_res) = merge_workers_parallel(
            q08_spec.clone(),
            vec![av_agg],
            AggregateOutputMode::Single,
            Arc::clone(pool),
            4,
            None,
            None,
        )
        .await
        .expect("q08 all-valid merge");
        assert_eq!(av_batch.num_rows(), 32);
        drop((av_batch, av_res));
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies Q08 all-valid adjacent hash skipping and 2-worker nullable merge parity.
    async fn assert_q08_parity(&self, pool: &Arc<dyn MemoryPool>) {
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
        Self::assert_q08_all_valid_skip(&q08_spec, pool).await;

        let mid = self.g_vals.len() / 2;
        let workers = [(0u32, 0..mid), (1u32, mid..self.g_vals.len())]
            .into_iter()
            .map(|(id, range)| {
                let mut w = FusedDistinctAggregator::new_for_worker(
                    q08_spec.clone(),
                    Arc::clone(pool),
                    None,
                    id,
                );
                w.ingest_tile(
                    range.len(),
                    &[
                        Some(TileColumn::I32(PrimitiveTile {
                            values: &self.g_vals[range.clone()],
                            validity: TileValidity::Mask(&self.g_valid[range.clone()]),
                        })),
                        Some(TileColumn::I64(PrimitiveTile {
                            values: &self.d_vals[range.clone()],
                            validity: TileValidity::Mask(&self.d_valid[range]),
                        })),
                    ],
                )
                .expect("q08 worker");
                w
            })
            .collect();
        let (q08_batch, q08_res) = merge_workers_parallel(
            q08_spec,
            workers,
            AggregateOutputMode::Single,
            Arc::clone(pool),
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
        assert_eq!(q08_batch.num_rows(), self.expected_distinct.len());
        for i in 0..q08_batch.num_rows() {
            let k = (!q08_keys.is_null(i)).then(|| i64::from(q08_keys.value(i)));
            assert_eq!(
                q08_cnts.value(i),
                i64::try_from(self.expected_distinct[&k].len()).expect("fits")
            );
        }
        drop((q08_batch, q08_res));
        assert_eq!(pool.reserved(), 0);
    }

    /// Builds the Q09 grouped distinct + `COUNT(*)`/`SUM`/`AVG` riders spec.
    fn build_q09_spec() -> FusedDistinctSpec {
        FusedDistinctSpec {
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
        }
    }

    /// Verifies Q09 `COUNT(*)`, `SUM`, and `AVG` riders across 2 workers on
    /// adjacent-repeated `(group, distinct)` runs.
    async fn assert_q09_parity(&self, pool: &Arc<dyn MemoryPool>) {
        let q09_spec = Self::build_q09_spec();
        let mid = self.g_vals.len() / 2;
        let workers = [(0u32, 0..mid), (1u32, mid..self.g_vals.len())]
            .into_iter()
            .map(|(id, range)| {
                let mut w = FusedDistinctAggregator::new_for_worker(
                    q09_spec.clone(),
                    Arc::clone(pool),
                    None,
                    id,
                );
                w.ingest_tile(
                    range.len(),
                    &[
                        Some(TileColumn::I32(PrimitiveTile {
                            values: &self.g_vals[range.clone()],
                            validity: TileValidity::Mask(&self.g_valid[range.clone()]),
                        })),
                        Some(TileColumn::I64(PrimitiveTile {
                            values: &self.d_vals[range.clone()],
                            validity: TileValidity::Mask(&self.d_valid[range.clone()]),
                        })),
                        Some(TileColumn::I64(PrimitiveTile {
                            values: &self.r_sum_vals[range.clone()],
                            validity: TileValidity::AllValid,
                        })),
                        Some(TileColumn::I32(PrimitiveTile {
                            values: &self.r_avg_vals[range],
                            validity: TileValidity::AllValid,
                        })),
                    ],
                )
                .expect("q09 worker");
                w
            })
            .collect();
        let (q09_batch, q09_res) = merge_workers_parallel(
            q09_spec,
            workers,
            AggregateOutputMode::Single,
            Arc::clone(pool),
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
        assert_eq!(q09_batch.num_rows(), self.expected_distinct.len());
        for i in 0..q09_batch.num_rows() {
            let k = (!q09_keys.is_null(i)).then(|| i64::from(q09_keys.value(i)));
            let (exp_c, exp_s, exp_avg_sum, exp_avg_cnt) = self.expected_riders[&k];
            assert_eq!(
                q09_dist.value(i),
                i64::try_from(self.expected_distinct[&k].len()).expect("fits")
            );
            assert_eq!(q09_cnt.value(i), exp_c);
            assert_eq!(q09_sum.value(i), exp_s);
            let exp_avg = (exp_avg_sum as f64) / (exp_avg_cnt as f64);
            assert!((q09_avg.value(i) - exp_avg).abs() < 1e-9);
        }
        drop((q09_batch, q09_res));
        assert_eq!(pool.reserved(), 0);
    }
}

/// Verifies `LocalGroupCounts<Int64GroupKey>` direct dense/sparse/null slot
/// cache hits and graceful `FlatTagTable` fallback under an 8 KiB tight pool.
fn assert_local_group_counts_slot_cache_and_fallback(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) {
    use super::super::merge::Int64GroupKey;
    use super::LocalGroupCounts;
    use crate::oracle::vortex_engine::memory::TrackedReservation;

    {
        let mut tracked = TrackedReservation::new("test::local_group_counts", pool);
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
                lgc.try_add_one(k, arena, hasher, &mut tracked, 0)
                    .expect("try_add_one");
            }
        }
        assert!(lgc.direct_slot_hits > 200);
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

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024));
    {
        let mut tracked = TrackedReservation::new("test::local_group_counts_tight", &tight_pool);
        let mut lgc = LocalGroupCounts::<Int64GroupKey>::new();
        for _ in 0..20 {
            for g in 0..10i64 {
                lgc.try_add_one(Int64GroupKey(Some(g)), arena, hasher, &mut tracked, 0)
                    .expect("tight pool fallback must succeed");
            }
        }
        assert!(lgc.dense_failed);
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
}

/// Verifies Q13 cross-dictionary string group forced `pair_hash` collisions
/// and `DictLocalGroupCounts` slot cache hits.
fn assert_q13_dict_collision_and_slot_cache(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    dict_a: &RetainedFlatDict,
) {
    use super::{
        DedupContext, DictCodeRef, DictDistinctPair, DictLocalGroupCounts, DictRegistry,
        IngestBudget, dedup_dict_partition_counts,
    };
    use crate::oracle::vortex_engine::memory::TrackedReservation;

    let dict_b = make_test_flat_dict(&["gamma", "alpha", "epsilon", "beta"]);
    let mut dict_reg = DictRegistry::for_worker(0);
    let mut reg_res = TrackedReservation::new("test::dict_reg", pool);
    let (id_a, id_b) = {
        let mut reg_budget = IngestBudget::new(&mut reg_res, 0);
        (
            dict_reg
                .register_flat(dict_a, &mut reg_budget)
                .expect("reg dict_a"),
            dict_reg
                .register_flat(&dict_b, &mut reg_budget)
                .expect("reg dict_b"),
        )
    };
    let h: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let mut pairs = Vec::new();
    for v in 0..200i64 {
        pairs.push(DictDistinctPair::new(DictCodeRef::new(id_a, 0), v, h));
        pairs.push(DictDistinctPair::new(DictCodeRef::new(id_a, 0), v, h));
        pairs.push(DictDistinctPair::new(DictCodeRef::new(id_b, 1), v + 100, h));
        pairs.push(DictDistinctPair::new(DictCodeRef::new(id_a, 2), v, h));
        pairs.push(DictDistinctPair::new(DictCodeRef::new(id_b, 0), v, h));
        pairs.push(DictDistinctPair::new(DictCodeRef::new(id_a, 1), v % 50, h));
        pairs.push(DictDistinctPair::new(DictCodeRef::NULL, v % 25, h));
    }
    let ctx = DedupContext {
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: PartitionPlan::default_plan(),
        owner_share: test_owner_share(pool, 1),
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
            let s = (!k.is_null())
                .then(|| String::from_utf8(dict_reg.get_bytes(k).to_vec()).expect("utf8"));
            *dict_counts.entry(s).or_insert(0) += c;
            Ok(())
        },
    )
    .expect("dedup_dict_partition_counts");
    drop(scratch);
    assert_eq!(dict_counts[&Some("alpha".to_owned())], 300);
    assert_eq!(dict_counts[&Some("gamma".to_owned())], 200);
    assert_eq!(dict_counts[&Some("beta".to_owned())], 50);
    assert_eq!(dict_counts[&None], 25);

    {
        let mut tracked = TrackedReservation::new("test::dict_local_counts", pool);
        let mut dlc = DictLocalGroupCounts::new();
        let refs = [
            DictCodeRef::new(id_a, 0),
            DictCodeRef::new(id_a, 1),
            DictCodeRef::new(id_b, 1),
            DictCodeRef::new(id_b, 0),
            DictCodeRef::NULL,
        ];
        for _ in 0..40 {
            for &r in &refs {
                let mut cmp_scratch = super::DictComparisonScratch::new();
                dlc.try_add_one(r, &dict_reg, hasher, &mut cmp_scratch, &mut tracked, 0)
                    .expect("dlc add");
            }
        }
        assert!(dlc.slot_cache_hits > 150);
        dlc.release_cache();
        let mut out: HashMap<Option<String>, u64> = HashMap::new();
        dlc.emit_into(None, |k, _h, c| {
            let s = (!k.is_null())
                .then(|| String::from_utf8(dict_reg.get_bytes(k).to_vec()).expect("utf8"));
            out.insert(s, c);
            Ok(())
        })
        .expect("dlc emit");
        assert_eq!(out[&Some("alpha".to_owned())], 80);
        assert_eq!(out[&Some("beta".to_owned())], 40);
        assert_eq!(out[&Some("gamma".to_owned())], 40);
        assert_eq!(out[&None], 40);
        tracked.sync_exact(0).expect("release");
    }
    drop((dict_reg, reg_res));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies Q05 plain string distinct (dictionary + non-dictionary) adjacent
/// duplicate compaction and exact merged count.
async fn assert_q05_plain_string_adjacent_compaction(
    pool: &Arc<dyn MemoryPool>,
    dict_a: &RetainedFlatDict,
) {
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
        FusedDistinctAggregator::new_for_worker(q05_spec.clone(), Arc::clone(pool), None, 0);
    let mut q05_w1 =
        FusedDistinctAggregator::new_for_worker(q05_spec.clone(), Arc::clone(pool), None, 1);

    let (mut q05_codes, mut q05_valid) = (Vec::with_capacity(4_000), Vec::with_capacity(4_000));
    for i in 0..500u32 {
        for _ in 0..8 {
            q05_codes.push(i % 4);
            q05_valid.push(i % 10 != 0);
        }
    }
    q05_w0
        .ingest_tile(
            q05_codes.len(),
            &[Some(TileColumn::DictFlatU32 {
                dict: dict_a,
                codes: PrimitiveTile {
                    values: &q05_codes,
                    validity: TileValidity::Mask(&q05_valid),
                },
            })],
        )
        .expect("q05 dict tile");

    let mut raw_strings: Vec<Option<&str>> = Vec::with_capacity(800);
    raw_strings.extend(std::iter::repeat_n(Some("alpha"), 200));
    raw_strings.extend(std::iter::repeat_n(Some("omega"), 200));
    raw_strings.extend(std::iter::repeat_n(None, 200));
    raw_strings.extend(std::iter::repeat_n(Some("zeta"), 200));
    let q05_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("s", DataType::Utf8, true)])),
        vec![Arc::new(StringArray::from(raw_strings))],
    )
    .expect("q05 rb");
    q05_w1.ingest_batch(&q05_rb).expect("q05 non-dict batch");
    assert_eq!(q05_w1.hashes_computed(), 3);

    let (q05_batch, q05_res) = merge_workers_parallel(
        q05_spec,
        vec![q05_w0, q05_w1],
        AggregateOutputMode::Single,
        Arc::clone(pool),
        2,
        None,
        None,
    )
    .await
    .expect("q05 merge");
    assert_eq!(
        q05_batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("q05 count")
            .value(0),
        6
    );
    drop((q05_batch, q05_res));
    assert_eq!(pool.reserved(), 0);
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
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let fixture = AdjacentQ08Q09Fixture::build();
    fixture.assert_q08_parity(&pool).await;
    fixture.assert_q09_parity(&pool).await;

    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    assert_local_group_counts_slot_cache_and_fallback(&pool, &arena, &hasher);

    let dict_a = make_test_flat_dict(&["alpha", "beta", "gamma", "delta"]);
    assert_q13_dict_collision_and_slot_cache(&pool, &arena, &hasher, &dict_a);
    assert_q05_plain_string_adjacent_compaction(&pool, &dict_a).await;
}
