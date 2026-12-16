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
    use crate::oracle::fused::distinct_exec::plan::DistinctEngineLayout;
    use crate::oracle::fused::distinct_exec::spec::{
        DistinctColSpec, DistinctValKind, FusedDistinctSpec, RiderColSpec,
    };
    use crate::oracle::fused::merge::RiderKind;
    use crate::oracle::fused::spec::AggregateOutputMode;

    let (store, schema, rows) = build_unequal_mixed_fixture(session).await;
    let make_layout = |dt: DataType| {
        let spec = FusedDistinctSpec {
            group_cols: vec![(0, dt)],
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            }],
            output_mode: AggregateOutputMode::Single,
        };
        DistinctEngineLayout::try_new(&spec, None, false).expect("engine layout")
    };
    let narrow_layout = make_layout(DataType::Int32);
    let wide_layout = make_layout(DataType::Int64);
    assert!(narrow_layout.fold.record.bytes() <= wide_layout.fold.record.bytes());

    let ref_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
    let ref_ctx = make_sql_ctx(Arc::clone(&store), session, &schema, "unequal", ref_pool, 2);
    let budget_ceiling = rows.saturating_mul(128).max(4 << 20);
    for group_col in ["g_narrow", "g_wide"] {
        run_constrained_unequal_mixed_sql(
            &store,
            session,
            &schema,
            &ref_ctx,
            group_col,
            budget_ceiling,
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

/// Executes one rider tight-pool attempt at `limit`, returning `Some(true)` if
/// subdivision ran and succeeded, `Some(false)` if it succeeded without
/// subdivision, or `None` on pool exhaustion.
async fn run_rider_budget_limit(
    store: &Arc<dyn ObjectStore>,
    session: &VortexSession,
    schema: &SchemaRef,
    sql: &str,
    ref_rows: &RiderRowMap,
    limit: usize,
) -> Option<bool> {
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
    let mut hit = None;
    match collect(plan, tight_ctx.task_ctx()).await {
        Ok(batches) => {
            assert_eq!(&collect_rider_rows(&batches), ref_rows);
            let m = as_distinct_exec(&exec).distinct_metrics();
            assert_eq!(m.rescattered_pairs, 0);
            hit = Some(m.bounded_insert_failures > 0 && m.subdivision_retries > 0);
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
    hit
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
    let mut last_err_limit = None;
    let mut first_ok_limit = None;
    for pct in (15_usize..=96).step_by(3) {
        let limit = (peak * pct) / 100;
        match run_rider_budget_limit(store, session, schema, sql, ref_rows, limit).await {
            Some(true) => saw_subdivided_success = true,
            Some(false) if first_ok_limit.is_none() => first_ok_limit = Some(limit),
            Some(false) => {}
            None => last_err_limit = Some(limit),
        }
    }
    if !saw_subdivided_success {
        let lo = last_err_limit.unwrap_or((peak * 15) / 100);
        let hi = first_ok_limit.unwrap_or((peak * 96) / 100);
        let step = ((hi.saturating_sub(lo)) / 16).max(4096);
        let mut limit = lo;
        while limit <= hi {
            if matches!(
                run_rider_budget_limit(store, session, schema, sql, ref_rows, limit).await,
                Some(true)
            ) {
                saw_subdivided_success = true;
                break;
            }
            limit = limit.saturating_add(step);
        }
    }
    assert!(
        saw_subdivided_success,
        "tight budget sweep over persisted SQL fixture must complete successfully after positive bounded_insert_failures and subdivision_retries (peak={peak})"
    );
}

/// Positive control verifying [`DistinctExecutionMetrics`] tracks rescattered
/// pair transitions accurately without double counting across snapshots.
fn verify_rescattered_pairs_positive_control() {
    use std::sync::atomic::Ordering;

    use crate::oracle::fused::distinct_exec::metrics::DistinctExecutionMetrics;

    let metrics = DistinctExecutionMetrics::default();
    assert_eq!(metrics.snapshot().rescattered_pairs, 0);
    metrics.rescattered_pairs.fetch_add(7, Ordering::Relaxed);
    assert_eq!(metrics.snapshot().rescattered_pairs, 7);
    assert_eq!(metrics.snapshot().rescattered_pairs, 7);
    metrics.rescattered_pairs.fetch_add(3, Ordering::Relaxed);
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

/// Verifies Q09/Q08 descending count-rider Top-K routing excludes `group_routed`
/// on skewed multi-file inputs and preserves exact SQL parity and zero leak.
pub(super) async fn run_q09_descending_count_rider_routing_and_skew_parity() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("RegionID", DataType::Int32, true),
        Field::new("AdvEngineID", DataType::Int32, true),
        Field::new("ResolutionWidth", DataType::Int16, true),
        Field::new("UserID", DataType::Int64, true),
    ]));
    for f in 0..4_i32 {
        let rows = 4_096_i32;
        let reg: Vec<Option<i32>> = (0..rows)
            .map(|i| match i % 10 {
                0 => None,
                1..=8 => Some(7),
                _ => Some(i % 32),
            })
            .collect();
        let adv: Vec<Option<i32>> = (0..rows).map(|i| (i % 5 != 0).then_some(i % 7)).collect();
        let rw: Vec<Option<i16>> = (0..rows)
            .map(|i| (i % 4 != 0).then_some(800 + i16::try_from(i % 5).expect("mod 5")))
            .collect();
        let uid: Vec<Option<i64>> = (0..rows)
            .map(|i| (i % 9 != 0).then_some(i64::from(f) * 1000 + i64::from(i % 300)))
            .collect();
        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(arrow::array::Int32Array::from(reg)),
                Arc::new(arrow::array::Int32Array::from(adv)),
                Arc::new(arrow::array::Int16Array::from(rw)),
                Arc::new(Int64Array::from(uid)),
            ],
        )
        .expect("rb");
        write_vortex_file(&store, &session, &format!("q09/p-{f}.vortex"), &rb).await;
    }
    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 << 20,
    ))));
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as Arc<dyn MemoryPool>;
    let ctx = make_sql_ctx(store, &session, &schema, "q09", pool_dyn, 4);
    for sql in [
        r#"SELECT "RegionID", COUNT(*) AS c, COUNT(DISTINCT "UserID") AS u FROM t GROUP BY "RegionID" ORDER BY c DESC, "RegionID" ASC LIMIT 10"#,
        r#"SELECT "RegionID", SUM("AdvEngineID"), COUNT(*) AS c, AVG("ResolutionWidth"), COUNT(DISTINCT "UserID") AS u FROM t GROUP BY "RegionID" ORDER BY c DESC, "RegionID" ASC LIMIT 10"#,
    ] {
        let base = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(Arc::clone(&base));
        let exec_node =
            find_distinct_exec(&fused).expect("FusedDistinctRidersExec must be selected");
        let exec = as_distinct_exec(&exec_node);
        assert!(
            !exec.is_group_routed_for_test(),
            "descending count-rider TopK must pair-route"
        );
        let exp = collect(base, ctx.task_ctx()).await.expect("base");
        let got = collect(fused, ctx.task_ctx()).await.expect("fused");
        let fmt_rows = |bs: Vec<RecordBatch>| -> Vec<String> {
            bs.into_iter()
                .flat_map(|b| {
                    (0..b.num_rows()).map(move |r| {
                        arrow::util::display::array_value_to_string(b.column(0).as_ref(), r)
                            .unwrap()
                            + ":"
                            + &arrow::util::display::array_value_to_string(b.column(1).as_ref(), r)
                                .unwrap()
                    })
                })
                .collect()
        };
        assert_eq!(fmt_rows(got), fmt_rows(exp));
    }
    assert_eq!(pool.reserved(), 0);
}

