use std::sync::Arc;
use std::sync::atomic::Ordering;

use arrow::array::{Array as _, Int32Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use bytes::Bytes;
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
use datafusion::physical_plan::{ExecutionPlan, ExecutionPlanProperties as _, collect};
use datafusion::prelude::{SessionConfig, SessionContext};
use object_store::memory::InMemory;
use object_store::path::Path as ObjPath;
use object_store::{ObjectStore, ObjectStoreExt as _};
use url::Url;
use vortex::array::IntoArray as _;
use vortex::array::arrays::{
    DictArray, PrimitiveArray, StructArray as VortexStructArray, VarBinViewArray,
};
use vortex::array::validity::Validity;
use vortex::arrow::ArrowSessionExt as _;
use vortex::dtype::FieldNames;
use vortex::file::WriteOptionsSessionExt as _;
use vortex::io::object_store::ObjectStoreWrite;
use vortex_datafusion::VortexFormat;

use super::{FusedDistinctRidersExec, ParallelScanProbe, attach_scan_probe};
use crate::fused::planner::fuse_vortex_plans;

fn plan_contains_fused_distinct(plan: &Arc<dyn ExecutionPlan>) -> bool {
    if (plan.as_ref() as &dyn std::any::Any)
        .downcast_ref::<FusedDistinctRidersExec>()
        .is_some()
    {
        return true;
    }
    plan.children()
        .iter()
        .any(|c| plan_contains_fused_distinct(c))
}

/// Writes 4 persisted Vortex files with dictionary-encoded `MobilePhoneModel`
/// (reversed dictionary coordinates on odd files so cross-worker equality must
/// resolve bytes across distinct dictionaries).
async fn write_cross_dict_hits_fixture(prefix: &str) -> Arc<dyn ObjectStore> {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let base_models: Vec<String> = (0..8)
        .map(|m| format!("model-{m:02}-front-coded"))
        .collect();
    let dict_len = base_models.len();

    for file_idx in 0..4usize {
        let reverse = file_idx % 2 == 1;
        let dict_vals: Vec<&str> = if reverse {
            base_models.iter().rev().map(String::as_str).collect()
        } else {
            base_models.iter().map(String::as_str).collect()
        };
        let code_for = |logical: usize| -> u32 {
            let idx = if reverse {
                dict_len - 1 - logical
            } else {
                logical
            };
            u32::try_from(idx).expect("code fits u32")
        };

        let mut phones = Vec::new();
        let mut model_codes = Vec::new();
        let mut user_ids = Vec::new();
        for phone in 0..4_i32 {
            for m in 0..dict_len {
                for r in 0..16_i64 {
                    phones.push(Some(phone));
                    model_codes.push(Some(code_for(m)));
                    user_ids.push(Some(r % i64::try_from(m + 2).expect("m")));
                }
            }
            // Include a NULL MobilePhoneModel group for each phone.
            phones.push(Some(phone));
            model_codes.push(None);
            user_ids.push(Some(999));
        }

        let len = phones.len();
        let struct_arr = VortexStructArray::try_new(
            FieldNames::from(["MobilePhone", "MobilePhoneModel", "UserID"]),
            vec![
                PrimitiveArray::from_option_iter(phones).into_array(),
                DictArray::try_new(
                    PrimitiveArray::from_option_iter(model_codes).into_array(),
                    VarBinViewArray::from_iter_str(dict_vals).into_array(),
                )
                .expect("dict")
                .into_array(),
                PrimitiveArray::from_option_iter(user_ids).into_array(),
            ],
            len,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();

        let path = ObjPath::from(format!("{prefix}/part-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .write(&mut writer, struct_arr.to_array_stream())
            .await
            .expect("write");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }
    store
}

fn make_hits_ctx(
    store: &Arc<dyn ObjectStore>,
    host: &str,
    prefix: &str,
    width: usize,
) -> (SessionContext, Arc<dyn MemoryPool>) {
    hits_ctx_with(store, (host, prefix), width, true, 128 * 1024 * 1024)
}

/// Registers the Vortex files under `memory://{host}/{prefix}/` as table
/// `hits` (`MobilePhone Int32`, `MobilePhoneModel Utf8`, `UserID Int64`,
/// every column `nullable` or none) on a `width`-partition session backed by
/// a `pool_bytes` greedy pool.
///
/// # Panics
///
/// Panics if the URL, runtime, or table registration fails.
fn hits_ctx_with(
    store: &Arc<dyn ObjectStore>,
    (host, prefix): (&str, &str),
    width: usize,
    nullable: bool,
    pool_bytes: usize,
) -> (SessionContext, Arc<dyn MemoryPool>) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_bytes));
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(
        &Url::parse(&format!("memory://{host}/")).expect("url"),
        Arc::clone(store),
    );
    let ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(width),
        runtime,
    );
    let schema = Arc::new(Schema::new(vec![
        Field::new("MobilePhone", DataType::Int32, nullable),
        Field::new("MobilePhoneModel", DataType::Utf8, nullable),
        Field::new("UserID", DataType::Int64, nullable),
    ]));
    let url = ListingTableUrl::parse(format!("memory://{host}/{prefix}/")).expect("table url");
    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let config = ListingTableConfig::new(url)
        .with_listing_options(ListingOptions::new(Arc::new(VortexFormat::new(vx_session))))
        .with_schema(schema);
    ctx.register_table(
        "hits",
        Arc::new(ListingTable::try_new(config).expect("table")),
    )
    .expect("register");
    (ctx, pool)
}

fn collect_3col(
    batches: Vec<arrow::record_batch::RecordBatch>,
) -> Vec<(Option<i32>, Option<String>, i64)> {
    let mut rows = Vec::new();
    for b in batches {
        let p = b
            .column(0)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("i32");
        let m = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("str");
        let c = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        for i in 0..b.num_rows() {
            rows.push((
                (!p.is_null(i)).then(|| p.value(i)),
                (!m.is_null(i)).then(|| m.value(i).to_owned()),
                c.value(i),
            ));
        }
    }
    rows.sort();
    rows
}

fn collect_4col(
    batches: Vec<arrow::record_batch::RecordBatch>,
) -> Vec<(Option<i32>, Option<String>, i64, i64)> {
    let mut rows = Vec::new();
    for b in batches {
        let p = b
            .column(0)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("i32");
        let m = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("str");
        let c1 = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let c2 = b
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        for i in 0..b.num_rows() {
            rows.push((
                (!p.is_null(i)).then(|| p.value(i)),
                (!m.is_null(i)).then(|| m.value(i).to_owned()),
                c1.value(i),
                c2.value(i),
            ));
        }
    }
    rows.sort();
    rows
}

