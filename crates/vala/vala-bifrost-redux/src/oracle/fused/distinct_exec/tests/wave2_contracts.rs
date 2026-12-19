use std::sync::Arc;
use std::sync::atomic::Ordering;

use arrow::array::{
    BinaryArray, BinaryViewArray, BooleanArray, Float64Array, Int32Array, Int64Array,
    LargeBinaryArray, LargeStringArray, RecordBatch, StringArray, StringViewArray, UInt64Array,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::common::tree_node::{Transformed, TreeNode as _};
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::{SessionConfig, SessionContext};
use futures_util::TryStreamExt as _;
use object_store::ObjectStore;
use object_store::memory::InMemory;
use tokio_util::sync::CancellationToken;
use url::Url;
use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray as VortexStructArray};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, IntoArray as _, VortexSessionExecute as _};
use vortex::buffer::Buffer;
use vortex::dtype::{DType, FieldNames, Nullability};
use vortex::file::WriteOptionsSessionExt as _;
use vortex::session::VortexSession;
use vortex_datafusion::VortexFormat;

use super::super::FusedDistinctRidersExec;
use super::super::ingest::EngineIngestWorker;
use super::super::merge::execute_engine_merge;
use super::super::plan::DistinctEngineLayout;
use super::super::spec::{DistinctColSpec, DistinctValKind, FusedDistinctSpec};
use super::{ParallelScanProbe, attach_scan_probe, write_vortex_batch_to_store};
use crate::oracle::fused::planner::fuse_vortex_plans;
use crate::oracle::fused::spec::AggregateOutputMode;
use crate::oracle::fused::test_support::{PeakTrackingPool, WorkerAllocScope};
use crate::oracle::vortex_scan::{
    FrontCodedDictCache, VortexAttemptContext, bind_plan_attempt_context,
    extract_front_coded_fingerprints, oracle_vortex_session,
    with_session_front_coded_cache_for_test,
};

/// Typed scalar cell preserving Arrow types, nullability, and total `f64` ordering.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TypedCell {
    Null,
    Bool(bool),
    I32(i32),
    I64(i64),
    U64(u64),
    F64(u8, u64),
    Utf8(String),
    LargeUtf8(String),
    Binary(Vec<u8>),
}

/// Encodes `v` into an order-preserving total key (`NaN` sorted last deterministically).
fn total_f64_key(v: f64) -> (u8, u64) {
    if v.is_nan() {
        return (2, v.to_bits());
    }
    let bits = if v == 0.0 { 0_u64 } else { v.to_bits() };
    let key = if v.is_sign_negative() {
        !bits
    } else {
        bits ^ (1_u64 << 63)
    };
    (1, key)
}

/// Extracts one [`TypedCell`] from Arrow column `col` at `row`.
fn extract_typed_cell(col: &dyn arrow::array::Array, row: usize) -> TypedCell {
    if col.is_null(row) {
        return TypedCell::Null;
    }
    let any = col.as_any();
    if let Some(a) = any.downcast_ref::<BooleanArray>() {
        TypedCell::Bool(a.value(row))
    } else if let Some(a) = any.downcast_ref::<Int32Array>() {
        TypedCell::I32(a.value(row))
    } else if let Some(a) = any.downcast_ref::<Int64Array>() {
        TypedCell::I64(a.value(row))
    } else if let Some(a) = any.downcast_ref::<UInt64Array>() {
        TypedCell::U64(a.value(row))
    } else if let Some(a) = any.downcast_ref::<Float64Array>() {
        let (tag, key) = total_f64_key(a.value(row));
        TypedCell::F64(tag, key)
    } else if let Some(a) = any.downcast_ref::<StringArray>() {
        TypedCell::Utf8(a.value(row).to_owned())
    } else if let Some(a) = any.downcast_ref::<LargeStringArray>() {
        TypedCell::LargeUtf8(a.value(row).to_owned())
    } else if let Some(a) = any.downcast_ref::<StringViewArray>() {
        TypedCell::Utf8(a.value(row).to_owned())
    } else if let Some(a) = any.downcast_ref::<BinaryArray>() {
        TypedCell::Binary(a.value(row).to_vec())
    } else if let Some(a) = any.downcast_ref::<LargeBinaryArray>() {
        TypedCell::Binary(a.value(row).to_vec())
    } else if let Some(a) = any.downcast_ref::<BinaryViewArray>() {
        TypedCell::Binary(a.value(row).to_vec())
    } else {
        panic!("unsupported Arrow result column type {:?}", col.data_type());
    }
}

/// Typed, schema-aware result set preserving ordering when `ordered == true`.
#[derive(Debug, PartialEq, Eq)]
struct TypedResultSet {
    col_types: Vec<(DataType, bool)>,
    rows: Vec<Vec<TypedCell>>,
}

/// Extracts typed rows and schema metadata from `schema` and `batches`,
/// sorting rows only when `ordered == false`.
fn collect_typed_results(
    schema: &SchemaRef,
    batches: &[RecordBatch],
    ordered: bool,
) -> TypedResultSet {
    let col_types = schema
        .fields()
        .iter()
        .map(|f| (f.data_type().clone(), f.is_nullable()))
        .collect();
    let mut rows = Vec::new();
    for batch in batches {
        for r in 0..batch.num_rows() {
            let row = (0..batch.num_columns())
                .map(|c| extract_typed_cell(batch.column(c).as_ref(), r))
                .collect();
            rows.push(row);
        }
    }
    if !ordered {
        rows.sort();
    }
    TypedResultSet { col_types, rows }
}

/// Registers an in-memory multi-file Vortex table `"t"` with explicit `width`
/// and `pool`.
fn register_mem_table(
    store: Arc<dyn ObjectStore>,
    session: &VortexSession,
    schema: SchemaRef,
    prefix: &str,
    width: usize,
    pool: Arc<dyn MemoryPool>,
) -> SessionContext {
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(pool)
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(&Url::parse(prefix).expect("url"), store);
    let ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(width),
        runtime,
    );
    let format = Arc::new(VortexFormat::new(session.clone()));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let url = datafusion::datasource::listing::ListingTableUrl::parse(format!("{prefix}tbl/"))
        .expect("table url");
    let cfg = datafusion::datasource::listing::ListingTableConfig::new(url)
        .with_listing_options(opts)
        .with_schema(schema);
    let tbl = Arc::new(datafusion::datasource::listing::ListingTable::try_new(cfg).expect("table"));
    ctx.register_table("t", tbl).expect("register");
    ctx
}

/// Finds the first node in `plan` whose `ExecutionPlan::name` equals `target`.
fn find_operator_node(
    plan: &Arc<dyn ExecutionPlan>,
    target: &str,
) -> Option<Arc<dyn ExecutionPlan>> {
    if plan.name() == target {
        return Some(Arc::clone(plan));
    }
    plan.children()
        .iter()
        .find_map(|c| find_operator_node(c, target))
}

/// Returns `true` if `plan` or any descendant has operator name `target`.
fn plan_contains_operator(plan: &Arc<dyn ExecutionPlan>, target: &str) -> bool {
    find_operator_node(plan, target).is_some()
}

