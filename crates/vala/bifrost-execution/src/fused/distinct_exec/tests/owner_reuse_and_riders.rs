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

use super::super::ingest::EngineIngestWorker;
use super::super::merge::execute_engine_merge;
use super::super::plan::DistinctEngineLayout;
use super::super::spec::{DistinctColSpec, DistinctValKind, FusedDistinctSpec, RiderColSpec};
use super::super::{FusedDistinctRidersExec, ParallelScanProbe};
use crate::fused::merge::RiderKind;
use crate::fused::planner::fuse_vortex_plans;
use crate::fused::spec::AggregateOutputMode;
use crate::fused::test_support::{ControlledObjectStore, PeakTrackingPool};
use crate::vortex::bifrost_session;
use crate::vortex_scan::prepared_lanes::TILE_ROWS;
use vortex::io::runtime::tokio::TokioRuntime;

/// Recursively locates the first [`FusedDistinctRidersExec`] node in `plan`.
pub(super) fn find_distinct_exec(plan: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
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
pub(super) async fn write_vortex_file(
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
pub(super) fn make_sql_ctx(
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

/// Downcasts column `idx` of `batch` to the Arrow array type `A`.
///
/// # Panics
///
/// Panics if `idx` is out of bounds or the column is not an `A`.
fn col<A: 'static>(batch: &RecordBatch, idx: usize) -> &A {
    batch
        .column(idx)
        .as_any()
        .downcast_ref::<A>()
        .expect("column array type")
}

/// Wraps a `limit`-byte greedy pool with peak-reservation tracking.
pub(super) fn peak_pool(limit: usize) -> Arc<PeakTrackingPool> {
    Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        limit,
    ))))
}

/// Reads row `r` of an `Int32` or `Int64` group column as an optional `i64`.
///
/// # Panics
///
/// Panics if `r` is out of bounds or `g` is neither `Int32Array` nor `Int64Array`.
fn int_key(g: &arrow::array::ArrayRef, r: usize) -> Option<i64> {
    if g.is_null(r) {
        return None;
    }
    Some(g.as_any().downcast_ref::<Int32Array>().map_or_else(
        || {
            g.as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64 key")
                .value(r)
        },
        |a| i64::from(a.value(r)),
    ))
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
        let c = col::<Int64Array>(b, 1);
        for r in 0..b.num_rows() {
            let key = int_key(g, r);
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
    let session = bifrost_session(TokioRuntime::current());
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

    let pool = peak_pool(128 << 20);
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
    use crate::resources::memory::TrackedReservation;

    let sibling_hold = 64 << 10;
    let pool_cap = sibling_hold + old_inflated - 1;
    let constrained_pool = peak_pool(pool_cap);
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
        let c1 = col::<Int64Array>(b, 1);
        let c2 = col::<Int64Array>(b, 2);
        for r in 0..b.num_rows() {
            let key = int_key(g, r);
            map.insert(key, (c1.value(r), c2.value(r)));
        }
    }
    map
}

/// Extracts `(Option<i32>, Option<String>, i64)` rows from Q11 batches.
fn extract_q11_triples(batches: &[RecordBatch]) -> Vec<(Option<i32>, Option<String>, i64)> {
    let mut rows = Vec::new();
    for b in batches {
        let c0 = col::<Int32Array>(b, 0);
        let c1 = col::<StringArray>(b, 1);
        let c2 = col::<Int64Array>(b, 2);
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
    let tight = peak_pool(limit);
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

    use crate::fused::distinct_exec::metrics::DistinctExecutionMetrics;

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
    let cancel_pool = peak_pool(128 << 20);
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
    let session = bifrost_session(TokioRuntime::current());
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

    let generous = peak_pool(128 << 20);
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
        let g = col::<Int64Array>(b, 0);
        let dc = col::<Int64Array>(b, 1);
        let ca = col::<Int64Array>(b, 2);
        let cx = col::<Int64Array>(b, 3);
        let sx = col::<Int64Array>(b, 4);
        let ax = col::<Float64Array>(b, 5);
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
    let session = bifrost_session(TokioRuntime::current());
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
    let pool = peak_pool(64 << 20);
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
    let session = bifrost_session(TokioRuntime::current());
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
    let pool = peak_pool(32 << 20);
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

/// Renders every row of `batches` as display strings, column by column.
///
/// # Panics
///
/// Panics if a column value cannot be rendered as a display string.
pub(super) fn collect_q11_or_text_rows(batches: Vec<RecordBatch>) -> Vec<Vec<String>> {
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
    let session = bifrost_session(TokioRuntime::current());
    let (store, schema) = build_q08_heavy_region_fixture(&session).await;
    let pool = peak_pool(64 << 20);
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
    let session = bifrost_session(TokioRuntime::current());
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
    let pool = peak_pool(128 << 20);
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

/// Verifies genuine unfiltered `top_q16` skew exceeding owner-grant capacity
/// pre-commits `Route::Pair`, while filtered high-row scans allow `Route::Group`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sd04_top_q16_skew_precommits_pair_while_filtered_allows_group() {
    let session = bifrost_session(TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new("uid", DataType::Int64, false),
    ]));
    for f in 0..4_i64 {
        let g = StringArray::from_iter((0..24_000_i64).map(|i| {
            if i < 18_000 {
                None
            } else {
                Some(format!("g-{:04}", i % 2_000))
            }
        }));
        let u = Int64Array::from_iter_values((0..24_000_i64).map(|i| f * 30_000 + i));
        let rb =
            RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(g), Arc::new(u)]).expect("rb");
        write_vortex_file(&store, &session, &format!("topq16/p-{f}.vortex"), &rb).await;
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let ctx = make_sql_ctx(store, &session, &schema, "topq16", Arc::clone(&pool), 4);
    let q_unfiltered =
        "SELECT grp, COUNT(DISTINCT uid) AS u FROM t GROUP BY grp ORDER BY u DESC LIMIT 10";
    let p_unfiltered = fuse_vortex_plans(
        ctx.sql(q_unfiltered)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    let e_unfiltered = find_distinct_exec(&p_unfiltered).expect("exec");
    let _ = collect(p_unfiltered, ctx.task_ctx())
        .await
        .expect("collect unfiltered");
    assert_eq!(
        as_distinct_exec(&e_unfiltered)
            .distinct_metrics()
            .group_routed,
        0
    );
    let q_filtered = "SELECT grp, COUNT(DISTINCT uid) AS u FROM t WHERE grp IS NOT NULL GROUP BY grp ORDER BY u DESC LIMIT 10";
    let p_filtered = fuse_vortex_plans(
        ctx.sql(q_filtered)
            .await
            .expect("sql2")
            .create_physical_plan()
            .await
            .expect("plan2"),
    );
    let e_filtered = find_distinct_exec(&p_filtered).expect("exec2");
    let _ = collect(p_filtered, ctx.task_ctx())
        .await
        .expect("collect filtered");
    assert_eq!(
        as_distinct_exec(&e_filtered)
            .distinct_metrics()
            .group_routed,
        1
    );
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
    let session = bifrost_session(TokioRuntime::current());
    let (store, schema) = build_q09_mixed_riders_fixture(&session).await;
    let pool = peak_pool(64 << 20);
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
    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let session = bifrost_session(TokioRuntime::current());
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

    let session = bifrost_session(TokioRuntime::current());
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
    let pool = peak_pool(64 << 20);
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

/// Builds a Q09-style spec (`SUM`, `COUNT(*)`, `COUNT(col)`, `AVG`, `COUNT(DISTINCT)`).
fn build_q09_sep_spec() -> FusedDistinctSpec {
    FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int32)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: vec![
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Sum {
                    input_type: DataType::Int32,
                    output_type: DataType::Int64,
                },
            },
            RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Count {
                    input_type: DataType::Int32,
                },
            },
            RiderColSpec {
                col_idx: Some(3),
                kind: RiderKind::Avg {
                    input_type: DataType::Int16,
                },
            },
        ],
        output_mode: AggregateOutputMode::Single,
    }
}

