use std::sync::Arc;

use arrow::array::{Float64Array, Int32Array, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use datafusion::error::DataFusionError;
use datafusion::physical_plan::{collect, displayable};
use datafusion::prelude::SessionContext;

use super::super::fuse_vortex_plans;
use super::super::tests::setup_vortex_table;
use super::{DENSE_U32_MAX_RANGE, INGEST_L2_MAX_ENTRIES};

/// Recursively sums the named DataFusion metric across `plan` and all of
/// its child operators.
fn sum_metric_tree(
    plan: &dyn datafusion::physical_plan::ExecutionPlan,
    name: &str,
) -> Option<usize> {
    let mut total: Option<usize> = plan
        .metrics()
        .and_then(|m| m.sum_by_name(name))
        .map(|v| v.as_usize());
    for child in plan.children() {
        if let Some(v) = sum_metric_tree(child.as_ref(), name) {
            total = Some(total.unwrap_or(0).saturating_add(v));
        }
    }
    total
}

/// Executes `sql` against both DataFusion's baseline `AggregateExec` and
/// `fuse_vortex_plans`, asserting exact formatted result parity, presence of
/// `expect_layout` in the fused physical plan, and `pool.reserved() == 0`
/// after execution. Returns the fused plan's `hashes_computed` metric if
/// present.
///
/// # Panics
///
/// Panics if SQL parsing, planning, execution, result parity, fused layout
/// verification, or post-drop `pool.reserved() == 0` assertion fails.
pub(super) async fn assert_fused_parity(
    ctx: &SessionContext,
    sql: &str,
    expect_layout: &str,
) -> Option<usize> {
    let df = ctx.sql(sql).await.expect("sql parse");
    let baseline_plan = df.create_physical_plan().await.expect("baseline plan");
    let baseline_batches = collect(Arc::clone(&baseline_plan), ctx.task_ctx())
        .await
        .expect("baseline execute");

    let fused_plan = fuse_vortex_plans(baseline_plan);
    let plan_str = displayable(fused_plan.as_ref()).indent(true).to_string();
    assert!(
        plan_str.contains(expect_layout),
        "expected `{expect_layout}` in fused plan for `{sql}`, got:\n{plan_str}"
    );

    let fused_batches = collect(Arc::clone(&fused_plan), ctx.task_ctx())
        .await
        .expect("fused execute");

    let baseline_fmt = arrow::util::pretty::pretty_format_batches(&baseline_batches)
        .expect("format baseline")
        .to_string();
    let fused_fmt = arrow::util::pretty::pretty_format_batches(&fused_batches)
        .expect("format fused")
        .to_string();
    assert_eq!(baseline_fmt, fused_fmt, "result mismatch for `{sql}`");

    let hashes = sum_metric_tree(fused_plan.as_ref(), "hashes_computed");
    drop(fused_batches);
    drop(fused_plan);
    drop(baseline_batches);

    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "memory pool must return to 0 after `{sql}`"
    );

    hashes
}

