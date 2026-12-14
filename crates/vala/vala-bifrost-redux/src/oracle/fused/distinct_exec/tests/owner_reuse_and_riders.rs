//! End-to-end SQL tests over persisted Vortex files proving Q08/Q09 distinct
//! owner sizing/reuse, exact rider multiplicity semantics, bounded subdivision
//! under tight pool pressure, forced hash collisions, composite Q11 retention,
//! and active-stream cancellation settlement.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use arrow::array::{Array as _, Float64Array, Int32Array, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::{SessionConfig, SessionContext};
use futures_util::StreamExt as _;
use object_store::ObjectStore;
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use tokio::sync::{Notify, watch};
use url::Url;
use vortex::array::IntoArray as _;
use vortex::arrow::ArrowSessionExt as _;
use vortex::file::WriteOptionsSessionExt as _;
use vortex::io::object_store::ObjectStoreWrite;
use vortex::session::VortexSession;
use vortex_datafusion::VortexFormat;

use super::super::{FusedDistinctRidersExec, ParallelScanProbe};
use crate::oracle::fused::planner::fuse_vortex_plans;
use crate::oracle::fused::test_support::{ControlledObjectStore, PeakTrackingPool};

/// Recursively locates the first [`FusedDistinctRidersExec`] node in `plan`.
fn find_distinct_exec(plan: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    if plan.downcast_ref::<FusedDistinctRidersExec>().is_some() {
        return Some(Arc::clone(plan));
    }
    for child in plan.children() {
        if let Some(found) = find_distinct_exec(child) {
            return Some(found);
        }
    }
    None
}

/// Persists `batch` as a Vortex file at `rel_path` in `store`.
async fn write_vortex_file(
    store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
    rel_path: &str,
    batch: &RecordBatch,
) {
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let path = ObjectPath::from(rel_path);
    let mut writer = ObjectStoreWrite::new(Arc::clone(store), &path)
        .await
        .expect("open vortex writer");
    session
        .write_options()
        .write(&mut writer, arr.into_array().to_array_stream())
        .await
        .expect("write vortex");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("shutdown vortex writer");
}

/// Builds a [`SessionContext`] registered on `table_name` backed by `store`.
fn make_sql_ctx(
    store: Arc<dyn ObjectStore>,
    session: &VortexSession,
    schema: &Arc<Schema>,
    prefix: &str,
    pool: Arc<dyn MemoryPool>,
    width: usize,
) -> SessionContext {
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(pool)
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(&Url::parse("memory://g4-distinct/").expect("url"), store);
    let ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(width),
        runtime,
    );
    let format = Arc::new(VortexFormat::new(session.clone()));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url =
        ListingTableUrl::parse(format!("memory://g4-distinct/{prefix}/")).expect("table url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(schema)),
        )
        .expect("listing table"),
    );
    ctx.register_table("t", table).expect("register t");
    ctx
}

/// Plans `sql` through `fuse_vortex_plans` and returns `(plan, distinct_exec_node)`.
async fn plan_fused_distinct(
    ctx: &SessionContext,
    sql: &str,
) -> (Arc<dyn ExecutionPlan>, Arc<dyn ExecutionPlan>) {
    let base = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("physical plan");
    let fused = fuse_vortex_plans(base);
    let exec = find_distinct_exec(&fused).expect("FusedDistinctRidersExec must be selected");
    (fused, exec)
}

/// Downcasts an [`ExecutionPlan`] node to [`FusedDistinctRidersExec`].
fn as_distinct_exec(node: &Arc<dyn ExecutionPlan>) -> &FusedDistinctRidersExec {
    node.downcast_ref::<FusedDistinctRidersExec>()
        .expect("node must be FusedDistinctRidersExec")
}

/// Normalizes `(Option<i64>, i64)` grouped distinct count rows into a sorted map.
fn collect_i64_count_map(batches: &[RecordBatch]) -> BTreeMap<Option<i64>, i64> {
    let mut map = BTreeMap::new();
    for b in batches {
        let g = b.column(0);
        let c = b
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count col");
        for r in 0..b.num_rows() {
            let key = if g.is_null(r) {
                None
            } else if let Some(a) = g.as_any().downcast_ref::<Int32Array>() {
                Some(i64::from(a.value(r)))
            } else {
                Some(
                    g.as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("i64 key")
                        .value(r),
                )
            };
            map.insert(key, c.value(r));
        }
    }
    map
}