/// Builds an Arrow batch matching [`build_q09_sep_spec`].
fn build_sep_rider_batch(
    g: Vec<Option<i32>>,
    u: Vec<Option<i64>>,
    s: Vec<Option<i32>>,
    a: Vec<Option<i16>>,
) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, true),
        Field::new("u", DataType::Int64, true),
        Field::new("s", DataType::Int32, true),
        Field::new("a", DataType::Int16, true),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(g)),
            Arc::new(Int64Array::from(u)),
            Arc::new(Int32Array::from(s)),
            Arc::new(arrow::array::Int16Array::from(a)),
        ],
    )
    .expect("sep rider rb")
}

type SepRiderEntry = (i64, Option<i64>, i64, i64, Option<u64>);

/// Decodes separated-rider output columns into `(grp -> (dc, sum, cnt_all, cnt_s, avg_bits))`.
fn decode_sep_rider_map(out: &RecordBatch) -> BTreeMap<Option<i32>, SepRiderEntry> {
    let mut got = BTreeMap::new();
    let g = col::<Int32Array>(out, 0);
    let dc = col::<Int64Array>(out, 1);
    let sum = col::<Int64Array>(out, 2);
    let ca = col::<Int64Array>(out, 3);
    let cs = col::<Int64Array>(out, 4);
    let avg = col::<Float64Array>(out, 5);
    for r in 0..out.num_rows() {
        let key = (!g.is_null(r)).then(|| g.value(r));
        let s_v = (!sum.is_null(r)).then(|| sum.value(r));
        let a_v = (!avg.is_null(r)).then(|| avg.value(r).to_bits());
        got.insert(key, (dc.value(r), s_v, ca.value(r), cs.value(r), a_v));
    }
    got
}

/// Verifies SD-02a separated group-local riders handle NULL distinct args,
/// duplicate pairs, NULL groups, and multi-worker merging with 4-word pairs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sd02a_separated_group_local_riders_nulls_dups_and_merge() {
    let spec = build_q09_sep_spec();
    let layout = Arc::new(
        DistinctEngineLayout::try_new_with_rider_mode(&spec, None, false, true)
            .expect("layout")
            .with_domain_hints(Some(16), Some((0, 16))),
    );
    assert!(layout.group_rider_plan.is_some());
    assert!(layout.riders.is_empty());
    assert_eq!(layout.fold.record.words(), 4);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut w0 =
        EngineIngestWorker::try_new(Arc::clone(&layout), 0, 16, 8, 2, &pool, cancel.clone())
            .expect("w0");
    let mut w1 =
        EngineIngestWorker::try_new(Arc::clone(&layout), 1, 16, 8, 2, &pool, cancel.clone())
            .expect("w1");
    w0.consume_arrow_batch(&build_sep_rider_batch(
        vec![Some(1), Some(1), Some(2), None],
        vec![Some(10), None, None, Some(99)],
        vec![Some(5), Some(7), Some(9), None],
        vec![Some(20), None, Some(10), Some(30)],
    ))
    .expect("b0");
    w1.consume_arrow_batch(&build_sep_rider_batch(
        vec![Some(1), Some(1), Some(2), None],
        vec![Some(10), Some(11), None, None],
        vec![Some(3), None, Some(1), Some(4)],
        vec![Some(40), Some(60), Some(20), Some(50)],
    ))
    .expect("b1");
    let (out, out_res) = execute_engine_merge(
        layout,
        vec![w0.finish().expect("f0"), w1.finish().expect("f1")],
        2,
        Arc::clone(&pool),
        cancel,
        None,
    )
    .await
    .expect("merge");
    let got = decode_sep_rider_map(&out);
    assert_eq!(
        got.get(&Some(1)),
        Some(&(2, Some(15), 4, 3, Some(40.0_f64.to_bits())))
    );
    assert_eq!(
        got.get(&Some(2)),
        Some(&(0, Some(10), 2, 2, Some(15.0_f64.to_bits())))
    );
    assert_eq!(
        got.get(&None),
        Some(&(1, Some(4), 2, 1, Some(40.0_f64.to_bits())))
    );
    drop((out, out_res));
    assert_eq!(pool.reserved(), 0);
}