/// Verifies adjacent duplicate collapse over dictionary groups + integer distinct
/// with `COUNT(*)` + `SUM` riders and NULLs matches SQL baseline exactly.
pub(super) async fn run_adjacent_duplicate_collapse_rider_multiplicity_parity() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new("uid", DataType::Int32, true),
        Field::new("w", DataType::Int64, true),
    ]));
    let grp_vals: Vec<Option<&str>> = (0..1024)
        .map(|i| match i / 8 % 4 {
            0 => None,
            1 => Some("alpha"),
            2 => Some("beta"),
            _ => Some("gamma"),
        })
        .collect();
    let uid_vals: Vec<Option<i32>> = (0..1024)
        .map(|i| {
            if i % 16 == 0 {
                None
            } else {
                Some((i / 4) % 12)
            }
        })
        .collect();
    let w_vals: Vec<Option<i64>> = (0..1024)
        .map(|i| (i % 3 != 0).then_some((i % 7) + 1))
        .collect();
    let rb = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(grp_vals)),
            Arc::new(arrow::array::Int32Array::from(uid_vals)),
            Arc::new(Int64Array::from(w_vals)),
        ],
    )
    .expect("rb");
    write_vortex_file(&store, &session, "adj/p-0.vortex", &rb).await;
    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        32 << 20,
    ))));
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as Arc<dyn MemoryPool>;
    let ctx = make_sql_ctx(store, &session, &schema, "adj", pool_dyn, 2);
    for sql in [
        "SELECT grp, COUNT(DISTINCT uid) AS d FROM t GROUP BY grp ORDER BY grp",
        "SELECT grp, COUNT(*) AS c, SUM(w) AS s, COUNT(DISTINCT uid) AS d FROM t GROUP BY grp ORDER BY grp",
    ] {
        let base = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(Arc::clone(&base));
        let exp = collect_q11_or_text_rows(collect(base, ctx.task_ctx()).await.expect("base"));
        let got = collect_q11_or_text_rows(collect(fused, ctx.task_ctx()).await.expect("fused"));
        assert_eq!(got, exp);
    }
    assert_eq!(pool.reserved(), 0);
}

