//! Key-layout, column-statistics, and value-width parity tests.

use super::support::TestVortexProvider;
use super::support::assert_partial_parity;
use super::support::assert_sql_parity;
use super::support::find_vortex_agg;
use super::support::fuse_partial_only;
use super::support::has_native_partial;
use super::support::plan_sql;
use super::support::setup_vortex_table;
use crate::aggregate_exec::state::AggKind;
use crate::fused::fuse_vortex_plans;
use arrow::array::ArrayRef;
use arrow::array::Float64Array;
use arrow::array::Int32Array;
use arrow::array::Int64Array;
use arrow::array::RecordBatch;
use arrow::array::StringArray;
use arrow::datatypes::DataType;
use arrow::datatypes::Field;
use arrow::datatypes::Schema;
use arrow::datatypes::SchemaRef;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileGroup;
use datafusion::datasource::physical_plan::FileScanConfigBuilder;
use datafusion::execution::memory_pool::FairSpillPool;
use datafusion::execution::object_store::ObjectStoreUrl;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::collect;
use datafusion::physical_plan::displayable;
use datafusion::prelude::SessionConfig;
use datafusion::prelude::SessionContext;
use object_store::ObjectStore;
use object_store::ObjectStoreExt as _;
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use std::sync::Arc;
use vortex::arrow::ArrowSessionExt as _;
use vortex::file::WriteOptionsSessionExt as _;
use vortex_datafusion::VortexSource;

/// Builds a 22,000-row batch with 19,000 distinct `(watch_id, client_ip)` keys
/// (`> INGEST_L2_MAX_ENTRIES`) and non-null columns spanning every inlineable
/// integer and floating-point width.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_inline_all_types_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("watch_id", DataType::Int64, false),
        Field::new("client_ip", DataType::Int32, false),
        Field::new("v_i8", DataType::Int8, false),
        Field::new("v_i16_a", DataType::Int16, false),
        Field::new("v_i16_b", DataType::Int16, false),
        Field::new("v_i32", DataType::Int32, false),
        Field::new("v_i64", DataType::Int64, false),
        Field::new("v_u16", DataType::UInt16, false),
        Field::new("v_u32", DataType::UInt32, false),
        Field::new("v_f32", DataType::Float32, false),
        Field::new("v_f64", DataType::Float64, false),
    ]));
    let n = 22_000usize;
    let mut watch_id = Vec::with_capacity(n);
    let mut client_ip = Vec::with_capacity(n);
    let mut v_i8 = Vec::with_capacity(n);
    let mut v_i16_a = Vec::with_capacity(n);
    let mut v_i16_b = Vec::with_capacity(n);
    let mut v_i32 = Vec::with_capacity(n);
    let mut v_i64 = Vec::with_capacity(n);
    let mut v_u16 = Vec::with_capacity(n);
    let mut v_u32 = Vec::with_capacity(n);
    let mut v_f32 = Vec::with_capacity(n);
    let mut v_f64 = Vec::with_capacity(n);
    for i in 0..n {
        // 19,000 distinct keys (> INGEST_L2_MAX_ENTRIES = 16,384) with repeats.
        let g = i % 19_000;
        let gi = i64::try_from(g).expect("fits");
        watch_id.push(gi * 1000 - 500_000);
        client_ip.push(i32::try_from((g % 701).cast_signed() - 350).expect("fits"));
        v_i8.push(i8::try_from((i % 200).cast_signed() - 100).expect("fits"));
        v_i16_a.push(i16::try_from((i % 5000).cast_signed() - 2500).expect("fits"));
        v_i16_b.push(i16::try_from((i % 4096).cast_signed() - 2048).expect("fits"));
        v_i32.push(i32::try_from((i % 100_000).cast_signed() - 50_000).expect("fits"));
        v_i64.push(i64::try_from(i).expect("fits") * 17 - 100_000);
        v_u16.push(u16::try_from(i % 60_000).expect("fits"));
        v_u32.push(u32::try_from(i * 1000 + 7).expect("fits"));
        v_f32.push(f32::from(i16::try_from((i % 251).cast_signed() - 125).expect("fits")) * 0.5);
        v_f64.push(f64::from(i16::try_from((i % 503).cast_signed() - 251).expect("fits")) * 0.25);
    }
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(watch_id)),
            Arc::new(Int32Array::from(client_ip)),
            Arc::new(arrow::array::Int8Array::from(v_i8)),
            Arc::new(arrow::array::Int16Array::from(v_i16_a)),
            Arc::new(arrow::array::Int16Array::from(v_i16_b)),
            Arc::new(Int32Array::from(v_i32)),
            Arc::new(Int64Array::from(v_i64)),
            Arc::new(arrow::array::UInt16Array::from(v_u16)),
            Arc::new(arrow::array::UInt32Array::from(v_u32)),
            Arc::new(arrow::array::Float32Array::from(v_f32)),
            Arc::new(arrow::array::Float64Array::from(v_f64)),
        ],
    )
    .expect("batch")
}

/// Sums, averages, and extrema over `i8`, `i16`, `i32`, `i64`, `u16`, `u32`,
/// `f32`, and `f64` inputs (including negative values) match DataFusion in both
/// `Final` and `Partial` modes on high-cardinality keys.
#[tokio::test]
async fn inline_in_key_packing_all_types_final_and_partial_parity() {
    let batch = layouts_build_inline_all_types_batch();
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    // Q32-shaped: (i64, i32) + SUM(i16), AVG(i16), COUNT(*).
    let q32_sql = "SELECT watch_id, client_ip, SUM(v_i16_a) AS s, AVG(v_i16_b) AS a, COUNT(*) AS c \
                   FROM t GROUP BY watch_id, client_ip ORDER BY c DESC, watch_id ASC, client_ip ASC LIMIT 40";
    assert_sql_parity(&ctx, q32_sql, "layout=FixedU128, top_k=40").await;
    assert_partial_parity(&ctx, q32_sql).await;

    // Negative i8, u16, i32, u32, i64, f32, and f64 inputs over one i64 key.
    let mixed_sqls = [
        "SELECT watch_id, SUM(v_i8) AS s8, MIN(v_i8) AS mn8, MAX(v_i8) AS mx8, AVG(v_u16) AS au16, SUM(v_i32) AS s32, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY c DESC, watch_id ASC LIMIT 30",
        "SELECT watch_id, SUM(v_i64) AS s64, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY s64 DESC, watch_id ASC LIMIT 30",
        "SELECT watch_id, SUM(v_u32) AS su32, AVG(v_f32) AS af32, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY c DESC, watch_id ASC LIMIT 30",
        "SELECT watch_id, SUM(v_f64) AS sf64, AVG(v_f64) AS af64, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY c DESC, watch_id ASC LIMIT 30",
    ];
    for sql in mixed_sqls {
        assert_sql_parity(&ctx, sql, "layout=FixedU64, top_k=30").await;
        assert_partial_parity(&ctx, sql).await;
    }
}

