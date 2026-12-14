use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{Array as _, ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray as VortexStructArray};
use vortex::array::validity::Validity;
use vortex::array::{IntoArray as _, VortexSessionExecute as _};
use vortex::buffer::Buffer;
use vortex::dtype::{DType, FieldNames, Nullability};
use vortex::file::WriteOptionsSessionExt as _;
use vortex::session::VortexSession;
use vortex_datafusion::VortexScanBatch;

use crate::oracle::fused::distinct::{
    DistinctColSpec, DistinctValKind, FusedDistinctAggregator, FusedDistinctSpec, RiderColSpec,
};
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::fused::merge::RiderKind;
use crate::oracle::fused::spec::AggregateOutputMode;
use crate::storage::file_cache::{
    FlatDict, RetainedFlatDict, UncachedFlatDictReservation, varbin_array_from_retained_flat_dict,
};

use super::{
    ColTileScratch, DistinctBatchDriver, FusedDistinctRidersExec, ParallelScanProbe,
    PreparedDistinctCol, SpanPrepareCtx, TileColsScratch, collect_needed_columns,
    consume_distinct_scan_batch, estimate_tile_scratch_bytes, prepare_column_span,
};

/// Writes one Arrow [`RecordBatch`] as a Vortex file into `store` at `path`.
async fn write_vortex_batch_to_store(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    path: &str,
    batch: &RecordBatch,
) {
    use object_store::path::Path as ObjPath;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;

    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let obj_path = ObjPath::from(path);
    let mut writer = ObjectStoreWrite::new(Arc::clone(store), &obj_path)
        .await
        .expect("open writer");
    session
        .write_options()
        .write(&mut writer, arr.to_array_stream())
        .await
        .expect("write vortex");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("shutdown");
}

/// Registers a Vortex `ListingTable` named `"t"` over `store` at `table_url`
/// inside a fresh `SessionContext` with `width` target partitions and `pool`.
fn make_vortex_listing_ctx(
    store: Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    schema: arrow::datatypes::SchemaRef,
    store_url: &str,
    table_url: &str,
    width: usize,
    pool: Arc<dyn MemoryPool>,
) -> datafusion::prelude::SessionContext {
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use url::Url;
    use vortex_datafusion::VortexFormat;

    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(pool)
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(&Url::parse(store_url).expect("url"), store);
    let ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(width),
        runtime,
    );
    let format = Arc::new(VortexFormat::new(session.clone()));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let url = ListingTableUrl::parse(table_url).expect("table url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(url)
                .with_listing_options(opts)
                .with_schema(schema),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");
    ctx
}

/// Builds the 1,500-row `(grp, k, v)` Vortex `StructArray` with ancestor null
/// at row 0 and asserts `prepare_column_span` selects native prepared variants.
fn build_and_verify_prepared_struct_fixture(
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut vortex::array::ExecutionCtx,
) -> (VortexStructArray, arrow::datatypes::SchemaRef) {
    let n = 1_500usize;
    let flat = FlatDict {
        offsets: Buffer::from_iter([0u32, 1, 2]),
        bytes: b"ab".to_vec(),
        is_binary: false,
        is_sorted: true,
        empty_code: None,
    };
    let retained = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat,
        reservation: None,
    }));
    let dict_values =
        varbin_array_from_retained_flat_dict(retained, DType::Utf8(Nullability::NonNullable));
    let codes: Vec<u32> = (0..n)
        .map(|i| u32::try_from(i % 2).expect("0 or 1"))
        .collect();
    let codes_arr = PrimitiveArray::new(Buffer::from_iter(codes), Validity::NonNullable);
    let grp_dict = DictArray::try_new(codes_arr.into_array(), dict_values)
        .expect("dict array")
        .into_array();
    let dist_vals: Vec<i64> = (0..n)
        .map(|i| i64::try_from((i / 2) % 5).expect("0..5"))
        .collect();
    let dist_arr =
        PrimitiveArray::new(Buffer::from_iter(dist_vals), Validity::NonNullable).into_array();
    let rider_arr =
        PrimitiveArray::new(Buffer::from_iter(vec![10i32; n]), Validity::NonNullable).into_array();
    let mut struct_valid = vec![true; n];
    struct_valid[0] = false;
    let struct_validity = Validity::from_iter(struct_valid);
    let struct_arr = VortexStructArray::try_new(
        FieldNames::from(["grp", "k", "v"]),
        vec![grp_dict, dist_arr, rider_arr],
        n,
        struct_validity.clone(),
    )
    .expect("vortex struct array");
    let raw_schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new("k", DataType::Int64, true),
        Field::new("v", DataType::Int32, true),
    ]));

    let mut prep_res = FusedReservation::new("test_prep_check", pool);
    let mut prep_aux = 0usize;
    let mut prep_ctx = SpanPrepareCtx {
        base_off: 0,
        base_len: n,
        ancestor: &struct_validity,
        live_base_bytes: 0,
        prepared_aux_total: &mut prep_aux,
        scratch_res: &mut prep_res,
        ctx,
        cancel: None,
    };
    let p_grp = prepare_column_span(
        struct_arr.unmasked_field(0),
        raw_schema.field(0),
        &mut prep_ctx,
    )
    .expect("prepare grp");
    assert!(matches!(p_grp, PreparedDistinctCol::DictFlatU32 { .. }));
    let p_k = prepare_column_span(
        struct_arr.unmasked_field(1),
        raw_schema.field(1),
        &mut prep_ctx,
    )
    .expect("prepare k");
    assert!(matches!(p_k, PreparedDistinctCol::I64(_)));
    let p_v = prepare_column_span(
        struct_arr.unmasked_field(2),
        raw_schema.field(2),
        &mut prep_ctx,
    )
    .expect("prepare v");
    assert!(matches!(p_v, PreparedDistinctCol::I32(_)));
    drop((p_grp, p_k, p_v, prep_res));
    (struct_arr, raw_schema)
}

#[test]
fn prepared_tile_and_retained_flat_dict_consume_vortex_batch() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let vx_session = VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let (struct_arr, raw_schema) = build_and_verify_prepared_struct_fixture(&pool, &mut ctx);

    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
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
        ],
        output_mode: AggregateOutputMode::Single,
    };

    let needed_cols = collect_needed_columns(&spec);
    let scratch_bytes = estimate_tile_scratch_bytes(&needed_cols, &raw_schema);
    let mut scratch_res = FusedReservation::new("test_tile_scratch", &pool);
    scratch_res
        .sync_exact(scratch_bytes)
        .expect("reserve scratch");
    let mut col_scratches: Vec<ColTileScratch> = needed_cols
        .iter()
        .map(|_| ColTileScratch::default())
        .collect();
    let mut tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());

    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    {
        let mut driver = DistinctBatchDriver {
            col_scratches: &mut col_scratches,
            tile_cols: &mut tile_cols,
            scratch_res: &mut scratch_res,
            aggregator: &mut agg,
            ctx: &mut ctx,
            cancel: None,
        };
        consume_distinct_scan_batch(
            &mut driver,
            VortexScanBatch::Vortex(struct_arr.into_array()),
            &raw_schema,
            &needed_cols,
        )
        .expect("consume vortex scan batch");
    }
    drop((tile_cols, col_scratches, scratch_res));

    let out = agg.finish_final().expect("finish");
    let grps = out
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("grp");
    let dists = out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("dist");
    let sums = out
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    let cnts = out
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt");

    let mut by_grp: HashMap<Option<String>, (i64, Option<i64>, i64)> = HashMap::new();
    for r in 0..out.num_rows() {
        let key = (!grps.is_null(r)).then(|| grps.value(r).to_owned());
        let sum = (!sums.is_null(r)).then(|| sums.value(r));
        by_grp.insert(key, (dists.value(r), sum, cnts.value(r)));
    }
    assert_eq!(by_grp.get(&None), Some(&(0, None, 1)));
    assert_eq!(
        by_grp.get(&Some("a".to_owned())),
        Some(&(5, Some(7_490), 749))
    );
    assert_eq!(
        by_grp.get(&Some("b".to_owned())),
        Some(&(5, Some(7_500), 750))
    );
    assert_eq!(pool.reserved(), 0);
}