/// Persists 4 skewed multi-width Vortex files for Q08/Q09/Q11 tests and
/// returns `(store, schema, non_null_rows)`.
async fn build_q08_q09_fixture(
    session: &VortexSession,
) -> (Arc<dyn ObjectStore>, Arc<Schema>, u64) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("g_narrow", DataType::Int32, true),
        Field::new("g_wide", DataType::Int64, true),
        Field::new("v_narrow", DataType::Int32, true),
        Field::new("v_wide", DataType::Int64, true),
        Field::new("model", DataType::Utf8, true),
    ]));
    let mut non_null_rows = 0_u64;
    for part in 0..4_i32 {
        let mut g_narrow = Vec::with_capacity(2_048);
        let mut g_wide = Vec::with_capacity(2_048);
        let mut v_narrow = Vec::with_capacity(2_048);
        let mut v_wide = Vec::with_capacity(2_048);
        let mut model = Vec::with_capacity(2_048);
        for i in 0..2_048_i32 {
            let g = if i % 4 == 0 { 0 } else { (i + part * 17) % 128 };
            let val = if i % 31 == 0 {
                None
            } else {
                non_null_rows += 1;
                Some((i % 19) + (g % 5))
            };
            g_narrow.push(Some(g));
            g_wide.push(Some(i64::from(g) * 100_000_000_000_i64 - 500_000_i64));
            v_narrow.push(val);
            v_wide.push(val.map(|v| i64::from(v) * 1_000_000_000_i64));
            model.push(Some(format!("m-{:02}", g % 16)));
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(g_narrow)),
                Arc::new(Int64Array::from(g_wide)),
                Arc::new(Int32Array::from(v_narrow)),
                Arc::new(Int64Array::from(v_wide)),
                Arc::new(StringArray::from(model)),
            ],
        )
        .expect("batch");
        write_vortex_file(&store, session, &format!("q08/p-{part}.vortex"), &batch).await;
    }
    (store, schema, non_null_rows)
}

