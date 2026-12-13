use std::sync::Arc;

use arrow::array::{Array as _, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::VarBinViewArray;
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

use super::{
    COMPACT_PARTITION_BLOCK_BYTES, CompactHashRecord, CompactPartitionBlocks, DictGroupAggKind,
    DictTopKSpec, DictValuesSlice,
};
use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
use crate::oracle::fused::spec::AggregateOutputMode;

/// Extracts Top-K candidates from one ingested [`CompactHashBucketTable`]
/// partition and reduces/renders final winners through the live
/// [`reduce_and_emit_compact_top_k_candidates`] pipeline.
fn resolve_single_partition_live(
    table: &mut super::CompactHashBucketTable,
    part_chunks: &[(u32, super::CompactPartitionBlocks)],
    workers: &[super::CompactWorkerRegistry],
    spec: DictTopKSpec,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> datafusion::error::Result<Vec<(Vec<u8>, u64)>> {
    use super::{
        CompactCandidateExtractCtx, CompactEmitOpts, CompactLateReduceCtx,
        reduce_and_emit_compact_top_k_candidates,
    };
    use crate::oracle::fused::memory::FusedReservation;

    let (cands, cands_res) =
        table.extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks,
            workers,
            spec,
            global_floor: None,
            cancel: None,
            pool,
            exec_ctx: None,
            render_metrics: None,
        })?;
    let aggs = [DictGroupAggKind::CountStar];
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let mut out_res = FusedReservation::new("test_live_out", pool);
    let batch = reduce_and_emit_compact_top_k_candidates(
        cands,
        cands_res,
        CompactLateReduceCtx {
            workers,
            opts: &CompactEmitOpts {
                total_null_count: 0,
                has_null_group: false,
                aggs: &aggs,
                top_k: spec,
                output_schema: &schema,
                key_output_type: &DataType::Utf8,
            },
            exec_ctx: None,
            cancel: None,
            pool,
            render_metrics: None,
        },
        &mut out_res,
    )?;
    let keys = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8");
    let counts = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64");
    let rows = (0..batch.num_rows())
        .map(|i| {
            (
                keys.value(i).as_bytes().to_vec(),
                u64::try_from(counts.value(i)).expect("non-negative count"),
            )
        })
        .collect();
    drop(batch);
    drop(out_res);
    Ok(rows)
}

/// Compact fingerprint-count Top-K exactness across multiple dictionary
/// slices and multiple workers with duplicate strings and NULLs.
#[test]
fn compact_fingerprint_top_k_multi_slice_duplicates_exact() {
    use super::{
        CompactCandidateExtractCtx, CompactEmitOpts, CompactFingerprintCollector,
        CompactHashBucketTable, CompactLateReduceCtx, CompactWorkerRegistry,
        compact_candidates_allocated_bytes, reduce_and_emit_compact_top_k_candidates,
    };
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let make_slice = |vals: &[Option<&str>], ctx: &mut vortex::array::ExecutionCtx| {
        let vbv = VarBinViewArray::from_iter_nullable_str(vals.iter().copied());
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), ctx))
            .expect("validity mask");
        DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        }
    };

    // Worker 0 sees slice A and slice B with overlapping keys and NULLs.
    let slice_a = make_slice(
        &[Some("url_a"), Some("url_b"), Some("url_c"), None],
        &mut ctx,
    );
    let slice_b = make_slice(&[Some("url_b"), Some("url_d"), Some("url_a")], &mut ctx);
    // Worker 1 sees slice C with overlapping keys ("url_a", "url_c", "url_e").
    let slice_c = make_slice(&[Some("url_c"), Some("url_e"), Some("url_a")], &mut ctx);

    let aggs = vec![DictGroupAggKind::CountStar];
    let num_parts = 4;

    let mut w0 = CompactFingerprintCollector::new(&aggs, num_parts);
    let mut w0_res = FusedReservation::new("w0", &pool);
    {
        let mut c = SliceCodeCounter::default();
        c.prepare_for_dict(4);
        // url_a: 10, url_b: 7, url_c: 5, NULL: 12
        let codes: Vec<u32> = std::iter::repeat_n(0, 10)
            .chain(std::iter::repeat_n(1, 7))
            .chain(std::iter::repeat_n(2, 5))
            .chain(std::iter::repeat_n(3, 12))
            .collect();
        c.consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume tile");
        w0.consume_live_codes_with_reservation(slice_a, &c, None, Some((&mut w0_res, 0)))
            .expect("w0 slice_a");
    }
    {
        let mut c = SliceCodeCounter::default();
        c.prepare_for_dict(3);
        // url_b: 8, url_d: 15, url_a: 4
        let codes: Vec<u32> = std::iter::repeat_n(0, 8)
            .chain(std::iter::repeat_n(1, 15))
            .chain(std::iter::repeat_n(2, 4))
            .collect();
        c.consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume tile");
        w0.consume_live_codes_with_reservation(slice_b, &c, None, Some((&mut w0_res, 0)))
            .expect("w0 slice_b");
    }

    let mut w1 = CompactFingerprintCollector::new(&aggs, num_parts);
    let mut w1_res = FusedReservation::new("w1", &pool);
    {
        let mut c = SliceCodeCounter::default();
        c.prepare_for_dict(3);
        // url_c: 10, url_e: 15, url_a: 6
        let codes: Vec<u32> = std::iter::repeat_n(0, 10)
            .chain(std::iter::repeat_n(1, 15))
            .chain(std::iter::repeat_n(2, 6))
            .collect();
        c.consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume tile");
        w1.consume_live_codes_with_reservation(slice_c, &c, None, Some((&mut w1_res, 0)))
            .expect("w1 slice_c");
    }

    // Exact totals:
    // url_a = 10 + 4 + 6 = 20
    // url_b = 7 + 8 = 15
    // url_c = 5 + 10 = 15
    // url_d = 15
    // url_e = 15
    // NULL  = 12
    let (reg0, parts0, null0, has_null0) = w0.into_parts();
    let (reg1, parts1, null1, has_null1) = w1.into_parts();
    let registries: Vec<CompactWorkerRegistry> = vec![reg0, reg1];
    let total_nulls = null0 + null1;
    let has_null_group = has_null0 || has_null1;
    assert_eq!(total_nulls, 12);
    assert!(has_null_group);

    let top_k = DictTopKSpec {
        limit: 3,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)), // key ASC NULLS LAST
    };
    let mut table = CompactHashBucketTable::new();
    let mut table_res = FusedReservation::new("merge", &pool);
    let mut all_cands = Vec::new();
    let mut all_cands_res = FusedReservation::new("all_cands", &pool);
    for (p0, p1) in parts0.into_iter().zip(parts1) {
        let mut chunks = Vec::new();
        if !p0.is_empty() {
            chunks.push((0_u32, p0));
        }
        if !p1.is_empty() {
            chunks.push((1_u32, p1));
        }
        if chunks.is_empty() {
            continue;
        }
        table
            .ingest_partition(&chunks, &mut table_res, 0, None)
            .expect("ingest");
        let (mut c, c_res) = table
            .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                part_chunks: &chunks,
                workers: &registries,
                spec: top_k,
                global_floor: None,
                cancel: None,
                pool: &pool,
                exec_ctx: None,
                render_metrics: None,
            })
            .expect("extract");
        all_cands.append(&mut c);
        all_cands_res
            .sync_exact(compact_candidates_allocated_bytes(&all_cands))
            .expect("sync cands");
        drop(c_res);
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let mut out_res = FusedReservation::new("out", &pool);
    let batch = reduce_and_emit_compact_top_k_candidates(
        all_cands,
        all_cands_res,
        CompactLateReduceCtx {
            workers: &registries,
            opts: &CompactEmitOpts {
                total_null_count: total_nulls,
                has_null_group,
                aggs: &aggs,
                top_k,
                output_schema: &schema,
                key_output_type: &DataType::Utf8,
            },
            exec_ctx: None,
            cancel: None,
            pool: &pool,
            render_metrics: None,
        },
        &mut out_res,
    )
    .expect("emit");
    let keys = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8");
    let counts = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64");
    let rows: Vec<(Option<&str>, i64)> = (0..batch.num_rows())
        .map(|i| ((!keys.is_null(i)).then(|| keys.value(i)), counts.value(i)))
        .collect();
    assert_eq!(
        rows,
        vec![
            (Some("url_a"), 20),
            (Some("url_b"), 15),
            (Some("url_c"), 15),
        ]
    );
    drop(batch);
    drop(out_res);
    drop(table);
    drop(table_res);
    drop(w0_res);
    drop(w1_res);
    assert_eq!(pool.reserved(), 0);
}