/// Executes `sql` through both unfused DataFusion and `fuse_vortex_plans`,
/// asserting typed schema/row parity, preserved ordering on `ORDER BY`,
/// and that `expected_op` both appears in the plan and executed rows.
///
/// # Panics
///
/// Panics if planning, execution, operator verification, or parity fails.
async fn assert_fused_sql_parity(
    ctx: &SessionContext,
    sql: &str,
    expected_op: &str,
    pool: &Arc<dyn MemoryPool>,
) {
    let ordered = sql.to_ascii_uppercase().contains("ORDER BY");
    let base_plan = ctx
        .sql(sql)
        .await
        .expect("base sql")
        .create_physical_plan()
        .await
        .expect("base plan");
    let fused_raw = ctx
        .sql(sql)
        .await
        .expect("fused sql")
        .create_physical_plan()
        .await
        .expect("fused plan");
    let fused_plan = fuse_vortex_plans(fused_raw);
    let op_node = find_operator_node(&fused_plan, expected_op)
        .unwrap_or_else(|| panic!("expected {expected_op} in plan for: {sql}"));
    let cancel = CancellationToken::new();
    bind_plan_attempt_context(fused_plan.as_ref(), Some(cancel), Some(Arc::clone(pool)));
    let base_schema = base_plan.schema();
    let fused_schema = fused_plan.schema();
    let base_batches = collect(base_plan, ctx.task_ctx())
        .await
        .expect("collect base");
    let fused_batches = collect(fused_plan, ctx.task_ctx())
        .await
        .expect("collect fused");
    let executed = if expected_op == "VortexTopKScanExec" {
        op_node
            .downcast_ref::<crate::oracle::fused::top_k_scan::VortexTopKScanExec>()
            .is_some_and(|tk| tk.phase2_started_signal().load(Ordering::Acquire))
    } else {
        op_node
            .metrics()
            .and_then(|m| m.output_rows())
            .is_some_and(|rows| rows > 0)
    };
    assert!(
        executed,
        "expected {expected_op} to execute and emit rows for: {sql}"
    );
    let base_res = collect_typed_results(&base_schema, &base_batches, ordered);
    let fused_res = collect_typed_results(&fused_schema, &fused_batches, ordered);
    assert_eq!(fused_res, base_res, "typed SQL mismatch for: {sql}");
}

/// Builds one deterministic Vortex batch for `file_idx` in the Wave 2 suite
/// with strictly distinct group counts and distinct-user counts across buckets
/// so all `ORDER BY ... DESC LIMIT` queries have a unique total order.
fn make_clickbench_wave2_batch(schema: &SchemaRef, file_idx: i64) -> RecordBatch {
    let mut uids = Vec::new();
    let mut cids = Vec::new();
    let mut etimes = Vec::new();
    let mut rids = Vec::new();
    let mut wids = Vec::new();
    let mut advs = Vec::new();
    let mut rwidths = Vec::new();
    let mut mphones = Vec::new();
    let mut seids = Vec::new();
    let mut cips = Vec::new();
    let mut phrases: Vec<Option<String>> = Vec::new();
    let mut mmodels: Vec<Option<String>> = Vec::new();
    let mut urls: Vec<Option<String>> = Vec::new();

    for k in 0..13_i64 {
        let rows_in_k = 2 * k + 1;
        for j in 0..rows_in_k {
            let uid = if j <= k { 1000 } else { 1000 + (j - k) };
            let cid = i32::try_from(k + 1).expect("cid");
            let etime = 1_700_000_040 + k * 60 + j + file_idx * 30;
            let rid = i32::try_from(k).expect("rid");
            let wid = 500 + k * 10 + (j % 3) + file_idx * 100;
            let adv = i32::try_from((k + j) % 4).expect("adv");
            let rwidth = i32::try_from(1024 + (k % 5) * 128 + j).expect("rwidth");
            let mphone = i32::try_from(k).expect("mphone");
            let seid = i32::try_from(k).expect("seid");
            let cip = i32::try_from(10_000 + k * 10).expect("cip");
            let phrase = match k {
                0 => None,
                1 => Some(String::new()),
                _ => Some(format!("term-{k:02}")),
            };
            let mmodel = match k {
                0 => None,
                1 => Some(String::new()),
                _ => Some(format!("model-{k:02}")),
            };
            let url = Some(format!("https://ex.test/p{file_idx}/{}", k % 7));
            uids.push(uid);
            cids.push(cid);
            etimes.push(etime);
            rids.push(rid);
            wids.push(wid);
            advs.push(adv);
            rwidths.push(rwidth);
            mphones.push(mphone);
            seids.push(seid);
            cips.push(cip);
            phrases.push(phrase);
            mmodels.push(mmodel);
            urls.push(url);
        }
    }
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from(uids)),
            Arc::new(Int32Array::from(cids)),
            Arc::new(Int64Array::from(etimes)),
            Arc::new(Int32Array::from(rids)),
            Arc::new(Int64Array::from(wids)),
            Arc::new(Int32Array::from(advs)),
            Arc::new(Int32Array::from(rwidths)),
            Arc::new(Int32Array::from(mphones)),
            Arc::new(Int32Array::from(seids)),
            Arc::new(Int32Array::from(cips)),
            Arc::new(StringArray::from(phrases)),
            Arc::new(StringArray::from(mmodels)),
            Arc::new(StringArray::from(urls)),
        ],
    )
    .expect("batch")
}

/// Writes deterministic 2-file multi-column fixture covering Q08/Q09/Q11/Q13/Q14/
/// Q15/Q16/Q18/Q35, multi-key FrontLight, and Q23 shapes.
async fn build_clickbench_wave2_fixture(
    store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
) -> SchemaRef {
    let schema = Arc::new(Schema::new(vec![
        Field::new("uid", DataType::Int64, false),
        Field::new("cid", DataType::Int32, false),
        Field::new("etime", DataType::Int64, false),
        Field::new("rid", DataType::Int32, false),
        Field::new("wid", DataType::Int64, false),
        Field::new("adv", DataType::Int32, false),
        Field::new("rwidth", DataType::Int32, false),
        Field::new("mphone", DataType::Int32, false),
        Field::new("seid", DataType::Int32, false),
        Field::new("cip", DataType::Int32, false),
        Field::new("phrase", DataType::Utf8, true),
        Field::new("mmodel", DataType::Utf8, true),
        Field::new("url", DataType::Utf8, true),
    ]));
    for file_idx in 0..2_i64 {
        let batch = make_clickbench_wave2_batch(&schema, file_idx);
        write_vortex_batch_to_store(store, session, &format!("tbl/p{file_idx}.vortex"), &batch)
            .await;
    }
    schema
}

