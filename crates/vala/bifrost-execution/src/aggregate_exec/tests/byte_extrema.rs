//! Acceptance tests for native Q21 cross-column grouped byte extrema
//! (`AggKind::MinBytes` / `AggKind::MaxBytes` -> `SlotKind::MinBytes` / `MaxBytes`).

use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryArray, Int32Array, StringArray, TimestampMicrosecondArray};
use arrow::compute::concat_batches;
use arrow::datatypes::DataType;
use arrow::record_batch::RecordBatch;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::physical_plan::{ExecutionPlan, collect, displayable};
use datafusion::prelude::{SessionConfig, SessionContext};
use object_store::ObjectStoreExt as _;
use object_store::path::Path as ObjectPath;
use tokio_util::sync::CancellationToken;
use wyrd_spec::DataTenantId;

use super::support::{
    assert_ordered_typed_eq, collect_native_and_baseline, find_vortex_agg, fuse_partial_only,
    has_df_aggregate_exec, metric, plan_sql, setup_vortex_table,
};
use crate::aggregate_exec::AdmittedAggregate;
use crate::attempt::{ExecutionAttempt, bind_test_attempt};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::diagnostics::DICT_SLICES_MATERIALIZED_METRIC;
use crate::fused::fuse_vortex_plans;
use crate::fused::grouped_exec::FusedDictGroupExec;
use crate::resources::OracleResources;
use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
use crate::test_fixtures::HotVortexFilesTable;
use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};
use crate::vortex_scan::bind_plan_attempt_context;

/// Recursively checks whether `plan` contains a [`FusedDictGroupExec`].
fn has_fused_dict_group(plan: &Arc<dyn datafusion::physical_plan::ExecutionPlan>) -> bool {
    if plan.downcast_ref::<FusedDictGroupExec>().is_some() {
        return true;
    }
    plan.children().iter().any(|c| has_fused_dict_group(c))
}

/// ClickBench Q21 (`SELECT "SearchPhrase", MIN("URL"), COUNT(*) AS c FROM hits
/// WHERE "URL" LIKE '%google%' AND "SearchPhrase" <> '' GROUP BY "SearchPhrase"
/// ORDER BY c DESC LIMIT 10`) must activate native [`VortexAggregateExec`]
/// with `SlotKind::MinBytes` and match DataFusion exactly.
#[tokio::test]
async fn q21_cross_column_min_activates_native_grouped_execution() {
    let b1 = RecordBatch::try_from_iter([
        (
            "SearchPhrase",
            Arc::new(StringArray::from(vec![
                "rust", "rust", "vortex", "", "rust", "vortex",
            ])) as ArrayRef,
        ),
        (
            "URL",
            Arc::new(StringArray::from(vec![
                "https://google.com/z",
                "https://google.com/a",
                "https://google.com/m",
                "https://google.com/0",
                "https://example.com/no",
                "https://google.com/b",
            ])) as ArrayRef,
        ),
    ])
    .expect("b1");
    let b2 = RecordBatch::try_from_iter([
        (
            "SearchPhrase",
            Arc::new(StringArray::from(vec!["rust", "vortex", "arrow"])) as ArrayRef,
        ),
        (
            "URL",
            Arc::new(StringArray::from(vec![
                "https://google.com/aa",
                "https://google.com/a0",
                "https://google.com/zz",
            ])) as ArrayRef,
        ),
    ])
    .expect("b2");

    for workers in [1usize, 2] {
        let ctx = setup_vortex_table(&[b1.clone(), b2.clone()], workers, None).await;
        let sql = r#"
            SELECT "SearchPhrase", MIN("URL") AS min_url, COUNT(*) AS c
            FROM t
            WHERE "URL" LIKE '%google%' AND "SearchPhrase" <> ''
            GROUP BY "SearchPhrase"
            ORDER BY c DESC, "SearchPhrase" ASC
            LIMIT 10
        "#;
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .collect()
            .await
            .expect("baseline");
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        let agg = find_vortex_agg(&fused).unwrap_or_else(|| {
            panic!(
                "Q21 must activate native VortexAggregateExec (workers={workers}):\n{}",
                displayable(fused.as_ref()).indent(true)
            )
        });
        assert!(matches!(agg.admitted(), AdmittedAggregate::Records(_)));
        let actual = collect(fused, ctx.task_ctx()).await.expect("execute");
        assert_eq!(
            concat_batches(&baseline[0].schema(), &baseline).expect("b"),
            concat_batches(&actual[0].schema(), &actual).expect("a")
        );
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }
}