/// Builds a 100k-span `InMemoryPartitionInput` for SD-02b dense conversion tests.
fn build_large_domain_r1_input(
    layout: &DistinctEngineLayout,
) -> crate::engine::owner::InMemoryPartitionInput {
    let rw = layout.fold.record.words();
    let desc = &layout.fold.record;
    let mut input = crate::engine::owner::InMemoryPartitionInput::new(rw);
    let mut blk = Vec::with_capacity(4_000 * rw);
    for i in 0..4_000_i64 {
        let mut rec = vec![0_u64; rw];
        rec[0] = ((i * 25) % 100_000).cast_unsigned();
        rec[1] = (i % 500).cast_unsigned();
        rec[3] = 2;
        rec[4] = 1;
        rec[5] = 4.0_f64.to_bits();
        rec[6] = 1;
        rec[7] = 1;
        rec[desc.sentinel()] = 1;
        for s in 0..4 {
            crate::engine::set_record_valid(desc, &mut rec, s);
        }
        blk.extend_from_slice(&rec);
    }
    input.push_block(0, blk);
    input
}

/// Verifies SD-02b grant-aware dense conversion fires cleanly on a ~100k-span
/// domain (> 4 MiB) when pool headroom permits, and backs off on tight pool.
#[test]
fn sd02b_large_domain_grant_aware_dense_conversion_fires_and_backs_off() {
    use super::super::r1_convert::fold_and_convert_owner_r1;

    let spec = build_q09_sep_spec();
    let layout = Arc::new(
        DistinctEngineLayout::try_new(&spec, None, false)
            .expect("layout")
            .with_domain_hints(Some(100_000), Some((0, 100_000))),
    );
    let input = build_large_domain_r1_input(&layout);
    let cancel = tokio_util::sync::CancellationToken::new();

    let generous: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (store_hi, stats_hi) =
        fold_and_convert_owner_r1(&layout, (2, 1), &input, &[0], (3, 8), &generous, &cancel)
            .expect("generous 100k dense");
    assert!(
        stats_hi.dense_r1_converted,
        "100k-span (>4 MiB) must fire dense under 64 MiB grant"
    );
    assert_eq!(stats_hi.records_folded, 4_000);
    drop(store_hi);
    assert_eq!(generous.reserved(), 0);

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let (store_lo, stats_lo) =
        fold_and_convert_owner_r1(&layout, (2, 1), &input, &[0], (3, 8), &tight, &cancel)
            .expect("tight 100k fallback");
    assert!(
        !stats_lo.dense_r1_converted,
        "100k-span must decline dense under 4 MiB pool"
    );
    assert_eq!(stats_lo.records_folded, 4_000);
    drop(store_lo);
    assert_eq!(tight.reserved(), 0);
}

/// Verifies SD-04 retains `resplit_skewed_group_stores` recovery on runtime skew.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sd04_unexpected_runtime_skew_triggers_resplit_recovery() {
    use super::super::merge::execute_engine_merge_with_stats;
    use super::super::metrics::DistinctExecutionMetrics;

    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, true).expect("layout"));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let cancel = tokio_util::sync::CancellationToken::new();
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, false),
        Field::new("uid", DataType::Int64, false),
    ]));
    let mut workers = Vec::with_capacity(2);
    for w_idx in 0..2_usize {
        let g = StringArray::from_iter_values((0..12_000_usize).map(|i| {
            if i < 7_000 {
                "hot".to_owned()
            } else {
                format!("g-{:04}", i % 3_500)
            }
        }));
        let u = Int64Array::from_iter_values(
            (0..12_000_usize).map(|i| i64::try_from(w_idx * 100_000 + i).expect("i64")),
        );
        let rb =
            RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(g), Arc::new(u)]).expect("rb");
        let mut w = EngineIngestWorker::try_new(
            Arc::clone(&layout),
            w_idx,
            16,
            12_000,
            2,
            &pool,
            cancel.clone(),
        )
        .expect("worker");
        w.consume_arrow_batch(&rb).expect("ingest");
        workers.push(w.finish().expect("finish"));
    }
    let metrics = Arc::new(DistinctExecutionMetrics::default());
    let (batch, out_res, _) = execute_engine_merge_with_stats(
        layout,
        workers,
        4,
        Arc::clone(&pool),
        cancel,
        Some(Arc::clone(&metrics)),
        false,
    )
    .await
    .expect("merge");
    let snap = metrics.snapshot();
    assert_eq!(
        (snap.group_routed, snap.resplit_triggered, batch.num_rows()),
        (1, 1, 3_501)
    );
    drop((batch, out_res));
    assert_eq!(pool.reserved(), 0);
}

/// Runs multi-worker separated group-rider ingestion + merge on `layout`.
async fn run_sep_rider_batches(
    layout: Arc<DistinctEngineLayout>,
    batches: &[RecordBatch],
    pool: &Arc<dyn MemoryPool>,
) -> BTreeMap<Option<i32>, SepRiderEntry> {
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut workers = Vec::with_capacity(batches.len());
    for (idx, rb) in batches.iter().enumerate() {
        let mut w = EngineIngestWorker::try_new(
            Arc::clone(&layout),
            idx,
            16,
            u64::try_from(rb.num_rows()).expect("rows"),
            batches.len(),
            pool,
            cancel.clone(),
        )
        .expect("worker");
        w.consume_arrow_batch(rb).expect("ingest");
        workers.push(w.finish().expect("finish"));
    }
    let (out, res) = execute_engine_merge(layout, workers, 2, Arc::clone(pool), cancel, None)
        .await
        .expect("merge");
    let map = decode_sep_rider_map(&out);
    drop((out, res));
    map
}

