//! Focused unit and regression tests for [`CompactHashBucketTable`] sparse
//! touched-bucket extraction, depot-backed table reuse across segments, exact
//! Top-K floor propagation and tie-breaking, and tight-budget OOM settlement.

use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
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

/// Builds deterministic uniform-count [`CompactHashRecord`]s for `keys`
/// distinct keys all sharing `count`.
fn build_uniform_records(
    seed: u64,
    keys: u32,
    count: u64,
    dict_slot: u32,
) -> Vec<(u32, CompactPartitionBlocks)> {
    let recs: Vec<CompactHashRecord> = (0..keys)
        .map(|i| CompactHashRecord {
            hash: seed.wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
            count,
            dict_slot,
            code: i,
        })
        .collect();
    vec![(0_u32, CompactPartitionBlocks::from(recs))]
}

/// Runs Top-K candidate extraction on `table`, drops the candidate reservation,
/// and returns `(code, count)` pairs sorted descending by count then ascending
/// by code.
///
/// # Panics
///
/// Panics if candidate extraction fails.
fn extract_sorted_counts_for_test(
    table: &mut CompactHashBucketTable,
    chunks: &[(u32, CompactPartitionBlocks)],
    workers: &[CompactWorkerRegistry],
    spec: DictTopKSpec,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut vortex::array::ExecutionCtx,
) -> Vec<(u32, u64)> {
    let (cands, cands_res) = table
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: chunks,
            workers,
            spec,
            global_floor: None,
            cancel: None,
            pool,
            exec_ctx: Some(ctx),
            render_metrics: None,
        })
        .expect("extract candidates");
    let mut counts: Vec<(u32, u64)> = cands.iter().map(|c| (c.code, c.count)).collect();
    counts.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drop(cands);
    drop(cands_res);
    counts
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

    let spec = DictTopKSpec {
        limit: 5,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };

    // Sparse partition: 48 live keys inside a 65,536-slot table (0.07% fill).
    let sparse_chunks = build_records(0x1234_0000_0000_0000, 0, 48, 100, dict_slot);
    table
        .ingest_partition(&sparse_chunks, &mut table_res, 0, None)
        .expect("ingest sparse");
    assert_eq!(table.occupied(), 48);
    let sparse_counts =
        extract_sorted_counts_for_test(&mut table, &sparse_chunks, &workers, spec, &pool, &mut ctx);
    assert_eq!(table.sparse_extract_passes(), 1);
    assert_eq!(
        table.extract_slots_visited(),
        48,
        "sparse extraction must visit only occupied touched slots, not all 65,536 slots"
    );
    assert_eq!(
        sparse_counts,
        vec![(47, 148), (46, 147), (45, 146), (44, 145), (43, 144)]
    );

    // Skewed/ascending dense partition on the same retained table: 10,000 keys >
    // 8,192 touched cap. Adaptive `hot_floor` compaction retains only hot buckets
    // and extracts exact Top-5 while visiting strictly fewer than 65,536 slots.
    let dense_chunks = build_records(0x5678_0000_0000_0000, 0, 10_000, 0, dict_slot);
    table
        .ingest_partition(&dense_chunks, &mut table_res, 0, None)
        .expect("ingest dense");
    assert_eq!(table.occupied(), 10_000);
    let dense_counts =
        extract_sorted_counts_for_test(&mut table, &dense_chunks, &workers, spec, &pool, &mut ctx);
    assert_eq!(table.sparse_extract_passes(), 1);
    assert!(
        table.extract_slots_visited() < 65_536,
        "adaptive hot-bucket compaction must skip cold slots, visited={}",
        table.extract_slots_visited()
    );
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

    // Uniform-count dense partition: 10,000 keys all with count=5 cannot raise
    // `hot_floor`, cleanly falling back to a full dense table scan.
    let uniform_chunks = build_uniform_records(0x9ABC_0000_0000_0000, 10_000, 5, dict_slot);
    table
        .ingest_partition(&uniform_chunks, &mut table_res, 0, None)
        .expect("ingest uniform dense");
    assert_eq!(table.occupied(), 10_000);
    let uniform_counts = extract_sorted_counts_for_test(
        &mut table,
        &uniform_chunks,
        &workers,
        spec,
        &pool,
        &mut ctx,
    );
    assert_eq!(table.sparse_extract_passes(), 0);
    // All 10,000 uniform keys tie at count=5, so dense Round 1 + dense Round 2
    // each scan the full 65,536-slot table to collect exact tie-break winners.
    assert_eq!(table.extract_slots_visited(), 65_536 * 2);
    assert!(uniform_counts.len() >= 5);
    assert!(uniform_counts.iter().all(|&(_, count)| count == 5));
    let mut uniform_codes: Vec<u32> = uniform_counts.iter().map(|&(code, _)| code).collect();
    uniform_codes.sort_unstable();
    assert_eq!(&uniform_codes[..5], &[0, 1, 2, 3, 4]);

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

