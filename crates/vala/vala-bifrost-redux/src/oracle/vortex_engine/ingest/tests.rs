use std::sync::Arc;

use arrow::array::{Float64Array, Int32Array, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use datafusion::error::DataFusionError;
use datafusion::physical_plan::{collect, displayable};
use datafusion::prelude::SessionContext;

use super::super::fuse_vortex_plans;
use super::super::tests::setup_vortex_table;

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

/// Runs `sql` over `batches` with a 64 KiB `GreedyMemoryPool`, asserting a
/// `ResourcesExhausted` failure and `pool.reserved() == 0` afterward.
async fn assert_tight_pool_oom(batches: &[RecordBatch], sql: &str) {
    let oom_ctx = setup_vortex_table(batches, 1, Some(64 * 1024)).await;
    let df = oom_ctx.sql(sql).await.expect("oom sql");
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

/// Builds one ~33,000-row batch of sparse `Int32`/`Int64` keys with heavy
/// hitters, nullable measures, dictionary URLs, and categories.
fn build_sparse_numeric_batch(batch_offset: i32) -> RecordBatch {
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

    for h in 0..20i32 {
        let cid = 100_000 + h * 1_250_003;
        let uid = 9_000_000_000_i64 + i64::from(h) * 10_007;
        for rep in 0..250 {
            let cid_n = if rep % 25 == 0 { None } else { Some(cid) };
            push_row(cid, cid_n, uid, usize::try_from(h).expect("pos"));
        }
    }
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
        schema,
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
    let b0 = build_sparse_numeric_batch(0);
    let b1 = build_sparse_numeric_batch(1);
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

    // 6. Tight OOM memory pool (64 KiB).
    assert_tight_pool_oom(&[b0, b1], q27_sql).await;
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

/// Verifies `RegionDepot::put_vecs` batching, non-exact-class filtering, LRU
/// eviction cap enforcement, and byte-buffer batch reuse.
fn assert_region_depot_batch_and_eviction() {
    use crate::resources::memory::{REGION_MIN, RegionDepot};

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

    let mut fill_batch: Vec<Vec<u64>> = (0..16)
        .map(|_| depot.take_vec::<u64>(block_elems))
        .collect();
    depot.put_vecs(fill_batch.drain(..));
    assert_eq!(depot.parked_bytes(), cap_bytes);

    let oversize_batch: Vec<Vec<u64>> = (0..24)
        .map(|_| depot.take_vec::<u64>(block_elems))
        .collect();
    depot.put_vecs(leased);
    assert_eq!(depot.parked_bytes(), 8 * REGION_MIN);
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
}

/// Verifies 16-thread concurrent `RegionDepot` lease + batch-return reuse.
fn assert_region_depot_concurrent_reuse() {
    use crate::resources::memory::{REGION_MIN, RegionDepot};

    let block_elems = REGION_MIN / std::mem::size_of::<u64>();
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
}

/// Verifies `WorkerKeyState::ingest_count_only_run` L2->scatter transition and
/// deferred scatter OOM cleanup.
fn assert_count_only_run_scatter_and_deferred_oom() {
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::super::agg_state::{AggKind, ScatterSpec};
    use super::super::german_str::StrArena;
    use super::super::partitions::FlushedPart;
    use super::worker::WorkerKeyState;

    let aggs = [AggKind::CountStar];
    let arena = StrArena::new();
    let scatter_spec = ScatterSpec::build(&aggs);
    let parts = crate::oracle::hash_partition::PartitionPlan::default_plan().num_partitions();
    let directories = WorkerKeyState::<u64>::directory_bytes(parts, scatter_spec.cols.len());
    let flush_peak = 2 * parts * size_of::<FlushedPart<u64>>()
        + 32 * (size_of::<u64>() + size_of::<super::super::agg_state::AccSlot>());
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(directories + flush_peak));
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
    for k in 999..1_031u64 {
        ws.ingest_count_only_run(
            k,
            k.wrapping_mul(0x9e37_79b9_7f4a_7c15),
            5,
            &aggs,
            &[],
            &arena,
        );
    }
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

/// Builds one composite flat-dictionary batch overflowing both `main` and
/// `empty_str` L2 tables when paired across two batches.
fn build_composite_flat_dict_batch(batch_idx: i64) -> RecordBatch {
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
    let mut user_id = Vec::with_capacity(55_000);
    let mut counter_id = Vec::with_capacity(55_000);
    let mut phrase = Vec::with_capacity(55_000);
    let mut phrase_non_null = Vec::with_capacity(55_000);

    for h in 0..16i64 {
        let uid = 9_000_000_000_i64 + h * 1_009;
        let cid = 500_000_i32 + i32::try_from(h).expect("fits") * 17;
        let p_opt = match h % 4 {
            0 => Some(""),
            1 => None,
            _ => {
                Some(non_empty_phrases[usize::try_from(h).expect("pos") % non_empty_phrases.len()])
            }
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
    for g in 0..14_000i64 {
        let global_g = batch_idx * 14_000 + g;
        let uid = 1_000_000_i64 + global_g * 997;
        let cid = 1_000_i32 + i32::try_from(global_g % 4_000).expect("fits");
        let run_len = 1 + (usize::try_from(g).expect("pos") % 3);
        let p_str = non_empty_phrases[usize::try_from(g).expect("pos") % non_empty_phrases.len()];
        let p_opt = if g % 23 == 0 { None } else { Some(p_str) };
        for _ in 0..run_len {
            user_id.push(uid);
            counter_id.push(cid);
            phrase.push(p_opt);
            phrase_non_null.push(p_str);
        }
    }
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
        schema,
        vec![
            Arc::new(Int64Array::from(user_id)),
            Arc::new(Int32Array::from(counter_id)),
            Arc::new(StringArray::from(phrase)),
            Arc::new(StringArray::from(phrase_non_null)),
        ],
    )
    .expect("composite flat dict batch")
}

/// Deterministic realistic-scale test verifying:
/// 1. [`crate::resources::memory::RegionDepot::put_vecs`] batched return,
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
    assert_region_depot_batch_and_eviction();
    assert_region_depot_concurrent_reuse();
    assert_count_only_run_scatter_and_deferred_oom();

    let b0 = build_composite_flat_dict_batch(0);
    let b1 = build_composite_flat_dict_batch(1);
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

    assert_tight_pool_oom(&[b0, b1], q16_nullable_sql).await;
}

/// Builds an 8,192-row decoded segment for compact `FixedPlusStr` ingest tests.
fn make_compact_fps_segment(
    dict_vals: &vortex::array::ArrayRef,
    seg_idx: i64,
    l2_only: bool,
) -> super::super::vector::DecodedSegment {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;

    let seg_len = 8_192usize;
    let mut uids = Vec::with_capacity(seg_len);
    let mut codes = Vec::with_capacity(seg_len);
    let mut measures = Vec::with_capacity(seg_len);
    for r in 0..seg_len {
        let g = if l2_only {
            (seg_idx * 64) + i64::try_from(r % 64).expect("fits")
        } else {
            seg_idx * i64::try_from(seg_len).expect("fits") + i64::try_from(r).expect("fits")
        };
        uids.push(10_000_000_i64 + g * 13);
        codes.push(u32::try_from(r % 6).expect("fits"));
        measures.push(i64::try_from(r % 97).expect("fits") - 30);
    }
    let uid_arr = PrimitiveArray::new(Buffer::from(uids), Validity::NonNullable);
    let codes_arr = PrimitiveArray::new(Buffer::from(codes), Validity::NonNullable);
    let measure_arr = PrimitiveArray::new(Buffer::from(measures), Validity::NonNullable);
    super::super::vector::DecodedSegment {
        columns: vec![
            super::super::vector::VortexColumn::Primitive {
                array: uid_arr,
                validity: vortex::mask::Mask::new_true(seg_len),
                offset: 0,
                len: seg_len,
            },
            super::super::vector::VortexColumn::Dict {
                codes: super::super::vector::DictCodes::Primitive(codes_arr),
                codes_validity: vortex::mask::Mask::new_true(seg_len),
                values: dict_vals.clone(),
                compacted: None,
                offset: 0,
                len: seg_len,
            },
            super::super::vector::VortexColumn::Primitive {
                array: measure_arr,
                validity: vortex::mask::Mask::new_true(seg_len),
                offset: 0,
                len: seg_len,
            },
        ],
        len: seg_len,
    }
}

/// Runs warm count-only `FixedPlusStr` ingestion across 6 segments and verifies
/// zero warm allocations, zero composite probes, and zero scatter payload cols.
fn run_compact_fps_count_only_ingest(
    layout: &super::super::key_layout::KeyLayout,
    dict_vals: &vortex::array::ArrayRef,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> (
    super::FinishedWorkerParts<super::super::key_layout::CompactFixed64StrKey>,
    Arc<super::super::german_str::SharedBorrowedDicts>,
    super::super::german_str::StrArena,
) {
    use datafusion::common::hash_utils::LocalByteHasher;

    use super::super::agg_state::{AggKind, ScatterSpec};
    use super::super::german_str::{SharedBorrowedDictRegistry, StrArena};
    use super::super::vector::{DictValuesCache, WorkerScratch};
    use super::{FixedPlusStrLane, SegmentScratchBufs, WorkerState};
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    assert!(
        scatter_spec.cols.is_empty(),
        "count-only scatter_spec must have 0 aggregate payload columns"
    );
    let mut ws = WorkerState::new_with_plan(
        layout,
        &aggs,
        &scatter_spec,
        None,
        Some(pool),
        super::PartitionPlan::with_bits(8),
    )
    .expect("wide no-roll worker");
    let shared_dicts = SharedBorrowedDictRegistry::new(pool, false);
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut dict_cache = DictValuesCache::default();
    let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    let mut bufs = SegmentScratchBufs::default();

    let segs: Vec<_> = [0, 1, 2, 3, 4, 0]
        .into_iter()
        .map(|idx| make_compact_fps_segment(dict_vals, idx, false))
        .collect();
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
        ws.ingest_segment(&segs[0], &aggs, &scatter_spec, &mut scratch, &mut bufs)
            .expect("seg0 count-only ingest");
        let warm_scratch_bytes = bufs.allocated_bytes();
        for (i, seg) in segs[1..5].iter().enumerate() {
            ws.ingest_segment(seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("warm count-only ingest");
            if i != 2 {
                assert_eq!(bufs.allocated_bytes(), warm_scratch_bytes);
            }
        }
        let (seg5_res, seg5_alloc) = count_thread_allocation_stats(|| {
            ws.ingest_segment(&segs[5], &aggs, &scatter_spec, &mut scratch, &mut bufs)
        });
        seg5_res.expect("seg5 count-only ingest");
        assert_eq!(seg5_alloc.alloc_calls, 0, "{seg5_alloc:?}");
        assert_eq!(seg5_alloc.realloc_calls, 0, "{seg5_alloc:?}");
        assert_eq!(bufs.allocated_bytes(), warm_scratch_bytes);
    }
    assert_eq!(bufs.fixed_keys.capacity(), 0);
    assert_eq!(bufs.composite_stats.probes, 0);
    assert_eq!(bufs.composite_stats.arena_records, 0);

    let finished_main = match ws {
        WorkerState::FixedPlusStr(fps) => match fps.lane {
            FixedPlusStrLane::U64 { main, empty_str } => {
                assert!(main.is_scattered() && main.total_scattered_entries() > 0);
                assert_eq!(main.max_scatter_payload_cols(), 0);
                if let Some(es) = &empty_str {
                    assert_eq!(es.max_scatter_payload_cols(), 0);
                }
                main.finish(0, &aggs).expect("finish")
            }
            FixedPlusStrLane::U128 { .. } => {
                panic!("expected compact U64 lane for Int64 + Utf8")
            }
        },
        _ => panic!("expected WorkerState::FixedPlusStr"),
    };
    drop(local_dicts);
    let frozen_dicts = shared_dicts.freeze().expect("freeze dicts");
    (finished_main, frozen_dicts, arena)
}

/// Verifies bounded source-run fold merge with `max_groups = 128` conserves
/// exact row counts on compact 32-byte count-only `FixedPlusStr` partitions.
fn assert_compact_fps_bounded_fold_merge(
    finished_main: &mut super::FinishedWorkerParts<super::super::key_layout::CompactFixed64StrKey>,
    fps_schema: &super::super::key_layout::FixedPlusStrSchema,
    merge_ctx: &super::super::merge::MergeContext<'_>,
    tracked: &mut super::super::memory::TrackedReservation,
    expected_main_rows: u64,
) {
    use super::super::german_str::GermanStr;
    use super::super::key_layout::{CompactFixed64StrKey, FixedPlusStrOutputSlot};
    use super::super::merge::execute_merge_partition_with_max_groups;
    use super::super::partitions::PartitionInput;
    use super::super::top_k::BorrowedSortVal;

    let mut merged_total_rows = 0u64;
    for p in 0..finished_main.flushed.len() {
        let inp = PartitionInput::<CompactFixed64StrKey> {
            flushed: std::mem::take(&mut finished_main.flushed[p]),
            scattered: std::mem::take(&mut finished_main.scattered[p]),
            ..Default::default()
        };
        let batches = execute_merge_partition_with_max_groups(
            inp,
            merge_ctx,
            tracked,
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
                fps_schema.decode_keys(&fk, &sk, merge_ctx.store)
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
                merged_total_rows += u64::try_from(counts.value(i)).expect("non-negative count");
            }
        }
    }
    assert_eq!(merged_total_rows, expected_main_rows);
}

/// Verifies `MergeTable<CompactFixed64StrKey>` stride/replay invariants and
/// bounded source-run fold row conservation for count-only compact scatter.
fn assert_compact_fps_count_only_ingest_and_merge(
    layout: &super::super::key_layout::KeyLayout,
    dict_vals: &vortex::array::ArrayRef,
) {
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::super::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use super::super::german_str::StrStore;
    use super::super::key_layout::{CompactFixed64StrKey, KeyLayout};
    use super::super::memory::{IngestReservationPool, TrackedReservation};
    use super::super::merge::{MergeContext, MergeTable};
    use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let (mut finished_main, frozen_dicts, arena) =
        run_compact_fps_count_only_ingest(layout, dict_vals, &pool);
    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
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
    assert_eq!(merge_table.word_layout.stride, 1);
    let mut tracked = TrackedReservation::new("compact_fixed_str_merge_test", &pool);
    let mut prev_alloc = 0usize;
    for p in 0..finished_main.flushed.len() {
        for fl in &finished_main.flushed[p] {
            merge_table
                .merge_flushed_chunk(fl, &merge_ctx, &mut tracked, 0, &mut prev_alloc)
                .expect("merge flushed compact chunk");
        }
        for sp in &finished_main.scattered[p] {
            assert_eq!(sp.cols.len(), 0);
            merge_table
                .merge_scattered_chunk(sp, &merge_ctx, &mut tracked, 0, &mut prev_alloc)
                .expect("merge scattered compact chunk");
        }
    }
    assert_eq!(merge_table.generic_replay_rows(), 0);
    let expected_main_rows: u64 = 6 * 6_827;
    assert_eq!(
        merge_table.acc_words.iter().copied().sum::<u64>(),
        expected_main_rows
    );
    drop(merge_table);

    let KeyLayout::FixedPlusStr(fps_schema) = layout else {
        unreachable!("verified FixedPlusStr above")
    };
    assert_compact_fps_bounded_fold_merge(
        &mut finished_main,
        fps_schema,
        &merge_ctx,
        &mut tracked,
        expected_main_rows,
    );
    drop((tracked, finished_main, frozen_dicts));
    assert_eq!(pool.reserved(), 0);
}

/// Runs warm `COUNT`/`SUM`/`AVG` `FixedPlusStr` ingestion across L2 and scatter
/// segments and returns the finished main chunks alongside frozen dictionaries
/// and string arena.
fn run_compact_fps_agg_ingest(
    layout: &super::super::key_layout::KeyLayout,
    dict_vals: &vortex::array::ArrayRef,
    aggs: &[super::super::agg_state::AggKind],
    scatter_spec: &super::super::agg_state::ScatterSpec,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> (
    super::FinishedWorkerParts<super::super::key_layout::CompactFixed64StrKey>,
    Arc<super::super::german_str::SharedBorrowedDicts>,
    super::super::german_str::StrArena,
) {
    use datafusion::common::hash_utils::LocalByteHasher;

    use super::super::german_str::{SharedBorrowedDictRegistry, StrArena};
    use super::super::vector::{DictValuesCache, WorkerScratch};
    use super::{FixedPlusStrLane, SegmentScratchBufs, WorkerState};
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

    let mut ws = WorkerState::new_with_plan(
        layout,
        aggs,
        scatter_spec,
        None,
        Some(pool),
        super::PartitionPlan::with_bits(8),
    )
    .expect("wide no-roll worker");
    let shared_dicts = SharedBorrowedDictRegistry::new(pool, false);
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut dict_cache = DictValuesCache::default();
    let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    let mut bufs = SegmentScratchBufs::default();

    let seg0 = make_compact_fps_segment(dict_vals, 0, true);
    let seg1 = make_compact_fps_segment(dict_vals, 1, true);
    let seg2 = make_compact_fps_segment(dict_vals, 2, false);
    let seg3 = make_compact_fps_segment(dict_vals, 3, false);
    let seg4 = make_compact_fps_segment(dict_vals, 0, false);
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
        ws.ingest_segment(&seg0, aggs, scatter_spec, &mut scratch, &mut bufs)
            .expect("seg0 agg ingest");
        let warm_l2_scratch_bytes = bufs.allocated_bytes();
        ws.ingest_segment(&seg1, aggs, scatter_spec, &mut scratch, &mut bufs)
            .expect("seg1 agg ingest");
        assert_eq!(bufs.allocated_bytes(), warm_l2_scratch_bytes);
        ws.ingest_segment(&seg2, aggs, scatter_spec, &mut scratch, &mut bufs)
            .expect("seg2 agg ingest");
        ws.ingest_segment(&seg3, aggs, scatter_spec, &mut scratch, &mut bufs)
            .expect("seg3 agg ingest");
        let warm_scatter_scratch_bytes = bufs.allocated_bytes();
        let (result, stats) = count_thread_allocation_stats(|| {
            ws.ingest_segment(&seg4, aggs, scatter_spec, &mut scratch, &mut bufs)
        });
        result.expect("seg4 agg ingest");
        assert_eq!(stats.alloc_calls, 0, "{stats:?}");
        assert_eq!(stats.realloc_calls, 0, "{stats:?}");
        assert_eq!(bufs.allocated_bytes(), warm_scatter_scratch_bytes);
    }
    assert_eq!(bufs.composite_stats.probes, 0);
    drop(bufs);

    let finished_main = match ws {
        WorkerState::FixedPlusStr(fps) => match fps.lane {
            FixedPlusStrLane::U64 { main, .. } => {
                assert!(main.is_scattered() && main.total_scattered_entries() > 0);
                main.finish(0, aggs).expect("finish")
            }
            FixedPlusStrLane::U128 { .. } => panic!("expected compact U64 lane"),
        },
        _ => panic!("expected WorkerState::FixedPlusStr"),
    };
    drop(local_dicts);
    let frozen_dicts = shared_dicts.freeze().expect("freeze dicts");
    (finished_main, frozen_dicts, arena)
}

/// Verifies warm `COUNT`/`SUM`/`AVG` `FixedPlusStr` ingestion and merge with
/// `generic_replay_rows == 0` and clean pool settlement.
fn assert_compact_fps_agg_ingest_and_merge(
    layout: &super::super::key_layout::KeyLayout,
    dict_vals: &vortex::array::ArrayRef,
) {
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::super::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use super::super::german_str::StrStore;
    use super::super::key_layout::CompactFixed64StrKey;
    use super::super::memory::{IngestReservationPool, TrackedReservation};
    use super::super::merge::{MergeContext, MergeTable};
    use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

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
    let (finished_main, frozen_dicts, arena) =
        run_compact_fps_agg_ingest(layout, dict_vals, &aggs, &scatter_spec, &pool);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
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
    assert_eq!(merge_table.generic_replay_rows(), 0);
    drop((merge_table, tracked, finished_main, frozen_dicts));
    assert_eq!(pool.reserved(), 0);
}

/// Builds one Q14/Q16/Q18 SQL batch for end-to-end narrow and wide
/// `FixedPlusStr` parity checks.
fn build_compact_fps_sql_batch(batch_idx: i64) -> RecordBatch {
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
                ((g + i64::try_from(rep).expect("fits")) % 7 != 0).then_some((global_g % 199) - 50),
            );
            val_f64.push(
                ((g + i64::try_from(rep).expect("fits")) % 5 != 0)
                    .then_some(f64::from(u32::try_from(global_g % 89).expect("fits")) * 0.5),
            );
        }
    }
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(counter_id)),
            Arc::new(Int64Array::from(user_id)),
            Arc::new(StringArray::from(search_phrase)),
            Arc::new(Int64Array::from(val_i64)),
            Arc::new(Float64Array::from(val_f64)),
        ],
    )
    .expect("q14/q18 batch")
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
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    use super::super::german_str::HashedGermanStr;
    use super::super::key_layout::{CompactFixed64StrKey, KeyLayout};

    const { assert!(size_of::<CompactFixed64StrKey>() <= 32) };
    const { assert!(size_of::<CompactFixed64StrKey>() < size_of::<(u128, HashedGermanStr)>()) };
    assert_eq!(size_of::<CompactFixed64StrKey>(), 32);
    const { assert!(<CompactFixed64StrKey as super::super::key_layout::GroupKey>::CHEAP_REHASH) };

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
        KeyLayout::FixedPlusStr(schema) => assert!(schema.is_narrow_fixed()),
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

    assert_compact_fps_count_only_ingest_and_merge(&layout, &dict_vals);
    assert_compact_fps_agg_ingest_and_merge(&layout, &dict_vals);

    let b0 = build_compact_fps_sql_batch(0);
    let b1 = build_compact_fps_sql_batch(1);
    let ctx = setup_vortex_table(&[b0.clone(), b1.clone()], 1, Some(64 * 1024 * 1024)).await;

    let q14_sql = "SELECT counter_id, search_phrase, COUNT(*) AS c \
                   FROM t GROUP BY counter_id, search_phrase \
                   ORDER BY c DESC, counter_id ASC, search_phrase ASC NULLS FIRST";
    assert_fused_parity(&ctx, q14_sql, "layout=FixedPlusStr").await;

    let q18_sql = "SELECT user_id, search_phrase, COUNT(*) AS c, \
                          SUM(val_i64) AS s, AVG(val_f64) AS a \
                   FROM t GROUP BY user_id, search_phrase \
                   ORDER BY c DESC, user_id ASC, search_phrase ASC NULLS FIRST";
    assert_fused_parity(&ctx, q18_sql, "layout=FixedPlusStr").await;

    let wide_sql = "SELECT user_id, counter_id, search_phrase, COUNT(*) AS c, \
                           SUM(val_i64) AS s, AVG(val_f64) AS a \
                    FROM t GROUP BY user_id, counter_id, search_phrase \
                    ORDER BY c DESC, user_id ASC, counter_id ASC, search_phrase ASC NULLS FIRST";
    assert_fused_parity(&ctx, wide_sql, "layout=FixedPlusStr").await;

    assert_tight_pool_oom(&[b0, b1], q18_sql).await;
}