/// Verifies SD-02a preserves rider-only groups (all distinct args NULL),
/// including when every distinct arg across the entire input is NULL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sd02a_rider_only_all_null_distinct_groups_preserved() {
    let layout = Arc::new(
        DistinctEngineLayout::try_new_with_rider_mode(&build_q09_sep_spec(), None, false, true)
            .expect("layout")
            .with_domain_hints(Some(8), Some((0, 64))),
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let mixed = build_sep_rider_batch(
        vec![Some(10), Some(20), Some(20)],
        vec![Some(100), None, None],
        vec![Some(5), Some(3), None],
        vec![Some(10), Some(20), Some(40)],
    );
    let got_mixed = run_sep_rider_batches(Arc::clone(&layout), &[mixed], &pool).await;
    assert_eq!(
        got_mixed.get(&Some(10)),
        Some(&(1, Some(5), 1, 1, Some(10.0_f64.to_bits())))
    );
    assert_eq!(
        got_mixed.get(&Some(20)),
        Some(&(0, Some(3), 2, 1, Some(30.0_f64.to_bits())))
    );

    let all_null_dist = build_sep_rider_batch(
        vec![Some(30), None],
        vec![None, None],
        vec![Some(7), None],
        vec![Some(50), Some(12)],
    );
    let got_all_null = run_sep_rider_batches(layout, &[all_null_dist], &pool).await;
    assert_eq!(
        got_all_null.get(&Some(30)),
        Some(&(0, Some(7), 1, 1, Some(50.0_f64.to_bits())))
    );
    assert_eq!(
        got_all_null.get(&None),
        Some(&(0, None, 1, 0, Some(12.0_f64.to_bits())))
    );
    assert_eq!(pool.reserved(), 0);
}

/// Verifies SD-02a `GroupRiderTable` spills from dense to hash on out-of-domain
/// group keys and merges cleanly across spilled and unspilled workers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sd02a_separated_group_riders_spill_to_hash_and_merge() {
    let layout = Arc::new(
        DistinctEngineLayout::try_new_with_rider_mode(&build_q09_sep_spec(), None, false, true)
            .expect("layout")
            .with_domain_hints(Some(8), Some((0, 16))),
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let cancel = tokio_util::sync::CancellationToken::new();
    let b0 = build_sep_rider_batch(
        vec![Some(5), Some(999)],
        vec![Some(1), Some(2)],
        vec![Some(10), Some(20)],
        vec![Some(4), Some(6)],
    );
    let b1 = build_sep_rider_batch(vec![Some(5)], vec![Some(3)], vec![Some(15)], vec![Some(8)]);
    let mut w0 =
        EngineIngestWorker::try_new(Arc::clone(&layout), 0, 8, 2, 2, &pool, cancel.clone())
            .expect("w0");
    let mut w1 =
        EngineIngestWorker::try_new(Arc::clone(&layout), 1, 8, 1, 2, &pool, cancel.clone())
            .expect("w1");
    w0.consume_arrow_batch(&b0).expect("i0");
    w1.consume_arrow_batch(&b1).expect("i1");
    let r0 = w0.finish().expect("f0");
    let r1 = w1.finish().expect("f1");
    assert!(r0.group_riders.as_ref().expect("gr0").is_hash_storage());
    assert!(!r1.group_riders.as_ref().expect("gr1").is_hash_storage());
    let (out, res) = execute_engine_merge(layout, vec![r0, r1], 2, Arc::clone(&pool), cancel, None)
        .await
        .expect("merge");
    let got = decode_sep_rider_map(&out);
    assert_eq!(
        got.get(&Some(5)),
        Some(&(2, Some(25), 2, 2, Some(6.0_f64.to_bits())))
    );
    assert_eq!(
        got.get(&Some(999)),
        Some(&(1, Some(20), 1, 1, Some(6.0_f64.to_bits())))
    );
    drop((out, res));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies `DomainMiss` cleanly downgrades R1 dense conversion to ordinary
/// without dropping in-domain accumulators or leaking reservations.
#[test]
fn sd02b_r1_convert_domain_miss_downgrades_cleanly() {
    use super::{build_r1_rider_pair_layout, decode_r2_rider_accs, encode_r1_rider_pair};

    let layout = build_r1_rider_pair_layout(Some((0, 64)));
    let mut input = crate::engine::owner::InMemoryPartitionInput::new(layout.fold.record.words());
    input.push_block(
        0,
        encode_r1_rider_pair(&layout, Some(5), Some(10), Some(3), Some(6)),
    );
    input.push_block(
        1,
        encode_r1_rider_pair(&layout, Some(5), Some(20), Some(7), Some(14)),
    );
    input.push_block(
        1,
        encode_r1_rider_pair(&layout, Some(500), Some(30), Some(9), Some(18)),
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let cancel = tokio_util::sync::CancellationToken::new();
    let (store, stats) = super::super::r1_convert::fold_and_convert_owner_r1(
        &layout,
        (2, 1),
        &input,
        &[0, 1],
        (3, 8),
        &pool,
        &cancel,
    )
    .expect("domain miss downgrade");
    assert!(stats.dense_r1_converted);
    let store = store.expect("store");
    let got = decode_r2_rider_accs(&layout, &store, 8);
    assert_eq!(got.get(&Some(5)), Some(&(2, 10, 2, 20.0, 2)));
    assert_eq!(got.get(&Some(500)), Some(&(1, 9, 1, 18.0, 1)));
    drop(store);
    assert_eq!(pool.reserved(), 0);
}

/// Writes a 2-file Q09-shaped Vortex fixture spanning `[0, 100_000)` with NULL
/// groups, NULL distinct args, and mixed riders.
async fn write_100k_q09_sql_fixture(session: &VortexSession) -> (Arc<dyn ObjectStore>, SchemaRef) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("reg", DataType::Int32, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("adv", DataType::Int32, true),
        Field::new("res_w", DataType::Int16, true),
    ]));
    for f in 0..2_i32 {
        let reg =
            Int32Array::from_iter((0..4_096).map(|i| (i % 19 != 0).then_some((i * 25) % 100_000)));
        let uid = Int64Array::from_iter(
            (0..4_096_i32).map(|i| (i % 7 != 0).then_some(i64::from(f) * 500 + i64::from(i % 250))),
        );
        let adv = Int32Array::from_iter((0..4_096).map(|i| (i % 5 != 0).then_some(i % 11)));
        let res_w = arrow::array::Int16Array::from_iter(
            (0..4_096_i32)
                .map(|i| (i % 4 != 0).then_some(800 + i16::try_from(i % 9).expect("mod 9"))),
        );
        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(reg), Arc::new(uid), Arc::new(adv), Arc::new(res_w)],
        )
        .expect("100k rb");
        write_vortex_file(&store, session, &format!("q09_100k/p-{f}.vortex"), &rb).await;
    }
    (store, schema)
}