/// Verifies that [`super::CompactFingerprintCollector`]'s bounded 2-way
/// count-aware pre-combiner absorbs repeated keys across multiple `Flat`
/// segments, preserves exact counts and 64-bit hash collision separation,
/// degrades cleanly under tight memory budgets, and settles `pool.reserved()`
/// to `0`.
#[test]
fn compact_front_precombiner_absorbs_duplicates_preserves_collisions_and_settles() {
    use super::CompactFingerprintCollector;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
    };
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut collector = CompactFingerprintCollector::new(&[DictGroupAggKind::CountStar], 8);
    let mut res = FusedReservation::new("front_combiner", &pool);

    let vals: Vec<String> = (0..64_usize).map(|i| format!("url-host-{i:02}")).collect();
    let mut offsets = vec![0_u32];
    let mut flat_bytes = Vec::new();
    for s in &vals {
        flat_bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(flat_bytes.len()).expect("offset fits u32"));
    }
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(vals.len());
    let codes: Vec<u32> = (0..vals.len())
        .flat_map(|i| {
            let c = u32::try_from(i).expect("fits");
            [c, c]
        })
        .collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("count flat");

    // Flush 5 distinct cached FlatDict instances with identical keys ->
    // pre-combiner absorbs cross-segment duplicates before partition blocks.
    let cache = ImmutableFileCache::new(4 << 20, None);
    for seg in 0..5_u32 {
        let key = FlatDictKey {
            tenant_id: wyrd_spec::DataTenantId::new_v7(),
            object: ObjectIdentity::from_path(&format!("warehouse/hits/front_{seg}.vortex"), None),
            col_id: seg,
            dict_slice_id: 0,
        };
        let flat = FlatDict {
            offsets: vortex::buffer::Buffer::from(offsets.clone()),
            bytes: flat_bytes.clone(),
            is_sorted: true,
            empty_code: None,
            is_binary: false,
        };
        let CacheOutcome::Cached(entry) = cache
            .get_or_insert_flat_dict_cancellable(key, 8192, None, || Ok::<_, ()>(flat))
            .expect("cache flat dict")
        else {
            panic!("expected cached flat dict");
        };
        collector
            .consume_live_codes_with_reservation(
                DictValuesSlice::Flat(RetainedFlatDict::Cached(entry)),
                &counter,
                None,
                Some((&mut res, 0)),
            )
            .expect("consume flat into compact collector");
    }
    assert!(
        collector.front_absorbed() >= 64 * 4,
        "pre-combiner must absorb cross-segment repeats, got {}",
        collector.front_absorbed()
    );

    // Flush into partitions and verify exact total counts per key across all
    // emitted records, plus zero reservation settlement on drop.
    collector
        .finalize_fallback_into_partitions(&mut res)
        .expect("finalize front combiner");
    let (registry, partitions, _null_cnt, _has_null) = collector.into_parts();
    let mut totals: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut inline_buf = [0_u8; crate::oracle::fused::keys::strings::INLINE_STR_MAX];
    let mut block_buf = Vec::new();
    for blocks in &partitions {
        for block in blocks.blocks() {
            for rec in block {
                let key = registry
                    .resolve_bytes_into(
                        rec.dict_slot,
                        rec.code,
                        &mut inline_buf,
                        &mut block_buf,
                        None,
                        &mut |_| Ok(()),
                    )
                    .expect("resolve key");
                *totals
                    .entry(String::from_utf8(key.to_vec()).expect("utf8"))
                    .or_insert(0) += rec.count;
            }
        }
    }
    assert_eq!(totals.len(), 64);
    assert!(totals.values().all(|&c| c == 10));
    drop((partitions, registry, res));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies O(1) full-partition elimination when `max_bucket_count < global_floor`
