use super::*;
use arrow::array::{Int64Array, StringArray};
use arrow::datatypes::{Field, Schema};
use datafusion::datasource::memory::DataSourceExec;
use datafusion::physical_plan::collect;
use datafusion::physical_plan::metrics::MetricValue;
use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
use vortex::array::validity::Validity;
use vortex::file::{OpenOptionsSessionExt as _, WriteOptionsSessionExt as _};
use vortex::io::object_store::ObjectStoreWrite;
use vortex_datafusion::VortexFormat;

use crate::storage::file_cache::PreparedColumnStats;

fn make_granule(
    row_range: (u64, u64),
    min: Option<StatScalar>,
    max: Option<StatScalar>,
    non_null: Option<u32>,
    null_count: Option<u32>,
    exact: bool,
) -> GranuleStats {
    GranuleStats {
        row_range,
        min,
        max,
        non_null,
        null_count,
        nan_count: Some(0),
        sum_i128: None,
        sum_overflow: false,
        dict_code_range: None,
        exact,
    }
}

fn find_scan(plan: &Arc<dyn ExecutionPlan>) -> Option<(FileScanConfig, VortexSource)> {
    if let Some(dse) = plan.downcast_ref::<DataSourceExec>()
        && let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>()
        && let Some(vs) = fsc.file_source().downcast_ref::<VortexSource>()
    {
        return Some((fsc.clone(), vs.clone()));
    }
    for child in plan.children() {
        if let Some(found) = find_scan(child) {
            return Some(found);
        }
    }
    None
}

