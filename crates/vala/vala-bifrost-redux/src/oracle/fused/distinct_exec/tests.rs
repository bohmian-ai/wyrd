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
    ColTileScratch, FusedDistinctRidersExec, ParallelScanProbe, PreparedDistinctCol,
    TileColsScratch, collect_needed_columns, consume_distinct_scan_batch,
    estimate_tile_scratch_bytes, prepare_column_span,
};

#[test]
fn prepared_tile_and_retained_flat_dict_consume_vortex_batch() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let vx_session = VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();

    // 1,500 rows (> FL_CHUNK_SIZE = 1,024) spanning 2 tiles.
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

    // Distinct key: i64 with 5 distinct values per group (0..5).
    let dist_vals: Vec<i64> = (0..n)
        .map(|i| i64::try_from((i / 2) % 5).expect("0..5"))
        .collect();
    let dist_arr =
        PrimitiveArray::new(Buffer::from_iter(dist_vals), Validity::NonNullable).into_array();

    // Rider value: constant 10i32.
    let rider_vals: Vec<i32> = vec![10i32; n];
    let rider_arr =
        PrimitiveArray::new(Buffer::from_iter(rider_vals), Validity::NonNullable).into_array();

    // Ancestor StructArray validity masks out row 0 (group "a").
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

    // Confirm prepare_column_span uses DictFlatU32 and PreparedPrimitive<i64>/<i32>
    // (NOT Arrow fallback!).
    let mut prep_res = FusedReservation::new("test_prep_check", &pool);
    let mut prep_aux = 0usize;
    let p_grp = prepare_column_span(
        struct_arr.unmasked_field(0),
        0,
        n,
        &struct_validity,
        raw_schema.field(0),
        0,
        &mut prep_aux,
        &mut prep_res,
        &mut ctx,
    )
    .expect("prepare grp");
    assert!(
        matches!(p_grp, PreparedDistinctCol::DictFlatU32 { .. }),
        "dictionary-encoded string column must use RetainedFlatDict + PreparedPrimitive<u32>"
    );
    let p_k = prepare_column_span(
        struct_arr.unmasked_field(1),
        0,
        n,
        &struct_validity,
        raw_schema.field(1),
        0,
        &mut prep_aux,
        &mut prep_res,
        &mut ctx,
    )
    .expect("prepare k");
    assert!(
        matches!(p_k, PreparedDistinctCol::I64(_)),
        "i64 column must use PreparedPrimitive<i64>"
    );
    let p_v = prepare_column_span(
        struct_arr.unmasked_field(2),
        0,
        n,
        &struct_validity,
        raw_schema.field(2),
        0,
        &mut prep_aux,
        &mut prep_res,
        &mut ctx,
    )
    .expect("prepare v");
    assert!(
        matches!(p_v, PreparedDistinctCol::I32(_)),
        "i32 column must use PreparedPrimitive<i32>"
    );
    drop(p_grp);
    drop(p_k);
    drop(p_v);
    drop(prep_res);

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
    consume_distinct_scan_batch(
        VortexScanBatch::Vortex(struct_arr.into_array()),
        &raw_schema,
        &needed_cols,
        &mut col_scratches,
        &mut tile_cols,
        &mut scratch_res,
        &mut agg,
        &mut ctx,
        None,
    )
    .expect("consume vortex scan batch");
    drop(tile_cols);
    drop(col_scratches);
    drop(scratch_res);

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

    // Row 0 had ancestor StructArray null -> group NULL gets (0 distinct, NULL sum, 1 COUNT(*)).
    assert_eq!(by_grp.get(&None), Some(&(0, None, 1)));
    // Group "a" gets 749 valid rows -> 5 distinct keys, sum = 7490, count = 749.
    assert_eq!(
        by_grp.get(&Some("a".to_owned())),
        Some(&(5, Some(7_490), 749))
    );
    // Group "b" gets 750 valid rows -> 5 distinct keys, sum = 7500, count = 750.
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
/// invariance across `W = 1, 2, 4`, and real fused `Partial -> Final`
/// execution parity with `Single` mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_admission_and_live_parallel_morsel_scan_width_invariance() {
    use arrow::array::Float64Array;
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

    use crate::oracle::fused::planner::fuse_vortex_plans;

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("region", DataType::Int64, false),
        Field::new("uid", DataType::Int64, true),
        Field::new("val", DataType::Int64, false),
        Field::new("phrase", DataType::Utf8, true),
    ]));

    // Write 4 separate Vortex files so MorselScheduler distributes >= 4 morsels.
    for file_idx in 0..4usize {
        let n = 500usize;
        let mut regions = Vec::with_capacity(n);
        let mut uids = Vec::with_capacity(n);
        let mut vals = Vec::with_capacity(n);
        let mut phrases = Vec::with_capacity(n);
        for i in 0..n {
            let g = i64::try_from(i % 6).expect("0..6");
            regions.push(g);
            if g == 5 {
                uids.push(None);
            } else {
                uids.push(Some(i64::try_from((file_idx * 17 + i) % 40).expect("fits")));
            }
            vals.push(i64::try_from((i % 11) + 1).expect("1..11"));
            phrases.push(Some(format!("p_{}", (file_idx + i) % 15)));
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(regions)) as ArrayRef,
                Arc::new(Int64Array::from(uids)) as ArrayRef,
                Arc::new(Int64Array::from(vals)) as ArrayRef,
                Arc::new(StringArray::from(phrases)) as ArrayRef,
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("distinct_exec/part-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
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

    let make_ctx = |width: usize| {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://dist-exec/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(width),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session.clone()));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://dist-exec/distinct_exec/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");
        (ctx, pool)
    };

    // Class A: Positive admission (Q04 global, Q09 grouped+riders, Q11 2-group-cols)
    // AND negative rejection (Q22 string MIN rider).
    let (ctx_a, _) = make_ctx(4);
    let q04_plan = ctx_a
        .sql("SELECT COUNT(DISTINCT uid) FROM t")
        .await
        .expect("q04 sql")
        .create_physical_plan()
        .await
        .expect("q04 plan");
    assert!(
        plan_contains_fused_distinct(&fuse_vortex_plans(q04_plan)),
        "Q04 global distinct must be admitted by FusedDistinctRidersExec"
    );

    let q09_plan = ctx_a
        .sql("SELECT region, COUNT(DISTINCT uid), SUM(val), COUNT(*), AVG(val) FROM t GROUP BY region")
        .await
        .expect("q09 sql")
        .create_physical_plan()
        .await
        .expect("q09 plan");
    assert!(
        plan_contains_fused_distinct(&fuse_vortex_plans(q09_plan)),
        "Q09 grouped distinct with numeric riders must be admitted by FusedDistinctRidersExec"
    );

    let q11_plan = ctx_a
        .sql("SELECT region, uid, COUNT(DISTINCT phrase) FROM t GROUP BY region, uid")
        .await
        .expect("q11 sql")
        .create_physical_plan()
        .await
        .expect("q11 plan");
    assert!(
        plan_contains_fused_distinct(&fuse_vortex_plans(q11_plan)),
        "two-column grouped distinct must use fused distinct"
    );

    let q22_plan = ctx_a
        .sql("SELECT region, COUNT(DISTINCT uid), MIN(phrase) FROM t GROUP BY region")
        .await
        .expect("q22 sql")
        .create_physical_plan()
        .await
        .expect("q22 plan");
    assert!(
        !plan_contains_fused_distinct(&fuse_vortex_plans(q22_plan)),
        "Q22 string MIN rider must be declined by FusedDistinctRidersExec"
    );

    // Independent oracle computed directly from the 4 files' raw rows
    // (never relying solely on W=1 self-comparison).
    let mut expected_oracle: HashMap<i64, (i64, i64, i64, u64)> = HashMap::new();
    {
        let mut distinct_sets: HashMap<i64, std::collections::HashSet<i64>> = HashMap::new();
        let mut sums: HashMap<i64, (i64, i64)> = HashMap::new();
        for file_idx in 0..4usize {
            for i in 0..500usize {
                let g = i64::try_from(i % 6).expect("0..6");
                let v = i64::try_from((i % 11) + 1).expect("1..11");
                let entry = sums.entry(g).or_insert((0, 0));
                entry.0 += v;
                entry.1 += 1;
                if g != 5 {
                    distinct_sets
                        .entry(g)
                        .or_default()
                        .insert(i64::try_from((file_idx * 17 + i) % 40).expect("fits"));
                }
            }
        }
        for (g, (sum, cnt)) in sums {
            let d = distinct_sets
                .get(&g)
                .map_or(0, |s| i64::try_from(s.len()).expect("fits"));
            let avg_bits = ((sum as f64) / (cnt as f64)).to_bits();
            expected_oracle.insert(g, (d, sum, cnt, avg_bits));
        }
    }

    // Class B: Live multi-worker concurrency (genuine overlap via barrier)
    // & width-invariance across W = 1, 2, 4 against the independent oracle.
    for width in [1usize, 2, 4] {
        let (ctx, pool) = make_ctx(width);
        let plan = ctx
            .sql("SELECT region, COUNT(DISTINCT uid), SUM(val), COUNT(*), AVG(val) FROM t GROUP BY region")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        assert!(plan_contains_fused_distinct(&fused));
        let probe = ParallelScanProbe::with_overlap_barrier(if width == 4 { 2 } else { 0 });
        let probed = attach_scan_probe(fused, &probe);
        let batches = collect(probed, ctx.task_ctx())
            .await
            .expect("execute fused distinct");
        assert_eq!(
            pool.reserved(),
            0,
            "pool must settle to 0 for width={width}"
        );

        if width == 4 {
            assert!(
                probe.peak_concurrent() >= 2,
                "W=4 over 4 Vortex files must prove genuine concurrent worker overlap (peak={})",
                probe.peak_concurrent()
            );
        }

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
                let avg_bits = avg_col.value(row).to_bits();
                results.insert(
                    grp_col.value(row),
                    (
                        dist_col.value(row),
                        sum_col.value(row),
                        cnt_col.value(row),
                        avg_bits,
                    ),
                );
            }
        }
        assert_eq!(results.len(), 6);
        assert_eq!(
            results.get(&5).map(|v| v.0),
            Some(0),
            "all-null distinct group 5 must be preserved with count 0"
        );
        assert_eq!(
            results, expected_oracle,
            "width={width} must match independent oracle"
        );
    }

    // Real fused Partial -> Final execution: fuse ONLY the worker-stage
    // subtree below DataFusion's top-level `AggregateExec(Final)` (just as
    // distributed workers invoke `fuse_worker_vortex_plans`), then execute
    // `AggregateExec(Final) -> ... -> FusedDistinctRidersExec(mode=Partial)`
    // and assert exact parity with `Single` mode.
    let (ctx_pf, pool_pf) = make_ctx(4);
    let plan_pf = ctx_pf
        .sql("SELECT region, COUNT(DISTINCT uid), SUM(val), COUNT(*), AVG(val) FROM t GROUP BY region")
        .await
        .expect("pf sql")
        .create_physical_plan()
        .await
        .expect("pf plan");
    let fused_pf = fuse_partial_worker_stages(plan_pf);
    assert!(
        plan_contains_fused_distinct_mode(&fused_pf, AggregateOutputMode::Partial),
        "worker fusion must fuse Partial AggregateExec into FusedDistinctRidersExec(mode=Partial)"
    );
    assert!(
        !plan_contains_fused_distinct_mode(&fused_pf, AggregateOutputMode::Final)
            && !plan_contains_fused_distinct_mode(&fused_pf, AggregateOutputMode::Single),
        "worker fusion must leave DataFusion Final AggregateExec above Partial FusedDistinctRidersExec"
    );
    let pf_batches = collect(fused_pf, ctx_pf.task_ctx())
        .await
        .expect("execute fused Partial->Final");
    assert_eq!(pool_pf.reserved(), 0);
    let mut pf_results = HashMap::new();
    for batch in pf_batches {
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
            let avg_bits = avg_col.value(row).to_bits();
            pf_results.insert(
                grp_col.value(row),
                (
                    dist_col.value(row),
                    sum_col.value(row),
                    cnt_col.value(row),
                    avg_bits,
                ),
            );
        }
    }
    assert_eq!(
        pf_results, expected_oracle,
        "fused Partial->Final execution must match independent oracle identically"
    );

    // Class C: Q08/Q09 SQL with ORDER BY / LIMIT wrappers, Q11/Q22 fallback
    // execution parity, and empty-input nested SUM(COUNT(...)) NULL semantics.
    let (ctx_sql, pool_sql) = make_ctx(4);
    let run_parity = |sql: &'static str, expect_fused: bool| {
        let ctx_ref = &ctx_sql;
        async move {
            let base_plan = ctx_ref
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
                "unexpected fusion admission for SQL: {sql}\nbase plan:\n{}",
                datafusion::physical_plan::displayable(base_plan.as_ref()).indent(true)
            );
            let expected = collect(base_plan, ctx_ref.task_ctx())
                .await
                .expect("collect unfused");
            let actual = collect(fused_plan, ctx_ref.task_ctx())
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
    };

    // Q08 with ORDER BY / LIMIT wrapper (admitted by FusedDistinctRidersExec).
    let _ = run_parity(
        "SELECT region, COUNT(DISTINCT uid) AS d FROM t GROUP BY region ORDER BY d DESC, region ASC LIMIT 3",
        true,
    )
    .await;

    // Q09 with ORDER BY / LIMIT wrapper (admitted by FusedDistinctRidersExec).
    let _ = run_parity(
        "SELECT region, SUM(val) AS s, COUNT(*) AS c, AVG(val) AS a, COUNT(DISTINCT uid) AS d FROM t GROUP BY region ORDER BY c DESC, region ASC LIMIT 4",
        true,
    )
    .await;

    // Q11 two-column composite grouped distinct execution parity.
    let _ = run_parity(
        "SELECT region, uid, COUNT(DISTINCT phrase) AS d FROM t GROUP BY region, uid ORDER BY region ASC, uid ASC",
        true,
    )
    .await;

    // Q22 declined shape fallback execution parity.
    let _ = run_parity(
        "SELECT region, COUNT(DISTINCT uid) AS d, MIN(phrase) AS m FROM t GROUP BY region ORDER BY region ASC",
        false,
    )
    .await;

    // Empty-input nested SUM(COUNT(...)) (two-level SingleDistinctToGroupBy
    // shape: outer COUNT(uid), SUM(count(*)) over inner GROUP BY uid, COUNT(*))
    // must be admitted by FusedDistinctRidersExec and preserve SQL NULL
    // (not 0), while direct COUNT(*) still emits 0.
    let nested_empty = run_parity(
        "SELECT COUNT(uid), SUM(\"count(*)\") FROM (SELECT uid, COUNT(*) FROM t WHERE region = 999 GROUP BY uid) sub",
        true,
    )
    .await;
    assert_eq!(nested_empty.len(), 1);
    assert_eq!(nested_empty[0].num_rows(), 1);
    assert!(
        !nested_empty[0].column(0).is_null(0),
        "COUNT(DISTINCT uid) on empty input must be non-null 0"
    );
    assert!(
        nested_empty[0].column(1).is_null(0),
        "nested SUM(COUNT(*)) on empty input must be SQL NULL, not 0"
    );

    let direct_empty = run_parity(
        "SELECT COUNT(DISTINCT uid), COUNT(*) FROM t WHERE region = 999",
        true,
    )
    .await;
    assert_eq!(direct_empty.len(), 1);
    assert_eq!(direct_empty[0].num_rows(), 1);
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

    // A small file can seed the full width. Its three rows must still count exactly once.
    let single_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let single_batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1_i64, 2, 1])) as ArrayRef,
            Arc::new(Int64Array::from(vec![Some(10_i64), Some(20), Some(10)])) as ArrayRef,
            Arc::new(Int64Array::from(vec![5_i64, 6, 7])) as ArrayRef,
            Arc::new(StringArray::from(vec![Some("a"), Some("b"), Some("a")])) as ArrayRef,
        ],
    )
    .expect("single batch");
    let arr = session
        .arrow()
        .from_arrow_record_batch(single_batch.clone(), &single_batch.schema())
        .expect("arrow to vortex");
    let path = ObjPath::from("single_morsel/part-0.vortex");
    let mut writer = ObjectStoreWrite::new(Arc::clone(&single_store), &path)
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

    let single_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let single_rt = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&single_pool))
        .build_arc()
        .expect("rt");
    single_rt.register_object_store(
        &Url::parse("memory://single-morsel/").expect("url"),
        Arc::clone(&single_store),
    );
    let single_ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(4),
        single_rt,
    );
    let single_table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(
                ListingTableUrl::parse("memory://single-morsel/single_morsel/").expect("url"),
            )
            .with_listing_options(
                ListingOptions::new(Arc::new(VortexFormat::new(session)))
                    .with_file_extension(".vortex"),
            )
            .with_schema(schema),
        )
        .expect("table"),
    );
    single_ctx
        .register_table("t", single_table)
        .expect("register");
    let single_plan = single_ctx
        .sql("SELECT COUNT(DISTINCT uid) FROM t")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let single_fused = fuse_vortex_plans(single_plan);
    let single_probe = ParallelScanProbe::with_overlap_barrier(0);
    let single_probed = attach_scan_probe(single_fused, &single_probe);
    let result = collect(single_probed, single_ctx.task_ctx())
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
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fused_distinct_riders_exec_with_top_k_emits_exact_limit_and_preserves_order() {
    use arrow::array::Int32Array;
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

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

    // Write 4 Vortex files covering 200 primitive Int32 groups with known
    // distinct counts and rider sums.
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
            // Duplicate distinct pair to verify rider multiplicity.
            grps.push(i32::try_from(g).expect("fits"));
            uids.push(0);
            vals.push(10);
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(grps)) as ArrayRef,
                Arc::new(Int64Array::from(uids)) as ArrayRef,
                Arc::new(Int64Array::from(vals)) as ArrayRef,
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("topk/part-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }

    let inner_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let tracker = Arc::new(PeakTrackingPool::new(inner_pool));
    let pool: Arc<dyn MemoryPool> = tracker.clone();
    let rt = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("rt");
    rt.register_object_store(
        &Url::parse("memory://topk-exec/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(4), rt);
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(
                ListingTableUrl::parse("memory://topk-exec/topk/").expect("url"),
            )
            .with_listing_options(
                ListingOptions::new(Arc::new(VortexFormat::new(session)))
                    .with_file_extension(".vortex"),
            )
            .with_schema(schema),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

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
    let total_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(total_rows, 5, "fused Top-K must emit exactly limit=5 rows");

    // Groups with max distinct count (13) are g = 12, 25, 38, 51, 64, 77, 90, ...
    // With OFFSET 2, LIMIT 5 and grp ASC tie-break, winners are 38, 51, 64, 77, 90.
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

/// Proves live in-flight cancellation (while `>= 2` workers are actively
/// overlapping inside [`ControlledObjectStore`] holding live reservations)
/// and live boundary OOM under fused Top-K both settle `current_active == 0`
/// and `pool.reserved() == 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fused_distinct_riders_exec_top_k_live_oom_and_in_flight_cancel_settle_to_zero() {
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::error::DataFusionError;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use tokio::sync::{Notify, watch};
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

    use crate::oracle::fused::merge::{DistinctTopKOrderBy, DistinctTopKSpec};
    use crate::oracle::fused::planner::fuse_vortex_plans;
    use crate::oracle::fused::test_support::{ControlledObjectStore, PeakTrackingPool};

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
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("live_cancel/part-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&raw_store), &path)
            .await
            .expect("writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }

    let tk = DistinctTopKSpec {
        limit: 10,
        offset: 0,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };

    // Plan against raw_store first so footer reads during planning never
    // trip ControlledObjectStore's execution-time barrier or park gate.
    let plan_rt = RuntimeEnvBuilder::new().build_arc().expect("plan rt");
    plan_rt.register_object_store(
        &Url::parse("memory://live-cancel/").expect("url"),
        Arc::clone(&raw_store),
    );
    let plan_ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(4), plan_rt);
    let table_plan = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(
                ListingTableUrl::parse("memory://live-cancel/live_cancel/").expect("url"),
            )
            .with_listing_options(
                ListingOptions::new(Arc::new(VortexFormat::new(session.clone())))
                    .with_file_extension(".vortex"),
            )
            .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    plan_ctx.register_table("t", table_plan).expect("register");
    let plan_cancel = plan_ctx
        .sql("SELECT grp, COUNT(DISTINCT uid), SUM(val) FROM t GROUP BY grp")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused_cancel = fuse_vortex_plans(plan_cancel);
    let exec_cancel = find_fused_distinct(&fused_cancel)
        .expect("FusedDistinctRidersExec")
        .with_top_k_cloned(Some(tk));
    let exec_cancel_arc: Arc<dyn ExecutionPlan> = Arc::new(exec_cancel);

    // --- Part 1: Live in-flight cancellation while >= 2 workers are parked inside I/O ---
    let park_ready = Arc::new(Notify::new());
    let (park_tx, park_rx) = watch::channel(false);
    let controlled = Arc::new(
        ControlledObjectStore::with_overlap_barrier(Arc::clone(&raw_store), 2).with_park_gate(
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
    assert!(
        controlled.peak_active() >= 2,
        "expected >= 2 overlapping workers, got {}",
        controlled.peak_active()
    );
    assert!(
        cancel_pool.reserved() > 0,
        "parked workers must hold live reservations before cancellation"
    );

    // Abort the running query task (simulating in-flight stream drop)
    // WITHOUT releasing `park_tx` or cancelling any external parent token:
    // inner workers must unwind and release all reservations solely from
    // future drop while the parked object-store I/O gate stays closed.
    handle.abort();
    let _ = handle.await;

    // Wait briefly for aborted worker Drop impls to finish unwinding while
    // `park_tx` remains alive and closed.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while (controlled.current_active() > 0 || cancel_pool.reserved() > 0)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        controlled.current_active(),
        0,
        "in-flight active drop must drain all parked store reads to 0 without releasing park_tx"
    );
    assert_eq!(
        cancel_pool.reserved(),
        0,
        "in-flight active drop must settle memory pool to 0 without releasing park_tx"
    );
    drop(park_tx);

    // --- Part 2: Live boundary OOM under fused Top-K with proven concurrent overlap ---
    let baseline_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let baseline_tracker = Arc::new(PeakTrackingPool::new(baseline_inner));
    let baseline_pool: Arc<dyn MemoryPool> = baseline_tracker.clone();

    let oom_plan_rt = RuntimeEnvBuilder::new().build_arc().expect("oom plan rt");
    oom_plan_rt.register_object_store(
        &Url::parse("memory://live-oom/").expect("url"),
        Arc::clone(&raw_store),
    );
    let oom_plan_ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(2),
        oom_plan_rt,
    );
    let oom_table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(
                ListingTableUrl::parse("memory://live-oom/live_cancel/").expect("url"),
            )
            .with_listing_options(
                ListingOptions::new(Arc::new(VortexFormat::new(session)))
                    .with_file_extension(".vortex"),
            )
            .with_schema(schema),
        )
        .expect("table"),
    );
    oom_plan_ctx
        .register_table("t", oom_table)
        .expect("register");
    let oom_plan = oom_plan_ctx
        .sql("SELECT grp, COUNT(DISTINCT uid), SUM(val) FROM t GROUP BY grp")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let oom_fused = fuse_vortex_plans(oom_plan);
    let oom_exec_template = find_fused_distinct(&oom_fused)
        .expect("FusedDistinctRidersExec")
        .with_top_k_cloned(Some(tk));

    let run_topk_with_store_and_pool = |store: Arc<dyn ObjectStore>, pool: Arc<dyn MemoryPool>| {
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

    let ok_batches =
        run_topk_with_store_and_pool(Arc::clone(&raw_store), Arc::clone(&baseline_pool))
            .await
            .expect("baseline top-k run");
    assert_eq!(ok_batches[0].num_rows(), 10);
    assert_eq!(baseline_pool.reserved(), 0);
    let peak = baseline_tracker.peak_reserved();
    assert!(
        peak > 1024,
        "expected non-trivial peak reservation, got {peak}"
    );

    // Wire ControlledObjectStore(overlap_barrier = 2) with a boundary pool
    // (`peak * 3 / 4`) sized so both workers pass initial scratch admission
    // and genuinely overlap inside I/O before hitting live ResourcesExhausted
    // on dynamic growth / merge.
    let oom_controlled = Arc::new(ControlledObjectStore::with_overlap_barrier(
        Arc::clone(&raw_store),
        2,
    ));
    let tight_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new((peak * 3) / 4));
    let oom_tracker = Arc::new(PeakTrackingPool::new(tight_inner));
    let tight_pool: Arc<dyn MemoryPool> = oom_tracker.clone();
    let err = run_topk_with_store_and_pool(
        Arc::clone(&oom_controlled) as Arc<dyn ObjectStore>,
        Arc::clone(&tight_pool),
    )
    .await
    .expect_err("tight pool must trigger ResourcesExhausted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert!(
        oom_controlled.peak_active() >= 2,
        "live OOM must occur after >= 2 workers genuinely overlapped in I/O (got {})",
        oom_controlled.peak_active()
    );
    assert!(
        oom_tracker.peak_reserved() > 0,
        "workers must have held live reservations before OOM"
    );
    assert_eq!(
        oom_controlled.current_active(),
        0,
        "live OOM must drain all active store reads to 0"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "live OOM must settle all reservations to 0"
    );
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
    use datafusion::error::DataFusionError;
    use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;

    use crate::oracle::fused::test_support::PeakTrackingPool;

    let vx_session = VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();

    // 65,536 rows = 64 tiles of 1,024 rows, BitPacked compressed with mixed
    // ancestor validity so `prepared_aux_bytes` is non-trivial (~25 KiB+).
    let n = 65_536usize;
    let grp_vals: Vec<i32> = (0..n)
        .map(|i| i32::try_from(i % 8).expect("fits"))
        .collect();
    let uid_vals: Vec<i64> = (0..n)
        .map(|i| i64::try_from(i % 32).expect("fits"))
        .collect();
    let grp_prim = PrimitiveArray::new(Buffer::from_iter(grp_vals), Validity::NonNullable);
    let uid_prim = PrimitiveArray::new(Buffer::from_iter(uid_vals), Validity::NonNullable);
    let grp_bp = bitpack_encode(&grp_prim, 4, None, &mut ctx)
        .expect("bitpack grp")
        .into_array();
    let uid_bp = bitpack_encode(&uid_prim, 6, None, &mut ctx)
        .expect("bitpack uid")
        .into_array();

    let struct_valid: Vec<bool> = (0..n).map(|i| i % 16 != 0).collect();
    let struct_validity = Validity::from_iter(struct_valid);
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
    let needed_cols = collect_needed_columns(&spec);
    let initial_scratch = estimate_tile_scratch_bytes(&needed_cols, &raw_schema);

    // --- Part 1: Zero per-tile Vec<Option<TileColumn>> allocation + high-water ---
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
    consume_distinct_scan_batch(
        VortexScanBatch::Vortex(struct_arr.clone()),
        &raw_schema,
        &needed_cols,
        &mut col_scratches,
        &mut tile_cols,
        &mut scratch_res,
        &mut agg,
        &mut ctx,
        None,
    )
    .expect("consume compressed span 1");
    assert!(
        super::prepared_entries() > 0,
        "Part 1 must enter PreparedPrimitive::try_new so prepared_entries counter is non-vacuous"
    );

    assert_eq!(tile_cols.reuses(), 64, "must serve all 64 1,024-row tiles");
    assert_eq!(
        tile_cols.reallocs(),
        0,
        "tile_cols must perform ZERO per-tile heap reallocations"
    );
    assert_eq!(tile_cols.as_ptr(), ptr_before);
    assert_eq!(tile_cols.capacity(), cap_before);

    // High-water reservation must exceed `initial_scratch` because
    // `prepared_aux_bytes` was pre-admitted for the compressed BitPacked spans,
    // and must NOT shrink after span 1 completes.
    let high_water_after_span1 = scratch_res.reserved();
    assert!(
        high_water_after_span1 > initial_scratch,
        "compressed preparation must pre-admit prepared_aux_bytes above initial_scratch ({high_water_after_span1} <= {initial_scratch})"
    );

    // Consuming a second identical span must preserve high-water without shrink+regrow.
    consume_distinct_scan_batch(
        VortexScanBatch::Vortex(struct_arr.clone()),
        &raw_schema,
        &needed_cols,
        &mut col_scratches,
        &mut tile_cols,
        &mut scratch_res,
        &mut agg,
        &mut ctx,
        None,
    )
    .expect("consume compressed span 2");
    assert_eq!(tile_cols.reuses(), 128);
    assert_eq!(tile_cols.reallocs(), 0);
    assert_eq!(
        scratch_res.reserved(),
        high_water_after_span1,
        "high-water scratch reservation must not shrink or thrash across spans"
    );

    drop(tile_cols);
    drop(col_scratches);
    drop(scratch_res);
    let out = agg.finish_final().expect("finish");
    assert_eq!(out.num_rows(), 9, "8 valid groups + 1 ancestor-NULL group");
    assert_eq!(pool.reserved(), 0);

    // --- Part 2: Compressed-preparation boundary-OOM ---
    // Budget admits `initial_scratch + 64 B` (so worker startup succeeds) but
    // rejects `initial_scratch + prepared_aux_bytes` BEFORE `PreparedPrimitive::try_new`.
    let tight_limit = initial_scratch + 64;
    assert!(
        tight_limit < high_water_after_span1,
        "tight_limit {tight_limit} must lie strictly below prepared high-water {high_water_after_span1}"
    );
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
    let err = consume_distinct_scan_batch(
        VortexScanBatch::Vortex(struct_arr),
        &raw_schema,
        &needed_cols,
        &mut tight_col_scratches,
        &mut tight_tile_cols,
        &mut tight_scratch_res,
        &mut tight_agg,
        &mut ctx,
        None,
    )
    .expect_err("compressed preparation exceeding tight pool must return ResourcesExhausted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted during preparation, got {err:?}"
    );
    assert_eq!(
        super::prepared_entries(),
        0,
        "preparation boundary OOM must refuse strictly BEFORE PreparedPrimitive::try_new"
    );
    assert_eq!(
        tight_tile_cols.reuses(),
        0,
        "OOM must fire during preparation BEFORE decoding any tile"
    );
    drop(tight_agg);
    drop(tight_tile_cols);
    drop(tight_col_scratches);
    drop(tight_scratch_res);
    assert_eq!(
        tight_pool.reserved(),
        0,
        "all reservations must settle to 0 after preparation boundary OOM"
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
