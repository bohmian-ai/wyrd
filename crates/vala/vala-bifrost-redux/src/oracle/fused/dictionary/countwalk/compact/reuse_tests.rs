//! Focused unit and regression tests for [`CompactHashBucketTable`] sparse
//! touched-bucket extraction, depot-backed table reuse across segments, exact
//! Top-K floor propagation and tie-breaking, and tight-budget OOM settlement.

use std::sync::Arc;

use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::VarBinViewArray;

use super::{
    CompactCandidateExtractCtx, CompactGlobalCountFloor, CompactHashBucketTable, CompactHashRecord,
    CompactPartitionBlocks, CompactWorkerRegistry, DictGroupAccumulator, DictGroupAggKind,
    DictRegistry, DictTopKSpec, DictValuesSlice, FusedReservation, oracle_region_depot,
};

/// Registers `vals` as a single worker's `VarBinView` dictionary slice for tests.
fn register_worker_dict(
    vals: &[String],
    ctx: &mut vortex::array::ExecutionCtx,
) -> (u32, Vec<CompactWorkerRegistry>) {
    let refs: Vec<Option<&str>> = vals.iter().map(|s| Some(s.as_str())).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(refs);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), ctx))
        .expect("validity mask");
    let slice = DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    };
    let mut reg = DictRegistry::default();
    let slot = reg.register(slice);
    (
        slot,
        vec![CompactWorkerRegistry::from_registry_for_test(reg)],
    )
}

/// Builds deterministic synthetic [`CompactHashRecord`]s for `keys` distinct
/// keys with counts `base_count + 1 ..= base_count + keys`.
fn build_records(
    seed: u64,
    code_start: u32,
    keys: u32,
    base_count: u64,
    dict_slot: u32,
) -> Vec<(u32, CompactPartitionBlocks)> {
    let mut recs = Vec::with_capacity(keys as usize);
    for i in 0..keys {
        recs.push(CompactHashRecord {
            hash: seed.wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
            count: base_count + u64::from(i) + 1,
            dict_slot,
            code: code_start + i,
        });
    }
    vec![(0_u32, CompactPartitionBlocks::from(recs))]
}

/// Verifies that sparse partitions inside a large retained
/// [`CompactHashBucketTable`] enumerate ONLY live touched slots (`occupied`
/// visits instead of `slots.len()`), while dense partitions transition
/// seamlessly to full-table branchless extraction with exact Top-K results.
#[test]
fn sparse_touched_bucket_extraction_skips_empty_slots_and_matches_dense_exact() {
    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let dict_vals: Vec<String> = (0..10_000_usize).map(|i| format!("key_{i:05}")).collect();
    let (dict_slot, workers) = register_worker_dict(&dict_vals, &mut ctx);

    let mut table = CompactHashBucketTable::new();
    let mut table_res = FusedReservation::new("sparse_extract_tbl", &pool);
    // Pre-size to 65,536 buckets (2 MiB, sparse touched cap = 8,192).
    table
        .reserve_bounded(40_000, &mut table_res, 0)
        .expect("reserve 65,536 buckets");
    assert_eq!(table.bucket_capacity(), 65_536);

    // Sparse partition: 48 live keys inside a 65,536-slot table (0.07% fill).
    let sparse_chunks = build_records(0x1234_0000_0000_0000, 0, 48, 100, dict_slot);
    table
        .ingest_partition(&sparse_chunks, &mut table_res, 0, None)
        .expect("ingest sparse");
    assert_eq!(table.occupied(), 48);

    let spec = DictTopKSpec {
        limit: 5,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let (sparse_cands, sparse_res) = table
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: &sparse_chunks,
            workers: &workers,
            spec,
            global_floor: None,
            cancel: None,
            pool: &pool,
            exec_ctx: Some(&mut ctx),
            render_metrics: None,
        })
        .expect("extract sparse");
    assert_eq!(table.sparse_extract_passes(), 1);
    assert_eq!(
        table.extract_slots_visited(),
        48,
        "sparse extraction must visit only occupied touched slots, not all 65,536 slots"
    );
    let mut sparse_counts: Vec<(u32, u64)> =
        sparse_cands.iter().map(|c| (c.code, c.count)).collect();
    sparse_counts.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    assert_eq!(
        sparse_counts,
        vec![(47, 148), (46, 147), (45, 146), (44, 145), (43, 144)]
    );
    drop(sparse_cands);
    drop(sparse_res);

    // Dense partition on the same retained table: 10,000 keys > 8,192 touched cap.
    let dense_chunks = build_records(0x5678_0000_0000_0000, 0, 10_000, 0, dict_slot);
    table
        .ingest_partition(&dense_chunks, &mut table_res, 0, None)
        .expect("ingest dense");
    assert_eq!(table.occupied(), 10_000);
    let (dense_cands, dense_res) = table
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: &dense_chunks,
            workers: &workers,
            spec,
            global_floor: None,
            cancel: None,
            pool: &pool,
            exec_ctx: Some(&mut ctx),
            render_metrics: None,
        })
        .expect("extract dense");
    assert_eq!(table.sparse_extract_passes(), 0);
    assert_eq!(table.extract_slots_visited(), 65_536);
    let mut dense_counts: Vec<(u32, u64)> = dense_cands.iter().map(|c| (c.code, c.count)).collect();
    dense_counts.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    assert_eq!(
        dense_counts,
        vec![
            (9_999, 10_000),
            (9_998, 9_999),
            (9_997, 9_998),
            (9_996, 9_997),
            (9_995, 9_996)
        ]
    );

    drop(dense_cands);
    drop(dense_res);
    drop(table_res);
    drop(table);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that [`CompactHashBucketTable`] reuses an admitted table across