/// Exact ClickBench Q08/Q09/Q11/Q13/Q14/Q15/Q16/Q18/Q35 shapes, multi-key FrontLight, and Q23.
const WAVE2_SQL_CASES: &[(&str, &str)] = &[
    // Q08: grouped distinct + ordered top-K
    (
        "SELECT rid, COUNT(DISTINCT uid) AS u FROM t GROUP BY rid ORDER BY u DESC LIMIT 10",
        "FusedDistinctRidersExec",
    ),
    // Q09: grouped distinct + SUM/COUNT/AVG riders
    (
        "SELECT rid, SUM(adv), COUNT(*) AS c, AVG(rwidth), COUNT(DISTINCT uid) FROM t GROUP BY rid ORDER BY c DESC LIMIT 10",
        "FusedDistinctRidersExec",
    ),
    // Q11: composite filtered distinct
    (
        "SELECT mphone, mmodel, COUNT(DISTINCT uid) AS u FROM t WHERE mmodel <> '' GROUP BY mphone, mmodel ORDER BY u DESC LIMIT 10",
        "FusedDistinctRidersExec",
    ),
    // Q13: filtered string-key distinct
    (
        "SELECT phrase, COUNT(DISTINCT uid) AS u FROM t WHERE phrase <> '' GROUP BY phrase ORDER BY u DESC LIMIT 10",
        "FusedDistinctRidersExec",
    ),
    // Q14: composite filtered count
    (
        "SELECT seid, phrase, COUNT(*) AS c FROM t WHERE phrase <> '' GROUP BY seid, phrase ORDER BY c DESC LIMIT 10",
        "VortexAggregateExec",
    ),
    // Q15: single user-key count
    (
        "SELECT uid, COUNT(*) FROM t GROUP BY uid ORDER BY COUNT(*) DESC LIMIT 10",
        "VortexAggregateExec",
    ),
    // Q16: user + phrase grouping
    (
        "SELECT uid, phrase, COUNT(*) FROM t GROUP BY uid, phrase ORDER BY COUNT(*) DESC LIMIT 10",
        "VortexAggregateExec",
    ),
    // Q18: computed minute + user + phrase grouping
    (
        "SELECT uid, extract(minute FROM to_timestamp_seconds(etime)) AS m, phrase, COUNT(*) FROM t GROUP BY uid, m, phrase ORDER BY COUNT(*) DESC LIMIT 10",
        "VortexAggregateExec",
    ),
    // Q35: correlated arithmetic grouping expressions
    (
        "SELECT cip, cip - 1, cip - 2, cip - 3, COUNT(*) AS c FROM t GROUP BY cip, cip - 1, cip - 2, cip - 3 ORDER BY c DESC LIMIT 10",
        "VortexAggregateExec",
    ),
    // Multi-key FrontLight
    (
        "SELECT phrase, url, COUNT(*) AS c FROM t GROUP BY phrase, url ORDER BY c DESC, phrase ASC, url ASC LIMIT 5",
        "VortexAggregateExec",
    ),
    // Q23: late-materialization Top-K
    (
        "SELECT url FROM t WHERE cid > 1 ORDER BY etime ASC LIMIT 4",
        "VortexTopKScanExec",
    ),
];

pub(super) async fn run_phase_three_grouped_and_distinct_queries_match_sql() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = build_clickbench_wave2_fixture(&store, &session).await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let ctx = register_mem_table(
        Arc::clone(&store),
        &session,
        schema,
        "memory://cb-w2/",
        4,
        Arc::clone(&pool),
    );
    for &(sql, op) in WAVE2_SQL_CASES {
        assert_fused_sql_parity(&ctx, sql, op, &pool).await;
    }
    assert_eq!(pool.reserved(), 0, "all reservations must settle to 0");
}

/// Writes two separate Vortex dictionary files where identical local codes
/// represent different strings across parts.
async fn write_cross_part_dict_files(
    store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
) -> SchemaRef {
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("v", DataType::Int64, false),
    ]));
    let specs: [(&str, [&str; 2], [i64; 4]); 2] = [
        ("tbl/d0.vortex", ["alpha", "shared"], [10, 10, 20, 30]),
        ("tbl/d1.vortex", ["beta", "shared"], [10, 40, 20, 50]),
    ];
    for (path, dict_vals, uids) in specs {
        let codes = Buffer::from_iter([0_u32, 0, 1, 1]);
        let vals = vortex::array::arrays::VarBinViewArray::from_iter_str(dict_vals).into_array();
        let dict_arr = DictArray::try_new(
            PrimitiveArray::new(codes, Validity::NonNullable).into_array(),
            vals,
        )
        .expect("dict")
        .into_array();
        let uid_arr =
            PrimitiveArray::new(Buffer::from_iter(uids), Validity::NonNullable).into_array();
        let v_arr = PrimitiveArray::new(Buffer::from_iter([1_i64, 2, 3, 4]), Validity::NonNullable)
            .into_array();
        let st = VortexStructArray::try_new(
            FieldNames::from(["grp", "uid", "v"]),
            vec![dict_arr, uid_arr, v_arr],
            4,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();
        let obj_path = object_store::path::Path::from(path);
        let mut writer =
            vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(store), &obj_path)
                .await
                .expect("writer");
        session
            .write_options()
            .write(&mut writer, st.to_array_stream())
            .await
            .expect("write");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }
    schema
}

/// Verifies dictionary codes never collide across part boundaries.
///
/// # Panics
///
/// Panics if cross-part codes merge groups incorrectly or reservations leak.
pub(super) async fn run_dictionary_codes_never_cross_part_identity() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = write_cross_part_dict_files(&store, &session).await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let ctx = register_mem_table(
        store,
        &session,
        schema,
        "memory://cross-part/",
        2,
        Arc::clone(&pool),
    );
    let sql = "SELECT grp, COUNT(DISTINCT uid) AS du, SUM(v) AS sv FROM t GROUP BY grp";
    let base_plan = ctx
        .sql(sql)
        .await
        .expect("base sql")
        .create_physical_plan()
        .await
        .expect("base plan");
    let fused = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    assert!(plan_contains_operator(&fused, "FusedDistinctRidersExec"));
    let probe = Arc::new(ParallelScanProbe {
        forced_composite_hash: Some(0x55AA_55AA_1234_5678),
        ..ParallelScanProbe::default()
    });
    let probed = attach_scan_probe(fused, &probe);
    bind_plan_attempt_context(
        probed.as_ref(),
        Some(CancellationToken::new()),
        Some(Arc::clone(&pool)),
    );
    let base_res = collect_typed_results(
        &base_plan.schema(),
        &collect(base_plan, ctx.task_ctx()).await.expect("base"),
        false,
    );
    let fused_res = collect_typed_results(
        &probed.schema(),
        &collect(probed, ctx.task_ctx()).await.expect("fused"),
        false,
    );
    assert_eq!(
        fused_res, base_res,
        "forced collision must preserve exact distinct & rider groups"
    );
    assert!(
        probe.forced_composite_hash_hits.load(Ordering::Relaxed) > 0,
        "forced routing hash collision must execute"
    );
    assert_eq!(pool.reserved(), 0);
}