/// Rewrites ONLY `AggregateMode::Partial` subtrees in `plan` via
/// [`crate::oracle::fused::planner::fuse_worker_vortex_plans`], leaving
/// DataFusion's `AggregateMode::Final` / `FinalPartitioned` consumer intact
/// above the fused worker stage.
fn fuse_partial_worker_stages(
    plan: Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> Arc<dyn datafusion::physical_plan::ExecutionPlan> {
    use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
    if let Some(agg) = plan.downcast_ref::<AggregateExec>()
        && matches!(agg.mode(), AggregateMode::Partial)
    {
        return crate::oracle::fused::planner::fuse_worker_vortex_plans(plan);
    }
    let children: Vec<_> = plan
        .children()
        .into_iter()
        .map(|c| fuse_partial_worker_stages(Arc::clone(c)))
        .collect();
    if children.is_empty() {
        plan
    } else {
        plan.replace_children(
            children,
            datafusion::physical_plan::ReplaceChildrenOptions::new(
                datafusion::physical_plan::ChildrenPropertiesMode::Recompute,
            ),
        )
        .expect("reattach fused partial worker stage")
    }
}

/// Helper returning `true` when `plan` or any descendant is a
/// [`FusedDistinctRidersExec`] configured with `mode`.
fn plan_contains_fused_distinct_mode(
    plan: &Arc<dyn datafusion::physical_plan::ExecutionPlan>,
    mode: AggregateOutputMode,
) -> bool {
    if let Some(exec) = plan.downcast_ref::<FusedDistinctRidersExec>()
        && exec.spec.distinct_spec.output_mode == mode
    {
        return true;
    }
    plan.children()
        .into_iter()
        .any(|c| plan_contains_fused_distinct_mode(c, mode))
}

/// Helper returning `true` when `plan` or any descendant is a
/// [`FusedDistinctRidersExec`].
fn plan_contains_fused_distinct(plan: &Arc<dyn datafusion::physical_plan::ExecutionPlan>) -> bool {
    if plan.name() == "FusedDistinctRidersExec" {
        return true;
    }
    plan.children()
        .into_iter()
        .any(plan_contains_fused_distinct)
}

/// Attaches `probe` to any [`FusedDistinctRidersExec`] node in `plan`.
fn attach_scan_probe(
    plan: Arc<dyn datafusion::physical_plan::ExecutionPlan>,
    probe: &Arc<ParallelScanProbe>,
) -> Arc<dyn datafusion::physical_plan::ExecutionPlan> {
    if let Some(exec) = plan.downcast_ref::<FusedDistinctRidersExec>() {
        return exec.with_scan_probe(Arc::clone(probe));
    }
    let children: Vec<_> = plan
        .children()
        .into_iter()
        .map(|c| attach_scan_probe(Arc::clone(c), probe))
        .collect();
    if children.is_empty() {
        plan
    } else {
        plan.replace_children(
            children,
            datafusion::physical_plan::ReplaceChildrenOptions::new(
                datafusion::physical_plan::ChildrenPropertiesMode::Recompute,
            ),
        )
        .expect("reattach children")
    }
}

/// Proves Class A admission/decline (`Q04`/`Q09`/`Q11` admitted, `Q22`
/// declined), Class B genuine concurrent overlap (`peak_concurrent >= 2`)
/// and exact worker bound (`W = min(target_partitions, morsels)`), width-
/// Writes the 4-part `(region, uid, val, phrase)` Vortex fixture and computes
/// the independent per-region `(distinct, sum, count, avg_bits)` oracle.
async fn write_width_invariance_fixture(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    schema: &arrow::datatypes::SchemaRef,
) -> HashMap<i64, (i64, i64, i64, u64)> {
    let mut distinct_sets: HashMap<i64, std::collections::HashSet<i64>> = HashMap::new();
    let mut sums: HashMap<i64, (i64, i64)> = HashMap::new();
    for file_idx in 0..4usize {
        let n = 500usize;
        let mut regions = Vec::with_capacity(n);
        let mut uids = Vec::with_capacity(n);
        let mut vals = Vec::with_capacity(n);
        let mut phrases = Vec::with_capacity(n);
        for i in 0..n {
            let g = i64::try_from(i % 6).expect("0..6");
            let v = i64::try_from((i % 11) + 1).expect("1..11");
            regions.push(g);
            let entry = sums.entry(g).or_insert((0, 0));
            entry.0 += v;
            entry.1 += 1;
            if g == 5 {
                uids.push(None);
            } else {
                let u = i64::try_from((file_idx * 17 + i) % 40).expect("fits");
                uids.push(Some(u));
                distinct_sets.entry(g).or_default().insert(u);
            }
            vals.push(v);
            phrases.push(Some(format!("p_{}", (file_idx + i) % 15)));
        }
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from(regions)) as ArrayRef,
                Arc::new(Int64Array::from(uids)) as ArrayRef,
                Arc::new(Int64Array::from(vals)) as ArrayRef,
                Arc::new(StringArray::from(phrases)) as ArrayRef,
            ],
        )
        .expect("batch");
        write_vortex_batch_to_store(
            store,
            session,
            &format!("distinct_exec/part-{file_idx}.vortex"),
            &batch,
        )
        .await;
    }
    sums.into_iter()
        .map(|(g, (sum, cnt))| {
            let d = distinct_sets
                .get(&g)
                .map_or(0, |s| i64::try_from(s.len()).expect("fits"));
            (g, (d, sum, cnt, ((sum as f64) / (cnt as f64)).to_bits()))
        })
        .collect()
}

/// Extracts `(region -> (distinct, sum, count, avg_bits))` rows from batches.
fn extract_region_rider_results(batches: &[RecordBatch]) -> HashMap<i64, (i64, i64, i64, u64)> {
    use arrow::array::Float64Array;

    let mut results = HashMap::new();
    for batch in batches {
        let grp_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("region");
        let dist_col = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("dist");
        let sum_col = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum");
        let cnt_col = batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        let avg_col = batch
            .column(4)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avg");
        for row in 0..batch.num_rows() {
            results.insert(
                grp_col.value(row),
                (
                    dist_col.value(row),
                    sum_col.value(row),
                    cnt_col.value(row),
                    avg_col.value(row).to_bits(),
                ),
            );
        }
    }
    results
}