/// P1-01: Equal logical values across reversed dictionary coordinates and
/// forced identical component hashes produce exact unfused results, with
/// positive fused-plan, dictionary-resolution, and collision-override evidence.
#[tokio::test]
async fn cross_worker_dict_equality_and_forced_hash_collision() {
    let store = write_cross_dict_hits_fixture("p1-01").await;
    let sql = r#"SELECT "MobilePhone", "MobilePhoneModel", COUNT(DISTINCT "UserID") AS u
                 FROM hits GROUP BY "MobilePhone", "MobilePhoneModel""#;

    let (ref_ctx, ref_pool) = make_hits_ctx(&store, "p101", "p1-01", 2);
    let unfused_plan = ref_ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let unfused = collect_3col(
        collect(unfused_plan, ref_ctx.task_ctx())
            .await
            .expect("ref"),
    );
    assert_eq!(ref_pool.reserved(), 0);

    // 1. Equal logical values with different dictionary coordinates across workers.
    let (eq_ctx, eq_pool) = make_hits_ctx(&store, "p101", "p1-01", 4);
    let eq_plan = fuse_vortex_plans(
        eq_ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    assert!(
        plan_contains_fused_distinct(&eq_plan),
        "expected FusedDistinctRidersExec in cross-worker equality plan"
    );
    let eq_probe = Arc::new(ParallelScanProbe::default());
    let eq_probed = attach_scan_probe(eq_plan, &eq_probe);
    let actual_eq = collect_3col(collect(eq_probed, eq_ctx.task_ctx()).await.expect("eq"));
    assert_eq!(actual_eq, unfused);
    assert!(eq_probe.composite_dictionary_rows.load(Ordering::Relaxed) > 0);
    assert_eq!(eq_probe.composite_fallback_rows.load(Ordering::Relaxed), 0);
    assert_eq!(eq_pool.reserved(), 0);

    // 2. Different logical values with identical forced hashes.
    let (coll_ctx, coll_pool) = make_hits_ctx(&store, "p101", "p1-01", 4);
    let coll_plan = fuse_vortex_plans(
        coll_ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    assert!(
        plan_contains_fused_distinct(&coll_plan),
        "expected FusedDistinctRidersExec in forced-collision plan"
    );
    let probe = Arc::new(ParallelScanProbe {
        forced_composite_hash: Some(0x1357_2468_ABCD_EF01),
        ..ParallelScanProbe::default()
    });
    let probed = attach_scan_probe(coll_plan, &probe);
    let actual_coll = collect_3col(collect(probed, coll_ctx.task_ctx()).await.expect("coll"));
    assert_eq!(actual_coll, unfused);
    assert!(probe.composite_dictionary_rows.load(Ordering::Relaxed) > 0);
    assert_eq!(probe.composite_fallback_rows.load(Ordering::Relaxed), 0);
    assert!(
        probe.forced_composite_hash_hits.load(Ordering::Relaxed) > 0,
        "forced hash collision override must engage during dictionary extraction"
    );
    assert_eq!(coll_pool.reserved(), 0);
}

/// Sealed persisted front-coded Vortex warehouse fixture matching the
/// production `FrontCodedDictCache` + `hot_file_scan` pipeline.
struct PersistedFrontCodedHitsFixture {
    _dir: tempfile::TempDir,
    warehouse: Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage>,
    schema: Arc<Schema>,
    tenant: wyrd_spec::DataTenantId,
    files: Vec<crate::hot_files::HotFileSource>,
}

fn build_persisted_hits_slice(
    schema: &Arc<Schema>,
    file_idx: usize,
    slice_idx: usize,
    rows: usize,
) -> RecordBatch {
    let mut phones = Vec::with_capacity(rows);
    let mut models: Vec<Option<String>> = Vec::with_capacity(rows);
    let mut uids = Vec::with_capacity(rows);
    for i in 0..rows {
        let phone = i32::try_from(i % 4).expect("phone");
        let model = if i % 17 == 0 {
            None
        } else {
            Some(format!(
                "https://models.example/f{file_idx}/s{slice_idx}/model-{:02}",
                i % 8
            ))
        };
        let uid = i64::try_from((i + file_idx * 7) % 11).expect("uid");
        phones.push(Some(phone));
        models.push(model);
        uids.push(Some(uid));
    }
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int32Array::from(phones)),
            Arc::new(StringArray::from(models)),
            Arc::new(Int64Array::from(uids)),
        ],
    )
    .expect("batch")
}

fn front_coded_hits_write_strategy(
    build_session: &vortex::session::VortexSession,
    rows_per_slice: usize,
) -> Arc<dyn vortex::layout::LayoutStrategy> {
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::file::WriteStrategyBuilder;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    WriteStrategyBuilder::from_session(build_session)
        .with_row_block_size(rows_per_slice)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(rows_per_slice)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: u32::try_from(rows_per_slice).expect("slice len fits u32"),
            },
            probe_len: rows_per_slice,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(rows_per_slice),
            sort_values: true,
            ..Default::default()
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(build_session)
                .with_compact()
                .exclude_zstd(),
        )
        .build()
}

async fn write_persisted_front_coded_hits_fixture() -> PersistedFrontCodedHitsFixture {
    const SLICES: usize = 2;
    const ROWS_PER_SLICE: usize = 512;
    const TOTAL_ROWS: usize = SLICES * ROWS_PER_SLICE;

    let schema = Arc::new(Schema::new(vec![
        Field::new("MobilePhone", DataType::Int32, true),
        Field::new("MobilePhoneModel", DataType::Utf8, true),
        Field::new("UserID", DataType::Int64, true),
    ]));
    let storage = crate::vortex::storage_schema(&schema);
    let build_session = crate::vortex_scan::oracle_vortex_session();
    let strategy = front_coded_hits_write_strategy(&build_session, ROWS_PER_SLICE);

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(crate::vortex::tests::ReadLog::default());
    let warehouse = crate::test_fixtures::logged_warehouse(dir.path(), &log);
    let tenant = *crate::test_fixtures::FIXTURE_TENANT;
    let mut files = Vec::new();

    for file_idx in 0..2usize {
        let mut v_batches = Vec::with_capacity(SLICES);
        let mut dtype_opt = None;
        for slice_idx in 0..SLICES {
            let batch = build_persisted_hits_slice(&schema, file_idx, slice_idx, ROWS_PER_SLICE);
            let arr = build_session
                .arrow()
                .from_arrow_record_batch(batch, &storage)
                .expect("arrow to vortex");
            if dtype_opt.is_none() {
                dtype_opt = Some(arr.dtype().clone());
            }
            v_batches.push(arr);
        }
        let mut sink = Vec::new();
        let mut writer = build_session
            .write_options()
            .include_nested_statistics()
            .with_strategy(strategy.clone())
            .writer(&mut sink, dtype_opt.expect("dtype"));
        for arr in v_batches {
            writer.push(arr).await.expect("push slice");
        }
        let _ = writer
            .finish_with_metadata(crate::test_fixtures::seal_segments(
                &schema,
                &format!("p1-04-front-coded-{file_idx}"),
                tenant,
            ))
            .await
            .expect("finish vortex");
        let file_bytes = Bytes::from(sink);
        let path_str = format!("warehouse/p1_04/part-{file_idx}.vortex");
        let size_bytes = file_bytes.len();
        warehouse
            .storage()
            .objects()
            .put(&ObjPath::from(path_str.as_str()), file_bytes.into())
            .await
            .expect("put file");
        files.push(crate::hot_files::HotFileSource {
            location: path_str,
            size_bytes,
            row_count: Some(u64::try_from(TOTAL_ROWS).expect("u64")),
            event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                crate::catalog::event_time::EventTimeBoundsDefect::Missing,
            ),
        });
    }
    PersistedFrontCodedHitsFixture {
        _dir: dir,
        warehouse,
        schema,
        tenant,
        files,
    }
}