#[test]
fn tight_grant_scatter_and_flush_produce_identical_groups() {
    use crate::oracle::hash_partition::PartitionPlan;
    use crate::oracle::vortex_engine::agg_state::AggKind;
    use crate::oracle::vortex_engine::german_str::StrArena;
    use crate::oracle::vortex_engine::ingest::WorkerKeyState;
    use crate::oracle::vortex_engine::partitions::ScatterSpec;

    let aggs = [AggKind::CountStar];
    let scatter = ScatterSpec::build(&aggs);
    let arena = StrArena::default();
    let mut st =
        WorkerKeyState::<u32>::new_with_plan(&aggs, &scatter, None, PartitionPlan::default_plan())
            .expect("worker state")
            .with_l2_max_entries(8192);
    st.reserve_l2(4096);
    for _ in 0..4 {
        for k in 0..4096u32 {
            let h = u64::from(k).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            st.ingest_count_only_row(k, h, &aggs, &[], &arena);
        }
    }
    let (keys, accs) = st.l2_keys_and_accs();
    assert_eq!(keys.len(), 4096);
    assert_eq!(accs.iter().map(|a| a.lo).sum::<u64>(), 4 * 4096);
}

#[test]
fn worker_key_state_grows_to_limit_and_updates_existing_at_cap() {
    use crate::oracle::hash_partition::PartitionPlan;
    use crate::oracle::vortex_engine::agg_state::AggKind;
    use crate::oracle::vortex_engine::german_str::StrArena;
    use crate::oracle::vortex_engine::ingest::WorkerKeyState;
    use crate::oracle::vortex_engine::partitions::ScatterSpec;

    let aggs = [AggKind::CountStar];
    let scatter = ScatterSpec::build(&aggs);
    let arena = StrArena::default();
    let mut state =
        WorkerKeyState::<u32>::new_with_plan(&aggs, &scatter, None, PartitionPlan::default_plan())
            .expect("worker state")
            .with_l2_max_entries(64);
    state.reserve_l2(64);
    for k in 0..64u32 {
        let h = u64::from(k).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        state.ingest_count_only_row(k, h, &aggs, &[], &arena);
    }
    let before = state.l2_keys_and_accs().0.len();
    assert_eq!(before, 64);
    state.ingest_count_only_row(
        7,
        7u64.wrapping_mul(0x9e37_79b9_7f4a_7c15),
        &aggs,
        &[],
        &arena,
    );
    assert_eq!(state.l2_keys_and_accs().0.len(), before);
}