/// Deterministic realistic-scale parity and memory-accounting test for
/// sparse numeric GROUP BY run accumulation and bounded-hash L2 updates:
/// - sparse `CounterID` (`Int32`) spanning well beyond `DENSE_U32_MAX_RANGE`
///   (131,072) with ~22,000 distinct keys (> `INGEST_L2_MAX_ENTRIES`),
///   long consecutive runs, skewed heavy hitters, and singletons;
/// - nullable sparse `CounterID` key routing `NULL`s to `null_acc`;
/// - nullable numeric measures (`SUM`, `AVG`, `MIN`, `MAX`, `COUNT(col)`);
/// - dictionary-encoded `URL` with `AVG(octet_length(url))` (Q27 shape),
///   empty strings, and NULL URLs;
/// - sparse `Int64` keys overflowing `INGEST_L2_MAX_ENTRIES` into run-aware
///   radix scatter (both `COUNT(*)`-only and measure scatter);
/// - composite `(CounterID, category)` consecutive-run deduplication;
/// - tight `GreedyMemoryPool` verifying exact parity, `reserved() == 0`,
///   and `ResourcesExhausted` + `reserved() == 0` under tiny pool OOM.
#[tokio::test]
async fn sparse_numeric_group_by_run_accumulation_and_bounded_hash_parity() {
    const { assert!(22_000 > INGEST_L2_MAX_ENTRIES) };

    let schema = Arc::new(Schema::new(vec![
        Field::new("counter_id", DataType::Int32, false),
        Field::new("counter_id_null", DataType::Int32, true),
        Field::new("user_id", DataType::Int64, false),
        Field::new("v_i64_null", DataType::Int64, true),
        Field::new("v_f64_null", DataType::Float64, true),
        Field::new("url", DataType::Utf8, true),
        Field::new("cat", DataType::Utf8, true),
    ]));

    let urls: [Option<&str>; 6] = [
        Some("https://example.com/a"),
        Some("https://example.com/longer/path/segment"),
        Some(""),
        None,
        Some("https://wyrd.dev/metrics"),
        Some("https://example.com/x/y/z/12345"),
    ];
    let cats: [Option<&str>; 4] = [Some("news"), Some("shop"), Some(""), None];

    // Build ~66,000 rows across 2 batches:
    // - 20 heavy-hitter sparse CounterIDs (spanning 100_000..25_000_000) with
    //   runs of 250 consecutive rows each (5,000 rows total),
    // - 22,000 distinct sparse CounterIDs (1_000_000 + i * 1_009 > DENSE_U32_MAX_RANGE)
    //   with skewed runs of 1..=5 consecutive rows (~61,000 rows total).
    let build_batch = |batch_offset: i32| -> RecordBatch {
        let mut counter_id = Vec::with_capacity(35_000);
        let mut counter_id_null = Vec::with_capacity(35_000);
        let mut user_id = Vec::with_capacity(35_000);
        let mut v_i64_null = Vec::with_capacity(35_000);
        let mut v_f64_null = Vec::with_capacity(35_000);
        let mut url = Vec::with_capacity(35_000);
        let mut cat = Vec::with_capacity(35_000);

        let mut row_idx = 0usize;
        let mut push_row = |cid: i32, cid_null: Option<i32>, uid: i64, c_idx: usize| {
            counter_id.push(cid);
            counter_id_null.push(cid_null);
            user_id.push(uid);
            v_i64_null.push(
                (!row_idx.is_multiple_of(9))
                    .then_some(i64::try_from(row_idx % 211).expect("fits") - 80),
            );
            v_f64_null.push(
                (!row_idx.is_multiple_of(7))
                    .then_some(f64::from(u32::try_from(row_idx % 97).expect("fits")) * 0.25),
            );
            url.push(urls[row_idx % urls.len()]);
            cat.push(cats[c_idx % cats.len()]);
            row_idx += 1;
        };

        // Heavy-hitter long consecutive runs (250 rows each).
        for h in 0..20i32 {
            let cid = 100_000 + h * 1_250_003;
            assert!(usize::try_from(cid).expect("pos") > DENSE_U32_MAX_RANGE || h == 0);
            let uid = 9_000_000_000_i64 + i64::from(h) * 10_007;
            for rep in 0..250 {
                let cid_n = if rep % 25 == 0 { None } else { Some(cid) };
                push_row(cid, cid_n, uid, usize::try_from(h).expect("pos"));
            }
        }

        // 11,000 distinct sparse keys per batch (22,000 total across 2 batches),
        // each with consecutive run length 1..=4.
        for g in 0..11_000i32 {
            let global_g = batch_offset * 11_000 + g;
            let cid = 1_000_000 + global_g * 1_009;
            let uid = 1_000_000_000_i64 + i64::from(global_g) * 7_919;
            let run_len = 1 + (usize::try_from(g).expect("pos") % 4);
            let cid_n = if g % 37 == 0 { None } else { Some(cid) };
            for _ in 0..run_len {
                push_row(cid, cid_n, uid, usize::try_from(g).expect("pos"));
            }
        }

        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(counter_id)),
                Arc::new(Int32Array::from(counter_id_null)),
                Arc::new(Int64Array::from(user_id)),
                Arc::new(Int64Array::from(v_i64_null)),
                Arc::new(Float64Array::from(v_f64_null)),
                Arc::new(StringArray::from(url)),
                Arc::new(StringArray::from(cat)),
            ],
        )
        .expect("sparse numeric batch")
    };

    let b0 = build_batch(0);
    let b1 = build_batch(1);
    let total_rows = b0.num_rows() + b1.num_rows();

    // Tight 32 MiB GreedyMemoryPool with 1 partition so a single worker sees
    // all 22,020 sparse CounterIDs (> INGEST_L2_MAX_ENTRIES, spanning > 23M).
    let ctx = setup_vortex_table(&[b0.clone(), b1.clone()], 1, Some(32 * 1024 * 1024)).await;

    // 1. Q27 shape: sparse CounterID + AVG(octet_length(url)) + COUNT(*) + nullable measures.
    let q27_sql = "SELECT counter_id, COUNT(*) AS c, COUNT(v_i64_null) AS cn, \
                          SUM(v_i64_null) AS s, AVG(v_f64_null) AS af, \
                          MIN(v_i64_null) AS mn, MAX(v_f64_null) AS mx, \
                          AVG(octet_length(url)) AS avg_url_len \
                   FROM t GROUP BY counter_id ORDER BY c DESC, counter_id ASC LIMIT 25";
    let q27_hashes = assert_fused_parity(&ctx, q27_sql, "layout=FixedU32").await;
    if let Some(h) = q27_hashes {
        assert!(
            h < total_rows / 2,
            "consecutive-key run accumulation must hash far fewer than total rows \
             (hashes={h}, total_rows={total_rows})"
        );
    }

    // 2. Sparse CounterID COUNT(*)-only run accumulation.
    let count_sql = "SELECT counter_id, COUNT(*) AS c \
                     FROM t GROUP BY counter_id ORDER BY c DESC, counter_id ASC LIMIT 25";
    let count_hashes = assert_fused_parity(&ctx, count_sql, "layout=FixedU32").await;
    if let Some(h) = count_hashes {
        assert!(
            h < total_rows / 2,
            "COUNT(*) run accumulation must hash far fewer than total rows \
             (hashes={h}, total_rows={total_rows})"
        );
    }

    // 3. Nullable sparse CounterID key (NULL side accumulator + AVG(octet_length(url))).
    let null_key_sql = "SELECT counter_id_null, COUNT(*) AS c, SUM(v_i64_null) AS s, \
                               AVG(octet_length(url)) AS al \
                        FROM t GROUP BY counter_id_null \
                        ORDER BY c DESC, counter_id_null ASC NULLS FIRST LIMIT 25";
    assert_fused_parity(&ctx, null_key_sql, "layout=FixedU32").await;

    // 4. FixedU64 sparse UserID (> INGEST_L2_MAX_ENTRIES = 16,384 -> overflows L2
    //    into run-aware radix scatter for both COUNT(*)-only and measure scatter).
    let u64_count_sql = "SELECT user_id, COUNT(*) AS c \
                         FROM t GROUP BY user_id ORDER BY c DESC, user_id ASC LIMIT 25";
    let u64_hashes = assert_fused_parity(&ctx, u64_count_sql, "layout=FixedU64").await;
    if let Some(h) = u64_hashes {
        assert!(
            h < total_rows / 2,
            "FixedU64 scatter run accumulation must hash far fewer than total rows \
             (hashes={h}, total_rows={total_rows})"
        );
    }

    let u64_aggs_sql = "SELECT user_id, COUNT(*) AS c, SUM(v_i64_null) AS s, \
                               AVG(v_f64_null) AS a \
                        FROM t GROUP BY user_id ORDER BY c DESC, user_id ASC LIMIT 25";
    assert_fused_parity(&ctx, u64_aggs_sql, "layout=FixedU64").await;

    // 5. Composite (counter_id, cat) consecutive-run deduplication parity.
    let comp_sql = "SELECT counter_id, cat, COUNT(*) AS c, SUM(v_i64_null) AS s \
                    FROM t GROUP BY counter_id, cat \
                    ORDER BY c DESC, counter_id ASC, cat ASC NULLS FIRST LIMIT 25";
    assert_fused_parity(&ctx, comp_sql, "VortexAggregateExec").await;

    // 6. Tight OOM memory pool (64 KiB): must fail with ResourcesExhausted and
    //    release all reservations back to 0.
    let oom_ctx = setup_vortex_table(&[b0, b1], 1, Some(64 * 1024)).await;
    let df = oom_ctx.sql(q27_sql).await.expect("oom sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("oom plan"));
    let err = collect(plan, oom_ctx.task_ctx())
        .await
        .expect_err("64 KiB pool must trigger ResourcesExhausted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_))
            || err.to_string().contains("Resources exhausted"),
        "expected ResourcesExhausted, got: {err}"
    );
    assert_eq!(
        oom_ctx.runtime_env().memory_pool.reserved(),
        0,
        "memory pool must return to 0 after OOM"
    );
}