/// Deliberate 64-bit hash-collision test proving that two distinct strings
/// sharing the exact same 64-bit hash are split by exact byte equality and
/// that the unresolved-bucket upper-bound loop continues across multiple
/// candidate batches until the true Top-K (including key tie-breaking) is
/// mathematically proven exact.
#[test]
fn compact_fingerprint_top_k_deliberate_hash_collision_exact_and_upper_bound_loop() {
    use super::{CompactHashBucketTable, CompactHashRecord, CompactWorkerRegistry, DictRegistry};
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    // Build two dictionary slices containing distinct strings that will be
    // forced onto identical 64-bit hashes.
    let mut dict_vals: Vec<String> = vec![
        "collide_alpha".to_owned(), // code 0
        "collide_beta".to_owned(),  // code 1
        "true_winner".to_owned(),   // code 2
        "collide_aaa".to_owned(),   // code 3
    ];
    // Add 40 pairs of colliding strings (total_count = 60 each, split 30+30)
    // plus one uncollided string "deep_real_winner" (count = 50) to force
    // the upper-bound loop across multiple candidate batches!
    for i in 0..40 {
        dict_vals.push(format!("pair_{i:02}_left"));
        dict_vals.push(format!("pair_{i:02}_right"));
    }
    dict_vals.push("deep_real_winner".to_owned());
    let deep_winner_code = u32::try_from(dict_vals.len() - 1).expect("fits u32");

    let refs: Vec<Option<&str>> = dict_vals.iter().map(|s| Some(s.as_str())).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(refs);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("mask");
    let slice = DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    };
    let mut reg = DictRegistry::default();
    let slot = reg.register(slice);
    let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

    // Case 1: Colliding bucket (total=100: alpha=45 across 2 records, beta=55
    // across 2 records) vs true_winner (80) vs collide_aaa (55).
    let collided_hash: u64 = 0xDEAD_BEEF_0000_0001;
    let chunks_case1 = vec![(
        0_u32,
        CompactPartitionBlocks::from(vec![
            CompactHashRecord {
                hash: collided_hash,
                count: 20,
                dict_slot: slot,
                code: 0, // collide_alpha (+20)
            },
            CompactHashRecord {
                hash: collided_hash,
                count: 25,
                dict_slot: slot,
                code: 0, // collide_alpha (+25 = 45)
            },
            CompactHashRecord {
                hash: collided_hash,
                count: 30,
                dict_slot: slot,
                code: 1, // collide_beta (+30)
            },
            CompactHashRecord {
                hash: collided_hash,
                count: 25,
                dict_slot: slot,
                code: 1, // collide_beta (+25 = 55)
            },
            CompactHashRecord {
                hash: 0xDEAD_BEEF_0000_0002,
                count: 80,
                dict_slot: slot,
                code: 2, // true_winner (80)
            },
            CompactHashRecord {
                hash: 0xDEAD_BEEF_0000_0003,
                count: 55,
                dict_slot: slot,
                code: 3, // collide_aaa (55)
            },
        ]),
    )];

    let mut table = CompactHashBucketTable::new();
    let mut table_res = FusedReservation::new("collision_table", &pool);
    table
        .ingest_partition(&chunks_case1, &mut table_res, 0, None)
        .expect("ingest case1");

    // ASC tie-break: true_winner (80), collide_aaa (55) beats collide_beta (55).
    let asc_winners = resolve_single_partition_live(
        &mut table,
        &chunks_case1,
        &workers,
        DictTopKSpec {
            limit: 2,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        &pool,
    )
    .expect("resolve asc");
    assert_eq!(
        asc_winners
            .iter()
            .map(|(k, c)| (String::from_utf8_lossy(k).into_owned(), *c))
            .collect::<Vec<_>>(),
        vec![
            ("true_winner".to_owned(), 80),
            ("collide_aaa".to_owned(), 55),
        ]
    );

    // DESC tie-break: true_winner (80), collide_beta (55) beats collide_aaa (55).
    let desc_winners = resolve_single_partition_live(
        &mut table,
        &chunks_case1,
        &workers,
        DictTopKSpec {
            limit: 2,
            count_agg_idx: 0,
            key_tie_break: Some((true, false)),
        },
        &pool,
    )
    .expect("resolve desc");
    assert_eq!(
        desc_winners
            .iter()
            .map(|(k, c)| (String::from_utf8_lossy(k).into_owned(), *c))
            .collect::<Vec<_>>(),
        vec![
            ("true_winner".to_owned(), 80),
            ("collide_beta".to_owned(), 55),
        ]
    );

    // Case 2: 40 colliding buckets (each total=60 = 30+30) sit above
    // `deep_real_winner` (count=50). Initial batch size for limit=1 is 32,
    // so batch 1 resolves 32 colliding buckets (all max exact count 30) and
    // MUST continue to batch 2 to discover `deep_real_winner` (50)!
    let mut records_case2 = Vec::new();
    for i in 0..40_u32 {
        let h = 0xCAFE_0000_0000_0000_u64 + u64::from(i);
        let left_code = 4 + i * 2;
        let right_code = left_code + 1;
        records_case2.push(CompactHashRecord {
            hash: h,
            count: 30,
            dict_slot: slot,
            code: left_code,
        });
        records_case2.push(CompactHashRecord {
            hash: h,
            count: 30,
            dict_slot: slot,
            code: right_code,
        });
    }
    records_case2.push(CompactHashRecord {
        hash: 0xCAFE_FFFF_FFFF_FFFF,
        count: 50,
        dict_slot: slot,
        code: deep_winner_code,
    });
    let chunks_case2 = vec![(0_u32, CompactPartitionBlocks::from(records_case2))];
    table
        .ingest_partition(&chunks_case2, &mut table_res, 0, None)
        .expect("ingest case2");
    let deep_winners = resolve_single_partition_live(
        &mut table,
        &chunks_case2,
        &workers,
        DictTopKSpec {
            limit: 1,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        &pool,
    )
    .expect("resolve case2");
    assert_eq!(deep_winners.len(), 1);
    assert_eq!(deep_winners[0].0, b"deep_real_winner");
    assert_eq!(deep_winners[0].1, 50);

    drop(table);
    drop(table_res);
    assert_eq!(pool.reserved(), 0);
}

/// Regression test for `SELECT key, COUNT(key) ... GROUP BY key ORDER BY c DESC LIMIT 10`
/// on `[NULL, 'a']` via the non-dictionary fallback path: NULL-group presence
/// must be tracked independently of `COUNT(key) == 0` so `(NULL, 0)` is
/// preserved alongside `("a", 1)`.
#[test]
fn compact_fingerprint_top_k_fallback_count_same_col_preserves_null_group() {
    use super::{
        CompactCandidateExtractCtx, CompactEmitOpts, CompactFingerprintCollector,
        CompactHashBucketTable, CompactLateReduceCtx, compact_candidates_allocated_bytes,
        reduce_and_emit_compact_top_k_candidates,
    };
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let aggs = vec![DictGroupAggKind::CountSameCol];
    let mut collector = CompactFingerprintCollector::new(&aggs, 4);
    let mut res = FusedReservation::new("fallback_null_count_same_col", &pool);

    let source_field = Arc::new(Field::new("k", DataType::Utf8, true));
    let fallback_col: arrow::array::ArrayRef = Arc::new(StringArray::from(vec![None, Some("a")]));
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: None,
        work_diag: None,
        cancel: None,
    };
    collector
        .consume_fallback_arrow_with_reservation(
            &fallback_col,
            None,
            &flush_ctx,
            Some((&mut res, 0)),
        )
        .expect("consume fallback");
    collector
        .finalize_fallback_into_partitions(&mut res)
        .expect("finalize fallback");

    let (reg, parts, null_cnt, has_null_group) = collector.into_parts();
    assert!(has_null_group, "NULL group must be tracked for COUNT(key)");
    assert_eq!(null_cnt, 0);

    let top_k = DictTopKSpec {
        limit: 10,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let registries = vec![reg];
    let mut table = CompactHashBucketTable::new();
    let mut table_res = FusedReservation::new("merge", &pool);
    let mut all_cands = Vec::new();
    let mut all_cands_res = FusedReservation::new("all_cands", &pool);
    for p in parts {
        if p.is_empty() {
            continue;
        }
        let chunks = vec![(0_u32, p)];
        table
            .ingest_partition(&chunks, &mut table_res, 0, None)
            .expect("ingest");
        let (mut c, c_res) = table
            .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                part_chunks: &chunks,
                workers: &registries,
                spec: top_k,
                global_floor: None,
                cancel: None,
                pool: &pool,
                exec_ctx: None,
                render_metrics: None,
            })
            .expect("extract");
        all_cands.append(&mut c);
        all_cands_res
            .sync_exact(compact_candidates_allocated_bytes(&all_cands))
            .expect("sync cands");
        drop(c_res);
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let mut out_res = FusedReservation::new("out", &pool);
    let batch = reduce_and_emit_compact_top_k_candidates(
        all_cands,
        all_cands_res,
        CompactLateReduceCtx {
            workers: &registries,
            opts: &CompactEmitOpts {
                total_null_count: null_cnt,
                has_null_group,
                aggs: &aggs,
                top_k,
                output_schema: &schema,
                key_output_type: &DataType::Utf8,
            },
            exec_ctx: None,
            cancel: None,
            pool: &pool,
            render_metrics: None,
        },
        &mut out_res,
    )
    .expect("emit");

    let keys = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8");
    let counts = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64");
    let rows: Vec<(Option<&str>, i64)> = (0..batch.num_rows())
        .map(|i| ((!keys.is_null(i)).then(|| keys.value(i)), counts.value(i)))
        .collect();
    assert_eq!(rows, vec![(Some("a"), 1), (None, 0)]);

    drop(batch);
    drop(out_res);
    drop(table);
    drop(table_res);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Tight `MemoryPool` rejection test for the live compact Top-K candidate
/// extraction + late reduction pipeline: proves winner-rendering
/// reservations reject BEFORE allocating an oversized payload and settle to
/// zero reserved bytes on error.
#[test]
fn compact_fingerprint_top_k_tight_pool_rejects_before_allocation_and_settles_to_zero() {
    use super::{CompactHashBucketTable, CompactHashRecord, CompactWorkerRegistry, DictRegistry};
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let big_str = "x".repeat(8 * 1024);
    let vbv = VarBinViewArray::from_iter_nullable_str([Some(big_str.as_str())]);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("mask");
    let mut reg = DictRegistry::default();
    let slot = reg.register(DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    });
    let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

    let ingest_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let mut table = CompactHashBucketTable::new();
    let mut table_res = FusedReservation::new("table", &ingest_pool);
    let chunks = vec![(
        0_u32,
        CompactPartitionBlocks::from(vec![CompactHashRecord {
            hash: 0x1234_5678,
            count: 5,
            dict_slot: slot,
            code: 0,
        }]),
    )];
    table
        .ingest_partition(&chunks, &mut table_res, 0, None)
        .expect("ingest");

    // Tight pool (4 KiB): smaller than the 8 KiB winner key payload, so
    // late survivor rendering MUST return `ResourcesExhausted` BEFORE
    // allocating and release all reservations back to 0.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
    let err = resolve_single_partition_live(
        &mut table,
        &chunks,
        &workers,
        DictTopKSpec {
            limit: 1,
            count_agg_idx: 0,
            key_tie_break: None,
        },
        &tight_pool,
    )
    .expect_err("tight pool must reject oversized rendered winner payload");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got: {err}"
    );
    drop(table);
    drop(table_res);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies that [`CompactFingerprintCollector::consume_live_codes_with_reservation`]