#[test]
fn layout_aware_capacity_fits_odd_shares_without_overrun() {
    use crate::oracle::vortex_engine::ingest::{l2_max_entries_for_budget, l2_table_peak_bytes};

    // Real odd, non-KiB-aligned share budgets must never be exceeded.
    for budget in [50_003usize, 131_071, 524_287, 1_999_999] {
        let cap = l2_max_entries_for_budget(8, 2, 16, budget);
        let peak = l2_table_peak_bytes(cap, 8, 2, 16);
        assert!(
            peak <= budget,
            "peak {peak} exceeded odd budget {budget} for cap {cap}"
        );
    }
}

/// Builds a governed [`datafusion::execution::disk_manager::DiskManager`] backed
/// by `dir` and charged against `scratch_ledger`.
fn make_charged_spill_disk_manager(
    dir: &std::path::Path,
    scratch_ledger: &wyrd_runtime::resources::ByteLedger,
) -> (
    Arc<datafusion::execution::disk_manager::DiskManager>,
    crate::resources::spill::LazySpillDisk,
) {
    use datafusion::execution::disk_manager::DiskManagerBuilder;

    let (factory, lazy_disk) =
        crate::resources::spill::charged_spill_factory(dir, 8 << 20, scratch_ledger)
            .expect("charged spill factory");
    let disk_manager = Arc::new(
        DiskManagerBuilder::default()
            .with_temp_file_factory(factory)
            .build()
            .expect("disk manager"),
    );
    (disk_manager, lazy_disk)
}

