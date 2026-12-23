//! Computed key and measure parity tests.

use super::support::assert_ordered_typed_eq;
use super::support::assert_sql_parity;
use super::support::batches_to_sorted_lines;
use super::support::collect_native_and_baseline;
use super::support::find_vortex_agg;
use super::support::metric;
use super::support::setup_vortex_table;
use crate::fused::fuse_vortex_plans;
use arrow::array::BooleanArray;
use arrow::array::Int32Array;
use arrow::array::Int64Array;
use arrow::array::RecordBatch;
use arrow::array::StringArray;
use arrow::datatypes::DataType;
use arrow::datatypes::Field;
use arrow::datatypes::Schema;
use arrow::datatypes::SchemaRef;
use datafusion::execution::memory_pool::GreedyMemoryPool;
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::collect;
use datafusion::physical_plan::displayable;
use datafusion::prelude::SessionContext;
use std::sync::Arc;
use vortex::array::IntoArray as _;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::VarBinViewArray;
use vortex::array::validity::Validity;

/// Builds `octet_length(url)` and `url <> ''` [`crate::vortex_scan::dict_eval::ComputedColSpec`]
/// entries over `input_schema` to test shared byte-length cache reuse.
fn preagg_build_length_and_nonempty_specs(
    input_schema: &SchemaRef,
) -> Vec<crate::vortex_scan::dict_eval::ComputedColSpec> {
    use crate::vortex_scan::dict_eval::ComputedColSpec;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;

    let df_ctx = SessionContext::new();
    let octet_fn = df_ctx.state().scalar_functions()["octet_length"].clone();
    let octet_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "octet_length",
        octet_fn,
        vec![Arc::new(Column::new("url", 0))],
        Arc::new(Field::new("l", DataType::Int32, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let non_empty_expr: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("url", 0)),
        Operator::NotEq,
        Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))),
    ));
    vec![
        ComputedColSpec::new(
            octet_expr,
            vec![0],
            Arc::clone(input_schema),
            Arc::new(Field::new("l", DataType::Int32, true)),
        ),
        ComputedColSpec::new(
            non_empty_expr,
            vec![0],
            Arc::clone(input_schema),
            Arc::new(Field::new("ne", DataType::Boolean, true)),
        ),
    ]
}