/// pre-sizes partition buffers in one pre-admitted step on a large dictionary
/// flush and settles `pool.reserved()` back to `0` on drop.
#[test]
fn compact_collector_presizes_partitions_on_large_flush() {
    use super::CompactFingerprintCollector;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let num_parts = 8_usize;
    let dict_len = 4_096_usize;

    let strings: Vec<String> = (0..dict_len)
        .map(|i| format!("https://example.test/p/{i}"))
        .collect();
    let refs: Vec<Option<&str>> = strings.iter().map(|s| Some(s.as_str())).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(refs);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("mask");
    let slice = DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    };

    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(dict_len);
    let codes: Vec<u32> = (0..u32::try_from(dict_len).expect("fits u32")).collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume");

    let aggs = vec![DictGroupAggKind::CountStar];
    let mut collector = CompactFingerprintCollector::new(&aggs, num_parts);
    let mut res = FusedReservation::new("presize_test", &pool);
    collector
        .consume_live_codes_with_reservation(slice, &counter, None, Some((&mut res, 0)))
        .expect("flush into collector");

    let (_reg, parts, null_cnt, has_null) = collector.into_parts();
    assert_eq!(null_cnt, 0);
    assert!(!has_null);
    let total: usize = parts.iter().map(CompactPartitionBlocks::len).sum();
    assert_eq!(total, dict_len);
    // Every non-empty partition is backed by fixed-size 64 KiB depot blocks.
    for part in &parts {
        assert!(!part.blocks().is_empty());
        for block in part.blocks() {
            assert_eq!(
                block
                    .capacity()
                    .saturating_mul(size_of::<CompactHashRecord>()),
                COMPACT_PARTITION_BLOCK_BYTES,
                "expected fixed 64 KiB depot block capacity"
            );
        }
    }

    drop(parts);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that multi-slice flushes into [`CompactFingerprintCollector`]