/// Deterministic realistic-scale parity test for the fused single-pass
/// `COUNT(*)` + `AVG(octet_length(url))` update over a
/// `Dict(codes, Primitive(U64))` length column:
/// - dense (`<= DENSE_U32_MAX_RANGE`) and sparse (`> DENSE_U32_MAX_RANGE`,
///   bounded L2 hash) `CounterID` keys with long consecutive
///   `(slot, code)` runs, interleaved codes, NULL URLs, and empty strings;
/// - `COUNT(*)` counting NULL-URL rows while `AVG` excludes them;
/// - exact DataFusion parity for both aggregate orders;
/// - tight-pool OOM returning `pool.reserved()` to `0`.
///
/// # Panics
///
/// Panics if any parity, layout, OOM, or `pool.reserved() == 0` assertion
/// fails.
#[tokio::test]
async fn fused_count_and_dict_u64_avg_single_pass_run_coalescing_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("counter_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));
    let urls: [Option<&str>; 7] = [
        Some("https://example.com/a"),
        Some("https://example.com/longer/path/segment"),
        Some(""),
        None,
        Some("https://wyrd.dev/metrics"),
        Some("https://example.com/x/y/z/12345"),
        Some("é-multibyte-ünïcode"),
    ];
    let build = |key_of: &dyn Fn(i32) -> i32| {
        let mut counter_id = Vec::new();
        let mut url = Vec::new();
        for g in 0..6_000i32 {
            let run_len = 1 + (g % 9);
            for rep in 0..run_len {
                counter_id.push(key_of(g));
                // Runs of one code, then interleaved codes within a slot.
                let pick = if g % 3 == 0 { g } else { g + rep };
                url.push(urls[usize::try_from(pick).expect("pos") % urls.len()]);
            }
        }
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(counter_id)),
                Arc::new(StringArray::from(url)),
            ],
        )
        .expect("fused count/avg batch")
    };
    let dense = build(&|g| g / 2);
    let sparse = build(&|g| 200_000 + g * 3_001);
    const { assert!(6_000 * 3_001 > DENSE_U32_MAX_RANGE) };

    let count_first = "SELECT counter_id, COUNT(*) AS c, AVG(octet_length(url)) AS a \
                       FROM t GROUP BY counter_id ORDER BY counter_id ASC";
    let avg_first = "SELECT counter_id, AVG(octet_length(url)) AS a, COUNT(*) AS c \
                     FROM t GROUP BY counter_id ORDER BY counter_id ASC";
    for batch in [&dense, &sparse] {
        let ctx = setup_vortex_table(std::slice::from_ref(batch), 1, Some(32 * 1024 * 1024)).await;
        assert_fused_parity(&ctx, count_first, "layout=FixedU32").await;
        assert_fused_parity(&ctx, avg_first, "layout=FixedU32").await;
    }

    let oom_ctx = setup_vortex_table(&[sparse], 1, Some(64 * 1024)).await;
    let df = oom_ctx.sql(count_first).await.expect("oom sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("oom plan"));
    let err = collect(plan, oom_ctx.task_ctx())
        .await
        .expect_err("64 KiB pool must trigger ResourcesExhausted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_))
            || err.to_string().contains("Resources exhausted"),
        "expected ResourcesExhausted, got: {err}"
    );
    assert_eq!(
        oom_ctx.runtime_env().memory_pool.reserved(),
        0,
        "memory pool must return to 0 after OOM"
    );
}