/// Verifies multi-distinct queries fold riders strictly once per row.
///
/// # Panics
///
/// Panics if rider counts/sums multiply across distinct expressions.
pub(super) async fn run_multiple_distinct_arguments_fold_riders_once() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, false),
        Field::new("a", DataType::Int64, false),
        Field::new("b", DataType::Utf8, true),
        Field::new("r", DataType::Int64, false),
    ]));
    for f in 0..2_i64 {
        let n = 60_i64;
        let grp: Vec<String> = (0..n).map(|i| format!("g-{}", i % 4)).collect();
        let a: Vec<i64> = (0..n).map(|i| (i + f * 3) % 7).collect();
        let b: Vec<Option<String>> = (0..n)
            .map(|i| (i % 5 != 0).then(|| format!("b-{}", i % 6)))
            .collect();
        let r: Vec<i64> = (0..n).map(|i| (i % 9) + 1).collect();
        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(grp)),
                Arc::new(Int64Array::from(a)),
                Arc::new(StringArray::from(b)),
                Arc::new(Int64Array::from(r)),
            ],
        )
        .expect("rb");
        write_vortex_batch_to_store(&store, &session, &format!("tbl/m{f}.vortex"), &rb).await;
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let ctx = register_mem_table(
        store,
        &session,
        schema,
        "memory://multi-dist/",
        2,
        Arc::clone(&pool),
    );
    let sql = "SELECT grp, COUNT(DISTINCT a) AS da, COUNT(DISTINCT b) AS db, COUNT(*) AS cnt, SUM(r) AS sr FROM t GROUP BY grp";
    assert_fused_sql_parity(&ctx, sql, "FusedDistinctRidersExec", &pool).await;
    assert_eq!(pool.reserved(), 0);
}

/// Locates [`FusedDistinctRidersExec`] inside a physical plan tree.
fn find_distinct_exec_node(plan: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    if plan.downcast_ref::<FusedDistinctRidersExec>().is_some() {
        return Some(Arc::clone(plan));
    }
    plan.children()
        .iter()
        .find_map(|c| find_distinct_exec_node(c))
}

/// Writes a 4-part high-skew Vortex fixture forcing `OwnerFold` replay and
/// bounded subdivision when executed under tight memory limits.
async fn write_subdivision_fixture(
    store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
) -> SchemaRef {
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int64, false),
        Field::new("d", DataType::Int64, false),
        Field::new("r", DataType::Int64, false),
    ]));
    for p in 0..4_i64 {
        let rows = 2_048_i64;
        let g: Vec<i64> = (0..rows).map(|i| i % 32).collect();
        let d: Vec<i64> = (0..rows).map(|i| p * 10_000 + i).collect();
        let r: Vec<i64> = (0..rows).map(|i| (i % 5) + 1).collect();
        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(g)),
                Arc::new(Int64Array::from(d)),
                Arc::new(Int64Array::from(r)),
            ],
        )
        .expect("batch");
        write_vortex_batch_to_store(store, session, &format!("tbl/sub_{p}.vortex"), &rb).await;
    }
    schema
}

/// Verifies real [`FusedDistinctRidersExec`] recovers through bounded insert
/// failures and subdivision when groups exceed owner table capacity.
///
/// Only the owner table consumer is capped, so every owner gets the same
/// small table on every run regardless of how the 2 workers interleave.
///
/// # Panics
///
/// Panics if subdivision is never triggered, counts diverge, or memory leaks.
pub(super) async fn run_bounded_owner_recovers_from_underestimated_groups() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = write_subdivision_fixture(&store, &session).await;
    let sql = "SELECT g, COUNT(DISTINCT d) AS dc, SUM(r) AS sr FROM t GROUP BY g";
    let owner_cap = 4 << 10;
    let tracker = Arc::new(
        PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(64 << 20)))
            .with_consumer_cap("DistinctR1PairTable", owner_cap),
    );
    let pool: Arc<dyn MemoryPool> = Arc::clone(&tracker) as Arc<dyn MemoryPool>;
    let ctx = register_mem_table(
        Arc::clone(&store),
        &session,
        Arc::clone(&schema),
        "memory://sub/",
        2,
        Arc::clone(&pool),
    );
    let base = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let expected = collect_typed_results(
        &base.schema(),
        &collect(base, ctx.task_ctx()).await.expect("base"),
        false,
    );
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let plan = fuse_vortex_plans(plan);
    let exec = find_distinct_exec_node(&plan).expect("FusedDistinctRidersExec");
    bind_plan_attempt_context(plan.as_ref(), None, Some(Arc::clone(&pool)));
    let batches = collect(plan, ctx.task_ctx())
        .await
        .expect("capped owner run");
    assert_eq!(
        collect_typed_results(&batches[0].schema(), &batches, false),
        expected
    );
    let m = exec
        .downcast_ref::<FusedDistinctRidersExec>()
        .expect("distinct")
        .distinct_metrics();
    assert!(
        m.bounded_insert_failures > 0 && m.subdivision_retries > 0,
        "capped owner table must force bounded replay and subdivision: {m:?}"
    );
    assert_eq!(pool.reserved(), 0);
}

/// Builds a Vortex `StructArray` backed by a real front-coded dictionary
/// wrapped via `FrontCodedDictCache::decode_front_coded` (hash-only emptiness
/// mode) so [`EngineIngestWorker`] binds directly to the returned
/// [`CachedFrontCodedFingerprintsEntry`].
fn build_warm_front_coded_worker_fixture(
    n: usize,
    pool: &Arc<dyn MemoryPool>,
) -> (
    VortexArrayRef,
    VortexSession,
    Arc<crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry>,
    Arc<FrontCodedDictCache>,
) {
    use std::collections::HashMap;
    use std::sync::RwLock;
    use vortex::array::arrays::VarBinArray;
    use vortex::buffer::ByteBuffer;

    use crate::storage::file_cache::{ImmutableFileCache, ObjectIdentity};
    use crate::storage::{SegmentExternalOwner, SegmentIdentity};

    let dict_vals_raw = ["alpha-key", "bravo-key"];
    let mut raw_bytes = Vec::new();
    raw_bytes.extend_from_slice(dict_vals_raw[0].as_bytes());
    let off1 = u32::try_from(raw_bytes.len()).expect("u32");
    let shared = dict_vals_raw[0]
        .bytes()
        .zip(dict_vals_raw[1].bytes())
        .take_while(|(a, b)| a == b)
        .count();
    raw_bytes.push(u8::try_from(shared).expect("u8"));
    raw_bytes.extend_from_slice(&dict_vals_raw[1].as_bytes()[shared..]);
    let off2 = u32::try_from(raw_bytes.len()).expect("u32");
    let tagged = SegmentExternalOwner::tag_buffer(
        ByteBuffer::from(raw_bytes),
        SegmentIdentity {
            tenant_id: *crate::oracle::exec::tests::FIXTURE_TENANT,
            object: ObjectIdentity::from_path("warm_worker_fc.vortex", None),
            segment_id: 808,
        },
        *blake3::hash(b"warm_worker_fc.vortex").as_bytes(),
    );

    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(pool)));
    attempt.bind_hash_only_emptiness_cols([20]);
    let mut map = HashMap::new();
    map.insert(
        (
            ObjectIdentity::from_path("warm_worker_fc.vortex", None),
            808_u32,
        ),
        (20_u32, 0_u32),
    );
    let file_cache = Arc::new(ImmutableFileCache::new(16 << 20, None));
    let fc_cache = Arc::new(FrontCodedDictCache::new(
        file_cache,
        attempt,
        Arc::new(RwLock::new(map)),
    ));
    let warm_session = with_session_front_coded_cache_for_test(
        oracle_vortex_session().fork(),
        Arc::clone(&fc_cache),
    );
    let mut ctx = warm_session.create_execution_ctx();
    let fc_arr = VarBinArray::new(
        PrimitiveArray::from_iter([0_u32, off1, off2]).into_array(),
        tagged,
        DType::Utf8(Nullability::NonNullable),
        Validity::NonNullable,
        &mut ctx,
    )
    .into_array();
    let wrapped = vortex::layout::layouts::dict::FrontCodedDictCache::decode_front_coded(
        fc_cache.as_ref(),
        fc_arr,
        &mut ctx,
    )
    .expect("decode_front_coded");
    let entry = extract_front_coded_fingerprints(&wrapped).expect("wrapped entry");
    let codes = PrimitiveArray::new(
        Buffer::from_iter((0..n).map(|i| u32::try_from(i % 2).expect("0..2"))),
        Validity::NonNullable,
    )
    .into_array();
    let grp_arr = DictArray::try_new(codes, wrapped)
        .expect("dict")
        .into_array();
    let dist_arr = PrimitiveArray::new(
        Buffer::from_iter((0..n).map(|i| i64::try_from((i / 2) % 4).expect("0..4"))),
        Validity::NonNullable,
    )
    .into_array();
    let struct_arr = VortexStructArray::try_new(
        FieldNames::from(["grp", "k"]),
        vec![grp_arr, dist_arr],
        n,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    (struct_arr, warm_session, entry, fc_cache)
}