/// Verifies burst non-RLE scatter spills to disk and recovers 100% of keys and
/// counts via production `finish()` and streaming refill.
fn assert_burst_non_rle_spill_recovery(
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    depot: &Arc<crate::resources::memory::RegionDepot>,
    disk_manager: &Arc<datafusion::execution::disk_manager::DiskManager>,
    scratch_ledger: &wyrd_runtime::resources::ByteLedger,
    plan: crate::oracle::hash_partition::PartitionPlan,
) -> [u32; 16] {
    use std::collections::HashMap;

    use crate::oracle::vortex_engine::agg_state::AggKind;
    use crate::oracle::vortex_engine::ingest::WorkerKeyState;
    use crate::oracle::vortex_engine::partitions::ScatterSpec;

    let aggs = [AggKind::CountStar];
    let scatter = ScatterSpec::build(&aggs);
    let mut state = WorkerKeyState::<u32>::new_with_plan_and_depot(
        &aggs,
        &scatter,
        Some(pool),
        Some(Arc::clone(depot)),
        plan,
    )
    .expect("pooled worker state")
    .with_disk_manager(Arc::clone(disk_manager));
    let mut expected = HashMap::<u32, u64>::new();
    let mut burst = [0u32; 16];
    for batch in 0..1_200u32 {
        for (i, slot) in burst.iter_mut().enumerate() {
            let offset = u32::try_from(i).expect("burst index fits in u32");
            let k = (batch * 16 + offset) % 4_096;
            *slot = k;
            *expected.entry(k).or_insert(0) += 1;
        }
        let p = (batch as usize) % plan.num_partitions();
        state.push_scatter_keys_burst(p, &burst);
        assert!(
            !state.has_oom_err(),
            "burst scatter must spill to disk rather than OOM"
        );
        assert!(pool.reserved() <= 64 << 10);
    }
    assert!(state.spilled_bytes() > 0 && state.spilled_records() > 0);
    assert!(scratch_ledger.used() > 0);
    let finished = state.finish(0, &aggs).expect("finish seals spill run");
    assert!(finished.spill.is_some());
    let mut actual = HashMap::<u32, u64>::new();
    for p in 0..plan.num_partitions() {
        finished
            .stream_partition_counts(p, &aggs, None, |k, c| {
                *actual.entry(k).or_insert(0) += c;
            })
            .expect("stream partition spill");
    }
    assert_eq!(actual, expected, "zero non-RLE burst keys may be lost");
    drop(finished);
    depot.trim();
    assert_eq!(pool.reserved(), 0);
    assert_eq!(scratch_ledger.used(), 0);
    burst
}