/// segments/partitions even when Good-Turing overestimates multi-file duplicate
/// cardinality up to 2x `growth_limit`, and parks/reuses resident buffers
/// through [`oracle_region_depot`] across consecutive table lifetimes.
#[test]
fn compact_table_reuses_admitted_capacity_across_segments_and_depot() {
    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let dict_vals: Vec<String> = (0..3_000_usize).map(|i| format!("seg_{i:05}")).collect();
    let (dict_slot, workers) = register_worker_dict(&dict_vals, &mut ctx);

    // Segment 1: 2,500 distinct keys -> allocates 4,096 buckets (growth_limit = 2,867).
    let seg1 = build_records(0xA100_0000_0000_0000, 0, 2_500, 0, dict_slot);
    let mut table = CompactHashBucketTable::new();
    let mut res = FusedReservation::new("seg_reuse_tbl", &pool);
    table
        .ingest_partition(&seg1, &mut res, 0, None)
        .expect("ingest segment 1");
    assert_eq!(table.bucket_capacity(), 4_096);
    table.reset_counters();

    // Segment 2: 2,600 distinct keys duplicated across 2 worker chunks (5,200
    // total records). A 256-record sample sees almost all singletons and
    // estimates ~5,000 keys (> growth_limit 2,867, <= 2 * 2,867 = 5,734).
    // Retained-table-first ingest proves all 2,600 keys fit with ZERO alloc.
    let seg2_chunk_a = build_records(0xB200_0000_0000_0000, 0, 2_600, 0, dict_slot);
    let seg2_chunk_b = build_records(0xB200_0000_0000_0000, 0, 2_600, 10, dict_slot);
    let seg2 = vec![
        (0_u32, seg2_chunk_a.into_iter().next().expect("a").1),
        (0_u32, seg2_chunk_b.into_iter().next().expect("b").1),
    ];
    table
        .ingest_partition(&seg2, &mut res, 0, None)
        .expect("ingest segment 2 into retained table");
    assert_eq!(table.bucket_capacity(), 4_096);
    assert_eq!(table.occupied(), 2_600);
    assert_eq!(table.table_allocation_bytes(), 0);
    assert_eq!(table.ingest_table_growths(), 0);
    assert_eq!(table.relocated_live_buckets(), 0);

    // Dropping the table returns its 128 KiB slot buffer to `oracle_region_depot`.
    let depot = oracle_region_depot();
    let returns_before = depot.returned_bytes();
    drop(res);
    drop(table);
    assert!(
        depot.returned_bytes() > returns_before,
        "dropping CompactHashBucketTable must park >= REGION_MIN slot buffer in depot"
    );

    // A second table requesting the same 4,096-slot class checks out from depot.
    let mut table2 = CompactHashBucketTable::new();
    let mut res2 = FusedReservation::new("seg_reuse_tbl_2", &pool);
    table2
        .ingest_partition(&seg1, &mut res2, 0, None)
        .expect("second table ingest");
    assert_eq!(table2.bucket_capacity(), 4_096);
    let (cands, cands_res) = table2
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: &seg1,
            workers: &workers,
            spec: DictTopKSpec {
                limit: 3,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            global_floor: None,
            cancel: None,
            pool: &pool,
            exec_ctx: Some(&mut ctx),
            render_metrics: None,
        })
        .expect("extract from reused depot table");
    assert_eq!(cands.len(), 3);
    drop(cands);
    drop(cands_res);
    drop(res2);
    drop(table2);
    assert_eq!(pool.reserved(), 0);
}