/// Drives warm [`EngineIngestWorker`] repeat chunks over a front-coded
/// dictionary backed by `fp_entry`, verifying positive control allocation &
/// decode detection and zero warm hot-loop allocations or decodes.
async fn assert_warm_worker_repeat_probes(
    struct_arr: &VortexArrayRef,
    warm_session: &VortexSession,
    fp_entry: &crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry,
    pool: &Arc<dyn MemoryPool>,
) {
    let mut ctx = warm_session.create_execution_ctx();
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false).expect("layout"));
    let cancel = CancellationToken::new();
    let mut worker =
        EngineIngestWorker::try_new(Arc::clone(&layout), 0, 16, 4, 1, pool, cancel.clone())
            .expect("worker");
    worker
        .consume_vortex_chunk(struct_arr.clone(), warm_session, &mut ctx)
        .expect("cold");

    // Positive allocation control on the actual production worker hot-loop closure.
    let pos_scope = WorkerAllocScope::enter().await;
    pos_scope.arm_injected_worker_allocations(1);
    worker
        .consume_vortex_chunk(struct_arr.clone(), warm_session, &mut ctx)
        .expect("positive alloc control");
    assert!(pos_scope.observed_spans() > 0);
    assert_eq!(pos_scope.observed_kernel_injections(), 1);
    assert!(
        pos_scope.observed_allocs() >= 1,
        "positive control must catch allocation in worker hot loop"
    );
    drop(pos_scope);

    // Warm spans register parts: only the registry's exact charge may grow.
    let warm_base = pool.reserved() - worker.text_reserved();
    let scope = WorkerAllocScope::enter().await;
    for _ in 0..4 {
        worker
            .consume_vortex_chunk(struct_arr.clone(), warm_session, &mut ctx)
            .expect("warm");
    }
    assert!(
        scope.observed_spans() >= 4,
        "worker hot-loop closure must execute for all warm chunks"
    );
    assert_eq!(
        scope.observed_allocs(),
        0,
        "warm production worker repeat probes must perform 0 hot-loop allocations"
    );
    drop(scope);
    assert!(worker.prepared_tiles_consumed >= 6);
    assert_eq!(worker.generic_decode_spans, 0);
    assert_eq!(worker.full_string_fallback_rows, 0);
    assert_eq!(
        fp_entry.resolve_block_calls(),
        0,
        "warm production worker probes must perform 0 dictionary string decodes"
    );
    assert_eq!(pool.reserved() - worker.text_reserved(), warm_base);
    let done = worker.finish().expect("finish");
    let (out, out_res) =
        execute_engine_merge(layout, vec![done], 1, Arc::clone(pool), cancel, None)
            .await
            .expect("merge");
    assert_eq!(out.num_rows(), 2);
    drop((out, out_res));
}

pub(super) async fn run_warm_probes_do_no_decode_scratch_or_allocation() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (struct_arr, warm_session, fp_entry, fc_cache) =
        build_warm_front_coded_worker_fixture(1_024, &pool);

    let mut scratch = crate::oracle::vortex_scan::FrontCodedResolveScratch::for_entry(&fp_entry);
    fp_entry.reset_resolve_block_calls();
    scratch
        .with_entry(&fp_entry, 0, |b| {
            assert_eq!(b, Some(b"alpha-key".as_slice()));
        })
        .expect("pos ctrl");
    assert_eq!(
        fp_entry.resolve_block_calls(),
        1,
        "decode counter positive control must fire on actual worker entry"
    );
    fp_entry.reset_resolve_block_calls();
    drop(scratch);

    assert_warm_worker_repeat_probes(&struct_arr, &warm_session, &fp_entry, &pool).await;
    drop(fp_entry);
    drop(fc_cache);
    drop(struct_arr);
    drop(warm_session);
    assert_eq!(pool.reserved(), 0);
}

/// Writes two Vortex batches whose serialized byte sizes match bit-for-bit
/// across `changed == false` and `changed == true` while altering `(rid, uid, wid)`
/// and `(cid, phrase)` group counts so cached plans can re-execute without re-planning.
fn make_fixed_size_rebind_batch(schema: &SchemaRef, file_idx: i64, changed: bool) -> RecordBatch {
    let mut uids = Vec::with_capacity(128);
    let mut cids = Vec::with_capacity(128);
    let mut etimes = Vec::with_capacity(128);
    let mut rids = Vec::with_capacity(128);
    let mut wids = Vec::with_capacity(128);
    let mut advs = Vec::with_capacity(128);
    let mut rwidths = Vec::with_capacity(128);
    let mut mphones = Vec::with_capacity(128);
    let mut seids = Vec::with_capacity(128);
    let mut cips = Vec::with_capacity(128);
    let mut phrases: Vec<Option<String>> = Vec::with_capacity(128);
    let mut mmodels: Vec<Option<String>> = Vec::with_capacity(128);
    let mut urls: Vec<Option<String>> = Vec::with_capacity(128);

    for i in 0..128_i64 {
        let j = if changed { (i + 16) % 128 } else { i };
        let g = (i / 16) % 8;
        let b = (j / 16) % 8;
        uids.push(1000 + ((j % 16) % (b + 1)) + file_idx * 100);
        cids.push(i32::try_from((g % 4) + 1).expect("cid"));
        etimes.push(1_700_000_040 + i);
        rids.push(i32::try_from(g).expect("rid"));
        wids.push(500 + b * 10 + file_idx * 100);
        advs.push(i32::try_from(i % 4).expect("adv"));
        rwidths.push(1024 + i32::try_from(i % 8).expect("rw"));
        mphones.push(i32::try_from(g).expect("mp"));
        seids.push(i32::try_from(g).expect("se"));
        cips.push(i32::try_from(10_000 + g * 10).expect("cip"));
        phrases.push(Some(format!("term-{:02}", b % 4)));
        mmodels.push(Some(format!("model-{:02}", b % 4)));
        urls.push(Some(format!("https://ex.test/p{file_idx}/{}", b % 4)));
    }
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from(uids)),
            Arc::new(Int32Array::from(cids)),
            Arc::new(Int64Array::from(etimes)),
            Arc::new(Int32Array::from(rids)),
            Arc::new(Int64Array::from(wids)),
            Arc::new(Int32Array::from(advs)),
            Arc::new(Int32Array::from(rwidths)),
            Arc::new(Int32Array::from(mphones)),
            Arc::new(Int32Array::from(seids)),
            Arc::new(Int32Array::from(cips)),
            Arc::new(StringArray::from(phrases)),
            Arc::new(StringArray::from(mmodels)),
            Arc::new(StringArray::from(urls)),
        ],
    )
    .expect("batch")
}