/// Verifies Class A plan admission (positive Q04/Q09/Q11 and negative Q22).
async fn assert_class_a_distinct_plan_admission(ctx: &datafusion::prelude::SessionContext) {
    use crate::oracle::fused::planner::fuse_vortex_plans;

    let cases = [
        ("SELECT COUNT(DISTINCT uid) FROM t", true, "Q04 global"),
        (
            "SELECT region, COUNT(DISTINCT uid), SUM(val), COUNT(*), AVG(val) FROM t GROUP BY region",
            true,
            "Q09 grouped+riders",
        ),
        (
            "SELECT region, uid, COUNT(DISTINCT phrase) FROM t GROUP BY region, uid",
            true,
            "Q11 composite",
        ),
        (
            "SELECT region, COUNT(DISTINCT uid), MIN(phrase) FROM t GROUP BY region",
            false,
            "Q22 string MIN",
        ),
    ];
    for (sql, expected, label) in cases {
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        assert_eq!(
            plan_contains_fused_distinct(&fuse_vortex_plans(plan)),
            expected,
            "unexpected admission for {label}"
        );
    }
}

/// Verifies Class B width invariance (`W = 1, 2, 4`), live concurrent worker
/// overlap at `W = 4`, and real fused `Partial -> Final` parity against the
/// independent oracle.
async fn assert_class_b_width_invariance_and_partial_final(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    schema: &arrow::datatypes::SchemaRef,
    expected_oracle: &HashMap<i64, (i64, i64, i64, u64)>,
) {
    use datafusion::physical_plan::collect;

    use crate::oracle::fused::planner::fuse_vortex_plans;

    let sql =
        "SELECT region, COUNT(DISTINCT uid), SUM(val), COUNT(*), AVG(val) FROM t GROUP BY region";
    for width in [1usize, 2, 4] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let ctx = make_vortex_listing_ctx(
            Arc::clone(store),
            session,
            Arc::clone(schema),
            "memory://dist-exec/",
            "memory://dist-exec/distinct_exec/",
            width,
            Arc::clone(&pool),
        );
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        assert!(plan_contains_fused_distinct(&fused));
        let probe = ParallelScanProbe::with_overlap_barrier(if width == 4 { 2 } else { 0 });
        let batches = collect(attach_scan_probe(fused, &probe), ctx.task_ctx())
            .await
            .expect("execute fused distinct");
        assert_eq!(pool.reserved(), 0);
        if width == 4 {
            assert!(probe.peak_concurrent() >= 2);
        }
        let results = extract_region_rider_results(&batches);
        assert_eq!(results.len(), 6);
        assert_eq!(results.get(&5).map(|v| v.0), Some(0));
        assert_eq!(&results, expected_oracle);
    }

    let pool_pf: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let ctx_pf = make_vortex_listing_ctx(
        Arc::clone(store),
        session,
        Arc::clone(schema),
        "memory://dist-exec/",
        "memory://dist-exec/distinct_exec/",
        4,
        Arc::clone(&pool_pf),
    );
    let plan_pf = ctx_pf
        .sql(sql)
        .await
        .expect("pf sql")
        .create_physical_plan()
        .await
        .expect("pf plan");
    let fused_pf = fuse_partial_worker_stages(plan_pf);
    assert!(plan_contains_fused_distinct_mode(
        &fused_pf,
        AggregateOutputMode::Partial
    ));
    assert!(
        !plan_contains_fused_distinct_mode(&fused_pf, AggregateOutputMode::Final)
            && !plan_contains_fused_distinct_mode(&fused_pf, AggregateOutputMode::Single)
    );
    let pf_batches = collect(fused_pf, ctx_pf.task_ctx())
        .await
        .expect("execute fused Partial->Final");
    assert_eq!(pool_pf.reserved(), 0);
    assert_eq!(&extract_region_rider_results(&pf_batches), expected_oracle);
}

/// Runs one SQL query both unfused and fused, asserting admission status and
/// exact formatted output parity.
async fn assert_sql_parity(
    ctx: &datafusion::prelude::SessionContext,
    sql: &str,
    expect_fused: bool,
) -> Vec<RecordBatch> {
    use datafusion::physical_plan::collect;

    use crate::oracle::fused::planner::fuse_vortex_plans;

    let base_plan = ctx
        .sql(sql)
        .await
        .expect("base sql")
        .create_physical_plan()
        .await
        .expect("base plan");
    let fused_plan = fuse_vortex_plans(Arc::clone(&base_plan));
    assert_eq!(
        plan_contains_fused_distinct(&fused_plan),
        expect_fused,
        "unexpected fusion admission for SQL: {sql}"
    );
    let expected = collect(base_plan, ctx.task_ctx())
        .await
        .expect("collect unfused");
    let actual = collect(fused_plan, ctx.task_ctx())
        .await
        .expect("collect fused");
    let exp_fmt = arrow::util::pretty::pretty_format_batches(&expected)
        .expect("format expected")
        .to_string();
    let act_fmt = arrow::util::pretty::pretty_format_batches(&actual)
        .expect("format actual")
        .to_string();
    assert_eq!(act_fmt, exp_fmt, "exact ordered output mismatch for: {sql}");
    actual
}

/// Verifies Class C SQL parity (Q08/Q09/Q11/Q22 + empty nested SUM/COUNT).
async fn assert_class_c_sql_parity(
    ctx_sql: &datafusion::prelude::SessionContext,
    pool_sql: &Arc<dyn MemoryPool>,
) {
    let _ = assert_sql_parity(
        ctx_sql,
        "SELECT region, COUNT(DISTINCT uid) AS d FROM t GROUP BY region ORDER BY d DESC, region ASC LIMIT 3",
        true,
    )
    .await;
    let _ = assert_sql_parity(
        ctx_sql,
        "SELECT region, SUM(val) AS s, COUNT(*) AS c, AVG(val) AS a, COUNT(DISTINCT uid) AS d FROM t GROUP BY region ORDER BY c DESC, region ASC LIMIT 4",
        true,
    )
    .await;
    let _ = assert_sql_parity(
        ctx_sql,
        "SELECT region, uid, COUNT(DISTINCT phrase) AS d FROM t GROUP BY region, uid ORDER BY region ASC, uid ASC",
        true,
    )
    .await;
    let _ = assert_sql_parity(
        ctx_sql,
        "SELECT region, COUNT(DISTINCT uid) AS d, MIN(phrase) AS m FROM t GROUP BY region ORDER BY region ASC",
        false,
    )
    .await;

    let nested_empty = assert_sql_parity(
        ctx_sql,
        "SELECT COUNT(uid), SUM(\"count(*)\") FROM (SELECT uid, COUNT(*) FROM t WHERE region = 999 GROUP BY uid) sub",
        true,
    )
    .await;
    assert_eq!(nested_empty.len(), 1);
    assert_eq!(nested_empty[0].num_rows(), 1);
    assert!(!nested_empty[0].column(0).is_null(0));
    assert!(nested_empty[0].column(1).is_null(0));

    let direct_empty = assert_sql_parity(
        ctx_sql,
        "SELECT COUNT(DISTINCT uid), COUNT(*) FROM t WHERE region = 999",
        true,
    )
    .await;
    assert_eq!(
        direct_empty[0]
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count(*)")
            .value(0),
        0
    );
    assert_eq!(pool_sql.reserved(), 0);
}