/// Builds a 20,000-row batch with non-null `Int16` columns and a nullable
/// `Int32` column for shared `AVG` count-word parity tests.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_shared_avg_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("nn_a", DataType::Int16, false),
        Field::new("nn_b", DataType::Int16, false),
        Field::new("opt_c", DataType::Int32, true),
    ]));
    let n = 20_000usize;
    let mut k = Vec::with_capacity(n);
    let mut nn_a = Vec::with_capacity(n);
    let mut nn_b = Vec::with_capacity(n);
    let mut opt_c = Vec::with_capacity(n);
    for i in 0..n {
        k.push(i64::try_from(i % 17_500).expect("fits"));
        nn_a.push(i16::try_from((i % 200).cast_signed() - 100).expect("fits"));
        nn_b.push(i16::try_from((i % 300).cast_signed() - 150).expect("fits"));
        opt_c.push(
            (i % 3 != 0).then(|| i32::try_from((i % 500).cast_signed() - 250).expect("fits")),
        );
    }
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(k)),
            Arc::new(arrow::array::Int16Array::from(nn_a)),
            Arc::new(arrow::array::Int16Array::from(nn_b)),
            Arc::new(Int32Array::from(opt_c)),
        ],
    )
    .expect("batch")
}

/// Verifies shared non-null `COUNT(*)` / `AVG` count words through end-to-end `Final` + `Partial` parity, including
/// proving that nullable `AVG` never shares the `COUNT(*)` word.
#[tokio::test]
async fn shared_non_null_avg_count_word_final_and_partial_parity() {
    let batch = layouts_build_shared_avg_batch();
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    let sqls = [
        (
            "SELECT k, SUM(nn_a) AS s, AVG(nn_b) AS a, COUNT(*) AS c FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30",
            "layout=FixedU64",
        ),
        (
            "SELECT k, AVG(nn_a) AS a1, AVG(nn_b) AS a2 FROM t GROUP BY k ORDER BY a1 DESC, k ASC LIMIT 30",
            "layout=FixedU64",
        ),
        (
            "SELECT k, COUNT(*) AS c, AVG(opt_c) AS a_opt FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30",
            "layout=FixedU64",
        ),
    ];
    for (sql, layout_str) in sqls {
        assert_sql_parity(&ctx, sql, layout_str).await;
        assert_partial_parity(&ctx, sql).await;
    }
}

/// Builds a 19,000-group batch (`> INGEST_L2_MAX_ENTRIES`) containing `-0.0`,
/// `+0.0`, negative `NaN`, and `-1.5` in both `Float64` and `Float32`.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_float_sign_bits_batch() -> RecordBatch {
    let neg_nan_f64 = f64::from_bits(0xFFF8_0000_0000_0001);
    let neg_nan_f32 = f32::from_bits(0xFFC0_0001);
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("vf64", DataType::Float64, false),
        Field::new("vf32", DataType::Float32, false),
    ]));
    // 19,000 distinct keys (> INGEST_L2_MAX_ENTRIES = 16,384) so tail groups
    // strictly execute through inline-in-key scatter and merge.
    let n = 19_000usize;
    let mut k = Vec::with_capacity(n);
    let mut vf64 = Vec::with_capacity(n);
    let mut vf32 = Vec::with_capacity(n);
    for i in 0..n {
        let gi = i64::try_from(i).expect("fits");
        k.push(gi);
        match i % 4 {
            0 => {
                vf64.push(-0.0f64);
                vf32.push(-0.0f32);
            }
            1 => {
                vf64.push(0.0f64);
                vf32.push(0.0f32);
            }
            2 => {
                vf64.push(neg_nan_f64);
                vf32.push(neg_nan_f32);
            }
            _ => {
                vf64.push(-1.5f64);
                vf32.push(-1.5f32);
            }
        }
    }
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(k)),
            Arc::new(arrow::array::Float64Array::from(vf64)),
            Arc::new(arrow::array::Float32Array::from(vf32)),
        ],
    )
    .expect("batch")
}

/// Runs `sql` in both fused `Final` mode (asserting `layout=FixedU64`) and
/// fused follower `Partial` mode, returning both collected batch sets.
///
/// # Panics
///
/// Panics if planning, fusion, layout assertions, or execution fail.
async fn layouts_collect_final_and_partial(
    ctx: &SessionContext,
    sql: &str,
) -> (Vec<RecordBatch>, Vec<RecordBatch>) {
    let fused = fuse_vortex_plans(plan_sql(ctx, sql).await);
    let shape = displayable(fused.as_ref()).indent(true).to_string();
    assert!(
        shape.contains("layout=FixedU64, route=records"),
        "`{sql}`:\n{shape}"
    );
    let final_batches = collect(fused, ctx.task_ctx()).await.expect("collect final");

    let partial = fuse_partial_only(plan_sql(ctx, sql).await);
    assert!(has_native_partial(&partial), "`{sql}`");
    let part_batches = collect(partial, ctx.task_ctx())
        .await
        .expect("collect partial");
    (final_batches, part_batches)
}

/// Asserts that scattered tail groups (`k >= 17_000`) preserve exact `-0.0f64`
/// and negative `NaN` sign bits across `MIN` and `MAX`.
///
/// # Panics
///
/// Panics if any scattered group's sign bit is canonicalized or missing.
fn layouts_assert_scattered_f64_sign_bits(batches: &[RecordBatch]) {
    let mut saw_neg_zero = 0usize;
    let mut saw_neg_nan = 0usize;
    for b in batches {
        let ks = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("k");
        let mns = b
            .column(1)
            .as_any()
            .downcast_ref::<arrow::array::Float64Array>()
            .expect("mn");
        let mxs = b
            .column(2)
            .as_any()
            .downcast_ref::<arrow::array::Float64Array>()
            .expect("mx");
        for r in 0..b.num_rows() {
            if ks.value(r) < 17_000 {
                continue;
            }
            match ks.value(r) % 4 {
                0 => {
                    assert_eq!(
                        mns.value(r).to_bits(),
                        (-0.0f64).to_bits(),
                        "MIN(-0.0f64) must preserve negative zero sign bit"
                    );
                    assert_eq!(
                        mxs.value(r).to_bits(),
                        (-0.0f64).to_bits(),
                        "MAX(-0.0f64) must preserve negative zero sign bit"
                    );
                    saw_neg_zero += 1;
                }
                2 => {
                    assert!(mns.value(r).is_nan() && mns.value(r).is_sign_negative());
                    assert!(mxs.value(r).is_nan() && mxs.value(r).is_sign_negative());
                    saw_neg_nan += 1;
                }
                _ => {}
            }
        }
    }
    assert!(saw_neg_zero > 0, "expected scattered -0.0 groups");
    assert!(saw_neg_nan > 0, "expected scattered negative NaN groups");
}