/// Verifies composite Q11 execution and forced composite hash-collision parity.
async fn verify_q11_and_forced_collision(
    ctx: &SessionContext,
    ref_ctx: &SessionContext,
    pool: &PeakTrackingPool,
) {
    let sql_q11 = "SELECT g_narrow, model, COUNT(DISTINCT v_wide) AS u \
                   FROM t WHERE model <> '' GROUP BY g_narrow, model ORDER BY u DESC, g_narrow ASC LIMIT 10";
    let ref_q11 = collect(
        ref_ctx
            .sql(sql_q11)
            .await
            .expect("q11 sql")
            .create_physical_plan()
            .await
            .expect("q11 plan"),
        ref_ctx.task_ctx(),
    )
    .await
    .expect("ref q11");
    let sql_q11_full = "SELECT g_narrow, model, COUNT(DISTINCT v_wide) AS u \
                        FROM t WHERE model <> '' GROUP BY g_narrow, model";
    let ref_q11_full = collect(
        ref_ctx
            .sql(sql_q11_full)
            .await
            .expect("q11 full sql")
            .create_physical_plan()
            .await
            .expect("q11 full plan"),
        ref_ctx.task_ctx(),
    )
    .await
    .expect("ref q11 full");
    let (fused_q11, q11_exec) = plan_fused_distinct(ctx, sql_q11).await;
    let probe = Arc::new(ParallelScanProbe {
        forced_composite_hash: Some(0xDEAD_BEEF_CAFE_1234),
        ..ParallelScanProbe::default()
    });
    let forced_q11 = as_distinct_exec(&q11_exec).with_scan_probe(Arc::clone(&probe));
    let fused_q11_batches = collect(fused_q11, ctx.task_ctx()).await.expect("fused q11");
    let forced_q11_batches = collect(forced_q11, ctx.task_ctx())
        .await
        .expect("forced collision q11");
    assert_eq!(
        extract_q11_triples(&fused_q11_batches),
        extract_q11_triples(&ref_q11)
    );
    let mut forced_rows = extract_q11_triples(&forced_q11_batches);
    let mut full_ref_rows = extract_q11_triples(&ref_q11_full);
    forced_rows.sort();
    full_ref_rows.sort();
    assert_eq!(forced_rows, full_ref_rows);
    drop((fused_q11_batches, forced_q11_batches));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies wide-key Q09 owner-scratch reuse, zero redundant rehashes or
/// rescattering, and zero pool residual against DataFusion reference results.
async fn verify_q09_wide_owner_reuse(
    ctx: &SessionContext,
    ref_ctx: &SessionContext,
    pool: &PeakTrackingPool,
    non_null_rows: u64,
) {
    let sql_wide = "SELECT g_wide, COUNT(DISTINCT v_wide) AS u FROM t GROUP BY g_wide";
    let ref_wide = collect_i64_count_map(
        &collect(
            ref_ctx
                .sql(sql_wide)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan"),
            ref_ctx.task_ctx(),
        )
        .await
        .expect("collect ref wide"),
    );
    let (fused_wide, wide_exec) = plan_fused_distinct(ctx, sql_wide).await;
    let wide_batches = collect(fused_wide, ctx.task_ctx())
        .await
        .expect("collect fused wide");
    assert_eq!(collect_i64_count_map(&wide_batches), ref_wide);
    let mw = as_distinct_exec(&wide_exec).distinct_metrics();
    assert!(mw.emitted_pairs < non_null_rows && mw.owner_scratch_reuses > 0);
    assert_eq!(mw.rehashes, 0);
    assert_eq!(mw.rescattered_pairs, 0);
    drop(wide_batches);
    assert_eq!(pool.reserved(), 0);
}

/// Runs the Q08/Q09 narrow & wide key owner-reuse, repeated-pair suppression,
/// composite Q11, and forced-collision SQL verification suite.
pub(super) async fn run_q08_q09_owner_reuse_suite() {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let (store, schema, non_null_rows) = build_q08_q09_fixture(&session).await;

    let sql_narrow = "SELECT g_narrow, COUNT(DISTINCT v_narrow) AS u FROM t GROUP BY g_narrow";
    let ref_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
    let ref_ctx = make_sql_ctx(Arc::clone(&store), &session, &schema, "q08", ref_pool, 2);
    let ref_plan = ref_ctx
        .sql(sql_narrow)
        .await
        .expect("ref sql")
        .create_physical_plan()
        .await
        .expect("ref plan");
    let ref_map = collect_i64_count_map(
        &collect(ref_plan, ref_ctx.task_ctx())
            .await
            .expect("collect ref"),
    );

    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        128 << 20,
    ))));
    let ctx = make_sql_ctx(
        Arc::clone(&store),
        &session,
        &schema,
        "q08",
        Arc::clone(&pool) as Arc<dyn MemoryPool>,
        2,
    );
    let (fused_plan, distinct_exec) = plan_fused_distinct(&ctx, sql_narrow).await;
    let fused_batches = collect(fused_plan, ctx.task_ctx())
        .await
        .expect("collect fused narrow");
    assert_eq!(collect_i64_count_map(&fused_batches), ref_map);

    let m = as_distinct_exec(&distinct_exec).distinct_metrics();
    assert_eq!(m.input_rows, 8_192);
    assert_eq!(m.qualifying_rows, 8_192);
    assert!(m.local_duplicate_hits > 0, "expected local duplicate hits");
    assert!(
        m.emitted_pairs < non_null_rows,
        "expected emitted_pairs ({}) < qualifying non-null rows ({non_null_rows})",
        m.emitted_pairs
    );
    assert!(m.owner_partition_rows > 0 && m.owner_partition_bytes > 0);
    assert!(m.owner_scratch_capacity > 0 && m.owner_scratch_reuses > 0);
    assert!(m.dedup_occupancy > 0);
    assert_eq!(m.rehashes, 0, "expected zero redundant rehashes");
    assert_eq!(m.rescattered_pairs, 0, "expected zero redundant rescatter");
    drop(fused_batches);
    assert_eq!(pool.reserved(), 0);

    verify_q09_wide_owner_reuse(&ctx, &ref_ctx, &pool, non_null_rows).await;
    verify_unequal_mixed_layout_sizing_and_narrow_keys(&session).await;
    verify_q11_and_forced_collision(&ctx, &ref_ctx, &pool).await;
}