/// Writes `batches` to separate Vortex files in an in-memory object store
/// and returns a `SessionContext` with table `t` registered plus its
/// underlying `(FileScanConfig, VortexSource, SchemaRef)`.
async fn setup_vortex_scan_fixture(
    batches: &[RecordBatch],
    filter_sql: Option<&str>,
) -> (
    datafusion::prelude::SessionContext,
    FileScanConfig,
    VortexSource,
    SchemaRef,
) {
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = batches[0].schema();
    for (idx, batch) in batches.iter().enumerate() {
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("data/part-{idx}.vortex"));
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
            .expect("shutdown writer");
    }

    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://topk/").expect("url"),
        Arc::clone(&store),
    );
    let config = SessionConfig::new().with_target_partitions(2);
    let ctx = SessionContext::new_with_config_rt(config, runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://topk/data/").expect("table url");
    let table_cfg = ListingTableConfig::new(table_url)
        .with_listing_options(opts)
        .with_schema(Arc::clone(&schema));
    let table = Arc::new(ListingTable::try_new(table_cfg).expect("listing table"));
    ctx.register_table("t", table).expect("register table");

    let sql = match filter_sql {
        Some(pred) => format!("SELECT * FROM t WHERE {pred}"),
        None => "SELECT * FROM t".to_owned(),
    };
    let plan = ctx
        .sql(&sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("physical plan");

    let (fsc, vs) = find_scan(&plan).expect("DataSourceExec(VortexSource) present");
    let scan_schema = plan.schema();
    (ctx, fsc, vs, scan_schema)
}

fn metric_count(plan: &dyn ExecutionPlan, name: &str) -> Option<usize> {
    let set = plan.metrics()?;
    let mut found = false;
    let mut total = 0usize;
    for m in set.iter() {
        if let MetricValue::Count {
            name: metric_name,
            count,
        } = m.value()
            && metric_name.as_ref() == name
        {
            found = true;
            total += count.value();
        }
    }
    found.then_some(total)
}

/// Required Acceptance 3.6:
/// `(a,4,40),(a,3,30)` in earlier span and `(a,1,11),(a,2,20),(b,1,10)` in
/// last span of a file sorted on leading key `key` alone, with a separate
/// filtered-out `(a,0,99)` row. `ORDER BY key, secondary LIMIT 2 OFFSET 1`
/// must return payload IDs `[20, 30]` in that order, and Phase 2 payload
/// gather must touch only admitted locators (`<= skip + fetch`).
#[tokio::test]
async fn top_k_scan_required_acceptance_3_6_offset_and_late_gather_work() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Utf8, false),
        Field::new("secondary", DataType::Int64, false),
        Field::new("id", DataType::Int64, false),
    ]));
    let span1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["a", "a", "a"])),
            Arc::new(Int64Array::from(vec![0, 4, 3])),
            Arc::new(Int64Array::from(vec![99, 40, 30])),
        ],
    )
    .expect("span1");
    let span2 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["a", "a", "b"])),
            Arc::new(Int64Array::from(vec![1, 2, 1])),
            Arc::new(Int64Array::from(vec![11, 20, 10])),
        ],
    )
    .expect("span2");

    let (ctx, fsc, vs, scan_schema) =
        setup_vortex_scan_fixture(&[span1, span2], Some("secondary > 0")).await;

    let sort_exprs = LexOrdering::new(vec![
        PhysicalSortExpr::new(
            Arc::new(Column::new("key", 0)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
        PhysicalSortExpr::new(
            Arc::new(Column::new("secondary", 1)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
    ])
    .expect("lex ordering");

    // 3 output cols `(key, secondary, id)` with 2 sort cols must be accepted!
    let exec = Arc::new(
        VortexTopKScanExec::try_new(sort_exprs, 1, 2, fsc, vs, scan_schema, None)
            .expect("3-col projection with 2 sort cols and OFFSET must be accepted"),
    );
    assert!(!exec.skips_phase2());

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
        .await
        .expect("collect top-k");
    let combined = concat_batches(&exec.schema(), &batches).expect("concat");
    assert_eq!(combined.num_rows(), 2);

    let ids = combined
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("id col");
    assert_eq!(ids.values().as_ref(), &[20, 30]);

    let gathered = metric_count(exec.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC)
        .expect("work diagnostics enabled must record topk_payload_rows_gathered");
    assert_eq!(
        gathered, 2,
        "Phase 2 must gather only the 2 admitted output locators, never all 6 rows"
    );
    let selected_at_boundary = metric_count(exec.as_ref(), TOPK_PHASE2_SELECTED_ROWS_METRIC)
        .expect("work diagnostics enabled must record topk_phase2_selected_rows");
    assert_eq!(
        selected_at_boundary, 2,
        "Selection::IncludeByIndex at the Vortex read boundary must select exactly the 2 post-OFFSET winning rows"
    );
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Verifies `LIMIT 0` gathers zero payload rows and emits an empty batch,
/// and `OFFSET` past available rows gathers zero payload rows.
#[tokio::test]
async fn top_k_scan_limit_zero_and_offset_past_end() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Utf8, false),
        Field::new("secondary", DataType::Int64, false),
        Field::new("id", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["a", "b"])),
            Arc::new(Int64Array::from(vec![1, 2])),
            Arc::new(Int64Array::from(vec![10, 20])),
        ],
    )
    .expect("batch");

    let (ctx, fsc, vs, scan_schema) = setup_vortex_scan_fixture(&[batch], None).await;
    let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("key", 0)),
        SortOptions::default(),
    )])
    .expect("lex ordering");

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;

    // LIMIT 0
    let exec_zero = Arc::new(
        VortexTopKScanExec::try_new(
            sort_exprs.clone(),
            0,
            0,
            fsc.clone(),
            vs.clone(),
            Arc::clone(&scan_schema),
            None,
        )
        .expect("LIMIT 0 must be accepted"),
    );
    let zero_batches = collect(
        Arc::clone(&exec_zero) as Arc<dyn ExecutionPlan>,
        ctx.task_ctx(),
    )
    .await
    .expect("collect limit 0");
    let zero_combined = concat_batches(&exec_zero.schema(), &zero_batches).expect("concat");
    assert_eq!(zero_combined.num_rows(), 0);
    assert_eq!(
        metric_count(exec_zero.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        Some(0)
    );

    // OFFSET 10 LIMIT 2 over 2 rows
    let exec_skip = Arc::new(
        VortexTopKScanExec::try_new(sort_exprs, 10, 2, fsc, vs, scan_schema, None)
            .expect("OFFSET past end must be accepted"),
    );
    let skip_batches = collect(
        Arc::clone(&exec_skip) as Arc<dyn ExecutionPlan>,
        ctx.task_ctx(),
    )
    .await
    .expect("collect offset past end");
    let skip_combined = concat_batches(&exec_skip.schema(), &skip_batches).expect("concat");
    assert_eq!(skip_combined.num_rows(), 0);
    assert_eq!(
        metric_count(exec_skip.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        Some(0)
    );
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Proves Option-A overlapping parts pruning legality:
/// - Cannot stop early / prune a second file or later granule whose best
///   leading key equals the heap worst (a better secondary key may exist!).
/// - Can prune strictly worse exact granules.
/// - Respects `NULLS FIRST` vs `NULLS LAST`, float `NaN` in `DESC`, and
///   declines whenever `exact == false` or sort metadata is missing/mismatched.
#[test]
fn option_a_overlapping_parts_pruning_null_order_and_inexact_decline() {
    let asc_nulls_last = SortOptions {
        descending: false,
        nulls_first: false,
    };
    let asc_nulls_first = SortOptions {
        descending: false,
        nulls_first: true,
    };
    let desc_nulls_last = SortOptions {
        descending: true,
        nulls_first: false,
    };

    // Part 0: sorted on col 1 ASC NULLS LAST, granule 0 = [a, a]
    let part0 = PartSortEvidence {
        sort_columns: vec![PartSortColumn {
            field_id: 1,
            descending: false,
            nulls_first: false,
        }],
        prepared_index: Some(SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
            row_count: 2,
            granule_rows: 8192,
            columns: vec![PreparedColumnStats {
                col_id: 1,
                file_stats: make_granule(
                    (0, 2),
                    Some(StatScalar::Bytes(b"a".to_vec())),
                    Some(StatScalar::Bytes(b"a".to_vec())),
                    Some(2),
                    Some(0),
                    true,
                ),
                granules: vec![make_granule(
                    (0, 2),
                    Some(StatScalar::Bytes(b"a".to_vec())),
                    Some(StatScalar::Bytes(b"a".to_vec())),
                    Some(2),
                    Some(0),
                    true,
                )],
            }],
        })),
    };

    // Part 1: overlapping leading key! Granule 0 = [a, b], Granule 1 = [c, d].
    let g1_overlap = make_granule(
        (0, 3),
        Some(StatScalar::Bytes(b"a".to_vec())),
        Some(StatScalar::Bytes(b"b".to_vec())),
        Some(3),
        Some(0),
        true,
    );
    let g1_strictly_worse = make_granule(
        (3, 5),
        Some(StatScalar::Bytes(b"c".to_vec())),
        Some(StatScalar::Bytes(b"d".to_vec())),
        Some(2),
        Some(0),
        true,
    );
    let part1 = PartSortEvidence {
        sort_columns: vec![PartSortColumn {
            field_id: 1,
            descending: false,
            nulls_first: false,
        }],
        prepared_index: Some(SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
            row_count: 5,
            granule_rows: 8192,
            columns: vec![PreparedColumnStats {
                col_id: 1,
                file_stats: make_granule(
                    (0, 5),
                    Some(StatScalar::Bytes(b"a".to_vec())),
                    Some(StatScalar::Bytes(b"d".to_vec())),
                    Some(5),
                    Some(0),
                    true,
                ),
                granules: vec![g1_overlap.clone(), g1_strictly_worse.clone()],
            }],
        })),
    };

    // Both overlapping parts are eligible and scheduled in best-bound order.
    let planned = plan_option_a_granule_order(&[part0, part1], 1, &DataType::Utf8, asc_nulls_last);
    assert_eq!(planned.len(), 3);
    assert_eq!(planned[0].part_idx, 0);
    assert_eq!(planned[1].part_idx, 1);
    assert_eq!(planned[1].granule_idx, 0);
    assert_eq!(planned[2].part_idx, 1);
    assert_eq!(planned[2].granule_idx, 1);

    // When heap worst leading key is "a":
    // - Overlapping granule [a, b] MUST NOT be pruned (secondary tie could win!).
    // - Strictly worse granule [c, d] CAN be pruned.
    let worst_a = SortVal::Bytes(b"a".to_vec());
    assert!(
        !can_prune_granule(&g1_overlap, &DataType::Utf8, &worst_a, asc_nulls_last),
        "overlapping granule with equal leading key must not be pruned"
    );
    assert!(
        can_prune_granule(
            &g1_strictly_worse,
            &DataType::Utf8,
            &worst_a,
            asc_nulls_last
        ),
        "strictly worse exact granule must be prunable"
    );

    // NULLS FIRST: granule with null_count > 0 or unknown null_count CANNOT be pruned when worst is non-null.
    let g_with_null = make_granule(
        (0, 2),
        Some(StatScalar::Bytes(b"z".to_vec())),
        Some(StatScalar::Bytes(b"z".to_vec())),
        Some(1),
        Some(1),
        true,
    );
    assert!(!can_prune_granule(
        &g_with_null,
        &DataType::Utf8,
        &worst_a,
        asc_nulls_first
    ));
    // Under NULLS LAST, the same granule's best non-null is "z" > "a", so it CAN be pruned.
    assert!(can_prune_granule(
        &g_with_null,
        &DataType::Utf8,
        &worst_a,
        asc_nulls_last
    ));

    // All-null granule under NULLS LAST is strictly worse than any non-null worst.
    let g_all_null = make_granule((0, 2), None, None, Some(0), Some(2), true);
    assert!(can_prune_granule(
        &g_all_null,
        &DataType::Utf8,
        &worst_a,
        asc_nulls_last
    ));
    assert!(!can_prune_granule(
        &g_all_null,
        &DataType::Utf8,
        &worst_a,
        asc_nulls_first
    ));

    // Inexact granule (`exact == false`) MUST NEVER be pruned and MUST decline ZoneWalk.
    let mut g_inexact = g1_strictly_worse;
    g_inexact.exact = false;
    assert!(!can_prune_granule(
        &g_inexact,
        &DataType::Utf8,
        &worst_a,
        asc_nulls_last
    ));
    let inexact_part = PartSortEvidence {
        sort_columns: vec![PartSortColumn {
            field_id: 1,
            descending: false,
            nulls_first: false,
        }],
        prepared_index: Some(SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
            row_count: 2,
            granule_rows: 8192,
            columns: vec![PreparedColumnStats {
                col_id: 1,
                file_stats: g_inexact.clone(),
                granules: vec![g_inexact],
            }],
        })),
    };
    assert_eq!(
        evaluate_part_zone_walk(&inexact_part, 1, &DataType::Utf8, asc_nulls_last),
        ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::InexactStatistics)
    );

    // Missing sort metadata declines cleanly.
    let unsorted_part = PartSortEvidence {
        sort_columns: Vec::new(),
        prepared_index: None,
    };
    assert_eq!(
        evaluate_part_zone_walk(&unsorted_part, 1, &DataType::Utf8, asc_nulls_last),
        ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingSortMetadata)
    );

    // Null order mismatch (ASC NULLS LAST part vs ASC NULLS FIRST query) declines cleanly.
    let mismatched_null_part = PartSortEvidence {
        sort_columns: vec![PartSortColumn {
            field_id: 1,
            descending: false,
            nulls_first: false,
        }],
        prepared_index: None,
    };
    assert_eq!(
        evaluate_part_zone_walk(&mismatched_null_part, 1, &DataType::Utf8, asc_nulls_first),
        ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch)
    );

    // Float DESC with unknown/nonzero NaN count must not prune against finite worst.
    let mut g_float_nan = make_granule(
        (0, 2),
        Some(StatScalar::F64(1.0)),
        Some(StatScalar::F64(2.0)),
        Some(2),
        Some(0),
        true,
    );
    g_float_nan.nan_count = Some(1);
    assert!(!can_prune_granule(
        &g_float_nan,
        &DataType::Float64,
        &SortVal::F64(10.0),
        desc_nulls_last
    ));
}