/// Overwrites `tbl/p0.vortex` and `tbl/p1.vortex` with changed group contents
/// of identical byte size so the cached `ExecutionPlan` rebinds without re-planning.
async fn overwrite_rebind_wave2_fixture(
    store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
    schema: &SchemaRef,
    changed: bool,
) {
    for file_idx in 0..2_i64 {
        let rb = make_fixed_size_rebind_batch(schema, file_idx, changed);
        write_vortex_batch_to_store(store, session, &format!("tbl/p{file_idx}.vortex"), &rb).await;
    }
}

/// Binds a fresh cancellation token and `pool` onto `plan`, collects typed rows,
/// and verifies `pool.reserved() == 0`.
async fn collect_bound_plan_typed(
    plan: &Arc<dyn ExecutionPlan>,
    ctx: &SessionContext,
    pool: &Arc<dyn MemoryPool>,
) -> TypedResultSet {
    bind_plan_attempt_context(
        plan.as_ref(),
        Some(CancellationToken::new()),
        Some(Arc::clone(pool)),
    );
    let out = collect_typed_results(
        &plan.schema(),
        &collect(Arc::clone(plan), ctx.task_ctx())
            .await
            .expect("collect"),
        false,
    );
    assert_eq!(pool.reserved(), 0);
    out
}

/// Runs one cached-plan SQL rebind cycle: cold run -> reset with changed
/// runtime bounds + fresh/cancelled tokens -> same cached plan re-executed
/// via `reset_state()` against overwritten input.
async fn verify_rebind_sql_case(
    store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
    schema: &SchemaRef,
    sql: &str,
) {
    overwrite_rebind_wave2_fixture(store, session, schema, false).await;
    let pool1: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let ctx1 = register_mem_table(
        Arc::clone(store),
        session,
        Arc::clone(schema),
        "memory://rebind/",
        2,
        Arc::clone(&pool1),
    );
    let fused = fuse_vortex_plans(
        ctx1.sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    let r1 = collect_bound_plan_typed(&fused, &ctx1, &pool1).await;

    let reset = Arc::clone(&fused)
        .transform_up(|n| Ok(Transformed::yes(n.reset_state()?)))
        .expect("reset")
        .data;
    let pool2: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let ctx2 = register_mem_table(
        Arc::clone(store),
        session,
        Arc::clone(schema),
        "memory://rebind/",
        4,
        Arc::clone(&pool2),
    );
    let r_reset = collect_bound_plan_typed(&reset, &ctx2, &pool2).await;
    assert_eq!(
        r_reset, r1,
        "reset_state with changed bounds & fresh token must preserve parity"
    );

    let reset_cancel = Arc::clone(&reset)
        .transform_up(|n| Ok(Transformed::yes(n.reset_state()?)))
        .expect("reset cancel")
        .data;
    let grant3 = crate::oracle::bindings::OracleExecutionGrant::for_test(
        crate::oracle::QueryClass::Analytical,
    );
    grant3.cancellation.cancel();
    bind_plan_attempt_context(
        reset_cancel.as_ref(),
        Some(grant3.cancellation.clone()),
        Some(Arc::clone(&pool2)),
    );
    let task3 = crate::oracle::bindings::bind_test_session(
        SessionConfig::new().with_target_partitions(4),
        Arc::clone(&pool2),
        grant3,
    );
    assert!(
        collect(reset_cancel, task3).await.is_err(),
        "cancelled token on rebound plan must error"
    );
    assert_eq!(pool2.reserved(), 0);

    overwrite_rebind_wave2_fixture(store, session, schema, true).await;
    let ctx_chg = register_mem_table(
        Arc::clone(store),
        session,
        Arc::clone(schema),
        "memory://rebind/",
        4,
        Arc::clone(&pool2),
    );
    let base_chg = ctx_chg
        .sql(sql)
        .await
        .expect("base_chg")
        .create_physical_plan()
        .await
        .expect("base_chg");
    let exp_chg = collect_typed_results(
        &base_chg.schema(),
        &collect(base_chg, ctx_chg.task_ctx())
            .await
            .expect("exp_chg"),
        false,
    );
    let rebound_chg = fused
        .transform_up(|n| Ok(Transformed::yes(n.reset_state()?)))
        .expect("rebound chg")
        .data;
    let r_chg = collect_bound_plan_typed(&rebound_chg, &ctx_chg, &pool2).await;
    assert_ne!(r_chg, r1, "changed input data must produce updated results");
    assert_eq!(
        r_chg, exp_chg,
        "rebound cached plan must match SQL on changed data & bounds"
    );
}

/// Verifies cached fused plans rebind fresh execution state cleanly via
/// `reset_state` + `bind_plan_attempt_context` across changed input data,
/// changed runtime bounds, and a fresh cancellation token.
///
/// # Panics
///
/// Panics if second execution diverges or leaves residual pool reservations.
pub(super) async fn run_cached_plan_rebinds_fresh_execution_state() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = build_clickbench_wave2_fixture(&store, &session).await;
    for sql in [
        "SELECT rid, COUNT(DISTINCT uid) AS du, SUM(wid) AS sw FROM t GROUP BY rid",
        "SELECT cid, phrase, COUNT(*) AS c FROM t GROUP BY cid, phrase",
    ] {
        verify_rebind_sql_case(&store, &session, &schema, sql).await;
    }
}

/// Builds a fused plan over `store` bound to `pool` and an execution grant.
async fn build_bound_distinct_plan(
    store: Arc<dyn ObjectStore>,
    session: &VortexSession,
    schema: SchemaRef,
    pool: Arc<dyn MemoryPool>,
    pre_cancel: bool,
) -> (
    Arc<datafusion::execution::TaskContext>,
    Arc<dyn ExecutionPlan>,
) {
    let ctx = register_mem_table(
        store,
        session,
        schema,
        "memory://cleanup/",
        2,
        Arc::clone(&pool),
    );
    let sql = "SELECT rid, COUNT(DISTINCT uid) AS du FROM t GROUP BY rid";
    let plan = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    let grant = crate::oracle::bindings::OracleExecutionGrant::for_test(
        crate::oracle::QueryClass::Analytical,
    );
    if pre_cancel {
        grant.cancellation.cancel();
    }
    bind_plan_attempt_context(
        plan.as_ref(),
        Some(grant.cancellation.clone()),
        Some(Arc::clone(&pool)),
    );
    let task_ctx = crate::oracle::bindings::bind_test_session(
        SessionConfig::new().with_target_partitions(2),
        pool,
        grant,
    );
    (task_ctx, plan)
}