/// Verifies unit-level cache sharing between `octet_length(url)` and `url <> ''`
/// over an `OnPair` dictionary with zero leaked memory reservations.
///
/// # Panics
///
/// Panics if OnPair compression, materialization, cache-count assertions, or
/// pool drainage fail.
fn preagg_assert_shared_length_and_emptiness_cache_reuse() {
    use crate::vortex_scan::dict_eval::{
        DictEvalCache, DictEvalCtx, SharedDictEvalRegistry, materialize_computed_cols,
    };
    use crate::vortex_scan::vector::{DecodedSegment, DictCodes, VortexColumn};
    use arrow::array::Array as _;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let dict_vals = VarBinViewArray::from_iter_nullable_str([
        Some(""),
        Some("https://alpha.example.com/long/path/001"),
        None,
        Some("https://beta.example.com/long/path/002"),
    ])
    .into_array();
    let onpair_vals =
        vortex_onpair::onpair_compress(&dict_vals, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair compress");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let shared_eval = SharedDictEvalRegistry::new(&pool);
    let mut cache = DictEvalCache::default();
    let input_schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let specs = preagg_build_length_and_nonempty_specs(&input_schema);

    let codes = PrimitiveArray::new(
        Buffer::from(vec![0u32, 1, 2, 3, 0, 1]),
        Validity::NonNullable,
    );
    let mut seg = DecodedSegment {
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(codes),
            codes_validity: Mask::new_true(6),
            values: onpair_vals,
            compacted: None,
            offset: 0,
            len: 6,
        }],
        len: 6,
    };
    let mut eval_ctx = DictEvalCtx {
        cache: &mut cache,
        shared_eval: &shared_eval,
        session: &session,
        ctx: &mut vx_ctx,
    };
    materialize_computed_cols(&mut seg, &specs, &mut eval_ctx).expect("materialize");

    assert_eq!(
        shared_eval.byte_length_cache_count(),
        1,
        "octet_length and <> '' must share one native byte-length cache entry"
    );
    let VortexColumn::ArrowFallback { array, .. } = &seg.columns[2] else {
        panic!("expected Boolean ArrowFallback for IsNonEmpty");
    };
    let bools = array
        .as_any()
        .downcast_ref::<BooleanArray>()
        .expect("BooleanArray");
    assert_eq!(
        (0..6)
            .map(|i| (!bools.is_null(i)).then(|| bools.value(i)))
            .collect::<Vec<_>>(),
        vec![
            Some(false),
            Some(true),
            None,
            Some(true),
            Some(false),
            Some(true),
        ]
    );
    drop(seg);
    drop(cache);
    drop(shared_eval);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies end-to-end Q27-shaped SQL parity (`DenseU32` + `AVG(octet_length(url))`
/// + `WHERE url <> ''` + `HAVING`).
///
/// # Panics
///
/// Panics if batch setup or SQL parity fails.
async fn preagg_assert_q27_sql_parity() {
    let q27_schema = Arc::new(Schema::new(vec![
        Field::new("counter_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&q27_schema),
        vec![
            Arc::new(Int32Array::from(vec![
                10, 10, 10, 10, 20, 20, 20, 30, 30, 10, 20, 30,
            ])),
            Arc::new(StringArray::from(vec![
                Some("https://a.example.com/1"),
                Some(""),
                Some("https://a.example.com/22"),
                None,
                Some("https://b.example.com/longer/path"),
                Some("https://b.example.com/short"),
                Some(""),
                Some("https://c.example.com/x"),
                Some(""),
                Some("https://a.example.com/333"),
                Some("https://b.example.com/mid/path"),
                None,
            ])),
        ],
    )
    .expect("q27 batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;
    assert_sql_parity(
        &ctx,
        "SELECT counter_id, AVG(octet_length(url)) AS l, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY counter_id \
         HAVING COUNT(*) >= 2 \
         ORDER BY l DESC \
         LIMIT 10",
        "layout=FixedU32, top_k=10",
    )
    .await;
}

#[tokio::test]
async fn shared_length_and_emptiness_eval_q27_parity_and_cache_reuse() {
    preagg_assert_shared_length_and_emptiness_cache_reuse();
    preagg_assert_q27_sql_parity().await;
}

/// Recursively locates the first [`VortexAggregateExec`] node in `plan`.
fn preagg_find_vortex_agg(plan: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    if plan.name() == "VortexAggregateExec" {
        return Some(Arc::clone(plan));
    }
    for child in plan.children() {
        if let Some(found) = preagg_find_vortex_agg(child) {
            return Some(found);
        }
    }
    None
}

/// Builds three 256-row batches pairing dense and wide `user_id` keys with
/// dictionary-friendly ASCII, multi-byte UTF-8, empty, and `NULL` URLs.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn preagg_build_numeric_dict_length_batches() -> Vec<RecordBatch> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));
    let url_pool: [Option<&str>; 8] = [
        Some("https://example.org/ascii/path"),
        Some("https://example.org/café/über"),
        Some("https://example.org/日本語/パス"),
        Some("https://example.org/rocket/🚀/launch"),
        Some(""),
        None,
        Some("https://short.io/a"),
        Some("https://example.org/longer/ascii/segment/index.html"),
    ];

    let mut batches = Vec::with_capacity(3);
    for file_idx in 0..3_i32 {
        let mut user_ids = Vec::with_capacity(256);
        let mut urls = Vec::with_capacity(256);
        for row in 0..256_i32 {
            // Mix dense user_ids (1..=8) and wide user_ids to exercise numeric-key paths.
            let uid = match row % 6 {
                0 => 100 + file_idx,
                1 => 200,
                2 => 300,
                3 => 400 + (row % 3),
                4 => 500,
                _ => 1_000_000 + (row % 4),
            };
            let url_idx = usize::try_from(row + file_idx * 3).expect("non-negative index");
            user_ids.push(uid);
            urls.push(url_pool[url_idx % url_pool.len()]);
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(user_ids)),
                Arc::new(StringArray::from(urls)),
            ],
        )
        .expect("q27-shaped batch");
        batches.push(batch);
    }
    batches
}

/// Runs `sql` against both DataFusion baseline and fused `VortexAggregateExec`,
/// asserting `layout=FixedU32`, exact SQL parity, zero full-string fallback
/// rows, and `pool.reserved() == 0`.
///
/// # Panics
///
/// Panics if planning, execution, parity, metrics, or pool-drainage checks fail.
async fn preagg_assert_numeric_dict_length_query(ctx: &SessionContext, sql: &str) {
    use datafusion::physical_plan::metrics::MetricValue;

    let base_plan = ctx
        .sql(sql)
        .await
        .expect("parse base sql")
        .create_physical_plan()
        .await
        .expect("create base plan");
    let fused_plan = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .expect("parse fused sql")
            .create_physical_plan()
            .await
            .expect("create fused plan"),
    );
    let explain = displayable(fused_plan.as_ref()).indent(true).to_string();
    let vortex_agg = preagg_find_vortex_agg(&fused_plan)
        .unwrap_or_else(|| panic!("expected VortexAggregateExec for `{sql}`:\n{explain}"));
    assert!(
        explain.contains("layout=FixedU32"),
        "expected FixedU32 layout for `{sql}`:\n{explain}"
    );

    let baseline = collect(base_plan, ctx.task_ctx())
        .await
        .expect("baseline exec");
    let fused = collect(Arc::clone(&fused_plan), ctx.task_ctx())
        .await
        .expect("fused exec");
    assert_eq!(
        batches_to_sorted_lines(&baseline),
        batches_to_sorted_lines(&fused),
        "SQL parity mismatch for `{sql}`\nplan:\n{explain}"
    );

    let metrics = vortex_agg
        .metrics()
        .expect("VortexAggregateExec must emit metrics");
    let fallback_rows: usize = metrics
        .iter()
        .filter_map(|m| match m.value() {
            MetricValue::Count { name, count }
                if name == crate::diagnostics::FULL_STRING_FALLBACK_ROWS_METRIC =>
            {
                Some(count.value())
            }
            _ => None,
        })
        .sum();
    assert_eq!(
        fallback_rows, 0,
        "full_string_fallback_rows must be 0 for `{sql}`"
    );
    drop(vortex_agg);
    drop(fused_plan);
    drop(fused);
    drop(baseline);
    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "memory pool must drain to 0 after `{sql}`"
    );
}