/// Verifies a small single file can seed the full worker width while still
/// counting its three rows exactly once.
async fn assert_small_single_file_seeds_full_width(
    session: &VortexSession,
    schema: &arrow::datatypes::SchemaRef,
) {
    use datafusion::physical_plan::collect;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    use crate::oracle::fused::planner::fuse_vortex_plans;

    let single_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let single_batch = RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from(vec![1_i64, 2, 1])) as ArrayRef,
            Arc::new(Int64Array::from(vec![Some(10_i64), Some(20), Some(10)])) as ArrayRef,
            Arc::new(Int64Array::from(vec![5_i64, 6, 7])) as ArrayRef,
            Arc::new(StringArray::from(vec![Some("a"), Some("b"), Some("a")])) as ArrayRef,
        ],
    )
    .expect("single batch");
    write_vortex_batch_to_store(
        &single_store,
        session,
        "single_morsel/part-0.vortex",
        &single_batch,
    )
    .await;
    let single_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let single_ctx = make_vortex_listing_ctx(
        single_store,
        session,
        Arc::clone(schema),
        "memory://single-morsel/",
        "memory://single-morsel/single_morsel/",
        4,
        Arc::clone(&single_pool),
    );
    let single_plan = single_ctx
        .sql("SELECT COUNT(DISTINCT uid) FROM t")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let single_probe = ParallelScanProbe::with_overlap_barrier(0);
    let result = collect(
        attach_scan_probe(fuse_vortex_plans(single_plan), &single_probe),
        single_ctx.task_ctx(),
    )
    .await
    .expect("single file");
    assert_eq!(single_probe.workers_spawned(), 4);
    assert_eq!(
        result[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count")
            .value(0),
        2
    );
    drop(result);
    assert_eq!(single_pool.reserved(), 0);
}

/// invariance across `W = 1, 2, 4`, and real fused `Partial -> Final`
/// execution parity with `Single` mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_admission_and_live_parallel_morsel_scan_width_invariance() {
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("region", DataType::Int64, false),
        Field::new("uid", DataType::Int64, true),
        Field::new("val", DataType::Int64, false),
        Field::new("phrase", DataType::Utf8, true),
    ]));
    let expected_oracle = write_width_invariance_fixture(&store, &session, &schema).await;

    let pool_a: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let ctx_a = make_vortex_listing_ctx(
        Arc::clone(&store),
        &session,
        Arc::clone(&schema),
        "memory://dist-exec/",
        "memory://dist-exec/distinct_exec/",
        4,
        pool_a,
    );
    assert_class_a_distinct_plan_admission(&ctx_a).await;
    assert_class_b_width_invariance_and_partial_final(&store, &session, &schema, &expected_oracle)
        .await;

    let pool_sql: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let ctx_sql = make_vortex_listing_ctx(
        Arc::clone(&store),
        &session,
        Arc::clone(&schema),
        "memory://dist-exec/",
        "memory://dist-exec/distinct_exec/",
        4,
        Arc::clone(&pool_sql),
    );
    assert_class_c_sql_parity(&ctx_sql, &pool_sql).await;
    assert_small_single_file_seeds_full_width(&session, &schema).await;
}

/// Finds the first [`FusedDistinctRidersExec`] node in `plan`.
fn find_fused_distinct(
    plan: &Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) -> Option<&FusedDistinctRidersExec> {
    if let Some(exec) = plan.downcast_ref::<FusedDistinctRidersExec>() {
        return Some(exec);
    }
    for child in plan.children() {
        if let Some(found) = find_fused_distinct(child) {
            return Some(found);
        }
    }
    None
}

/// Proves [`FusedDistinctRidersExec::with_top_k`] (and `with_top_k_cloned`,
/// `top_k`, `spec`) emits `output_rows == limit` in exact ordering and
/// tie-break order over real Vortex files (covering specialized primitive
/// `Int32`/`Int64` keys, `COUNT(*)`/`SUM`/`AVG` riders, and `OFFSET`).
/// Writes the 4-part Int32-grouped Top-K fixture covering 200 groups.
async fn write_topk_int32_fixture(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    schema: &arrow::datatypes::SchemaRef,
) {
    use arrow::array::Int32Array;

    for file_idx in 0..4usize {
        let mut grps = Vec::new();
        let mut uids = Vec::new();
        let mut vals = Vec::new();
        for g in (file_idx * 50)..((file_idx + 1) * 50) {
            let uniq = (g % 13) + 1;
            for u in 0..uniq {
                grps.push(i32::try_from(g).expect("fits"));
                uids.push(i64::try_from(u).expect("fits"));
                vals.push(i64::try_from((g % 5) + 1).expect("fits"));
            }
            grps.push(i32::try_from(g).expect("fits"));
            uids.push(0);
            vals.push(10);
        }
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(Int32Array::from(grps)) as ArrayRef,
                Arc::new(Int64Array::from(uids)) as ArrayRef,
                Arc::new(Int64Array::from(vals)) as ArrayRef,
            ],
        )
        .expect("batch");
        write_vortex_batch_to_store(
            store,
            session,
            &format!("topk/part-{file_idx}.vortex"),
            &batch,
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fused_distinct_riders_exec_with_top_k_emits_exact_limit_and_preserves_order() {
    use arrow::array::Int32Array;
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    use crate::oracle::fused::merge::{DistinctTopKOrderBy, DistinctTopKSpec};
    use crate::oracle::fused::planner::fuse_vortex_plans;
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int32, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("val", DataType::Int64, false),
    ]));
    write_topk_int32_fixture(&store, &session, &schema).await;

    let tracker = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let pool: Arc<dyn MemoryPool> = tracker.clone();
    let ctx = make_vortex_listing_ctx(
        store,
        &session,
        schema,
        "memory://topk-exec/",
        "memory://topk-exec/topk/",
        4,
        Arc::clone(&pool),
    );
    let plan = ctx
        .sql("SELECT grp, COUNT(DISTINCT uid) AS d, SUM(val) AS s, COUNT(*) AS c, AVG(val) AS a FROM t GROUP BY grp")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    let exec = find_fused_distinct(&fused).expect("fused into FusedDistinctRidersExec");
    assert!(exec.top_k().is_none());
    assert_eq!(exec.spec().distinct_spec.distincts.len(), 1);
    assert_eq!(exec.spec().distinct_spec.riders.len(), 3);

    let tk = DistinctTopKSpec {
        limit: 5,
        offset: 2,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let cloned_exec = exec.with_top_k_cloned(Some(tk));
    assert_eq!(cloned_exec.top_k(), Some(tk));
    let exec_with_tk: Arc<dyn ExecutionPlan> = Arc::new(cloned_exec.with_top_k(Some(tk)));
    let batches = collect(exec_with_tk, ctx.task_ctx())
        .await
        .expect("execute with top_k");
    assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 5);

    let batch = &batches[0];
    let g_col = batch
        .column(0)
        .as_any()
        .downcast_ref::<Int32Array>()
        .expect("grp");
    let d_col = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let c_col = batch
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count(*)");
    let got_groups: Vec<i32> = (0..5).map(|r| g_col.value(r)).collect();
    assert_eq!(got_groups, vec![38, 51, 64, 77, 90]);
    for r in 0..5 {
        assert_eq!(d_col.value(r), 13);
        assert_eq!(c_col.value(r), 14);
    }
    assert!(tracker.peak_reserved() > 0);
    assert_eq!(pool.reserved(), 0);
}