/// Proves dictionary-encoded Top-K counts row occurrences (NOT unique codes!).
#[tokio::test]
async fn top_k_scan_dictionary_counts_occurrences_not_unique_codes() {
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;

    // Build a Vortex DictArray where code 0 ("a") occurs 4 times and code 1 ("b") occurs 2 times.
    let dict_values = VarBinViewArray::from_iter_str(["a", "b"]).into_array();
    let codes = PrimitiveArray::from_iter([0u32, 0, 1, 0, 1, 0]).into_array();
    let dict_col = DictArray::try_new(codes, dict_values)
        .expect("dict array")
        .into_array();
    let ids = PrimitiveArray::from_iter([10i64, 20, 30, 40, 50, 60]).into_array();
    let struct_arr = StructArray::try_new(
        vortex::dtype::FieldNames::from(["key", "id"]),
        vec![dict_col, ids],
        6,
        Validity::NonNullable,
    )
    .expect("struct array")
    .into_array();

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let path = ObjPath::from("dict/part-0.vortex");
    let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
        .await
        .expect("open writer");
    session
        .write_options()
        .write(&mut writer, struct_arr.to_array_stream())
        .await
        .expect("write vortex");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("shutdown writer");

    let schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Utf8View, false),
        Field::new("id", DataType::Int64, false),
    ]));
    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://dict/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://dict/dict/").expect("url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

    let plan = ctx
        .sql("SELECT key, id FROM t")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let dse = plan
        .downcast_ref::<DataSourceExec>()
        .expect("DataSourceExec");
    let fsc = dse
        .data_source()
        .downcast_ref::<FileScanConfig>()
        .expect("FileScanConfig")
        .clone();
    let vs = fsc
        .file_source()
        .downcast_ref::<VortexSource>()
        .expect("VortexSource")
        .clone();

    let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("key", 0)),
        SortOptions::default(),
    )])
    .expect("sort");
    let exec = Arc::new(
        VortexTopKScanExec::try_new(sort_exprs, 0, 3, fsc, vs, plan.schema(), None)
            .expect("top-k scan"),
    );
    let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
        .await
        .expect("collect");
    let combined = concat_batches(&exec.schema(), &batches).expect("concat");
    assert_eq!(combined.num_rows(), 3);
    let key_col = combined
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::StringViewArray>()
        .expect("utf8view");
    for row in 0..3 {
        assert_eq!(
            key_col.value(row),
            "a",
            "all 3 Top-K rows must be repeated occurrences of 'a'"
        );
    }
}