/// Verifies numeric-key `VortexAggregateExec` folds `AVG(LENGTH(url))` and
/// `SUM(OCTET_LENGTH(url))` with `WHERE url <> ''` directly over multi-file
/// dictionary-encoded UTF-8 columns containing ASCII, multi-byte UTF-8, empty
/// strings, and `NULL`s, asserting `VortexAggregateExec` selection, exact
/// DataFusion SQL parity, `full_string_fallback_rows == 0`, and
/// `pool.reserved() == 0`.
#[tokio::test]
async fn numeric_group_by_dict_length_agg_skips_string_materialization() {
    let batches = preagg_build_numeric_dict_length_batches();
    let ctx = setup_vortex_table(&batches, 2, Some(64 * 1024 * 1024)).await;
    let queries = [
        "SELECT user_id, AVG(LENGTH(url)) AS avg_len, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY user_id \
         HAVING COUNT(*) >= 2 \
         ORDER BY avg_len DESC, user_id ASC \
         LIMIT 10",
        "SELECT user_id, SUM(OCTET_LENGTH(url)) AS sum_bytes, AVG(CHARACTER_LENGTH(url)) AS avg_chars, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY user_id \
         HAVING COUNT(*) >= 2 \
         ORDER BY sum_bytes DESC, user_id ASC \
         LIMIT 10",
        "SELECT user_id, AVG(LENGTH(CAST(url AS VARCHAR))) AS avg_len, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY user_id \
         ORDER BY avg_len DESC, user_id ASC \
         LIMIT 10",
    ];
    for sql in queries {
        preagg_assert_numeric_dict_length_query(&ctx, sql).await;
    }
}

/// Minimal custom scalar UDF stub used to verify that `detect_native_kernel`
/// declines same-named user UDFs rather than matching by string name.
#[derive(Debug, PartialEq, Eq, Hash)]
struct PreaggFakeLengthUdf {
    /// Registered SQL function name.
    name: String,
    /// Function signature accepting one arbitrary argument.
    sig: datafusion::logical_expr::Signature,
}

impl datafusion::logical_expr::ScalarUDFImpl for PreaggFakeLengthUdf {
    /// Returns the custom SQL name.
    fn name(&self) -> &str {
        &self.name
    }