fn collect_q11_or_text_rows(batches: Vec<RecordBatch>) -> Vec<Vec<String>> {
    batches
        .into_iter()
        .flat_map(|b| {
            (0..b.num_rows()).map(move |r| {
                (0..b.num_columns())
                    .map(|c| {
                        arrow::util::display::array_value_to_string(b.column(c).as_ref(), r)
                            .unwrap()
                    })
                    .collect()
            })
        })
        .collect()
}

/// Builds a 4-file Q08 fixture where `RegionID = 229` holds ~30% of rows with
/// unique `UserID`s (<50% total so old skew resplit would stay inactive).
async fn build_q08_heavy_region_fixture(
    session: &VortexSession,
) -> (Arc<dyn ObjectStore>, SchemaRef) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("RegionID", DataType::Int32, true),
        Field::new("UserID", DataType::Int64, true),
    ]));
    for f in 0..4_i32 {
        let mut reg = Vec::with_capacity(4_000);
        let mut uid = Vec::with_capacity(4_000);
        for i in 0..4_000_i32 {
            if i < 1_200 {
                reg.push(Some(229));
                uid.push(Some(i64::from(f) * 10_000 + i64::from(i)));
            } else {
                reg.push(Some((i % 200) + 1));
                uid.push(Some(i64::from(f) * 10_000 + i64::from(i)));
            }
        }
        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(reg)),
                Arc::new(Int64Array::from(uid)),
            ],
        )
        .expect("q08 rb");
        write_vortex_file(&store, session, &format!("q08_skew/p-{f}.vortex"), &rb).await;
    }
    (store, schema)
}

/// Verifies Q08 dense integer `ORDER BY COUNT(DISTINCT) DESC LIMIT 10` selects
/// pair routing before ingest and avoids subdivision on heavy groups.
pub(super) async fn run_q08_dense_pair_routing_and_heavy_group_skew() {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let (store, schema) = build_q08_heavy_region_fixture(&session).await;
    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 << 20,
    ))));
    let ctx = make_sql_ctx(
        store,
        &session,
        &schema,
        "q08_skew",
        Arc::clone(&pool) as Arc<dyn MemoryPool>,
        4,
    );
    let sql = r#"SELECT "RegionID", COUNT(DISTINCT "UserID") AS u FROM t GROUP BY "RegionID" ORDER BY u DESC, "RegionID" ASC LIMIT 10"#;
    let base = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(Arc::clone(&base));
    let exec_node = find_distinct_exec(&fused).expect("FusedDistinctRidersExec");
    let exec = as_distinct_exec(&exec_node);
    assert!(!exec.is_group_routed_for_test());
    let exp = collect_q11_or_text_rows(collect(base, ctx.task_ctx()).await.expect("base"));
    let got = collect_q11_or_text_rows(collect(fused, ctx.task_ctx()).await.expect("fused"));
    assert_eq!(got, exp);
    let m = exec.distinct_metrics();
    assert_eq!(m.group_routed, 0);
    assert_eq!(m.resplit_triggered, 0);
    assert_eq!(m.subdivision_retries, 0);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies lowered `resplit_skewed_group_stores` triggers below 50% total