/// (zero buckets scanned, exact `globally_eliminated_candidates` accounting),
/// exact tie preservation when `max_bucket_count == global_floor`, and exact
/// `pool.reserved() == 0` settlement.
#[test]
fn compact_table_max_bucket_fast_exit_and_tie_boundary() {
    use super::CompactTopKRenderMetrics;

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));

    let dict_vals: Vec<String> = (0..128_usize).map(|i| format!("k_{i:04}")).collect();
    let (dict_slot, workers) = register_worker_dict(&dict_vals, &mut ctx);
    // Counts 1..=128 -> max_bucket_count = 128.
    let chunks = build_records(0xABCD_0000_0000_0000, 0, 128, 0, dict_slot);
    let spec = DictTopKSpec {
        limit: 4,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };

    let mut table = CompactHashBucketTable::new();
    let mut table_res = FusedReservation::new("fast_exit_tbl", &pool);
    table
        .reserve_bounded(2_048, &mut table_res, 0)
        .expect("reserve table");
    table
        .ingest_partition(&chunks, &mut table_res, 0, None)
        .expect("ingest partition");
    assert_eq!(table.occupied(), 128);

    // Global floor of 200 > max_bucket_count (128) -> O(1) fast-exit, 0 slots visited.
    let mut floor_high_res = FusedReservation::new("floor_high", &pool);
    let floor_high =
        CompactGlobalCountFloor::try_new_reserved(4, &mut floor_high_res).expect("floor high");
    for c in [200_u64, 210, 220, 230] {
        floor_high.observe_count(c);
    }
    let metrics = CompactTopKRenderMetrics::default();
    let (empty_cands, empty_res) = table
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: &chunks,
            workers: &workers,
            spec,
            global_floor: Some(&floor_high),
            cancel: None,
            pool: &pool,
            exec_ctx: Some(&mut ctx),
            render_metrics: Some(&metrics),
        })
        .expect("fast-exit extract");
    assert!(empty_cands.is_empty());
    assert_eq!(table.extract_slots_visited(), 0);
    assert_eq!(
        metrics
            .globally_eliminated_candidates
            .load(std::sync::atomic::Ordering::Relaxed),
        128
    );
    drop((empty_cands, empty_res, floor_high, floor_high_res));

    // Global floor of 128 == max_bucket_count (128) -> boundary tie must NOT be skipped.
    let mut floor_tie_res = FusedReservation::new("floor_tie", &pool);
    let floor_tie =
        CompactGlobalCountFloor::try_new_reserved(4, &mut floor_tie_res).expect("floor tie");
    for c in [128_u64, 150, 160, 170] {
        floor_tie.observe_count(c);
    }
    let (tie_cands, tie_res) = table
        .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
            part_chunks: &chunks,
            workers: &workers,
            spec,
            global_floor: Some(&floor_tie),
            cancel: None,
            pool: &pool,
            exec_ctx: Some(&mut ctx),
            render_metrics: None,
        })
        .expect("tie-boundary extract");
    assert_eq!(tie_cands.len(), 1);
    assert_eq!((tie_cands[0].code, tie_cands[0].count), (127, 128));
    assert!(table.extract_slots_visited() > 0);

    drop((
        tie_cands,
        tie_res,
        floor_tie,
        floor_tie_res,
        table_res,
        table,
    ));
    assert_eq!(pool.reserved(), 0);
}

/// Builds a front-coded fingerprint entry with caller-supplied 128-bit
/// fingerprints backed by front-coded `entries` for forced-collision tests.
fn build_forced_fp_entry(
    entries: &[&str],
    fps: Vec<[u64; 2]>,
    pool: &Arc<dyn MemoryPool>,
) -> Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry> {
    use crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry;
    use crate::storage::file_cache::DictFingerprintTable;
    use vortex::array::IntoArray as _;

    let mut encoded: Vec<Vec<u8>> = Vec::with_capacity(entries.len());
    let mut prev: &[u8] = &[];
    for (idx, s) in entries.iter().enumerate() {
        let bytes = s.as_bytes();
        if idx % 32 == 0 {
            encoded.push(bytes.to_vec());
        } else {
            let shared = prev
                .iter()
                .zip(bytes.iter())
                .take_while(|(a, b)| a == b)
                .count()
                .min(127);
            let mut enc = Vec::with_capacity(1 + bytes.len() - shared);
            enc.push(u8::try_from(shared).expect("shared fits u7"));
            enc.extend_from_slice(&bytes[shared..]);
            encoded.push(enc);
        }
        prev = bytes;
    }
    let arr = vortex::array::arrays::VarBinArray::from_iter(
        encoded.iter().map(|b| Some(b.as_slice())),
        vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::NonNullable),
    )
    .into_array();
    Arc::new(
        CachedFrontCodedFingerprintsEntry::new_for_test(
            DictFingerprintTable {
                fingerprints: fps.into_boxed_slice(),
                validity: None,
            },
            arr,
        )
        .with_pool_for_test(Arc::clone(pool)),
    )
}