/// Persists a strongly unequal mixed-layout Vortex fixture (`v_narrow` high
/// cardinality `I32`, `model` tiny cardinality `Utf8`) for constrained SQL
/// execution under a live sibling reservation.
async fn build_unequal_mixed_fixture(
    session: &VortexSession,
) -> (Arc<dyn ObjectStore>, Arc<Schema>, usize) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("g_narrow", DataType::Int32, true),
        Field::new("g_wide", DataType::Int64, true),
        Field::new("v_narrow", DataType::Int32, true),
        Field::new("model", DataType::Utf8, true),
    ]));
    let rows = 16_384_usize;
    let mut g_narrow = Vec::with_capacity(rows);
    let mut g_wide = Vec::with_capacity(rows);
    let mut v_narrow = Vec::with_capacity(rows);
    let mut model = Vec::with_capacity(rows);
    for i in 0..rows {
        let g = i32::try_from(i % 8).expect("group fits i32");
        g_narrow.push(Some(g));
        g_wide.push(Some(i64::from(g) * 100_000_000_000_i64 - 500_000_i64));
        v_narrow.push(Some(i32::try_from(i).expect("value fits i32")));
        model.push(Some(if i % 2 == 0 { "m0" } else { "m1" }));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(g_narrow)),
            Arc::new(Int64Array::from(g_wide)),
            Arc::new(Int32Array::from(v_narrow)),
            Arc::new(StringArray::from(model)),
        ],
    )
    .expect("unequal mixed batch");
    write_vortex_file(&store, session, "unequal/p-0.vortex", &batch).await;
    (store, schema, rows)
}

/// Runs one unequal mixed-layout SQL query under a constrained pool while a
/// live sibling reservation holds `sibling_hold` bytes across execution,
/// ensuring remaining headroom is strictly below `old_inflated`.
async fn run_constrained_unequal_mixed_sql(
    store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
    schema: &Arc<Schema>,
    ref_ctx: &SessionContext,
    group_col: &str,
    old_inflated: usize,
) {
    use crate::oracle::memory::TrackedReservation;

    let sibling_hold = 64 << 10;
    let pool_cap = sibling_hold + old_inflated - 1;
    let constrained_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        pool_cap,
    ))));
    let mut sibling_res = TrackedReservation::new(
        "unequal_mixed_layout_live_sibling",
        &(Arc::clone(&constrained_pool) as Arc<dyn MemoryPool>),
    );
    sibling_res
        .sync_exact(sibling_hold)
        .expect("hold sibling reservation across SQL execution");
    let mut probe_res = TrackedReservation::new(
        "unequal_old_inflated_probe",
        &(Arc::clone(&constrained_pool) as Arc<dyn MemoryPool>),
    );
    assert!(
        matches!(
            probe_res.sync_exact(old_inflated),
            Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
        ),
        "old inflated estimate ({old_inflated}) must not fit alongside live sibling"
    );
    drop(probe_res);
    assert_eq!(constrained_pool.reserved(), sibling_hold);

    let tight_ctx = make_sql_ctx(
        Arc::clone(store),
        session,
        schema,
        "unequal",
        Arc::clone(&constrained_pool) as Arc<dyn MemoryPool>,
        1,
    );
    let sql_mixed = format!(
        "SELECT {group_col}, COUNT(DISTINCT v_narrow) AS c_i32, COUNT(DISTINCT model) AS c_str \
         FROM t GROUP BY {group_col}"
    );
    let ref_batches = collect(
        ref_ctx
            .sql(&sql_mixed)
            .await
            .expect("mixed ref sql")
            .create_physical_plan()
            .await
            .expect("mixed ref plan"),
        ref_ctx.task_ctx(),
    )
    .await
    .expect("collect mixed ref");
    let (fused_plan, exec) = plan_fused_distinct(&tight_ctx, &sql_mixed).await;
    let fused_batches = collect(fused_plan, tight_ctx.task_ctx())
        .await
        .unwrap_or_else(|e| {
            panic!("unequal mixed SQL for {group_col} must succeed under constrained pool: {e}")
        });
    assert_eq!(
        collect_mixed_two_count_map(&fused_batches),
        collect_mixed_two_count_map(&ref_batches),
        "mixed-layout SQL parity mismatch for {group_col}"
    );
    let m = as_distinct_exec(&exec).distinct_metrics();
    assert!(m.owner_scratch_capacity > 0);
    assert!(
        m.owner_scratch_capacity < u64::try_from(old_inflated).unwrap_or(u64::MAX),
        "owner_scratch_capacity ({}) must stay below old inflated estimate ({old_inflated})",
        m.owner_scratch_capacity
    );
    assert_eq!(m.rehashes, 0);
    assert_eq!(m.rescattered_pairs, 0);
    drop(fused_batches);
    assert_eq!(
        constrained_pool.reserved(),
        sibling_hold,
        "query reservations must settle while live sibling remains held"
    );
    drop(sibling_res);
    assert_eq!(constrained_pool.reserved(), 0);
}