/// Seeds a [`CompactGlobalCountFloor`] of capacity `limit` from `(key, count)`
/// observations through [`DictGroupAccumulator`] and returns the floor and its
/// backing [`FusedReservation`].
///
/// # Panics
///
/// Panics if reserving the floor or feeding synthetic test rows fails.
fn seed_global_floor(
    pool: &Arc<dyn MemoryPool>,
    limit: usize,
    entries: &[(&str, usize)],
) -> (CompactGlobalCountFloor, FusedReservation) {
    let mut floor_res = FusedReservation::new("floor_test", pool);
    let global_floor =
        CompactGlobalCountFloor::try_new_reserved(limit, &mut floor_res).expect("global floor");
    let mut dummy_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    let field = Arc::new(arrow::datatypes::Field::new(
        "k",
        arrow::datatypes::DataType::Utf8,
        true,
    ));
    for &(key, count) in entries {
        let arr: arrow::array::ArrayRef =
            Arc::new(arrow::array::StringArray::from(vec![Some(key); count]));
        dummy_acc
            .consume_fallback_arrow(&arr, None, &field, None, None)
            .expect("consume floor seed rows");
    }
    global_floor.observe_accumulator_counts(&dummy_acc, 0);
    (global_floor, floor_res)
}

/// Builds a sparse partition containing a deliberate 64-bit hash collision at
/// the floor boundary, additional floor ties, one key strictly above the floor,
/// and one key strictly below the floor.
fn build_floor_tie_collision_chunks(dict_slot: u32) -> Vec<(u32, CompactPartitionBlocks)> {
    let colliding_hash = 0xDEAD_BEEF_1111_2222_u64;
    let records = vec![
        CompactHashRecord {
            hash: colliding_hash,
            count: 50,
            dict_slot,
            code: 3, // "delta"
        },
        CompactHashRecord {
            hash: colliding_hash,
            count: 50,
            dict_slot,
            code: 0, // "alpha"
        },
        CompactHashRecord {
            hash: 0x2222_3333_4444_5555,
            count: 50,
            dict_slot,
            code: 2, // "charlie"
        },
        CompactHashRecord {
            hash: 0x3333_4444_5555_6666,
            count: 80,
            dict_slot,
            code: 1, // "bravo"
        },
        CompactHashRecord {
            hash: 0x4444_5555_6666_7777,
            count: 49,
            dict_slot,
            code: 4, // "echo"
        },
        CompactHashRecord {
            hash: 0x5555_6666_7777_8888,
            count: 50,
            dict_slot,
            code: 5, // "foxtrot"
        },
    ];
    vec![(0_u32, CompactPartitionBlocks::from(records))]
}

/// Shared test fixture for verifying exact Top-K floor propagation and lexical
/// tie-breaking across `ASC` and `DESC` orderings.
struct FloorTieFixture<'a> {
    /// Table under test populated with the colliding/tied partition.
    table: &'a mut CompactHashBucketTable,
    /// Source partition chunks backing dictionary lookup resolution.
    chunks: &'a [(u32, CompactPartitionBlocks)],
    /// Worker dictionary registries for decoding candidate codes.
    workers: &'a [CompactWorkerRegistry],
    /// Global count floor seeded ahead of extraction.
    global_floor: &'a CompactGlobalCountFloor,
    /// Shared memory pool tracking extraction and emission reservations.
    pool: &'a Arc<dyn MemoryPool>,
    /// Vortex execution context for VarBinView dictionary lookup.
    ctx: &'a mut vortex::array::ExecutionCtx,
}