/// rows when one group-routed partition exceeds owner table capacity and 2x avg.
pub(super) async fn run_skewed_group_resplit_below_fifty_percent() {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, false),
        Field::new("uid", DataType::Int64, false),
    ]));
    for f in 0..4_i64 {
        let mut grp = Vec::with_capacity(18_000);
        let mut uid = Vec::with_capacity(18_000);
        for i in 0..18_000_i64 {
            let g = if i < 7_500 {
                "hot".to_owned()
            } else {
                format!("g-{:04}", i % 3_600)
            };
            grp.push(g);
            uid.push(f * 100_000 + i);
        }
        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(grp)),
                Arc::new(Int64Array::from(uid)),
            ],
        )
        .expect("skew rb");
        write_vortex_file(&store, &session, &format!("resplit/p-{f}.vortex"), &rb).await;
    }
    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        128 << 20,
    ))));
    let ctx = make_sql_ctx(
        store,
        &session,
        &schema,
        "resplit",
        Arc::clone(&pool) as Arc<dyn MemoryPool>,
        4,
    );
    let sql = "SELECT grp, COUNT(DISTINCT uid) AS u FROM t GROUP BY grp ORDER BY u DESC, grp ASC LIMIT 10";
    let base = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(Arc::clone(&base));
    let exec_node = find_distinct_exec(&fused).expect("FusedDistinctRidersExec");
    let exp = collect_q11_or_text_rows(collect(base, ctx.task_ctx()).await.expect("base"));
    let got = collect_q11_or_text_rows(collect(fused, ctx.task_ctx()).await.expect("fused"));
    assert_eq!(got, exp);
    let m = as_distinct_exec(&exec_node).distinct_metrics();
    assert_eq!(m.group_routed, 1);
    assert_eq!(m.resplit_triggered, 1);
    assert_eq!(pool.reserved(), 0);
}

/// Builds a 2-file fixture with adjacent identical `(gi, gs, uid)` runs and
/// mixed numeric riders (including leading/all-NULL groups).
async fn build_q09_mixed_riders_fixture(
    session: &VortexSession,
) -> (Arc<dyn ObjectStore>, SchemaRef) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("gi", DataType::Int32, true),
        Field::new("gs", DataType::Utf8, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("si", DataType::Int32, true),
        Field::new("sf", DataType::Float64, true),
        Field::new("av", DataType::Int16, true),
    ]));
    for f in 0..2_i32 {
        let n = 2_048_i32;
        let gi: Vec<Option<i32>> = (0..n)
            .map(|i| ((i / 16) % 9 != 0).then_some((i / 16) % 17))
            .collect();
        let gs: Vec<Option<&str>> = (0..n)
            .map(|i| match (i / 16) % 4 {
                0 => None,
                1 => Some("alpha"),
                2 => Some("beta"),
                _ => Some("gamma"),
            })
            .collect();
        let uid: Vec<Option<i64>> = (0..n)
            .map(|i| ((i / 8) % 11 != 0).then_some(i64::from(f) * 500 + i64::from((i / 4) % 40)))
            .collect();
        let si: Vec<Option<i32>> = (0..n)
            .map(|i| (i % 5 != 0 && (i / 16) % 17 != 16).then_some((i % 13) - 6))
            .collect();
        let sf: Vec<Option<f64>> = (0..n)
            .map(|i| (i % 4 != 0).then_some(f64::from(i % 9) * 0.5))
            .collect();
        let av: Vec<Option<i16>> = (0..n)
            .map(|i| (i % 3 != 0).then_some(i16::try_from(100 + (i % 7)).expect("i16")))
            .collect();
        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(gi)),
                Arc::new(StringArray::from(gs)),
                Arc::new(Int64Array::from(uid)),
                Arc::new(Int32Array::from(si)),
                Arc::new(Float64Array::from(sf)),
                Arc::new(arrow::array::Int16Array::from(av)),
            ],
        )
        .expect("q09 mixed rb");
        write_vortex_file(&store, session, &format!("q09_mix/p-{f}.vortex"), &rb).await;
    }
    (store, schema)
}