/// Verifies strongly unequal mixed-layout pair sizing (eliminating largest-lane
/// multiplication), executes unequal mixed-layout production SQL for both
/// narrow `Int32` and wide `Int64` group keys *while* a live sibling
/// reservation constrains pool headroom below the old inflated bound, and
/// asserts exact SQL parity and complete settlement.
async fn verify_unequal_mixed_layout_sizing_and_narrow_keys(session: &VortexSession) {
    use crate::oracle::fused::distinct::{
        estimate_dict_pair_region_bytes, estimate_typed_pair_region_bytes,
    };
    use crate::oracle::fused::merge::{Int32GroupKey, Int64GroupKey};

    assert!(size_of::<Int32GroupKey>() < size_of::<Int64GroupKey>());
    let (store, schema, rows) = build_unequal_mixed_fixture(session).await;
    let unequal = [rows, 0, 0, 16];
    let payload = 16_usize;

    let narrow_exact = estimate_typed_pair_region_bytes::<Int32GroupKey>(unequal, payload);
    let wide_exact = estimate_typed_pair_region_bytes::<Int64GroupKey>(unequal, payload);
    let narrow_large_only = estimate_typed_pair_region_bytes::<Int32GroupKey>([rows, 0, 0, 0], 0);
    let narrow_old_inflated = narrow_large_only.saturating_mul(2).saturating_add(payload);
    assert!(
        narrow_exact < narrow_old_inflated,
        "exact mixed-layout sizing ({narrow_exact}) must stay below old inflated estimate ({narrow_old_inflated})"
    );
    assert!(
        narrow_exact < wide_exact,
        "narrow Int32GroupKey estimate ({narrow_exact}) must be strictly smaller than Int64GroupKey ({wide_exact})"
    );

    let dict_exact = estimate_dict_pair_region_bytes(unequal, payload);
    let dict_large_only = estimate_dict_pair_region_bytes([rows, 0, 0, 0], 0);
    let dict_old_inflated = dict_large_only.saturating_mul(2).saturating_add(payload);
    assert!(dict_exact < dict_old_inflated);

    let ref_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
    let ref_ctx = make_sql_ctx(Arc::clone(&store), session, &schema, "unequal", ref_pool, 2);
    let wide_old_inflated = estimate_typed_pair_region_bytes::<Int64GroupKey>([rows, 0, 0, 0], 0)
        .saturating_mul(2)
        .saturating_add(payload);

    for (group_col, old_inflated) in [
        ("g_narrow", narrow_old_inflated),
        ("g_wide", wide_old_inflated),
    ] {
        run_constrained_unequal_mixed_sql(
            &store,
            session,
            &schema,
            &ref_ctx,
            group_col,
            old_inflated,
        )
        .await;
    }
}

/// Extracts `(Option<i64> -> (c_i32, c_str))` rows from mixed-layout queries.
fn collect_mixed_two_count_map(batches: &[RecordBatch]) -> BTreeMap<Option<i64>, (i64, i64)> {
    let mut map = BTreeMap::new();
    for b in batches {
        let g = b.column(0);
        let c1 = b
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c_i32");
        let c2 = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c_str");
        for r in 0..b.num_rows() {
            let key = if g.is_null(r) {
                None
            } else if let Some(a) = g.as_any().downcast_ref::<Int32Array>() {
                Some(i64::from(a.value(r)))
            } else {
                Some(
                    g.as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("i64 key")
                        .value(r),
                )
            };
            map.insert(key, (c1.value(r), c2.value(r)));
        }
    }
    map
}