/// Verifies end-to-end SQL parity against DataFusion on a 100k-span Q09 query
/// exercising separated group-local riders and grant-aware dense conversion.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sd02_q09_100k_span_separated_riders_sql_parity() {
    use crate::diagnostics::{enable_work_diagnostics_for_test, v2_metrics as vm};

    let _diag = enable_work_diagnostics_for_test().await;
    let s = bifrost_session(TokioRuntime::current());
    let (store, schema) = write_100k_q09_sql_fixture(&s).await;
    let pool = peak_pool(64 << 20);
    let ctx = make_sql_ctx(store, &s, &schema, "q09_100k", Arc::clone(&pool) as _, 4);
    let sql = "SELECT reg, SUM(adv), COUNT(*) AS c, COUNT(adv), AVG(res_w), COUNT(DISTINCT uid) \
               FROM t GROUP BY reg ORDER BY c DESC, reg ASC LIMIT 12";
    let base = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(Arc::clone(&base));
    let distinct_node = find_distinct_exec(&fused).expect("Q09 must fuse");
    let exp = collect_q11_or_text_rows(collect(base, ctx.task_ctx()).await.expect("base"));
    let got = collect_q11_or_text_rows(collect(fused, ctx.task_ctx()).await.expect("fused"));
    assert_eq!(got, exp);
    let m = distinct_node.metrics().expect("distinct metrics");
    let pairs = m
        .sum_by_name(vm::EXEC_EMITTED_PAIRS)
        .expect("pairs")
        .as_usize();
    let bytes = m
        .sum_by_name(vm::EXEC_EMITTED_PAIR_BYTES)
        .expect("bytes")
        .as_usize();
    assert!(
        pairs > 0 && bytes == pairs * 32,
        "nullable Q09 pairs must use 4-word (32B) separated-rider representation: ({pairs}, {bytes})"
    );
    assert_eq!(pool.reserved(), 0);
}

/// Verifies `R1PairProbe` single-`MinCode` specialization and `R2AccumulatorSink`
/// Q13 conversion fold duplicates, smaller `MinCode` reps, NULL args, and
/// `null_seen` cleanly while settling `pool.reserved() == 0`.
#[test]
fn w8b_q13_mincode_pair_probe_and_r2_convert_parity() {
    use crate::engine::owner::PartitionInput as _;

    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false).expect("layout"));
    let mut input = crate::engine::owner::InMemoryPartitionInput::new(layout.fold.record.words());
    input.push_block(0, vec![101, 202, 7, 0, 30, 1, 1, 101, 202, 7, 0, 15, 1, 1]);
    input.push_block(
        0,
        vec![101, 202, 8, 0, 40, 1, 1, 101, 202, 0, 0b10, 5, 1, 1],
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let cancel = tokio_util::sync::CancellationToken::new();
    let (store, stats) = super::super::r1_convert::fold_and_convert_owner_r1(
        &layout,
        (2, 1),
        &input,
        &[0],
        (3, 8),
        &pool,
        &cancel,
    )
    .expect("q13 r1 convert");
    assert_eq!((stats.groups_folded, stats.records_folded), (3, 4));
    let store = store.expect("store");
    let mut accs = Vec::new();
    for p in 0..8_u32 {
        store
            .visit_partition(p, &mut |blk| {
                accs.extend_from_slice(blk);
                Ok(std::ops::ControlFlow::Continue(()))
            })
            .expect("visit");
    }
    assert_eq!(accs, vec![101, 202, 0, 1, 2, 5, 7]);
    drop(store);
    assert_eq!(pool.reserved(), 0);
}