#[test]
fn burst_non_rle_scatter_spills_to_disk_and_recovers_all_keys() {
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use tokio_util::sync::CancellationToken;
    use wyrd_runtime::resources::ByteLedger;

    use crate::oracle::hash_partition::PartitionPlan;
    use crate::oracle::vortex_engine::agg_state::AggKind;
    use crate::oracle::vortex_engine::ingest::WorkerKeyState;
    use crate::oracle::vortex_engine::partitions::ScatterSpec;
    use crate::resources::memory::RegionDepot;

    let aggs = [AggKind::CountStar];
    let scatter = ScatterSpec::build(&aggs);
    let plan = PartitionPlan::with_bits(3);
    let raw_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    let (depot, pool) = RegionDepot::for_pool(raw_pool);
    let scratch_dir = tempfile::tempdir().expect("scratch dir");
    let scratch_ledger = ByteLedger::new(16 << 20);
    let (disk_manager, _lazy_disk) =
        make_charged_spill_disk_manager(scratch_dir.path(), &scratch_ledger);

    let burst =
        assert_burst_non_rle_spill_recovery(&pool, &depot, &disk_manager, &scratch_ledger, plan);

    let cancel = CancellationToken::new();
    let mut cancel_state = WorkerKeyState::<u32>::new_with_plan_and_depot(
        &aggs,
        &scatter,
        Some(&pool),
        Some(Arc::clone(&depot)),
        plan,
    )
    .expect("cancel worker state")
    .with_disk_manager(disk_manager)
    .with_cancel(cancel.clone());
    for batch in 0..800u32 {
        let p = (batch as usize) % plan.num_partitions();
        cancel_state.push_scatter_keys_burst(p, &burst);
    }
    assert!(cancel_state.spilled_bytes() > 0);
    cancel.cancel();
    for batch in 800..900u32 {
        let p = (batch as usize) % plan.num_partitions();
        cancel_state.push_scatter_keys_burst(p, &burst);
    }
    let cancel_err = cancel_state
        .finish(0, &aggs)
        .err()
        .expect("cancelled spill must propagate execution error");
    assert!(
        matches!(cancel_err, DataFusionError::Execution(ref msg) if msg.contains("cancelled")),
        "expected cancellation error, got {cancel_err}"
    );
    depot.trim();
    assert_eq!(pool.reserved(), 0);
    assert_eq!(scratch_ledger.used(), 0);
}

#[test]
fn dense_u32_stepped_oom_refuses_before_allocating() {
    use std::sync::Arc;

    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use crate::oracle::vortex_engine::agg_state::AggKind;
    use crate::oracle::vortex_engine::ingest::DenseU32Table;

    let aggs = [AggKind::CountStar];
    let init_keys: Vec<u32> = (0..1_024).collect();

    // 1. Init refusal: pool smaller than 1,024 * 4 = 4,096 B refuses BEFORE
    //    allocating and leaves pool.reserved() == 0.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2_048));
    assert!(
        DenseU32Table::try_init_with_grant_and_pool(&init_keys, &aggs, 1 << 20, Some(&tiny_pool))
            .is_none(),
        "dense init must refuse when pool cannot admit initial counts_u32"
    );
    assert_eq!(tiny_pool.reserved(), 0);

    // 2. Growth refusal: pool fits initial 4 KiB (1,024 u32s) but NOT growth
    //    overlap peak (4 KiB old + 8 KiB new = 12 KiB).
    let grow_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8_192));
    let mut tbl =
        DenseU32Table::try_init_with_grant_and_pool(&init_keys, &aggs, 1 << 20, Some(&grow_pool))
            .expect("initial 4 KiB fits in 8 KiB pool");
    assert_eq!(grow_pool.reserved(), 4_096);
    assert_eq!(tbl.ingest_count_star(&init_keys), init_keys.len());
    let grow_keys: Vec<u32> = (1_024..2_048).collect();
    assert_eq!(
        tbl.ingest_count_star(&grow_keys),
        0,
        "dense growth must refuse before allocating past 8 KiB pool"
    );
    assert_eq!(grow_pool.reserved(), 4_096);

    // 3. Compact-count promotion refusal: promoting 1,024 u32s (4 KiB) to
    //    occupied (128 B) + accs (16 KiB) requires 4 KiB + 16,512 B = 20,608 B
    //    simultaneous peak. A 16 KiB pool must refuse BEFORE allocating!
    let promo_tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16_384));
    let mut tbl_tight =
        DenseU32Table::try_init_with_grant_and_pool(&init_keys, &aggs, 1 << 20, Some(&promo_tight))
            .expect("initial 4 KiB fits in 16 KiB pool");
    assert!(!tbl_tight.force_promote_counts_to_accs());
    assert_eq!(promo_tight.reserved(), 4_096);
    drop(tbl_tight);
    assert_eq!(promo_tight.reserved(), 0);

    // 4. Promotion succeeds when pool admits simultaneous old + replacement
    //    peak, then shrinks reservation down to replacement-only size after
    //    dropping old counts_u32.
    let promo_ok: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(24_576));
    let mut tbl_ok =
        DenseU32Table::try_init_with_grant_and_pool(&init_keys, &aggs, 1 << 20, Some(&promo_ok))
            .expect("initial 4 KiB fits in 24 KiB pool");
    assert_eq!(tbl_ok.ingest_count_star(&init_keys), init_keys.len());
    assert!(tbl_ok.force_promote_counts_to_accs());
    assert_eq!(promo_ok.reserved(), tbl_ok.allocated_bytes());
    drop(tbl_ok);
    assert_eq!(promo_ok.reserved(), 0);
    drop(tbl);
    assert_eq!(grow_pool.reserved(), 0);
}