/// Extracts `(Option<i32>, Option<String>, i64)` rows from Q11 batches.
fn extract_q11_triples(batches: &[RecordBatch]) -> Vec<(Option<i32>, Option<String>, i64)> {
    let mut rows = Vec::new();
    for b in batches {
        let c0 = b
            .column(0)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("c0");
        let c1 = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("c1");
        let c2 = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c2");
        for r in 0..b.num_rows() {
            rows.push((
                (!c0.is_null(r)).then(|| c0.value(r)),
                (!c1.is_null(r)).then(|| c1.value(r).to_owned()),
                c2.value(r),
            ));
        }
    }
    rows
}

/// Writes the 4-part rider multiplicity fixture covering NULL-only groups,
/// negative/large values, skewed high-cardinality distinct keys, and repeated
/// pairs.
async fn write_rider_multiplicity_fixture(
    store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
    schema: &SchemaRef,
) {
    for part in 0..4_i64 {
        let mut grp = Vec::with_capacity(2_048);
        let mut dist_v = Vec::with_capacity(2_048);
        let mut rider_x = Vec::with_capacity(2_048);
        for i in 0..2_048_i64 {
            if i < 16 {
                grp.push(Some(999));
                dist_v.push(None);
                rider_x.push(if i % 4 == 0 { None } else { Some(100 + i) });
            } else if i < 64 {
                grp.push(Some(-1));
                dist_v.push(Some(i64::from(i32::MIN + 1) + (i % 3)));
                rider_x.push(Some(if i % 2 == 0 {
                    -1_000_000_000_000_i64
                } else {
                    1_000_000_000_010_i64
                }));
            } else if i < 1_664 {
                grp.push(Some(0));
                dist_v.push(Some(part * 10_000 + i));
                rider_x.push(Some(7));
            } else {
                let g = 1 + (i % 16);
                grp.push(Some(g));
                dist_v.push(Some(i % 5));
                rider_x.push(if i % 7 == 0 { None } else { Some(g * 10) });
            }
        }
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from(grp)),
                Arc::new(Int64Array::from(dist_v)),
                Arc::new(Int64Array::from(rider_x)),
            ],
        )
        .expect("rider batch");
        write_vortex_file(store, session, &format!("riders/p-{part}.vortex"), &batch).await;
    }
}

/// Sweeps tight memory-pool limits over the persisted rider multiplicity SQL
/// query, REQUIRING at least one tight limit to complete successfully AFTER
/// positive `bounded_insert_failures` and `subdivision_retries` with exact
/// original rider multiplicities, zero rescatter, zero rehashes, and zero
/// residual reservations.
async fn assert_rider_tight_budget_sweep(
    store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
    schema: &SchemaRef,
    sql: &str,
    ref_rows: &RiderRowMap,
    peak: usize,
) {
    assert!(peak > 0);
    let mut saw_subdivided_success = false;
    let step_ratios = [25_usize, 35, 42, 48, 54, 60, 66, 72, 78, 84, 90, 95];
    for pct in step_ratios {
        let limit = (peak * pct) / 100;
        let tight = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            limit,
        ))));
        let tight_ctx = make_sql_ctx(
            Arc::clone(store),
            session,
            schema,
            "riders",
            Arc::clone(&tight) as Arc<dyn MemoryPool>,
            2,
        );
        let (plan, exec) = plan_fused_distinct(&tight_ctx, sql).await;
        match collect(plan, tight_ctx.task_ctx()).await {
            Ok(batches) => {
                assert_eq!(&collect_rider_rows(&batches), ref_rows);
                let m = as_distinct_exec(&exec).distinct_metrics();
                assert_eq!(m.rescattered_pairs, 0);
                assert_eq!(m.rehashes, 0);
                if m.bounded_insert_failures > 0 && m.subdivision_retries > 0 {
                    saw_subdivided_success = true;
                }
                drop(batches);
            }
            Err(err) => {
                assert!(matches!(
                    err.find_root(),
                    datafusion::error::DataFusionError::ResourcesExhausted(_)
                ));
            }
        }
        assert!(tight.peak_reserved() <= limit);
        assert_eq!(tight.reserved(), 0);
    }
    assert!(
        saw_subdivided_success,
        "tight budget sweep over persisted SQL fixture must complete successfully after positive bounded_insert_failures and subdivision_retries (peak={peak})"
    );
}