/// Asserts that scattered tail groups (`k >= 17_000`) preserve exact `-0.0f32`
/// and negative `NaN` sign bits across `MIN` and `MAX`.
///
/// # Panics
///
/// Panics if any scattered group's sign bit is canonicalized or missing.
fn layouts_assert_scattered_f32_sign_bits(batches: &[RecordBatch]) {
    let mut saw_neg_zero = 0usize;
    let mut saw_neg_nan = 0usize;
    for b in batches {
        let ks = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("k");
        let mns = b
            .column(1)
            .as_any()
            .downcast_ref::<arrow::array::Float32Array>()
            .expect("mn");
        let mxs = b
            .column(2)
            .as_any()
            .downcast_ref::<arrow::array::Float32Array>()
            .expect("mx");
        for r in 0..b.num_rows() {
            if ks.value(r) < 17_000 {
                continue;
            }
            match ks.value(r) % 4 {
                0 => {
                    assert_eq!(
                        mns.value(r).to_bits(),
                        (-0.0f32).to_bits(),
                        "MIN(-0.0f32) must preserve negative zero sign bit"
                    );
                    assert_eq!(
                        mxs.value(r).to_bits(),
                        (-0.0f32).to_bits(),
                        "MAX(-0.0f32) must preserve negative zero sign bit"
                    );
                    saw_neg_zero += 1;
                }
                2 => {
                    assert!(mns.value(r).is_nan() && mns.value(r).is_sign_negative());
                    assert!(mxs.value(r).is_nan() && mxs.value(r).is_sign_negative());
                    saw_neg_nan += 1;
                }
                _ => {}
            }
        }
    }
    assert!(saw_neg_zero > 0, "expected scattered -0.0 groups");
    assert!(saw_neg_nan > 0, "expected scattered negative NaN groups");
}

/// Regression test verifying that inline-in-`u128`-key float packing preserves
/// raw IEEE-754 bits (never canonicalizing `-0.0` to `+0.0` or negative `NaN`
/// to positive `NaN`) for `MIN`/`MAX` across the L2→scatter transition in both
/// `Final` and `Partial` modes.
#[tokio::test]
async fn inline_in_key_float_neg_zero_and_neg_nan_minmax_parity() {
    let batch = layouts_build_float_sign_bits_batch();
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    // Run over ALL 19,000 keys (no WHERE filter!) so workers strictly overflow
    // INGEST_L2_MAX_ENTRIES (16,384) into inline-in-key scatter, then inspect
    // the exact IEEE-754 sign bits for scattered tail groups (k >= 17,000) in
    // both Final and Partial modes.
    for (sql, is_f64) in [
        (
            "SELECT k, MIN(vf64) AS mn, MAX(vf64) AS mx FROM t GROUP BY k",
            true,
        ),
        (
            "SELECT k, MIN(vf32) AS mn, MAX(vf32) AS mx FROM t GROUP BY k",
            false,
        ),
    ] {
        let (final_batches, part_batches) = layouts_collect_final_and_partial(&ctx, sql).await;
        for batches in [&final_batches, &part_batches] {
            if is_f64 {
                layouts_assert_scattered_f64_sign_bits(batches);
            } else {
                layouts_assert_scattered_f32_sign_bits(batches);
            }
        }
    }
}

/// Writes `count` identical Vortex file replicas of `batch` into a fresh
/// [`InMemory`] object store and returns `(store, file_entries)`.
///
/// # Panics
///
/// Panics if Vortex serialization or object-store writes fail.
async fn layouts_write_vortex_replicas(
    batch: &RecordBatch,
    prefix: &str,
    count: usize,
    session: &vortex::session::VortexSession,
) -> (Arc<dyn ObjectStore>, Vec<(String, u64)>) {
    let schema = batch.schema();
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut file_entries = Vec::with_capacity(count);
    for idx in 0..count {
        let vx_arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &schema)
            .expect("to vortex");
        let mut buf = Vec::new();
        session
            .write_options()
            .write(&mut buf, vx_arr.to_array_stream())
            .await
            .expect("write vortex");
        let path = format!("{prefix}-{idx}.vortex");
        let size = buf.len() as u64;
        store
            .put(
                &ObjectPath::from(path.as_str()),
                bytes::Bytes::from(buf).into(),
            )
            .await
            .expect("put");
        file_entries.push((path, size));
    }
    (store, file_entries)
}

/// Builds a two-partition [`SessionContext`] with table `"t"` registered over
/// `file_entries`, attaching `stats` to every [`PartitionedFile`].
///
/// # Panics
///
/// Panics if runtime creation or table registration fails.
fn layouts_register_stats_context(
    schema: SchemaRef,
    url: ObjectStoreUrl,
    store: Arc<dyn ObjectStore>,
    file_entries: &[(String, u64)],
    stats: Arc<datafusion::common::stats::Statistics>,
    session: vortex::session::VortexSession,
) -> SessionContext {
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::new(FairSpillPool::new(128 * 1024 * 1024)))
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(url.as_ref(), store);
    let config = SessionConfig::new().with_target_partitions(2);
    let ctx = SessionContext::new_with_config_rt(config, runtime);
    let file_groups: Vec<FileGroup> = file_entries
        .iter()
        .map(|(p, sz)| {
            FileGroup::new(vec![
                PartitionedFile::new(p.clone(), *sz).with_statistics(Arc::clone(&stats)),
            ])
        })
        .collect();
    let provider = TestVortexProvider {
        schema,
        object_store_url: url,
        file_groups,
        session,
        source: None,
    };
    ctx.register_table("t", Arc::new(provider))
        .expect("register");
    ctx
}

/// Builds a 400-row Iceberg-style all-nullable batch with a leading unused
/// `pad` column to verify projected column-index mapping.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_iceberg_r3_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("pad", DataType::Int64, true),
        Field::new("watch_id", DataType::Int64, true),
        Field::new("client_ip", DataType::Int32, true),
        Field::new("is_refresh", DataType::Int16, true),
        Field::new("res_width", DataType::Int16, true),
    ]));
    let n = 400usize;
    let pad: Vec<i64> = (0..n).map(|i| i64::try_from(i).expect("fits")).collect();
    let watch_id: Vec<i64> = (0..n)
        .map(|i| i64::try_from((i % 80) * 100).expect("fits"))
        .collect();
    let client_ip: Vec<i32> = (0..n)
        .map(|i| i32::try_from((i % 20).cast_signed() - 10).expect("fits"))
        .collect();
    let is_refresh: Vec<i16> = (0..n)
        .map(|i| i16::try_from(i % 2).expect("fits"))
        .collect();
    let res_width: Vec<i16> = (0..n)
        .map(|i| i16::try_from(1000 + (i % 500)).expect("fits"))
        .collect();
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(pad)),
            Arc::new(Int64Array::from(watch_id)),
            Arc::new(Int32Array::from(client_ip)),
            Arc::new(arrow::array::Int16Array::from(is_refresh)),
            Arc::new(arrow::array::Int16Array::from(res_width)),
        ],
    )
    .expect("batch")
}