/// Verifies stream drop, token cancellation, and tight-pool OOM settle all
/// reservations back to `0`.
///
/// # Panics
///
/// Panics if cancel/OOM fails to trigger or any reservation leaks.
pub(super) async fn run_stream_drop_cancel_and_oom_release_all_reservations() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = build_clickbench_wave2_fixture(&store, &session).await;

    let drop_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (task_d, plan_d) = build_bound_distinct_plan(
        Arc::clone(&store),
        &session,
        Arc::clone(&schema),
        Arc::clone(&drop_pool),
        false,
    )
    .await;
    let stream = plan_d.execute(0, task_d).expect("exec");
    drop(stream);
    drop(plan_d);
    assert_eq!(drop_pool.reserved(), 0, "stream drop must settle to 0");

    let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (task_c, plan_c) = build_bound_distinct_plan(
        Arc::clone(&store),
        &session,
        Arc::clone(&schema),
        Arc::clone(&cancel_pool),
        true,
    )
    .await;
    let cancel_res = plan_c
        .execute(0, task_c)
        .expect("exec")
        .try_collect::<Vec<_>>()
        .await;
    assert!(cancel_res.is_err(), "cancelled execution must error");
    drop(plan_c);
    assert_eq!(cancel_pool.reserved(), 0, "cancel must settle to 0");

    let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
    let (task_o, plan_o) =
        build_bound_distinct_plan(store, &session, schema, Arc::clone(&oom_pool), false).await;
    let oom_res = collect(plan_o, task_o).await;
    assert!(
        matches!(oom_res, Err(DataFusionError::ResourcesExhausted(_))),
        "expected ResourcesExhausted, got {oom_res:?}"
    );
    assert_eq!(oom_pool.reserved(), 0, "OOM must settle to 0");
}

/// Verifies Step 2: shared owner recovery rejects unrecoverable exhaustion
/// with zero residual reservations, and well-funded high-cardinality
/// partitions run without triggering unnecessary subdivision.
///
/// # Panics
///
/// Panics if tight unrecoverable exhaustion leaks or funded partitions subdivide.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step2_no_table_cap_and_immutable_exhaustion_not_retried() {
    use crate::oracle::engine::owner::{InMemoryPartitionInput, fold_one_round_with_recovery};
    use crate::oracle::engine::region::{GroupKeyKind, OwnerPlan, ResultForm};
    use crate::oracle::engine::{FoldDesc, RecordDesc, SlotKind};

    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc.clone()),
        group_key: GroupKeyKind::SignedInt,
        groups: 64,
        rows: None,
        pbits: 3,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let mut raw = InMemoryPartitionInput::new(desc.words());
    raw.push_block(0, (0..4_000_u64).flat_map(|k| [k, 1]).collect());
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    let err = fold_one_round_with_recovery(
        "step2_exhaustion",
        &plan,
        &raw,
        &[0],
        &tight_pool,
        &CancellationToken::new(),
        |_| Ok(()),
    );
    assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!(tight_pool.reserved(), 0);

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = write_subdivision_fixture(&store, &session).await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let ctx = register_mem_table(
        store,
        &session,
        schema,
        "memory://step2/",
        2,
        Arc::clone(&pool),
    );
    let sql = "SELECT g, COUNT(DISTINCT d) AS dc, SUM(r) AS sr FROM t GROUP BY g";
    let plan = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    let exec = find_distinct_exec_node(&plan).expect("FusedDistinctRidersExec");
    let batches = collect(plan, ctx.task_ctx()).await.expect("collect");
    assert!(!batches.is_empty());
    let m = exec
        .downcast_ref::<FusedDistinctRidersExec>()
        .expect("distinct")
        .distinct_metrics();
    assert_eq!(m.subdivision_retries, 0);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies Step 3: global single `COUNT(DISTINCT x)` with zero riders uses
/// the direct scalar owner count path across empty, all-NULL, and mixed inputs.
///
/// # Panics
///
/// Panics if counts diverge from DataFusion or pool reservations leak.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step3_global_single_distinct_scalar_nulls_and_empty() {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Int64, true)]));
    let cases: [Vec<Option<i64>>; 3] = [
        Vec::new(),
        vec![None; 64],
        vec![Some(1), None, Some(1), Some(2), Some(-5), None, Some(2)],
    ];
    for (idx, vals) in cases.into_iter().enumerate() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(Int64Array::from(vals))])
            .expect("batch");
        write_vortex_batch_to_store(&store, &session, &format!("tbl/c_{idx}.vortex"), &rb).await;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let ctx = register_mem_table(
            store,
            &session,
            Arc::clone(&schema),
            "memory://step3/",
            4,
            Arc::clone(&pool),
        );
        assert_fused_sql_parity(
            &ctx,
            "SELECT COUNT(DISTINCT x) AS dc FROM t",
            "FusedDistinctRidersExec",
            &pool,
        )
        .await;
        assert_eq!(pool.reserved(), 0);
    }
}

/// Verifies Step 4-distinct: grant-aware `plan_t1_budget` gives large inputs
/// multi-MiB L1/L2 storage and compatible common `pbits` across workers.
///
/// # Panics
///
/// Panics if T1 budget collapses to 64 KiB or workers diverge in `pbits`.
#[test]
fn step4_distinct_common_pbits_and_multirecord_blocks() {
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false).expect("layout"));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
    let phase = super::super::ingest::plan_t1_budget(&layout, 1_000_000, 5_000_000, 4, &pool)
        .expect("budget");
    let (pbits, t1_bytes) = (phase.common_pbits, phase.worker_storage_bytes);
    assert!(
        t1_bytes > (256 << 10),
        "expected multi-block T1, got {t1_bytes}"
    );
    assert!((3..=11).contains(&pbits));

    let cancel = CancellationToken::new();
    let w0 = EngineIngestWorker::try_new_with_budget(
        Arc::clone(&layout),
        0,
        1_000_000,
        4,
        phase,
        &pool,
        cancel.clone(),
    )
    .expect("w0");
    let w1 = EngineIngestWorker::try_new_with_budget(layout, 1, 1_000_000, 4, phase, &pool, cancel)
        .expect("w1");
    drop((w0, w1));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies Step 6: when Vortex files cannot prove full-dictionary domain