/// Runs compact final merge (`CompactHashBucketTable` +
/// `reduce_and_emit_compact_top_k_candidates`) across all partitions produced by
/// `collector` and returns `(key -> count)` for assertions.
fn merge_collector_to_map(
    collector: super::CompactFingerprintCollector,
    limit: usize,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut vortex::array::ExecutionCtx,
) -> std::collections::HashMap<String, i64> {
    let (reg, parts, null_cnt, has_null) = collector.into_parts();
    let workers = vec![reg];
    let spec = DictTopKSpec {
        limit,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let mut tbl = CompactHashBucketTable::new();
    let mut tbl_res = FusedReservation::new("coll_merge_tbl", pool);
    let mut all_cands = Vec::new();
    let mut all_cands_res = FusedReservation::new("coll_merge_cands", pool);
    for p in parts {
        if p.is_empty() {
            continue;
        }
        let chunks = vec![(0_u32, p)];
        tbl.ingest_partition(&chunks, &mut tbl_res, 0, None)
            .expect("ingest colliding partition");
        let (mut cands, cands_res) = tbl
            .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                part_chunks: &chunks,
                workers: &workers,
                spec,
                global_floor: None,
                cancel: None,
                pool,
                exec_ctx: Some(ctx),
                render_metrics: None,
            })
            .expect("extract colliding candidates");
        all_cands.append(&mut cands);
        all_cands_res
            .sync_exact(super::compact_candidates_allocated_bytes(&all_cands))
            .expect("sync combined candidates");
        drop((cands_res, chunks));
    }
    let schema = Arc::new(arrow::datatypes::Schema::new(vec![
        arrow::datatypes::Field::new("k", arrow::datatypes::DataType::Utf8, true),
        arrow::datatypes::Field::new("c", arrow::datatypes::DataType::Int64, false),
    ]));
    let mut out_res = FusedReservation::new("coll_merge_out", pool);
    let batch = super::reduce_and_emit_compact_top_k_candidates(
        all_cands,
        all_cands_res,
        super::CompactLateReduceCtx {
            workers: &workers,
            opts: &super::CompactEmitOpts {
                total_null_count: null_cnt,
                has_null_group: has_null,
                aggs: &[DictGroupAggKind::CountStar],
                top_k: spec,
                output_schema: &schema,
                key_output_type: &arrow::datatypes::DataType::Utf8,
            },
            exec_ctx: Some(ctx),
            cancel: None,
            pool,
            render_metrics: None,
        },
        &mut out_res,
    )
    .expect("emit colliding final merge");
    let keys = batch
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::StringArray>()
        .expect("utf8 keys");
    let cnts = batch
        .column(1)
        .as_any()
        .downcast_ref::<arrow::array::Int64Array>()
        .expect("i64 counts");
    let mut out = std::collections::HashMap::new();
    for i in 0..batch.num_rows() {
        out.insert(keys.value(i).to_owned(), cnts.value(i));
    }
    drop((batch, out_res, tbl, tbl_res, workers));
    out
}