/// Iceberg-style `nullable = true` Arrow schemas with exact `Precision::Exact(0)`
/// per-file null counts prove every aggregate input non-null (even under
/// projected scans), while `Precision::Absent` or `Precision::Exact(1)` on any
/// input keeps it nullable.
#[tokio::test]
async fn iceberg_nullable_schema_exact_zero_null_stats_activates_r3() {
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};

    use crate::fused::planner::leaf::scan_col_has_exact_zero_nulls;

    let batch = layouts_build_iceberg_r3_batch();
    let schema = batch.schema();
    let n = batch.num_rows();
    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let (store, file_entries) =
        layouts_write_vortex_replicas(&batch, "iceberg-part", 2, &vx_session).await;

    let url = ObjectStoreUrl::parse("memory://iceberg_r3").expect("url");
    let make_ctx_with_null_counts = |null_counts: [Precision<usize>; 5]| -> SessionContext {
        let stats = Arc::new(Statistics {
            num_rows: Precision::Exact(n),
            total_byte_size: Precision::Absent,
            column_statistics: null_counts
                .into_iter()
                .map(|nc| ColumnStatistics {
                    null_count: nc,
                    ..Default::default()
                })
                .collect(),
        });
        layouts_register_stats_context(
            Arc::clone(&schema),
            url.clone(),
            Arc::clone(&store),
            &file_entries,
            stats,
            vx_session.clone(),
        )
    };

    let sql = "SELECT watch_id, client_ip, SUM(is_refresh) AS s, AVG(res_width) AS a, COUNT(*) AS c \
               FROM t GROUP BY watch_id, client_ip ORDER BY c DESC, watch_id ASC, client_ip ASC";

    // 1. Exact(0) on every referenced column proves both inputs non-null, even
    //    though the unreferenced `pad` has Absent statistics.
    let ctx_exact = make_ctx_with_null_counts([
        Precision::Absent,
        Precision::Exact(0),
        Precision::Exact(0),
        Precision::Exact(0),
        Precision::Exact(0),
    ]);
    layouts_assert_agg_inputs_nullable(&ctx_exact, sql, false).await;
    assert_sql_parity(&ctx_exact, sql, "layout=FixedU128").await;
    assert_partial_parity(&ctx_exact, sql).await;

    // 2. Precision::Absent or Precision::Exact(1) must keep input_nullable = true
    for nc in [Precision::Absent, Precision::Exact(1)] {
        let ctx_null = make_ctx_with_null_counts([
            Precision::Exact(0),
            Precision::Exact(0),
            Precision::Exact(0),
            Precision::Exact(0),
            nc,
        ]);
        layouts_assert_agg_inputs_nullable(&ctx_null, sql, true).await;
    }

    // 3. Empty file_groups must return false for scan_col_has_exact_zero_nulls.
    let empty_source = Arc::new(VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::clone(&schema)),
        vx_session,
    ));
    let empty_fsc = FileScanConfigBuilder::new(url, empty_source)
        .with_file_groups(Vec::new())
        .build();
    assert!(!scan_col_has_exact_zero_nulls(&empty_fsc, &schema, None, 1));
}

/// Builds a 19,000-group Iceberg-widened `Int32` batch (`> INGEST_L2_MAX_ENTRIES`)
/// whose runtime values fit within narrower `I8`/`I16` bounds.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_iceberg_wide_i32_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("watch_id", DataType::Int64, true),
        Field::new("client_ip", DataType::Int32, true),
        Field::new("is_refresh", DataType::Int32, true),
        Field::new("res_width", DataType::Int32, true),
        Field::new("signed_delta", DataType::Int32, true),
    ]));
    // 19,000 distinct groups (> INGEST_L2_MAX_ENTRIES = 16,384) to exercise
    // narrowed inline-in-key scatter and sign-extending merge unpacking.
    let n = 19_000usize;
    let mut watch_id = Vec::with_capacity(n);
    let mut client_ip = Vec::with_capacity(n);
    let mut is_refresh = Vec::with_capacity(n);
    let mut res_width = Vec::with_capacity(n);
    let mut signed_delta = Vec::with_capacity(n);
    for i in 0..n {
        watch_id.push(i64::try_from(i).expect("fits") * 100);
        client_ip.push(i32::try_from((i % 500).cast_signed() - 250).expect("fits"));
        is_refresh.push(i32::try_from(i % 2).expect("fits"));
        res_width.push(i32::try_from((i * 17) % 1921).expect("fits"));
        signed_delta.push(i32::try_from((i % 201).cast_signed() - 100).expect("fits"));
    }
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(watch_id)),
            Arc::new(Int32Array::from(client_ip)),
            Arc::new(Int32Array::from(is_refresh)),
            Arc::new(Int32Array::from(res_width)),
            Arc::new(Int32Array::from(signed_delta)),
        ],
    )
    .expect("batch")
}

/// Builds exact per-column zero-null and integer-bounds [`datafusion::common::stats::Statistics`]
/// for the Iceberg-widened `Int32` narrowing test (`[0, 1]`, `[0, 1920]`, `[-100, 100]`).
fn layouts_iceberg_wide_i32_stats(num_rows: usize) -> Arc<datafusion::common::stats::Statistics> {
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
    use datafusion::scalar::ScalarValue;

    Arc::new(Statistics {
        num_rows: Precision::Exact(num_rows),
        total_byte_size: Precision::Absent,
        column_statistics: vec![
            ColumnStatistics {
                null_count: Precision::Exact(0),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                min_value: Precision::Exact(ScalarValue::Int32(Some(0))),
                max_value: Precision::Exact(ScalarValue::Int32(Some(1))),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                min_value: Precision::Exact(ScalarValue::Int32(Some(0))),
                max_value: Precision::Exact(ScalarValue::Int32(Some(1920))),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                min_value: Precision::Exact(ScalarValue::Int32(Some(-100))),
                max_value: Precision::Exact(ScalarValue::Int32(Some(100))),
                ..Default::default()
            },
        ],
    })
}