/// (flat strings), work returns to `MorselScheduler` so workers scan in parallel
/// instead of serializing onto one thread.
///
/// # Panics
///
/// Panics if scan fails parallel overlap, diverges from SQL, or leaks memory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn step6_q05_non_dict_files_scan_via_parallel_morsels() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![Field::new("s", DataType::Utf8, false)]));
    for f in 0..2_usize {
        let vals: Vec<String> = (0..4_096_usize)
            .map(|i| format!("row_key_{f}_{i:05}"))
            .collect();
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringArray::from(vals))])
            .expect("batch");
        write_vortex_batch_to_store(&store, &session, &format!("tbl/flat_{f}.vortex"), &rb).await;
    }

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let ctx = register_mem_table(
        store,
        &session,
        schema,
        "memory://step6/",
        2,
        Arc::clone(&pool),
    );
    let sql = "SELECT COUNT(DISTINCT s) AS dc FROM t";
    let base = collect(
        ctx.sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
        ctx.task_ctx(),
    )
    .await
    .expect("base");
    let fused = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    let probe = ParallelScanProbe::with_overlap_barrier(2);
    let got = collect(attach_scan_probe(fused, &probe), ctx.task_ctx())
        .await
        .expect("fused");
    assert_eq!(
        collect_typed_results(&got[0].schema(), &got, false),
        collect_typed_results(&base[0].schema(), &base, false)
    );
    assert!(probe.peak_concurrent.load(Ordering::SeqCst) >= 2);
    assert_eq!(probe.full_dict_files_admitted.load(Ordering::SeqCst), 0);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies cardinality- and skew-aware group routing decisions in `scan.rs`.
///
/// # Panics
///
/// Panics if routing decisions diverge from balanced/skewed cost bounds.
#[test]
fn group_routing_cardinality_and_skew_contract() {
    use super::super::{should_route_by_group, should_route_by_group_skewed};

    assert!(!should_route_by_group(0, 3, 0, true));
    assert!(should_route_by_group(1, 3, 1_000_000, false));
    assert!(should_route_by_group(1 << 16, 3, 1 << 17, true));
    assert!(should_route_by_group(1 << 20, 6, 8_000_000, true));
    assert!(!should_route_by_group(1024, 3, 8_000_000, true));
    assert!(!should_route_by_group(64, 3, 1 << 20, true));
    assert!(should_route_by_group_skewed(
        7140,
        3,
        5_396_529,
        true,
        65_536 / 8
    ));
    assert!(!should_route_by_group_skewed(
        7140, 3, 5_396_529, true, 51_707
    ));
}

/// Verifies `FullDictSliceTask` queue growth is charged against `FusedReservation`
/// before pushing and refused cleanly when pool headroom is exhausted.
///
/// # Panics
///
/// Panics if growth bypasses the memory pool or leaves residual reservations.
#[test]
fn dict_task_queue_reservation_refuses_before_growth() {
    use super::super::FullDictSliceTask;
    use crate::oracle::fused::memory::FusedReservation;

    let item_bytes = size_of::<FullDictSliceTask>();
    assert!(item_bytes > 0);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(item_bytes * 4));
    let mut res = FusedReservation::new("dict_queue_test", &pool);
    let mut tasks: Vec<FullDictSliceTask> = Vec::new();
    res.reserve_list(&mut tasks, 2)
        .expect("initial dict queue reservation fits");
    assert!(pool.reserved() >= tasks.capacity() * item_bytes);
    let cap_before = tasks.capacity();
    let err = res.reserve_list(&mut tasks, cap_before + 16);
    assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!(tasks.capacity(), cap_before);
    drop(tasks);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Three distinct arguments with an all-NULL middle argument and a floating
/// `SUM` rider: the rider folds only through tag zero, so the duplicated
/// third-argument identity never re-folds `1e308` into an overflow, and the
/// fused result matches DataFusion exactly.
///
/// # Panics
///
/// Panics if planning or execution fails, results diverge, or reservations leak.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn null_middle_distinct_tag_keeps_float_sum_exact() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int64, false),
        Field::new("a", DataType::Int64, true),
        Field::new("b", DataType::Int64, true),
        Field::new("c", DataType::Int64, true),
        Field::new("x", DataType::Float64, true),
    ]));
    let rb = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 1, 1])),
            Arc::new(Int64Array::from(vec![1, 1, 2])),
            Arc::new(Int64Array::from(vec![None::<i64>; 3])),
            Arc::new(Int64Array::from(vec![7, 8, 7])),
            Arc::new(Float64Array::from(vec![1e308, -1e308, 1e308])),
        ],
    )
    .expect("rb");
    write_vortex_batch_to_store(&store, &session, "tbl/n.vortex", &rb).await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let ctx = register_mem_table(
        store,
        &session,
        schema,
        "memory://null-tag/",
        1,
        Arc::clone(&pool),
    );
    let sql = "SELECT g, COUNT(DISTINCT a) AS da, COUNT(DISTINCT b) AS db, \
               COUNT(DISTINCT c) AS dc, SUM(x) AS sx FROM t GROUP BY g";
    assert_fused_sql_parity(&ctx, sql, "FusedDistinctRidersExec", &pool).await;
    let batches = ctx
        .sql(sql)
        .await
        .expect("sql")
        .collect()
        .await
        .expect("collect");
    let sx = batches[0]
        .column(4)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("f64");
    assert_eq!(sx.value(0), 1e308);
    assert_eq!(pool.reserved(), 0);
}

/// An empty filtered partition beside a populated sibling emits Partial
/// list/accumulator state, so `Final` merges `COUNT(DISTINCT)` and `AVG`
/// exactly as unfused DataFusion does.
///
/// # Panics
///
/// Panics if planning or execution fails, results diverge, or reservations leak.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_partial_partition_merges_through_final() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int64, false),
        Field::new("u", DataType::Int64, true),
        Field::new("v", DataType::Int64, true),
        Field::new("keep", DataType::Int64, false),
    ]));
    for f in 0..2_i64 {
        let g: Vec<i64> = (0..64).map(|i| i % 4).collect();
        let u: Vec<i64> = (0..64).map(|i| i % 9).collect();
        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(g)),
                Arc::new(Int64Array::from(u)),
                Arc::new(Int64Array::from((0..64).collect::<Vec<i64>>())),
                Arc::new(Int64Array::from(vec![1 - f; 64])),
            ],
        )
        .expect("rb");
        write_vortex_batch_to_store(&store, &session, &format!("tbl/p{f}.vortex"), &rb).await;
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let ctx = register_mem_table(
        store,
        &session,
        Arc::clone(&schema),
        "memory://empty-pf/",
        2,
        Arc::clone(&pool),
    );
    let sql = "SELECT g, COUNT(DISTINCT u) AS du, AVG(v) AS av, COUNT(*) AS c \
               FROM t WHERE keep = 1 GROUP BY g";
    let base = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let base_schema = base.schema();
    let expected = collect(base, ctx.task_ctx()).await.expect("base");
    let raw = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::fuse_partial_worker_stages(raw);
    assert!(super::plan_contains_fused_distinct_mode(
        &fused,
        AggregateOutputMode::Partial
    ));
    let got = collect(fused, ctx.task_ctx())
        .await
        .expect("fused Partial->Final");
    assert_eq!(
        collect_typed_results(&base_schema, &got, false),
        collect_typed_results(&base_schema, &expected, false)
    );
    assert_eq!(
        collect_typed_results(&base_schema, &got, false).rows.len(),
        4
    );
    assert_eq!(pool.reserved(), 0);
}