/// Builds a sliced, nullable-ancestor Vortex chunk mixing `RunEnd` and `Dict` ints.
fn build_dict_runend_chunk(
    session: &VortexSession,
) -> (
    vortex::array::ArrayRef,
    vortex::array::ExecutionCtx,
    Arc<DistinctEngineLayout>,
) {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, RunEnd, StructArray as VStruct};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::dtype::FieldNames;

    let mut ctx = session.create_execution_ctx();
    let p_u32 =
        |v: &[u32]| PrimitiveArray::new(Buffer::copy_from(v), Validity::NonNullable).into_array();
    let p_i32 =
        |v: &[i32]| PrimitiveArray::new(Buffer::copy_from(v), Validity::NonNullable).into_array();
    let reg = RunEnd::try_new(p_u32(&[4, 8, 12]), p_i32(&[10, 20, 10]), &mut ctx)
        .expect("reg")
        .into_array();
    let adv_v = PrimitiveArray::new(
        Buffer::copy_from([3_i16, 0]),
        Validity::from_iter([true, false]),
    )
    .into_array();
    let adv = RunEnd::try_new(p_u32(&[6, 12]), adv_v, &mut ctx)
        .expect("adv")
        .into_array();
    let uid_v = PrimitiveArray::new(
        Buffer::copy_from([100_i64, 200, 0]),
        Validity::from_iter([true, true, false]),
    )
    .into_array();
    let uid = DictArray::try_new(p_u32(&[0, 1, 0, 2, 1, 1, 0, 2, 0, 1, 0, 2]), uid_v)
        .expect("uid")
        .into_array();
    let st_val = Validity::from_iter((0..12).map(|i| i != 2 && i != 5));
    let st = VStruct::try_new(
        FieldNames::from(["reg", "adv", "uid"]),
        vec![reg, adv, uid],
        12,
        st_val,
    )
    .expect("struct")
    .into_array()
    .slice(1..11)
    .expect("slice");
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int32)],
        distincts: vec![DistinctColSpec {
            col_idx: 2,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: vec![RiderColSpec {
            col_idx: Some(1),
            kind: RiderKind::Sum {
                input_type: DataType::Int16,
                output_type: DataType::Int64,
            },
        }],
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(
        DistinctEngineLayout::try_new_with_rider_mode(&spec, None, true, true).expect("layout"),
    );
    (st, ctx, layout)
}

/// Verifies sliced, nullable-ancestor Vortex `Dict<Int64>` and `RunEnd<Int32/Int16>`
/// spans ingest via `SpanCol::Primitive` (`generic_decode_spans == 0`) with exact SQL output.
#[tokio::test]
async fn w8b_vortex_dict_and_runend_int_ingest_zero_generic_spans() {
    let session = bifrost_session(TokioRuntime::current());
    let (st, mut ctx, layout) = build_dict_runend_chunk(&session);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut worker =
        EngineIngestWorker::try_new(Arc::clone(&layout), 0, 16, 10, 1, &pool, cancel.clone())
            .expect("worker");
    worker.consume_vortex_chunk(st, &mut ctx).expect("consume");
    assert_eq!(worker.generic_decode_spans, 0);
    let res = worker.finish().expect("finish");
    let (b, out_res) = execute_engine_merge(layout, vec![res], 1, Arc::clone(&pool), cancel, None)
        .await
        .expect("merge");
    let g = col::<Int32Array>(&b, 0);
    let dc = col::<Int64Array>(&b, 1);
    let sm = col::<Int64Array>(&b, 2);
    let got: BTreeMap<Option<i32>, (i64, Option<i64>)> = (0..b.num_rows())
        .map(|r| {
            (
                (!g.is_null(r)).then(|| g.value(r)),
                (dc.value(r), (!sm.is_null(r)).then(|| sm.value(r))),
            )
        })
        .collect();
    assert_eq!(
        got,
        BTreeMap::from([
            (None, (0, None)),
            (Some(10), (2, Some(6))),
            (Some(20), (2, Some(3)))
        ])
    );
    drop((b, out_res));
    assert_eq!(pool.reserved(), 0);
}

/// Writes `files` under `prefix` and asserts the fused plan (optionally with a
/// forced composite hash) matches DataFusion after sorting, with zero residual.
async fn assert_sorted_sql_parity(files: &[RecordBatch], prefix: &str, sql: &str, forced: bool) {
    let session = bifrost_session(TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    for (i, rb) in files.iter().enumerate() {
        write_vortex_file(&store, &session, &format!("{prefix}/p-{i}.vortex"), rb).await;
    }
    let pool = peak_pool(64 << 20);
    let pool_dyn = Arc::clone(&pool) as Arc<dyn MemoryPool>;
    let ctx = make_sql_ctx(store, &session, &files[0].schema(), prefix, pool_dyn, 4);
    let base = ctx.sql(sql).await.expect("sql");
    let base = base.create_physical_plan().await.expect("plan");
    let (mut fused, _) = plan_fused_distinct(&ctx, sql).await;
    if forced {
        let probe = Arc::new(ParallelScanProbe {
            forced_composite_hash: Some(0xDEAD_BEEF_CAFE_1234),
            ..ParallelScanProbe::default()
        });
        fused = super::attach_scan_probe(fused, &probe);
    }
    let mut exp = collect_q11_or_text_rows(collect(base, ctx.task_ctx()).await.expect("base"));
    let mut got = collect_q11_or_text_rows(collect(fused, ctx.task_ctx()).await.expect("fused"));
    exp.sort();
    got.sort();
    assert_eq!(got, exp);
    assert_eq!(pool.reserved(), 0);
}

/// Builds a Q09 file whose `(g, uid)` pairs repeat with different rider values,
/// mixing NULL and zero groups and NULL distinct arguments with valid riders.
fn build_w8c_q09_file(f: i32) -> RecordBatch {
    let n = 2_500_i32;
    build_sep_rider_batch(
        (0..n)
            .map(|i| (i % 13 != 5).then_some((i / 3) % 4))
            .collect(),
        (0..n)
            .map(|i| (i % 11 != 3).then_some(i64::from(f * 7 + (i / 6) % 40)))
            .collect(),
        (0..n)
            .map(|i| (i % 9 != 4).then_some(i % 17 - 8 + f))
            .collect(),
        (0..n)
            .map(|i| (i % 7 != 1).then_some(i16::try_from(i % 23).expect("mod 23")))
            .collect(),
    )
}

/// Verifies hoisted Q09 riders count every qualifying row across tiles and
/// files, including repeated pairs and forced hash collisions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w8c_q09_hoisted_riders_repeated_pairs_sql_parity() {
    let files = [build_w8c_q09_file(0), build_w8c_q09_file(1)];
    let sql = "SELECT g, SUM(s), COUNT(*), COUNT(s), AVG(a), MIN(s), MAX(a), COUNT(DISTINCT u) \
               FROM t GROUP BY g";
    assert_sorted_sql_parity(&files, "w8c_q09", sql, false).await;
    assert_sorted_sql_parity(&files, "w8c_q09f", sql, true).await;
}

/// Builds a Q13 Utf8/Int64 file whose dictionary order depends on `f`, so equal
/// strings land in different dictionary parts across files.
fn build_w8c_q13_file(f: usize) -> RecordBatch {
    let words = [["alpha", "", "beta"], ["beta", "alpha", ""]][f];
    let s: StringArray = (0..2_500)
        .map(|i| (i % 10 != 7).then_some(words[(i / 4) % 3]))
        .collect();
    let uid: Int64Array = (0..2_500_i64)
        .map(|i| (i % 9 != 2).then_some((i / 8) % 50 + i64::try_from(f).expect("f")))
        .collect();
    RecordBatch::try_from_iter_with_nullable([
        ("s", Arc::new(s) as arrow::array::ArrayRef, true),
        ("uid", Arc::new(uid) as arrow::array::ArrayRef, true),
    ])
    .expect("q13 rb")
}

/// Verifies Q13 dictionary pairs keep NULL and empty groups distinct, exclude
/// NULL arguments, and match DataFusion with and without forced collisions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w8c_q13_dict_pairs_across_parts_sql_parity() {
    let files = [build_w8c_q13_file(0), build_w8c_q13_file(1)];
    let sql = "SELECT s, COUNT(DISTINCT uid) FROM t GROUP BY s";
    assert_sorted_sql_parity(&files, "w8c_q13", sql, false).await;
    assert_sorted_sql_parity(&files, "w8c_q13f", sql, true).await;
    let filtered = "SELECT s, COUNT(DISTINCT uid) FROM t WHERE s <> 'beta' GROUP BY s";
    assert_sorted_sql_parity(&files, "w8c_q13w", filtered, false).await;
}