/// Plans a fused Top-K [`FusedDistinctRidersExec`] over `raw_store` at `url_root`.
async fn plan_topk_exec_over_store(
    raw_store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    schema: &arrow::datatypes::SchemaRef,
    url_root: &str,
    width: usize,
    tk: crate::oracle::fused::merge::DistinctTopKSpec,
) -> FusedDistinctRidersExec {
    use crate::oracle::fused::planner::fuse_vortex_plans;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let ctx = make_vortex_listing_ctx(
        Arc::clone(raw_store),
        session,
        Arc::clone(schema),
        url_root,
        &format!("{url_root}live_cancel/"),
        width,
        pool,
    );
    let plan = ctx
        .sql("SELECT grp, COUNT(DISTINCT uid), SUM(val) FROM t GROUP BY grp")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    find_fused_distinct(&fused)
        .expect("FusedDistinctRidersExec")
        .with_top_k_cloned(Some(tk))
}

/// Asserts that aborting an in-flight fused Top-K execution while `>= 2`
/// workers are parked inside `ControlledObjectStore` drains active reads and
/// settles `pool.reserved() == 0` without releasing the park gate.
async fn assert_topk_in_flight_cancel_settles(
    raw_store: &Arc<dyn object_store::ObjectStore>,
    exec_cancel_arc: Arc<dyn datafusion::physical_plan::ExecutionPlan>,
) {
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStore;
    use tokio::sync::{Notify, watch};
    use url::Url;

    use crate::oracle::fused::test_support::ControlledObjectStore;

    let park_ready = Arc::new(Notify::new());
    let (park_tx, park_rx) = watch::channel(false);
    let controlled = Arc::new(
        ControlledObjectStore::with_overlap_barrier(Arc::clone(raw_store), 2).with_park_gate(
            2,
            Arc::clone(&park_ready),
            park_rx,
        ),
    );
    let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let rt_cancel = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&cancel_pool))
        .build_arc()
        .expect("rt");
    rt_cancel.register_object_store(
        &Url::parse("memory://live-cancel/").expect("url"),
        Arc::clone(&controlled) as Arc<dyn ObjectStore>,
    );
    let ctx_cancel = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(4),
        rt_cancel,
    );
    let task_ctx_cancel = ctx_cancel.task_ctx();

    let handle = tokio::spawn(async move { collect(exec_cancel_arc, task_ctx_cancel).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), park_ready.notified())
        .await
        .expect("at least 2 workers must overlap and park inside ControlledObjectStore");
    assert!(controlled.peak_active() >= 2);
    assert!(cancel_pool.reserved() > 0);

    handle.abort();
    let _ = handle.await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while (controlled.current_active() > 0 || cancel_pool.reserved() > 0)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(controlled.current_active(), 0);
    assert_eq!(cancel_pool.reserved(), 0);
    drop(park_tx);
}

/// Asserts that live boundary OOM under fused Top-K occurs after `>= 2`
/// workers overlap in I/O and settles active reads and memory reservations to 0.
async fn assert_topk_live_boundary_oom_settles(
    raw_store: &Arc<dyn object_store::ObjectStore>,
    oom_exec_template: &FusedDistinctRidersExec,
    tk: crate::oracle::fused::merge::DistinctTopKSpec,
) {
    use datafusion::error::DataFusionError;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStore;
    use url::Url;

    use crate::oracle::fused::test_support::{ControlledObjectStore, PeakTrackingPool};

    let run_topk = |store: Arc<dyn ObjectStore>, pool: Arc<dyn MemoryPool>| {
        let exec: Arc<dyn ExecutionPlan> = Arc::new(oom_exec_template.with_top_k_cloned(Some(tk)));
        async move {
            let rt = RuntimeEnvBuilder::new()
                .with_memory_pool(pool)
                .build_arc()
                .expect("rt");
            rt.register_object_store(&Url::parse("memory://live-oom/").expect("url"), store);
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(2),
                rt,
            );
            collect(exec, ctx.task_ctx()).await
        }
    };

    let baseline_tracker = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let baseline_pool: Arc<dyn MemoryPool> = baseline_tracker.clone();
    let ok_batches = run_topk(Arc::clone(raw_store), Arc::clone(&baseline_pool))
        .await
        .expect("baseline top-k run");
    assert_eq!(ok_batches[0].num_rows(), 10);
    assert_eq!(baseline_pool.reserved(), 0);
    let peak = baseline_tracker.peak_reserved();
    assert!(peak > 1024);

    let oom_controlled = Arc::new(ControlledObjectStore::with_overlap_barrier(
        Arc::clone(raw_store),
        2,
    ));
    let oom_tracker = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        (peak * 3) / 4,
    ))));
    let tight_pool: Arc<dyn MemoryPool> = oom_tracker.clone();
    let err = run_topk(
        Arc::clone(&oom_controlled) as Arc<dyn ObjectStore>,
        Arc::clone(&tight_pool),
    )
    .await
    .expect_err("tight pool must trigger ResourcesExhausted");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert!(oom_controlled.peak_active() >= 2);
    assert!(oom_tracker.peak_reserved() > 0);
    assert_eq!(oom_controlled.current_active(), 0);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Proves live in-flight cancellation (while `>= 2` workers are actively
/// overlapping inside [`ControlledObjectStore`] holding live reservations)
/// and live boundary OOM under fused Top-K both settle `current_active == 0`
/// and `pool.reserved() == 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fused_distinct_riders_exec_top_k_live_oom_and_in_flight_cancel_settle_to_zero() {
    use datafusion::physical_plan::ExecutionPlan;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    use crate::oracle::fused::merge::{DistinctTopKOrderBy, DistinctTopKSpec};

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let raw_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("val", DataType::Int64, false),
    ]));
    for file_idx in 0..4usize {
        let mut grps = Vec::new();
        let mut uids = Vec::new();
        let mut vals = Vec::new();
        for i in 0..500usize {
            grps.push(format!("g-{:04}", (file_idx * 100) + (i % 100)));
            uids.push(i64::try_from(i).expect("fits"));
            vals.push(i64::try_from(i % 17).expect("fits"));
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(grps)) as ArrayRef,
                Arc::new(Int64Array::from(uids)) as ArrayRef,
                Arc::new(Int64Array::from(vals)) as ArrayRef,
            ],
        )
        .expect("batch");
        write_vortex_batch_to_store(
            &raw_store,
            &session,
            &format!("live_cancel/part-{file_idx}.vortex"),
            &batch,
        )
        .await;
    }

    let tk = DistinctTopKSpec {
        limit: 10,
        offset: 0,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let exec_cancel_arc: Arc<dyn ExecutionPlan> = Arc::new(
        plan_topk_exec_over_store(
            &raw_store,
            &session,
            &schema,
            "memory://live-cancel/",
            4,
            tk,
        )
        .await,
    );
    assert_topk_in_flight_cancel_settles(&raw_store, exec_cancel_arc).await;

    let oom_exec_template =
        plan_topk_exec_over_store(&raw_store, &session, &schema, "memory://live-oom/", 2, tk).await;
    assert_topk_live_boundary_oom_settles(&raw_store, &oom_exec_template, tk).await;
}

