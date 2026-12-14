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

/// Builds a [`DictValuesSlice::VarBinView`] from nullable string slices.
///
/// # Panics
/// Panics if Vortex validity execution fails.
fn make_vbv_dict_slice(
    vals: &[Option<&str>],
    ctx: &mut vortex::array::ExecutionCtx,
) -> DictValuesSlice {
    let vbv = VarBinViewArray::from_iter_nullable_str(vals.iter().copied());
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), ctx))
        .expect("validity mask");
    DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    }
}

/// Builds a non-null [`DictValuesSlice::VarBinView`] from owned strings.
///
/// # Panics
/// Panics if Vortex validity execution fails.
fn make_vbv_dict_slice_owned(
    vals: &[String],
    ctx: &mut vortex::array::ExecutionCtx,
) -> DictValuesSlice {
    let refs: Vec<Option<&str>> = vals.iter().map(|s| Some(s.as_str())).collect();
    make_vbv_dict_slice(&refs, ctx)
}

/// Registers a single non-null string dictionary into a one-worker registry list.
///
/// # Panics
/// Panics if Vortex validity execution fails.
fn register_single_worker_dict(
    vals: &[String],
    ctx: &mut vortex::array::ExecutionCtx,
) -> (u32, Vec<super::CompactWorkerRegistry>) {
    let slice = make_vbv_dict_slice_owned(vals, ctx);
    let mut reg = super::DictRegistry::default();
    let slot = reg.register(slice);
    (
        slot,
        vec![super::CompactWorkerRegistry::from_registry_for_test(reg)],
    )
}