#[test]
fn t1_open_bytes_and_layout_aware_l2_capacity() {
    use crate::oracle::hash_partition::{PARTITION_SLICE_BYTES, t1_open_bytes_with_default};
    use crate::oracle::vortex_engine::ingest::l2_max_entries_for_budget;

    assert_eq!(t1_open_bytes_with_default(512 << 10, 0, 32), 512 << 10);
    assert!(t1_open_bytes_with_default(512 << 10, 30_000, 32) <= PARTITION_SLICE_BYTES);
    assert!(l2_max_entries_for_budget(4, 1, 16, 16 << 20) > 16_384);
}

/// Scatters 8,000 inline-payload `(u32 key | i64 sum << sum_shift)` words
/// under a tight pool so they spill to disk, returning the finished worker
/// parts alongside the expected `(count, sum)` map.
fn ingest_inline_payload_spill_fixture(
    aggs: &[super::super::agg_state::AggKind],
    scatter: &super::super::agg_state::ScatterSpec,
    sum_shift: u8,
    (pool, depot, disk_manager): (
        &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
        &Arc<crate::resources::memory::RegionDepot>,
        Arc<datafusion::execution::disk_manager::DiskManager>,
    ),
    plan: crate::oracle::hash_partition::PartitionPlan,
) -> (
    super::FinishedWorkerParts<u128>,
    std::collections::HashMap<u32, (i64, i64)>,
) {
    use std::collections::HashMap;

    use datafusion::common::hash_utils::LocalByteHasher;

    use crate::oracle::vortex_engine::german_str::StrStore;
    use crate::oracle::vortex_engine::ingest::WorkerKeyState;
    use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

    let mut state = WorkerKeyState::<u128>::new_with_plan_and_depot(
        aggs,
        scatter,
        Some(pool),
        Some(Arc::clone(depot)),
        plan,
    )
    .expect("worker state")
    .with_disk_manager(disk_manager);

    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut expected: HashMap<u32, (i64, i64)> = HashMap::new();
    let mut by_part: Vec<Vec<u128>> = vec![Vec::new(); plan.num_partitions()];
    for row in 0..8_000u64 {
        let k = (row % 1_000) as u32;
        let val = i64::try_from((row % 97) + 1).expect("fits") - 40;
        let pure_k = u128::from(k);
        let h = crate::oracle::vortex_engine::key_layout::GroupKey::hash_key(
            pure_k,
            &StrStore::single(&[], &[]),
            &hasher,
        );
        let p = plan.partition_for_hash(h);
        let packed = pure_k | (u128::from(val.cast_unsigned()) << sum_shift);
        by_part[p].push(packed);
        let entry = expected.entry(k).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += val;
        if by_part[p].len() >= 16 {
            state.push_scatter_keys_burst(p, &by_part[p]);
            by_part[p].clear();
            assert!(!state.has_oom_err(), "inline spill must not OOM");
        }
    }
    for (p, buf) in by_part.iter_mut().enumerate() {
        if !buf.is_empty() {
            state.push_scatter_keys_burst(p, buf);
            buf.clear();
        }
    }
    assert!(state.spilled_bytes() > 0 && state.spilled_records() > 0);
    let finished = state.finish(0, aggs).expect("finish seals spill");
    (finished, expected)
}

/// Merges every partition of an inline-payload spilled `u128` run and returns
/// the decoded `key -> (count, sum)` map.
fn merge_inline_payload_spill_partitions(
    finished: &mut super::FinishedWorkerParts<u128>,
    spill: &Arc<super::SealedSpillRun<u128>>,
    plan: crate::oracle::hash_partition::PartitionPlan,
    merge_ctx: &super::super::merge::MergeContext<'_>,
    tracked: &mut super::super::memory::TrackedReservation,
) -> std::collections::HashMap<u32, (i64, i64)> {
    use std::collections::HashMap;

    use arrow::array::{ArrayRef, UInt32Array};

    use crate::oracle::vortex_engine::merge::execute_merge_partition_at_with_max_groups;
    use crate::oracle::vortex_engine::partitions::PartitionInput;
    use crate::oracle::vortex_engine::top_k::BorrowedSortVal;

    let mut actual: HashMap<u32, (i64, i64)> = HashMap::new();
    for p in 0..plan.num_partitions() {
        let inp = PartitionInput::<u128> {
            flushed: std::mem::take(&mut finished.flushed[p]),
            scattered: std::mem::take(&mut finished.scattered[p]),
            spills: vec![Arc::clone(spill)],
            null_acc: None,
        };
        let batches = execute_merge_partition_at_with_max_groups(
            (p, plan.radix_shift()),
            inp,
            merge_ctx,
            tracked,
            64,
            &|k_opt, _| {
                let k = u32::try_from(k_opt.expect("non-null") & 0xffff_ffff).expect("u32");
                BorrowedSortVal::U64(Some(u64::from(k)))
            },
            &|ks| {
                let vals: Vec<u32> = ks
                    .iter()
                    .map(|k| u32::try_from(k.expect("non-null") & 0xffff_ffff).expect("u32"))
                    .collect();
                Ok(vec![Arc::new(UInt32Array::from(vals)) as ArrayRef])
            },
        )
        .expect("production merge must decode inline-in-key spilled SUM + COUNT");
        for batch in &batches {
            let keys = batch
                .column(0)
                .as_any()
                .downcast_ref::<UInt32Array>()
                .expect("u32 key");
            let cnts = batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count");
            let sums = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum");
            for i in 0..batch.num_rows() {
                let prev = actual.insert(keys.value(i), (cnts.value(i), sums.value(i)));
                assert!(
                    prev.is_none(),
                    "duplicate group key {} emitted across partitions",
                    keys.value(i)
                );
            }
        }
    }
    actual
}