/// store records in fixed-size 64 KiB depot-backed blocks with zero
/// geometric doubling, pre-admit exact growth on `FusedReservation`, and
/// settle `pool.reserved()` back to `0` on drop.
#[test]
fn compact_collector_multi_slice_flush_avoids_speculative_doubling_and_preserves_memory_accounting()
{
    use super::CompactFingerprintCollector;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let num_parts = 8_usize;
    let dict_len = 2_048_usize;
    let num_slices = 8_usize;

    let aggs = vec![DictGroupAggKind::CountStar];
    let mut collector = CompactFingerprintCollector::new(&aggs, num_parts);
    let mut res = FusedReservation::new("multi_slice_presize_test", &pool);

    let codes: Vec<u32> = (0..u32::try_from(dict_len).expect("fits u32")).collect();
    let mut counter = SliceCodeCounter::default();

    for slice_idx in 0..num_slices {
        let strings: Vec<String> = (0..dict_len)
            .map(|i| format!("https://example.test/s{slice_idx}/p/{i}"))
            .collect();
        let refs: Vec<Option<&str>> = strings.iter().map(|s| Some(s.as_str())).collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(refs);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let slice = DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        };

        counter.prepare_for_dict(dict_len);
        counter
            .consume_tile(PrimitiveTile {
                values: &codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume");

        let reg_growth = collector
            .registry_growth_bytes(1)
            .saturating_add(slice.owned_heap_bytes());
        res.sync(collector.allocated_bytes().saturating_add(reg_growth))
            .expect("pre-admit registry growth");
        collector
            .consume_live_codes_with_reservation(slice, &counter, None, Some((&mut res, 0)))
            .expect("multi-slice flush into collector");
        counter.clear_touched();

        assert!(
            res.reserved() >= collector.allocated_bytes(),
            "reservation ({}) must cover allocated_bytes ({}) after slice {slice_idx}",
            res.reserved(),
            collector.allocated_bytes()
        );
    }

    let (_reg, parts, null_cnt, has_null) = collector.into_parts();
    assert_eq!(null_cnt, 0);
    assert!(!has_null);
    let total: usize = parts.iter().map(CompactPartitionBlocks::len).sum();
    assert_eq!(total, dict_len * num_slices);
    for part in &parts {
        assert!(!part.blocks().is_empty());
        for block in part.blocks() {
            assert_eq!(
                block
                    .capacity()
                    .saturating_mul(size_of::<CompactHashRecord>()),
                COMPACT_PARTITION_BLOCK_BYTES,
                "every block must stay at the fixed 64 KiB depot class with zero geometric doubling"
            );
        }
    }

    drop(parts);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies demand-driven growth in [`CompactHashBucketTable::ingest_partition`]:
/// - high-cardinality partitions (2,500 distinct keys) grow strictly by
///   occupied distinct hashes to 4,096 slots,
/// - reusing the table across partitions (`big -> small`) retains capacity
///   with zero additional grows and clears stale buckets cleanly,
/// - tight `MemoryPool` (48 KiB) succeeds on a low-cardinality 2,500-record
///   partition (4 distinct hashes) at 1,024 slots (32 KiB) without
///   over-allocating for duplicate records, and settles to
///   `pool.reserved() == 0` on both success and OOM.
#[test]
fn compact_hash_bucket_table_presizing_avoids_rehashes_and_handles_tight_pool() {
    use super::{
        CompactHashBucketTable, CompactHashRecord, CompactPartitionBlocks, CompactWorkerRegistry,
        DictRegistry,
    };
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let n_keys = 2_500_usize;
    let vals: Vec<String> = (0..n_keys).map(|i| format!("url_{i:05}")).collect();
    let refs: Vec<Option<&str>> = vals.iter().map(|s| Some(s.as_str())).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(refs);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("mask");
    let mut reg = DictRegistry::default();
    let slot = reg.register(DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    });
    let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

    let mut records = Vec::with_capacity(n_keys);
    for i in 0..u32::try_from(n_keys).expect("fits u32") {
        records.push(CompactHashRecord {
            hash: 0xAA00_0000_0000_0000 + u64::from(i).wrapping_mul(0x9E37_79B9),
            count: u64::from(i) + 1,
            dict_slot: slot,
            code: i,
        });
    }
    let big_chunks = vec![(0_u32, CompactPartitionBlocks::from(records))];

    let mut table = CompactHashBucketTable::new();
    let mut res = FusedReservation::new("presize_big", &pool);
    table
        .ingest_partition(&big_chunks, &mut res, 0, None)
        .expect("ingest big");
    assert_eq!(table.slots.len(), 4_096);
    assert_eq!(table.occupied, n_keys);
    assert_eq!(res.reserved(), table.allocated_bytes());
    let grows_after_big = table.grow_count;

    let winners = resolve_single_partition_live(
        &mut table,
        &big_chunks,
        &workers,
        DictTopKSpec {
            limit: 5,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        &pool,
    )
    .expect("resolve big");
    assert_eq!(winners.len(), 5);
    assert_eq!(winners[0].0, b"url_02499");
    assert_eq!(winners[0].1, 2_500);

    // Reuse on a tiny 2-key partition retains capacity and clears stale buckets.
    let small_chunks = vec![(
        0_u32,
        CompactPartitionBlocks::from(vec![
            CompactHashRecord {
                hash: 0x1111,
                count: 7,
                dict_slot: slot,
                code: 0,
            },
            CompactHashRecord {
                hash: 0x2222,
                count: 19,
                dict_slot: slot,
                code: 1,
            },
        ]),
    )];
    table
        .ingest_partition(&small_chunks, &mut res, 0, None)
        .expect("ingest small");
    assert_eq!(table.grow_count, grows_after_big);
    assert_eq!(table.occupied, 2);
    let small_w = resolve_single_partition_live(
        &mut table,
        &small_chunks,
        &workers,
        DictTopKSpec {
            limit: 5,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        &pool,
    )
    .expect("resolve small");
    assert_eq!(small_w.len(), 2);
    assert_eq!(small_w[0].0, b"url_00001");
    assert_eq!(small_w[0].1, 19);
    assert_eq!(small_w[1].0, b"url_00000");
    assert_eq!(small_w[1].1, 7);
    drop(table);
    drop(res);

    // Tight pool (48 KiB): cannot fit 4,096 slots (128 KiB), but CAN fit
    // 1,024 slots (32 KiB) for a low-cardinality partition with 2,500
    // duplicate records pointing at only 4 distinct hashes.
    let tight_ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(48 * 1024));
    let low_card_chunks = vec![(
        0_u32,
        CompactPartitionBlocks::from(
            (0..2_500_u32)
                .map(|i| CompactHashRecord {
                    hash: 0xCC00 + u64::from(i % 4),
                    count: 1,
                    dict_slot: slot,
                    code: i % 4,
                })
                .collect::<Vec<_>>(),
        ),
    )];
    let mut tight_ok_table = CompactHashBucketTable::new();
    let mut tight_ok_res = FusedReservation::new("tight_ok", &tight_ok_pool);
    tight_ok_table
        .ingest_partition(&low_card_chunks, &mut tight_ok_res, 0, None)
        .expect("low-cardinality partition must succeed under 48 KiB pool");
    assert_eq!(tight_ok_table.occupied, 4);
    assert_eq!(tight_ok_table.slots.len(), 1_024);
    drop(tight_ok_table);
    drop(tight_ok_res);
    assert_eq!(tight_ok_pool.reserved(), 0);

    // Too-tiny pool (64 B): fails cleanly with ResourcesExhausted and 0 reserved.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let mut tiny_table = CompactHashBucketTable::new();
    let mut tiny_res = FusedReservation::new("tiny", &tiny_pool);
    let err = tiny_table
        .ingest_partition(&small_chunks, &mut tiny_res, 0, None)
        .expect_err("64-byte pool must reject table allocation");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got: {err}"
    );
    drop(tiny_table);
    drop(tiny_res);
    assert_eq!(tiny_pool.reserved(), 0);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that:
/// 1. High-duplication input across multiple partitions (many repeated
///    records across slices pointing at few distinct hashes) does NOT
///    over-allocate [`CompactHashBucketTable`] slots based on total record
///    count (stays at 1,024 slots instead of scaling with total records).
/// 2. [`CompactFingerprintCollector`] chains fixed-size 64 KiB
///    [`oracle_region_depot`]-backed blocks with zero geometric reallocation
///    (first block's heap buffer address stays stable as additional blocks
///    are chained), parks blocks back to the depot on drop, and reuses those
///    parked blocks on a second run (`pool.reserved() == 0` on both success
///    and tight-pool OOM).
#[test]
fn compact_collector_block_backed_depot_reuse_and_no_oversized_presize() {
    use super::{
        COMPACT_PARTITION_BLOCK_BYTES, CompactFingerprintCollector, CompactHashBucketTable,
        CompactHashRecord, CompactPartitionBlocks,
    };
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::memory::oracle_region_depot;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let aggs = vec![DictGroupAggKind::CountStar];

    // Part 1: High-duplication input across 4 partitions (18 repeated
    // slices x 32 distinct strings = 576 records per slice? Make 20,000
    // records pointing at 32 distinct hashes across 4 partitions = ~5,000
    // records / ~8 distinct hashes per partition). Without pre_size_for_records,
    // CompactHashBucketTable must stay at 1,024 slots instead of 8,192+.
    let distinct_keys = 32_usize;
    let slices_count = 1_000_usize; // 1,000 * 32 = 32,000 total records
    let strings: Vec<String> = (0..distinct_keys)
        .map(|i| format!("https://example.test/dup/{i:03}"))
        .collect();
    let refs: Vec<Option<&str>> = strings.iter().map(|s| Some(s.as_str())).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(refs);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("mask");
    let base_slice = DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    };
    let mut dup_counter = SliceCodeCounter::default();
    dup_counter.prepare_for_dict(distinct_keys);
    let dup_codes: Vec<u32> = (0..u32::try_from(distinct_keys).expect("fits u32")).collect();
    dup_counter
        .consume_tile(PrimitiveTile {
            values: &dup_codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume dup codes");

    let mut dup_collector = CompactFingerprintCollector::new(&aggs, 4);
    let mut dup_res = FusedReservation::new("dup_collector", &pool);
    for _ in 0..slices_count {
        dup_collector
            .consume_live_codes_with_reservation(
                base_slice.clone(),
                &dup_counter,
                None,
                Some((&mut dup_res, 0)),
            )
            .expect("flush dup slice");
    }
    let (dup_reg, dup_parts, _, _) = dup_collector.into_parts();
    let total_dup_records: usize = dup_parts.iter().map(CompactPartitionBlocks::len).sum();
    assert_eq!(total_dup_records, distinct_keys * slices_count);

    let mut table = CompactHashBucketTable::new();
    let mut table_res = FusedReservation::new("dup_table", &pool);
    let dup_workers = vec![dup_reg];
    let mut total_occupied = 0_usize;
    for part in dup_parts {
        if part.is_empty() {
            continue;
        }
        let part_len = part.len();
        assert!(
            part_len > 2_000,
            "expected high-duplication partition with > 2,000 records, got {part_len}"
        );
        let chunks = vec![(0_u32, part)];
        table
            .ingest_partition(&chunks, &mut table_res, 0, None)
            .expect("ingest high-duplication partition");
        assert_eq!(
            table.slots.len(),
            1_024,
            "table must NOT over-allocate slots from total record count ({part_len})"
        );
        total_occupied += table.occupied;
        let winners = resolve_single_partition_live(
            &mut table,
            &chunks,
            &dup_workers,
            DictTopKSpec {
                limit: 4,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            &pool,
        )
        .expect("resolve dup partition");
        assert!(!winners.is_empty());
        for (_, cnt) in &winners {
            assert_eq!(*cnt, u64::try_from(slices_count).expect("fits u64"));
        }
        drop(chunks);
    }
    assert_eq!(total_occupied, distinct_keys);
    drop(table);
    drop(table_res);
    drop(dup_workers);
    drop(dup_res);
    assert_eq!(pool.reserved(), 0);

    // Part 2: Verify block chaining with ZERO geometric reallocation and
    // depot block reuse across two consecutive runs.
    // 1 partition with 6,000 records => ceil(6,000 / 2,731) = 3 blocks of 64 KiB.
    let dict_len = 6_000_usize;
    let big_strings: Vec<String> = (0..dict_len)
        .map(|i| format!("https://example.test/chain/{i:05}"))
        .collect();
    let big_refs: Vec<Option<&str>> = big_strings.iter().map(|s| Some(s.as_str())).collect();
    let big_vbv = VarBinViewArray::from_iter_nullable_str(big_refs);
    let big_val = big_vbv
        .validity()
        .and_then(|v| v.execute_mask(big_vbv.len(), &mut ctx))
        .expect("mask");
    let big_slice = DictValuesSlice::VarBinView {
        values: big_vbv,
        validity: big_val,
    };
    let mut big_counter = SliceCodeCounter::default();
    big_counter.prepare_for_dict(dict_len);
    let big_codes: Vec<u32> = (0..u32::try_from(dict_len).expect("fits u32")).collect();
    big_counter
        .consume_tile(PrimitiveTile {
            values: &big_codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume big codes");

    // Run 1: chain 3 fixed-size 64 KiB blocks, verify zero reallocation on
    // block 0 when additional blocks are appended, then drop to park blocks.
    let mut run1 = CompactFingerprintCollector::new(&aggs, 1);
    let mut run1_res = FusedReservation::new("depot_run1", &pool);
    run1.consume_live_codes_with_reservation(
        big_slice.clone(),
        &big_counter,
        None,
        Some((&mut run1_res, 0)),
    )
    .expect("run 1 flush");
    assert_eq!(run1.partitions[0].blocks().len(), 3);
    let first_block_ptr = run1.partitions[0].blocks()[0].as_ptr();
    // Flush a second slice into the same collector and confirm block 0 was
    // NEVER reallocated or moved.
    run1.consume_live_codes_with_reservation(
        big_slice.clone(),
        &big_counter,
        None,
        Some((&mut run1_res, 0)),
    )
    .expect("run 1 second flush");
    assert_eq!(
        run1.partitions[0].blocks()[0].as_ptr(),
        first_block_ptr,
        "first block must never reallocate when chaining additional blocks"
    );
    let run1_blocks = run1.partitions[0].blocks().len();
    assert!(run1_blocks >= 5);
    for block in run1.partitions[0].blocks() {
        assert_eq!(
            block
                .capacity()
                .saturating_mul(size_of::<CompactHashRecord>()),
            COMPACT_PARTITION_BLOCK_BYTES
        );
    }
    let (_reg1, parts1, _, _) = run1.into_parts();
    drop(parts1); // parks all blocks back into oracle_region_depot()
    drop(run1_res);
    assert_eq!(pool.reserved(), 0);

    // Run 2: acquiring 3 blocks must hit oracle_region_depot() parked blocks.
    let depot = oracle_region_depot();
    let takes_before = depot.takes();
    let mut run2 = CompactFingerprintCollector::new(&aggs, 1);
    let mut run2_res = FusedReservation::new("depot_run2", &pool);
    run2.consume_live_codes_with_reservation(
        big_slice.clone(),
        &big_counter,
        None,
        Some((&mut run2_res, 0)),
    )
    .expect("run 2 flush");
    let takes_after = depot.takes();
    assert!(
        takes_after.saturating_sub(takes_before) >= 3,
        "expected >= 3 depot reuse hits on second run, got {} (before={takes_before}, after={takes_after})",
        takes_after.saturating_sub(takes_before)
    );
    let (_reg2, parts2, _, _) = run2.into_parts();
    drop(parts2);
    drop(run2_res);
    assert_eq!(pool.reserved(), 0);

    // Part 3: Tight-pool OOM rejects BEFORE leasing a second 64 KiB block
    // and settles `tight_pool.reserved() == 0`.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
        COMPACT_PARTITION_BLOCK_BYTES + 16 * 1024,
    ));
    let mut oom_collector = CompactFingerprintCollector::new(&aggs, 1);
    let mut oom_res = FusedReservation::new("depot_oom", &tight_pool);
    let err = oom_collector
        .consume_live_codes_with_reservation(big_slice, &big_counter, None, Some((&mut oom_res, 0)))
        .expect_err("tight pool allowing only 1 block must reject 3-block flush");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got: {err}"
    );
    drop(oom_collector);
    drop(oom_res);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies that [`CompactHashBucketTable::extract_top_k_candidates_with_ctx`]
/// reuses `resolve_scratch` across partitions without extra allocations and
/// releases all scratch reservations on tight-pool OOM.
#[test]
fn compact_candidate_extraction_reuses_scratch_and_settles_on_oom() {
    use super::{
        CompactCandidateExtractCtx, CompactHashBucketTable, CompactHashRecord,
        CompactPartitionBlocks, CompactWorkerRegistry, DictRegistry,
    };
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let n_keys = 512_usize;
    let strings: Vec<String> = (0..n_keys).map(|i| format!("reuse_key_{i:04}")).collect();
    let refs: Vec<Option<&str>> = strings.iter().map(|s| Some(s.as_str())).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(refs);
    let val = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("mask");
    let mut reg = DictRegistry::default();
    let slot = reg.register(DictValuesSlice::VarBinView {
        values: vbv,
        validity: val,
    });
    let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

    let records: Vec<CompactHashRecord> = (0..u32::try_from(n_keys).expect("fits u32"))
        .map(|i| CompactHashRecord {
            hash: 0x4200_0000_0000_0000_u64.wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9)),
            count: u64::from(i) + 1,
            dict_slot: slot,
            code: i,
        })
        .collect();
    let chunks = vec![(0_u32, CompactPartitionBlocks::from(records))];

    let mut table = CompactHashBucketTable::new();
    let mut table_res = FusedReservation::new("scratch_reuse_tbl", &pool);
    table
        .ingest_partition(&chunks, &mut table_res, 0, None)
        .expect("ingest");
    let spec = DictTopKSpec {
        limit: 10,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };

    let (c1, r1) = table
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: &chunks,
            workers: &workers,
            spec,
            global_floor: None,
            cancel: None,
            pool: &pool,
            exec_ctx: None,
            render_metrics: None,
        })
        .expect("extract 1");
    assert_eq!(c1.len(), 10);
    let allocs_after_first = table.resolve_scratch.alloc_count;
    assert!(allocs_after_first > 0);
    drop(c1);
    drop(r1);

    let (c2, r2) = table
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: &chunks,
            workers: &workers,
            spec,
            global_floor: None,
            cancel: None,
            pool: &pool,
            exec_ctx: None,
            render_metrics: None,
        })
        .expect("extract 2");
    assert_eq!(c2.len(), 10);
    assert_eq!(
        table.resolve_scratch.alloc_count, allocs_after_first,
        "reusing table across extractions must not reallocate scratch"
    );
    drop(c2);
    drop(r2);

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
    let err = table
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: &chunks,
            workers: &workers,
            spec,
            global_floor: None,
            cancel: None,
            pool: &tight_pool,
            exec_ctx: None,
            render_metrics: None,
        })
        .err()
        .expect("128-byte pool must reject candidate extraction");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_pool.reserved(), 0);

    drop(table);
    drop(table_res);
    assert_eq!(pool.reserved(), 0);
}