/// Builds a [`SliceCodeCounter`] populated from an all-valid code slice.
///
/// # Panics
/// Panics if consuming the code tile fails.
fn make_slice_counter(dict_len: usize, codes: &[u32]) -> SliceCodeCounter {
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(dict_len);
    counter
        .consume_tile(PrimitiveTile {
            values: codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume tile");
    counter
}

/// Flushes a dictionary slice with repeated `(code, count)` frequencies into a
/// [`super::CompactFingerprintCollector`].
///
/// # Panics
/// Panics if tile consumption or collector ingestion fails.
fn flush_counted_slice(
    collector: &mut super::CompactFingerprintCollector,
    slice: DictValuesSlice,
    dict_len: usize,
    counts: &[(u32, usize)],
    res: &mut crate::oracle::fused::memory::FusedReservation,
) {
    let mut codes = Vec::new();
    for &(code, repeat) in counts {
        codes.extend(std::iter::repeat_n(code, repeat));
    }
    let counter = make_slice_counter(dict_len, &codes);
    collector
        .consume_live_codes_with_reservation(slice, &counter, None, Some((res, 0)))
        .expect("flush counted slice");
}

/// Builds a single-worker partition chunk of synthetic [`CompactHashRecord`]s.
///
/// # Panics
/// Panics if `start + len` overflows `u32`.
fn make_synthetic_records(
    hash_base: u64,
    hash_step: u64,
    start: u32,
    len: u32,
    base_count: u64,
    dict_slot: u32,
) -> Vec<(u32, CompactPartitionBlocks)> {
    let recs: Vec<CompactHashRecord> = (start..start + len)
        .map(|i| CompactHashRecord {
            hash: hash_base.wrapping_add(u64::from(i).wrapping_mul(hash_step)),
            count: base_count + u64::from(i - start) + 1,
            dict_slot,
            code: i,
        })
        .collect();
    vec![(0_u32, CompactPartitionBlocks::from(recs))]
}

/// Extracts Top-K candidates with default cancellation and metrics settings.
///
/// # Errors
/// Returns any error produced by [`super::CompactHashBucketTable::extract_top_k_candidates_with_ctx`].
fn extract_candidates_default(
    table: &mut super::CompactHashBucketTable,
    part_chunks: &[(u32, CompactPartitionBlocks)],
    workers: &[super::CompactWorkerRegistry],
    spec: DictTopKSpec,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> datafusion::error::Result<(
    Vec<super::CompactTopKCandidate>,
    crate::oracle::fused::memory::FusedReservation,
)> {
    table.extract_top_k_candidates_with_ctx(super::CompactCandidateExtractCtx {
        part_chunks,
        workers,
        spec,
        global_floor: None,
        cancel: None,
        pool,
        exec_ctx: None,
        render_metrics: None,
    })
}

/// Ingests per-partition worker chunks through a fresh [`super::CompactHashBucketTable`],
/// collects Top-K candidates, reduces and emits the final batch, and returns
/// decoded `(Option<String>, i64)` rows after dropping all internal reservations.
///
/// # Panics
/// Panics if ingestion, candidate extraction, emission, or column downcasting fails.
fn reduce_partition_chunks_to_rows(
    registries: &[super::CompactWorkerRegistry],
    partitions: Vec<Vec<(u32, CompactPartitionBlocks)>>,
    opts: &super::CompactEmitOpts<'_>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> Vec<(Option<String>, i64)> {
    use super::{
        CompactHashBucketTable, CompactLateReduceCtx, compact_candidates_allocated_bytes,
        reduce_and_emit_compact_top_k_candidates,
    };
    use crate::oracle::fused::memory::FusedReservation;

    let mut table = CompactHashBucketTable::new();
    let mut table_res = FusedReservation::new("merge", pool);
    let mut all_cands = Vec::new();
    let mut all_cands_res = FusedReservation::new("all_cands", pool);
    for chunks in partitions {
        if chunks.is_empty() {
            continue;
        }
        table
            .ingest_partition(&chunks, &mut table_res, 0, None)
            .expect("ingest");
        let (mut c, c_res) =
            extract_candidates_default(&mut table, &chunks, registries, opts.top_k, pool)
                .expect("extract");
        all_cands.append(&mut c);
        all_cands_res
            .sync_exact(compact_candidates_allocated_bytes(&all_cands))
            .expect("sync cands");
        drop(c_res);
    }

    let mut out_res = FusedReservation::new("out", pool);
    let batch = reduce_and_emit_compact_top_k_candidates(
        all_cands,
        all_cands_res,
        CompactLateReduceCtx {
            workers: registries,
            opts,
            exec_ctx: None,
            cancel: None,
            pool,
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
    let rows = (0..batch.num_rows())
        .map(|i| {
            (
                (!keys.is_null(i)).then(|| keys.value(i).to_owned()),
                counts.value(i),
            )
        })
        .collect();
    drop(batch);
    drop(out_res);
    drop(table);
    drop(table_res);
    rows
}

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
    use super::{CompactEmitOpts, CompactLateReduceCtx, reduce_and_emit_compact_top_k_candidates};
    use crate::oracle::fused::memory::FusedReservation;

    let (cands, cands_res) = extract_candidates_default(table, part_chunks, workers, spec, pool)?;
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
    use super::{CompactEmitOpts, CompactFingerprintCollector, CompactWorkerRegistry};
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let slice_a = make_vbv_dict_slice(
        &[Some("url_a"), Some("url_b"), Some("url_c"), None],
        &mut ctx,
    );
    let slice_b = make_vbv_dict_slice(&[Some("url_b"), Some("url_d"), Some("url_a")], &mut ctx);
    let slice_c = make_vbv_dict_slice(&[Some("url_c"), Some("url_e"), Some("url_a")], &mut ctx);

    let aggs = vec![DictGroupAggKind::CountStar];
    let mut w0 = CompactFingerprintCollector::new(&aggs, 4);
    let mut w0_res = FusedReservation::new("w0", &pool);
    // url_a: 10, url_b: 7, url_c: 5, NULL: 12; then url_b: 8, url_d: 15, url_a: 4
    flush_counted_slice(
        &mut w0,
        slice_a,
        4,
        &[(0, 10), (1, 7), (2, 5), (3, 12)],
        &mut w0_res,
    );
    flush_counted_slice(&mut w0, slice_b, 3, &[(0, 8), (1, 15), (2, 4)], &mut w0_res);

    let mut w1 = CompactFingerprintCollector::new(&aggs, 4);
    let mut w1_res = FusedReservation::new("w1", &pool);
    // url_c: 10, url_e: 15, url_a: 6
    flush_counted_slice(
        &mut w1,
        slice_c,
        3,
        &[(0, 10), (1, 15), (2, 6)],
        &mut w1_res,
    );

    let (reg0, parts0, null0, has_null0) = w0.into_parts();
    let (reg1, parts1, null1, has_null1) = w1.into_parts();
    let registries: Vec<CompactWorkerRegistry> = vec![reg0, reg1];
    let total_nulls = null0 + null1;
    let has_null_group = has_null0 || has_null1;
    assert_eq!(total_nulls, 12);
    assert!(has_null_group);

    let partitions: Vec<Vec<(u32, CompactPartitionBlocks)>> = parts0
        .into_iter()
        .zip(parts1)
        .map(|(p0, p1)| {
            let mut chunks = Vec::new();
            if !p0.is_empty() {
                chunks.push((0_u32, p0));
            }
            if !p1.is_empty() {
                chunks.push((1_u32, p1));
            }
            chunks
        })
        .collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let opts = CompactEmitOpts {
        total_null_count: total_nulls,
        has_null_group,
        aggs: &aggs,
        top_k: DictTopKSpec {
            limit: 3,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        output_schema: &schema,
        key_output_type: &DataType::Utf8,
    };
    let rows = reduce_partition_chunks_to_rows(&registries, partitions, &opts, &pool);
    assert_eq!(
        rows,
        vec![
            (Some("url_a".to_owned()), 20),
            (Some("url_b".to_owned()), 15),
            (Some("url_c".to_owned()), 15),
        ]
    );
    drop(w0_res);
    drop(w1_res);
    assert_eq!(pool.reserved(), 0);
}

/// Builds the dictionary fixture for forced 64-bit hash-collision tests and
/// returns `(dict_slot, workers, deep_winner_code)`.
///
/// # Panics
/// Panics if Vortex validity execution or `u32` conversion fails.
fn build_collision_fixture_dict(
    ctx: &mut vortex::array::ExecutionCtx,
) -> (u32, Vec<super::CompactWorkerRegistry>, u32) {
    let mut dict_vals: Vec<String> = vec![
        "collide_alpha".to_owned(), // code 0
        "collide_beta".to_owned(),  // code 1
        "true_winner".to_owned(),   // code 2
        "collide_aaa".to_owned(),   // code 3
    ];
    for i in 0..40 {
        dict_vals.push(format!("pair_{i:02}_left"));
        dict_vals.push(format!("pair_{i:02}_right"));
    }
    dict_vals.push("deep_real_winner".to_owned());
    let deep_winner_code = u32::try_from(dict_vals.len() - 1).expect("fits u32");
    let (slot, workers) = register_single_worker_dict(&dict_vals, ctx);
    (slot, workers, deep_winner_code)
}

/// Verifies ASC and DESC tie-breaking when two distinct strings collide onto
/// the same 64-bit hash bucket.
///
/// # Panics
/// Panics if ingestion, resolution, or tie-break assertions fail.
fn assert_collision_case1_tie_breaks(
    table: &mut super::CompactHashBucketTable,
    table_res: &mut crate::oracle::fused::memory::FusedReservation,
    slot: u32,
    workers: &[super::CompactWorkerRegistry],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    let collided_hash: u64 = 0xDEAD_BEEF_0000_0001;
    let chunks_case1 = vec![(
        0_u32,
        CompactPartitionBlocks::from(vec![
            CompactHashRecord {
                hash: collided_hash,
                count: 20,
                dict_slot: slot,
                code: 0,
            },
            CompactHashRecord {
                hash: collided_hash,
                count: 25,
                dict_slot: slot,
                code: 0,
            },
            CompactHashRecord {
                hash: collided_hash,
                count: 30,
                dict_slot: slot,
                code: 1,
            },
            CompactHashRecord {
                hash: collided_hash,
                count: 25,
                dict_slot: slot,
                code: 1,
            },
            CompactHashRecord {
                hash: 0xDEAD_BEEF_0000_0002,
                count: 80,
                dict_slot: slot,
                code: 2,
            },
            CompactHashRecord {
                hash: 0xDEAD_BEEF_0000_0003,
                count: 55,
                dict_slot: slot,
                code: 3,
            },
        ]),
    )];
    table
        .ingest_partition(&chunks_case1, table_res, 0, None)
        .expect("ingest case1");

    let decode_winners = |winners: Vec<(Vec<u8>, u64)>| -> Vec<(String, u64)> {
        winners
            .into_iter()
            .map(|(k, c)| (String::from_utf8_lossy(&k).into_owned(), c))
            .collect()
    };

    let asc_winners = resolve_single_partition_live(
        table,
        &chunks_case1,
        workers,
        DictTopKSpec {
            limit: 2,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        pool,
    )
    .expect("resolve asc");
    assert_eq!(
        decode_winners(asc_winners),
        vec![
            ("true_winner".to_owned(), 80),
            ("collide_aaa".to_owned(), 55),
        ]
    );

    let desc_winners = resolve_single_partition_live(
        table,
        &chunks_case1,
        workers,
        DictTopKSpec {
            limit: 2,
            count_agg_idx: 0,
            key_tie_break: Some((true, false)),
        },
        pool,
    )
    .expect("resolve desc");
    assert_eq!(
        decode_winners(desc_winners),
        vec![
            ("true_winner".to_owned(), 80),
            ("collide_beta".to_owned(), 55),
        ]
    );
}

/// Verifies that the unresolved-bucket upper-bound loop spans multiple
/// candidate batches to discover `deep_real_winner` beneath 40 colliding buckets.
///
/// # Panics
/// Panics if ingestion, resolution, or winner assertions fail.
fn assert_collision_case2_upper_bound_loop(
    table: &mut super::CompactHashBucketTable,
    table_res: &mut crate::oracle::fused::memory::FusedReservation,
    slot: u32,
    deep_winner_code: u32,
    workers: &[super::CompactWorkerRegistry],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    let mut records_case2 = Vec::with_capacity(81);
    for i in 0..40_u32 {
        let h = 0xCAFE_0000_0000_0000_u64 + u64::from(i);
        let left_code = 4 + i * 2;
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
            code: left_code + 1,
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
        .ingest_partition(&chunks_case2, table_res, 0, None)
        .expect("ingest case2");
    let deep_winners = resolve_single_partition_live(
        table,
        &chunks_case2,
        workers,
        DictTopKSpec {
            limit: 1,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        pool,
    )
    .expect("resolve case2");
    assert_eq!(deep_winners.len(), 1);
    assert_eq!(deep_winners[0].0, b"deep_real_winner");
    assert_eq!(deep_winners[0].1, 50);
}

/// Deliberate 64-bit hash-collision test proving that two distinct strings
/// sharing the exact same 64-bit hash are split by exact byte equality and
/// that the unresolved-bucket upper-bound loop continues across multiple
/// candidate batches until the true Top-K (including key tie-breaking) is
/// mathematically proven exact.
#[test]
fn compact_fingerprint_top_k_deliberate_hash_collision_exact_and_upper_bound_loop() {
    use super::CompactHashBucketTable;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let (slot, workers, deep_winner_code) = build_collision_fixture_dict(&mut ctx);

    let mut table = CompactHashBucketTable::new();
    let mut table_res = FusedReservation::new("collision_table", &pool);
    assert_collision_case1_tie_breaks(&mut table, &mut table_res, slot, &workers, &pool);
    assert_collision_case2_upper_bound_loop(
        &mut table,
        &mut table_res,
        slot,
        deep_winner_code,
        &workers,
        &pool,
    );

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
    use super::{CompactEmitOpts, CompactFingerprintCollector};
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

    let registries = vec![reg];
    let partitions: Vec<Vec<(u32, CompactPartitionBlocks)>> = parts
        .into_iter()
        .map(|p| {
            if p.is_empty() {
                Vec::new()
            } else {
                vec![(0_u32, p)]
            }
        })
        .collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let opts = CompactEmitOpts {
        total_null_count: null_cnt,
        has_null_group,
        aggs: &aggs,
        top_k: DictTopKSpec {
            limit: 10,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        output_schema: &schema,
        key_output_type: &DataType::Utf8,
    };
    let rows = reduce_partition_chunks_to_rows(&registries, partitions, &opts, &pool);
    assert_eq!(rows, vec![(Some("a".to_owned()), 1), (None, 0)]);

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

/// Verifies demand-driven growth to 4,096 slots on 2,500 distinct keys and
/// zero-grow capacity reuse on a smaller 2-key partition.
///
/// # Panics
/// Panics if ingestion, resolution, or table-growth assertions fail.
fn assert_bucket_table_big_then_small_reuse(
    slot: u32,
    workers: &[super::CompactWorkerRegistry],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::CompactHashBucketTable;
    use crate::oracle::fused::memory::FusedReservation;

    let n_keys = 2_500_usize;
    let big_chunks = make_synthetic_records(
        0xAA00_0000_0000_0000,
        0x9E37_79B9,
        0,
        u32::try_from(n_keys).expect("fits u32"),
        0,
        slot,
    );
    let mut table = CompactHashBucketTable::new();
    let mut res = FusedReservation::new("presize_big", pool);
    table
        .ingest_partition(&big_chunks, &mut res, 0, None)
        .expect("ingest big");
    assert_eq!(table.slots.len(), 4_096);
    assert_eq!(table.occupied, n_keys);
    assert_eq!(res.reserved(), table.allocated_bytes());
    let grows_after_big = table.grow_count;

    let spec = DictTopKSpec {
        limit: 5,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let winners = resolve_single_partition_live(&mut table, &big_chunks, workers, spec, pool)
        .expect("resolve big");
    assert_eq!(winners.len(), 5);
    assert_eq!(winners[0].0, b"url_02499");
    assert_eq!(winners[0].1, 2_500);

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
    let small_w = resolve_single_partition_live(&mut table, &small_chunks, workers, spec, pool)
        .expect("resolve small");
    assert_eq!(small_w.len(), 2);
    assert_eq!(small_w[0].0, b"url_00001");
    assert_eq!(small_w[0].1, 19);
    assert_eq!(small_w[1].0, b"url_00000");
    assert_eq!(small_w[1].1, 7);
    drop(table);
    drop(res);
}

/// Verifies tight-pool success on a low-cardinality duplicate partition (48 KiB)
/// and clean `ResourcesExhausted` settlement on a 64-byte pool.
///
/// # Panics
/// Panics if pool admission or zero-settlement assertions fail.
fn assert_bucket_table_tight_and_tiny_pool_behavior(slot: u32) {
    use super::CompactHashBucketTable;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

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
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let vals: Vec<String> = (0..2_500_usize).map(|i| format!("url_{i:05}")).collect();
    let (slot, workers) = register_single_worker_dict(&vals, &mut ctx);
    assert_bucket_table_big_then_small_reuse(slot, &workers, &pool);
    assert_bucket_table_tight_and_tiny_pool_behavior(slot);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that high-duplication input across 4 partitions keeps
/// [`super::CompactHashBucketTable`] at 1,024 slots rather than scaling by
/// total record count.
///
/// # Panics
/// Panics if collector ingestion, table slot-count, or winner assertions fail.
fn assert_high_duplication_stays_at_min_bucket_slots(
    aggs: &[DictGroupAggKind],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use super::{CompactFingerprintCollector, CompactHashBucketTable};
    use crate::oracle::fused::memory::FusedReservation;

    let distinct_keys = 32_usize;
    let slices_count = 1_000_usize;
    let strings: Vec<String> = (0..distinct_keys)
        .map(|i| format!("https://example.test/dup/{i:03}"))
        .collect();
    let base_slice = make_vbv_dict_slice_owned(&strings, ctx);
    let dup_codes: Vec<u32> = (0..u32::try_from(distinct_keys).expect("fits u32")).collect();
    let dup_counter = make_slice_counter(distinct_keys, &dup_codes);

    let mut dup_collector = CompactFingerprintCollector::new(aggs, 4);
    let mut dup_res = FusedReservation::new("dup_collector", pool);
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
    let mut table_res = FusedReservation::new("dup_table", pool);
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
            pool,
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
}

/// Verifies fixed-size 64 KiB block chaining with zero geometric reallocation
/// on block 0 and subsequent depot reuse across consecutive collector runs.
///
/// # Panics
/// Panics if block-pointer stability, block capacity, or depot reuse checks fail.
fn assert_block_chaining_stability_and_depot_reuse(
    aggs: &[DictGroupAggKind],
    big_slice: &DictValuesSlice,
    big_counter: &SliceCodeCounter,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::CompactFingerprintCollector;
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::memory::oracle_region_depot;

    let mut run1 = CompactFingerprintCollector::new(aggs, 1);
    let mut run1_res = FusedReservation::new("depot_run1", pool);
    run1.consume_live_codes_with_reservation(
        big_slice.clone(),
        big_counter,
        None,
        Some((&mut run1_res, 0)),
    )
    .expect("run 1 flush");
    assert_eq!(run1.partitions[0].blocks().len(), 3);
    let first_block_ptr = run1.partitions[0].blocks()[0].as_ptr();
    run1.consume_live_codes_with_reservation(
        big_slice.clone(),
        big_counter,
        None,
        Some((&mut run1_res, 0)),
    )
    .expect("run 1 second flush");
    assert_eq!(
        run1.partitions[0].blocks()[0].as_ptr(),
        first_block_ptr,
        "first block must never reallocate when chaining additional blocks"
    );
    assert!(run1.partitions[0].blocks().len() >= 5);
    for block in run1.partitions[0].blocks() {
        assert_eq!(
            block
                .capacity()
                .saturating_mul(size_of::<CompactHashRecord>()),
            COMPACT_PARTITION_BLOCK_BYTES
        );
    }
    let (_reg1, parts1, _, _) = run1.into_parts();
    drop(parts1);
    drop(run1_res);
    assert_eq!(pool.reserved(), 0);

    let depot = oracle_region_depot();
    let takes_before = depot.takes();
    let mut run2 = CompactFingerprintCollector::new(aggs, 1);
    let mut run2_res = FusedReservation::new("depot_run2", pool);
    run2.consume_live_codes_with_reservation(
        big_slice.clone(),
        big_counter,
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
}

/// Verifies tight-pool OOM rejects before leasing a second 64 KiB depot block
/// and settles `tight_pool.reserved()` back to zero.
///
/// # Panics
/// Panics if the flush unexpectedly succeeds or leaves reserved bytes behind.
fn assert_tight_pool_rejects_multi_block_flush(
    aggs: &[DictGroupAggKind],
    big_slice: DictValuesSlice,
    big_counter: &SliceCodeCounter,
) {
    use super::CompactFingerprintCollector;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
        COMPACT_PARTITION_BLOCK_BYTES + 16 * 1024,
    ));
    let mut oom_collector = CompactFingerprintCollector::new(aggs, 1);
    let mut oom_res = FusedReservation::new("depot_oom", &tight_pool);
    let err = oom_collector
        .consume_live_codes_with_reservation(big_slice, big_counter, None, Some((&mut oom_res, 0)))
        .expect_err("tight pool allowing only 1 block must reject 3-block flush");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got: {err}"
    );
    drop(oom_collector);
    drop(oom_res);
    assert_eq!(tight_pool.reserved(), 0);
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
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let aggs = vec![DictGroupAggKind::CountStar];

    assert_high_duplication_stays_at_min_bucket_slots(&aggs, &pool, &mut ctx);

    // 1 partition with 6,000 records => ceil(6,000 / 2,731) = 3 blocks of 64 KiB.
    let dict_len = 6_000_usize;
    let big_strings: Vec<String> = (0..dict_len)
        .map(|i| format!("https://example.test/chain/{i:05}"))
        .collect();
    let big_slice = make_vbv_dict_slice_owned(&big_strings, &mut ctx);
    let big_codes: Vec<u32> = (0..u32::try_from(dict_len).expect("fits u32")).collect();
    let big_counter = make_slice_counter(dict_len, &big_codes);

    assert_block_chaining_stability_and_depot_reuse(&aggs, &big_slice, &big_counter, &pool);
    assert_tight_pool_rejects_multi_block_flush(&aggs, big_slice, &big_counter);
}

/// Verifies that [`CompactHashBucketTable::extract_top_k_candidates_with_ctx`]
/// reuses `resolve_scratch` across partitions without extra allocations and
/// releases all scratch reservations on tight-pool OOM.
#[test]
fn compact_candidate_extraction_reuses_scratch_and_settles_on_oom() {
    use super::CompactHashBucketTable;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let n_keys = 512_usize;
    let strings: Vec<String> = (0..n_keys).map(|i| format!("reuse_key_{i:04}")).collect();
    let (slot, workers) = register_single_worker_dict(&strings, &mut ctx);
    let chunks = make_synthetic_records(
        0x4200_0000_0000_0000,
        0x9E37_79B9,
        0,
        u32::try_from(n_keys).expect("fits u32"),
        0,
        slot,
    );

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

    let (c1, r1) =
        extract_candidates_default(&mut table, &chunks, &workers, spec, &pool).expect("extract 1");
    assert_eq!(c1.len(), 10);
    let allocs_after_first = table.resolve_scratch.alloc_count;
    assert!(allocs_after_first > 0);
    drop(c1);
    drop(r1);

    let (c2, r2) =
        extract_candidates_default(&mut table, &chunks, &workers, spec, &pool).expect("extract 2");
    assert_eq!(c2.len(), 10);
    assert_eq!(
        table.resolve_scratch.alloc_count, allocs_after_first,
        "reusing table across extractions must not reallocate scratch"
    );
    drop(c2);
    drop(r2);

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
    let err = extract_candidates_default(&mut table, &chunks, &workers, spec, &tight_pool)
        .err()
        .expect("128-byte pool must reject candidate extraction");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_pool.reserved(), 0);

    drop(table);
    drop(table_res);
    assert_eq!(pool.reserved(), 0);
}

/// Builds the hot/cold URL dictionary, code counter, and expected host stats
/// map for the deferred extremum materialization HAVING/Top-K test.
///
/// # Panics
/// Panics if `u32` conversion, validity mask execution, or tile consumption fails.
fn build_having_hot_cold_fixture(
    num_hot: usize,
    num_cold: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> (
    DictValuesSlice,
    SliceCodeCounter,
    std::collections::HashMap<String, (i64, u64, String)>,
) {
    let mut dict_strings: Vec<String> = Vec::with_capacity(num_hot * 2 + num_cold);
    let mut row_codes: Vec<u32> = Vec::new();
    let mut expected = std::collections::HashMap::new();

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
        row_codes.extend(std::iter::repeat_n(code, 5));
        expected.insert(host, (5, (u.chars().count() as u64) * 5, u));
    }

    let dict_slice = make_vbv_dict_slice_owned(&dict_strings, ctx);
    let counter = make_slice_counter(dict_strings.len(), &row_codes);
    (dict_slice, counter, expected)
}

/// Constructs the `regexp_replace(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1')`
/// host-extraction physical expression.
fn make_host_regexp_replace_expr() -> Arc<dyn datafusion::physical_expr::PhysicalExpr> {
    use datafusion::functions::regex::regexp_replace;
    use datafusion::physical_expr::ScalarFunctionExpr;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::scalar::ScalarValue;

    Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        regexp_replace(),
        vec![
            Arc::new(Column::new("referer", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                "^https?://(?:www\\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some("\\1".to_owned())))),
        ],
        Arc::new(Field::new("k", DataType::Utf8, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ))
}

/// Creates a fresh [`crate::oracle::fused::dictionary::DictWorkDiagnosticCounts`]
/// registered under `metrics`.
fn make_work_diag(
    metrics: &datafusion::physical_plan::metrics::ExecutionPlanMetricsSet,
) -> crate::oracle::fused::dictionary::DictWorkDiagnosticCounts {
    use crate::oracle::fused::dictionary::DictWorkDiagnosticCounts;
    use datafusion::physical_plan::metrics::MetricBuilder;

    DictWorkDiagnosticCounts {
        code_domain_rows: MetricBuilder::new(metrics).counter("cd", 0),
        deferred_materializations: MetricBuilder::new(metrics).counter("dm", 0),
        full_string_fallback_rows: MetricBuilder::new(metrics).counter("fs", 0),
    }
}

/// Emits with `HAVING COUNT(*) >= 100`, asserting exact row parity and that
/// deferred extremum materialization runs only for surviving hot groups.
///
/// # Panics
/// Panics if emission, column downcasting, or parity assertions fail.
fn assert_having_only_emit(
    acc: &super::DictGroupAccumulator,
    out_schema: &Arc<Schema>,
    expected: &std::collections::HashMap<String, (i64, u64, String)>,
    num_hot: usize,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::DictHavingCountFloor;
    use crate::oracle::fused::memory::FusedReservation;
    use arrow::array::Float64Array;
    use datafusion::physical_plan::metrics::ExecutionPlanMetricsSet;

    let metrics_having = ExecutionPlanMetricsSet::new();
    let diag_having = make_work_diag(&metrics_having);
    let mut out_res = FusedReservation::new("having_out", pool);
    let batch_having = acc
        .emit_batch_with_reservation(
            &super::EmitBatchOpts {
                output_schema: out_schema,
                key_output_type: &DataType::Utf8,
                output_mode: AggregateOutputMode::Single,
                top_k: None,
                having_count_floor: Some(DictHavingCountFloor {
                    count_agg_idx: 1,
                    min_count: 100,
                }),
                work_diag: Some(&diag_having),
            },
            Some(pool),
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
}

/// Verifies combined `HAVING + Top-K` deferred extremum materialization (4
/// groups) and confirms `Partial` mode ignores the `HAVING` floor.
///
/// # Panics
/// Panics if emission or group-count assertions fail.
fn assert_having_topk_and_partial_emit(
    acc: &super::DictGroupAccumulator,
    out_schema: &Arc<Schema>,
    total_groups: usize,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::DictHavingCountFloor;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::physical_plan::metrics::ExecutionPlanMetricsSet;

    let metrics_tk = ExecutionPlanMetricsSet::new();
    let diag_tk = make_work_diag(&metrics_tk);
    let mut tk_res = FusedReservation::new("having_topk_out", pool);
    let batch_tk = acc
        .emit_batch_with_reservation(
            &super::EmitBatchOpts {
                output_schema: out_schema,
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
            Some(pool),
            Some((&mut tk_res, 0)),
        )
        .expect("emit with HAVING + Top-K");
    assert_eq!(batch_tk.num_rows(), 4);
    assert_eq!(diag_tk.deferred_materializations.value(), 4);
    drop(batch_tk);
    drop(tk_res);

    let partial_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("avg_cnt", DataType::UInt64, true),
        Field::new("avg_sum", DataType::Float64, true),
        Field::new("cnt", DataType::Int64, false),
        Field::new("min_ref", DataType::Utf8, true),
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
            Some(pool),
            None,
        )
        .expect("partial emit");
    assert_eq!(batch_partial.num_rows(), total_groups);
    drop(batch_partial);
}

/// Verifies [`super::CompactHashBucketTable`] two-stage demand-driven growth
/// on 50,000 distinct keys (`grow_count <= 3`, zero extra grows on reuse) and
/// tight 48 KiB pool compliance on low-cardinality duplicate input.
///
/// # Panics
/// Panics if ingestion, resolution, grow-count, or zero-settlement checks fail.
fn assert_high_card_two_stage_growth_and_low_card_tight_pool(
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use super::CompactHashBucketTable;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let high_card = 50_000_usize;
    let hc_vals: Vec<String> = (0..high_card)
        .map(|i| format!("https://u.test/{i:06}"))
        .collect();
    let (hc_slot, hc_workers) = register_single_worker_dict(&hc_vals, ctx);
    let hc_chunks = make_synthetic_records(
        0x5500_0000_0000_0000,
        0x9E37_79B9,
        0,
        u32::try_from(high_card).expect("fits u32"),
        0,
        hc_slot,
    );

    let mut hc_table = CompactHashBucketTable::new();
    let mut hc_res = FusedReservation::new("hc_table", pool);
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
        pool,
    )
    .expect("resolve hc top-k");
    assert_eq!(hc_winners.len(), 5);
    assert_eq!(hc_winners[0].1, high_card as u64);

    hc_table
        .ingest_partition(&hc_chunks, &mut hc_res, 0, None)
        .expect("ingest second high-cardinality partition");
    assert_eq!(hc_table.grow_count, grows_after_first);
    assert_eq!(hc_table.occupied, high_card);
    drop(hc_table);
    drop(hc_res);
    assert_eq!(pool.reserved(), 0);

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
    use super::{DictGroupAccumulator, LengthMetric};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));

    let num_hot = 10_usize;
    let num_cold = 490_usize;
    let (dict_slice, counter, expected) =
        build_having_hot_cold_fixture(num_hot, num_cold, &mut ctx);
    let source_field = Arc::new(Field::new("referer", DataType::Utf8, true));
    let key_expr = make_host_regexp_replace_expr();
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
        Field::new("k", DataType::Utf8, true),
        Field::new("avg_len", DataType::Float64, true),
        Field::new("cnt", DataType::Int64, false),
        Field::new("min_ref", DataType::Utf8, true),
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

    assert_having_only_emit(&acc, &out_schema, &expected, num_hot, &pool);
    assert_having_topk_and_partial_emit(&acc, &out_schema, num_hot + num_cold, &pool);
    drop(acc);

    assert_high_card_two_stage_growth_and_low_card_tight_pool(&pool, &mut ctx);
}

/// Verifies O(1) generation-stamped clearing across four smaller follow-up
/// partitions with zero full-slot memsets and zero stale bucket leakage.
///
/// # Panics
/// Panics if generation counters, slot counts, or Top-K winner checks fail.
fn assert_generation_clear_followups(
    table: &mut super::CompactHashBucketTable,
    res: &mut crate::oracle::fused::memory::FusedReservation,
    dict_slot: u32,
    dict_vals: &[String],
    workers: &[super::CompactWorkerRegistry],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    let retained_slots = table.slots.len();
    let grows_after_p0 = table.grow_count;
    let spec = DictTopKSpec {
        limit: 5,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let followups: [(u32, u32, u64); 4] = [
        (20_000, 500, 100),
        (20_500, 2_000, 50),
        (22_500, 100, 10),
        (22_600, 1_500, 5),
    ];
    for (idx, &(start, len, base_count)) in followups.iter().enumerate() {
        let part = make_synthetic_records(
            0x7100_0000_0000_0000,
            0x9E37_79B9_7F4A_7C15,
            start,
            len,
            base_count,
            dict_slot,
        );
        table
            .ingest_partition(&part, res, 0, None)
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

        let winners = resolve_single_partition_live(table, &part, workers, spec, pool)
            .expect("resolve followup partition");
        assert_eq!(winners.len(), 5);
        assert_eq!(winners[0].1, base_count + u64::from(len));
        assert_eq!(
            winners[0].0,
            dict_vals[(start + len - 1) as usize].as_bytes()
        );
    }
}

/// Verifies `u32::MAX -> 1` generation wraparound fallback (single full clear)
/// and clean 16 KiB pool OOM settlement.
///
/// # Panics
/// Panics if wraparound clear, Top-K resolution, or OOM settlement checks fail.
fn assert_generation_wraparound_and_tight_pool_oom(
    table: &mut super::CompactHashBucketTable,
    res: &mut crate::oracle::fused::memory::FusedReservation,
    dict_slot: u32,
    dict_vals: &[String],
    workers: &[super::CompactWorkerRegistry],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::CompactHashBucketTable;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let spec = DictTopKSpec {
        limit: 5,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    table.clear_retain_capacity();
    table.current_gen = u32::MAX;
    let p_max = make_synthetic_records(
        0x7100_0000_0000_0000,
        0x9E37_79B9_7F4A_7C15,
        24_100,
        400,
        9_000_000,
        dict_slot,
    );
    table
        .ingest_partition(&p_max, res, 0, None)
        .expect("ingest at gen u32::MAX");
    assert_eq!(table.occupied, 400);
    assert_eq!(table.current_gen, u32::MAX);
    assert_eq!(table.clear_full_fills, 0);

    let p_wrap = make_synthetic_records(
        0x7100_0000_0000_0000,
        0x9E37_79B9_7F4A_7C15,
        24_500,
        200,
        1,
        dict_slot,
    );
    table
        .ingest_partition(&p_wrap, res, 0, None)
        .expect("ingest after u32::MAX wraparound");
    assert_eq!(table.occupied, 200);
    assert_eq!(table.current_gen, 1);
    assert_eq!(
        table.clear_full_fills, 1,
        "u32::MAX wraparound must fall back to exactly one full slot clear"
    );
    let w_wrap = resolve_single_partition_live(table, &p_wrap, workers, spec, pool)
        .expect("resolve after wraparound");
    assert_eq!(w_wrap.len(), 5);
    assert_eq!(w_wrap[0].1, 201);
    assert_eq!(w_wrap[0].0, dict_vals[24_699].as_bytes());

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
    use super::{CompactHashBucket, CompactHashBucketTable};
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    assert_eq!(size_of::<CompactHashBucket>(), 32);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let dict_vals: Vec<String> = (0..25_000_usize)
        .map(|i| format!("https://gen-clear.test/p/{i:06}"))
        .collect();
    let (dict_slot, workers) = register_single_worker_dict(&dict_vals, &mut ctx);

    let mut table = CompactHashBucketTable::new();
    let mut res = FusedReservation::new("gen_clear_table", &pool);
    assert_eq!(table.current_gen, 1);
    assert_eq!(table.clear_full_fills, 0);

    table.clear_retain_capacity();
    assert_eq!(table.current_gen, 1);
    assert_eq!(table.clear_full_fills, 0);

    let p0 = make_synthetic_records(
        0x7100_0000_0000_0000,
        0x9E37_79B9_7F4A_7C15,
        0,
        20_000,
        1_000_000,
        dict_slot,
    );
    table
        .ingest_partition(&p0, &mut res, 0, None)
        .expect("ingest p0");
    assert_eq!(table.occupied, 20_000);
    assert_eq!(table.current_gen, 1);
    assert_eq!(table.clear_full_fills, 0);
    assert!(table.slots.len() >= 32_768);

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

    assert_generation_clear_followups(&mut table, &mut res, dict_slot, &dict_vals, &workers, &pool);
    assert_generation_wraparound_and_tight_pool_oom(
        &mut table, &mut res, dict_slot, &dict_vals, &workers, &pool,
    );

    drop(table);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Runs one warm partition ingest pass over `table` and asserts zero growth,
/// zero relocation, stable slot storage pointer, and exact aggregate sums.
///
/// # Panics
/// Panics if warm ingest counters, pointer stability, or totals diverge.
fn verify_presized_warm_partition(
    table: &mut super::CompactHashBucketTable,
    res: &mut crate::oracle::fused::memory::FusedReservation,
    unique_keys: usize,
    part_idx: u64,
    initial_slots_ptr: *const super::CompactHashBucket,
) {
    use super::{CompactBoundedIngestStatus, CompactHashSubSplit};

    let expected_bucket_cap = unique_keys * 2;
    let expected_storage_bytes = 4_194_304_usize;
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

    table
        .reserve_bounded(unique_keys, res, 0)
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
    assert_eq!(res.reserved(), table.allocated_bytes());

    let mut observed_keys = 0_usize;
    let mut observed_sum = 0_u64;
    table.for_each_live_bucket(|_, total_count| {
        observed_keys += 1;
        observed_sum = observed_sum.saturating_add(total_count);
    });
    assert_eq!(observed_keys, unique_keys);
    assert_eq!(observed_sum, expected_total_sum);
}

/// Verifies pre-sized bounded [`super::CompactHashBucketTable`] zero-relocation
/// ingest and O(1) generation-stamped warm reuse across 3 x 65,536-key partitions.
///
/// # Panics
/// Panics if capacity, counter, pointer-stability, or aggregate sum checks fail.
fn assert_presized_bounded_zero_relocation_warm_reuse(
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::CompactHashBucketTable;
    use crate::oracle::fused::memory::FusedReservation;

    let unique_keys = 65_536_usize;
    let expected_bucket_cap = 131_072_usize;
    let expected_storage_bytes = 4_194_304_usize;

    let mut table = CompactHashBucketTable::new();
    let mut res = FusedReservation::new("bounded_presized_table", pool);
    table
        .reserve_bounded(unique_keys, &mut res, 0)
        .expect("reserve bounded table for 65,536 unique keys");

    assert_eq!(table.bucket_capacity(), expected_bucket_cap);
    assert_eq!(table.bucket_storage_bytes(), expected_storage_bytes);
    assert_eq!(
        table.allocated_bytes(),
        expected_storage_bytes + table.touched_storage_bytes()
    );
    assert_eq!(res.reserved(), table.allocated_bytes());
    assert_eq!(table.ingest_table_growths(), 0);
    assert_eq!(table.relocated_live_buckets(), 0);
    assert_eq!(table.partition_clear_slot_writes(), 0);
    assert_eq!(table.overflow_subdivisions(), 0);

    table.reset_counters();
    assert_eq!(table.table_allocation_bytes(), 0);
    let initial_slots_ptr = table.slots.as_ptr();

    for part_idx in 0_u64..3 {
        verify_presized_warm_partition(
            &mut table,
            &mut res,
            unique_keys,
            part_idx,
            initial_slots_ptr,
        );
    }

    drop(table);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Forced-overflow fixture chunks with expected hash-count map and sorted
/// key/count list.
type OverflowFixtureChunks = (
    Vec<(u32, CompactPartitionBlocks)>,
    std::collections::HashMap<u64, u64>,
    Vec<(Vec<u8>, u64)>,
);

/// Builds the 2-chunk, 3-records-per-key forced-overflow fixture and its
/// expected hash-count map and sorted Top-10 key/count list.
///
/// # Panics
/// Panics if `dict_vals.len()` exceeds `u32::MAX`.
fn build_overflow_fixture_chunks(dict_slot: u32, dict_vals: &[String]) -> OverflowFixtureChunks {
    let unique_keys = dict_vals.len();
    let mut expected_by_hash = std::collections::HashMap::with_capacity(unique_keys);
    let mut expected_by_key = Vec::with_capacity(unique_keys);
    let mut chunk_a = Vec::with_capacity(unique_keys * 2);
    let mut chunk_b = Vec::with_capacity(unique_keys);
    for i in 0..u32::try_from(unique_keys).expect("fits u32") {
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
    expected_by_key.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    expected_by_key.truncate(10);
    let chunks = vec![
        (0_u32, CompactPartitionBlocks::from(chunk_a)),
        (0_u32, CompactPartitionBlocks::from(chunk_b)),
    ];
    (chunks, expected_by_hash, expected_by_key)
}

/// Verifies explicit `Overflowed` signaling and exact bounded subdivision over
/// a 512-bucket table with zero growth and zero relocation.
///
/// # Panics
/// Panics if overflow signaling, subdivision counts, or Top-10 winner checks fail.
fn assert_bounded_overflow_subdivision_exact(
    overflow_chunks: &[(u32, CompactPartitionBlocks)],
    expected_by_hash: &std::collections::HashMap<u64, u64>,
    expected_top_10: &[(Vec<u8>, u64)],
    workers: &[super::CompactWorkerRegistry],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::{CompactBoundedIngestStatus, CompactHashBucketTable, CompactHashSubSplit};
    use crate::oracle::fused::memory::FusedReservation;

    let mut overflow_table = CompactHashBucketTable::new();
    let mut overflow_res = FusedReservation::new("bounded_overflow_table", pool);
    overflow_table
        .reserve_bounded(256, &mut overflow_res, 0)
        .expect("reserve small bounded table");
    assert_eq!(overflow_table.bucket_capacity(), 512);
    assert_eq!(overflow_table.bucket_storage_bytes(), 512 * 32);
    overflow_table.reset_counters();
    let overflow_slots_ptr = overflow_table.slots.as_ptr();

    let direct_status = overflow_table
        .try_ingest_partition_bounded(overflow_chunks, CompactHashSubSplit::default(), None)
        .expect("direct bounded ingest");
    assert!(
        matches!(direct_status, CompactBoundedIngestStatus::Overflowed { .. }),
        "expected explicit Overflowed signal, got {direct_status:?}"
    );
    assert_eq!(overflow_table.ingest_table_growths(), 0);
    assert_eq!(overflow_table.relocated_live_buckets(), 0);
    assert_eq!(overflow_table.table_allocation_bytes(), 0);
    assert_eq!(overflow_table.bucket_capacity(), 512);

    let top_k_spec = DictTopKSpec {
        limit: 10,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let mut observed_by_hash = std::collections::HashMap::with_capacity(expected_by_hash.len());
    let mut leaf_count = 0_usize;
    let mut merged_winners: Vec<(Vec<u8>, u64)> = Vec::new();
    overflow_table
        .fold_partition_bounded(overflow_chunks, None, |leaf_table, _split| {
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
                overflow_chunks,
                workers,
                top_k_spec,
                pool,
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
    assert_eq!(observed_by_hash, *expected_by_hash);

    merged_winners.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    merged_winners.truncate(10);
    assert_eq!(merged_winners, expected_top_10);
    drop(overflow_table);
    drop(overflow_res);
}

/// Verifies cold production `ingest_partition` generation alignment (< 700 keys)
/// and zero stale leakage on a repeated lower-count partition.
///
/// # Panics
/// Panics if ingestion, generation counter, or Top-K winner assertions fail.
fn assert_cold_prod_ingest_and_repeated_gen_reuse(
    dict_slot: u32,
    dict_vals: &[String],
    workers: &[super::CompactWorkerRegistry],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::CompactHashBucketTable;
    use crate::oracle::fused::memory::FusedReservation;

    let top_k_spec = DictTopKSpec {
        limit: 10,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let mut cold_table = CompactHashBucketTable::new();
    let mut cold_res = FusedReservation::new("cold_prod_table", pool);
    let cold_p0 = make_synthetic_records(
        0x3300_0000_0000_0000,
        0x9E37_79B9_7F4A_7C15,
        0,
        200,
        49_999,
        dict_slot,
    );
    cold_table
        .ingest_partition(&cold_p0, &mut cold_res, 0, None)
        .expect("cold ingest_partition");
    assert_eq!(cold_table.occupied(), 200);
    assert_eq!(cold_table.current_gen, 1);
    assert_eq!(cold_table.ingest_table_growths(), 0);
    assert_eq!(cold_table.relocated_live_buckets(), 0);
    assert_eq!(cold_table.partition_clear_slot_writes(), 0);

    let cold_w0 =
        resolve_single_partition_live(&mut cold_table, &cold_p0, workers, top_k_spec, pool)
            .expect("cold live resolve");
    assert_eq!(cold_w0.len(), 10);
    assert_eq!(cold_w0[0].1, 50_199);
    assert_eq!(cold_w0[0].0, dict_vals[199].as_bytes());

    cold_table.reset_counters();
    let cold_slots_ptr = cold_table.slots.as_ptr();
    let cold_p1 = make_synthetic_records(
        0x3300_0000_0000_0000,
        0x9E37_79B9_7F4A_7C15,
        200,
        120,
        0,
        dict_slot,
    );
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
        resolve_single_partition_live(&mut cold_table, &cold_p1, workers, top_k_spec, pool)
            .expect("repeated live resolve");
    assert_eq!(cold_w1.len(), 10);
    assert_eq!(cold_w1[0].1, 120);
    assert_eq!(cold_w1[0].0, dict_vals[319].as_bytes());
    drop(cold_table);
    drop(cold_res);
}

/// Verifies production `ingest_partition` + live candidate extraction overflow
/// routing produces exact Top-10 winners without growing or relocating slots.
///
/// # Panics
/// Panics if overflow routing, counter invariants, or Top-10 checks fail.
fn assert_prod_ingest_live_overflow_routing(
    overflow_chunks: &[(u32, CompactPartitionBlocks)],
    expected_top_10: &[(Vec<u8>, u64)],
    workers: &[super::CompactWorkerRegistry],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::CompactHashBucketTable;
    use crate::oracle::fused::memory::FusedReservation;

    let top_k_spec = DictTopKSpec {
        limit: 10,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let mut prod_overflow_table = CompactHashBucketTable::new();
    let mut prod_overflow_res = FusedReservation::new("prod_overflow_table", pool);
    prod_overflow_table
        .reserve_bounded(256, &mut prod_overflow_res, 0)
        .expect("reserve small bounded table for production overflow");
    prod_overflow_table.reset_counters();
    let prod_slots_ptr = prod_overflow_table.slots.as_ptr();

    prod_overflow_table
        .ingest_partition(overflow_chunks, &mut prod_overflow_res, 0, None)
        .expect("production ingest_partition records overflow without growing");
    assert!(prod_overflow_table.overflowed);
    assert_eq!(prod_overflow_table.ingest_table_growths(), 0);
    assert_eq!(prod_overflow_table.relocated_live_buckets(), 0);
    assert_eq!(prod_overflow_table.table_allocation_bytes(), 0);

    let prod_winners = resolve_single_partition_live(
        &mut prod_overflow_table,
        overflow_chunks,
        workers,
        top_k_spec,
        pool,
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
    assert_eq!(prod_winners, expected_top_10);

    drop(prod_overflow_table);
    drop(prod_overflow_res);
}

/// Verifies deterministic pool-refusal stepdown below `prev_cap` down to 1,024
/// slots and clean `ResourcesExhausted` when even 1,024 slots cannot fit.
///
/// # Panics
/// Panics if stepdown capacity, overflow state, or OOM settlement checks fail.
fn assert_deterministic_pool_refusal_stepdown(
    dict_slot: u32,
    overflow_chunks: &[(u32, CompactPartitionBlocks)],
) {
    use super::CompactHashBucketTable;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let tight_fallback_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(192 * 1024));
    let mut fb_table = CompactHashBucketTable::new();
    let mut fb_res = FusedReservation::new("fallback_tight_table", &tight_fallback_pool);
    let p_2500 = make_synthetic_records(
        0x6100_0000_0000_0000,
        0x9E37_79B9_7F4A_7C15,
        0,
        2_500,
        0,
        dict_slot,
    );
    fb_table
        .ingest_partition(&p_2500, &mut fb_res, 0, None)
        .expect("2,500-key partition fits at 4,096 slots (128 KiB) in 192 KiB pool");
    assert_eq!(fb_table.bucket_capacity(), 4_096);

    fb_table
        .ingest_partition(overflow_chunks, &mut fb_res, 144 * 1024, None)
        .expect("must step down past prev_cap to 1,024 slots");
    assert_eq!(fb_table.bucket_capacity(), 1_024);
    assert!(fb_table.overflowed);

    fb_table
        .ingest_partition(&p_2500, &mut fb_res, 0, None)
        .expect("re-grow to 4,096 slots");
    assert_eq!(fb_table.bucket_capacity(), 4_096);
    let refusal = fb_table
        .ingest_partition(overflow_chunks, &mut fb_res, 176 * 1024, None)
        .expect_err("16 KiB headroom must refuse even 1,024-slot floor");
    assert!(
        matches!(refusal, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {refusal:?}"
    );
    assert_eq!(fb_table.bucket_capacity(), 0);
    drop(fb_table);
    drop(fb_res);
    assert_eq!(tight_fallback_pool.reserved(), 0);
}

/// Realistic-scale test verifying pre-sized bounded [`CompactHashBucketTable`]
/// zero-relocation ingest, O(1) generation-stamped reuse across warm repeated
/// partitions, and bounded overflow subdivision with exact aggregate counts.
#[test]
fn presized_compact_hash_table_zero_relocation_and_overflow() {
    use super::CompactHashBucket;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    assert_eq!(size_of::<CompactHashBucket>(), 32);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    assert_presized_bounded_zero_relocation_warm_reuse(&pool);

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let dict_vals: Vec<String> = (0..4_096_usize)
        .map(|i| format!("https://overflow.test/k/{i:05}"))
        .collect();
    let (dict_slot, workers) = register_single_worker_dict(&dict_vals, &mut ctx);
    let (overflow_chunks, expected_by_hash, expected_top_10) =
        build_overflow_fixture_chunks(dict_slot, &dict_vals);

    assert_bounded_overflow_subdivision_exact(
        &overflow_chunks,
        &expected_by_hash,
        &expected_top_10,
        &workers,
        &pool,
    );
    assert_cold_prod_ingest_and_repeated_gen_reuse(dict_slot, &dict_vals, &workers, &pool);
    assert_prod_ingest_live_overflow_routing(&overflow_chunks, &expected_top_10, &workers, &pool);
    assert_deterministic_pool_refusal_stepdown(dict_slot, &overflow_chunks);
    assert_eq!(pool.reserved(), 0);
}