/// Positive control proving `rescattered_pairs` instruments actual merge-side
/// destination writes through the shared `append_scatter_burst` / `write_block`
/// writer, ignores ingest writes outside merge scope, and never double-counts
/// across repeated flushes.
fn verify_rescattered_pairs_positive_control() {
    use crate::oracle::fused::distinct::{
        DistinctExecutionMetrics, DistinctPair, GroupFoldScratch, MergeRescatterScope,
        append_scatter_burst,
    };
    use crate::oracle::fused::merge::Int64GroupKey;

    let mut scratch = GroupFoldScratch::<Int64GroupKey>::from_sizes([0, 16, 0, 0], 4_096);
    let metrics = DistinctExecutionMetrics::default();
    let pairs: Vec<DistinctPair<Int64GroupKey, i64>> = (0..7_i64)
        .map(|i| DistinctPair::new(Int64GroupKey(Some(i)), i, i.cast_unsigned()))
        .collect();

    // Outside a merge scope (ingest), shared-writer calls must not count as rescatter.
    let mut ingest_active = Vec::new();
    let mut ingest_completed = Vec::new();
    append_scatter_burst(&mut ingest_active, &mut ingest_completed, 4, &pairs, None)
        .expect("ingest scatter burst");
    scratch.flush_metrics(&metrics);
    assert_eq!(metrics.snapshot().rescattered_pairs, 0);

    // Inside a merge scope, a redundant write through the shared writer must
    // report the exact written pair delta across both multi-block and fast-path writes.
    let _merge_scope = MergeRescatterScope::enter();
    let mut active = Vec::new();
    let mut completed = Vec::new();
    append_scatter_burst(&mut active, &mut completed, 4, &pairs, None)
        .expect("forced merge-side multi-block write");
    scratch.flush_metrics(&metrics);
    assert_eq!(
        completed.iter().map(Vec::len).sum::<usize>() + active.len(),
        7
    );
    assert_eq!(
        metrics.snapshot().rescattered_pairs,
        7,
        "positive control: merge-side writes through append_scatter_burst/write_block must increment rescattered_pairs"
    );
    // Repeated flush without new writes must not double-count.
    scratch.flush_metrics(&metrics);
    assert_eq!(metrics.snapshot().rescattered_pairs, 7);

    // Fast-path write into available tail capacity reports exact +3 delta.
    let extra: Vec<DistinctPair<Int64GroupKey, i64>> = (7..10_i64)
        .map(|i| DistinctPair::new(Int64GroupKey(Some(i)), i, i.cast_unsigned()))
        .collect();
    append_scatter_burst(&mut active, &mut completed, 4, &extra, None)
        .expect("forced merge-side fast-path write");
    scratch.flush_metrics(&metrics);
    assert_eq!(metrics.snapshot().rescattered_pairs, 10);
}

/// Parks an active fused distinct stream behind a closed read gate, drops the
/// stream, and asserts active store ops and pool reservations settle to zero.
async fn assert_rider_active_stream_cancellation(
    store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
    schema: &SchemaRef,
    plan_ctx: &SessionContext,
    sql: &str,
) {
    let park_ready = Arc::new(Notify::new());
    let (_release_tx, release_rx) = watch::channel(false);
    let controlled = Arc::new(
        ControlledObjectStore::with_overlap_barrier(Arc::clone(store), 0).with_park_gate(
            1,
            Arc::clone(&park_ready),
            release_rx,
        ),
    );
    let cancel_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        128 << 20,
    ))));
    let cancel_ctx = make_sql_ctx(
        Arc::clone(&controlled) as Arc<dyn ObjectStore>,
        session,
        schema,
        "riders",
        Arc::clone(&cancel_pool) as Arc<dyn MemoryPool>,
        2,
    );
    let (cancel_plan, _) = plan_fused_distinct(plan_ctx, sql).await;
    let mut stream = cancel_plan
        .execute(0, cancel_ctx.task_ctx())
        .expect("execute");
    let poll_fut = stream.next();
    tokio::pin!(poll_fut);
    tokio::select! {
        _ = &mut poll_fut => panic!("stream must stay parked while read gate is closed"),
        () = park_ready.notified() => {}
    }
    drop(stream);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while controlled.current_active() != 0 || cancel_pool.reserved() != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "cancelled distinct stream failed to settle (active={}, reserved={})",
            controlled.current_active(),
            cancel_pool.reserved()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Runs the rider multiplicity (`COUNT(*)`, `COUNT(x)`, `SUM`, `AVG`),