/// Two sealed Vortex files whose dictionaries assign opposite code orders to
/// lexical winners must combine by actual byte order, never by local codes.
#[tokio::test]
async fn grouped_min_max_combines_different_dictionary_orders() {
    // Long repeated values in runs of four rows make the writer pick a
    // dictionary with first-seen codes. File 1 sees each group's maximum
    // first; file 2 sees each group's minimum first.
    let tail = "/shared-long-value-suffix".repeat(3);
    let file = |values: [&str; 4]| {
        let column = |cycle: [String; 4]| -> ArrayRef {
            Arc::new(StringArray::from_iter_values(
                (0..8_192_usize).map(|row| cycle[row % 4].clone()),
            ))
        };
        RecordBatch::try_from_iter([
            ("g", column(["k1", "k1", "k2", "k2"].map(str::to_owned))),
            ("v", column(values.map(|v| format!("{v}{tail}")))),
        ])
        .expect("file")
    };
    let f1 = file(["zzz", "mmm", "yyy", "bbb"]);
    let f2 = file(["aaa", "www", "ccc", "zzz"]);

    let ctx = setup_vortex_table(&[f1, f2], 2, None).await;
    let sql = "SELECT g, MIN(v) AS lo, MAX(v) AS hi, COUNT(*) AS c FROM t GROUP BY g ORDER BY g";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .collect()
        .await
        .expect("baseline");
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    assert!(find_vortex_agg(&fused).is_some());
    let actual = collect(fused, ctx.task_ctx()).await.expect("execute");
    assert_eq!(
        concat_batches(&baseline[0].schema(), &baseline).expect("b"),
        concat_batches(&actual[0].schema(), &actual).expect("a")
    );
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Plain, dictionary-encoded, non-ASCII, and multi-batch sliced string values
/// must produce identical grouped byte MIN/MAX results to DataFusion.
#[tokio::test]
async fn plain_dictionary_and_sliced_values_match_datafusion() {
    let f1 = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(Int32Array::from(vec![1, 1, 2, 2, 3, 3])) as ArrayRef,
        ),
        (
            "s",
            Arc::new(StringArray::from(vec![
                "über",
                "alpha",
                "Ωmega",
                "beta",
                "short",
                "a-very-long-non-inlined-string-payload-0001",
            ])) as ArrayRef,
        ),
    ])
    .expect("f1");
    let f2 = RecordBatch::try_from_iter([
        ("k", Arc::new(Int32Array::from(vec![1, 2, 3])) as ArrayRef),
        (
            "s",
            Arc::new(StringArray::from(vec![
                "aardvark",
                "Aardvark",
                "a-very-long-non-inlined-string-payload-0000",
            ])) as ArrayRef,
        ),
    ])
    .expect("f2");

    let ctx = setup_vortex_table(&[f1, f2], 2, None).await;
    let sql = "SELECT k, MIN(s), MAX(s) FROM t GROUP BY k ORDER BY k";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .collect()
        .await
        .expect("baseline");
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    assert!(find_vortex_agg(&fused).is_some());
    let actual = collect(fused, ctx.task_ctx()).await.expect("execute");
    assert_eq!(
        concat_batches(&baseline[0].schema(), &baseline).expect("b"),
        concat_batches(&actual[0].schema(), &actual).expect("a")
    );
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// All-null groups, empty strings `""`, non-UTF-8 binary values, and UTF-8
/// strings must preserve exact nullability and Arrow output types.
#[tokio::test]
async fn null_empty_binary_and_utf8_extrema_preserve_types() {
    let batch = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(Int32Array::from(vec![1, 1, 2, 2, 3, 3])) as ArrayRef,
        ),
        (
            "txt",
            Arc::new(StringArray::from(vec![
                None,
                None,
                Some(""),
                Some("a"),
                None,
                Some("z"),
            ])) as ArrayRef,
        ),
        (
            "bin",
            Arc::new(BinaryArray::from_opt_vec(vec![
                None,
                None,
                Some(b"\xff\x00\xfe"),
                Some(b"\x00\xff"),
                Some(b""),
                None,
            ])) as ArrayRef,
        ),
    ])
    .expect("batch");

    let ctx = setup_vortex_table(&[batch], 2, None).await;
    let sql = "SELECT k, MIN(txt), MAX(txt), MIN(bin), MAX(bin) FROM t GROUP BY k ORDER BY k";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .collect()
        .await
        .expect("baseline");
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    assert!(find_vortex_agg(&fused).is_some());
    let actual = collect(fused, ctx.task_ctx()).await.expect("execute");
    let exp = concat_batches(&baseline[0].schema(), &baseline).expect("exp");
    let act = concat_batches(&actual[0].schema(), &actual).expect("act");
    assert_eq!(act.schema(), exp.schema());
    assert_eq!(act.column(1).data_type(), &DataType::Utf8);
    assert_eq!(act.column(3).data_type(), &DataType::Binary);
    assert_eq!(act, exp);
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Partial-to-Final two-stage byte extrema must emit valid typed Arrow values
/// (never internal handles) and match single-stage results identically.
#[tokio::test]
async fn partial_to_final_byte_extrema_matches_single() {
    let b1 = RecordBatch::try_from_iter([
        ("k", Arc::new(Int32Array::from(vec![1, 2, 1])) as ArrayRef),
        (
            "v",
            Arc::new(StringArray::from(vec!["delta", "charlie", "bravo"])) as ArrayRef,
        ),
    ])
    .expect("b1");
    let b2 = RecordBatch::try_from_iter([
        ("k", Arc::new(Int32Array::from(vec![1, 2, 2])) as ArrayRef),
        (
            "v",
            Arc::new(StringArray::from(vec!["alpha", "echo", "foxtrot"])) as ArrayRef,
        ),
    ])
    .expect("b2");

    let ctx_single = setup_vortex_table(&[b1.clone(), b2.clone()], 1, None).await;
    let ctx_multi = setup_vortex_table(&[b1, b2], 4, None).await;
    let sql = "SELECT k, MIN(v) AS lo, MAX(v) AS hi FROM t GROUP BY k ORDER BY k";

    let single_plan = fuse_vortex_plans(
        ctx_single
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    let multi_plan = fuse_vortex_plans(
        ctx_multi
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    assert!(find_vortex_agg(&single_plan).is_some());
    assert!(find_vortex_agg(&multi_plan).is_some());

    let single_out = collect(single_plan, ctx_single.task_ctx())
        .await
        .expect("single");
    let multi_out = collect(multi_plan, ctx_multi.task_ctx())
        .await
        .expect("multi");
    assert_eq!(
        concat_batches(&single_out[0].schema(), &single_out).expect("s"),
        concat_batches(&multi_out[0].schema(), &multi_out).expect("m")
    );

    let follower = fuse_partial_only(
        ctx_multi
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    let explain = displayable(follower.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("VortexAggregateExec") && explain.contains("mode=Partial"),
        "native Partial must feed DataFusion's Final:\n{explain}"
    );
    let follower_out = collect(follower, ctx_multi.task_ctx())
        .await
        .expect("partial to final");
    assert_eq!(
        concat_batches(&single_out[0].schema(), &single_out).expect("s"),
        concat_batches(&follower_out[0].schema(), &follower_out).expect("f")
    );
    assert_eq!(ctx_single.runtime_env().memory_pool.reserved(), 0);
    assert_eq!(ctx_multi.runtime_env().memory_pool.reserved(), 0);
}

/// Same-source dictionary extrema (`GROUP BY s`, `MIN(s)`) remains on the
/// specialized [`FusedDictGroupExec`] operator.
#[tokio::test]
async fn same_source_dictionary_extrema_remains_fused() {
    let batch = RecordBatch::try_from_iter([(
        "s",
        Arc::new(StringArray::from(vec!["b", "a", "c", "a"])) as ArrayRef,
    )])
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;
    let sql = "SELECT s, COUNT(*) FROM t GROUP BY s ORDER BY s";
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    assert!(
        has_fused_dict_group(&fused),
        "same-source dictionary grouping must remain on FusedDictGroupExec:\n{}",
        displayable(fused.as_ref()).indent(true)
    );
    let rows = collect(fused, ctx.task_ctx()).await.expect("execute");
    assert!(!rows.is_empty());
}

/// Q22's `COUNT(DISTINCT ...)` with variable-length byte rider (`MIN(s)`) must
/// preserve DataFusion execution without erroneous fusion.
#[tokio::test]
async fn distinct_byte_riders_preserve_datafusion_plan() {
    let batch = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(Int32Array::from(vec![1, 1, 2, 2])) as ArrayRef,
        ),
        (
            "u",
            Arc::new(Int32Array::from(vec![10, 20, 10, 10])) as ArrayRef,
        ),
        (
            "s",
            Arc::new(StringArray::from(vec!["b", "a", "d", "c"])) as ArrayRef,
        ),
    ])
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;
    let sql = "SELECT k, COUNT(DISTINCT u) AS d, MIN(s) AS m FROM t GROUP BY k ORDER BY k";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .collect()
        .await
        .expect("baseline");
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    assert!(
        has_df_aggregate_exec(&fused),
        "DISTINCT + byte rider must preserve DataFusion AggregateExec:\n{}",
        displayable(fused.as_ref()).indent(true)
    );
    let actual = collect(fused, ctx.task_ctx()).await.expect("execute");
    assert_eq!(
        concat_batches(&baseline[0].schema(), &baseline).expect("b"),
        concat_batches(&actual[0].schema(), &actual).expect("a")
    );
}