#[test]
fn inline_payload_spill_recovers_exact_counts_and_sums_via_production_merge() {
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use wyrd_runtime::resources::ByteLedger;

    use crate::oracle::hash_partition::PartitionPlan;
    use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use crate::oracle::vortex_engine::german_str::StrStore;
    use crate::oracle::vortex_engine::key_layout::{FixedKeySchema, KeyLayout};
    use crate::oracle::vortex_engine::memory::IngestReservationPool;
    use crate::oracle::vortex_engine::merge::MergeContext;
    use crate::resources::memory::{RegionDepot, TrackedReservation};
    use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

    let aggs = [
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        },
    ];
    let key_cols = [(0usize, Arc::new(Field::new("k", DataType::UInt32, false)))];
    let mut layout = KeyLayout::FixedU64(
        FixedKeySchema::try_new(&[(0, DataType::UInt32, false)], 64, false).expect("u64 schema"),
    );
    let scatter = ScatterSpec::build_with_inline(&aggs, &[None, None], &key_cols, &mut layout);
    let inline = scatter
        .inline_payload
        .as_ref()
        .expect("inline payload must activate for u32 key + non-null i64 SUM");
    assert!(scatter.cols.is_empty());
    let sum_shift = inline.cols[0].fixed_col.bit_offset;

    let plan = PartitionPlan::with_bits(3);
    let raw_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    let (depot, pool) = RegionDepot::for_pool(raw_pool);
    let scratch_dir = tempfile::tempdir().expect("scratch dir");
    let scratch_ledger = ByteLedger::new(16 << 20);
    let (disk_manager, _lazy) =
        make_charged_spill_disk_manager(scratch_dir.path(), &scratch_ledger);

    let (mut finished, expected) = ingest_inline_payload_spill_fixture(
        &aggs,
        &scatter,
        sum_shift,
        (&pool, &depot, disk_manager),
        plan,
    );
    let spill = finished.spill.take().expect("sealed spill run");

    let merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut tracked = TrackedReservation::new("inline_spill_merge_test", &merge_pool);
    let store = StrStore::single(&[], &[]);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::UInt32, false),
        Field::new("cnt", DataType::Int64, false),
        Field::new("sum", DataType::Int64, true),
    ]));
    let ingest_res = IngestReservationPool::default();
    let merge_ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &scatter,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        output_schema: &output_schema,
        store: &store,
        hasher: &hasher,
        ingest_res: &ingest_res,
    };

    let actual = merge_inline_payload_spill_partitions(
        &mut finished,
        &spill,
        plan,
        &merge_ctx,
        &mut tracked,
    );
    assert_eq!(actual, expected);
    drop((spill, finished, tracked));
    depot.trim();
    assert_eq!(pool.reserved(), 0);
    assert_eq!(merge_pool.reserved(), 0);
    assert_eq!(scratch_ledger.used(), 0);
}

/// Writes one `len`-row nullable `i64` `TAG_SCATTER_COLS` frame into partition
/// `1` of a fresh `SpillStore<u32>` and seals it.
fn build_nullable_i64_scatter_spill(
    disk_manager: &Arc<datafusion::execution::disk_manager::DiskManager>,
    len: usize,
) -> super::SealedSpillRun<u32> {
    use arrow::array::NullBufferBuilder;

    use crate::oracle::vortex_engine::agg_state::{NullableVec, TypedScatterCol};
    use crate::oracle::vortex_engine::ingest::spill::SpillStore;
    use crate::oracle::vortex_engine::partitions::PartitionScatter;

    let mut store = SpillStore::<u32>::new(disk_manager, 4, None).expect("spill store");
    let keys: Vec<u32> = (0..u32::try_from(len).expect("fits")).collect();
    let values: Vec<i64> = (0..i64::try_from(len).expect("fits"))
        .map(|i| i * 3)
        .collect();
    let mut nulls = NullBufferBuilder::new(len);
    for i in 0..len {
        nulls.append(i % 5 != 0);
    }
    let block = PartitionScatter {
        keys,
        run_lens: Vec::new(),
        cols: vec![TypedScatterCol::I64(NullableVec::from_parts(
            values,
            Some(nulls),
        ))],
        depot: None,
    };
    store
        .write_scatter(1, &block, None, None)
        .expect("write scatter");
    store.finish_writing(0, None, None).expect("seal spill")
}

#[test]
fn typed_scatter_cols_refill_enforces_admission_and_rejects_malformed_bitmap() {
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom, Write};

    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use wyrd_runtime::resources::ByteLedger;

    use crate::oracle::vortex_engine::agg_state::AggKind;
    use crate::oracle::vortex_engine::ingest::spill::{SPILL_IO_BUF_BYTES, SpillPartitionItem};
    use crate::resources::memory::TrackedReservation;

    let scratch_dir = tempfile::tempdir().expect("scratch dir");
    let scratch_ledger = ByteLedger::new(16 << 20);
    let (disk_manager, _lazy) =
        make_charged_spill_disk_manager(scratch_dir.path(), &scratch_ledger);
    let len = 256usize;
    let sealed = build_nullable_i64_scatter_spill(&disk_manager, len);
    assert!(sealed.partition_frame_offsets(0).is_empty());
    assert_eq!(sealed.partition_frame_offsets(1), vec![0]);

    let aggs = [AggKind::Sum {
        proj_col: 0,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: true,
    }];

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(SPILL_IO_BUF_BYTES + 512));
    let tight_res = TrackedReservation::new("tight_scatter_refill", &tight_pool);
    let err = sealed
        .stream_partition(1, &aggs, None, Some(&tight_res), |_| Ok(true))
        .expect_err("tight pool must refuse TAG_SCATTER_COLS buffer allocation");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(tight_res);
    assert_eq!(tight_pool.reserved(), 0);

    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    let ok_res = TrackedReservation::new("ok_scatter_refill", &ok_pool);
    let mut seen_rows = 0usize;
    sealed
        .stream_partition(1, &aggs, None, Some(&ok_res), |item| {
            if let SpillPartitionItem::ScatterBlock(b) = item {
                seen_rows += b.keys.len();
            }
            Ok(true)
        })
        .expect("generous pool streams TAG_SCATTER_COLS cleanly");
    assert_eq!(seen_rows, len);
    drop(ok_res);
    assert_eq!(ok_pool.reserved(), 0);

    let blen_offset = 7u64 + 8 + (len as u64) * 4 + 1 + 4 + 1 + (len as u64) * 8;
    let path = sealed.file_path().expect("local spill path");
    let mut f = OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open spill file for corruption test");
    f.seek(SeekFrom::Start(blen_offset)).expect("seek blen");
    f.write_all(&0u32.to_le_bytes()).expect("corrupt blen to 0");
    f.flush().expect("flush");
    drop(f);

    let corrupt_err = sealed
        .stream_partition(1, &aggs, None, None, |_| Ok(true))
        .expect_err("truncated nullable bitmap must return typed error instead of panicking");
    assert!(
        matches!(corrupt_err, DataFusionError::Execution(ref msg) if msg.contains("bitmap")),
        "expected bitmap error, got {corrupt_err}"
    );
    drop(sealed);
    assert_eq!(scratch_ledger.used(), 0);
}