async fn run_persisted_hits_sql(
    fixture: &PersistedFrontCodedHitsFixture,
    sql: &str,
    width: usize,
    fuse: bool,
    probe: Option<&Arc<ParallelScanProbe>>,
) -> (Arc<dyn ExecutionPlan>, Vec<RecordBatch>) {
    let mut opts = crate::resources::OracleSessionShape::for_test().config_options();
    opts.execution.target_partitions = width;
    let source = crate::vortex_scan::vortex_source_with_options(
        &crate::hot_files::HotObjects::Warehouse(Arc::clone(&fixture.warehouse)),
        fixture.tenant,
        &fixture.schema,
        true,
        None,
    );
    let base_scan = crate::hot_files::hot_file_scan(
        source,
        fixture.files.clone(),
        &crate::hot_files::HotObjects::Warehouse(Arc::clone(&fixture.warehouse)),
        &fixture.schema,
        None,
        &Arc::new(opts.clone()),
        None,
    )
    .expect("base scan");
    let scan_parts = base_scan.output_partitioning().partition_count().max(1);
    let df_ctx =
        SessionContext::new_with_config(SessionConfig::new().with_target_partitions(width));
    df_ctx
        .register_table(
            "hits",
            Arc::new(
                datafusion::datasource::MemTable::try_new(
                    Arc::clone(&fixture.schema),
                    vec![Vec::new(); scan_parts],
                )
                .expect("memtable"),
            ),
        )
        .expect("register");
    let raw_plan = df_ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let swapped = crate::test_fixtures::swap_leaf_scans_with_projection(
        raw_plan,
        &fixture.schema,
        &base_scan,
    );
    let filtered = datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new()
        .optimize(swapped, &opts)
        .expect("filter pushdown");
    let projected = datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
        .optimize(filtered, &opts)
        .expect("projection pushdown");
    let mut plan = if fuse {
        fuse_vortex_plans(projected)
    } else {
        projected
    };
    if let Some(p) = probe {
        plan = attach_scan_probe(plan, p);
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
    let grant = crate::attempt::ExecutionAttempt::new(tokio_util::sync::CancellationToken::new());
    crate::vortex_scan::bind_plan_attempt_context(
        plan.as_ref(),
        Some(grant.cancellation().clone()),
        Some(Arc::clone(&pool)),
    );
    let task_ctx = crate::attempt::bind_test_attempt(
        SessionConfig::new().with_target_partitions(width),
        Arc::clone(&pool),
        grant,
    );
    let batches = collect(Arc::clone(&plan), task_ctx).await.expect("collect");
    assert_eq!(pool.reserved(), 0, "pool must settle to 0 after query");
    (plan, batches)
}

/// Persisted front-coded fixture proving (1) ordinary composite grouping
/// reaches lazy front-coded backing, (2) overlapping grouping/DISTINCT selects
/// admitted general dictionary preparation without front-coded backing, (3)
/// direct multi-DISTINCT executes fused, and (4) single/multi-DISTINCT match
/// unfused parity across widths 1, 2, and 4 with zero pool retention.
///
/// # Panics
///
/// Panics if a query is not fused as described, differs from its unfused
/// result, or leaves pool memory reserved.
#[tokio::test]
async fn grouping_column_reused_as_distinct_argument() {
    let fixture = write_persisted_front_coded_hits_fixture().await;
    let control_sql = r#"SELECT "MobilePhone", "MobilePhoneModel", COUNT(DISTINCT "UserID")
                         FROM hits GROUP BY "MobilePhone", "MobilePhoneModel""#;
    let single_sql = r#"SELECT "MobilePhone", "MobilePhoneModel", COUNT(DISTINCT "MobilePhoneModel")
                        FROM hits GROUP BY "MobilePhone", "MobilePhoneModel""#;
    let multi_sql = r#"SELECT "MobilePhone", "MobilePhoneModel",
                              COUNT(DISTINCT "MobilePhoneModel"), COUNT(DISTINCT "UserID")
                       FROM hits GROUP BY "MobilePhone", "MobilePhoneModel""#;

    // 1. Control: ordinary composite grouping reaches lazy front-coded backing.
    //    It runs on cold caches: the unfused reference decodes the dictionaries
    //    into the file cache, and a resident decode is reused instead.
    let ctrl_probe = Arc::new(ParallelScanProbe::default());
    let (ctrl_plan, fused_ctrl) =
        run_persisted_hits_sql(&fixture, control_sql, 2, true, Some(&ctrl_probe)).await;
    let (_, ref_ctrl) = run_persisted_hits_sql(&fixture, control_sql, 2, false, None).await;
    assert!(plan_contains_fused_distinct(&ctrl_plan));
    assert_eq!(collect_3col(fused_ctrl), collect_3col(ref_ctrl));
    assert!(
        ctrl_probe
            .composite_front_coded_rows
            .load(Ordering::Relaxed)
            > 0,
        "ordinary composite grouping control must hit lazy front-coded backing"
    );

    // 2. Overlapping single-DISTINCT preserves unfused parity & null counts;
    //    direct multi-DISTINCT executes fused with admitted general dictionary
    //    preparation (never front-coded, never fallback) at widths 1, 2, and 4.
    for width in [1usize, 2, 4] {
        let (_, ref_single) =
            run_persisted_hits_sql(&fixture, single_sql, width, false, None).await;
        let (_, fused_single) =
            run_persisted_hits_sql(&fixture, single_sql, width, true, None).await;
        let actual_single = collect_3col(fused_single);
        assert_eq!(actual_single, collect_3col(ref_single));
        assert!(
            actual_single
                .iter()
                .any(|(_, model, cnt)| model.is_none() && *cnt == 0)
        );
        for (_, model, cnt) in &actual_single {
            assert_eq!(*cnt, i64::from(model.is_some()));
        }

        let (_, ref_multi) = run_persisted_hits_sql(&fixture, multi_sql, width, false, None).await;
        let multi_probe = Arc::new(ParallelScanProbe::default());
        let (multi_plan, fused_multi) =
            run_persisted_hits_sql(&fixture, multi_sql, width, true, Some(&multi_probe)).await;
        assert!(plan_contains_fused_distinct(&multi_plan));
        assert_eq!(
            multi_probe
                .composite_front_coded_rows
                .load(Ordering::Relaxed),
            0
        );
        assert!(
            multi_probe
                .composite_dictionary_rows
                .load(Ordering::Relaxed)
                > 0
        );
        assert_eq!(
            multi_probe.composite_fallback_rows.load(Ordering::Relaxed),
            0
        );
        let actual_multi = collect_4col(fused_multi);
        assert_eq!(actual_multi, collect_4col(ref_multi));
        assert!(
            actual_multi
                .iter()
                .any(|(_, model, cnt, _)| model.is_none() && *cnt == 0)
        );
        for (_, model, model_cnt, _) in &actual_multi {
            assert_eq!(*model_cnt, i64::from(model.is_some()));
        }
    }
}

/// `(k, s code, uid)` columns of one mixed integer + dictionary group chunk.
type MixedCols = (Vec<Option<i16>>, Vec<Option<u32>>, Vec<Option<i64>>);

/// Test result whose failure is any error.
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// One `(k, s, COUNT(DISTINCT uid))` output row with SQL `NULL` preserved.
type MixedRow = (Option<i16>, Option<String>, i64);

/// Builds a Vortex `(k Int16, s Dict<Utf8> over words, uid Int64)` chunk
/// and its Arrow twin from `cols`.
///
/// # Errors
///
/// Propagates a column, struct, or batch construction failure.
fn mixed_dict_chunk(
    words: [&str; 3],
    cols: MixedCols,
) -> TestResult<(vortex::array::ArrayRef, RecordBatch)> {
    let (k, codes, uid) = cols;
    let dict = DictArray::try_new(
        PrimitiveArray::from_option_iter(codes.clone()).into_array(),
        VarBinViewArray::from_iter_str(words).into_array(),
    )?;
    let fields = vec![
        PrimitiveArray::from_option_iter(k.clone()).into_array(),
        dict.into_array(),
        PrimitiveArray::from_option_iter(uid.clone()).into_array(),
    ];
    let names = FieldNames::from(["k", "s", "uid"]);
    let st = VortexStructArray::try_new(names, fields, k.len(), Validity::NonNullable)?;
    let word = |c: u32| words.get(usize::try_from(c).ok()?).copied();
    let s: StringArray = codes.iter().map(|c| c.and_then(word)).collect();
    let rb = RecordBatch::try_from_iter_with_nullable([
        ("k", Arc::new(arrow::array::Int16Array::from(k)) as _, true),
        ("s", Arc::new(s) as arrow::array::ArrayRef, true),
        ("uid", Arc::new(Int64Array::from(uid)) as _, true),
    ])?;
    Ok((st.into_array(), rb))
}

/// Builds `rows` mixed columns whose `(k, s)` groups repeat in runs of `run`
/// rows across tile boundaries, with NULL keys, codes, and arguments.
///
/// # Panics
///
/// Panics if `run` is zero.
fn mixed_cols(rows: i16, run: i16) -> MixedCols {
    let k = (0..rows).map(|i| (i % 13 != 5).then_some(i / run % 2 - 1));
    let codes = (0..rows).map(|i| (i % 10 != 7).then(|| u32::from((i / run % 3).unsigned_abs())));
    let uid = (0..rows).map(|i| (i % 9 != 2).then(|| i64::from(i / 2 % 50) - 25));
    (k.collect(), codes.collect(), uid.collect())
}

/// Returns the canonical `(k, s value, uid)` image of every row of `cols`
/// over `words`, so equal values under different codes compare equal.
fn mixed_images<'w>(
    words: [&'w str; 3],
    cols: &MixedCols,
) -> Vec<(Option<i16>, Option<&'w str>, Option<i64>)> {
    let word = |c: &u32| words.get(usize::try_from(*c).ok()?).copied();
    let (k, codes, uid) = cols;
    let rows = k.iter().zip(codes).zip(uid);
    rows.map(|((k, c), u)| (*k, c.as_ref().and_then(word), *u))
        .collect()
}

/// Collects sorted typed rows from `batches`, keeping SQL `NULL` distinct
/// from empty text.
///
/// # Errors
///
/// Returns a downcast error when the columns are not `Int16`, `Utf8`, and
/// `Int64`.
///
/// # Panics
///
/// Panics if a batch has fewer than three columns.
fn collect_mixed_rows(batches: &[RecordBatch]) -> TestResult<Vec<MixedRow>> {
    use datafusion::common::cast::{as_int16_array, as_int64_array, as_string_array};
    let mut rows = Vec::new();
    for b in batches {
        let k = as_int16_array(b.column(0))?;
        let s = as_string_array(b.column(1))?;
        let n = as_int64_array(b.column(2))?;
        let typed = k.iter().zip(s.iter()).zip(n.values());
        rows.extend(typed.map(|((k, s), &n)| (k, s.map(str::to_owned), n)));
    }
    rows.sort();
    Ok(rows)
}

/// Ingests `chunks` on one worker through the Vortex prepared path (with an
/// optional forced routing hash) or the Arrow generic path, then merges;
/// returns the merged batch, typed pair rows, typed pair pushes, and the
/// pushes of the specialized integer-argument loops: the single-dictionary
/// loop for a lone dictionary group, the integer + dictionary group loop for
/// an integer group followed by a dictionary group.
///
/// # Errors
///
/// Propagates a worker, ingest, or merge failure.
///
/// # Panics
///
/// Panics if forced routing hits disagree with `forced` or the pool does
/// not settle.
async fn run_mixed_engine(
    layout: &Arc<super::super::plan::DistinctEngineLayout>,
    chunks: &[(vortex::array::ArrayRef, RecordBatch)],
    vortex_path: bool,
    forced: Option<u64>,
) -> TestResult<(RecordBatch, usize, usize, usize)> {
    use vortex::array::VortexSessionExecute as _;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut w = super::super::ingest::EngineIngestWorker::try_new(
        Arc::clone(layout),
        0,
        16,
        3_000,
        1,
        &pool,
        cancel.clone(),
    )?;
    w.set_forced_composite_hash(forced);
    for (st, rb) in chunks {
        if vortex_path {
            let mut ctx = session.create_execution_ctx();
            w.consume_vortex_chunk(st.clone(), &mut ctx)?;
        } else {
            w.consume_arrow_batch(rb)?;
        }
    }
    let typed = (w.dict_pair_rows, w.typed_pair_pushes, w.dict_int_pushes);
    let res = w.finish()?;
    assert_eq!(res.forced_composite_hash_hits > 0, forced.is_some());
    let merge = super::super::merge::execute_engine_merge;
    let pool_m = Arc::clone(&pool);
    let (b, out_res) = merge(Arc::clone(layout), vec![res], 1, pool_m, cancel, None).await?;
    drop(out_res);
    assert_eq!(pool.reserved(), 0);
    Ok((b, typed.0, typed.1, typed.2))
}

/// Returns the `GROUP BY k, s` `COUNT(DISTINCT uid)` engine layout with `k`
/// typed `k_type`, or `GROUP BY s` alone when `k_type` is `None`.
///
/// # Errors
///
/// Propagates a layout compilation failure.
fn mixed_layout(
    k_type: Option<DataType>,
) -> TestResult<Arc<super::super::plan::DistinctEngineLayout>> {
    use super::super::spec::{DistinctColSpec, DistinctValKind, FusedDistinctSpec};
    let k = k_type.map(|t| (0, t));
    let spec = FusedDistinctSpec {
        group_cols: k.into_iter().chain([(1, DataType::Utf8)]).collect(),
        distincts: vec![DistinctColSpec {
            col_idx: 2,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: crate::fused::spec::AggregateOutputMode::Single,
    };
    let layout = super::super::plan::DistinctEngineLayout::try_new(&spec, None, false)?;
    Ok(Arc::new(layout))
}

/// Mixed `Int16` + dictionary group keys ingest through the typed pair tile
/// with no generic extraction and match generic Arrow ingest exactly across
/// changing dictionaries, one value under two codes, NULL keys and
/// arguments, cross-tile runs, and forced routing collisions, pushing one
/// pair per run of equal canonical row images.
///
/// # Errors
///
/// Propagates a fixture, ingest, or merge failure.
///
/// # Panics
///
/// Panics if typed ingest disagrees with generic ingest or the canonical
/// run count, or the fixture lacks NULL keys, NULL text, or empty text.
#[tokio::test]
async fn mixed_int_dict_group_pairs_match_generic_ingest() -> TestResult {
    let layout = mixed_layout(Some(DataType::Int16))?;
    let specs = [
        (["alpha", "", "alpha"], mixed_cols(1_500, 4)),
        (["beta", "alpha", ""], mixed_cols(2_100, 700)),
    ];
    let images: Vec<_> = specs
        .iter()
        .flat_map(|(w, c)| mixed_images(*w, c))
        .collect();
    let runs = 1 + images.windows(2).filter(|p| p[0] != p[1]).count();
    let mut chunks = Vec::new();
    for (words, cols) in specs {
        chunks.push(mixed_dict_chunk(words, cols)?);
    }
    let (generic, rows, pushes, _) = run_mixed_engine(&layout, &chunks, false, None).await?;
    assert_eq!((rows, pushes), (0, 0));
    let rows = collect_mixed_rows(&[generic])?;
    for forced in [None, Some(0xDEAD_BEEF)] {
        let typed = run_mixed_engine(&layout, &chunks, true, forced).await?;
        assert_eq!((typed.1, typed.2), (3_600, runs));
        assert_eq!(collect_mixed_rows(&[typed.0])?, rows);
    }
    assert!(rows.iter().any(|r| r.0.is_none()));
    assert!(rows.iter().any(|r| r.1.is_none()));
    assert!(rows.iter().any(|r| r.1.as_deref() == Some("")));
    Ok(())
}

/// Equal `(k, s, uid)` images through the integer + dictionary group loop,
/// and equal `(s, uid)` images through the single-dictionary
/// integer-argument loop, push once however their
/// dictionary codes differ: codes alternating between two entries of one
/// value within and across tiles, then the value under another code in a
/// later chunk's dictionary, all extend one retained run.
///
/// # Errors
///
/// Propagates a fixture, ingest, or merge failure.
///
/// # Panics
///
/// Panics if the run pushes more than once or the merged row differs.
#[tokio::test]
async fn typed_pair_equal_values_under_alternating_codes_push_once() -> TestResult {
    let alternating: MixedCols = (
        vec![Some(7); 2_500],
        (0..2_500).map(|i| Some(i % 2 * 2)).collect(),
        vec![Some(42); 2_500],
    );
    let shifted = (vec![Some(7); 600], vec![Some(1); 600], vec![Some(42); 600]);
    let chunks = [
        mixed_dict_chunk(["a", "b", "a"], alternating)?,
        mixed_dict_chunk(["c", "a", "b"], shifted)?,
    ];
    let (batch, typed_rows, pushes, dict_int) =
        run_mixed_engine(&mixed_layout(Some(DataType::Int16))?, &chunks, true, None).await?;
    assert_eq!((typed_rows, pushes, dict_int), (3_100, 1, 1));
    let rows = collect_mixed_rows(&[batch])?;
    assert_eq!(rows, vec![(Some(7), Some("a".to_owned()), 1)]);
    let (batch, typed_rows, pushes, dict_int) =
        run_mixed_engine(&mixed_layout(None)?, &chunks, true, None).await?;
    assert_eq!((typed_rows, pushes, dict_int), (3_100, 1, 1));
    let rows = super::owner_reuse_and_riders::collect_q11_or_text_rows(vec![batch]);
    assert_eq!(rows, [["a", "1"]]);

    // Both singleton directions (1 -> 600 and 600 -> 1) under shifted codes
    // retain canonical identity and push once for both layouts.
    let single: MixedCols = (vec![Some(7)], vec![Some(0)], vec![Some(42)]);
    let shifted600 = (vec![Some(7); 600], vec![Some(1); 600], vec![Some(42); 600]);
    for forward in [true, false] {
        let chunks = if forward {
            [
                mixed_dict_chunk(["a", "x", "y"], single.clone())?,
                mixed_dict_chunk(["c", "a", "b"], shifted600.clone())?,
            ]
        } else {
            [
                mixed_dict_chunk(["c", "a", "b"], shifted600.clone())?,
                mixed_dict_chunk(["a", "x", "y"], single.clone())?,
            ]
        };
        let (batch, typed_rows, pushes, dict_int) =
            run_mixed_engine(&mixed_layout(Some(DataType::Int16))?, &chunks, true, None).await?;
        assert_eq!((typed_rows, pushes, dict_int), (601, 1, 1), "{forward}");
        assert_eq!(
            collect_mixed_rows(&[batch])?,
            vec![(Some(7), Some("a".to_owned()), 1)]
        );
        let (batch, typed_rows, pushes, dict_int) =
            run_mixed_engine(&mixed_layout(None)?, &chunks, true, None).await?;
        assert_eq!((typed_rows, pushes, dict_int), (601, 1, 1), "{forward}");
        let rows = super::owner_reuse_and_riders::collect_q11_or_text_rows(vec![batch]);
        assert_eq!(rows, [["a", "1"]]);
    }
    Ok(())
}

/// Builds `rows` all-valid mixed columns whose `(k, s)` groups repeat in
/// runs of `run` rows across tile boundaries over codes `0..3`, with each
/// `uid` repeated on three adjacent rows and across groups.
///
/// # Panics
///
/// Panics if `run` is zero.
fn dense_mixed_cols(rows: i16, run: i16) -> MixedCols {
    let k = (0..rows).map(|i| Some(i / run % 2 - 1));
    let codes = (0..rows).map(|i| Some(u32::from((i / run % 3).unsigned_abs())));
    let uid = (0..rows).map(|i| Some(i64::from(i / 3 % 40)));
    (k.collect(), codes.collect(), uid.collect())
}

/// Q11's `(Int16 k, dict s, Int64 uid)` all-valid tiles push through the
/// integer + dictionary group loop, one pair per run of equal canonical
/// images across tiles, chunks, dictionary changes, and switches to and from
/// nullable tiles, and match generic ingest exactly with duplicate UserIDs,
/// one value under two codes, NULL combinations, and forced routing
/// collisions.
///
/// # Errors
///
/// Propagates a fixture, ingest, or merge failure.
///
/// # Panics
///
/// Panics if typed ingest disagrees with generic ingest, the canonical run
/// count, or the specialized push count, or the fixture lacks NULL keys.
#[tokio::test]
async fn int_dict_int_pairs_specialize_all_valid_tiles_and_match_generic() -> TestResult {
    let layout = mixed_layout(Some(DataType::Int16))?;
    let dense_a = (["alpha", "", "alpha"], dense_mixed_cols(2_500, 600));
    let nullable = (["beta", "alpha", ""], mixed_cols(1_500, 4));
    let dense_c = (["", "beta", "alpha"], dense_mixed_cols(1_200, 700));
    for (specs, all_valid) in [
        (vec![dense_a.clone(), dense_c.clone()], true),
        (vec![dense_a, nullable, dense_c], false),
    ] {
        let images: Vec<_> = specs
            .iter()
            .flat_map(|(w, c)| mixed_images(*w, c))
            .collect();
        let runs = 1 + images.windows(2).filter(|p| p[0] != p[1]).count();
        let mut chunks = Vec::new();
        for (words, cols) in specs {
            chunks.push(mixed_dict_chunk(words, cols)?);
        }
        let rows = collect_mixed_rows(&[run_mixed_engine(&layout, &chunks, false, None).await?.0])?;
        assert_eq!(
            rows.iter().any(|r| r.0.is_none()),
            !all_valid,
            "NULL keys only with the nullable chunk"
        );
        for forced in [None, Some(0xDEAD_BEEF)] {
            let (batch, typed_rows, pushes, int_dict_int) =
                run_mixed_engine(&layout, &chunks, true, forced).await?;
            assert_eq!(
                (typed_rows, pushes),
                (images.len(), runs),
                "forced={forced:?}"
            );
            if all_valid {
                assert_eq!(int_dict_int, runs, "every all-valid tile specializes");
            } else {
                assert!(
                    0 < int_dict_int && int_dict_int < pushes,
                    "nullable tiles stay generic: {int_dict_int}"
                );
            }
            assert_eq!(collect_mixed_rows(&[batch])?, rows, "forced={forced:?}");
        }
    }
    Ok(())
}

/// Q13's `GROUP BY s` layout keeps its single-dictionary loop: its pushes
/// match the canonical runs and generic ingest over the same all-valid
/// chunks the integer + dictionary group loop specializes under Q11.
///
/// # Errors
///
/// Propagates a fixture, ingest, or merge failure.
///
/// # Panics
///
/// Panics if typed ingest disagrees with generic ingest or the loop does
/// not push every pair.
#[tokio::test]
async fn dict_int_pairs_keep_single_dictionary_loop_without_int_group() -> TestResult {
    let layout = mixed_layout(None)?;
    let chunk = mixed_dict_chunk(["alpha", "", "alpha"], dense_mixed_cols(2_500, 600))?;
    let generic = run_mixed_engine(&layout, std::slice::from_ref(&chunk), false, None).await?;
    let typed = run_mixed_engine(&layout, &[chunk], true, None).await?;
    assert_eq!((typed.1, typed.2 > 0), (2_500, true));
    assert_eq!(
        typed.3, typed.2,
        "every pair comes from the single-dictionary loop"
    );
    let rows = super::owner_reuse_and_riders::collect_q11_or_text_rows(vec![typed.0]);
    assert_eq!(
        rows,
        super::owner_reuse_and_riders::collect_q11_or_text_rows(vec![generic.0])
    );
    Ok(())
}

/// Builds the Vortex `(k Int32, s Dict<Utf8> over words, uid Int64)` chunk
/// for `cols`, with `k` scaled past the `Int16` range, filtered by Q11's
/// `s <> ''` the way the scan hands filtered chunks to the worker, and its
/// filtered Arrow twin.
///
/// # Errors
///
/// Propagates a column, struct, filter, or batch construction failure.
fn q11_int32_filtered_chunk(
    words: [&str; 3],
    (k, codes, uid): MixedCols,
) -> TestResult<(vortex::array::ArrayRef, RecordBatch)> {
    let k: Vec<Option<i32>> = k.iter().map(|v| v.map(|v| i32::from(v) * 70_000)).collect();
    let word = |c: &Option<u32>| words.get(usize::try_from((*c)?).ok()?).copied();
    let keep: Vec<bool> = codes
        .iter()
        .map(|c| word(c).is_some_and(|w| !w.is_empty()))
        .collect();
    let dict = DictArray::try_new(
        PrimitiveArray::from_option_iter(codes.clone()).into_array(),
        VarBinViewArray::from_iter_str(words).into_array(),
    )?;
    let fields = vec![
        PrimitiveArray::from_option_iter(k.clone()).into_array(),
        dict.into_array(),
        PrimitiveArray::from_option_iter(uid.clone()).into_array(),
    ];
    let names = FieldNames::from(["k", "s", "uid"]);
    let st = VortexStructArray::try_new(names, fields, k.len(), Validity::NonNullable)?;
    let st = st
        .into_array()
        .filter(vortex::mask::Mask::from_iter(keep.iter().copied()))?;
    let s: StringArray = codes.iter().map(word).collect();
    let rb = RecordBatch::try_from_iter_with_nullable([
        (
            "k",
            Arc::new(Int32Array::from(k)) as arrow::array::ArrayRef,
            true,
        ),
        ("s", Arc::new(s) as _, true),
        ("uid", Arc::new(Int64Array::from(uid)) as _, true),
    ])?;
    let rb = arrow::compute::filter_record_batch(&rb, &arrow::array::BooleanArray::from(keep))?;
    Ok((st, rb))
}

/// ClickBench Q11's filtered shape, `GROUP BY k Int32, s Dict` with
/// `COUNT(DISTINCT uid Int64)` over chunks filtered by `s <> ''` across a
/// dictionary change, pushes every pair through the integer + dictionary
/// group loop (the single-dictionary loop never binds with an integer group)
/// and matches generic ingest exactly, with and without forced routing
/// collisions.
///
/// # Errors
///
/// Propagates a fixture, ingest, or merge failure.
///
/// # Panics
///
/// Panics if the filter keeps every row, a filtered row skips typed ingest,
/// a push bypasses the specialized loop, or typed ingest disagrees with
/// generic ingest.
#[tokio::test]
async fn q11_filtered_int32_pairs_specialize_and_match_generic() -> TestResult {
    let layout = mixed_layout(Some(DataType::Int32))?;
    let chunks = [
        q11_int32_filtered_chunk(["alpha", "", "alpha"], dense_mixed_cols(2_500, 600))?,
        q11_int32_filtered_chunk(["", "beta", "alpha"], dense_mixed_cols(1_200, 700))?,
    ];
    let kept: usize = chunks.iter().map(|(_, rb)| rb.num_rows()).sum();
    assert!(
        0 < kept && kept < 3_700,
        "the filter drops empty models: {kept}"
    );
    let sorted = |b| {
        let mut rows = super::owner_reuse_and_riders::collect_q11_or_text_rows(vec![b]);
        rows.sort();
        rows
    };
    let generic = sorted(run_mixed_engine(&layout, &chunks, false, None).await?.0);
    for forced in [None, Some(0xDEAD_BEEF)] {
        let (batch, typed_rows, pushes, int_dict_int) =
            run_mixed_engine(&layout, &chunks, true, forced).await?;
        assert_eq!(
            typed_rows, kept,
            "forced={forced:?}: every kept row is typed"
        );
        assert!(0 < pushes, "forced={forced:?}: pairs pushed");
        assert_eq!(
            int_dict_int, pushes,
            "forced={forced:?}: every push specializes"
        );
        assert_eq!(sorted(batch), generic, "forced={forced:?}");
    }
    Ok(())
}

/// Writes Q11-shaped non-null files of `sizes` rows under `prefix`: phone
/// `0` takes a third of the rows (skew), models include `""`, and users
/// repeat within each group.
///
/// # Errors
///
/// Propagates a batch, conversion, or write failure.
async fn write_non_null_q11_files(prefix: &str, sizes: &[i64]) -> TestResult<Arc<dyn ObjectStore>> {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("MobilePhone", DataType::Int32, false),
        Field::new("MobilePhoneModel", DataType::Utf8, false),
        Field::new("UserID", DataType::Int64, false),
    ]));
    let models = ["", "iPhone", "Galaxy", "Pixel", "Galaxy S"];
    let mut start = 0_i64;
    for (idx, &n) in sizes.iter().enumerate() {
        let rows = start..start + n;
        start += n;
        let phones = rows
            .clone()
            .map(|i| i32::try_from(if i % 3 == 0 { 0 } else { i % 6 }));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(phones.collect::<Result<Vec<_>, _>>()?)),
                Arc::new(StringArray::from_iter_values(
                    rows.clone()
                        .map(|i| models[usize::try_from((i / 3) % 5).unwrap_or(0)]),
                )),
                Arc::new(Int64Array::from_iter_values(
                    rows.map(|i| (i * 7_919) % 2_111),
                )),
            ],
        )?;
        let array = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &schema)?;
        let mut buf = Vec::new();
        session
            .write_options()
            .write(&mut buf, array.to_array_stream())
            .await?;
        let path = ObjPath::from(format!("{prefix}/part-{idx}.vortex"));
        store.put(&path, Bytes::from(buf).into()).await?;
    }
    Ok(store)
}