/// Verifies that a pushed non-column projection expression aliased to a
/// physical column name (`(is_refresh + 1000) AS is_refresh`) never borrows
/// physical zero-null stats or integer bounds.
///
/// # Panics
///
/// Panics if projection pushdown fails or if physical stats leak onto the
/// aliased expression.
fn layouts_assert_pushed_alias_ignores_physical_stats(
    schema: &SchemaRef,
    file_entries: &[(String, u64)],
    stats: &Arc<datafusion::common::stats::Statistics>,
) {
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column as PhysColumn, Literal};
    use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
    use datafusion::scalar::ScalarValue;
    use datafusion_datasource::file::FileSource as _;

    use crate::fused::planner::leaf::{scan_col_exact_i64_bounds, scan_col_has_exact_zero_nulls};

    let pushed_expr = Arc::new(BinaryExpr::new(
        Arc::new(PhysColumn::new("is_refresh", 2)),
        Operator::Plus,
        Arc::new(Literal::new(ScalarValue::Int32(Some(1000)))),
    ));
    let proj_exprs = ProjectionExprs::new(vec![ProjectionExpr::new(pushed_expr, "is_refresh")]);
    let base_source = VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::clone(schema)),
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current()),
    );
    let projected_source = base_source
        .try_pushdown_projection(&proj_exprs)
        .expect("pushdown ok")
        .unwrap_or_else(|| Arc::new(base_source));
    if projected_source.projection().is_some() {
        let pushed_fsc = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://iceberg_wide_i32").expect("url"),
            projected_source,
        )
        .with_file_groups(
            file_entries
                .iter()
                .map(|(p, sz)| {
                    FileGroup::new(vec![
                        PartitionedFile::new(p.clone(), *sz).with_statistics(Arc::clone(stats)),
                    ])
                })
                .collect(),
        )
        .build();
        let aliased_raw_schema = Arc::new(Schema::new(vec![Field::new(
            "is_refresh",
            DataType::Int32,
            true,
        )]));
        assert!(
            !scan_col_has_exact_zero_nulls(&pushed_fsc, &aliased_raw_schema, None, 0),
            "pushed expression aliased to physical column name must NOT borrow zero-null stats"
        );
        assert_eq!(
            scan_col_exact_i64_bounds(&pushed_fsc, &aliased_raw_schema, None, 0),
            None,
            "pushed expression aliased to physical column name must NOT borrow physical bounds"
        );
    }
}

/// Iceberg-widened `Int32` columns with nullable Arrow schemas, exact zero null
/// counts, and exact integer bounds keep exact `Final` and `Partial` results,
/// and an expression aliased to a physical column never borrows its statistics.
#[tokio::test]
async fn iceberg_widened_i32_exact_bounds_narrows_into_inline_in_key() {
    let batch = layouts_build_iceberg_wide_i32_batch();
    let schema = batch.schema();
    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let (store, file_entries) =
        layouts_write_vortex_replicas(&batch, "iceberg-wide-i32", 2, &vx_session).await;

    let url = ObjectStoreUrl::parse("memory://iceberg_wide_i32").expect("url");
    let stats = layouts_iceberg_wide_i32_stats(batch.num_rows());
    let ctx = layouts_register_stats_context(
        Arc::clone(&schema),
        url,
        store,
        &file_entries,
        Arc::clone(&stats),
        vx_session,
    );

    let sql = "SELECT watch_id, client_ip, SUM(is_refresh) AS sr, AVG(res_width) AS aw, \
                      SUM(signed_delta) AS sd, COUNT(*) AS c \
               FROM t GROUP BY watch_id, client_ip \
               ORDER BY c DESC, watch_id ASC, client_ip ASC LIMIT 40";
    layouts_assert_agg_inputs_nullable(&ctx, sql, false).await;
    assert_sql_parity(&ctx, sql, "layout=FixedU128, top_k=40").await;
    assert_partial_parity(&ctx, sql).await;

    layouts_assert_pushed_alias_ignores_physical_stats(&schema, &file_entries, &stats);
}

/// Constructs one dense-`u32` parity test batch with deterministic numeric,
/// distinct-uid, and dictionary-friendly URL columns.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_make_dense_u32_batch(
    schema: &SchemaRef,
    keys: Vec<i32>,
    k_null: Vec<Option<i32>>,
    k_neg: Vec<i32>,
    base_uid: i64,
) -> RecordBatch {
    let n = keys.len();
    let v_i64: Vec<i64> = (0..n)
        .map(|i| i64::try_from(i % 97).expect("fits") - 40)
        .collect();
    let v_f64: Vec<f64> = (0..n)
        .map(|i| f64::from(u32::try_from(i % 53).expect("fits")) * 0.5)
        .collect();
    let uid: Vec<i64> = (0..n)
        .map(|i| base_uid + i64::try_from(i % 29).expect("fits"))
        .collect();
    let urls = [
        "https://example.com/a",
        "https://example.com/longer/path",
        "https://wyrd.dev",
        "https://example.com/x/y/z",
    ];
    let url: Vec<&str> = (0..n).map(|i| urls[i % urls.len()]).collect();
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int32Array::from(keys)),
            Arc::new(Int32Array::from(k_null)),
            Arc::new(Int32Array::from(k_neg)),
            Arc::new(Int64Array::from(v_i64)),
            Arc::new(Float64Array::from(v_f64)),
            Arc::new(Int64Array::from(uid)),
            Arc::new(StringArray::from(url)),
        ],
    )
    .expect("batch")
}

/// Builds the two-batch workload exercising `DenseU32Table` initial range,
/// dynamic growth (`40_000`), nullable and negative keys, and mid-batch
/// out-of-range fallback (`500_000` / `600_000`).
///
/// # Panics
///
/// Panics if [`RecordBatch`] construction fails.
fn layouts_build_dense_u32_batches() -> Vec<RecordBatch> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("k_null", DataType::Int32, true),
        Field::new("k_neg", DataType::Int32, false),
        Field::new("v_i64", DataType::Int64, false),
        Field::new("v_f64", DataType::Float64, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
    ]));

    // Batch 0: small range [0..200] (initializes DenseU32Table anchored at 0).
    let b0 = layouts_make_dense_u32_batch(
        &schema,
        (0..1_200).map(|i| i % 200).collect(),
        (0..1_200)
            .map(|i| if i % 11 == 0 { None } else { Some(i % 150) })
            .collect(),
        (0..1_200).map(|i| (i % 501) - 250).collect(),
        10_000,
    );
    // Batch 1: triggers DenseU32Table::grow_to (key = 40_000 < DENSE_U32_MAX_RANGE)
    // and then mid-batch out-of-range fallback (key = 500_000 > DENSE_U32_MAX_RANGE).
    let mut b1_keys: Vec<i32> = (0..600)
        .map(|i| if i % 50 == 0 { 40_000 } else { i % 200 })
        .collect();
    b1_keys.extend((0..400).map(|i| {
        if i % 7 == 0 {
            500_000 + (i % 13)
        } else {
            i % 200
        }
    }));
    let b1_null: Vec<Option<i32>> = (0..1_000)
        .map(|i| {
            if i % 9 == 0 {
                None
            } else if i > 700 && i % 5 == 0 {
                Some(600_000 + (i % 7))
            } else {
                Some(i % 150)
            }
        })
        .collect();
    let b1_neg: Vec<i32> = (0..1_000).map(|i| (i % 501) - 250).collect();
    let b1 = layouts_make_dense_u32_batch(&schema, b1_keys, b1_null, b1_neg, 10_010);
    vec![b0, b1]
}