/// Builds a sliced Vortex `Dict<Utf8>`/`Int64` chunk and its Arrow twin whose
/// group codes repeat in runs of `run` rows over signed distinct arguments
/// that change every two rows.
fn build_w8c_dict_chunk(
    words: [&str; 3],
    skip: usize,
    run: usize,
) -> (vortex::array::ArrayRef, RecordBatch) {
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let rows = 1_500_usize;
    let codes: Vec<Option<u32>> = (0..rows)
        .map(|i| (i % 10 != 7).then_some(u32::try_from((i / run) % 3).expect("code")))
        .collect();
    let uid: Vec<Option<i64>> = (0..rows)
        .map(|i| (i % 9 != 2).then_some(i64::try_from((i / 2) % 50).expect("uid") - 25))
        .collect();
    let dict = DictArray::try_new(
        PrimitiveArray::from_option_iter(codes.clone()).into_array(),
        VarBinViewArray::from_iter_str(words).into_array(),
    )
    .expect("dict");
    let names = vortex::dtype::FieldNames::from(["s", "uid"]);
    let uid_arr = PrimitiveArray::from_option_iter(uid.clone()).into_array();
    let st = StructArray::try_new(
        names,
        vec![dict.into_array(), uid_arr],
        rows,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array()
    .slice(skip..rows)
    .expect("slice");
    let s: StringArray = codes[skip..]
        .iter()
        .map(|c| c.map(|c| words[usize::try_from(c).expect("idx")]))
        .collect();
    let rb = RecordBatch::try_from_iter_with_nullable([
        ("s", Arc::new(s) as arrow::array::ArrayRef, true),
        (
            "uid",
            Arc::new(Int64Array::from(uid[skip..].to_vec())) as _,
            true,
        ),
    ])
    .expect("arrow twin");
    (st, rb)
}

/// Verifies specialized dictionary pair ingest over three parts with changing
/// dictionaries, adjacent repeated pairs, NULL and signed arguments, runs
/// crossing unaligned tiles, and forced routing collisions matches generic
/// Arrow ingest exactly.
#[tokio::test]
async fn w8c_dict_pair_tile_matches_generic_ingest() {
    use vortex::array::VortexSessionExecute as _;

    let session = bifrost_session(TokioRuntime::current());
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false).expect("l"));
    let chunks = [
        build_w8c_dict_chunk(["alpha", "", "beta"], 0, 4),
        build_w8c_dict_chunk(["beta", "alpha", ""], 3, 4),
        build_w8c_dict_chunk(["gamma", "alpha", "beta"], 1, 700),
    ];
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut outputs = Vec::new();
    for (vortex_path, forced) in [(true, None), (true, Some(0xDEAD_BEEF)), (false, None)] {
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut w = EngineIngestWorker::try_new(
            Arc::clone(&layout),
            0,
            16,
            3_000,
            1,
            &pool,
            cancel.clone(),
        )
        .expect("worker");
        w.set_forced_composite_hash(forced);
        for (st, rb) in &chunks {
            if vortex_path {
                let mut ctx = session.create_execution_ctx();
                w.consume_vortex_chunk(st.clone(), &mut ctx).expect("vx");
            } else {
                w.consume_arrow_batch(rb).expect("arrow");
            }
        }
        assert_eq!(w.dict_pair_rows > 0, vortex_path);
        let res = w.finish().expect("finish");
        assert_eq!(res.forced_composite_hash_hits > 0, forced.is_some());
        let (b, out_res) = execute_engine_merge(
            Arc::clone(&layout),
            vec![res],
            1,
            Arc::clone(&pool),
            cancel,
            None,
        )
        .await
        .expect("merge");
        let mut rows = collect_q11_or_text_rows(vec![b]);
        rows.sort();
        drop(out_res);
        outputs.push(rows);
    }
    assert!(outputs.iter().all(|rows| *rows == outputs[2]));
    assert_eq!(outputs[2].len(), 5);
    assert_eq!(pool.reserved(), 0);
}