/// Verifies that identical primary and secondary 128-bit fingerprints for
/// unequal strings across distinct `FrontCodedFingerprints` dictionaries NEVER
/// falsely merge in [`super::CompactFingerprintCollector`]'s pre-combiner front,
/// survive compact eviction into partition blocks, and stay strictly separated
/// through final compact merge (while equal strings across dictionaries and
/// repeated same-provenance codes still combine cleanly).
#[test]
fn compact_front_and_final_merge_separate_forced_128bit_fingerprint_collisions() {
    use super::CompactFingerprintCollector;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    const COLL_FP: [u64; 2] = [0xDEAD_BEEF_CAFE_0004, 0x0123_4567_89AB_CDEF];
    const SHARED_FP: [u64; 2] = [0x1111_2222_3333_0008, 0xAAAA_BBBB_CCCC_DDDD];

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));

    let dict_a = build_forced_fp_entry(
        &["colliding-alpha-entry", "shared-heavy-hitter"],
        vec![COLL_FP, SHARED_FP],
        &pool,
    );
    let dict_b = build_forced_fp_entry(
        &["colliding-beta-entry", "shared-heavy-hitter"],
        vec![COLL_FP, SHARED_FP],
        &pool,
    );
    let dict_c = build_forced_fp_entry(&["colliding-gamma-entry"], vec![COLL_FP], &pool);

    let count_codes = |dict_len: usize, codes: &[u32]| {
        let mut c = SliceCodeCounter::default();
        c.prepare_for_dict(dict_len);
        c.consume_tile(PrimitiveTile {
            values: codes,
            validity: TileValidity::AllValid,
        })
        .expect("count codes");
        c
    };

    let mut collector = CompactFingerprintCollector::new(&[DictGroupAggKind::CountStar], 8);
    let mut res = FusedReservation::new("forced_fp128_front", &pool);

    // 1. dict_a: alpha (7), shared (9) -> populates front way 0 for COLL_FP.
    let mut codes_a = vec![0_u32; 7];
    codes_a.extend(std::iter::repeat_n(1_u32, 9));
    collector
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&dict_a)),
            &count_codes(2, &codes_a),
            None,
            Some((&mut res, 0)),
        )
        .expect("ingest dict_a");

    // 2. dict_b: beta (5, same COLL_FP!) + shared (9, equal bytes!) ->
    //    beta must NOT merge with alpha (enters way 1); shared MUST combine.
    let mut codes_b = vec![0_u32; 5];
    codes_b.extend(std::iter::repeat_n(1_u32, 9));
    collector
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&dict_b)),
            &count_codes(2, &codes_b),
            None,
            Some((&mut res, 0)),
        )
        .expect("ingest dict_b");

    // 3. dict_c: gamma (25, same COLL_FP!) -> evicts colder beta (5) to
    //    partition blocks while installing gamma (25) in front.
    collector
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&dict_c)),
            &count_codes(1, &[0_u32; 25]),
            None,
            Some((&mut res, 0)),
        )
        .expect("ingest dict_c");

    // 4. Repeat dict_a alpha (3) -> exact provenance fast path combines 7 + 3.
    collector
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&dict_a)),
            &count_codes(2, &[0_u32; 3]),
            None,
            Some((&mut res, 0)),
        )
        .expect("re-ingest dict_a");

    assert!(
        collector.front_absorbed() >= 2,
        "equal cross-dict and same-provenance keys must still absorb in front, got {}",
        collector.front_absorbed()
    );
    collector
        .finalize_fallback_into_partitions(&mut res)
        .expect("finalize colliding front");

    let got = merge_collector_to_map(collector, 10, &pool, &mut ctx);
    assert_eq!(got.len(), 4);
    assert_eq!(got.get("colliding-gamma-entry"), Some(&25));
    assert_eq!(got.get("shared-heavy-hitter"), Some(&18));
    assert_eq!(got.get("colliding-alpha-entry"), Some(&10));
    assert_eq!(got.get("colliding-beta-entry"), Some(&5));

    drop((res, dict_a, dict_b, dict_c));
    assert_eq!(pool.reserved(), 0);
}

/// Builds a cached `FlatDict` containing `n` unique keys across `num_parts`
/// radix partitions along with a 1-per-key `SliceCodeCounter`.
fn build_multi_part_flat_workload(
    n: usize,
    tag: u32,
) -> (
    DictValuesSlice,
    crate::oracle::fused::dictionary::front_light::SliceCodeCounter,
) {
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
    };
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    let mut offsets = Vec::with_capacity(n + 1);
    offsets.push(0_u32);
    let mut bytes = Vec::with_capacity(n * 16);
    for i in 0..n {
        let s = format!("sweep-k-{tag}-{i:06}");
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
    }
    let cache = ImmutableFileCache::new(4 << 20, None);
    let key = FlatDictKey {
        tenant_id: wyrd_spec::DataTenantId::new_v7(),
        object: ObjectIdentity::from_path(&format!("warehouse/hits/sweep_{tag}.vortex"), None),
        col_id: tag,
        dict_slice_id: 0,
    };
    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::from(offsets),
        bytes,
        is_sorted: true,
        empty_code: None,
        is_binary: false,
    };
    let CacheOutcome::Cached(entry) = cache
        .get_or_insert_flat_dict_cancellable(key, 8192, None, || Ok::<_, ()>(flat))
        .expect("cache flat dict")
    else {
        panic!("expected cached flat dict");
    };
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(n);
    let codes: Vec<u32> = (0..u32::try_from(n).expect("fits u32")).collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("count sweep codes");
    (
        DictValuesSlice::Flat(RetainedFlatDict::Cached(entry)),
        counter,
    )
}