/// Builds a 65,536-row BitPacked `(grp, uid)` Vortex struct array with mixed
/// ancestor validity for zero-per-tile-alloc and preparation-OOM testing.
fn build_bitpacked_64k_fixture(
    ctx: &mut vortex::array::ExecutionCtx,
) -> (
    vortex::array::ArrayRef,
    arrow::datatypes::SchemaRef,
    FusedDistinctSpec,
) {
    use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;

    let n = 65_536usize;
    let grp_vals: Vec<i32> = (0..n)
        .map(|i| i32::try_from(i % 8).expect("fits"))
        .collect();
    let uid_vals: Vec<i64> = (0..n)
        .map(|i| i64::try_from(i % 32).expect("fits"))
        .collect();
    let grp_prim = PrimitiveArray::new(Buffer::from_iter(grp_vals), Validity::NonNullable);
    let uid_prim = PrimitiveArray::new(Buffer::from_iter(uid_vals), Validity::NonNullable);
    let grp_bp = bitpack_encode(&grp_prim, 4, None, ctx)
        .expect("bitpack grp")
        .into_array();
    let uid_bp = bitpack_encode(&uid_prim, 6, None, ctx)
        .expect("bitpack uid")
        .into_array();
    let struct_validity = Validity::from_iter((0..n).map(|i| i % 16 != 0));
    let struct_arr = VortexStructArray::try_new(
        FieldNames::from(["grp", "uid"]),
        vec![grp_bp, uid_bp],
        n,
        struct_validity,
    )
    .expect("vortex struct")
    .into_array();
    let raw_schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int32, true),
        Field::new("uid", DataType::Int64, true),
    ]));
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int32)],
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
    (struct_arr, raw_schema, spec)
}

/// Asserts Part 2 of compressed-preparation testing: a tight pool between
/// `initial_scratch` and `high_water_after_span1` refuses with
/// `ResourcesExhausted` strictly before `PreparedPrimitive::try_new` allocates.
fn assert_compressed_prep_boundary_oom(
    struct_arr: vortex::array::ArrayRef,
    raw_schema: &arrow::datatypes::SchemaRef,
    spec: FusedDistinctSpec,
    needed_cols: &[usize],
    initial_scratch: usize,
    high_water_after_span1: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use datafusion::error::DataFusionError;

    let tight_limit = initial_scratch + 64;
    assert!(tight_limit < high_water_after_span1);
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
    let mut tight_scratch_res = FusedReservation::new("test_tight_prep", &tight_pool);
    tight_scratch_res
        .sync_exact(initial_scratch)
        .expect("initial scratch fits in tight pool");
    let mut tight_col_scratches: Vec<ColTileScratch> = needed_cols
        .iter()
        .map(|_| ColTileScratch::default())
        .collect();
    let mut tight_tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
    let mut tight_agg = FusedDistinctAggregator::new(spec, Arc::clone(&tight_pool), None);

    super::reset_prepared_entries();
    let err = {
        let mut driver = DistinctBatchDriver {
            col_scratches: &mut tight_col_scratches,
            tile_cols: &mut tight_tile_cols,
            scratch_res: &mut tight_scratch_res,
            aggregator: &mut tight_agg,
            ctx,
            cancel: None,
        };
        consume_distinct_scan_batch(
            &mut driver,
            VortexScanBatch::Vortex(struct_arr),
            raw_schema,
            needed_cols,
        )
    }
    .expect_err("compressed preparation exceeding tight pool must return ResourcesExhausted");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(super::prepared_entries(), 0);
    assert_eq!(tight_tile_cols.reuses(), 0);
    drop((
        tight_agg,
        tight_tile_cols,
        tight_col_scratches,
        tight_scratch_res,
    ));
    assert_eq!(tight_pool.reserved(), 0);
}

/// Proves:
/// 1. [`TileColsScratch`] performs ZERO per-tile `Vec<Option<TileColumn>>`
///    heap allocations across a multi-tile span (`reallocs() == 0` and
///    identical backing pointer/capacity across all 1,024-row tiles).
/// 2. Compressed [`vortex::encodings::fastlanes::BitPacked`] preparation
///    pre-admits `prepared_aux_bytes` BEFORE `PreparedPrimitive::try_new`
///    allocates, failing cleanly with `ResourcesExhausted` at a tight
///    preparation boundary and settling `pool.reserved() == 0`.
/// 3. High-water scratch reservation stays monotonically non-decreasing
///    across repeated spans (zero per-span shrink+regrow thrash).
#[test]
fn zero_per_tile_alloc_and_compressed_preparation_boundary_oom() {
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let vx_session = VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let (struct_arr, raw_schema, spec) = build_bitpacked_64k_fixture(&mut ctx);
    let needed_cols = collect_needed_columns(&spec);
    let initial_scratch = estimate_tile_scratch_bytes(&needed_cols, &raw_schema);

    let tracker = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        32 * 1024 * 1024,
    ))));
    let pool: Arc<dyn MemoryPool> = tracker.clone();
    let mut scratch_res = FusedReservation::new("test_zero_alloc_scratch", &pool);
    scratch_res
        .sync_exact(initial_scratch)
        .expect("initial scratch");
    let mut col_scratches: Vec<ColTileScratch> = needed_cols
        .iter()
        .map(|_| ColTileScratch::default())
        .collect();
    let mut tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
    let ptr_before = tile_cols.as_ptr();
    let cap_before = tile_cols.capacity();

    let mut agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&pool), None);
    super::reset_prepared_entries();
    {
        let mut driver = DistinctBatchDriver {
            col_scratches: &mut col_scratches,
            tile_cols: &mut tile_cols,
            scratch_res: &mut scratch_res,
            aggregator: &mut agg,
            ctx: &mut ctx,
            cancel: None,
        };
        consume_distinct_scan_batch(
            &mut driver,
            VortexScanBatch::Vortex(struct_arr.clone()),
            &raw_schema,
            &needed_cols,
        )
        .expect("consume compressed span 1");
    }
    assert!(super::prepared_entries() > 0);
    assert_eq!(tile_cols.reuses(), 64);
    assert_eq!(tile_cols.reallocs(), 0);
    assert_eq!(tile_cols.as_ptr(), ptr_before);
    assert_eq!(tile_cols.capacity(), cap_before);

    let high_water_after_span1 = scratch_res.reserved();
    assert!(high_water_after_span1 > initial_scratch);

    {
        let mut driver = DistinctBatchDriver {
            col_scratches: &mut col_scratches,
            tile_cols: &mut tile_cols,
            scratch_res: &mut scratch_res,
            aggregator: &mut agg,
            ctx: &mut ctx,
            cancel: None,
        };
        consume_distinct_scan_batch(
            &mut driver,
            VortexScanBatch::Vortex(struct_arr.clone()),
            &raw_schema,
            &needed_cols,
        )
        .expect("consume compressed span 2");
    }
    assert_eq!(tile_cols.reuses(), 128);
    assert_eq!(tile_cols.reallocs(), 0);
    assert_eq!(scratch_res.reserved(), high_water_after_span1);

    drop((tile_cols, col_scratches, scratch_res));
    let out = agg.finish_final().expect("finish");
    assert_eq!(out.num_rows(), 9);
    assert_eq!(pool.reserved(), 0);

    assert_compressed_prep_boundary_oom(
        struct_arr,
        &raw_schema,
        spec,
        &needed_cols,
        initial_scratch,
        high_water_after_span1,
        &mut ctx,
    );
}