/// Verifies `DenseU32Table` direct-indexed `FixedU32` aggregation across:
/// - `Final` and `Partial` parity on non-null small-range keys with mixed
///   `COUNT(*)`, `SUM`, `AVG`, `MIN`, `MAX`, `AVG(octet_length(url))`, and `COUNT(DISTINCT)`;
/// - nullable `Int32` keys routing `NULL`s through `null_acc` / `null_distinct`;
/// - negative `Int32` keys crossing zero (`-250..=250`);
/// - dynamic growth (`0..200` → `40_000`) and mid-stream `Dense` → `Hash`
///   fallback when an out-of-range key (`500_000`) arrives mid-batch.
#[tokio::test]
async fn dense_u32_direct_indexed_parity_nullable_negative_and_fallback() {
    let batches = layouts_build_dense_u32_batches();
    // Use 1 partition so a single worker observes Batch 0 -> grow -> mid-batch fallback in Batch 1.
    let ctx = setup_vortex_table(&batches, 1, None).await;

    // Mixed aggs + AVG(octet_length(url)) + COUNT(DISTINCT uid) across dense -> grow -> fallback.
    let sql_mixed_distinct = "SELECT k, COUNT(*) AS c, SUM(v_i64) AS s, AVG(v_f64) AS af, \
                                     MIN(v_i64) AS mn, MAX(v_f64) AS mx, \
                                     AVG(octet_length(url)) AS al, COUNT(DISTINCT uid) AS du \
                              FROM t GROUP BY k ORDER BY k ASC";
    assert_sql_parity(&ctx, sql_mixed_distinct, "FusedDistinctRidersExec").await;

    // Mixed non-distinct aggs + AVG(octet_length(url)) in both Final and Partial modes.
    let sql_mixed_partial = "SELECT k, COUNT(*) AS c, SUM(v_i64) AS s, AVG(v_f64) AS af, \
                                    MIN(v_i64) AS mn, MAX(v_f64) AS mx, \
                                    AVG(octet_length(url)) AS al \
                             FROM t GROUP BY k ORDER BY k ASC";
    assert_sql_parity(&ctx, sql_mixed_partial, "layout=FixedU32").await;
    assert_partial_parity(&ctx, sql_mixed_partial).await;

    // Single-pass COUNT(*)-only specialization across dense -> grow -> fallback.
    let sql_count = "SELECT k, COUNT(*) AS c FROM t GROUP BY k ORDER BY k ASC";
    assert_sql_parity(&ctx, sql_count, "layout=FixedU32").await;
    assert_partial_parity(&ctx, sql_count).await;

    // Nullable Int32 key (NULL side accumulator + COUNT(DISTINCT) in Final, plus Partial parity).
    let sql_null_distinct = "SELECT k_null, COUNT(*) AS c, SUM(v_i64) AS s, COUNT(DISTINCT uid) AS du \
                             FROM t GROUP BY k_null ORDER BY k_null ASC NULLS FIRST";
    assert_sql_parity(&ctx, sql_null_distinct, "FusedDistinctRidersExec").await;
    let sql_null_partial = "SELECT k_null, COUNT(*) AS c, SUM(v_i64) AS s \
                            FROM t GROUP BY k_null ORDER BY k_null ASC NULLS FIRST";
    assert_partial_parity(&ctx, sql_null_partial).await;

    // Negative Int32 keys crossing zero (-250..=250).
    let sql_neg = "SELECT k_neg, COUNT(*) AS c, SUM(v_i64) AS s, AVG(v_f64) AS a \
                   FROM t GROUP BY k_neg ORDER BY k_neg ASC";
    assert_sql_parity(&ctx, sql_neg, "layout=FixedU32").await;
    assert_partial_parity(&ctx, sql_neg).await;
}

/// Builds a 6,000-row batch with nullable `i32`, `i64`, and OnPair-compressible
/// `Utf8` columns for global and grouped `COUNT(DISTINCT)` parity tests.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn layouts_build_distinct_dedup_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("region_id", DataType::Int32, false),
        Field::new("phrase", DataType::Utf8, true),
        Field::new("uid_i64", DataType::Int64, true),
        Field::new("code_i32", DataType::Int32, true),
        Field::new("tag_str", DataType::Utf8, true),
    ]));

    let phrases: Vec<String> = (0..40)
        .map(|i| format!("search_phrase_with_common_prefix_for_onpair_compression_{i:03}"))
        .collect();
    let tags: Vec<String> = (0..50)
        .map(|i| format!("distinct_tag_value_with_shared_tokens_onpair_{i:03}"))
        .collect();

    let n = 6_000usize;
    let region_id: Vec<i32> = (0..n)
        .map(|i| i32::try_from(i % 37).expect("fits"))
        .collect();
    let phrase: Vec<Option<&str>> = (0..n)
        .map(|i| {
            if i % 41 == 0 {
                None
            } else if i % 5 == 0 {
                Some("")
            } else {
                Some(phrases[i % phrases.len()].as_str())
            }
        })
        .collect();
    let uid_i64: Vec<Option<i64>> = (0..n)
        .map(|i| {
            if i % 31 == 0 {
                None
            } else {
                Some(1_000_000 + i64::try_from(i % 113).expect("fits"))
            }
        })
        .collect();
    let code_i32: Vec<Option<i32>> = (0..n)
        .map(|i| {
            if i % 29 == 0 {
                None
            } else {
                Some(i32::try_from(i % 89).expect("fits") - 44)
            }
        })
        .collect();
    let tag_str: Vec<Option<&str>> = (0..n)
        .map(|i| {
            if i % 37 == 0 {
                None
            } else {
                Some(tags[i % tags.len()].as_str())
            }
        })
        .collect();

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(region_id)),
            Arc::new(StringArray::from(phrase)),
            Arc::new(Int64Array::from(uid_i64)),
            Arc::new(Int32Array::from(code_i32)),
            Arc::new(StringArray::from(tag_str)),
        ],
    )
    .expect("batch")
}