/// Runs one `CompactFingerprintCollector` ingestion + finalization under a
/// `GreedyMemoryPool` capped at `limit_bytes`, returning `Ok(total_records)` on
/// success or `Err(DataFusionError::ResourcesExhausted)` on OOM while asserting
/// `pool.reserved() == 0` on drop in both outcomes.
fn run_compact_collector_under_pool_limit(
    dict_slice: &DictValuesSlice,
    counter: &crate::oracle::fused::dictionary::front_light::SliceCodeCounter,
    num_parts: usize,
    limit_bytes: usize,
) -> DataFusionResult<usize> {
    use super::CompactFingerprintCollector;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit_bytes));
    let mut collector = CompactFingerprintCollector::new(&[DictGroupAggKind::CountStar], num_parts);
    let mut res = FusedReservation::new("front_sweep", &pool);
    let run_res = collector
        .consume_live_codes_with_reservation(dict_slice.clone(), counter, None, Some((&mut res, 0)))
        .and_then(|()| collector.finalize_fallback_into_partitions(&mut res));
    let out = match run_res {
        Ok(()) => {
            let (reg, parts, _, _) = collector.into_parts();
            let populated = parts.iter().filter(|p| !p.is_empty()).count();
            assert_eq!(populated, num_parts);
            let total: usize = parts.iter().map(CompactPartitionBlocks::len).sum();
            drop((reg, parts, res));
            Ok(total)
        }
        Err(err) => {
            assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
            drop((collector, res));
            Err(err)
        }
    };
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must settle to 0 for limit_bytes={limit_bytes}"
    );
    out
}

/// Sweeps memory-pool limits across optional front admission, first-block
/// admission, and mid-ingest eviction boundaries with multiple populated
/// partitions (`P = 4` and `P = 8`), verifying zero avoidable OOM whenever
/// direct partition emission fits and exact `pool.reserved() == 0` settlement
/// across both success and OOM refusal.
#[test]
fn compact_front_pool_limit_sweep_avoids_preventable_oom_and_settles() {
    // 1. Small multi-partition workload (P = 4, 256 keys -> 4 first blocks ~= 262.6 KiB).
    //    Direct emission fits at ~266 KiB; old code admitted 256 KiB front at
    //    280..512 KiB and then OOMed during finalization!
    let (small_slice, small_counter) = build_multi_part_flat_workload(256, 1);
    let direct_4p_min = 4 * (65_544 + 4 * size_of::<Vec<CompactHashRecord>>()) + 2_048;
    for limit_bytes in [
        32 * 1024,
        128 * 1024,
        200 * 1024,
        direct_4p_min,
        280 * 1024,
        300 * 1024,
        320 * 1024,
        384 * 1024,
        512 * 1024,
        700 * 1024,
        768 * 1024,
        1024 * 1024,
    ] {
        let res =
            run_compact_collector_under_pool_limit(&small_slice, &small_counter, 4, limit_bytes);
        if limit_bytes >= direct_4p_min {
            assert_eq!(
                res.expect("no avoidable OOM when direct emission fits (4 parts)"),
                256,
                "limit_bytes={limit_bytes}"
            );
        } else {
            assert!(
                res.is_err(),
                "expected OOM below 4-block floor at {limit_bytes}"
            );
        }
    }

    // 2. 8-partition workload (512 keys -> 8 first blocks ~= 525.2 KiB).
    let (eight_slice, eight_counter) = build_multi_part_flat_workload(512, 2);
    let direct_8p_min = 8 * (65_544 + 4 * size_of::<Vec<CompactHashRecord>>()) + 4_096;
    for limit_bytes in [
        256 * 1024,
        400 * 1024,
        direct_8p_min,
        600 * 1024,
        768 * 1024,
        960 * 1024,
        1024 * 1024,
        1536 * 1024,
    ] {
        let res =
            run_compact_collector_under_pool_limit(&eight_slice, &eight_counter, 8, limit_bytes);
        if limit_bytes >= direct_8p_min {
            assert_eq!(
                res.expect("no avoidable OOM when direct emission fits (8 parts)"),
                512,
                "limit_bytes={limit_bytes}"
            );
        } else {
            assert!(
                res.is_err(),
                "expected OOM below 8-block floor at {limit_bytes}"
            );
        }
    }

    // 3. Mid-ingest eviction workload (P = 4, 12,000 unique keys -> ~8 blocks ~= 526 KiB):
    //    Even when pool admits front at start (768..1024 KiB), proactive front
    //    release during eviction prevents OOM at finalization!
    let (evict_slice, evict_counter) = build_multi_part_flat_workload(12_000, 3);
    for kib in (600..=1_112).step_by(32) {
        let limit_bytes = kib * 1024;
        assert_eq!(
            run_compact_collector_under_pool_limit(&evict_slice, &evict_counter, 4, limit_bytes)
                .expect("mid-ingest eviction sweep must avoid preventable OOM"),
            12_000,
            "limit_bytes={limit_bytes}"
        );
    }
}