impl FloorTieFixture<'_> {
    /// Extracts Top-K candidates under [`Self::global_floor`], asserts
    /// below-floor pruning and sparse traversal, reduces via the compact emit
    /// pipeline, and checks the exact lexical tie-break ordering (`key_desc`).
    ///
    /// # Panics
    ///
    /// Panics if candidate extraction, emission, or any assertion fails.
    fn assert_tie_ordering(&mut self, key_desc: bool, expected: &[&str]) {
        let spec = DictTopKSpec {
            limit: 3,
            count_agg_idx: 0,
            key_tie_break: Some((key_desc, false)),
        };
        let (cands, cands_res) = self
            .table
            .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                part_chunks: self.chunks,
                workers: self.workers,
                spec,
                global_floor: Some(self.global_floor),
                cancel: None,
                pool: self.pool,
                exec_ctx: Some(self.ctx),
                render_metrics: None,
            })
            .expect("extract floor ties");
        assert!(self.table.sparse_extract_passes() >= 1);
        // "echo" (49 < 50) must be pruned; all 5 keys with count >= 50 survive.
        let mut codes: Vec<(u32, u64)> = cands.iter().map(|c| (c.code, c.count)).collect();
        codes.sort_unstable();
        assert_eq!(codes, vec![(0, 50), (1, 80), (2, 50), (3, 50), (5, 50)]);

        // Reduce globally via emit pipeline and check exact tie ordering.
        let schema = Arc::new(arrow::datatypes::Schema::new(vec![
            arrow::datatypes::Field::new("k", arrow::datatypes::DataType::Utf8, true),
            arrow::datatypes::Field::new("c", arrow::datatypes::DataType::Int64, false),
        ]));
        let mut out_res = FusedReservation::new("emit_out", self.pool);
        let batch = super::reduce_and_emit_compact_top_k_candidates(
            cands,
            cands_res,
            super::CompactLateReduceCtx {
                workers: self.workers,
                opts: &super::CompactEmitOpts {
                    total_null_count: 0,
                    has_null_group: false,
                    aggs: &[DictGroupAggKind::CountStar],
                    top_k: spec,
                    output_schema: &schema,
                    key_output_type: &arrow::datatypes::DataType::Utf8,
                },
                exec_ctx: Some(self.ctx),
                cancel: None,
                pool: self.pool,
                render_metrics: None,
            },
            &mut out_res,
        )
        .expect("emit tie batch");
        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .expect("utf8 keys");
        let got: Vec<&str> = (0..batch.num_rows()).map(|i| keys.value(i)).collect();
        assert_eq!(got, expected);
        drop(batch);
        drop(out_res);
    }
}