/// Proves Option-A per-granule ZoneWalk pruning actually activates on a
/// real multi-granule persisted Vortex file while preserving a
/// secondary-key winner in a later overlapping granule.
#[tokio::test]
async fn top_k_scan_zone_walk_prunes_strictly_worse_granules_while_preserving_secondary_winner() {
    let mut key_meta = std::collections::HashMap::new();
    key_meta.insert("PARQUET:field_id".to_owned(), "1".to_owned());
    let schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Utf8, false).with_metadata(key_meta),
        Field::new("secondary", DataType::Int64, false),
        Field::new("id", DataType::Int64, false),
    ]));
    // 4 logical granules in one persisted file sorted on `key` ASC:
    //   G0 [0..2): ("a", 4, 40), ("a", 3, 30)
    //   G1 [2..5): ("a", 1, 11), ("a", 2, 20), ("b", 1, 10)  <- secondary winner in later granule!
    //   G2 [5..7): ("c", 1, 100), ("d", 1, 200)               <- strictly worse than "a" -> pruned!
    //   G3 [7..9): ("e", 1, 300), ("f", 1, 400)               <- strictly worse than "a" -> pruned!
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec![
                "a", "a", "a", "a", "b", "c", "d", "e", "f",
            ])),
            Arc::new(Int64Array::from(vec![4, 3, 1, 2, 1, 1, 1, 1, 1])),
            Arc::new(Int64Array::from(vec![
                40, 30, 11, 20, 10, 100, 200, 300, 400,
            ])),
        ],
    )
    .expect("multi-granule batch");

    let (ctx, mut fsc, vs, scan_schema) = setup_vortex_scan_fixture(&[batch], None).await;
    // Single worker ensures deterministic granule-by-granule ZoneWalk.
    let single_cfg = datafusion::prelude::SessionConfig::new().with_target_partitions(1);
    let single_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        single_cfg,
        Arc::clone(&ctx.runtime_env()),
    );

    let prepared_index = SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
        row_count: 9,
        granule_rows: 2,
        columns: vec![PreparedColumnStats {
            col_id: 1,
            file_stats: make_granule(
                (0, 9),
                Some(StatScalar::Bytes(b"a".to_vec())),
                Some(StatScalar::Bytes(b"f".to_vec())),
                Some(9),
                Some(0),
                true,
            ),
            granules: vec![
                make_granule(
                    (0, 2),
                    Some(StatScalar::Bytes(b"a".to_vec())),
                    Some(StatScalar::Bytes(b"a".to_vec())),
                    Some(2),
                    Some(0),
                    true,
                ),
                make_granule(
                    (2, 5),
                    Some(StatScalar::Bytes(b"a".to_vec())),
                    Some(StatScalar::Bytes(b"b".to_vec())),
                    Some(3),
                    Some(0),
                    true,
                ),
                make_granule(
                    (5, 7),
                    Some(StatScalar::Bytes(b"c".to_vec())),
                    Some(StatScalar::Bytes(b"d".to_vec())),
                    Some(2),
                    Some(0),
                    true,
                ),
                make_granule(
                    (7, 9),
                    Some(StatScalar::Bytes(b"e".to_vec())),
                    Some(StatScalar::Bytes(b"f".to_vec())),
                    Some(2),
                    Some(0),
                    true,
                ),
            ],
        }],
    });
    let evidence = PartSortEvidence {
        sort_columns: vec![PartSortColumn {
            field_id: 1,
            descending: false,
            nulls_first: false,
        }],
        prepared_index: Some(prepared_index),
    };
    for group in &mut fsc.file_groups {
        let files: Vec<PartitionedFile> = group
            .iter()
            .map(|file| {
                let mut cloned = file.clone();
                cloned.range = None;
                cloned.extensions.insert(evidence.clone());
                cloned
            })
            .collect();
        *group = datafusion::datasource::physical_plan::FileGroup::new(files);
    }

    let sort_exprs = LexOrdering::new(vec![
        PhysicalSortExpr::new(
            Arc::new(Column::new("key", 0)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
        PhysicalSortExpr::new(
            Arc::new(Column::new("secondary", 1)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
    ])
    .expect("lex ordering");

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let exec = Arc::new(
        VortexTopKScanExec::try_new(sort_exprs, 1, 2, fsc, vs, scan_schema, None)
            .expect("top-k scan"),
    );
    let batches = collect(
        Arc::clone(&exec) as Arc<dyn ExecutionPlan>,
        single_ctx.task_ctx(),
    )
    .await
    .expect("collect top-k");
    let combined = concat_batches(&exec.schema(), &batches).expect("concat");
    assert_eq!(combined.num_rows(), 2);
    let ids = combined
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("id col");
    assert_eq!(
        ids.values().as_ref(),
        &[20, 30],
        "secondary-key winner in later overlapping granule G1 must be preserved"
    );
    assert_eq!(
        metric_count(exec.as_ref(), TOPK_GRANULES_PRUNED_METRIC),
        Some(2),
        "strictly worse granules G2 and G3 must be pruned by Option-A ZoneWalk"
    );
    assert_eq!(single_ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Proves that `VortexTopKScanExec` retains its output `FusedReservation`
/// inside the returned stream until the stream is dropped (both Phase 2
/// gather and direct-emit paths).
#[tokio::test]
async fn top_k_scan_retains_output_reservation_until_stream_drop() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Utf8, false),
        Field::new("id", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec![
                "alpha_payload",
                "beta_payload",
                "gamma_payload",
            ])),
            Arc::new(Int64Array::from(vec![10, 20, 30])),
        ],
    )
    .expect("batch");

    let (ctx, fsc, vs, scan_schema) = setup_vortex_scan_fixture(&[batch], None).await;
    let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("key", 0)),
        SortOptions::default(),
    )])
    .expect("sort");

    // Case 1: Phase 2 gather (output includes non-sort payload column `id`).
    let exec_p2 = Arc::new(
        VortexTopKScanExec::try_new(
            sort_exprs.clone(),
            0,
            2,
            fsc.clone(),
            vs.clone(),
            Arc::clone(&scan_schema),
            None,
        )
        .expect("p2 exec"),
    );
    let mut stream_p2 = exec_p2.execute(0, ctx.task_ctx()).expect("execute p2");
    let out_p2 = stream_p2.next().await.expect("batch").expect("ok batch");
    assert!(out_p2.get_array_memory_size() > 0);
    assert!(
        ctx.runtime_env().memory_pool.reserved() >= out_p2.get_array_memory_size(),
        "Phase 2 output Arrow buffers must remain charged while stream is alive"
    );
    drop(stream_p2);
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);

    // Case 2: Direct-emit (output projected strictly to sort key `key`).
    let direct_schema = Arc::new(Schema::new(vec![Field::new("key", DataType::Utf8, false)]));
    let exec_direct = Arc::new(
        VortexTopKScanExec::try_new(
            sort_exprs,
            0,
            2,
            fsc,
            vs,
            scan_schema,
            Some((direct_schema, vec![0])),
        )
        .expect("direct exec"),
    );
    assert!(exec_direct.skips_phase2());
    let mut stream_direct = exec_direct
        .execute(0, ctx.task_ctx())
        .expect("execute direct");
    let out_direct = stream_direct
        .next()
        .await
        .expect("batch")
        .expect("ok batch");
    assert!(out_direct.get_array_memory_size() > 0);
    assert!(
        ctx.runtime_env().memory_pool.reserved() >= out_direct.get_array_memory_size(),
        "Direct-emit output Arrow buffers must remain charged while stream is alive"
    );
    drop(stream_direct);
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Proves `fuse_worker_vortex_plans` fuses `VortexTopKScanExec` on
/// distributed workers while preserving exact pre-order node count for
/// `datafusion-distributed` metric folding.
#[tokio::test]
async fn fuse_worker_vortex_plans_fuses_top_k_scan_preserving_metric_topology() {
    fn count_nodes(plan: &Arc<dyn ExecutionPlan>) -> usize {
        1 + plan.children().into_iter().map(count_nodes).sum::<usize>()
    }

    /// Returns `true` when `plan` or any descendant is a [`VortexTopKScanExec`].
    fn contains_top_k(plan: &Arc<dyn ExecutionPlan>) -> bool {
        if plan.downcast_ref::<VortexTopKScanExec>().is_some() {
            return true;
        }
        plan.children().into_iter().any(contains_top_k)
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Utf8, false),
        Field::new("secondary", DataType::Int64, false),
        Field::new("id", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["b", "a", "a", "c"])),
            Arc::new(Int64Array::from(vec![1, 2, 1, 5])),
            Arc::new(Int64Array::from(vec![10, 20, 11, 30])),
        ],
    )
    .expect("batch");

    let (ctx, _, _, _) = setup_vortex_scan_fixture(&[batch], None).await;
    let baseline = ctx
        .sql("SELECT key, secondary, id FROM t ORDER BY key ASC, secondary ASC LIMIT 2")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let baseline_nodes = count_nodes(&baseline);

    let worker_fused = super::super::planner::fuse_worker_vortex_plans(Arc::clone(&baseline));
    assert!(
        contains_top_k(&worker_fused),
        "fuse_worker_vortex_plans must fuse VortexTopKScanExec on distributed workers"
    );
    assert_eq!(
        count_nodes(&worker_fused),
        baseline_nodes,
        "worker metric_topology_child must preserve exact pre-order node count"
    );

    let batches = collect(worker_fused, ctx.task_ctx())
        .await
        .expect("execute worker fused top-k");
    let combined = concat_batches(&schema, &batches).expect("concat");
    let ids = combined
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("id col");
    assert_eq!(ids.values().as_ref(), &[11, 20]);
}