/// Runs two 8-partition [`super::CompactFingerprintCollector`]s sharing one
/// 1,250 KiB [`GreedyMemoryPool`], each enabling its 256 KiB front and holding
/// `keys_per_part` keys per partition in distinct front sets, then draining
/// collector 1 (retaining its 8 partition blocks) before draining collector 2.
fn assert_two_8part_collectors_shared_1250kib_drain(keys_per_part: usize) {
    use super::CompactFingerprintCollector;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    const NUM_PARTS: usize = 8;
    const POOL_LIMIT: usize = 1_250 * 1024;
    let total_keys = NUM_PARTS * keys_per_part;
    assert!(total_keys <= 4_096, "one key per distinct 2-way front set");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(POOL_LIMIT));
    let strings: Vec<String> = (0..total_keys)
        .map(|i| format!("shared-pool-key-{i:04}"))
        .collect();
    let str_refs: Vec<&str> = strings.iter().map(String::as_str).collect();
    // Place each key into exact partition `p = i % 8` (top 3 bits) and distinct
    // 2-way front set `set = i * 2` (low bits) so every key stays resident in
    // `front` with zero early evictions.
    let fps: Vec<[u64; 2]> = (0..total_keys)
        .map(|i| {
            let part = u64::try_from(i % NUM_PARTS).expect("part fits u64");
            let set_slot = u64::try_from(i * 2).expect("set fits u64");
            let fp_lo = (part << 61) | set_slot;
            let fp_hi = 0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(u64::try_from(i + 1).expect("u64"));
            [fp_lo, fp_hi]
        })
        .collect();
    let fp_entry = build_forced_fp_entry(&str_refs, fps, &pool);
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(total_keys);
    let codes: Vec<u32> = (0..u32::try_from(total_keys).expect("fits u32")).collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("count codes");

    let mut c1 = CompactFingerprintCollector::new(&[DictGroupAggKind::CountStar], NUM_PARTS);
    let mut c2 = CompactFingerprintCollector::new(&[DictGroupAggKind::CountStar], NUM_PARTS);
    let mut res1 = FusedReservation::new("shared_pool_c1", &pool);
    let mut res2 = FusedReservation::new("shared_pool_c2", &pool);

    c1.consume_live_codes_with_reservation(
        DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)),
        &counter,
        None,
        Some((&mut res1, 0)),
    )
    .expect("c1 ingest into front");
    c2.consume_live_codes_with_reservation(
        DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)),
        &counter,
        None,
        Some((&mut res2, 0)),
    )
    .expect("c2 ingest into front");

    // Both collectors must have enabled their 256 KiB front and buffered all keys.
    assert!(c1.allocated_bytes() >= 256 * 1024);
    assert!(c2.allocated_bytes() >= 256 * 1024);
    assert!(pool.reserved() >= 512 * 1024);

    // Collector 1 drains and retains its 8 partition blocks (~512.8 KiB).
    c1.finalize_fallback_into_partitions(&mut res1)
        .expect("c1 drain must succeed");
    assert!(pool.reserved() >= 768 * 1024);

    // Collector 2 drains while collector 1 still retains its partition blocks:
    // releasing c2's 256 KiB front before/during block allocation avoids OOM.
    c2.finalize_fallback_into_partitions(&mut res2)
        .expect("c2 drain under shared 1,250 KiB pool must not OOM");

    let (reg1, parts1, _, _) = c1.into_parts();
    let (reg2, parts2, _, _) = c2.into_parts();
    for parts in [&parts1, &parts2] {
        assert_eq!(parts.iter().filter(|p| !p.is_empty()).count(), NUM_PARTS);
        let sum_recs: usize = parts.iter().map(CompactPartitionBlocks::len).sum();
        assert_eq!(sum_recs, total_keys);
    }

    drop((reg1, parts1, res1, reg2, parts2, res2, fp_entry));
    assert_eq!(pool.reserved(), 0);
}

/// Regression for shared-pool pressure: two 8-partition collectors sharing a
/// 1,250 KiB pool both enable their 256 KiB fronts and hold keys across all 8
/// partitions in distinct front sets; collector 1 drains and retains its
/// partition blocks, then collector 2 drains cleanly with zero OOM and settles
/// to `pool.reserved() == 0` (covering both sparse stack-staged and dense
/// per-partition staged release paths).
#[test]
fn shared_pool_two_8part_collectors_drain_without_avoidable_oom() {
    assert_two_8part_collectors_shared_1250kib_drain(1);
    assert_two_8part_collectors_shared_1250kib_drain(128);
}