    /// Returns the single-argument signature.
    fn signature(&self) -> &datafusion::logical_expr::Signature {
        &self.sig
    }

    /// Returns `Int32` for any input type.
    fn return_type(&self, _: &[DataType]) -> datafusion::error::Result<DataType> {
        Ok(DataType::Int32)
    }

    /// Returns a constant `0_i32` scalar.
    fn invoke_with_args(
        &self,
        _: datafusion::logical_expr::ScalarFunctionArgs,
    ) -> datafusion::error::Result<datafusion::logical_expr::ColumnarValue> {
        Ok(datafusion::logical_expr::ColumnarValue::Scalar(
            datafusion::common::ScalarValue::Int32(Some(0)),
        ))
    }
}

/// Constructs a single-argument [`datafusion::physical_expr::ScalarFunctionExpr`]
/// returning a nullable `ret_type` field.
fn preagg_scalar_call(
    name: &str,
    udf: Arc<datafusion::logical_expr::ScalarUDF>,
    arg: Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    ret_type: DataType,
) -> Arc<dyn datafusion::physical_expr::PhysicalExpr> {
    Arc::new(datafusion::physical_expr::ScalarFunctionExpr::new(
        name,
        udf,
        vec![arg],
        Arc::new(Field::new("out", ret_type, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ))
}

/// Wraps `expr` in an unchecked [`datafusion::physical_expr::expressions::CastExpr`]
/// targeting `target`.
fn preagg_cast_expr(
    expr: Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    target: DataType,
) -> Arc<dyn datafusion::physical_expr::PhysicalExpr> {
    Arc::new(datafusion::physical_expr::expressions::CastExpr::new(
        expr, target, None,
    ))
}

/// Verifies `detect_native_kernel` validates concrete built-in DataFusion
/// `CharacterLengthFunc` / `OctetLengthFunc` identity (rejecting same-named
/// custom UDFs) and peels only guaranteed-lossless casts.
#[test]
fn detect_native_kernel_checks_builtin_udf_identity_and_lossless_casts() {
    use crate::vortex_scan::dict_eval::{NativeKernel, detect_native_kernel, single_col_schema};
    use datafusion::logical_expr::{ScalarUDF, Signature, Volatility};
    use datafusion::physical_expr::PhysicalExpr;
    use datafusion::physical_expr::expressions::Column;

    let utf8_schema = single_col_schema(&Field::new("url", DataType::Utf8, true));
    let large_schema = single_col_schema(&Field::new("url", DataType::LargeUtf8, true));
    let col0: Arc<dyn PhysicalExpr> = Arc::new(Column::new("url", 0));

    // 1. Custom UDFs named `character_length` or `octet_length` MUST be declined.
    for fake_name in ["character_length", "octet_length"] {
        let fake_udf = Arc::new(ScalarUDF::from(PreaggFakeLengthUdf {
            name: fake_name.to_owned(),
            sig: Signature::any(1, Volatility::Immutable),
        }));
        let expr = preagg_scalar_call(fake_name, fake_udf, Arc::clone(&col0), DataType::Int32);
        assert_eq!(
            detect_native_kernel(&expr, &utf8_schema),
            None,
            "custom UDF `{fake_name}` must not match native length kernel"
        );
    }

    // 2. Built-in CharacterLengthFunc with lossless Utf8 -> LargeUtf8 and Int32 -> Float64 is accepted.
    let char_udf = datafusion::functions::unicode::character_length();
    let lossless_str = preagg_cast_expr(Arc::clone(&col0), DataType::LargeUtf8);
    let char_call = preagg_scalar_call(
        "character_length",
        Arc::clone(&char_udf),
        lossless_str,
        DataType::Int64,
    );
    let widened = preagg_cast_expr(char_call, DataType::Float64);
    assert_eq!(
        detect_native_kernel(&widened, &utf8_schema),
        Some(NativeKernel::CharLength)
    );

    // 3. Narrowing LargeUtf8 -> Utf8 MUST be declined.
    let narrowing_str = preagg_cast_expr(Arc::clone(&col0), DataType::Utf8);
    let narrow_call =
        preagg_scalar_call("character_length", char_udf, narrowing_str, DataType::Int32);
    assert_eq!(detect_native_kernel(&narrow_call, &large_schema), None);

    // 4. Built-in OctetLengthFunc with lossless widening is accepted; narrowing Int64 -> Int32 declined.
    let octet_udf = datafusion::functions::string::octet_length();
    let octet_call = preagg_scalar_call(
        "octet_length",
        octet_udf,
        Arc::clone(&col0),
        DataType::Int64,
    );
    let narrowed_num = preagg_cast_expr(octet_call, DataType::Int32);
    assert_eq!(detect_native_kernel(&narrowed_num, &large_schema), None);

    // 5. Outer cast peeling on `Int32` `bit_length(Utf8)` MUST be declined so
    //    `i32` wrapping semantics (`len * 8`) are never bypassed.
    let bit_udf = datafusion::functions::string::bit_length();
    let bit_call_i32 = preagg_scalar_call(
        "bit_length",
        Arc::clone(&bit_udf),
        Arc::clone(&col0),
        DataType::Int32,
    );
    let widened_bit_i32 = preagg_cast_expr(bit_call_i32, DataType::Int64);
    assert_eq!(detect_native_kernel(&widened_bit_i32, &utf8_schema), None);

    let bit_call_i64 = preagg_scalar_call("bit_length", bit_udf, col0, DataType::Int64);
    let widened_bit_i64 = preagg_cast_expr(bit_call_i64, DataType::Float64);
    assert_eq!(
        detect_native_kernel(&widened_bit_i64, &large_schema),
        Some(NativeKernel::BitLength)
    );
}

/// `AVG(LENGTH(url))`/`COUNT(*)` plus nullable numeric `SUM`/`COUNT`, grouped
/// by run keys spanning tile and batch boundaries and by alternating keys, must
/// match DataFusion exactly with empty, NULL, and multibyte URLs, fold through
/// the typed average path, and never fall back to full strings.
#[tokio::test]
async fn dict_length_avg_and_count_match_across_run_and_alternating_keys() {
    use crate::aggregate_exec::tile_ingest::{
        reset_typed_avg_tile_rows_for_test, typed_avg_tile_rows_for_test,
    };

    let schema = Arc::new(Schema::new(vec![
        Field::new("run_key", DataType::Int32, false),
        Field::new("alt_key", DataType::Int32, false),
        Field::new("v", DataType::Int64, true),
        Field::new("url", DataType::Utf8, true),
    ]));
    let urls = [
        Some("https://example.org/ascii"),
        Some("https://example.org/日本語"),
        Some(""),
        None,
        Some("https://example.org/🚀"),
    ];
    let batches: Vec<RecordBatch> = (0..3_i32)
        .map(|b| {
            let rows = (b * 1500)..(b * 1500 + 1500);
            let url_at = |r: i32| urls[usize::try_from(r % 5).expect("index")];
            let keys = |f: fn(i32) -> i32| Int32Array::from_iter_values(rows.clone().map(f));
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(keys(|r| r / 1300 * 1_000_003)),
                    Arc::new(keys(|r| r % 2 * 1_000_003)),
                    Arc::new(Int64Array::from_iter(
                        rows.clone()
                            .map(|r| (r % 7 != 0).then_some(i64::from(r) - 2000)),
                    )),
                    Arc::new(StringArray::from_iter(rows.clone().map(url_at))),
                ],
            )
            .expect("batch")
        })
        .collect();
    let ctx = setup_vortex_table(&batches, 2, Some(64 * 1024 * 1024)).await;
    for key in ["run_key", "alt_key"] {
        reset_typed_avg_tile_rows_for_test();
        let sql = format!(
            "SELECT {key}, AVG(LENGTH(url)) AS avg_len, COUNT(*) AS c, SUM(v) AS s, COUNT(v) AS cv \
             FROM t GROUP BY {key} ORDER BY {key}"
        );
        let (plan, native, baseline) = collect_native_and_baseline(&ctx, &sql).await;
        assert_ordered_typed_eq(&native, &baseline, &sql);
        let agg = find_vortex_agg(&plan).expect("native aggregate");
        assert_eq!(
            metric(agg, crate::diagnostics::FULL_STRING_FALLBACK_ROWS_METRIC),
            0,
            "{sql}"
        );
        assert!(
            typed_avg_tile_rows_for_test() >= 4_500,
            "typed average folding must cover every row for {key}"
        );
        drop((plan, native, baseline));
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0, "{sql}");
    }
}