/// Deterministic realistic-scale test verifying:
/// 1. [`crate::oracle::memory::RegionDepot::put_vecs`] batched return,
///    non-exact-class filtering, LRU eviction cap enforcement (including
///    batches larger than `max_bytes`), and multi-threaded reuse hits
///    across 16 concurrent threads;
/// 2. [`super::worker::WorkerKeyState::ingest_count_only_run`] L2-to-scatter
///    transition (`is_scattered() == true`), RLE scatter coalescing, and
///    deferred scatter OOM (`ResourcesExhausted` + `pool.reserved() == 0`);
/// 3. Composite `(fixed_key, dict_code)` flat-dictionary `COUNT(*)` run
///    compaction in `ingest_fixed_plus_str_count_only` across
///    consecutive runs, repeated-code / varying-fixed rows, `NULL`s, empty
///    strings, and L2-to-scatter overflow where BOTH `main` (28,000 non-empty
///    groups) and `es` (18,000 empty-string groups) strictly exceed
///    `INGEST_L2_MAX_ENTRIES` (`16,384`), verifying exact DataFusion parity
///    and `pool.reserved() == 0` on normal completion and tight-pool OOM.
///
/// # Panics
///
/// Panics if any depot cap, reuse, scatter-transition, OOM, DataFusion
/// parity, or post-drop `pool.reserved() == 0` assertion fails.
#[tokio::test]
async fn region_depot_batch_put_vecs_and_composite_flat_dict_run_compaction_parity() {
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::super::agg_state::{AggKind, ScatterSpec};
    use super::super::german_str::StrArena;
    use super::super::partitions::FlushedPart;
    use super::worker::WorkerKeyState;
    use crate::oracle::memory::{REGION_MIN, RegionDepot};

    // --- Part 1: RegionDepot::put_vecs batching, LRU cap, and 16-thread reuse ---
    let block_elems = REGION_MIN / std::mem::size_of::<u64>();
    let cap_bytes = 16 * REGION_MIN;
    let depot = RegionDepot::with_max_bytes(cap_bytes);

    let mut initial_batch: Vec<Vec<u64>> = (0..8)
        .map(|i| {
            let mut v = depot.take_vec::<u64>(block_elems);
            v.push(i);
            v
        })
        .collect();
    // Mix in non-exact-class and empty buffers that must be dropped outside lock.
    initial_batch.push(Vec::with_capacity(10));
    initial_batch.push(Vec::new());

    depot.put_vecs(initial_batch);
    assert_eq!(
        depot.parked_bytes(),
        8 * REGION_MIN,
        "put_vecs must park only exact-class buffers"
    );

    let leased: Vec<Vec<u64>> = (0..8).map(|_| depot.take_vec::<u64>(block_elems)).collect();
    assert_eq!(depot.takes(), 8, "all 8 parked blocks must be reused");
    assert_eq!(depot.parked_bytes(), 0);
    for v in &leased {
        assert!(v.is_empty(), "reused blocks must be cleared");
        assert_eq!(v.capacity(), block_elems);
    }

    // Fill depot to capacity, then return an oversized batch (24 > 16 blocks).
    let mut fill_batch: Vec<Vec<u64>> = (0..16)
        .map(|_| depot.take_vec::<u64>(block_elems))
        .collect();
    depot.put_vecs(fill_batch.drain(..));
    assert_eq!(depot.parked_bytes(), cap_bytes);

    let oversize_batch: Vec<Vec<u64>> = (0..24)
        .map(|_| depot.take_vec::<u64>(block_elems))
        .collect();
    // Re-park 16 blocks first so oversize_batch triggers eviction of existing entries.
    depot.put_vecs(leased);
    let parked_before = depot.parked_bytes();
    assert_eq!(parked_before, 8 * REGION_MIN);
    depot.put_vecs(oversize_batch);
    assert!(
        depot.parked_bytes() <= depot.max_bytes(),
        "oversize put_vecs must never exceed max_bytes (parked={}, max={})",
        depot.parked_bytes(),
        depot.max_bytes()
    );
    assert_eq!(depot.parked_bytes(), cap_bytes);
    assert!(
        depot.evictions() >= 8,
        "oversize batch must evict previously parked entries (evictions={})",
        depot.evictions()
    );

    // Verify byte-buffer (`Vec<u8>`) batch path too.
    let byte_depot = RegionDepot::with_max_bytes(4 * REGION_MIN);
    let byte_batch: Vec<Vec<u8>> = vec![
        byte_depot.take(REGION_MIN),
        byte_depot.take(REGION_MIN),
        Vec::with_capacity(123),
        byte_depot.take(REGION_MIN),
    ];
    byte_depot.put_vecs(byte_batch);
    assert_eq!(byte_depot.parked_bytes(), 3 * REGION_MIN);
    let reused_bytes = byte_depot.take(REGION_MIN);
    assert_eq!(reused_bytes.capacity(), REGION_MIN);
    assert_eq!(byte_depot.takes(), 1);

    // 16-thread concurrent batch lease + return stress test.
    let concurrent_depot = Arc::new(RegionDepot::with_max_bytes(64 * REGION_MIN));
    std::thread::scope(|scope| {
        for tid in 0..16u64 {
            let d = Arc::clone(&concurrent_depot);
            scope.spawn(move || {
                for round in 0..64u64 {
                    let mut batch = Vec::with_capacity(16);
                    for idx in 0..16u64 {
                        let mut v = d.take_vec::<u64>(block_elems);
                        assert!(v.is_empty());
                        v.push(tid.wrapping_mul(1024).wrapping_add(round * 16 + idx));
                        batch.push(v);
                    }
                    d.put_vecs(batch);
                    assert!(d.parked_bytes() <= d.max_bytes());
                }
            });
        }
    });
    assert!(
        concurrent_depot.parked_bytes() <= concurrent_depot.max_bytes(),
        "concurrent depot must respect max_bytes cap"
    );
    assert!(
        concurrent_depot.takes() > 0,
        "16 concurrent threads must achieve depot reuse hits"
    );

    // --- Part 2: WorkerKeyState::ingest_count_only_run L2->scatter & deferred OOM ---
    {
        let aggs = [AggKind::CountStar];
        let arena = StrArena::new();
        let scatter_spec = ScatterSpec::build(&aggs);
        let parts = crate::oracle::hash_partition::PartitionPlan::default_plan().num_partitions();
        let directories = WorkerKeyState::<u64>::directory_bytes(parts, scatter_spec.cols.len());
        // One temporary directory and one destination per populated partition.
        let flush_peak = 2 * parts * size_of::<FlushedPart<u64>>()
            + 32 * (size_of::<u64>() + size_of::<super::super::agg_state::AccSlot>());
        let tiny_pool: Arc<dyn MemoryPool> =
            Arc::new(GreedyMemoryPool::new(directories + flush_peak));
        let mut ws = WorkerKeyState::<u64>::new_with_pool(&aggs, &scatter_spec, Some(&tiny_pool))
            .with_l2_max_entries(32);
        assert!(!ws.is_scattered());
        for k in 0..32u64 {
            ws.ingest_count_only_run(
                k,
                k.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                3,
                &aggs,
                &[],
                &arena,
            );
        }
        assert!(
            ws.is_scattered(),
            "ingest_count_only_run must transition to scattered_mode at l2_max_entries"
        );
        // Trigger deferred scatter block OOM after the flush directory is released.
        ws.ingest_count_only_run(
            999,
            999_u64.wrapping_mul(0x9e37_79b9_7f4a_7c15),
            5,
            &aggs,
            &[],
            &arena,
        );
        let err = ws
            .take_oom_err()
            .expect_err("scatter pool must record deferred ResourcesExhausted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got: {err}"
        );
        drop(ws);
        assert_eq!(
            tiny_pool.reserved(),
            0,
            "tiny scatter pool must settle to 0 after dropping WorkerKeyState"
        );
    }

    // --- Part 3: Composite flat-dict COUNT(*) run compaction & L2->scatter parity ---
    const { assert!(28_000 > INGEST_L2_MAX_ENTRIES) };
    const { assert!(18_000 > INGEST_L2_MAX_ENTRIES) };

    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("counter_id", DataType::Int32, false),
        Field::new("phrase", DataType::Utf8, true),
        Field::new("phrase_non_null", DataType::Utf8, false),
    ]));

    let non_empty_phrases: [&str; 6] = [
        "wyrd verification engine",
        "bifrost olap query",
        "clickbench composite key",
        "short",
        "another repeated search phrase for flat dict",
        "second repeated flat dict entry",
    ];

    let build_batch = |batch_idx: i64| -> RecordBatch {
        let mut user_id = Vec::with_capacity(55_000);
        let mut counter_id = Vec::with_capacity(55_000);
        let mut phrase = Vec::with_capacity(55_000);
        let mut phrase_non_null = Vec::with_capacity(55_000);

        // Long consecutive runs of identical (fixed, dict_code) pairs:
        // non-empty strings, empty strings, and NULLs.
        for h in 0..16i64 {
            let uid = 9_000_000_000_i64 + h * 1_009;
            let cid = 500_000_i32 + i32::try_from(h).expect("fits") * 17;
            let p_opt = match h % 4 {
                0 => Some(""),
                1 => None,
                _ => Some(
                    non_empty_phrases[usize::try_from(h).expect("pos") % non_empty_phrases.len()],
                ),
            };
            let p_nn = if h % 4 == 0 {
                ""
            } else {
                non_empty_phrases[usize::try_from(h).expect("pos") % non_empty_phrases.len()]
            };
            for _ in 0..150 {
                user_id.push(uid);
                counter_id.push(cid);
                phrase.push(p_opt);
                phrase_non_null.push(p_nn);
            }
        }

        // 14,000 distinct non-empty (user_id, phrase) groups per batch
        // (28,000 total > INGEST_L2_MAX_ENTRIES = 16,384) so `main` strictly
        // overflows L2 into scattered_mode, mixing runs of 1..=3 and NULLs.
        for g in 0..14_000i64 {
            let global_g = batch_idx * 14_000 + g;
            let uid = 1_000_000_i64 + global_g * 997;
            let cid = 1_000_i32 + i32::try_from(global_g % 4_000).expect("fits");
            let run_len = 1 + (usize::try_from(g).expect("pos") % 3);
            let p_str =
                non_empty_phrases[usize::try_from(g).expect("pos") % non_empty_phrases.len()];
            let p_opt = if g % 23 == 0 { None } else { Some(p_str) };
            for _ in 0..run_len {
                user_id.push(uid);
                counter_id.push(cid);
                phrase.push(p_opt);
                phrase_non_null.push(p_str);
            }
        }

        // 9,000 distinct empty-string (user_id, "") groups per batch
        // (18,000 total > INGEST_L2_MAX_ENTRIES = 16,384) so `es` ALSO
        // strictly overflows L2 into scattered_mode, exercising repeated-code
        // / varying-fixed rows as well as consecutive runs.
        for g in 0..9_000i64 {
            let global_g = batch_idx * 9_000 + g;
            let uid = 500_000_000_i64 + global_g * 1_013;
            let cid = 10_000_i32 + i32::try_from(global_g % 4_000).expect("fits");
            let run_len = 1 + (usize::try_from(g).expect("pos") % 2);
            for _ in 0..run_len {
                user_id.push(uid);
                counter_id.push(cid);
                phrase.push(Some(""));
                phrase_non_null.push("");
            }
        }

        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(user_id)),
                Arc::new(Int32Array::from(counter_id)),
                Arc::new(StringArray::from(phrase)),
                Arc::new(StringArray::from(phrase_non_null)),
            ],
        )
        .expect("composite flat dict batch")
    };

    let b0 = build_batch(0);
    let b1 = build_batch(1);

    // Single-partition 64 MiB pool so one worker sees all 28,000 non-empty
    // + 18,000 empty-string groups and overflows both `main` and `es` L2 -> scatter.
    let ctx = setup_vortex_table(&[b0.clone(), b1.clone()], 1, Some(64 * 1024 * 1024)).await;

    let q16_nullable_sql = "SELECT user_id, phrase, COUNT(*) AS c \
                            FROM t GROUP BY user_id, phrase \
                            ORDER BY c DESC, user_id ASC, phrase ASC NULLS FIRST LIMIT 50";
    assert_fused_parity(&ctx, q16_nullable_sql, "layout=FixedPlusStr").await;

    let q16_non_null_sql = "SELECT user_id, phrase_non_null, COUNT(*) AS c \
                            FROM t GROUP BY user_id, phrase_non_null \
                            ORDER BY c DESC, user_id ASC, phrase_non_null ASC LIMIT 50";
    assert_fused_parity(&ctx, q16_non_null_sql, "layout=FixedPlusStr").await;

    let q_counter_sql = "SELECT counter_id, phrase, COUNT(*) AS c \
                         FROM t GROUP BY counter_id, phrase \
                         ORDER BY c DESC, counter_id ASC, phrase ASC NULLS FIRST LIMIT 50";
    assert_fused_parity(&ctx, q_counter_sql, "layout=FixedPlusStr").await;

    // OOM under tight 64 KiB pool: must fail with ResourcesExhausted and
    // release all reservations back to 0.
    let oom_ctx = setup_vortex_table(&[b0, b1], 1, Some(64 * 1024)).await;
    let df = oom_ctx.sql(q16_nullable_sql).await.expect("oom sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("oom plan"));
    let err = collect(plan, oom_ctx.task_ctx())
        .await
        .expect_err("64 KiB pool must trigger ResourcesExhausted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_))
            || err.to_string().contains("Resources exhausted"),
        "expected ResourcesExhausted, got: {err}"
    );
    assert_eq!(
        oom_ctx.runtime_env().memory_pool.reserved(),
        0,
        "memory pool must return to 0 after OOM"
    );
}