/// Deterministic realistic-scale test covering:
/// 1. Derived-key (`REGEXP_REPLACE` host extraction) + `AVG(LENGTH)` +
///    `COUNT(*)` + `MIN(str)` with [`DictHavingCountFloor`] and
///    [`DictTopKSpec`]: verifies exact parity of surviving groups,
///    proves deferred extremum materialization runs ONLY for surviving
///    groups (not pruned low-count groups), verifies `Partial` mode does
///    not prune groups, and checks `pool.reserved() == 0`.
/// 2. [`CompactHashBucketTable`] two-stage demand-driven growth on a
///    50,000-distinct-key partition (`grow_count <= 3` instead of 8+
///    repeated 2x rehashes, 0 additional grows when reused on a second
///    partition), while keeping low-cardinality high-duplication partitions
///    at 1,024 slots under a tight 48 KiB pool with `pool.reserved() == 0`.
#[test]
fn dict_group_having_top_k_defers_extremum_materialization_and_compact_table_avoids_early_grows() {
    use std::collections::HashMap;

    use super::{
        CompactHashBucketTable, CompactHashRecord, CompactPartitionBlocks, CompactWorkerRegistry,
        DictGroupAccumulator, DictGroupAggKind, DictHavingCountFloor, DictRegistry, DictTopKSpec,
        DictValuesSlice, LengthMetric,
    };
    use crate::oracle::fused::dictionary::DictWorkDiagnosticCounts;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::memory::FusedReservation;
    use arrow::array::{Float64Array, Int64Array, StringArray};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::functions::regex::regexp_replace;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
    use datafusion::scalar::ScalarValue;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));

    // --- Part 1: Derived-key + AVG(LENGTH) + COUNT(*) + MIN(referer) with HAVING floor ---
    // Build 500 distinct hosts:
    // - 10 hot hosts with 200 rows each across 2 URLs per host (count = 200)
    // - 490 cold hosts with 5 rows each across 1 URL per host (count = 5)
    let num_hot = 10_usize;
    let num_cold = 490_usize;
    let mut dict_strings: Vec<String> = Vec::with_capacity(num_hot * 2 + num_cold);
    let mut row_codes: Vec<u32> = Vec::new();
    let mut expected: HashMap<String, (i64, u64, String)> = HashMap::new();

    for h in 0..num_hot {
        let host = format!("hot{h:03}.example");
        let u1 = format!("http://www.{host}/a/path_{h:03}");
        let u2 = format!("https://{host}/z/longer_path_{h:03}_extra");
        let c1 = u32::try_from(dict_strings.len()).expect("fits u32");
        dict_strings.push(u1.clone());
        let c2 = u32::try_from(dict_strings.len()).expect("fits u32");
        dict_strings.push(u2.clone());
        for _ in 0..100_usize {
            row_codes.push(c1);
            row_codes.push(c2);
        }
        let len_sum = (u1.chars().count() as u64) * 100 + (u2.chars().count() as u64) * 100;
        let min_ref = if u1 < u2 { u1 } else { u2 };
        expected.insert(host, (200, len_sum, min_ref));
    }
    for c_idx in 0..num_cold {
        let host = format!("cold{c_idx:04}.test");
        let u = format!("https://{host}/item/{c_idx:04}");
        let code = u32::try_from(dict_strings.len()).expect("fits u32");
        dict_strings.push(u.clone());
        for _ in 0..5_usize {
            row_codes.push(code);
        }
        expected.insert(host, (5, (u.chars().count() as u64) * 5, u));
    }

    let dict_refs: Vec<Option<&str>> = dict_strings.iter().map(|s| Some(s.as_str())).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(dict_refs);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("mask");
    let dict_slice = DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    };

    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(dict_strings.len());
    counter
        .consume_tile(PrimitiveTile {
            values: &row_codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume tile");

    let source_field = Arc::new(arrow::datatypes::Field::new(
        "referer",
        DataType::Utf8,
        true,
    ));
    let key_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        regexp_replace(),
        vec![
            Arc::new(Column::new("referer", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                "^https?://(?:www\\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some("\\1".to_owned())))),
        ],
        Arc::new(arrow::datatypes::Field::new("k", DataType::Utf8, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));

    let aggs = vec![
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::CharLength,
        },
        DictGroupAggKind::CountStar,
        DictGroupAggKind::MinSameCol {
            data_type: DataType::Utf8,
        },
    ];
    let out_schema = Arc::new(Schema::new(vec![
        arrow::datatypes::Field::new("k", DataType::Utf8, true),
        arrow::datatypes::Field::new("avg_len", DataType::Float64, true),
        arrow::datatypes::Field::new("cnt", DataType::Int64, false),
        arrow::datatypes::Field::new("min_ref", DataType::Utf8, true),
    ]));

    let mut acc = DictGroupAccumulator::new(&aggs);
    acc.consume_live_codes(
        dict_slice,
        &counter,
        &source_field,
        Some(&key_expr),
        None,
        None,
    )
    .expect("consume_live_codes");
    assert_eq!(acc.len(), num_hot + num_cold);

    // Emit with HAVING COUNT(*) >= 100: only the 10 hot groups survive,
    // and deferred extremum materializations must equal exactly 10 (not 500).
    let metrics_having = ExecutionPlanMetricsSet::new();
    let diag_having = DictWorkDiagnosticCounts {
        code_domain_rows: MetricBuilder::new(&metrics_having).counter("cd", 0),
        deferred_materializations: MetricBuilder::new(&metrics_having).counter("dm", 0),
        full_string_fallback_rows: MetricBuilder::new(&metrics_having).counter("fs", 0),
    };
    let mut out_res = FusedReservation::new("having_out", &pool);
    let batch_having = acc
        .emit_batch_with_reservation(
            &super::EmitBatchOpts {
                output_schema: &out_schema,
                key_output_type: &DataType::Utf8,
                output_mode: AggregateOutputMode::Single,
                top_k: None,
                having_count_floor: Some(DictHavingCountFloor {
                    count_agg_idx: 1,
                    min_count: 100,
                }),
                work_diag: Some(&diag_having),
            },
            Some(&pool),
            Some((&mut out_res, 0)),
        )
        .expect("emit with HAVING floor");
    assert_eq!(batch_having.num_rows(), num_hot);
    assert_eq!(
        diag_having.deferred_materializations.value(),
        num_hot,
        "HAVING floor must defer and skip extremum materialization for all 490 pruned groups"
    );
    let keys = batch_having
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let avgs = batch_having
        .column(1)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("avgs");
    let cnts = batch_having
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnts");
    let mins = batch_having
        .column(3)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("mins");
    for row in 0..batch_having.num_rows() {
        let k = keys.value(row);
        let (exp_cnt, exp_len_sum, exp_min) = expected.get(k).expect("expected host");
        assert_eq!(cnts.value(row), *exp_cnt);
        let exp_avg = (*exp_len_sum as f64) / (*exp_cnt as f64);
        assert!((avgs.value(row) - exp_avg).abs() < 1e-9);
        assert_eq!(mins.value(row), exp_min.as_str());
    }
    drop(batch_having);
    drop(out_res);

    // Emit with HAVING COUNT(*) >= 100 AND Top-K limit = 4: only 4 extrema resolved.
    let metrics_tk = ExecutionPlanMetricsSet::new();
    let diag_tk = DictWorkDiagnosticCounts {
        code_domain_rows: MetricBuilder::new(&metrics_tk).counter("cd", 0),
        deferred_materializations: MetricBuilder::new(&metrics_tk).counter("dm", 0),
        full_string_fallback_rows: MetricBuilder::new(&metrics_tk).counter("fs", 0),
    };
    let mut tk_res = FusedReservation::new("having_topk_out", &pool);
    let batch_tk = acc
        .emit_batch_with_reservation(
            &super::EmitBatchOpts {
                output_schema: &out_schema,
                key_output_type: &DataType::Utf8,
                output_mode: AggregateOutputMode::Final,
                top_k: Some(DictTopKSpec {
                    limit: 4,
                    count_agg_idx: 1,
                    key_tie_break: Some((false, false)),
                }),
                having_count_floor: Some(DictHavingCountFloor {
                    count_agg_idx: 1,
                    min_count: 100,
                }),
                work_diag: Some(&diag_tk),
            },
            Some(&pool),
            Some((&mut tk_res, 0)),
        )
        .expect("emit with HAVING + Top-K");
    assert_eq!(batch_tk.num_rows(), 4);
    assert_eq!(diag_tk.deferred_materializations.value(), 4);
    drop(batch_tk);
    drop(tk_res);

    // Partial mode must ignore HAVING floor and emit all 500 groups.
    let partial_schema = Arc::new(Schema::new(vec![
        arrow::datatypes::Field::new("k", DataType::Utf8, true),
        arrow::datatypes::Field::new("avg_cnt", DataType::UInt64, true),
        arrow::datatypes::Field::new("avg_sum", DataType::Float64, true),
        arrow::datatypes::Field::new("cnt", DataType::Int64, false),
        arrow::datatypes::Field::new("min_ref", DataType::Utf8, true),
    ]));
    let batch_partial = acc
        .emit_batch_with_reservation(
            &super::EmitBatchOpts {
                output_schema: &partial_schema,
                key_output_type: &DataType::Utf8,
                output_mode: AggregateOutputMode::Partial,
                top_k: None,
                having_count_floor: Some(DictHavingCountFloor {
                    count_agg_idx: 1,
                    min_count: 100,
                }),
                work_diag: None,
            },
            Some(&pool),
            None,
        )
        .expect("partial emit");
    assert_eq!(batch_partial.num_rows(), num_hot + num_cold);
    drop(batch_partial);
    drop(acc);

    // --- Part 2: CompactHashBucketTable avoids repeated early grows ---
    let high_card = 50_000_usize;
    let hc_vals: Vec<String> = (0..high_card)
        .map(|i| format!("https://u.test/{i:06}"))
        .collect();
    let hc_refs: Vec<Option<&str>> = hc_vals.iter().map(|s| Some(s.as_str())).collect();
    let hc_vbv = VarBinViewArray::from_iter_nullable_str(hc_refs);
    let hc_val = hc_vbv
        .validity()
        .and_then(|v| v.execute_mask(hc_vbv.len(), &mut ctx))
        .expect("mask");
    let mut hc_reg = DictRegistry::default();
    let hc_slot = hc_reg.register(DictValuesSlice::VarBinView {
        values: hc_vbv,
        validity: hc_val,
    });
    let hc_workers = vec![CompactWorkerRegistry::from_registry_for_test(hc_reg)];

    let hc_records: Vec<CompactHashRecord> = (0..u32::try_from(high_card).expect("fits u32"))
        .map(|i| CompactHashRecord {
            hash: 0x5500_0000_0000_0000_u64.wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9)),
            count: u64::from(i) + 1,
            dict_slot: hc_slot,
            code: i,
        })
        .collect();
    let hc_chunks = vec![(0_u32, CompactPartitionBlocks::from(hc_records))];

    let mut hc_table = CompactHashBucketTable::new();
    let mut hc_res = FusedReservation::new("hc_table", &pool);
    hc_table
        .ingest_partition(&hc_chunks, &mut hc_res, 0, None)
        .expect("ingest high-cardinality partition");
    assert_eq!(hc_table.occupied, high_card);
    assert!(
        hc_table.grow_count <= 3,
        "expected <= 3 grows (1024 -> 16384 -> 131072) on 50k distinct keys, got {}",
        hc_table.grow_count
    );
    let grows_after_first = hc_table.grow_count;
    let hc_winners = resolve_single_partition_live(
        &mut hc_table,
        &hc_chunks,
        &hc_workers,
        DictTopKSpec {
            limit: 5,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        &pool,
    )
    .expect("resolve hc top-k");
    assert_eq!(hc_winners.len(), 5);
    assert_eq!(hc_winners[0].1, high_card as u64);

    // Reuse on a second 50,000-key partition retains capacity with ZERO additional grows.
    hc_table
        .ingest_partition(&hc_chunks, &mut hc_res, 0, None)
        .expect("ingest second high-cardinality partition");
    assert_eq!(hc_table.grow_count, grows_after_first);
    assert_eq!(hc_table.occupied, high_card);
    drop(hc_table);
    drop(hc_res);
    assert_eq!(pool.reserved(), 0);

    // Low-cardinality high-duplication partition under a tight 48 KiB pool
    // stays at 1,024 slots (32 KiB) and settles `tight_pool.reserved() == 0`.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(48 * 1024));
    let dup_records: Vec<CompactHashRecord> = (0..5_000_u32)
        .map(|i| CompactHashRecord {
            hash: 0xDD00 + u64::from(i % 6),
            count: 1,
            dict_slot: hc_slot,
            code: i % 6,
        })
        .collect();
    let dup_chunks = vec![(0_u32, CompactPartitionBlocks::from(dup_records))];
    let mut tight_table = CompactHashBucketTable::new();
    let mut tight_res = FusedReservation::new("tight_dup", &tight_pool);
    tight_table
        .ingest_partition(&dup_chunks, &mut tight_res, 0, None)
        .expect("low-cardinality duplicate partition must succeed under 48 KiB pool");
    assert_eq!(tight_table.occupied, 6);
    assert_eq!(tight_table.slots.len(), 1_024);
    drop(tight_table);
    drop(tight_res);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Realistic-scale test verifying O(1) generation-stamped clearing on
/// [`CompactHashBucketTable`]:
///
/// 1. `size_of::<CompactHashBucket>() == 32` is preserved with `generation: u32`
///    and packed `(first_worker_idx: u16, contrib_count: u16)`.
/// 2. Across multiple disjoint radix partitions (including a large 20,000-key
///    partition followed by smaller partitions with lower counts),
///    [`CompactHashBucketTable::clear_retain_capacity`] advances
///    `current_gen` with ZERO `slots.fill(...)` calls, and stale higher-count
///    buckets from earlier generations never leak into `occupied` or
///    [`CompactHashBucketTable::extract_top_k_candidates_with_ctx`].
/// 3. On `u32::MAX -> 1` generation wraparound, `clear_retain_capacity`
///    falls back to zero-filling `slots` once and prevents stale `u32::MAX`
///    buckets from leaking into the wrapped generation.
/// 4. Under a tight `MemoryPool` smaller than the initial 32 KiB slot table,
///    `ingest_partition` rejects cleanly with `ResourcesExhausted` and
///    `tight_pool.reserved() == 0`.
#[test]
fn compact_hash_bucket_table_generation_clear_skips_memset_and_handles_wraparound() {
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::{
        CompactHashBucket, CompactHashBucketTable, CompactHashRecord, CompactPartitionBlocks,
        CompactWorkerRegistry, DictRegistry, DictTopKSpec, DictValuesSlice,
    };
    use crate::oracle::fused::memory::FusedReservation;

    assert_eq!(size_of::<CompactHashBucket>(), 32);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();

    // Build a 25,000-entry dictionary covering all partitions.
    let total_dict = 25_000_usize;
    let dict_vals: Vec<String> = (0..total_dict)
        .map(|i| format!("https://gen-clear.test/p/{i:06}"))
        .collect();
    let dict_refs: Vec<Option<&str>> = dict_vals.iter().map(|s| Some(s.as_str())).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(dict_refs);
    let val = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("mask");
    let mut reg = DictRegistry::default();
    let dict_slot = reg.register(DictValuesSlice::VarBinView {
        values: vbv,
        validity: val,
    });
    let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

    let make_partition = |start: u32, len: u32, base_count: u64| {
        let recs: Vec<CompactHashRecord> = (start..start + len)
            .map(|i| CompactHashRecord {
                hash: 0x7100_0000_0000_0000_u64
                    .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
                count: base_count + u64::from(i - start) + 1,
                dict_slot,
                code: i,
            })
            .collect();
        vec![(0_u32, CompactPartitionBlocks::from(recs))]
    };

    let mut table = CompactHashBucketTable::new();
    let mut res = FusedReservation::new("gen_clear_table", &pool);
    assert_eq!(table.current_gen, 1);
    assert_eq!(table.clear_full_fills, 0);

    // Clearing an already-empty table is a no-op (does not advance gen or fill).
    table.clear_retain_capacity();
    assert_eq!(table.current_gen, 1);
    assert_eq!(table.clear_full_fills, 0);

    // Partition 0: 20,000 distinct keys with very large counts (1_000_001..=1_020_000).
    // Grows slots to 32,768.
    let p0 = make_partition(0, 20_000, 1_000_000);
    table
        .ingest_partition(&p0, &mut res, 0, None)
        .expect("ingest p0");
    assert_eq!(table.occupied, 20_000);
    assert_eq!(table.current_gen, 1);
    assert_eq!(table.clear_full_fills, 0);
    let retained_slots = table.slots.len();
    assert!(retained_slots >= 32_768);
    let grows_after_p0 = table.grow_count;

    let spec = DictTopKSpec {
        limit: 5,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let w0 =
        resolve_single_partition_live(&mut table, &p0, &workers, spec, &pool).expect("resolve p0");
    assert_eq!(w0.len(), 5);
    assert_eq!(w0[0].1, 1_020_000);
    assert_eq!(w0[0].0, dict_vals[19_999].as_bytes());

    // Partitions 1..=4: disjoint smaller partitions with MUCH lower counts.
    // Every clear must advance `current_gen` in O(1) with ZERO full fills,
    // retain `slots.len()`, and never leak stale high-count buckets from p0.
    let followups: [(u32, u32, u64); 4] = [
        (20_000, 500, 100),
        (20_500, 2_000, 50),
        (22_500, 100, 10),
        (22_600, 1_500, 5),
    ];
    for (idx, &(start, len, base_count)) in followups.iter().enumerate() {
        let part = make_partition(start, len, base_count);
        table
            .ingest_partition(&part, &mut res, 0, None)
            .expect("ingest followup partition");
        assert_eq!(table.occupied, len as usize);
        assert_eq!(table.slots.len(), retained_slots);
        assert_eq!(table.grow_count, grows_after_p0);
        assert_eq!(
            table.current_gen,
            u32::try_from(idx + 2).expect("small gen")
        );
        assert_eq!(
            table.clear_full_fills, 0,
            "generation clear must skip full slot memset on normal partitions"
        );

        let winners = resolve_single_partition_live(&mut table, &part, &workers, spec, &pool)
            .expect("resolve followup partition");
        assert_eq!(winners.len(), 5);
        let expected_top_count = base_count + u64::from(len);
        let expected_top_code = (start + len - 1) as usize;
        assert_eq!(winners[0].1, expected_top_count);
        assert_eq!(winners[0].0, dict_vals[expected_top_code].as_bytes());
    }

    // Verify `u32::MAX -> 1` wraparound fallback clears all stale slots cleanly.
    table.clear_retain_capacity();
    table.current_gen = u32::MAX;
    let p_max = make_partition(24_100, 400, 9_000_000);
    table
        .ingest_partition(&p_max, &mut res, 0, None)
        .expect("ingest at gen u32::MAX");
    assert_eq!(table.occupied, 400);
    assert_eq!(table.current_gen, u32::MAX);
    assert_eq!(table.clear_full_fills, 0);

    // Next partition triggers wraparound (`u32::MAX -> 0 -> 1` + full fill).
    let p_wrap = make_partition(24_500, 200, 1);
    table
        .ingest_partition(&p_wrap, &mut res, 0, None)
        .expect("ingest after u32::MAX wraparound");
    assert_eq!(table.occupied, 200);
    assert_eq!(table.current_gen, 1);
    assert_eq!(
        table.clear_full_fills, 1,
        "u32::MAX wraparound must fall back to exactly one full slot clear"
    );
    let w_wrap = resolve_single_partition_live(&mut table, &p_wrap, &workers, spec, &pool)
        .expect("resolve after wraparound");
    assert_eq!(w_wrap.len(), 5);
    assert_eq!(w_wrap[0].1, 201);
    assert_eq!(w_wrap[0].0, dict_vals[24_699].as_bytes());

    drop(table);
    drop(res);
    assert_eq!(pool.reserved(), 0);

    // Tight-pool OOM: 16 KiB pool rejects the initial 32 KiB slot table
    // cleanly and settles `tight_pool.reserved() == 0`.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024));
    let mut oom_table = CompactHashBucketTable::new();
    let mut oom_res = FusedReservation::new("gen_clear_oom", &tight_pool);
    let oom_err = oom_table
        .ingest_partition(&p_wrap, &mut oom_res, 0, None)
        .expect_err("16 KiB pool must reject 32 KiB CompactHashBucketTable");
    assert!(
        matches!(oom_err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {oom_err:?}"
    );
    drop(oom_table);
    drop(oom_res);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Realistic-scale test verifying pre-sized bounded [`CompactHashBucketTable`]
/// zero-relocation ingest, O(1) generation-stamped reuse across warm repeated
/// partitions, and bounded overflow subdivision with exact aggregate counts.
#[test]
fn presized_compact_hash_table_zero_relocation_and_overflow() {
    use std::collections::HashMap;

    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::{
        CompactBoundedIngestStatus, CompactHashBucket, CompactHashBucketTable, CompactHashRecord,
        CompactHashSubSplit, CompactPartitionBlocks, CompactWorkerRegistry, DictRegistry,
        DictTopKSpec, DictValuesSlice,
    };
    use crate::oracle::fused::memory::FusedReservation;

    assert_eq!(size_of::<CompactHashBucket>(), 32);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    // --- Part 1: 65,536 unique keys with 131,072 pre-sized bounded buckets ---
    let unique_keys = 65_536_usize;
    let expected_bucket_cap = 131_072_usize;
    let expected_storage_bytes = 4_194_304_usize;

    let mut table = CompactHashBucketTable::new();
    let mut res = FusedReservation::new("bounded_presized_table", &pool);
    table
        .reserve_bounded(unique_keys, &mut res, 0)
        .expect("reserve bounded table for 65,536 unique keys");

    assert_eq!(table.bucket_capacity(), expected_bucket_cap);
    assert_eq!(table.bucket_storage_bytes(), expected_storage_bytes);
    assert_eq!(table.allocated_bytes(), expected_storage_bytes);
    assert_eq!(res.reserved(), expected_storage_bytes);
    assert_eq!(table.ingest_table_growths(), 0);
    assert_eq!(table.relocated_live_buckets(), 0);
    assert_eq!(table.partition_clear_slot_writes(), 0);
    assert_eq!(table.overflow_subdivisions(), 0);

    // Separate upfront reservation from ingest counters.
    table.reset_counters();
    assert_eq!(table.table_allocation_bytes(), 0);
    let initial_slots_ptr = table.slots.as_ptr();

    // Build 3 partitions of 65,536 unique keys each (2 records per key =
    // 131,072 records per partition) to exercise cold ingest + warm reuse.
    for part_idx in 0_u64..3 {
        let hash_seed = 0x1000_0000_0000_0000_u64.wrapping_add(part_idx << 48);
        let mut records = Vec::with_capacity(unique_keys * 2);
        let mut expected_total_sum = 0_u64;
        for i in 0..u32::try_from(unique_keys).expect("fits u32") {
            let h = hash_seed.wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let c1 = u64::from(i) + 1 + part_idx;
            let c2 = (u64::from(i) % 17) + 3;
            expected_total_sum = expected_total_sum.saturating_add(c1).saturating_add(c2);
            records.push(CompactHashRecord {
                hash: h,
                count: c1,
                dict_slot: 0,
                code: i,
            });
            records.push(CompactHashRecord {
                hash: h,
                count: c2,
                dict_slot: 0,
                code: i,
            });
        }
        let chunks = vec![(0_u32, CompactPartitionBlocks::from(records))];

        // Warm reserve_bounded on repeated partitions must be a zero-alloc no-op.
        table
            .reserve_bounded(unique_keys, &mut res, 0)
            .expect("warm reserve_bounded");

        let status = table
            .try_ingest_partition_bounded(&chunks, CompactHashSubSplit::default(), None)
            .expect("bounded ingest partition");
        assert_eq!(
            status,
            CompactBoundedIngestStatus::Complete {
                folded_records: unique_keys * 2,
            }
        );
        assert_eq!(table.occupied(), unique_keys);

        let c = table.counters();
        assert_eq!(c.bucket_capacity, expected_bucket_cap);
        assert_eq!(c.bucket_storage_bytes, expected_storage_bytes);
        assert_eq!(c.ingest_table_growths, 0);
        assert_eq!(c.relocated_live_buckets, 0);
        assert_eq!(c.partition_clear_slot_writes, 0);
        assert_eq!(c.overflow_subdivisions, 0);
        assert_eq!(c.table_allocation_bytes, 0);
        assert_eq!(table.slots.as_ptr(), initial_slots_ptr);
        assert_eq!(res.reserved(), expected_storage_bytes);

        let mut observed_keys = 0_usize;
        let mut observed_sum = 0_u64;
        table.for_each_live_bucket(|_, total_count| {
            observed_keys += 1;
            observed_sum = observed_sum.saturating_add(total_count);
        });
        assert_eq!(observed_keys, unique_keys);
        assert_eq!(observed_sum, expected_total_sum);
    }

    drop(table);
    drop(res);
    assert_eq!(pool.reserved(), 0);

    // --- Part 2: Forced-overflow fixture with bounded subdivision ---
    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let overflow_unique_keys = 4_096_usize;
    let dict_vals: Vec<String> = (0..overflow_unique_keys)
        .map(|i| format!("https://overflow.test/k/{i:05}"))
        .collect();
    let dict_refs: Vec<Option<&str>> = dict_vals.iter().map(|s| Some(s.as_str())).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(dict_refs);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("mask");
    let mut reg = DictRegistry::default();
    let dict_slot = reg.register(DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    });
    let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

    // Build multi-record partition across 2 chunks (3 records per unique key).
    let mut expected_by_hash: HashMap<u64, u64> = HashMap::with_capacity(overflow_unique_keys);
    let mut expected_by_key: Vec<(Vec<u8>, u64)> = Vec::with_capacity(overflow_unique_keys);
    let mut chunk_a = Vec::with_capacity(overflow_unique_keys * 2);
    let mut chunk_b = Vec::with_capacity(overflow_unique_keys);
    for i in 0..u32::try_from(overflow_unique_keys).expect("fits u32") {
        let h = 0x5500_0000_0000_0000_u64
            .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let c1 = u64::from(i) * 3 + 1;
        let c2 = (u64::from(i) % 29) + 5;
        let c3 = (u64::from(i) % 13) + 2;
        let total = c1 + c2 + c3;
        expected_by_hash.insert(h, total);
        expected_by_key.push((dict_vals[i as usize].as_bytes().to_vec(), total));
        chunk_a.push(CompactHashRecord {
            hash: h,
            count: c1,
            dict_slot,
            code: i,
        });
        chunk_a.push(CompactHashRecord {
            hash: h,
            count: c2,
            dict_slot,
            code: i,
        });
        chunk_b.push(CompactHashRecord {
            hash: h,
            count: c3,
            dict_slot,
            code: i,
        });
    }
    let overflow_chunks = vec![
        (0_u32, CompactPartitionBlocks::from(chunk_a)),
        (0_u32, CompactPartitionBlocks::from(chunk_b)),
    ];

    // Reserve a deliberately small bounded table (256 expected keys -> 512
    // buckets, 70% load limit = 358 << 4,096 unique keys).
    let mut overflow_table = CompactHashBucketTable::new();
    let mut overflow_res = FusedReservation::new("bounded_overflow_table", &pool);
    overflow_table
        .reserve_bounded(256, &mut overflow_res, 0)
        .expect("reserve small bounded table");
    assert_eq!(overflow_table.bucket_capacity(), 512);
    assert_eq!(overflow_table.bucket_storage_bytes(), 512 * 32);
    overflow_table.reset_counters();
    let overflow_slots_ptr = overflow_table.slots.as_ptr();

    // Direct bounded ingest must return an explicit Overflowed signal with
    // zero growth and zero relocation.
    let direct_status = overflow_table
        .try_ingest_partition_bounded(&overflow_chunks, CompactHashSubSplit::default(), None)
        .expect("direct bounded ingest");
    assert!(
        matches!(direct_status, CompactBoundedIngestStatus::Overflowed { .. }),
        "expected explicit Overflowed signal, got {direct_status:?}"
    );
    assert_eq!(overflow_table.ingest_table_growths(), 0);
    assert_eq!(overflow_table.relocated_live_buckets(), 0);
    assert_eq!(overflow_table.table_allocation_bytes(), 0);
    assert_eq!(overflow_table.bucket_capacity(), 512);

    // Full bounded fold with automatic overflow subdivision must visit
    // every unique key in exactly one leaf and produce 100% exact counts
    // and Top-K winners without ever growing or relocating the table.
    let top_k_spec = DictTopKSpec {
        limit: 10,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let mut observed_by_hash: HashMap<u64, u64> = HashMap::with_capacity(overflow_unique_keys);
    let mut leaf_count = 0_usize;
    let mut merged_winners: Vec<(Vec<u8>, u64)> = Vec::new();
    overflow_table
        .fold_partition_bounded(&overflow_chunks, None, |leaf_table, _split| {
            leaf_count += 1;
            leaf_table.for_each_live_bucket(|h, cnt| {
                let prev = observed_by_hash.insert(h, cnt);
                assert!(
                    prev.is_none(),
                    "hash {h:#x} must not appear in more than one leaf sub-partition"
                );
            });
            let mut leaf_winners = resolve_single_partition_live(
                leaf_table,
                &overflow_chunks,
                &workers,
                top_k_spec,
                &pool,
            )?;
            merged_winners.append(&mut leaf_winners);
            Ok(())
        })
        .expect("fold_partition_bounded");

    let oc = overflow_table.counters();
    assert!(
        oc.overflow_subdivisions > 0,
        "forced-overflow fixture must trigger bounded subdivision"
    );
    assert!(leaf_count > 1, "expected multiple subdivided leaves");
    assert_eq!(oc.ingest_table_growths, 0);
    assert_eq!(oc.relocated_live_buckets, 0);
    assert_eq!(oc.partition_clear_slot_writes, 0);
    assert_eq!(oc.table_allocation_bytes, 0);
    assert_eq!(oc.bucket_capacity, 512);
    assert_eq!(oc.bucket_storage_bytes, 512 * 32);
    assert_eq!(overflow_table.slots.as_ptr(), overflow_slots_ptr);

    assert_eq!(observed_by_hash.len(), overflow_unique_keys);
    assert_eq!(observed_by_hash, expected_by_hash);

    // Verify exact Top-10 winners across subdivided leaves.
    expected_by_key.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    expected_by_key.truncate(10);
    merged_winners.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    merged_winners.truncate(10);
    assert_eq!(merged_winners.len(), 10);
    for ((got_key, got_cnt), (exp_key, exp_cnt)) in merged_winners.iter().zip(&expected_by_key) {
        assert_eq!(got_key, exp_key);
        assert_eq!(got_cnt, exp_cnt);
    }

    drop(merged_winners);
    drop(overflow_table);
    drop(overflow_res);

    // --- Part 3: Cold production ingest_partition -> live extract/reduce -> repeated partition ---
    // Regression test verifying generation alignment on cold first ingest
    // (< 700 keys) and zero stale leakage on repeated lower-count partitions.
    let mut cold_table = CompactHashBucketTable::new();
    let mut cold_res = FusedReservation::new("cold_prod_table", &pool);
    let cold_p0_recs: Vec<CompactHashRecord> = (0_u32..200)
        .map(|i| CompactHashRecord {
            hash: 0x3300_0000_0000_0000_u64
                .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
            count: 50_000 + u64::from(i),
            dict_slot,
            code: i,
        })
        .collect();
    let cold_p0 = vec![(0_u32, CompactPartitionBlocks::from(cold_p0_recs))];
    cold_table
        .ingest_partition(&cold_p0, &mut cold_res, 0, None)
        .expect("cold ingest_partition");
    assert_eq!(cold_table.occupied(), 200);
    assert_eq!(cold_table.current_gen, 1);
    assert_eq!(cold_table.ingest_table_growths(), 0);
    assert_eq!(cold_table.relocated_live_buckets(), 0);
    assert_eq!(cold_table.partition_clear_slot_writes(), 0);

    let cold_w0 =
        resolve_single_partition_live(&mut cold_table, &cold_p0, &workers, top_k_spec, &pool)
            .expect("cold live resolve");
    assert_eq!(cold_w0.len(), 10);
    assert_eq!(cold_w0[0].1, 50_199);
    assert_eq!(cold_w0[0].0, dict_vals[199].as_bytes());

    // Repeated partition with much lower counts must reuse slots with zero
    // allocations, zero slot writes, and zero stale gen-1 leakage.
    cold_table.reset_counters();
    let cold_slots_ptr = cold_table.slots.as_ptr();
    let cold_p1_recs: Vec<CompactHashRecord> = (200_u32..320)
        .map(|i| CompactHashRecord {
            hash: 0x3300_0000_0000_0000_u64
                .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
            count: u64::from(i - 200) + 1,
            dict_slot,
            code: i,
        })
        .collect();
    let cold_p1 = vec![(0_u32, CompactPartitionBlocks::from(cold_p1_recs))];
    cold_table
        .ingest_partition(&cold_p1, &mut cold_res, 0, None)
        .expect("repeated ingest_partition");
    assert_eq!(cold_table.occupied(), 120);
    assert_eq!(cold_table.current_gen, 2);
    assert_eq!(cold_table.table_allocation_bytes(), 0);
    assert_eq!(cold_table.partition_clear_slot_writes(), 0);
    assert_eq!(cold_table.ingest_table_growths(), 0);
    assert_eq!(cold_table.relocated_live_buckets(), 0);
    assert_eq!(cold_table.slots.as_ptr(), cold_slots_ptr);

    let cold_w1 =
        resolve_single_partition_live(&mut cold_table, &cold_p1, &workers, top_k_spec, &pool)
            .expect("repeated live resolve");
    assert_eq!(cold_w1.len(), 10);
    assert_eq!(cold_w1[0].1, 120);
    assert_eq!(cold_w1[0].0, dict_vals[319].as_bytes());
    drop(cold_table);
    drop(cold_res);

    // --- Part 4: Production ingest_partition + live candidate extraction overflow routing ---
    // Exercises the exact production call sequence (ingest_partition ->
    // extract_top_k_candidates_with_ctx -> reduce_and_emit_compact_top_k_candidates)
    // when bounded capacity is smaller than unique keys, verifying
    // automatic subdivision and 100% exact Top-10 winners.
    let mut prod_overflow_table = CompactHashBucketTable::new();
    let mut prod_overflow_res = FusedReservation::new("prod_overflow_table", &pool);
    prod_overflow_table
        .reserve_bounded(256, &mut prod_overflow_res, 0)
        .expect("reserve small bounded table for production overflow");
    prod_overflow_table.reset_counters();
    let prod_slots_ptr = prod_overflow_table.slots.as_ptr();

    prod_overflow_table
        .ingest_partition(&overflow_chunks, &mut prod_overflow_res, 0, None)
        .expect("production ingest_partition records overflow without growing");
    assert!(prod_overflow_table.overflowed);
    assert_eq!(prod_overflow_table.ingest_table_growths(), 0);
    assert_eq!(prod_overflow_table.relocated_live_buckets(), 0);
    assert_eq!(prod_overflow_table.table_allocation_bytes(), 0);

    let prod_winners = resolve_single_partition_live(
        &mut prod_overflow_table,
        &overflow_chunks,
        &workers,
        top_k_spec,
        &pool,
    )
    .expect("production live resolve with bounded overflow subdivision");
    assert!(!prod_overflow_table.overflowed);
    assert!(prod_overflow_table.overflow_subdivisions() > 0);
    assert_eq!(prod_overflow_table.ingest_table_growths(), 0);
    assert_eq!(prod_overflow_table.relocated_live_buckets(), 0);
    assert_eq!(prod_overflow_table.partition_clear_slot_writes(), 0);
    assert_eq!(prod_overflow_table.table_allocation_bytes(), 0);
    assert_eq!(prod_overflow_table.bucket_capacity(), 512);
    assert_eq!(prod_overflow_table.slots.as_ptr(), prod_slots_ptr);
    assert_eq!(prod_winners.len(), 10);
    for ((got_key, got_cnt), (exp_key, exp_cnt)) in prod_winners.iter().zip(&expected_by_key) {
        assert_eq!(got_key, exp_key);
        assert_eq!(got_cnt, exp_cnt);
    }

    drop(prod_overflow_table);
    drop(prod_overflow_res);

    // --- Part 5: Deterministic pool-refusal fallback regression ---
    // When a larger partition releases a prior `prev_cap > 1024` buffer and
    // pool headroom drops below `prev_cap`, capacity retry must strictly
    // decrease past `prev_cap` down to 1,024 slots (or return
    // `ResourcesExhausted` cleanly when even 1,024 slots cannot fit).
    let tight_fallback_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(192 * 1024));
    let mut fb_table = CompactHashBucketTable::new();
    let mut fb_res = FusedReservation::new("fallback_tight_table", &tight_fallback_pool);
    let p_2500_recs: Vec<CompactHashRecord> = (0_u32..2_500)
        .map(|i| CompactHashRecord {
            hash: 0x6100_0000_0000_0000_u64
                .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
            count: u64::from(i) + 1,
            dict_slot,
            code: i,
        })
        .collect();
    let p_2500 = vec![(0_u32, CompactPartitionBlocks::from(p_2500_recs))];
    fb_table
        .ingest_partition(&p_2500, &mut fb_res, 0, None)
        .expect("2,500-key partition fits at 4,096 slots (128 KiB) in 192 KiB pool");
    assert_eq!(fb_table.bucket_capacity(), 4_096);

    // Next partition wants 8,192 slots (256 KiB), releases 4,096 slots, and
    // sees `external_bytes = 144 KiB` (48 KiB headroom < prev_cap 128 KiB):
    // must step strictly down past 4,096 -> 2,048 -> 1,024 (32 KiB) and
    // succeed via bounded overflow rather than looping at 4,096.
    fb_table
        .ingest_partition(&overflow_chunks, &mut fb_res, 144 * 1024, None)
        .expect("must step down past prev_cap to 1,024 slots");
    assert_eq!(fb_table.bucket_capacity(), 1_024);
    assert!(fb_table.overflowed);

    // Re-grow to 4,096 slots, then request 8,192 slots with only 16 KiB
    // remaining (`external_bytes = 176 KiB`): must step down to 1,024 and
    // return `ResourcesExhausted` cleanly without looping.
    fb_table
        .ingest_partition(&p_2500, &mut fb_res, 0, None)
        .expect("re-grow to 4,096 slots");
    assert_eq!(fb_table.bucket_capacity(), 4_096);
    let refusal = fb_table
        .ingest_partition(&overflow_chunks, &mut fb_res, 176 * 1024, None)
        .expect_err("16 KiB headroom must refuse even 1,024-slot floor");
    assert!(
        matches!(refusal, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {refusal:?}"
    );
    assert_eq!(fb_table.bucket_capacity(), 0);
    drop(fb_table);
    drop(fb_res);
    assert_eq!(tight_fallback_pool.reserved(), 0);
    assert_eq!(pool.reserved(), 0);
}