/// Verifies exact Top-K candidate floor propagation and lexical tie-breaking
/// (both `ASC` and `DESC`) at the floor boundary, including
/// [`CompactGlobalCountFloor::observe_accumulator_counts`], sparse Round 2
/// boundary-hash handling, and hash-collision disambiguation.
#[test]
fn top_k_floor_propagation_preserves_exact_ties_and_collisions() {
    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let dict_vals: Vec<String> = vec![
        "alpha".into(),
        "bravo".into(),
        "charlie".into(),
        "delta".into(),
        "echo".into(),
        "foxtrot".into(),
    ];
    let (dict_slot, workers) = register_worker_dict(&dict_vals, &mut ctx);

    // Seed global floor with 3 distinct keys of counts 50, 60, 70 -> floor == 50.
    let (global_floor, floor_res) = seed_global_floor(&pool, 3, &[("x", 50), ("y", 60), ("z", 70)]);
    assert_eq!(global_floor.floor(), 50);

    let chunks = build_floor_tie_collision_chunks(dict_slot);
    let mut table = CompactHashBucketTable::new();
    let mut tbl_res = FusedReservation::new("floor_tie_tbl", &pool);
    table
        .reserve_bounded(1_024, &mut tbl_res, 0)
        .expect("reserve 2,048 slots");
    table
        .ingest_partition(&chunks, &mut tbl_res, 0, None)
        .expect("ingest floor tie partition");

    let mut fixture = FloorTieFixture {
        table: &mut table,
        chunks: &chunks,
        workers: &workers,
        global_floor: &global_floor,
        pool: &pool,
        ctx: &mut ctx,
    };
    fixture.assert_tie_ordering(false, &["bravo", "alpha", "charlie"]);
    fixture.assert_tie_ordering(true, &["bravo", "foxtrot", "delta"]);

    drop(floor_res);
    drop(tbl_res);
    drop(table);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies tight-budget OOM rejection during growth replacement and
/// cooperative cancellation during sparse extraction both settle
/// `pool.reserved()` cleanly to `0`.
#[test]
fn tight_budget_oom_growth_and_sparse_cancel_settle_to_zero() {
    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let dict_vals: Vec<String> = (0..256_usize).map(|i| format!("oom_{i:04}")).collect();
    let (dict_slot, workers) = register_worker_dict(&dict_vals, &mut ctx);

    // Pool admits 1,024-slot table (~32.5 KiB) but rejects 4,096-slot growth (~130 KiB).
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(48 * 1024));
    let mut table = CompactHashBucketTable::new();
    let mut res = FusedReservation::new("oom_growth_tbl", &tight_pool);
    table
        .reserve_bounded(512, &mut res, 0)
        .expect("initial 1,024-slot table fits in 48 KiB pool");
    assert_eq!(table.bucket_capacity(), 1_024);

    // Growth request exceeding pool releases prior buffers and returns OOM cleanly.
    let oom_err = table
        .reserve_bounded(2_500, &mut res, 0)
        .expect_err("4,096-slot growth must fail under 48 KiB pool");
    assert!(matches!(oom_err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(table.bucket_capacity(), 0);
    assert_eq!(res.reserved(), 0);

    // Re-reserve inside budget and verify cancellation during sparse extraction settles to 0.
    table
        .reserve_bounded(512, &mut res, 0)
        .expect("re-reserve fits after OOM cleanup");
    let chunks = build_records(0x7777_0000_0000_0000, 0, 32, 10, dict_slot);
    table
        .ingest_partition(&chunks, &mut res, 0, None)
        .expect("ingest sparse chunks");

    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancel_err = table
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: &chunks,
            workers: &workers,
            spec: DictTopKSpec {
                limit: 5,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            global_floor: None,
            cancel: Some(&cancel),
            pool: &tight_pool,
            exec_ctx: Some(&mut ctx),
            render_metrics: None,
        })
        .err()
        .expect("cancelled sparse extraction must fail");
    assert!(matches!(cancel_err, DataFusionError::Execution(_)));

    // Also verify candidate vector tight-budget OOM settles cleanly to 0.
    let tiny_cand_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16));
    let cand_oom = table
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: &chunks,
            workers: &workers,
            spec: DictTopKSpec {
                limit: 5,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            global_floor: None,
            cancel: None,
            pool: &tiny_cand_pool,
            exec_ctx: Some(&mut ctx),
            render_metrics: None,
        })
        .err()
        .expect("16-byte pool must reject candidate heap");
    assert!(matches!(cand_oom, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tiny_cand_pool.reserved(), 0);

    drop(res);
    drop(table);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies Round 2 sparse remaining-bucket extraction (`scan_remaining_sparse`)
/// with boundary-hash deduplication when a Round-1 hash collision splits counts
/// below the remaining unresolved buckets inside a large sparse table.
#[test]
fn sparse_round2_remaining_scan_and_boundary_dedup_exact() {
    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let dict_vals: Vec<String> = (0..120_usize).map(|i| format!("r2_{i:04}")).collect();
    let (dict_slot, workers) = register_worker_dict(&dict_vals, &mut ctx);

    // Put 32 colliding buckets in Round 1 (each with 2 keys of count 5 -> bucket
    // total_count = 10, exact key count = 5), plus 40 distinct single-source
    // buckets of count 8 (so after Round 1 resolves exact counts == 5,
    // max_remaining_unresolved == 8 > floor_after_round1 == 5 -> Round 2 runs!).
    let mut recs = Vec::new();
    for b in 0..32_u32 {
        let h = 0x1000_0000_u64 + u64::from(b) * 0x1001;
        recs.push(CompactHashRecord {
            hash: h,
            count: 5,
            dict_slot,
            code: b * 2,
        });
        recs.push(CompactHashRecord {
            hash: h,
            count: 5,
            dict_slot,
            code: b * 2 + 1,
        });
    }
    for i in 0..40_u32 {
        recs.push(CompactHashRecord {
            hash: 0x9000_0000_u64 + u64::from(i) * 0x1001,
            count: 8,
            dict_slot,
            code: 64 + i,
        });
    }
    let chunks = vec![(0_u32, CompactPartitionBlocks::from(recs))];

    let mut table = CompactHashBucketTable::new();
    let mut tbl_res = FusedReservation::new("sparse_r2_tbl", &pool);
    // 4,096 slots -> sparse touched cap = 512 >> 72 occupied buckets.
    table
        .reserve_bounded(2_500, &mut tbl_res, 0)
        .expect("reserve 4,096 slots");
    table
        .ingest_partition(&chunks, &mut tbl_res, 0, None)
        .expect("ingest sparse r2");
    assert_eq!(table.occupied(), 72);

    let (cands, cands_res) = table
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: &chunks,
            workers: &workers,
            spec: DictTopKSpec {
                limit: 4,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            global_floor: None,
            cancel: None,
            pool: &pool,
            exec_ctx: Some(&mut ctx),
            render_metrics: None,
        })
        .expect("extract sparse round 2");

    // Both Round 1 and Round 2 ran via sparse touched-bucket enumeration!
    assert_eq!(table.sparse_extract_passes(), 2);
    assert_eq!(table.extract_slots_visited(), 72 * 2);
    assert!(cands.iter().all(|c| c.count == 8));
    assert_eq!(cands.len(), 40);

    drop(cands);
    drop(cands_res);
    drop(tbl_res);
    drop(table);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that [`CompactGlobalCountFloor::try_new_reserved_bounded`] skips
/// reservation and allocation completely when `group_upper_bound <= limit`
/// (even for huge `LIMIT` under a tiny pool) and bounds allocation to
/// `limit.min(group_upper_bound)` otherwise, settling `pool.reserved()` to 0.
#[test]
fn global_count_floor_bounded_skips_when_groups_fit_limit() {
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16));
    let mut tiny_res = FusedReservation::new("floor_skip_tiny", &tiny_pool);
    assert!(
        CompactGlobalCountFloor::try_new_reserved_bounded(10_000_000, 500, &mut tiny_res)
            .expect("group_upper_bound < limit skips floor")
            .is_none()
    );
    assert_eq!(tiny_res.reserved(), 0);
    assert!(
        CompactGlobalCountFloor::try_new_reserved_bounded(500, 500, &mut tiny_res)
            .expect("group_upper_bound == limit skips floor")
            .is_none()
    );
    assert_eq!(tiny_res.reserved(), 0);
    assert!(
        CompactGlobalCountFloor::try_new_reserved_bounded(0, 500, &mut tiny_res)
            .expect("limit == 0 skips floor")
            .is_none()
    );
    assert_eq!(tiny_res.reserved(), 0);
    drop(tiny_res);
    assert_eq!(tiny_pool.reserved(), 0);

    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));
    let mut ok_res = FusedReservation::new("floor_bounded_ok", &ok_pool);
    let floor = CompactGlobalCountFloor::try_new_reserved_bounded(8, 32, &mut ok_res)
        .expect("bounded floor allocation")
        .expect("floor active when group_upper_bound > limit");
    assert_eq!(ok_res.reserved(), 8 * size_of::<std::cmp::Reverse<u64>>());
    for c in 1_u64..=12 {
        floor.observe_count(c * 10);
    }
    assert_eq!(floor.floor(), 50);
    drop(floor);
    drop(ok_res);
    assert_eq!(ok_pool.reserved(), 0);
}