/// Proves the structural-advantage admission rule in
/// `try_fuse_ordered_top_k_scan`: narrow unbounded ClickBench Q24/Q25/Q26
/// shapes without deferred payload or exact pruning bounds decline
/// [`VortexTopKScanExec`] (retaining vectorized `SortExec(fetch=K)` with
/// exact ordered results), while wide Q23 (`SELECT *`) and genuinely
/// deferred-payload queries admit [`VortexTopKScanExec`].
#[tokio::test]
async fn capability_admission_admits_q24_q25_q26_q23_and_deferred_payload() {
    /// Returns `true` when `plan` or any descendant is a [`VortexTopKScanExec`].
    fn contains_top_k(plan: &Arc<dyn ExecutionPlan>) -> bool {
        if plan.downcast_ref::<VortexTopKScanExec>().is_some() {
            return true;
        }
        plan.children().into_iter().any(contains_top_k)
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
        Field::new("url", DataType::Utf8, false),
        Field::new("payload1", DataType::Int64, false),
        Field::new("payload2", DataType::Int64, false),
        Field::new("keep", DataType::Boolean, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![30, 10, 20, 40])),
            Arc::new(StringArray::from(vec!["beta", "", "alpha", "gamma"])),
            Arc::new(StringArray::from(vec![
                "https://google.com/1",
                "https://example.com/2",
                "https://google.com/3",
                "https://google.com/4",
            ])),
            Arc::new(Int64Array::from(vec![100, 200, 300, 400])),
            Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
            Arc::new(arrow::array::BooleanArray::from(vec![
                true, false, true, true,
            ])),
        ],
    )
    .expect("batch");

    let (ctx, _, _, _) = setup_vortex_scan_fixture(&[batch], None).await;

    // Narrow Q24/Q25/Q26 shapes without exact pruning bounds or deferred
    // payload must retain vectorized `SortExec(fetch=K)` AND execute with
    // exact ordered result parity.
    for (label, sql, expected_phrases) in [
        (
            "Q24",
            "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time LIMIT 2",
            vec!["alpha", "beta"],
        ),
        (
            "Q25",
            "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY search_phrase LIMIT 2",
            vec!["alpha", "beta"],
        ),
        (
            "Q26",
            "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time, search_phrase LIMIT 2",
            vec!["alpha", "beta"],
        ),
    ] {
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        assert!(
            !contains_top_k(&fused),
            "{label} unbounded narrow query without deferred payload must retain SortExec: {sql}"
        );
        let out_schema = fused.schema();
        let batches = collect(fused, ctx.task_ctx()).await.expect("collect");
        let combined = concat_batches(&out_schema, &batches).expect("concat");
        let phrases = combined
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("search_phrase");
        let got: Vec<&str> = (0..combined.num_rows()).map(|r| phrases.value(r)).collect();
        assert_eq!(
            got, expected_phrases,
            "{label} plan must preserve exact ordered result parity"
        );
    }

    // Wide Q23 (`SELECT *`) and genuinely deferred-payload query must admit VortexTopKScanExec.
    for (label, sql) in [
        (
            "Q23",
            "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time LIMIT 2",
        ),
        (
            "deferred_payload",
            "SELECT payload1 FROM t WHERE keep = true ORDER BY search_phrase ASC, event_time ASC LIMIT 2 OFFSET 1",
        ),
    ] {
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        assert!(
            contains_top_k(&fused),
            "{label} query with deferred payload must admit VortexTopKScanExec: {sql}"
        );
    }
}