/// Verifies end-to-end `COUNT(DISTINCT)` `Final` parity on `i32`, `i64`, and
/// `Utf8` (including compressed `OnPair` dictionaries exercising
/// `redecode_compressed`) for both global and grouped queries, leaving
/// `pool.reserved() == 0`.
#[tokio::test]
async fn distinct_dedup_filter_redecode_compressed_and_final_parity() {
    let batch = layouts_build_distinct_dedup_batch();
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    // Global COUNT(DISTINCT) over i64, i32, and Utf8.
    let sql_global = "SELECT COUNT(DISTINCT uid_i64) AS d64, \
                             COUNT(DISTINCT code_i32) AS d32, \
                             COUNT(DISTINCT tag_str) AS ds \
                      FROM t";
    assert_sql_parity(&ctx, sql_global, "FusedDistinctRidersExec").await;

    // Grouped FixedU32 COUNT(DISTINCT) over i64, i32, and Utf8.
    let sql_grouped_u32 = "SELECT region_id, \
                                  COUNT(DISTINCT uid_i64) AS d64, \
                                  COUNT(DISTINCT code_i32) AS d32, \
                                  COUNT(DISTINCT tag_str) AS ds \
                           FROM t GROUP BY region_id ORDER BY region_id ASC";
    assert_sql_parity(&ctx, sql_grouped_u32, "FusedDistinctRidersExec").await;

    // Grouped SingleString (compressed OnPair dict) COUNT(DISTINCT) over i64 and Utf8.
    let sql_grouped_str = "SELECT phrase, \
                                  COUNT(DISTINCT uid_i64) AS d64, \
                                  COUNT(DISTINCT tag_str) AS ds, \
                                  COUNT(*) AS c \
                           FROM t GROUP BY phrase ORDER BY phrase ASC NULLS FIRST";
    assert_sql_parity(&ctx, sql_grouped_str, "FusedDistinctRidersExec").await;

    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "pool.reserved() must be 0 after COUNT(DISTINCT) queries"
    );
}

/// Builds four 4,000-row `Utf8View` batches containing ASCII URLs, multi-byte
/// UTF-8 URLs, non-matching referers, empty strings, and `NULL`s (> 256 unique
/// dictionary entries) for Q28 parity tests.
///
/// # Panics
///
/// Panics if [`RecordBatch`] construction fails.
fn layouts_build_q28_referer_batches() -> Vec<RecordBatch> {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "referer",
        DataType::Utf8View,
        true,
    )]));
    let mut batches = Vec::with_capacity(4);
    for b in 0..4i32 {
        let mut refs = Vec::with_capacity(4_000);
        for i in 0..4_000i32 {
            let v = match (i + b) % 29 {
                0 => None,
                1 => Some(String::new()),
                2 => Some(format!("direct-ref-{}", (i + b) % 4)),
                3 => Some(format!(
                    "https://пример.рф/путь/{:03}?q=тест{}",
                    (i * 5 + b) % 45,
                    b
                )),
                4 => Some(format!(
                    "http://café.example.org/page/{:03}/résumé",
                    (i * 3 + b) % 45
                )),
                _ => {
                    let dom = (i + b * 3) % 10;
                    let path = (i * 7 + b) % 60;
                    let scheme = if (i + b) % 2 == 0 {
                        "https://www."
                    } else {
                        "http://"
                    };
                    Some(format!("{scheme}host{dom:02}.example.org/item/{path:03}"))
                }
            };
            refs.push(v);
        }
        batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(arrow::array::StringViewArray::from(refs))],
            )
            .expect("batch"),
        );
    }
    batches
}

/// Verifies end-to-end `Q28`-shaped dictionary aggregation:
/// `REGEXP_REPLACE(referer, '^https?://(?:www\.)?([^/]+)/.*$', '\1') AS k`,
/// `AVG(length(referer)) AS l`, `COUNT(*) AS c`, `MIN(referer)`,
/// `WHERE referer <> ''`, `GROUP BY k`, `HAVING COUNT(*) > ...`,
/// `ORDER BY l DESC, k ASC LIMIT 25` over > 256 unique dictionary entries
/// (triggering compacted `FlatDict` host extraction, native UTF-8 `length()`,
/// and sorted-dict `MIN(referer)` folding) with ASCII + multi-byte UTF-8 URLs,
/// non-matching strings, empty strings, and `NULL`s.
#[tokio::test]
async fn q28_regexp_replace_avg_char_length_min_referer_parity() {
    let batches = layouts_build_q28_referer_batches();
    let ctx = setup_vortex_table(&batches, 2, None).await;
    let sql = "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                      AVG(length(referer)) AS l, COUNT(*) AS c, MIN(referer) AS m \
               FROM t \
               WHERE referer <> '' \
               GROUP BY k \
               HAVING COUNT(*) > 50 \
               ORDER BY l DESC, k ASC LIMIT 25";
    assert_sql_parity(&ctx, sql, "FusedDictGroupExec").await;
    assert_partial_parity(&ctx, sql).await;

    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "pool.reserved() must be 0 after Q28 query"
    );
}

/// Asserts that planning `sql` classifies every `SUM` and `AVG` input of the
/// native aggregate as nullable or not, per `nullable`.
///
/// # Panics
///
/// Panics if planning fails, the aggregate is not native, or any input
/// (at least one is required when `nullable`) is classified differently.
async fn layouts_assert_agg_inputs_nullable(ctx: &SessionContext, sql: &str, nullable: bool) {
    let df = ctx.sql(sql).await.expect("sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("plan"));
    let agg = find_vortex_agg(&plan).expect("native aggregate");
    let inputs: Vec<bool> = agg
        .spec
        .aggs
        .iter()
        .filter_map(|kind| match kind {
            AggKind::Sum { input_nullable, .. } | AggKind::Avg { input_nullable, .. } => {
                Some(*input_nullable)
            }
            _ => None,
        })
        .collect();
    assert!(inputs.len() >= 2, "SUM and AVG inputs");
    assert_eq!(inputs.contains(&true), nullable, "{inputs:?}");
}

/// Builds three files sharing `hot_urls` beside 6,000 distinct URLs each and
/// periodic `NULL`s, enough groups to outgrow a worker table.
///
/// # Panics
///
/// Panics if constructing any Arrow [`RecordBatch`] fails.
fn layouts_build_zipf_url_batches(hot_urls: &[String]) -> Vec<RecordBatch> {
    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let mut file_batches = Vec::with_capacity(3);
    for file_idx in 0..3usize {
        let mut col: Vec<Option<String>> = Vec::with_capacity(7_000);
        // 32 Zipfian heavy-hitter URLs repeated across every file.
        for r in 0..960usize {
            col.push(Some(hot_urls[r % hot_urls.len()].clone()));
        }
        // 6,000 distinct per-file URLs (18,000 in total)
        // plus nulls so overflow, repeated keys, and NULLs meet in one table.
        for i in 0..6_000usize {
            if i % 500 == 0 {
                col.push(None);
            } else {
                col.push(Some(format!(
                    "https://file-{file_idx}-host-{:03}.example.com/item/{file_idx}/{i:05}",
                    i % 128
                )));
            }
        }
        file_batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(StringArray::from(col)) as ArrayRef],
            )
            .expect("batch"),
        );
    }
    file_batches
}