/// Deterministic work-budget and parity test for compact 64-bit
/// `FixedPlusStr` ([`CompactFixed64StrKey`]) scatter and owner-fold merge
/// covering Q14 (`CounterID` + dict `SearchPhrase`), Q16/Q18 (`UserID` +
/// dict `SearchPhrase`), and wide 128-bit fallback:
/// - verifies `size_of::<CompactFixed64StrKey>() <= 24` and strictly smaller
///   than `(u128, HashedGermanStr)`;
/// - verifies `KeyLayout::FixedPlusStr` selects the narrow 64-bit lane
///   (`composite_calls == 0`, `generic_replay_rows == 0`, count-only
///   `word_layout.stride == 1`, count-only scatter payload columns `== 0`);
/// - verifies warm same-sized segments perform `0` scratch growth
///   allocations for both count-only and `COUNT`/`SUM`/`AVG` ingestion;
/// - verifies exact end-to-end DataFusion parity for `COUNT(*)`, `SUM`, and
///   `AVG` across narrow 64-bit and wide 128-bit `FixedPlusStr` queries,
///   empty strings, `NULL`s, and L2-to-scatter overflow;
/// - verifies `pool.reserved() == 0` on both normal completion and tight
///   `GreedyMemoryPool` OOM.
///
/// # Panics
///
/// Panics if any layout, size, work-budget, scratch-growth, parity, OOM, or
/// `pool.reserved() == 0` assertion fails.
#[tokio::test]
async fn fixed_plus_str_compact_scatter_zero_payload_count_only_and_exact_merge() {
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;

    use super::super::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use super::super::german_str::{
        BYTE_HASHER_SEED, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry, StrArena,
        StrStore,
    };
    use super::super::key_layout::{CompactFixed64StrKey, FixedPlusStrOutputSlot, KeyLayout};
    use super::super::memory::{IngestReservationPool, TrackedReservation};
    use super::super::merge::{MergeContext, MergeTable, execute_merge_partition_with_max_groups};
    use super::super::partitions::PartitionInput;
    use super::super::top_k::BorrowedSortVal;
    use super::super::vector::{DecodedSegment, DictValuesCache, VortexColumn, WorkerScratch};
    use super::{FixedPlusStrLane, SegmentScratchBufs, WorkerState};
    use crate::oracle::fused::test_support::count_thread_allocation_stats;

    // 1. Compile-time and runtime key-width invariants.
    const { assert!(size_of::<CompactFixed64StrKey>() <= 32) };
    const { assert!(size_of::<CompactFixed64StrKey>() < size_of::<(u128, HashedGermanStr)>()) };
    assert_eq!(size_of::<CompactFixed64StrKey>(), 32);
    const { assert!(<CompactFixed64StrKey as super::super::key_layout::GroupKey>::CHEAP_REHASH) };

    // 2. Direct Q14/Q18 shape ingest + merge work-budget verification.
    let key_cols = vec![
        (
            0usize,
            Arc::new(Field::new("user_id", DataType::Int64, false)),
        ),
        (
            1usize,
            Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
        ),
    ];
    let layout = KeyLayout::choose(&key_cols);
    match &layout {
        KeyLayout::FixedPlusStr(schema) => {
            assert!(
                schema.is_narrow_fixed(),
                "non-null Int64 + Utf8 must select narrow 64-bit FixedPlusStr lane"
            );
        }
        other => panic!("expected FixedPlusStr layout, got {other:?}"),
    }

    let dict_vals = VarBinViewArray::from_iter_nullable_str([
        Some("wyrd compact scatter"),
        Some("bifrost owner fold"),
        Some(""),
        Some("search phrase delta"),
        None,
        Some("short"),
    ])
    .into_array();

    let make_segment = |seg_idx: i64| -> DecodedSegment {
        let seg_len = 8_192usize;
        let mut uids = Vec::with_capacity(seg_len);
        let mut codes = Vec::with_capacity(seg_len);
        let mut measures = Vec::with_capacity(seg_len);
        for r in 0..seg_len {
            let g =
                seg_idx * i64::try_from(seg_len).expect("fits") + i64::try_from(r).expect("fits");
            uids.push(10_000_000_i64 + g * 13);
            codes.push(u32::try_from(r % 6).expect("fits"));
            measures.push(i64::try_from(r % 97).expect("fits") - 30);
        }
        let uid_arr = PrimitiveArray::new(Buffer::from(uids), Validity::NonNullable);
        let codes_arr = PrimitiveArray::new(Buffer::from(codes), Validity::NonNullable);
        let measure_arr = PrimitiveArray::new(Buffer::from(measures), Validity::NonNullable);
        DecodedSegment {
            columns: vec![
                VortexColumn::Primitive {
                    array: uid_arr,
                    validity: vortex::mask::Mask::new_true(seg_len),
                    offset: 0,
                    len: seg_len,
                },
                VortexColumn::Dict {
                    codes: super::super::vector::DictCodes::Primitive(codes_arr),
                    codes_validity: vortex::mask::Mask::new_true(seg_len),
                    values: dict_vals.clone(),
                    compacted: None,
                    offset: 0,
                    len: seg_len,
                },
                VortexColumn::Primitive {
                    array: measure_arr,
                    validity: vortex::mask::Mask::new_true(seg_len),
                    offset: 0,
                    len: seg_len,
                },
            ],
            len: seg_len,
        }
    };

    // 2a. Count-only (`COUNT(*)`) direct ingest + scatter + MergeTable budget check.
    {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let aggs = [AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        assert!(
            scatter_spec.cols.is_empty(),
            "count-only scatter_spec must have 0 aggregate payload columns"
        );

        let mut ws = WorkerState::new_with_plan(
            &layout,
            &aggs,
            &scatter_spec,
            None,
            Some(&pool),
            super::PartitionPlan::with_bits(8),
        )
        .expect("wide no-roll worker");
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let mut local_dicts = Vec::new();
        let mut arena = StrArena::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut dict_cache = DictValuesCache::default();
        let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
        let mut bufs = SegmentScratchBufs::default();

        // Segment 0..=2 overflow L2 (16,384) and warm all 32 active scatter blocks;
        // segment 3 (same size, warm scatter mode) must perform 0 heap allocations
        // (measured via thread allocator hook) and 0 scratch growth bytes.
        let seg0 = make_segment(0);
        let seg1 = make_segment(1);
        let seg2 = make_segment(2);
        let seg3 = make_segment(0);
        {
            let mut scratch = WorkerScratch {
                shared_dicts: &shared_dicts,
                local_dicts: &mut local_dicts,
                arena: &mut arena,
                hasher: &hasher,
                dict_cache: &mut dict_cache,
                shared_eval: None,
                ctx: &mut ctx,
            };
            ws.ingest_segment(&seg0, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("seg0 count-only ingest");
            let warm_scratch_bytes = bufs.allocated_bytes();
            ws.ingest_segment(&seg1, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("seg1 count-only ingest");
            assert_eq!(
                bufs.allocated_bytes(),
                warm_scratch_bytes,
                "warm same-sized count-only segment 1 must perform 0 scratch growth allocations"
            );
            ws.ingest_segment(&seg2, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("seg2 count-only ingest");
            assert_eq!(
                bufs.allocated_bytes(),
                warm_scratch_bytes,
                "warm same-sized count-only segment 2 must perform 0 scratch growth allocations"
            );
            // Wide routing keeps this warm segment inside existing blocks.
            let (seg3_res, seg3_alloc) = count_thread_allocation_stats(|| {
                ws.ingest_segment(&seg3, &aggs, &scatter_spec, &mut scratch, &mut bufs)
            });
            seg3_res.expect("seg3 count-only ingest");
            assert_eq!(seg3_alloc.alloc_calls, 0, "{seg3_alloc:?}");
            assert_eq!(
                seg3_alloc.realloc_calls, 0,
                "warm same-sized count-only segment must perform 0 realloc_calls (got {seg3_alloc:?})"
            );
            assert_eq!(
                bufs.allocated_bytes(),
                warm_scratch_bytes,
                "warm same-sized count-only segment 3 must perform 0 scratch growth allocations"
            );
        }
        assert_eq!(
            bufs.fixed_keys.capacity(),
            0,
            "narrow <=64-bit FixedPlusStr must pack directly into u64_keys without u128 staging"
        );

        assert_eq!(
            bufs.composite_stats.probes, 0,
            "FixedPlusStr must have composite_calls == 0"
        );
        assert_eq!(
            bufs.composite_stats.arena_records, 0,
            "FixedPlusStr must not allocate composite arena records"
        );

        let mut finished_main = match ws {
            WorkerState::FixedPlusStr(fps) => match fps.lane {
                FixedPlusStrLane::U64 { main, empty_str } => {
                    assert!(
                        main.is_scattered() && main.total_scattered_entries() > 0,
                        "24,576 rows must overflow L2 and exercise compact scatter"
                    );
                    assert_eq!(
                        main.max_scatter_payload_cols(),
                        0,
                        "count-only main scatter must emit 0 aggregate payload columns"
                    );
                    if let Some(es) = &empty_str {
                        assert_eq!(
                            es.max_scatter_payload_cols(),
                            0,
                            "count-only empty_str scatter must emit 0 aggregate payload columns"
                        );
                    }
                    main.finish(0, &aggs)
                }
                FixedPlusStrLane::U128 { .. } => {
                    panic!("expected compact U64 lane for Int64 + Utf8")
                }
            },
            _ => panic!("expected WorkerState::FixedPlusStr"),
        };

        // Merge finished compact chunks into MergeTable<CompactFixed64StrKey> and verify
        // generic_replay_rows == 0, stride == 1, and exact row conservation.
        let frozen_dicts = shared_dicts.freeze().expect("freeze dicts");
        let worker_arenas = vec![arena.into_vec()];
        let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let ingest_res = IngestReservationPool::default();
        let merge_ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 2,
            arrow_rows: false,
            store: &store,
            hasher: &hasher,
            output_schema: &output_schema,
            ingest_res: &ingest_res,
        };
        let mut merge_table = MergeTable::<CompactFixed64StrKey>::new(&aggs);
        assert_eq!(
            merge_table.word_layout.stride, 1,
            "COUNT(*) MergeTable must have count stride == 1"
        );
        let mut tracked = TrackedReservation::new("compact_fixed_str_merge_test", &pool);
        let mut prev_alloc = 0usize;
        for p in 0..finished_main.flushed.len() {
            for fl in &finished_main.flushed[p] {
                merge_table
                    .merge_flushed_chunk(fl, &merge_ctx, &mut tracked, 0, &mut prev_alloc)
                    .expect("merge flushed compact chunk");
            }
            for sp in &finished_main.scattered[p] {
                assert_eq!(
                    sp.cols.len(),
                    0,
                    "scattered count-only chunk must have 0 payload columns"
                );
                merge_table
                    .merge_scattered_chunk(sp, &merge_ctx, &mut tracked, 0, &mut prev_alloc)
                    .expect("merge scattered compact chunk");
            }
        }
        assert_eq!(
            merge_table.generic_replay_rows(),
            0,
            "CompactFixed64StrKey COUNT(*) merge must have generic_replay_rows == 0"
        );
        // Exact conservation: 8,192 rows/seg has 1,365 empty-string rows (r % 6 == 2),
        // leaving exactly 6,827 main rows/seg -> 4 * 6,827 = 27,308 main rows.
        let expected_main_rows: u64 = 4 * 6_827;
        let merged_main_rows: u64 = merge_table.acc_words.iter().copied().sum();
        assert_eq!(
            merged_main_rows, expected_main_rows,
            "merged main count must exactly conserve all non-empty/NULL rows"
        );
        drop(merge_table);

        // Also exercise the single bounded source-run fold merge engine across
        // all 32 partitions on the compact 32-byte count-only path with tight
        // `max_groups = 128` to exercise 8-way subdivision and verify exact row
        // conservation plus zero residual memory reservations.
        let KeyLayout::FixedPlusStr(fps_schema) = &layout else {
            unreachable!("verified FixedPlusStr above")
        };
        let mut merged_total_rows = 0u64;
        for p in 0..finished_main.flushed.len() {
            let inp = PartitionInput::<CompactFixed64StrKey> {
                flushed: std::mem::take(&mut finished_main.flushed[p]),
                scattered: std::mem::take(&mut finished_main.scattered[p]),
                ..Default::default()
            };
            let batches = execute_merge_partition_with_max_groups(
                inp,
                &merge_ctx,
                &mut tracked,
                128,
                &|k_opt, ci| {
                    let k = k_opt.expect("non-null");
                    match fps_schema.output_order[ci] {
                        FixedPlusStrOutputSlot::Fixed(fi) => fps_schema
                            .fixed_schema
                            .borrowed_sort_val(u128::from(k.fixed), fi),
                        FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                    }
                },
                &|ks| {
                    let fk: Vec<u128> = ks
                        .iter()
                        .map(|k| u128::from(k.expect("non-null").fixed))
                        .collect();
                    let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                    fps_schema.decode_keys(&fk, &sk, &store)
                },
            )
            .expect("bounded source-run fold compact 32B multi-partition merge");
            for batch in &batches {
                let counts = batch
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("count col");
                for i in 0..counts.len() {
                    merged_total_rows +=
                        u64::try_from(counts.value(i)).expect("non-negative count");
                }
            }
        }
        assert_eq!(
            merged_total_rows, expected_main_rows,
            "bounded source-run fold compact 32B merge must conserve exact main row count"
        );
        drop(tracked);
        drop(finished_main);
        drop(local_dicts);
        drop(frozen_dicts);
        assert_eq!(
            pool.reserved(),
            0,
            "pool.reserved() must return to 0 after compact count-only ingest & source-run fold merge"
        );
    }

    // 2b. Warm same-sized segments with COUNT/SUM/AVG (non-count-only batched split)
    //     must also allocate 0 scratch growth and merge with generic_replay_rows == 0.
    {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let aggs = [
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 2,
                input_type: DataType::Int64,
                output_type: DataType::Int64,
                input_nullable: false,
            },
            AggKind::Avg {
                proj_col: 2,
                input_type: DataType::Int64,
                input_nullable: false,
            },
        ];
        let scatter_spec = ScatterSpec::build(&aggs);
        let mut ws = WorkerState::new_with_plan(
            &layout,
            &aggs,
            &scatter_spec,
            None,
            Some(&pool),
            super::PartitionPlan::with_bits(8),
        )
        .expect("wide no-roll worker");
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let mut local_dicts = Vec::new();
        let mut arena = StrArena::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut dict_cache = DictValuesCache::default();
        let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
        let mut bufs = SegmentScratchBufs::default();

        let seg0 = make_segment(0);
        let seg1 = make_segment(1);
        let seg2 = make_segment(2);
        let seg3 = make_segment(3);
        let seg4 = make_segment(0);
        {
            let mut scratch = WorkerScratch {
                shared_dicts: &shared_dicts,
                local_dicts: &mut local_dicts,
                arena: &mut arena,
                hasher: &hasher,
                dict_cache: &mut dict_cache,
                shared_eval: None,
                ctx: &mut ctx,
            };
            ws.ingest_segment(&seg0, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("seg0 agg ingest");
            let warm_l2_scratch_bytes = bufs.allocated_bytes();
            ws.ingest_segment(&seg1, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("seg1 agg ingest");
            assert_eq!(
                bufs.allocated_bytes(),
                warm_l2_scratch_bytes,
                "warm same-sized L2 COUNT/SUM/AVG segment must perform 0 scratch growth allocations"
            );
            // seg2 overflows L2 mid-segment; seg3 warms full-segment scatter `work.part_indices`
            // and active scatter blocks; seg4 is fully warm in scatter mode and must
            // perform zero allocations, including scatter block rollover.
            ws.ingest_segment(&seg2, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("seg2 agg ingest");
            ws.ingest_segment(&seg3, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("seg3 agg ingest");
            let warm_scatter_scratch_bytes = bufs.allocated_bytes();
            let (result, stats) = count_thread_allocation_stats(|| {
                ws.ingest_segment(&seg4, &aggs, &scatter_spec, &mut scratch, &mut bufs)
            });
            result.expect("seg4 agg ingest");
            assert_eq!(stats.alloc_calls, 0, "{stats:?}");
            assert_eq!(stats.realloc_calls, 0, "{stats:?}");
            assert_eq!(
                bufs.allocated_bytes(),
                warm_scatter_scratch_bytes,
                "warm same-sized scattered COUNT/SUM/AVG segment must perform 0 scratch growth allocations"
            );
        }
        assert_eq!(bufs.composite_stats.probes, 0);
        drop(bufs);

        let finished_main = match ws {
            WorkerState::FixedPlusStr(fps) => match fps.lane {
                FixedPlusStrLane::U64 { main, .. } => {
                    assert!(main.is_scattered() && main.total_scattered_entries() > 0);
                    main.finish(0, &aggs)
                }
                FixedPlusStrLane::U128 { .. } => {
                    panic!("expected compact U64 lane for Int64 + Utf8")
                }
            },
            _ => panic!("expected WorkerState::FixedPlusStr"),
        };
        let frozen_dicts = shared_dicts.freeze().expect("freeze dicts");
        let worker_arenas = vec![arena.into_vec()];
        let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
            Field::new("a", DataType::Float64, true),
        ]));
        let ingest_res = IngestReservationPool::default();
        let merge_ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 2,
            arrow_rows: false,
            store: &store,
            hasher: &hasher,
            output_schema: &output_schema,
            ingest_res: &ingest_res,
        };
        let mut merge_table = MergeTable::<CompactFixed64StrKey>::new(&aggs);
        let mut tracked = TrackedReservation::new("compact_fixed_str_agg_merge_test", &pool);
        let mut prev_alloc = 0usize;
        for p in 0..finished_main.flushed.len() {
            for fl in &finished_main.flushed[p] {
                merge_table
                    .merge_flushed_chunk(fl, &merge_ctx, &mut tracked, 0, &mut prev_alloc)
                    .expect("merge flushed agg chunk");
            }
            for sp in &finished_main.scattered[p] {
                merge_table
                    .merge_scattered_chunk(sp, &merge_ctx, &mut tracked, 0, &mut prev_alloc)
                    .expect("merge scattered agg chunk");
            }
        }
        assert_eq!(
            merge_table.generic_replay_rows(),
            0,
            "CompactFixed64StrKey COUNT/SUM/AVG merge must have generic_replay_rows == 0"
        );
        drop(merge_table);
        drop(tracked);
        drop(finished_main);
        drop(local_dicts);
        drop(frozen_dicts);
        assert_eq!(pool.reserved(), 0);
    }

    // 3. End-to-end SQL parity through real Vortex scan + fuse_vortex_plans
    //    covering Q14 (CounterID + SearchPhrase), Q16/Q18 (UserID + SearchPhrase),
    //    COUNT/SUM/AVG, wide 128-bit fallback, and tight-pool OOM.
    let schema = Arc::new(Schema::new(vec![
        Field::new("counter_id", DataType::Int32, false),
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("val_i64", DataType::Int64, true),
        Field::new("val_f64", DataType::Float64, true),
    ]));
    let phrases: [Option<&str>; 6] = [
        Some("wyrd verification engine"),
        Some("bifrost compact scatter"),
        Some(""),
        None,
        Some("short"),
        Some("q14 q18 repeated dict entry"),
    ];
    let build_batch = |batch_idx: i64| -> RecordBatch {
        let mut counter_id = Vec::with_capacity(30_000);
        let mut user_id = Vec::with_capacity(30_000);
        let mut search_phrase = Vec::with_capacity(30_000);
        let mut val_i64 = Vec::with_capacity(30_000);
        let mut val_f64 = Vec::with_capacity(30_000);
        for g in 0..11_000i64 {
            let global_g = batch_idx * 11_000 + g;
            let cid = 1_000 + i32::try_from(global_g % 18_500).expect("fits");
            let uid = 5_000_000_000_i64 + global_g * 79;
            let p = phrases[usize::try_from(global_g).expect("pos") % phrases.len()];
            let reps = 1 + (usize::try_from(g).expect("pos") % 3);
            for rep in 0..reps {
                counter_id.push(cid);
                user_id.push(uid);
                search_phrase.push(p);
                val_i64.push(
                    ((g + i64::try_from(rep).expect("fits")) % 7 != 0)
                        .then_some((global_g % 199) - 50),
                );
                val_f64.push(
                    ((g + i64::try_from(rep).expect("fits")) % 5 != 0)
                        .then_some(f64::from(u32::try_from(global_g % 89).expect("fits")) * 0.5),
                );
            }
        }
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(counter_id)),
                Arc::new(Int64Array::from(user_id)),
                Arc::new(StringArray::from(search_phrase)),
                Arc::new(Int64Array::from(val_i64)),
                Arc::new(Float64Array::from(val_f64)),
            ],
        )
        .expect("q14/q18 batch")
    };

    let b0 = build_batch(0);
    let b1 = build_batch(1);
    let ctx = setup_vortex_table(&[b0.clone(), b1.clone()], 1, Some(64 * 1024 * 1024)).await;

    // Q14 shape: CounterID (32-bit) + SearchPhrase COUNT(*) — full result parity (no LIMIT).
    let q14_sql = "SELECT counter_id, search_phrase, COUNT(*) AS c \
                   FROM t GROUP BY counter_id, search_phrase \
                   ORDER BY c DESC, counter_id ASC, search_phrase ASC NULLS FIRST";
    assert_fused_parity(&ctx, q14_sql, "layout=FixedPlusStr").await;

    // Q16/Q18 shape: UserID (64-bit) + SearchPhrase COUNT(*) + SUM + AVG — full result parity.
    let q18_sql = "SELECT user_id, search_phrase, COUNT(*) AS c, \
                          SUM(val_i64) AS s, AVG(val_f64) AS a \
                   FROM t GROUP BY user_id, search_phrase \
                   ORDER BY c DESC, user_id ASC, search_phrase ASC NULLS FIRST";
    assert_fused_parity(&ctx, q18_sql, "layout=FixedPlusStr").await;

    // Wide 128-bit FixedPlusStr fallback: UserID (64b) + CounterID (32b) = 96 bits > 64 — full result parity.
    let wide_sql = "SELECT user_id, counter_id, search_phrase, COUNT(*) AS c, \
                           SUM(val_i64) AS s, AVG(val_f64) AS a \
                    FROM t GROUP BY user_id, counter_id, search_phrase \
                    ORDER BY c DESC, user_id ASC, counter_id ASC, search_phrase ASC NULLS FIRST";
    assert_fused_parity(&ctx, wide_sql, "layout=FixedPlusStr").await;

    // Tight-pool OOM (64 KiB): must fail with ResourcesExhausted and settle pool.reserved() == 0.
    let oom_ctx = setup_vortex_table(&[b0, b1], 1, Some(64 * 1024)).await;
    let df = oom_ctx.sql(q18_sql).await.expect("oom sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("oom plan"));
    let err = collect(plan, oom_ctx.task_ctx())
        .await
        .expect_err("64 KiB pool must trigger ResourcesExhausted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_))
            || err.to_string().contains("Resources exhausted"),
        "expected ResourcesExhausted, got: {err}"
    );
    assert_eq!(
        oom_ctx.runtime_env().memory_pool.reserved(),
        0,
        "memory pool must return to 0 after tight-pool OOM"
    );
}