/// NULL-only groups, negative/large values, tight-budget bounded subdivision,
/// and active-stream cancellation settlement suite.
pub(super) async fn run_rider_multiplicity_and_pressure_suite() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, true),
        Field::new("dist_v", DataType::Int64, true),
        Field::new("rider_x", DataType::Int64, true),
    ]));
    write_rider_multiplicity_fixture(&store, &session, &schema).await;

    let sql = "SELECT grp, COUNT(DISTINCT dist_v) AS dc, COUNT(*) AS c_all, \
               COUNT(rider_x) AS c_x, SUM(rider_x) AS s_x, AVG(rider_x) AS a_x \
               FROM t GROUP BY grp";
    let ref_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
    let ref_ctx = make_sql_ctx(Arc::clone(&store), &session, &schema, "riders", ref_pool, 2);
    let ref_rows = collect_rider_rows(
        &collect(
            ref_ctx
                .sql(sql)
                .await
                .expect("ref sql")
                .create_physical_plan()
                .await
                .expect("ref plan"),
            ref_ctx.task_ctx(),
        )
        .await
        .expect("ref collect"),
    );
    let g999 = ref_rows.get(&Some(999)).expect("NULL-only group 999");
    assert_eq!(g999.0, 0);
    assert_eq!(g999.1, 64);

    let generous = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        128 << 20,
    ))));
    let ctx = make_sql_ctx(
        Arc::clone(&store),
        &session,
        &schema,
        "riders",
        Arc::clone(&generous) as Arc<dyn MemoryPool>,
        2,
    );
    let (fused_plan, distinct_exec) = plan_fused_distinct(&ctx, sql).await;
    let fused_batches = collect(fused_plan, ctx.task_ctx())
        .await
        .expect("fused rider collect");
    assert_eq!(collect_rider_rows(&fused_batches), ref_rows);
    let m = as_distinct_exec(&distinct_exec).distinct_metrics();
    assert_eq!(m.qualifying_rows, 8_192);
    assert_eq!(m.rider_contributions, 8_192 * 4);
    assert_eq!(m.rescattered_pairs, 0);
    drop(fused_batches);
    assert_eq!(generous.reserved(), 0);

    verify_rescattered_pairs_positive_control();
    assert_rider_tight_budget_sweep(
        &store,
        &session,
        &schema,
        sql,
        &ref_rows,
        generous.peak_reserved(),
    )
    .await;
    assert_rider_active_stream_cancellation(&store, &session, &schema, &ctx, sql).await;
}

/// Canonical grouped rider result map keyed by optional group value:
/// `(distinct_count, count_all, count_non_null, sum_x, avg_f64_bits)`.
type RiderRowMap = BTreeMap<Option<i64>, (i64, i64, i64, Option<i64>, Option<u64>)>;

/// Normalizes `(grp -> (dc, c_all, c_x, s_x, avg_bits))` rows for exact comparison.
fn collect_rider_rows(batches: &[RecordBatch]) -> RiderRowMap {
    let mut out = BTreeMap::new();
    for b in batches {
        let g = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("grp");
        let dc = b
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("dc");
        let ca = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c_all");
        let cx = b
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c_x");
        let sx = b
            .column(4)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("s_x");
        let ax = b
            .column(5)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("a_x");
        for r in 0..b.num_rows() {
            let key = (!g.is_null(r)).then(|| g.value(r));
            let s = (!sx.is_null(r)).then(|| sx.value(r));
            let a = (!ax.is_null(r)).then(|| ax.value(r).to_bits());
            out.insert(key, (dc.value(r), ca.value(r), cx.value(r), s, a));
        }
    }
    out
}