/// Polls `exec` step-by-step via `RetainedBatchStream`, asserting exact
/// `expected_batch_lens`, step-by-step retained `MemoryPool` accounting, and
/// exact ascending `k` values starting at `expected_start` (plus optional
/// payload column `k * 10`).
async fn assert_top_k_batch_stream_drains(
    exec: Arc<VortexTopKScanExec>,
    ctx: &datafusion::prelude::SessionContext,
    expected_batch_lens: &[usize],
    expected_start: i64,
    check_payload: bool,
) {
    let pool = Arc::clone(&ctx.runtime_env().memory_pool);
    assert_eq!(pool.reserved(), 0);
    let mut stream = exec.execute(0, ctx.task_ctx()).expect("execute top-k");
    let mut batches = Vec::new();
    let mut reserved_after_poll = Vec::new();
    while let Some(item) = stream.next().await {
        let batch = item.expect("top-k batch");
        reserved_after_poll.push(pool.reserved());
        batches.push(batch);
    }
    assert_eq!(pool.reserved(), 0, "EOF must release retained output bytes");

    let lens: Vec<usize> = batches.iter().map(RecordBatch::num_rows).collect();
    assert_eq!(lens, expected_batch_lens);
    let b0_bytes = batches[0].get_array_memory_size();
    let b1_bytes = batches[1].get_array_memory_size();
    assert_eq!(reserved_after_poll[0], b0_bytes + b1_bytes);
    assert_eq!(reserved_after_poll[1], b1_bytes);

    let mut expected = expected_start;
    for batch in &batches {
        let ks = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("k col");
        let ps = check_payload.then(|| {
            batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("payload col")
        });
        for row in 0..batch.num_rows() {
            assert_eq!(ks.value(row), expected);
            if let Some(p_arr) = ps {
                assert_eq!(p_arr.value(row), expected * 10);
            }
            expected += 1;
        }
    }
}