/// ClickBench Q11 as written (`ORDER BY u DESC LIMIT 10`) over proven
/// non-null skewed files plans the fused distinct operator with identity
/// pairs and returns DataFusion's rows across one and four workers, with and
/// without a forced composite hash collision; a pool too small for the pair
/// tables refuses the query, and every pool drains to zero.
///
/// # Errors
///
/// Propagates a fixture, planning, or execution failure.
///
/// # Panics
///
/// Panics if the plan is not fused, rows diverge, the collision never
/// engages, the tight pool does not refuse, or memory stays reserved.
#[tokio::test]
async fn q11_identity_pairs_match_datafusion_under_collisions_and_refuse() -> TestResult {
    let store = write_non_null_q11_files("q11-id", &[12_000, 6_000, 600]).await?;
    let sql = r#"SELECT "MobilePhone", "MobilePhoneModel", COUNT(DISTINCT "UserID") AS u
                 FROM hits WHERE "MobilePhoneModel" <> '' GROUP BY "MobilePhone",
                 "MobilePhoneModel" ORDER BY u DESC, "MobilePhone", "MobilePhoneModel" LIMIT 10"#;
    let hits = |width, pool| hits_ctx_with(&store, ("q11id", "q11-id"), width, false, pool);
    let (ref_ctx, ref_pool) = hits(2, 128 << 20);
    let reference = ref_ctx.sql(sql).await?.collect().await?;
    let want = arrow::util::pretty::pretty_format_batches(&reference)?.to_string();
    assert_eq!(ref_pool.reserved(), 0);
    let rep_before = crate::engine::probe::q11_pair_kernel_blocks(false);
    for (width, forced) in [(1, None), (4, None), (4, Some(0x1357_2468_ABCD_EF01))] {
        let (ctx, pool) = hits(width, 128 << 20);
        let plan = fuse_vortex_plans(ctx.sql(sql).await?.create_physical_plan().await?);
        assert!(plan_contains_fused_distinct(&plan), "width={width}");
        let probe = Arc::new(ParallelScanProbe {
            forced_composite_hash: forced,
            ..ParallelScanProbe::default()
        });
        let got = collect(attach_scan_probe(plan, &probe), ctx.task_ctx()).await?;
        let got = arrow::util::pretty::pretty_format_batches(&got)?.to_string();
        assert_eq!(got, want, "width={width} forced={forced:?}");
        let hits = probe.forced_composite_hash_hits.load(Ordering::Relaxed);
        assert_eq!(hits > 0, forced.is_some(), "width={width}");
        assert_eq!(pool.reserved(), 0);
    }
    assert!(
        crate::engine::probe::q11_pair_kernel_blocks(false) > rep_before,
        "Q11 identity pairs must execute PairRep kernel"
    );
    let (ctx, pool) = hits(4, 16 << 10);
    let plan = fuse_vortex_plans(ctx.sql(sql).await?.create_physical_plan().await?);
    let refused = collect(plan, ctx.task_ctx()).await;
    assert!(
        matches!(
            refused,
            Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
        ),
        "tight pool must refuse: {refused:?}"
    );
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Captured per-event route counts from `distinct_tile_work`.
type CapturedTileWork = (Option<&'static str>, [u64; 5]);

/// Span-name table and per-thread active span stack for [`TileWorkCapture`].
type SpanTable = (
    Vec<&'static str>,
    std::collections::HashMap<std::thread::ThreadId, Vec<usize>>,
);

/// Zero-dep tracing subscriber capturing `distinct_tile_work` summaries paired
/// with the active thread's span name.
#[derive(Default)]
struct TileWorkCapture {
    spans: std::sync::Mutex<SpanTable>,
    events: std::sync::Mutex<Vec<CapturedTileWork>>,
}

impl TileWorkCapture {
    /// Returns captured `(span_name, [global_int, grouped_int, dict_pair, generic, sep_riders])`.
    fn take(&self) -> Vec<CapturedTileWork> {
        std::mem::take(
            &mut *self
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

impl tracing::Subscriber for TileWorkCapture {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        meta.target() == "bifrost_execution::distinct_tile_work" || meta.is_span()
    }
    fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let mut s = self
            .spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        s.0.push(attrs.metadata().name());
        tracing::span::Id::from_u64(s.0.len() as u64)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, id: &tracing::span::Id) {
        let idx = usize::try_from(id.into_u64() - 1).expect("span id");
        self.spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
            .entry(std::thread::current().id())
            .or_default()
            .push(idx);
    }
    fn exit(&self, _: &tracing::span::Id) {
        let mut s = self
            .spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(stack) = s.1.get_mut(&std::thread::current().id()) {
            let _ = stack.pop();
        }
    }
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields([u64; 5]);
        impl tracing::field::Visit for Fields {
            fn record_u64(&mut self, f: &tracing::field::Field, v: u64) {
                match f.name() {
                    "global_integer_rows" => self.0[0] = v,
                    "grouped_integer_rows" => self.0[1] = v,
                    "dictionary_pair_rows" => self.0[2] = v,
                    "generic_rows" => self.0[3] = v,
                    "separated_rider_rows" => self.0[4] = v,
                    _ => {}
                }
            }
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }
        if event.metadata().target() != "bifrost_execution::distinct_tile_work" {
            return;
        }
        let mut f = Fields([0; 5]);
        event.record(&mut f);
        let span = {
            let st = self
                .spans
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.1.get(&std::thread::current().id())
                .and_then(|stack| stack.last().and_then(|&i| st.0.get(i).copied()))
        };
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((span, f.0));
    }
}

/// Runs the integer-grouped prepared Vortex tile fixture (separated riders
/// enabled) through [`super::EngineIngestWorker`] with zero leaked memory.
///
/// # Panics
///
/// Panics if fixture setup, ingestion, finish, or memory settlement fails.
fn run_tile_work_fixture(worker_idx: usize) -> (usize, bool) {
    use vortex::array::VortexSessionExecute as _;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let vx = vortex::session::VortexSession::empty();
    let mut ctx = vx.create_execution_ctx();
    let (arr, _) = super::build_and_verify_prepared_struct_fixture();
    let mut spec = super::make_prepared_tile_distinct_spec();
    spec.group_cols = vec![(1, DataType::Int64)];
    spec.distincts[0] = super::DistinctColSpec {
        col_idx: 0,
        data_type: DataType::Utf8,
        val_kind: super::DistinctValKind::Bytes,
    };
    let layout = Arc::new(
        super::DistinctEngineLayout::try_new_with_rider_mode(&spec, None, true, true).expect("lay"),
    );
    let tok = tokio_util::sync::CancellationToken::new();
    let mut w = super::EngineIngestWorker::try_new(layout, worker_idx, 16, 1_500, 1, &pool, tok)
        .expect("w");
    w.consume_vortex_chunk(arr.into_array(), &mut ctx)
        .expect("chunk");
    let res = w.finish().expect("finish");
    let out = (res.input_rows, res.group_riders.is_some());
    drop(res);
    assert_eq!(pool.reserved(), 0);
    out
}

/// Work diagnostics off emits zero `distinct_tile_work` events.
///
/// # Panics
///
/// Panics if any summary event is emitted while diagnostics are disabled.
#[test]
fn distinct_tile_work_disabled_emits_no_summary() {
    let _off = crate::diagnostics::lock_work_diagnostics_off_for_test();
    let cap = Arc::new(TileWorkCapture::default());
    tracing::subscriber::with_default(Arc::clone(&cap), || {
        let _ = run_tile_work_fixture(0);
    });
    assert!(cap.take().is_empty());
}

/// Work diagnostics on asserts individual route counts, separated riders, and
/// thread-keyed span attribution across `req_a` and `req_b`.
///
/// # Panics
///
/// Panics if route counts diverge, riders are absent/double-counted, or spans mix.
#[tokio::test]
async fn distinct_tile_work_conserves_routes_and_separates_riders() {
    let _on = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let cap = Arc::new(TileWorkCapture::default());
    tracing::subscriber::with_default(Arc::clone(&cap), || {
        for (idx, span) in [
            (0, tracing::info_span!("req_a")),
            (1, tracing::info_span!("req_b")),
        ] {
            let (rows, has_riders) = span.in_scope(|| run_tile_work_fixture(idx));
            assert!(has_riders && rows == 1_500);
        }
    });
    let events = cap.take();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, Some("req_a"));
    assert_eq!(events[1].0, Some("req_b"));
    for (_, [gi, gr, dp, ge, sr]) in events {
        assert_eq!((gi, gr, dp, ge, sr), (0, 0, 1_500, 0, 1_500));
    }
}

/// Multi-file Vortex parity covering repeated pairs across files, NULL groups
/// and arguments, low/high cardinality, mixed `SUM`/`AVG`/`COUNT(*)` riders
/// across widths 1 and 4, and tight-pool refusal.
///
/// # Panics
///
/// Panics if fused output diverges from DataFusion or reservations leak.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn distinct_multi_file_nulls_cardinality_and_refusal_match_datafusion() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("val", DataType::Int64, true),
    ]));
    for f in 0_usize..3 {
        let rows = 600_usize;
        let grp = StringArray::from_iter((0..rows).map(|i| match i % 7 {
            0 => None,
            1..=3 => Some(format!("low_{}", i % 2)),
            _ => Some(format!("hi_{}", (i + f) % 90)),
        }));
        let uid = Int64Array::from_iter(
            (0..rows)
                .map(|i| (i % 11 != 0).then_some(i64::try_from((i + f * 3) % 25).unwrap_or(0))),
        );
        let val = Int64Array::from_iter(
            (0..rows).map(|i| (i % 13 != 0).then_some(i64::try_from((i % 17) + 1).unwrap_or(0))),
        );
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(grp), Arc::new(uid), Arc::new(val)],
        )
        .expect("batch");
        super::write_vortex_batch_to_store(&store, &session, &format!("mf/p-{f}.vortex"), &batch)
            .await;
    }
    let sql = "SELECT grp, COUNT(DISTINCT uid) AS d, SUM(val) AS s, AVG(val) AS a, COUNT(*) AS c \
               FROM t GROUP BY grp ORDER BY grp ASC NULLS LAST";
    let (u1, u2) = ("memory://mf/", "memory://mf/mf/");
    let mk = |w, p| {
        let (st, se, sc) = (Arc::clone(&store), &session, Arc::clone(&schema));
        super::make_vortex_listing_ctx(st, se, sc, u1, u2, w, p)
    };
    for width in [1_usize, 4] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let _ = super::assert_sql_parity(&mk(width, Arc::clone(&pool)), sql, true).await;
        assert_eq!(pool.reserved(), 0);
    }
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 10));
    let ctx = mk(2, Arc::clone(&tight));
    let base = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await;
    let err = collect(fuse_vortex_plans(base.expect("plan")), ctx.task_ctx()).await;
    assert!(
        matches!(
            err,
            Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
        ),
        "{err:?}"
    );
    assert_eq!(tight.reserved(), 0);
}