/// With a computed measure over the same string column, the extremum's own
/// input column is still decoded rather than treated as computed-only.
#[tokio::test]
async fn computed_measure_and_extremum_share_their_input_column() {
    let n = 8_192;
    let batch = RecordBatch::try_from_iter([
        (
            "g",
            Arc::new(Int32Array::from_iter_values((0..n).map(|r| r % 3))) as ArrayRef,
        ),
        (
            "v",
            Arc::new(StringArray::from_iter_values((0..n).map(|r| {
                format!("value-with-a-long-shared-prefix-{:02}", r % 40)
            }))) as ArrayRef,
        ),
    ])
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;
    let (_, actual, expected) = collect_native_and_baseline(
        &ctx,
        "SELECT g, AVG(octet_length(v)) AS l, MIN(v), MAX(v) FROM t GROUP BY g ORDER BY g",
    )
    .await;
    assert_ordered_typed_eq(&actual, &expected, "shared input column");
}

/// Writes `batch` as a production two-layer Vortex file, whose string columns
/// persist as sorted front-coded dictionaries, and stores it at `path`.
///
/// # Panics
///
/// Panics if writing or storing the file fails.
async fn put_sorted_dictionary_file(
    warehouse: &BifrostIcebergStorage,
    tenant: DataTenantId,
    batch: &RecordBatch,
    path: &str,
) -> (String, usize) {
    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        batch.schema_ref(),
        path,
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open writer");
    writer.write(batch).expect("write batch");
    let (_, _, bytes) = writer.finish(tenant, None).expect("finish file");
    let size = bytes.len();
    let objects = warehouse.storage().objects();
    objects
        .put(&ObjectPath::from(path), bytes::Bytes::from(bytes).into())
        .await
        .expect("put file");
    (path.to_owned(), size)
}