/// Proves composite grouped DISTINCT (ClickBench Q11 shape) executes through
/// `FusedDistinctRidersExec`, keeps dictionary-backed composite keys zero-copy,
/// folds compactly with winner-only materialization (10 strings, 0 candidate
/// allocations, 0 arena bytes), preserves width invariance across W=1/2/4,
/// handles unordered 65-group output including NULLs, and resolves forced
/// component hash collisions exactly.
type Q11Row = (Option<i32>, Option<String>, i64);

fn inspect_q11_plan(
    plan: &Arc<dyn datafusion::physical_plan::ExecutionPlan>,
    fused_count: &mut usize,
    top_k_limit: &mut Option<usize>,
    legacy_agg_count: &mut usize,
) {
    let plan_any = plan.as_ref() as &dyn std::any::Any;
    if let Some(exec) = plan_any.downcast_ref::<FusedDistinctRidersExec>() {
        *fused_count += 1;
        *top_k_limit = exec.top_k.map(|tk| tk.limit);
    }
    if plan_any
        .downcast_ref::<datafusion::physical_plan::aggregates::AggregateExec>()
        .is_some()
        || plan.name().contains("VortexGroupBy")
    {
        *legacy_agg_count += 1;
    }
    for child in plan.children() {
        inspect_q11_plan(child, fused_count, top_k_limit, legacy_agg_count);
    }
}

async fn write_q11_composite_fixture(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &vortex::session::VortexSession,
) {
    use object_store::path::Path as ObjPath;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::io::object_store::ObjectStoreWrite;

    let base_dict_strings: Vec<String> = std::iter::once(String::new())
        .chain((0..8).map(|m| format!("model-{m:02}-long-value")))
        .chain(std::iter::once("unknown-model-long-value".to_owned()))
        .collect();
    let dict_len = base_dict_strings.len();

    for file_idx in 0..4usize {
        let reverse_codes = file_idx % 2 == 1;
        let dict_vals: Vec<&str> = if reverse_codes {
            base_dict_strings.iter().rev().map(String::as_str).collect()
        } else {
            base_dict_strings.iter().map(String::as_str).collect()
        };
        let code_for = |logical_idx: usize| -> u32 {
            let idx = if reverse_codes {
                dict_len - 1 - logical_idx
            } else {
                logical_idx
            };
            u32::try_from(idx).expect("dict code fits u32")
        };

        let total_rows = 64 * 256 + 3;
        let mut phones: Vec<Option<i32>> = Vec::with_capacity(total_rows);
        let mut model_codes: Vec<Option<u32>> = Vec::with_capacity(total_rows);
        let mut user_ids: Vec<Option<i64>> = Vec::with_capacity(total_rows);

        for g in 0..64usize {
            let phone = i32::try_from(g / 8).expect("phone");
            let model_code = code_for(1 + (g % 8));
            for row in 0..256usize {
                phones.push(Some(phone));
                model_codes.push(Some(model_code));
                user_ids.push(Some(i64::try_from(row % (g + 1)).expect("uid")));
            }
        }
        phones.push(Some(0));
        model_codes.push(Some(code_for(0)));
        user_ids.push(Some(1));
        phones.push(Some(0));
        model_codes.push(None);
        user_ids.push(Some(1));
        phones.push(None);
        model_codes.push(Some(code_for(9)));
        user_ids.push(None);

        let struct_arr = VortexStructArray::try_new(
            FieldNames::from(["MobilePhone", "MobilePhoneModel", "UserID"]),
            vec![
                PrimitiveArray::from_option_iter(phones).into_array(),
                DictArray::try_new(
                    PrimitiveArray::from_option_iter(model_codes).into_array(),
                    VarBinViewArray::from_iter_str(dict_vals).into_array(),
                )
                .expect("dict array")
                .into_array(),
                PrimitiveArray::from_option_iter(user_ids).into_array(),
            ],
            total_rows,
            Validity::NonNullable,
        )
        .expect("struct array")
        .into_array();

        let path = ObjPath::from(format!("q11/part-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .write(&mut writer, struct_arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }
}

fn make_q11_context(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &vortex::session::VortexSession,
    schema: &Arc<Schema>,
    width: usize,
) -> (datafusion::prelude::SessionContext, Arc<dyn MemoryPool>) {
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use url::Url;
    use vortex_datafusion::VortexFormat;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://q11-exec/").expect("url"),
        Arc::clone(store),
    );
    let ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(width),
        runtime,
    );
    let format = Arc::new(VortexFormat::new(session.clone()));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://q11-exec/q11/").expect("url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(schema)),
        )
        .expect("table"),
    );
    ctx.register_table("hits", table).expect("register");
    (ctx, pool)
}

fn collect_q11_rows(batches: Vec<RecordBatch>) -> Vec<Q11Row> {
    use arrow::array::Int32Array;

    let mut out = Vec::new();
    for batch in batches {
        let p_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("phone");
        let m_col = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("model");
        let u_col = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("u");
        for r in 0..batch.num_rows() {
            out.push((
                (!p_col.is_null(r)).then(|| p_col.value(r)),
                (!m_col.is_null(r)).then(|| m_col.value(r).to_owned()),
                u_col.value(r),
            ));
        }
    }
    out
}