/// High-cardinality string counts match DataFusion in `Final` and `Partial`
/// mode when hot URLs repeat across files with different dictionaries.
#[tokio::test]
async fn high_cardinality_string_count_sql_parity() {
    let hot: Vec<String> = (0..32)
        .map(|i| format!("https://hot-{i:02}.example.com/landing/page"))
        .collect();
    let ctx = setup_vortex_table(&layouts_build_zipf_url_batches(&hot), 1, None).await;
    let counted = "SELECT url, COUNT(*) AS c FROM t GROUP BY url ORDER BY c DESC, url ASC LIMIT 50";
    super::support::assert_fallback_sql_parity(&ctx, counted).await;
    let native = "SELECT url, COUNT(*) AS c, MAX(url) AS hi FROM t GROUP BY url ORDER BY url";
    assert_sql_parity(&ctx, native, "FusedDictGroupExec").await;
    assert_partial_parity(&ctx, counted).await;
}

/// Small signed riders beside a wide two-column key keep exact sums and
/// averages, and a pool too small for the fold refuses without a charge.
#[tokio::test]
async fn source_fold_inline_payload_parity_and_memory_accounting() {
    let rows = 40_000_i64;
    let small = |seed: i64| -> ArrayRef {
        Arc::new(arrow::array::Int16Array::from_iter_values((0..rows).map(
            |i| i16::try_from((i * seed) % 4_001 - 2_000).expect("small"),
        )))
    };
    let batch = RecordBatch::try_from_iter([
        (
            "k0",
            Arc::new(Int64Array::from_iter_values(
                (0..rows).map(|i| (i % 5_003).wrapping_mul(0x1234_5678_9abc)),
            )) as ArrayRef,
        ),
        (
            "k1",
            Arc::new(Int32Array::from_iter_values(
                (0..rows).map(|i| (i % 7) as i32),
            )),
        ),
        ("a", small(31)),
        ("b", small(57)),
    ])
    .expect("batch");
    let sql = "SELECT k0, k1, SUM(a) AS s, AVG(b) AS m, COUNT(*) AS c FROM t \
               GROUP BY k0, k1 ORDER BY k0, k1";
    let ctx = setup_vortex_table(std::slice::from_ref(&batch), 2, Some(64 << 20)).await;
    super::support::assert_native_parity(&ctx, sql).await;
    let ctx = setup_vortex_table(&[batch], 2, Some(16 << 10)).await;
    super::support::assert_native_refusal(&ctx, sql).await;
}

/// Dense 32-bit keys refuse a 4 KiB pool without a leftover charge and are
/// exact on a pool that fits.
#[tokio::test]
async fn dense_u32_memory_accounting_drop_and_oom() {
    let batch = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(Int32Array::from_iter_values((0..8_000).map(|i| i % 4_000))) as ArrayRef,
        ),
        ("v", Arc::new(Int64Array::from_iter_values(0..8_000))),
    ])
    .expect("batch");
    let sql = "SELECT k, COUNT(*) AS c, SUM(v) AS s FROM t GROUP BY k ORDER BY k";
    let ctx = setup_vortex_table(std::slice::from_ref(&batch), 1, Some(4_096)).await;
    super::support::assert_native_refusal(&ctx, sql).await;
    let ctx = setup_vortex_table(&[batch], 1, Some(64 << 20)).await;
    super::support::assert_native_parity(&ctx, sql).await;
}

/// Row counts around every tile and partition-buffer boundary lose no row when
/// the last burst of each partition is partial.
#[tokio::test]
async fn ingest_swwc_stage_flush_completeness_with_partial_bursts() {
    for rows in [
        1_i64, 7, 8, 9, 511, 512, 513, 1_023, 1_025, 8_191, 8_193, 40_001,
    ] {
        let batch = RecordBatch::try_from_iter([
            (
                "k",
                Arc::new(Int64Array::from_iter_values(
                    (0..rows).map(|i| i.wrapping_mul(0x9e37_79b9)),
                )) as ArrayRef,
            ),
            (
                "v",
                Arc::new(Int64Array::from_iter_values((0..rows).map(|i| i - 100))),
            ),
        ])
        .expect("batch");
        let ctx = setup_vortex_table(&[batch], 1, Some(64 << 20)).await;
        let sql = "SELECT k, COUNT(*) AS c, SUM(v) AS s FROM t GROUP BY k ORDER BY k";
        super::support::assert_native_parity(&ctx, sql).await;
    }
}

/// Verifies multi-key `FrontLight` (`RowBytes` composite string keys) maps each
/// logical `proj_col` through `needed_scan_cols` rather than indexing the scan
/// batch directly when the `GROUP BY` order differs from physical column order
/// and skips intermediate columns.
#[tokio::test]
async fn multi_key_front_light_non_identity_projection_preserves_column_order() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("session_id", DataType::Utf8, false),
        Field::new("release", DataType::Utf8, false),
        Field::new("unused_pad", DataType::Utf8, false),
        Field::new("workload_card_uid", DataType::Utf8, false),
        Field::new("subject_card_uid", DataType::Utf8, false),
        Field::new("application_id", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["sess-a", "sess-a", "sess-b"])),
            Arc::new(StringArray::from(vec![
                "rel-1.0.0",
                "rel-1.0.0",
                "rel-2.0.0",
            ])),
            Arc::new(StringArray::from(vec!["pad-0", "pad-1", "pad-2"])),
            Arc::new(StringArray::from(vec![
                "wkl-alpha",
                "wkl-alpha",
                "wkl-beta",
            ])),
            Arc::new(StringArray::from(vec![
                "sbj-gamma",
                "sbj-gamma",
                "sbj-delta",
            ])),
            Arc::new(StringArray::from(vec!["app-one", "app-one", "app-two"])),
        ],
    )
    .expect("batch");

    let ctx = setup_vortex_table(&[batch], 2, None).await;
    let sql_rum_order = "SELECT application_id, workload_card_uid, subject_card_uid, release, \
                                COUNT(*) AS n \
                         FROM t \
                         WHERE session_id = 'sess-a' \
                         GROUP BY application_id, workload_card_uid, subject_card_uid, release";
    assert_sql_parity(&ctx, sql_rum_order, "route=front_light").await;

    let sql_permuted = "SELECT release, subject_card_uid, application_id, workload_card_uid, \
                               COUNT(*) AS n \
                        FROM t \
                        GROUP BY release, subject_card_uid, application_id, workload_card_uid";
    assert_sql_parity(&ctx, sql_permuted, "route=front_light").await;

    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "pool.reserved() must be 0 after multi-key projection query"
    );
}