/// Asserts that a 256-key resident front across `occupied_parts` partitions
/// (mapped by `part_for_idx`) drains without OOM when a competing reservation
/// leaves only `4 KiB` of shared-pool headroom, preserving all 256 keys and
/// settling `pool.reserved()` to `0` on drop.
fn assert_front_256_keys_drains_with_4kib_headroom(
    occupied_parts: usize,
    part_for_idx: impl Fn(usize) -> usize,
) {
    use super::CompactFingerprintCollector;
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    const NUM_PARTS: usize = 8;
    const TOTAL_KEYS: usize = 256;
    const POOL_LIMIT: usize = 2 * 1024 * 1024;
    const HEADROOM_BYTES: usize = 4 * 1024;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(POOL_LIMIT));
    let strings: Vec<String> = (0..TOTAL_KEYS)
        .map(|i| format!("tight-headroom-key-{i:04}"))
        .collect();
    let str_refs: Vec<&str> = strings.iter().map(String::as_str).collect();
    let fps: Vec<[u64; 2]> = (0..TOTAL_KEYS)
        .map(|i| {
            let part = u64::try_from(part_for_idx(i)).expect("part fits u64");
            let set_slot = u64::try_from(i * 2).expect("set fits u64");
            let fp_lo = (part << 61) | set_slot;
            let fp_hi = 0x517C_C1B7_2722_0A95_u64.wrapping_mul(u64::try_from(i + 1).expect("u64"));
            [fp_lo, fp_hi]
        })
        .collect();
    let fp_entry = build_forced_fp_entry(&str_refs, fps, &pool);
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(TOTAL_KEYS);
    let codes: Vec<u32> = (0..u32::try_from(TOTAL_KEYS).expect("fits u32")).collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("count 256 codes");

    let mut collector = CompactFingerprintCollector::new(&[DictGroupAggKind::CountStar], NUM_PARTS);
    let mut res = FusedReservation::new("front_4kib_drain", &pool);
    collector
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry)),
            &counter,
            None,
            Some((&mut res, 0)),
        )
        .expect("ingest 256 resident keys into front");

    assert_eq!(collector.front.capacity(), super::COMPACT_FRONT_SLOTS);
    assert_eq!(collector.front_live, TOTAL_KEYS);
    assert!(
        collector
            .partitions
            .iter()
            .all(CompactPartitionBlocks::is_empty)
    );

    // Competing consumer holds everything except exactly 4 KiB of headroom.
    let mut competing = FusedReservation::new("competing_consumer", &pool);
    let competing_bytes = POOL_LIMIT
        .checked_sub(pool.reserved())
        .expect("pool reserved within limit")
        .checked_sub(HEADROOM_BYTES)
        .expect("at least 4 KiB free before competing reservation");
    competing
        .sync_exact(competing_bytes)
        .expect("reserve competing consumer leaving 4 KiB headroom");
    assert_eq!(POOL_LIMIT - pool.reserved(), HEADROOM_BYTES);

    collector
        .finalize_fallback_into_partitions(&mut res)
        .expect("256-key front drain with 4 KiB headroom must not OOM");
    assert!(pool.reserved() <= POOL_LIMIT);

    let (reg, parts, _, _) = collector.into_parts();
    assert_eq!(
        parts.iter().filter(|p| !p.is_empty()).count(),
        occupied_parts
    );
    let mut seen = [false; TOTAL_KEYS];
    for p in &parts {
        for block in p.blocks() {
            for rec in block {
                assert_eq!(rec.count, 1);
                let idx = rec.code as usize;
                assert!(!seen[idx], "duplicate code {idx} emitted");
                seen[idx] = true;
            }
        }
    }
    assert!(seen.iter().all(|&present| present));

    drop((reg, parts, res, competing, fp_entry));
    assert_eq!(pool.reserved(), 0);
}

/// Regression for in-place front compaction under tiny shared-pool headroom:
/// 256 resident keys (> 128 stack cap) across 2 (balanced and skewed) or 4
/// occupied partitions with a competing reservation leaving only 4 KiB free
/// must compact and shrink `front` in-place before allocating destination
/// blocks, succeed with zero OOM, and settle `pool.reserved()` to `0`.
#[test]
fn front_drain_256_keys_two_partitions_4kib_headroom_avoids_oom() {
    assert_front_256_keys_drains_with_4kib_headroom(2, |i| i % 2);
    assert_front_256_keys_drains_with_4kib_headroom(2, |i| usize::from(i == 0));
    assert_front_256_keys_drains_with_4kib_headroom(4, |i| i % 4);
}