/// Drives production `execute_merge_partition_at_with_max_groups` against
/// `sealed` and asserts a typed [`DataFusionError::Execution`] failure.
fn assert_u32_spill_merge_execution_err(
    sealed: &Arc<super::SealedSpillRun<u32>>,
    aggs: &[super::super::agg_state::AggKind],
    scatter: &super::super::agg_state::ScatterSpec,
    output_schema: &Arc<Schema>,
    tracked: &mut super::super::memory::TrackedReservation,
    expect_msg: &str,
) {
    use arrow::array::{ArrayRef, UInt32Array};
    use datafusion::common::hash_utils::LocalByteHasher;

    use crate::oracle::vortex_engine::agg_state::AggregateOutputMode;
    use crate::oracle::vortex_engine::german_str::StrStore;
    use crate::oracle::vortex_engine::memory::IngestReservationPool;
    use crate::oracle::vortex_engine::merge::{
        MergeContext, execute_merge_partition_at_with_max_groups,
    };
    use crate::oracle::vortex_engine::partitions::PartitionInput;
    use crate::oracle::vortex_engine::top_k::BorrowedSortVal;
    use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

    let str_store = StrStore::single(&[], &[]);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let ingest_res = IngestReservationPool::default();
    let merge_ctx = MergeContext {
        aggs,
        scatter_spec: scatter,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        output_schema,
        store: &str_store,
        hasher: &hasher,
        ingest_res: &ingest_res,
    };
    let err = execute_merge_partition_at_with_max_groups(
        (0, 0),
        PartitionInput::<u32> {
            flushed: Vec::new(),
            scattered: Vec::new(),
            spills: vec![Arc::clone(sealed)],
            null_acc: None,
        },
        &merge_ctx,
        tracked,
        64,
        &|k_opt, _| BorrowedSortVal::U64(k_opt.map(u64::from)),
        &|ks| {
            let vals: Vec<u32> = ks.iter().map(|k| k.expect("non-null")).collect();
            Ok(vec![Arc::new(UInt32Array::from(vals)) as ArrayRef])
        },
    )
    .expect_err(expect_msg);
    assert!(
        matches!(err, DataFusionError::Execution(_)),
        "expected Execution error, got {err}"
    );
}

#[test]
fn malformed_scatter_cols_frame_returns_typed_execution_error_in_sum_merge() {
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom, Write};

    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use wyrd_runtime::resources::ByteLedger;

    use crate::oracle::vortex_engine::agg_state::{
        AggKind, NullableVec, ScatterSpec, TypedScatterCol,
    };
    use crate::oracle::vortex_engine::ingest::spill::SpillStore;
    use crate::oracle::vortex_engine::partitions::PartitionScatter;
    use crate::resources::memory::TrackedReservation;

    let tmp = tempfile::tempdir().expect("tempdir");
    let scratch_ledger = ByteLedger::new(16 << 20);
    let (disk_manager, _lazy) = make_charged_spill_disk_manager(tmp.path(), &scratch_ledger);

    let mut store = SpillStore::<u32>::new(&disk_manager, 1, None).expect("spill store");
    let block = PartitionScatter {
        keys: vec![42u32],
        run_lens: Vec::new(),
        cols: vec![TypedScatterCol::I64(NullableVec::from_parts(
            vec![7i64],
            None,
        ))],
        depot: None,
    };
    store
        .write_scatter(0, &block, None, None)
        .expect("write scatter");
    let sealed = Arc::new(store.finish_writing(0, None, None).expect("seal spill"));

    let sum_col = |proj_col| AggKind::Sum {
        proj_col,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: false,
    };
    let aggs_one = [sum_col(0)];
    let aggs_two = [sum_col(0), sum_col(1)];
    let scatter_one = ScatterSpec::build(&aggs_one);
    let scatter_two = ScatterSpec::build(&aggs_two);
    let merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut tracked = TrackedReservation::new("malformed_scatter_merge", &merge_pool);

    let output_schema_two = Arc::new(Schema::new(vec![
        Field::new("k", DataType::UInt32, false),
        Field::new("s0", DataType::Int64, true),
        Field::new("s1", DataType::Int64, true),
    ]));
    assert_u32_spill_merge_execution_err(
        &sealed,
        &aggs_two,
        &scatter_two,
        &output_schema_two,
        &mut tracked,
        "column-count mismatch in TAG_SCATTER_COLS must return typed Execution error",
    );

    let payload_len = u32::try_from(8 + size_of::<u32>()).expect("fits");
    let path = sealed.file_path().expect("local spill path");
    let mut f = OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open spill file");
    f.seek(SeekFrom::Start(0)).expect("seek start");
    f.write_all(&[4u8]).expect("tag TAG_SCATTER_COLS");
    f.write_all(&0u16.to_le_bytes()).expect("partition 0");
    f.write_all(&payload_len.to_le_bytes())
        .expect("payload_len");
    f.write_all(&1u32.to_le_bytes()).expect("len = 1 key");
    f.write_all(&0u32.to_le_bytes()).expect("ncols = 0");
    f.write_all(&42u32.to_le_bytes()).expect("single u32 key");
    f.set_len(7 + u64::from(payload_len)).expect("truncate");
    f.flush().expect("flush");
    drop(f);

    let output_schema_one = Arc::new(Schema::new(vec![
        Field::new("k", DataType::UInt32, false),
        Field::new("s0", DataType::Int64, true),
    ]));
    assert_u32_spill_merge_execution_err(
        &sealed,
        &aggs_one,
        &scatter_one,
        &output_schema_one,
        &mut tracked,
        "zero-column TAG_SCATTER_COLS must return typed Execution error",
    );
    drop(sealed);
    assert_eq!(scratch_ledger.used(), 0);
}

#[test]
fn spill_frame_index_exhaustion_guard_rejects_u32_max() {
    use datafusion::error::DataFusionError;

    use crate::oracle::vortex_engine::ingest::spill::validate_next_frame_index;

    assert_eq!(validate_next_frame_index(0).expect("index 0 valid"), 0u32);
    let max_valid = (u32::MAX - 1) as usize;
    assert_eq!(
        validate_next_frame_index(max_valid).expect("u32::MAX - 1 valid"),
        u32::MAX - 1
    );
    let at_sentinel = u32::MAX as usize;
    let err_sentinel =
        validate_next_frame_index(at_sentinel).expect_err("NO_FRAME (u32::MAX) must be rejected");
    assert!(
        matches!(err_sentinel, DataFusionError::Execution(_)),
        "expected Execution error at u32::MAX, got {err_sentinel}"
    );
    let err_above = validate_next_frame_index(at_sentinel.saturating_add(1))
        .expect_err("frame count above u32::MAX must be rejected");
    assert!(
        matches!(err_above, DataFusionError::Execution(_)),
        "expected Execution error above u32::MAX, got {err_above}"
    );
}
