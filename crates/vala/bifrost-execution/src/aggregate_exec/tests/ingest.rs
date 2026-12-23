//! Grouped ingest work and SQL parity tests.

use super::support::{
    assert_native_parity, assert_native_refusal, find_vortex_agg, plan_sql, setup_vortex_table,
};
use crate::aggregate_exec::AdmittedAggregate;
use crate::fused::fuse_vortex_plans;
use arrow::array::Float64Array;
use arrow::array::Int32Array;
use arrow::array::Int64Array;
use arrow::array::RecordBatch;
use arrow::array::StringArray;
use arrow::datatypes::DataType;
use arrow::datatypes::Field;
use arrow::datatypes::Schema;
use datafusion::error::DataFusionError;
use datafusion::physical_plan::collect;
use datafusion::physical_plan::displayable;
use datafusion::prelude::SessionContext;
use std::sync::Arc;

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
async fn assert_fused_parity(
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

/// Builds one composite flat-dictionary batch whose
/// non-empty and empty-string groups each outgrow one worker table when two
/// batches are read together.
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

/// Composite `(fixed, string)` counts stay exact over runs, repeated codes with
/// changing fixed keys, `NULL`s, and empty strings when both the non-empty and
/// the empty-string groups outgrow a worker table, and a tight pool refuses.
#[tokio::test]
async fn region_depot_batch_put_vecs_and_composite_flat_dict_run_compaction_parity() {
    let batches = [
        build_composite_flat_dict_batch(0),
        build_composite_flat_dict_batch(1),
    ];
    let ctx = setup_vortex_table(&batches, 1, Some(64 * 1024 * 1024)).await;
    for (key, text) in [
        ("user_id", "phrase"),
        ("user_id", "phrase_non_null"),
        ("counter_id", "phrase"),
    ] {
        let sql = format!(
            "SELECT {key}, {text}, COUNT(*) AS c, SUM(counter_id) AS s FROM t GROUP BY {key}, {text} \
             ORDER BY c DESC, {key}, {text} NULLS FIRST"
        );
        assert_native_parity(&ctx, &sql).await;
    }
    let ctx = setup_vortex_table(&batches, 1, Some(64 * 1024)).await;
    assert_native_refusal(
        &ctx,
        "SELECT user_id, phrase, COUNT(*) AS c, SUM(counter_id) AS s FROM t GROUP BY user_id, phrase",
    )
    .await;
}

/// Builds one batch of narrow and wide fixed keys beside a nullable string.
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

/// A count-only fixed-plus-string key carries no payload beyond its count and
/// representative, and narrow and wide keys merge exact counts, sums, and
/// averages across `NULL`s, empty strings, and worker-table overflow.
#[tokio::test]
async fn fixed_plus_str_compact_scatter_zero_payload_count_only_and_exact_merge() {
    let batches = [
        build_compact_fps_sql_batch(0),
        build_compact_fps_sql_batch(1),
    ];
    let ctx = setup_vortex_table(&batches, 1, Some(64 * 1024 * 1024)).await;
    let count_only = "SELECT counter_id, search_phrase, COUNT(*) AS c \
                      FROM t GROUP BY counter_id, search_phrase";
    let agg = |sql: &'static str| {
        let ctx = &ctx;
        async move { fuse_vortex_plans(plan_sql(ctx, sql).await) }
    };
    let plan = agg(count_only).await;
    let AdmittedAggregate::Records(records) = find_vortex_agg(&plan).expect("native").admitted()
    else {
        panic!("a fixed-plus-string key uses the record engine");
    };
    assert_eq!(records.fixed_words, 1);
    assert_eq!(
        records.record.slots.len(),
        2,
        "one count and one string representative"
    );
    assert_eq!(
        records.record.words(),
        5,
        "packed key, two fingerprint words, two slots"
    );

    let measures = "COUNT(*) AS c, SUM(val_i64) AS s, AVG(val_f64) AS a";
    for (keys, select) in [
        ("counter_id, search_phrase", "COUNT(*) AS c"),
        ("user_id, search_phrase", measures),
        ("user_id, counter_id, search_phrase", measures),
    ] {
        let sql = format!(
            "SELECT {keys}, {select} FROM t GROUP BY {keys} ORDER BY c DESC, {keys} NULLS FIRST"
        );
        assert_native_parity(&ctx, &sql).await;
    }
    let ctx = setup_vortex_table(&batches, 1, Some(64 * 1024)).await;
    assert_native_refusal(&ctx, count_only).await;
}