/// Builds a Q09 file whose leading rows change group every row and whose later
/// signed group runs span two-thirds of a tile and can cross tile boundaries,
/// with wrapping `Int64` sums, NULL groups, riders, and arguments, and repeated pairs.
fn build_w8d_q09_file(scale: i64) -> RecordBatch {
    let run = i64::try_from(TILE_ROWS * 2 / 3).expect("run");
    let rows = i64::try_from(3 * TILE_ROWS + 77).expect("rows");
    let grp: Int32Array = (0..rows)
        .map(|i| {
            let r = if i < run { 1 } else { run };
            (i % 1_900 < 1_800).then(|| i32::try_from(i / r % 5).expect("g") - 2)
        })
        .collect();
    let uid: Int64Array = (0..rows)
        .map(|i| (i % 17 != 4).then_some((i / 3) % 60 - 30 + scale))
        .collect();
    let sum_in: Int64Array = (0..rows)
        .map(|i| (i % 11 != 0).then(|| if i % 3 == 0 { i64::MAX - i } else { -i * scale }))
        .collect();
    let avg_in: arrow::array::Int16Array = (0..rows)
        .map(|i| (i % 7 != 1).then(|| i16::try_from(i % 23).expect("a") - 11))
        .collect();
    RecordBatch::try_from_iter_with_nullable([
        ("g", Arc::new(grp) as arrow::array::ArrayRef, true),
        ("u", Arc::new(uid) as _, true),
        ("s", Arc::new(sum_in) as _, true),
        ("a", Arc::new(avg_in) as _, true),
    ])
    .expect("w8d q09 rb")
}

/// Verifies typed Q09 rider runs crossing tile boundaries, signed values,
/// wrapping `Int64` sums, NULL riders, and repeated pairs match DataFusion.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w8d_q09_typed_rider_runs_cross_tiles_and_wrap_sql_parity() {
    let files = [build_w8d_q09_file(1), build_w8d_q09_file(-2)];
    let sql = "SELECT g, SUM(s), COUNT(*), COUNT(s), AVG(a), MIN(s), MAX(a), COUNT(DISTINCT u) \
               FROM t GROUP BY g";
    assert_sorted_sql_parity(&files, "w8d_q09", sql, false).await;
    let q09 = "SELECT g, SUM(a), COUNT(*) AS c, AVG(a), COUNT(DISTINCT u) FROM t GROUP BY g";
    assert_sorted_sql_parity(&files, "w8d_q09s", q09, false).await;
}

/// Columns `(g, u, s, a)` of one [`build_q09_sep_spec`] batch.
type SepRiderCols = (
    Vec<Option<i32>>,
    Vec<Option<i64>>,
    Vec<Option<i32>>,
    Vec<Option<i16>>,
);

/// Builds separated-rider columns whose first tile changes group every row
/// (singleton folds) and whose later tiles hold runs crossing tile boundaries.
fn build_w8d_sep_rider_cols(part: i32) -> SepRiderCols {
    let rows = i32::try_from(3 * TILE_ROWS + 5).expect("rows");
    let tile = i32::try_from(TILE_ROWS).expect("tile");
    let g = (0..rows)
        .map(|i| {
            let run = if i < tile { 1 } else { tile / 2 + 3 };
            (i % 97 != 13).then_some((i / run + part) % 4 - 1)
        })
        .collect();
    let u = (0..rows)
        .map(|i| (i % 11 != 3).then_some(i64::from((i / 2) % 9 - 4)))
        .collect();
    let s = (0..rows)
        .map(|i| (i % 5 != 2).then_some(i % 13 - 6))
        .collect();
    let a = (0..rows)
        .map(|i| (i % 7 != 0).then(|| i16::try_from(i % 17 - 8).expect("a")))
        .collect();
    (g, u, s, a)
}

/// Folds `cols` row at a time into `(dc, sum, count_all, count_s, avg_bits)`.
fn sep_rider_reference(cols: &[SepRiderCols]) -> BTreeMap<Option<i32>, SepRiderEntry> {
    /// Per-group reference state: distinct `u` set, nullable `s` sum, `COUNT(*)`,
    /// `COUNT(s)`, `a` sum, and non-NULL `a` count.
    type Acc = (
        std::collections::BTreeSet<i64>,
        Option<i64>,
        i64,
        i64,
        f64,
        i32,
    );
    let mut acc: BTreeMap<Option<i32>, Acc> = BTreeMap::new();
    for (g, u, s, a) in cols {
        for i in 0..g.len() {
            let e = acc.entry(g[i]).or_default();
            e.0.extend(u[i]);
            e.2 += 1;
            if let Some(v) = s[i] {
                (e.1, e.3) = (Some(e.1.unwrap_or(0) + i64::from(v)), e.3 + 1);
            }
            if let Some(v) = a[i] {
                (e.4, e.5) = (e.4 + f64::from(v), e.5 + 1);
            }
        }
    }
    acc.into_iter()
        .map(|(k, (d, sum, ca, cs, a_sum, a_n))| {
            let avg = (a_n > 0).then(|| (a_sum / f64::from(a_n)).to_bits());
            (k, (i64::try_from(d.len()).expect("dc"), sum, ca, cs, avg))
        })
        .collect()
}

/// Verifies separated group riders count every qualifying row once through
/// typed singleton folds and tile-crossing runs, while repeated `(group, arg)`
/// pairs count once toward `COUNT(DISTINCT)`, on dense and hash storage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w8d_separated_rider_runs_match_row_reference() {
    let cols = [build_w8d_sep_rider_cols(0), build_w8d_sep_rider_cols(1)];
    let batches: Vec<RecordBatch> = cols
        .iter()
        .map(|(g, u, s, a)| build_sep_rider_batch(g.clone(), u.clone(), s.clone(), a.clone()))
        .collect();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let spec = build_q09_sep_spec();
    for dense in [Some((-1, 4)), None] {
        let layout = DistinctEngineLayout::try_new_with_rider_mode(&spec, None, false, true)
            .expect("layout")
            .with_domain_hints(Some(8), dense);
        assert!(layout.group_rider_plan.is_some());
        let got = run_sep_rider_batches(Arc::new(layout), &batches, &pool).await;
        assert_eq!(got, sep_rider_reference(&cols));
    }
    assert_eq!(pool.reserved(), 0);
}