/// Grouped `MIN`/`MAX` over production files with sorted dictionaries, whose
/// shared code numbers name opposite ends of the value range, matches
/// DataFusion while reading far fewer dictionary entries than rows.
#[tokio::test]
async fn sorted_dictionary_files_fold_with_few_entry_reads() {
    const ROWS: usize = 8_192;
    let dir = tempfile::tempdir().expect("tempdir");
    let oracle = OracleResources::for_test();
    let managed = oracle
        .snapshot()
        .expect("snapshot")
        .plan
        .managed_memory_bytes as u64;
    let storage = BifrostStorage::new(
        &wyrd_storage::BackendConfig::Local {
            root: dir.path().to_path_buf(),
        },
        BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), managed, true)
            .expect("storage policy"),
    )
    .expect("local storage")
    .with_oracle_caches(&oracle.metadata())
    .expect("oracle caches");
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::new(storage),
        &format!("file://{}", dir.path().display()),
    ));
    let tenant = DataTenantId::new_v7();

    // Every file repeats 512 values; low codes are the overall smallest values
    // in file "a" and near the largest in file "z", with "m" in between.
    let (mut files, mut schema) = (Vec::new(), None);
    for (f, lead) in ["m", "z", "a"].into_iter().enumerate() {
        let base = i64::try_from(f * ROWS).expect("i64");
        let rows = || (0..ROWS).map(|row| (row * 197 + f * 31) % 512);
        let batch = RecordBatch::try_from_iter([
            (
                "wyrd_ingested_at",
                Arc::new(
                    TimestampMicrosecondArray::from_iter_values(
                        (0..8_192).map(|row| 1_700_000_000_000_000 + base + row),
                    )
                    .with_timezone("UTC"),
                ) as ArrayRef,
            ),
            (
                "g",
                Arc::new(Int32Array::from_iter_values((0..8_192).map(|row| row % 7))) as ArrayRef,
            ),
            (
                "v",
                Arc::new(StringArray::from_iter_values(
                    rows().map(|v| format!("https://{lead}.example/shared/path/{v:04}")),
                )) as ArrayRef,
            ),
        ])
        .expect("batch");
        let path = format!("tenant/byte_extrema_{lead}.vortex");
        files.push(put_sorted_dictionary_file(&warehouse, tenant, &batch, &path).await);
        schema = Some(batch.schema());
    }
    let schema = schema.expect("schema");

    let sql = "SELECT g, MIN(v) AS lo, MAX(v) AS hi, COUNT(*) AS c FROM t GROUP BY g ORDER BY g";
    for partitions in [1, 3] {
        let config = SessionConfig::new().with_target_partitions(partitions);
        let ctx = SessionContext::new_with_config(config.clone());
        let table = HotVortexFilesTable::new(
            Arc::clone(&schema),
            Arc::clone(&warehouse),
            tenant,
            files.clone(),
        );
        ctx.register_table("t", Arc::new(table)).expect("table");
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let run = async |plan: Arc<dyn ExecutionPlan>| {
            let grant = ExecutionAttempt::new(CancellationToken::new());
            bind_plan_attempt_context(
                plan.as_ref(),
                Some(grant.cancellation().clone()),
                Some(Arc::clone(&pool)),
            );
            let task = bind_test_attempt(config.clone(), Arc::clone(&pool), grant);
            let batches = collect(plan, task).await.expect("execute");
            concat_batches(&batches[0].schema(), &batches).expect("concat")
        };
        let expected = run(plan_sql(&ctx, sql).await).await;
        let native = fuse_vortex_plans(plan_sql(&ctx, sql).await);
        let actual = run(Arc::clone(&native)).await;
        assert_ordered_typed_eq(&actual, &expected, sql);
        let agg = find_vortex_agg(&native).expect("native plan");
        assert!(metric(agg, DICT_SLICES_MATERIALIZED_METRIC) >= files.len());
        let reads = metric(agg, "byte_extrema_dict_reads");
        assert!(
            reads > 0 && reads < ROWS * files.len() / 50,
            "{reads} dictionary reads with {partitions} partitions"
        );
        drop((native, actual, expected));
        assert_eq!(pool.reserved(), 0);
    }
}