/// Verifies production [`VortexTopKScanExec`] drains 10,000 winners through
/// [`TOP_K_DRAIN_BATCH_ROWS`] (`[8192, 1808]`) on both direct-emit and Phase-2
/// late-materialization paths while preserving ordering, `OFFSET`, `LIMIT`, and
/// retained-output `MemoryReservation` accounting.
#[tokio::test]
async fn top_k_scan_drains_10k_winners_in_8192_row_batches() {
    let total_rows = 10_020_i64;
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("payload", DataType::Int64, false),
    ]));
    let even_k: Vec<i64> = (0..total_rows).rev().filter(|k| k % 2 == 0).collect();
    let odd_k: Vec<i64> = (0..total_rows).rev().filter(|k| k % 2 != 0).collect();
    let make_batch = |ks: Vec<i64>| {
        let ps: Vec<i64> = ks.iter().map(|&k| k * 10).collect();
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(ks)),
                Arc::new(Int64Array::from(ps)),
            ],
        )
        .expect("batch")
    };
    let (ctx, fsc, vs, scan_schema) =
        setup_vortex_scan_fixture(&[make_batch(even_k), make_batch(odd_k)], None).await;
    let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("k", 0)),
        SortOptions {
            descending: false,
            nulls_first: false,
        },
    )])
    .expect("lex ordering");

    // 1. Direct-emit path (projected_cols == sort_cols), 10,000 winners -> [8192, 1808].
    let direct_schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
    let direct_exec = Arc::new(
        VortexTopKScanExec::try_new(
            sort_exprs.clone(),
            0,
            10_000,
            fsc.clone(),
            vs.clone(),
            Arc::clone(&scan_schema),
            Some((direct_schema, vec![0])),
        )
        .expect("direct-emit 10k top-k"),
    );
    assert!(direct_exec.skips_phase2());
    assert_top_k_batch_stream_drains(direct_exec, &ctx, &[8_192, 1_808], 0, false).await;

    // 2. Phase-2 gather path, 10,000 winners -> [8192, 1808].
    let gather_exec = Arc::new(
        VortexTopKScanExec::try_new(
            sort_exprs.clone(),
            0,
            10_000,
            fsc.clone(),
            vs.clone(),
            Arc::clone(&scan_schema),
            None,
        )
        .expect("phase-2 10k top-k"),
    );
    assert!(!gather_exec.skips_phase2());
    assert_top_k_batch_stream_drains(gather_exec, &ctx, &[8_192, 1_808], 0, true).await;

    // 3. Phase-2 gather path with OFFSET 5, LIMIT 9995 -> [8192, 1803] starting at k=5.
    let offset_exec = Arc::new(
        VortexTopKScanExec::try_new(sort_exprs, 5, 9_995, fsc, vs, scan_schema, None)
            .expect("phase-2 offset 10k top-k"),
    );
    assert!(!offset_exec.skips_phase2());
    assert_top_k_batch_stream_drains(offset_exec, &ctx, &[8_192, 1_803], 5, true).await;
}

include!("tests/dictionary.rs");

include!("tests/lifecycle.rs");

include!("tests/admission.rs");

include!("tests/zoned.rs");