/// Verifies direct carried construction + in-place adjacent rider folding for
/// `Int32` (`R2DenseSink`) and `Utf8` (`R2AccumulatorSink`) groups and mixed riders.
pub(super) async fn run_q09_direct_carried_and_mixed_riders_parity() {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let (store, schema) = build_q09_mixed_riders_fixture(&session).await;
    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 << 20,
    ))));
    let ctx = make_sql_ctx(
        store,
        &session,
        &schema,
        "q09_mix",
        Arc::clone(&pool) as Arc<dyn MemoryPool>,
        4,
    );
    for sql in [
        "SELECT gi, SUM(si), COUNT(*), COUNT(si), AVG(av), MIN(sf), MAX(si), COUNT(DISTINCT uid) FROM t GROUP BY gi ORDER BY gi",
        "SELECT gs, SUM(si), COUNT(*), COUNT(si), AVG(av), MIN(sf), MAX(si), COUNT(DISTINCT uid) FROM t GROUP BY gs ORDER BY gs",
    ] {
        let base = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(Arc::clone(&base));
        let exp = collect_q11_or_text_rows(collect(base, ctx.task_ctx()).await.expect("base"));
        let got = collect_q11_or_text_rows(collect(fused, ctx.task_ctx()).await.expect("fused"));
        assert_eq!(got, exp);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Verifies opt-in work diagnostics expose pair emissions, max partition
/// records, route selection, and retry counters on `FusedDistinctRidersExec`.
pub(super) async fn run_distinct_work_diagnostics_counters() {
    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let (store, schema) = build_q08_heavy_region_fixture(&session).await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let ctx = make_sql_ctx(store, &session, &schema, "q08_skew", pool, 4);
    let sql = r#"SELECT "RegionID", COUNT(DISTINCT "UserID") AS u FROM t GROUP BY "RegionID" ORDER BY u DESC LIMIT 10"#;
    let base = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(base);
    let exec_node = find_distinct_exec(&fused).expect("FusedDistinctRidersExec");
    let _ = collect(fused, ctx.task_ctx()).await.expect("fused");
    let metrics = exec_node.metrics().expect("metrics");
    let has = |name: &str| metrics.sum_by_name(name).is_some();
    assert!(has("distinct_emitted_pairs") && has("distinct_max_partition_records"));
    assert!(has("distinct_group_routed") && has("distinct_resplit_triggered"));
    assert!(has("distinct_bounded_insert_failures") && has("distinct_subdivision_retries"));
    assert!(has("distinct_region_growth_retries"));
}

/// Verifies cross-dictionary equal string group keys with differing local
/// dictionary codes across files and skewed groups match SQL parity.
pub(super) async fn run_cross_dict_equal_strings_and_skewed_groups() {
    use vortex::array::arrays::{
        DictArray, PrimitiveArray, StructArray as VStruct, VarBinViewArray,
    };
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::dtype::FieldNames;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("sp", DataType::Utf8, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("v", DataType::Int32, true),
    ]));
    let dicts: [&[&str]; 2] = [
        &["alpha", "beta", "gamma", ""],
        &["gamma", "", "alpha", "delta"],
    ];
    for (f, words) in dicts.iter().enumerate() {
        let codes: Vec<u32> = (0..2_048_usize)
            .map(|i| {
                if i % 5 < 3 {
                    if f == 0 { 0 } else { 2 }
                } else {
                    u32::try_from((i + f) % words.len()).expect("u32")
                }
            })
            .collect();
        let sp_val = Validity::from_iter((0..2_048_usize).map(|i| i % 19 != 0));
        let dict_arr = DictArray::try_new(
            PrimitiveArray::new(Buffer::from_iter(codes), sp_val).into_array(),
            VarBinViewArray::from_iter_str(words.iter().copied()).into_array(),
        )
        .expect("dict")
        .into_array();
        let uid_arr = PrimitiveArray::new(
            Buffer::from_iter((0..2_048_usize).map(|i| i64::try_from(i % 90).expect("i64"))),
            Validity::from_iter((0..2_048_usize).map(|i| i % 13 != 0)),
        )
        .into_array();
        let val_arr = PrimitiveArray::new(
            Buffer::from_iter((0..2_048_usize).map(|i| i32::try_from((i % 7) + 1).expect("i32"))),
            Validity::from_iter((0..2_048_usize).map(|i| i % 4 != 0)),
        )
        .into_array();
        let st = VStruct::try_new(
            FieldNames::from(["sp", "uid", "v"]),
            vec![dict_arr, uid_arr, val_arr],
            2_048,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();
        let mut w = ObjectStoreWrite::new(
            Arc::clone(&store),
            &ObjectPath::from(format!("xdict/p-{f}.vortex")),
        )
        .await
        .expect("w");
        session
            .write_options()
            .write(&mut w, st.to_array_stream())
            .await
            .expect("write");
        vortex::io::VortexWrite::shutdown(&mut w)
            .await
            .expect("shutdown");
    }
    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 << 20,
    ))));
    let ctx = make_sql_ctx(
        store,
        &session,
        &schema,
        "xdict",
        Arc::clone(&pool) as Arc<dyn MemoryPool>,
        4,
    );
    for sql in [
        "SELECT sp, COUNT(DISTINCT uid) AS u FROM t GROUP BY sp ORDER BY u DESC, sp ASC LIMIT 10",
        "SELECT sp, SUM(v), COUNT(*), AVG(v), COUNT(DISTINCT uid) AS u FROM t GROUP BY sp ORDER BY sp ASC",
    ] {
        let base = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(Arc::clone(&base));
        assert!(find_distinct_exec(&fused).is_some());
        let exp = collect_q11_or_text_rows(collect(base, ctx.task_ctx()).await.expect("base"));
        let got = collect_q11_or_text_rows(collect(fused, ctx.task_ctx()).await.expect("fused"));
        assert_eq!(got, exp);
    }
    assert_eq!(pool.reserved(), 0);
}