async fn assert_q11_top10_width_invariance(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &vortex::session::VortexSession,
    schema: &Arc<Schema>,
    q11_sql: &str,
    expected_top10: &[Q11Row],
    unfused_top10: &[Q11Row],
) {
    use std::sync::atomic::Ordering;

    use datafusion::physical_plan::collect;

    use crate::oracle::fused::planner::fuse_vortex_plans;

    for width in [1usize, 2, 4] {
        let (ctx, pool) = make_q11_context(store, session, schema, width);
        let plan = ctx
            .sql(q11_sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        let (mut fused_count, mut top_k_limit, mut legacy_agg_count) = (0, None, 0);
        inspect_q11_plan(
            &fused,
            &mut fused_count,
            &mut top_k_limit,
            &mut legacy_agg_count,
        );
        assert_eq!(fused_count, 1, "expected one FusedDistinctRidersExec");
        assert_eq!(top_k_limit, Some(10), "expected internal Top-K limit 10");
        assert_eq!(legacy_agg_count, 0, "no legacy grouping/merge allowed");

        let probe = Arc::new(ParallelScanProbe::default());
        let probed = attach_scan_probe(fused, &probe);
        let rows = collect_q11_rows(
            collect(probed, ctx.task_ctx())
                .await
                .expect("collect fused"),
        );
        assert_eq!(
            pool.reserved(),
            0,
            "pool must settle to 0 for width={width}"
        );
        assert_eq!(rows, expected_top10, "width={width} output mismatch");
        assert_eq!(rows, unfused_top10, "width={width} unfused parity mismatch");
        assert_eq!(probe.composite_rows.load(Ordering::Relaxed), 65_540);
        assert_eq!(
            probe.composite_dictionary_rows.load(Ordering::Relaxed),
            65_540
        );
        assert_eq!(probe.composite_unique_pairs.load(Ordering::Relaxed), 2_080);
        assert_eq!(probe.composite_groups_folded.load(Ordering::Relaxed), 65);
        assert_eq!(probe.composite_winner_strings.load(Ordering::Relaxed), 10);
        assert_eq!(probe.composite_fallback_rows.load(Ordering::Relaxed), 0);
        assert_eq!(
            probe
                .composite_candidate_allocations
                .load(Ordering::Relaxed),
            0
        );
        assert_eq!(probe.arena_copied_bytes.load(Ordering::Relaxed), 0);
        assert!(probe.scan_opens.load(Ordering::Relaxed) > 0);
        let max_worker_heap = probe.composite_max_worker_heap_len.load(Ordering::Relaxed);
        assert!(
            (1..=10).contains(&max_worker_heap),
            "max worker heap len {max_worker_heap} out of 1..=10"
        );
        assert_eq!(
            probe.composite_max_final_heap_len.load(Ordering::Relaxed),
            10
        );
    }
}

async fn assert_q11_unordered_and_concurrent_collision(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &vortex::session::VortexSession,
    schema: &Arc<Schema>,
    unordered_sql: &str,
) {
    use datafusion::physical_plan::collect;

    use crate::oracle::fused::planner::fuse_vortex_plans;

    let mut expected_all: Vec<Q11Row> = (0..64_i32)
        .map(|g| {
            (
                Some(g / 8),
                Some(format!("model-{:02}-long-value", g % 8)),
                i64::from(g + 1),
            )
        })
        .collect();
    expected_all.push((None, Some("unknown-model-long-value".to_owned()), 0));
    expected_all.sort();

    let (ctx, pool) = make_q11_context(store, session, schema, 2);
    let fused = fuse_vortex_plans(
        ctx.sql(unordered_sql)
            .await
            .expect("unordered sql")
            .create_physical_plan()
            .await
            .expect("unordered plan"),
    );
    assert!(plan_contains_fused_distinct(&fused));
    let mut rows = collect_q11_rows(
        collect(fused, ctx.task_ctx())
            .await
            .expect("collect unordered"),
    );
    assert_eq!(pool.reserved(), 0);
    assert_eq!(rows.len(), 65);
    rows.sort();
    assert_eq!(rows, expected_all);

    let (collision_ctx, collision_pool) = make_q11_context(store, session, schema, 2);
    let (ordinary_ctx, ordinary_pool) = make_q11_context(store, session, schema, 2);
    let collision_plan = fuse_vortex_plans(
        collision_ctx
            .sql(unordered_sql)
            .await
            .expect("collision sql")
            .create_physical_plan()
            .await
            .expect("collision plan"),
    );
    let ordinary_plan = fuse_vortex_plans(
        ordinary_ctx
            .sql(unordered_sql)
            .await
            .expect("ordinary sql")
            .create_physical_plan()
            .await
            .expect("ordinary plan"),
    );
    let collision_probe = Arc::new(ParallelScanProbe {
        forced_composite_hash: Some(0x55AA_55AA_1234_5678),
        ..ParallelScanProbe::default()
    });
    let ordinary_probe = Arc::new(ParallelScanProbe::default());
    let (collision_batches, ordinary_batches) = tokio::join!(
        collect(
            attach_scan_probe(collision_plan, &collision_probe),
            collision_ctx.task_ctx(),
        ),
        collect(
            attach_scan_probe(ordinary_plan, &ordinary_probe),
            ordinary_ctx.task_ctx(),
        ),
    );
    let mut collision_rows = collect_q11_rows(collision_batches.expect("collect collision"));
    let mut ordinary_rows = collect_q11_rows(ordinary_batches.expect("collect ordinary"));
    collision_rows.sort();
    ordinary_rows.sort();
    assert_eq!(collision_rows, expected_all);
    assert_eq!(ordinary_rows, expected_all);
    assert_eq!(collision_pool.reserved(), 0);
    assert_eq!(ordinary_pool.reserved(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn composite_grouped_distinct_materializes_only_winners() {
    use datafusion::physical_plan::collect;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    use crate::oracle::fused::test_support::count_thread_allocation_stats;

    let (_, control) = count_thread_allocation_stats(|| std::hint::black_box(vec![0_u8; 4096]));
    assert!(control.total_calls() >= 1);
    assert!(control.allocated_bytes >= 4096);

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("MobilePhone", DataType::Int32, true),
        Field::new("MobilePhoneModel", DataType::Utf8, true),
        Field::new("UserID", DataType::Int64, true),
    ]));
    write_q11_composite_fixture(&store, &session).await;

    let q11_sql = r#"
        SELECT "MobilePhone", "MobilePhoneModel",
               COUNT(DISTINCT "UserID") AS u
        FROM hits
        WHERE "MobilePhoneModel" <> ''
        GROUP BY "MobilePhone", "MobilePhoneModel"
        ORDER BY u DESC
        LIMIT 10
    "#;
    let unordered_sql = r#"
        SELECT "MobilePhone", "MobilePhoneModel",
               COUNT(DISTINCT "UserID") AS u
        FROM hits
        WHERE "MobilePhoneModel" <> ''
        GROUP BY "MobilePhone", "MobilePhoneModel"
    "#;

    let expected_top10: Vec<Q11Row> = (54..=63_i32)
        .rev()
        .map(|g| {
            (
                Some(g / 8),
                Some(format!("model-{:02}-long-value", g % 8)),
                i64::from(g + 1),
            )
        })
        .collect();

    let (ctx_base, _) = make_q11_context(&store, &session, &schema, 2);
    let unfused_plan = ctx_base
        .sql(q11_sql)
        .await
        .expect("unfused sql")
        .create_physical_plan()
        .await
        .expect("unfused plan");
    let unfused_top10 = collect_q11_rows(
        collect(unfused_plan, ctx_base.task_ctx())
            .await
            .expect("collect unfused"),
    );
    assert_eq!(unfused_top10, expected_top10);

    assert_q11_top10_width_invariance(
        &store,
        &session,
        &schema,
        q11_sql,
        &expected_top10,
        &unfused_top10,
    )
    .await;
    assert_q11_unordered_and_concurrent_collision(&store, &session, &schema, unordered_sql).await;
}

include!("tests/projection_and_domains.rs");
mod composite_distinct_contracts;
mod owner_reuse_and_riders;

/// Verifies Q08/Q09 narrow and wide grouped `COUNT(DISTINCT)` owner sizing and
/// scratch reuse, local duplicate suppression, zero redundant rehashes and
/// rescatter, composite Q11 retention, and forced hash collision parity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g4_q08_q09_owner_reuse() {
    owner_reuse_and_riders::run_q08_q09_owner_reuse_suite().await;
}

/// Verifies rider multiplicity (`COUNT(*)`, `COUNT(x)`, `SUM`, `AVG`) before
/// DISTINCT suppression, NULL-only groups, negative and large values, tight
/// pool bounded subdivision without double-applying riders, and cancellation
/// settlement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g4_distinct_rider_multiplicity_and_pressure() {
    owner_reuse_and_riders::run_rider_multiplicity_and_pressure_suite().await;
}
