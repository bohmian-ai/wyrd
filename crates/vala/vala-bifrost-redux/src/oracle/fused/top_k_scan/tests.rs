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

/// Constructs an ASC NULLS LAST [`PartSortEvidence`] for column `1` from
/// explicit granule statistics.
fn make_asc_part_sort_evidence(
    row_count: u64,
    granule_rows: u32,
    file_stats: GranuleStats,
    granules: Vec<GranuleStats>,
) -> PartSortEvidence {
    PartSortEvidence {
        sort_columns: vec![PartSortColumn {
            field_id: 1,
            descending: false,
            nulls_first: false,
        }],
        prepared_index: Some(SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
            row_count,
            granule_rows,
            columns: vec![PreparedColumnStats {
                col_id: 1,
                file_stats,
                granules,
            }],
        })),
    }
}

/// Constructs an exact string-bounded [`GranuleStats`] with zero nulls.
fn make_exact_str_granule(range: (u64, u64), min: &str, max: &str) -> GranuleStats {
    let rows = u32::try_from(range.1 - range.0).expect("fits u32");
    make_granule(
        range,
        Some(StatScalar::Bytes(min.as_bytes().to_vec())),
        Some(StatScalar::Bytes(max.as_bytes().to_vec())),
        Some(rows),
        Some(0),
        true,
    )
}

/// Verifies Option-A decline reasons (inexact stats, missing sort metadata,
/// null-order mismatch) and float DESC NaN safety.
fn assert_option_a_decline_and_float_nan(
    g1_strictly_worse: GranuleStats,
    worst_a: &SortVal,
    asc_nulls_last: SortOptions,
    asc_nulls_first: SortOptions,
    desc_nulls_last: SortOptions,
) {
    let mut g_inexact = g1_strictly_worse;
    g_inexact.exact = false;
    assert!(!can_prune_granule(
        &g_inexact,
        &DataType::Utf8,
        worst_a,
        asc_nulls_last
    ));
    let inexact_part = make_asc_part_sort_evidence(2, 8192, g_inexact.clone(), vec![g_inexact]);
    assert_eq!(
        evaluate_part_zone_walk(&inexact_part, 1, &DataType::Utf8, asc_nulls_last),
        ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::InexactStatistics)
    );
    let unsorted_part = PartSortEvidence {
        sort_columns: Vec::new(),
        prepared_index: None,
    };
    assert_eq!(
        evaluate_part_zone_walk(&unsorted_part, 1, &DataType::Utf8, asc_nulls_last),
        ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingSortMetadata)
    );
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

    let part0 = make_asc_part_sort_evidence(
        2,
        8192,
        make_exact_str_granule((0, 2), "a", "a"),
        vec![make_exact_str_granule((0, 2), "a", "a")],
    );
    let g1_overlap = make_exact_str_granule((0, 3), "a", "b");
    let g1_strictly_worse = make_exact_str_granule((3, 5), "c", "d");
    let part1 = make_asc_part_sort_evidence(
        5,
        8192,
        make_exact_str_granule((0, 5), "a", "d"),
        vec![g1_overlap.clone(), g1_strictly_worse.clone()],
    );

    let planned = plan_option_a_granule_order(&[part0, part1], 1, &DataType::Utf8, asc_nulls_last);
    assert_eq!(planned.len(), 3);
    assert_eq!(
        (
            planned[0].part_idx,
            planned[1].part_idx,
            planned[1].granule_idx
        ),
        (0, 1, 0)
    );
    assert_eq!((planned[2].part_idx, planned[2].granule_idx), (1, 1));

    let worst_a = SortVal::Bytes(b"a".to_vec());
    assert!(!can_prune_granule(
        &g1_overlap,
        &DataType::Utf8,
        &worst_a,
        asc_nulls_last
    ));
    assert!(can_prune_granule(
        &g1_strictly_worse,
        &DataType::Utf8,
        &worst_a,
        asc_nulls_last
    ));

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
    assert!(can_prune_granule(
        &g_with_null,
        &DataType::Utf8,
        &worst_a,
        asc_nulls_last
    ));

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

    assert_option_a_decline_and_float_nan(
        g1_strictly_worse,
        &worst_a,
        asc_nulls_last,
        asc_nulls_first,
        desc_nulls_last,
    );
}

/// Writes a 6-row dictionary-encoded Vortex file where `"a"` occurs 4 times
/// and `"b"` occurs 2 times, returning `(SessionContext, FileScanConfig, VortexSource, SchemaRef)`.
async fn build_dict_occurrence_vortex_fixture() -> (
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
    (ctx, fsc, vs, plan.schema())
}

/// Proves dictionary-encoded Top-K counts row occurrences (NOT unique codes!).
#[tokio::test]
async fn top_k_scan_dictionary_counts_occurrences_not_unique_codes() {
    let (ctx, fsc, vs, plan_schema) = build_dict_occurrence_vortex_fixture().await;
    let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("key", 0)),
        SortOptions::default(),
    )])
    .expect("sort");
    let exec = Arc::new(
        VortexTopKScanExec::try_new(sort_exprs, 0, 3, fsc, vs, plan_schema, None)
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
    let single_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        Arc::clone(&ctx.runtime_env()),
    );
    let evidence = make_asc_part_sort_evidence(
        9,
        2,
        make_exact_str_granule((0, 9), "a", "f"),
        vec![
            make_exact_str_granule((0, 2), "a", "a"),
            make_exact_str_granule((2, 5), "a", "b"),
            make_exact_str_granule((5, 7), "c", "d"),
            make_exact_str_granule((7, 9), "e", "f"),
        ],
    );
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

    let asc = SortOptions {
        descending: false,
        nulls_first: false,
    };
    let sort_exprs = LexOrdering::new(vec![
        PhysicalSortExpr::new(Arc::new(Column::new("key", 0)), asc),
        PhysicalSortExpr::new(Arc::new(Column::new("secondary", 1)), asc),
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
/// Returns `true` when `plan` or any descendant is a [`VortexTopKScanExec`].
fn plan_contains_top_k(plan: &Arc<dyn ExecutionPlan>) -> bool {
    if plan.downcast_ref::<VortexTopKScanExec>().is_some() {
        return true;
    }
    plan.children().into_iter().any(plan_contains_top_k)
}

/// Builds the 4-row test batch used by [`capability_admission_admits_q24_q25_q26_q23_and_deferred_payload`].
fn build_capability_admission_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
        Field::new("url", DataType::Utf8, false),
        Field::new("payload1", DataType::Int64, false),
        Field::new("payload2", DataType::Int64, false),
        Field::new("keep", DataType::Boolean, false),
    ]));
    RecordBatch::try_new(
        schema,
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
    .expect("batch")
}

/// Narrow Q24/Q26 orders without deferred payload or pruning proofs keep
/// `SortExec`; the key-only string order (Q25, with and without `OFFSET`),
/// Q23, and deferred-payload orders admit [`VortexTopKScanExec`]. Every plan
/// must return DataFusion's exact rows.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn capability_admission_admits_q24_q25_q26_q23_and_deferred_payload() {
    let batch = build_capability_admission_batch();
    let (ctx, _, _, _) = setup_vortex_scan_fixture(&[batch], None).await;
    let narrow = "SELECT search_phrase FROM t WHERE search_phrase <> ''";
    for (label, sql, admit) in [
        ("Q24", format!("{narrow} ORDER BY event_time LIMIT 2"), false),
        ("Q25", format!("{narrow} ORDER BY search_phrase LIMIT 2"), true),
        ("Q25o", format!("{narrow} ORDER BY search_phrase DESC LIMIT 2 OFFSET 1"), true),
        ("Q26", format!("{narrow} ORDER BY event_time, search_phrase LIMIT 2"), false),
        ("Q23", "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time LIMIT 2".to_owned(), true),
        (
            "deferred_payload",
            "SELECT payload1 FROM t WHERE keep = true ORDER BY search_phrase ASC, event_time ASC LIMIT 2 OFFSET 1".to_owned(),
            true,
        ),
    ] {
        let plan = || async {
            let df = ctx.sql(&sql).await.expect("sql");
            df.create_physical_plan().await.expect("plan")
        };
        let fused = super::super::planner::fuse_vortex_plans(plan().await);
        assert_eq!(plan_contains_top_k(&fused), admit, "{label}: {sql}");
        let schema = fused.schema();
        let got = collect(fused, ctx.task_ctx()).await.expect("collect");
        let want = collect(plan().await, ctx.task_ctx()).await.expect("reference");
        assert_eq!(
            concat_batches(&schema, &got).expect("concat"),
            concat_batches(&schema, &want).expect("concat"),
            "{label} must match DataFusion's ordered rows"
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

/// Builds a one-column dictionary segment over `values` with `codes`, where a
/// `None` code is a NULL row.
fn make_code_segment(values: &VortexArrayRef, codes: &[Option<u32>]) -> DecodedSegment {
    let len = codes.len();
    DecodedSegment {
        len,
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(PrimitiveArray::from_iter(
                codes.iter().map(|c| c.unwrap_or(0)),
            )),
            codes_validity: Mask::from_iter(codes.iter().map(Option::is_some)),
            values: values.clone(),
            compacted: None,
            offset: 0,
            len,
        }],
    }
}

/// A lifted Q23 `LIKE` / `NOT LIKE` row filter must judge each dictionary once
/// and reuse that verdict lane across segments sharing the dictionary, reject
/// NULL rows under both polarities, match plain-column evaluation, and settle
/// the pool once dropped.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn phase1_row_filter_reuses_dictionary_verdicts_and_rejects_nulls() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::physical_expr::expressions::{LikeExpr, lit};

    /// Resolves `seg`'s verdict lane and returns its per-row selection.
    ///
    /// # Panics
    ///
    /// Panics if lane resolution or row selection fails, or if the returned
    /// count disagrees with the selection.
    async fn select(filter: &Phase1RowFilter, seg: &DecodedSegment) -> Vec<bool> {
        let mut ctx = crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx();
        let lane = filter
            .resolve_lane(seg, &mut ctx, &CancellationToken::new())
            .await
            .expect("verdict lane");
        let mut selected = Vec::new();
        let count = filter
            .select_rows(seg, lane.as_ref(), &mut selected, &mut ctx)
            .expect("select rows");
        assert_eq!(count, selected.iter().filter(|&&s| s).count());
        selected
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let schema: SchemaRef = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let filter = |negated: bool| Phase1RowFilter {
        expr: Arc::new(LikeExpr::new(
            negated,
            false,
            Arc::new(Column::new("url", 0)),
            lit("%google%"),
        )),
        schema: Arc::clone(&schema),
        seg_col: 0,
        verdicts: crate::oracle::vortex_engine::dict_eval::SharedDictEvalRegistry::new(&pool),
    };
    let urls = [
        "https://google.com/a",
        "https://example.com/b",
        "maps.google.com",
    ];
    let values = VarBinViewArray::from_iter_str(urls).into_array();
    let seg_a = make_code_segment(&values, &[Some(0), Some(1), Some(2), None, Some(0)]);
    let seg_b = make_code_segment(&values, &[Some(1), Some(1), Some(2)]);
    let plain = DecodedSegment {
        len: 3,
        columns: vec![VortexColumn::ArrowFallback {
            array: Arc::new(StringArray::from(vec![Some(urls[0]), None, Some(urls[1])])),
            offset: 0,
            len: 3,
        }],
    };
    let like = filter(false);
    assert_eq!(
        select(&like, &seg_a).await,
        [true, false, true, false, true]
    );
    assert_eq!(like.verdicts.entry_count(), 1);
    assert_eq!(select(&like, &seg_b).await, [false, false, true]);
    assert_eq!(like.verdicts.entry_count(), 1, "verdict lane is reused");
    assert_eq!(select(&like, &plain).await, [true, false, false]);
    let not_like = filter(true);
    let negated = select(&not_like, &seg_a).await;
    assert_eq!(negated, [false, true, false, false, false]);
    assert_eq!(select(&not_like, &plain).await, [false, false, true]);
    drop((like, not_like));
    assert_eq!(pool.reserved(), 0);
}

/// Q23 `LIKE` over mixed dictionary and plain segments admits the plain
/// column's whole conversion peak before allocating it: 512 `OnPair`
/// strings of about 1 KiB decode into views plus payload and are then cast
/// to `Utf8`. A pool that admits the view slots but not the decoded payload,
/// and one that admits the decoded column but not the overlapping cast,
/// both refuse without leaking a charge; an ample pool evaluates exactly and
/// releases the scratch once the verdict is read.
///
/// # Panics
///
/// Panics if compression, lane resolution, or an admitted evaluation fails,
/// or if a verdict, refusal, or pool balance differs from the expectation.
#[tokio::test]
async fn phase1_row_filter_admits_plain_column_conversion_peak() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::physical_expr::expressions::{LikeExpr, lit};

    let schema: SchemaRef = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let values = VarBinViewArray::from_iter_str(["https://google.com/a", "b"]).into_array();
    let dict_seg = make_code_segment(&values, &[Some(0), Some(1), None]);
    let pad = "p".repeat(1_000);
    let rows: Vec<Option<String>> = (0..512)
        .map(|i| (i % 7 != 6).then(|| format!("https://{i}.{}/{pad}", ["google", "bing"][i % 2])))
        .collect();
    let want: Vec<bool> = rows
        .iter()
        .map(|r| r.as_ref().is_some_and(|u| u.contains("google")))
        .collect();
    let mut ctx = crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let raw =
        VarBinViewArray::from_iter_nullable_str(rows.iter().map(Option::as_deref)).into_array();
    let array = vortex_onpair::onpair_compress(&raw, vortex_onpair::Config::default(), &mut ctx)
        .expect("compress");
    assert!(array.as_opt::<vortex_onpair::OnPair>().is_some());
    let plain = DecodedSegment {
        len: rows.len(),
        columns: vec![VortexColumn::OnPair {
            array,
            offset: 0,
            len: rows.len(),
        }],
    };
    for (limit, admits_plain) in [(64 << 10, false), (768 << 10, false), (4 << 20, true)] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let filter = Phase1RowFilter {
            expr: Arc::new(LikeExpr::new(
                false,
                false,
                Arc::new(Column::new("url", 0)),
                lit("%google%"),
            )),
            schema: Arc::clone(&schema),
            seg_col: 0,
            verdicts: crate::oracle::vortex_engine::dict_eval::SharedDictEvalRegistry::new(&pool),
        };
        let lane = filter
            .resolve_lane(&dict_seg, &mut ctx, &CancellationToken::new())
            .await
            .expect("lane");
        let mut selected = Vec::new();
        let count = filter.select_rows(&dict_seg, lane.as_ref(), &mut selected, &mut ctx);
        assert_eq!(
            (count.expect("dict rows"), selected.as_slice()),
            (1, [true, false, false].as_slice())
        );
        let resident = pool.reserved();
        let got = filter.select_rows(&plain, None, &mut selected, &mut ctx);
        assert_eq!(
            pool.reserved(),
            resident,
            "limit={limit}: plain scratch released"
        );
        if admits_plain {
            assert_eq!(
                got.expect("plain rows"),
                want.iter().filter(|&&w| w).count()
            );
            assert_eq!(selected, want);
        } else {
            assert!(
                matches!(got, Err(DataFusionError::ResourcesExhausted(_))),
                "limit={limit}: {got:?}"
            );
        }
        drop((lane, filter));
        assert_eq!(pool.reserved(), 0, "limit={limit}");
    }
}

/// Q23 `LIKE` over an `OnPair`-compressed dictionary admits one view slot
/// plus validity per entry, then the staged `uncompressed_lengths`, before
/// either is materialized: a pool that fits the slots but not the lengths
/// refuses with exactly the slots charged and leaks nothing, and an ample
/// pool judges every entry exactly and settles to zero once dropped.
///
/// # Panics
///
/// Panics if compression or an admitted evaluation fails, or if a verdict,
/// refusal, or pool balance differs from the expectation.
#[tokio::test]
async fn phase1_row_filter_admits_onpair_dictionary_lengths_before_execution() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::physical_expr::expressions::{LikeExpr, lit};
    use vortex_onpair::OnPairArraySlotsExt as _;

    let entries: Vec<String> = (0..1024)
        .map(|i| format!("https://{i}.{}/x", ["google", "bing"][i % 2]))
        .collect();
    let mut ctx = crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let raw = VarBinViewArray::from_iter_str(entries.iter().map(String::as_str)).into_array();
    let values = vortex_onpair::onpair_compress(&raw, vortex_onpair::Config::default(), &mut ctx)
        .expect("compress");
    let op = values.as_opt::<vortex_onpair::OnPair>().expect("onpair");
    let width = op.uncompressed_lengths().dtype().as_ptype().byte_width();
    let staged = entries.len() * width + entries.len().div_ceil(8);
    let seg = make_code_segment(&values, &[Some(0), Some(1), None, Some(2)]);
    let slots = entries.len() * 16 + entries.len().div_ceil(8);
    let schema: SchemaRef = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    for (limit, admits) in [(slots + 1024, false), (4 << 20, true)] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let filter = Phase1RowFilter {
            expr: Arc::new(LikeExpr::new(
                false,
                false,
                Arc::new(Column::new("url", 0)),
                lit("%google%"),
            )),
            schema: Arc::clone(&schema),
            seg_col: 0,
            verdicts: crate::oracle::vortex_engine::dict_eval::SharedDictEvalRegistry::new(&pool),
        };
        let lane = filter
            .resolve_lane(&seg, &mut ctx, &CancellationToken::new())
            .await;
        if admits {
            let mut selected = Vec::new();
            let lane = lane.expect("lane");
            let count = filter.select_rows(&seg, lane.as_ref(), &mut selected, &mut ctx);
            assert_eq!(count.expect("rows"), 2);
            assert_eq!(selected, [true, false, false, true]);
        } else {
            let size = datafusion::common::human_readable_size;
            let asked = format!("additional {} for", size(staged));
            let held = format!("with {} already allocated", size(slots));
            assert!(
                matches!(&lane, Err(DataFusionError::ResourcesExhausted(m))
                    if m.contains(&asked) && m.contains(&held)),
                "{:?}",
                lane.err()
            );
        }
        drop(filter);
        assert_eq!(pool.reserved(), 0, "limit={limit}");
    }
}

/// `OnPair`-compresses `entries` and re-encodes its `uncompressed_lengths`
/// child with `Pco`, so reading or decoding the array materializes fresh
/// primitive lengths.
///
/// # Panics
///
/// Panics if compression, primitive execution, or rebuilding the array fails.
fn onpair_with_pco_lengths(entries: &[String], ctx: &mut ExecutionCtx) -> VortexArrayRef {
    use vortex::encodings::pco::Pco;
    use vortex_onpair::{OnPair, OnPairArrayExt as _, OnPairArraySlotsExt as _};

    let raw = VarBinViewArray::from_iter_str(entries.iter().map(String::as_str)).into_array();
    let array = vortex_onpair::onpair_compress(&raw, vortex_onpair::Config::default(), ctx)
        .expect("compress");
    let op = array.as_opt::<OnPair>().expect("onpair");
    let lengths = op
        .uncompressed_lengths()
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .expect("lengths");
    let lengths = Pco::from_primitive(lengths.as_view(), 3, 256, ctx).expect("pco lengths");
    OnPair::try_new(
        op.dtype().clone(),
        op.dict_bytes_handle().clone(),
        op.dict_offsets().clone(),
        op.codes().clone(),
        op.codes_offsets().clone(),
        lengths.into_array(),
        op.array_validity().clone(),
    )
    .expect("rebuild onpair")
    .into_array()
}

/// Q23 `LIKE` over an `OnPair` column whose lengths are `Pco`-encoded keeps
/// the staged lengths charged while the payload decodes, for both the
/// dictionary judge and the plain-column filter: a pool that fits the views,
/// validity, and payload but not the lengths as well refuses the payload
/// with views and lengths held and leaks nothing, and an ample pool selects
/// exactly and settles to zero.
///
/// # Panics
///
/// Panics if fixture setup or an admitted evaluation fails, or if a verdict,
/// refusal, or pool balance differs from the expectation.
#[tokio::test]
async fn phase1_row_filter_holds_encoded_onpair_lengths_through_decode() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::physical_expr::expressions::{LikeExpr, lit};

    let entries: Vec<String> = (0..1024)
        .map(|i| format!("https://{i}.{}/x", ["google", "bing"][i % 2]))
        .collect();
    let mut ctx = crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let values = onpair_with_pco_lengths(&entries, &mut ctx);
    let n = entries.len();
    let (slots, staged) = (n * 16 + n.div_ceil(8), n * 4 + n.div_ceil(8));
    let payload = entries.iter().map(String::len).sum::<usize>() + vortex_onpair::MAX_TOKEN_SIZE;
    let dict = make_code_segment(&values, &[Some(0), Some(1), None, Some(2)]);
    let column = VortexColumn::OnPair {
        array: values,
        offset: 0,
        len: n,
    };
    let plain = DecodedSegment {
        len: n,
        columns: vec![column],
    };
    let want: Vec<bool> = (0..n).map(|i| i % 2 == 0).collect();
    let schema: SchemaRef = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let size = datafusion::common::human_readable_size;
    let refusal = (
        format!("additional {} for", size(payload)),
        format!("with {} already allocated", size(slots + staged)),
    );
    for (limit, admits) in [(slots + payload + staged - 1, false), (4 << 20, true)] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let filter = Phase1RowFilter {
            expr: Arc::new(LikeExpr::new(
                false,
                false,
                Arc::new(Column::new("url", 0)),
                lit("%google%"),
            )),
            schema: Arc::clone(&schema),
            seg_col: 0,
            verdicts: crate::oracle::vortex_engine::dict_eval::SharedDictEvalRegistry::new(&pool),
        };
        let mut selected = Vec::new();
        let rows = filter.select_rows(&plain, None, &mut selected, &mut ctx);
        assert_eq!(pool.reserved(), 0, "limit={limit}: plain scratch released");
        let lane = filter
            .resolve_lane(&dict, &mut ctx, &CancellationToken::new())
            .await;
        if admits {
            assert_eq!((rows.expect("plain rows"), &selected), (n / 2, &want));
            let lane = lane.expect("lane");
            let count = filter.select_rows(&dict, lane.as_ref(), &mut selected, &mut ctx);
            assert_eq!(
                (count.expect("dict rows"), selected),
                (2, vec![true, false, false, true])
            );
        } else {
            for got in [rows.map(|_| ()), lane.map(|_| ())] {
                assert!(
                    matches!(&got, Err(DataFusionError::ResourcesExhausted(m))
                        if m.contains(&refusal.0) && m.contains(&refusal.1)),
                    "{got:?}"
                );
            }
        }
        drop(filter);
        assert_eq!(pool.reserved(), 0, "limit={limit}");
    }
}

/// Q25 dictionary-head ingestion over an unordered dictionary must keep the
/// exact row multiplicity of repeated head strings, place NULLs last, reject
/// losing codes through the cached verdict table, and settle the pool.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn dict_string_heads_keep_exact_multiplicity_on_unordered_dictionary() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, true),
    ]));
    let seed = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2])),
            Arc::new(StringArray::from(vec![Some("a"), None])),
        ],
    )
    .expect("seed batch");
    let (_ctx, fsc, vs, _) = setup_vortex_scan_fixture(&[seed], None).await;
    let sort = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("search_phrase", 1)),
        SortOptions {
            descending: false,
            nulls_first: false,
        },
    )])
    .expect("lex");
    let exec = VortexTopKScanExec::try_new(sort, 1, 4, fsc, vs, schema, None).expect("try_new");
    let values =
        VarBinViewArray::from_iter_str(["delta", "bravo", "alpha", "charlie"]).into_array();
    let codes: Vec<_> = (0..1024_u32)
        .map(|r| match r {
            100 | 500 | 900 => Some(2),
            _ if r % 41 == 0 => None,
            _ if r % 97 == 0 => Some(1),
            _ => Some([0, 3][r as usize % 2]),
        })
        .collect();
    let seg = make_code_segment(&values, &codes);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    {
        let mut tracked = FusedReservation::new("dict_heads", &pool);
        let (mut heap, mut heap_bytes) = (BinaryHeap::with_capacity(6), 0_usize);
        let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "dict_heads");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
        let mut vctx = exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();
        let row_ids: Vec<u64> = (0..1024).collect();
        Phase1SegmentIngestor {
            spec: &exec.spec,
            heap: &mut heap,
            heap_bytes: &mut heap_bytes,
            tracked: &mut tracked,
            resolver: &mut resolver,
            deferred: &mut DeferredDictHeads::default(),
            ctx: &mut vctx,
            cancel: None,
        }
        .ingest_segment(&seg, Some(&row_ids), 0, 0, &mut scratch, None)
        .expect("dict head ingest");
        resolver.retire_span();
        assert_eq!(
            resolver.verdict_entries(),
            1,
            "unordered dictionary uses verdicts"
        );
        assert!(resolver.verdict_cache_rejections() > 500);
        let expected = ["alpha", "alpha", "bravo", "bravo"].map(|s| Some(s.to_owned()));
        assert_eq!(extract_q25_string_window(heap, 1, 4), expected);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Builds file `f` of the dictionary-heads fixture: the minimum phrase `aa`
/// repeats inside every file, a few NULL and many empty phrases, a per-file
/// first-appearance word order, and `google` URLs on every third row.
///
/// # Panics
///
/// Panics if the fixture batch cannot be built.
fn build_heads_file(f: usize) -> RecordBatch {
    let words = ["kilo", "bravo", "zulu", "delta", "mike", "echo"];
    let phrase = |i: usize| match i {
        _ if i % 997 == 3 * f => Some("aa".to_owned()),
        _ if i % 409 == 1 => None,
        _ if i.is_multiple_of(11) => Some(String::new()),
        _ => Some(words[(i / 7 + f * 5) % words.len()].to_owned()),
    };
    let url = |i: usize| format!("https://{}.com/{i}", ["google", "a", "b"][i % 3]);
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("url", DataType::Utf8, false),
    ]));
    let rows = 0..4096_usize;
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from_iter_values(
                rows.clone()
                    .map(|i| i64::try_from(i + f * 4096).expect("event time")),
            )),
            Arc::new(StringArray::from_iter(rows.clone().map(phrase))),
            Arc::new(StringArray::from_iter_values(rows.map(url))),
        ],
    )
    .expect("heads batch")
}

/// Returns DataFusion's unfused plan for `sql` and its fused counterpart.
///
/// # Panics
///
/// Panics if `sql` fails to plan.
async fn reference_and_fused_plans(
    ctx: &datafusion::prelude::SessionContext,
    sql: &str,
) -> (Arc<dyn ExecutionPlan>, Arc<dyn ExecutionPlan>) {
    let plan = || async {
        let df = ctx.sql(sql).await.expect("sql");
        df.create_physical_plan().await.expect("plan")
    };
    let fused = super::super::planner::fuse_vortex_plans(plan().await);
    (plan().await, fused)
}

/// Key-only Q25 orders over overlapping files rank dictionary entries, not
/// rows: repeated minima keep their exact multiplicity across files, NULLs
/// rank first or last as ordered, `OFFSET` skips exact copies, and a lifted
/// row filter counts only selected rows. A second sort key keeps the
/// row-level fallback. Every result must equal DataFusion's.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn q25_entry_heads_match_datafusion_across_files_nulls_offset_and_filters() {
    let files: Vec<_> = (0..3).map(build_heads_file).collect();
    let (ctx, _, _, _) = setup_vortex_scan_fixture(&files, None).await;
    let key_only = "SELECT search_phrase FROM t";
    for (sql, entry_level) in [
        (
            format!("{key_only} WHERE search_phrase <> '' ORDER BY search_phrase LIMIT 20"),
            true,
        ),
        (
            format!("{key_only} ORDER BY search_phrase DESC LIMIT 8 OFFSET 5"),
            true,
        ),
        (
            format!("{key_only} ORDER BY search_phrase NULLS FIRST LIMIT 40 OFFSET 25"),
            true,
        ),
        (
            format!("{key_only} ORDER BY search_phrase DESC NULLS LAST LIMIT 3"),
            true,
        ),
        (
            format!("{key_only} WHERE url LIKE '%google%' ORDER BY search_phrase LIMIT 12"),
            true,
        ),
        (
            "SELECT search_phrase, event_time FROM t ORDER BY search_phrase, event_time LIMIT 6"
                .to_owned(),
            false,
        ),
    ] {
        let (reference, fused) = reference_and_fused_plans(&ctx, &sql).await;
        assert!(
            !entry_level || plan_contains_top_k(&fused),
            "{sql}: admitted"
        );
        let work = find_top_k(&fused).map(|exec| Arc::clone(&exec.spec.head_work));
        let schema = fused.schema();
        let got = collect(fused, ctx.task_ctx()).await.expect("collect");
        let ranked = work.map_or(0, |work| work.snapshot()[0]);
        assert_eq!(ranked > 0, entry_level, "{sql}: entry-level heads");
        let want = collect(reference, ctx.task_ctx()).await.expect("reference");
        assert_eq!(
            concat_batches(&schema, &got).expect("concat"),
            concat_batches(&schema, &want).expect("concat"),
            "{sql}"
        );
    }
}

/// Builds file `f` of a wide-dictionary Q25 fixture: 4,096 rows over 400
/// distinct phrases (each repeating about ten times), the minimum `aa`
/// repeating inside every file, and a few NULL and empty phrases.
///
/// # Panics
///
/// Panics if the fixture batch cannot be built.
fn build_wide_heads_file(f: usize) -> RecordBatch {
    let phrase = |i: usize| match i {
        _ if i % 997 == 3 * f => Some("aa".to_owned()),
        _ if i % 409 == 1 => None,
        _ if i.is_multiple_of(13) => Some(String::new()),
        _ => Some(format!("w{:04}", (i * 37 + f * 101) % 400)),
    };
    let schema = Arc::new(Schema::new(vec![Field::new(
        "search_phrase",
        DataType::Utf8,
        true,
    )]));
    let phrases = StringArray::from_iter((0..4096).map(phrase));
    RecordBatch::try_new(schema, vec![Arc::new(phrases)]).expect("wide heads batch")
}

/// Q25 over wide dictionaries ranks entries before counting rows: each
/// ranking pass of the execution counts at most `heap_limit` head entries
/// (never the full dictionary domain), and losing entries are neither counted
/// nor expanded.
/// Only a predicate that empties the head window falls back to rows for what
/// the window cannot cover. Results equal DataFusion's across repeated
/// minima, NULLs, DESC, and OFFSET, and the query pool settles to zero.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn q25_heads_rank_entries_before_counting_and_bound_work() {
    let files: Vec<_> = (0..3).map(build_wide_heads_file).collect();
    let (ctx, _, _, _) = setup_vortex_scan_fixture(&files, None).await;
    let q = "SELECT search_phrase FROM t";
    for (sql, heap_limit, falls_back) in [
        (
            format!("{q} WHERE search_phrase <> '' ORDER BY search_phrase LIMIT 10"),
            10,
            false,
        ),
        (
            format!("{q} ORDER BY search_phrase NULLS FIRST LIMIT 5 OFFSET 3"),
            8,
            false,
        ),
        (
            format!("{q} WHERE search_phrase > 'w0300' ORDER BY search_phrase LIMIT 7"),
            7,
            true,
        ),
        (
            format!("{q} ORDER BY search_phrase DESC LIMIT 6 OFFSET 4"),
            10,
            false,
        ),
    ] {
        let (reference, fused) = reference_and_fused_plans(&ctx, &sql).await;
        let schema = fused.schema();
        let work = Arc::clone(&find_top_k(&fused).expect("fused top-k").spec.head_work);
        let got = collect(fused, ctx.task_ctx()).await.expect("collect");
        let [segments, domain, counted, _, fallbacks, _] = work.snapshot();
        assert!(segments > 0, "{sql}: entry-level heads");
        assert!(
            counted <= heap_limit * segments,
            "{sql}: {counted} counted over {segments} passes"
        );
        assert!(
            counted * 10 < domain,
            "{sql}: {counted} of {domain} counted"
        );
        assert_eq!(fallbacks > 0, falls_back, "{sql}: row fallback");
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0, "{sql}: leak");
        let want = collect(reference, ctx.task_ctx()).await.expect("reference");
        assert_eq!(
            concat_batches(&schema, &got).expect("concat"),
            concat_batches(&schema, &want).expect("concat"),
            "{sql}"
        );
    }
}

/// Builds a key-only `ORDER BY search_phrase LIMIT fetch` exec over one
/// nullable string column, so dictionary segments rank entry-level heads.
///
/// # Panics
///
/// Panics if fixture setup fails.
async fn key_only_heads_exec(fetch: usize, nulls_first: bool) -> VortexTopKScanExec {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "search_phrase",
        DataType::Utf8,
        true,
    )]));
    let seed = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(StringArray::from(vec![Some("a")]))],
    )
    .expect("seed batch");
    let (_ctx, fsc, vs, _) = setup_vortex_scan_fixture(&[seed], None).await;
    let opts = SortOptions {
        descending: false,
        nulls_first,
    };
    let sort = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("search_phrase", 0)),
        opts,
    )])
    .expect("lex");
    VortexTopKScanExec::try_new(sort, 0, fetch, fsc, vs, schema, None).expect("try_new")
}

/// Ingests `segs` in order through one worker charged against `pool`
/// (consumer `dict_heads_worker`), each filtered by `selected` when given,
/// drains its suspended dictionary-head segments under `drain_cancel`, and
/// returns the heap's keys best first. After every segment the worker's
/// reservation must cover each byte it retains: heap, backing, both
/// dictionary scratch buffers, and the suspended segments.
///
/// # Errors
///
/// Returns the first segment ingestion or drain error.
///
/// # Panics
///
/// Panics if the reservation falls below the retained bytes.
fn ingest_heads_segments(
    exec: &VortexTopKScanExec,
    segs: &[DecodedSegment],
    pool: &Arc<dyn MemoryPool>,
    (selected, drain_cancel): (Option<&[bool]>, Option<&CancellationToken>),
) -> DataFusionResult<Vec<Option<String>>> {
    let heap_limit = exec.spec.heap_limit();
    let mut tracked = FusedReservation::new("dict_heads_worker", pool);
    let (mut heap, mut heap_bytes) = (BinaryHeap::with_capacity(heap_limit + 1), 0_usize);
    let shared_dicts = Arc::new(SharedProbeDictCache::new(pool, None, None));
    let mut resolver = SpanProbeDictResolver::new(shared_dicts, pool, "dict_heads");
    let mut deferred = DeferredDictHeads::default();
    let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
    let session = exec.spec.phase1_source.vortex_session();
    let mut vctx = session.create_execution_ctx();
    for seg in segs.iter().map(Some).chain([None]) {
        let mut ingestor = Phase1SegmentIngestor {
            spec: &exec.spec,
            heap: &mut heap,
            heap_bytes: &mut heap_bytes,
            tracked: &mut tracked,
            resolver: &mut resolver,
            deferred: &mut deferred,
            ctx: &mut vctx,
            cancel: None,
        };
        let Some(seg) = seg else {
            ingestor.cancel = drain_cancel;
            ingestor.drain_deferred_dict_heads(0)?;
            break;
        };
        let row_ids: Vec<u64> = (0..seg.len as u64).collect();
        let selection = (Some(row_ids.as_slice()), selected);
        ingestor.ingest_selected_segment(seg, selection, 0, 0, &mut scratch, None)?;
        let retained = heap_bytes
            + heap.capacity() * size_of::<HeapEntry>()
            + resolver.code_ids_bytes()
            + deferred.charged_bytes();
        assert!(tracked.reserved() >= retained, "uncharged scratch");
    }
    resolver.retire_span();
    Ok(extract_q25_string_window(heap, 0, heap_limit))
}

/// A row-fallback segment grows both dictionary scratch buffers; the next,
/// entry-level segment must keep charging both while they are out of the
/// resolver. Sweeping the pool limit, a tight pool refuses with
/// `ResourcesExhausted`, a sufficient one returns the exact heads, and every
/// outcome releases the pool.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn dict_heads_charge_both_scratch_buffers_across_row_fallback() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let exec = key_only_heads_exec(4, false).await;
    let values = VarBinViewArray::from_iter_str(["a", "b", "c", "d", "e", "f", "g", "h"]);
    let values = values.into_array();
    // Only losing entries hold rows: the a..d window spills to the row path.
    let fallback: Vec<_> = (0..512_u32).map(|r| Some(4 + r % 4)).collect();
    let heads: Vec<_> = (0..512_u32)
        .map(|r| Some(if r % 200 == 0 { 1 } else { 7 }))
        .collect();
    let segs = [
        make_code_segment(&values, &fallback),
        make_code_segment(&values, &heads),
    ];
    let expected = ["b", "b", "b", "e"].map(|s| Some(s.to_owned()));
    let mut outcomes = Vec::new();
    for limit in (0..32_768).step_by(128) {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let outcome = match ingest_heads_segments(&exec, &segs, &pool, (None, None)) {
            Err(DataFusionError::ResourcesExhausted(_)) => "refused",
            Err(other) => panic!("unexpected error: {other}"),
            Ok(got) => {
                assert_eq!(got, expected, "limit {limit}");
                "ok"
            }
        };
        assert_eq!(pool.reserved(), 0, "limit {limit}: {outcome}");
        outcomes.push(outcome);
    }
    outcomes.dedup();
    assert_eq!(outcomes, ["refused", "ok"]);
    assert!(exec.spec.head_work.snapshot()[4] > 0, "row fallback");
}

/// Once the heap is full, a segment whose dictionary entries and NULLs all
/// lose to its boundary is never read: only the winning segment's three head
/// entries and 64 codes are counted, on byte-sorted and unordered
/// dictionaries alike. When NULLs rank first the NULL segment resumes first
/// and wins, so the other segment is never read.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn dict_heads_skip_code_visits_on_losing_segments() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let sorted = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let unordered = ["e", "b", "h", "a", "g", "c", "f", "d"];
    let winners: Vec<_> = (0..64_u32).map(|r| Some(r % 2)).collect();
    let losers: Vec<_> = (0..64_u32)
        .map(|r| (r % 9 != 0).then_some(4 + r % 4))
        .collect();
    for (dict, nulls_first) in [(sorted, false), (unordered, false), (sorted, true)] {
        let exec = key_only_heads_exec(3, nulls_first).await;
        let values = VarBinViewArray::from_iter_str(dict).into_array();
        let pos = |s: &str| u32::try_from(dict.iter().position(|v| *v == s).expect("entry"));
        let remap = |codes: &[Option<u32>], base: &[&str; 8]| -> Vec<_> {
            let id = |c: u32| pos(base[c as usize]).expect("code");
            codes.iter().map(|c| c.map(id)).collect()
        };
        let segs = [
            make_code_segment(&values, &remap(&winners, &sorted)),
            make_code_segment(&values, &remap(&losers, &sorted)),
        ];
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let got = ingest_heads_segments(&exec, &segs, &pool, (None, None)).expect("ingest");
        let [_, _, counted, visits, _, _] = exec.spec.head_work.snapshot();
        assert_eq!((counted, visits), (3, 64), "{dict:?}: only the winner read");
        let want = if nulls_first {
            None
        } else {
            Some("a".to_owned())
        };
        assert_eq!(got, [want.clone(), want.clone(), want]);
        assert_eq!(pool.reserved(), 0);
    }
}

/// Progressively better segments (`z`, then `m`, then `a`, each filling the
/// heap alone) rank and suspend without reading a code, at `LIMIT 1` as at
/// `LIMIT 4`; the drain resumes the best first, so the displaced `z` and `m`
/// segments drop without ranking or a code visit. The heads equal
/// DataFusion's and the pool settles to zero.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn dict_heads_defer_counts_past_progressively_better_segments() {
    use arrow::array::AsArray as _;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let phrases = ["z", "m", "a"];
    let segs = phrases.map(|p| {
        let values = VarBinViewArray::from_iter_str([p]).into_array();
        make_code_segment(&values, &[Some(0); 64])
    });
    let ctx = datafusion::prelude::SessionContext::new();
    let rows = phrases.iter().flat_map(|p| std::iter::repeat_n(*p, 64));
    let batch = RecordBatch::try_from_iter([(
        "search_phrase",
        Arc::new(StringArray::from_iter_values(rows)) as ArrayRef,
    )])
    .expect("reference batch");
    ctx.register_batch("t", batch).expect("register");
    for limit in [1, 4] {
        let exec = key_only_heads_exec(limit, false).await;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let got = ingest_heads_segments(&exec, &segs, &pool, (None, None)).expect("ingest");
        let [ranked, _, counted, visits, fallbacks, _] = exec.spec.head_work.snapshot();
        assert_eq!(ranked, 4, "LIMIT {limit}: three suspensions, one resume");
        assert_eq!(
            (counted, visits),
            (1, 64),
            "LIMIT {limit}: only `a` is read"
        );
        assert_eq!(fallbacks, 0, "LIMIT {limit}: no row fallback");
        assert_eq!(pool.reserved(), 0);

        let sql = format!("SELECT search_phrase FROM t ORDER BY search_phrase LIMIT {limit}");
        let want = ctx.sql(&sql).await.expect("sql").collect().await;
        let want: Vec<_> = want
            .expect("reference")
            .iter()
            .flat_map(|b| {
                let col = b.column(0).as_string::<i32>();
                col.iter().map(|s| s.map(str::to_owned)).collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(got, want, "LIMIT {limit}");
    }
}

/// Ingests `seg` on its own worker charged against `pool`, as
/// [`Phase1WorkerContext::finish_worker_local`] does, and returns the
/// worker's suspended segments with their charge.
///
/// # Panics
///
/// Panics if ingestion fails or the worker counts a row.
fn suspend_on_own_worker(
    exec: &VortexTopKScanExec,
    seg: &DecodedSegment,
    pool: &Arc<dyn MemoryPool>,
    shared_dicts: &Arc<SharedProbeDictCache>,
) -> PendingStore {
    let mut tracked = FusedReservation::new("dict_heads_worker", pool);
    let (mut heap, mut heap_bytes) = (BinaryHeap::with_capacity(2), 0_usize);
    let mut resolver = SpanProbeDictResolver::new(Arc::clone(shared_dicts), pool, "w");
    let mut deferred = DeferredDictHeads::default();
    let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
    let mut vctx = exec
        .spec
        .phase1_source
        .vortex_session()
        .create_execution_ctx();
    let row_ids: Vec<u64> = (0..seg.len as u64).collect();
    Phase1SegmentIngestor {
        spec: &exec.spec,
        heap: &mut heap,
        heap_bytes: &mut heap_bytes,
        tracked: &mut tracked,
        resolver: &mut resolver,
        deferred: &mut deferred,
        ctx: &mut vctx,
        cancel: None,
    }
    .ingest_selected_segment(seg, (Some(&row_ids), None), 0, 0, &mut scratch, None)
    .expect("ingest");
    resolver.retire_span();
    assert!(heap.is_empty(), "the worker suspends instead of counting");
    PendingStore::split_from(deferred, &mut tracked)
}

/// `z`, `m`, and `a` suspend on three separate workers at `LIMIT 1`; no code
/// is read before the global merge, and the global drain resumes `a` first,
/// so `z` and `m` drop with zero code reads. A cancelled drain refuses, and
/// either way the pool settles to zero.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn dict_heads_defer_counts_across_workers_until_global_merge() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    for cancelled in [false, true] {
        let exec = key_only_heads_exec(1, false).await;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
        let mut pending = PendingDictHeads::new(&pool);
        for phrase in ["z", "m", "a"] {
            let values = VarBinViewArray::from_iter_str([phrase]).into_array();
            let seg = make_code_segment(&values, &[Some(0); 64]);
            let store = suspend_on_own_worker(&exec, &seg, &pool, &shared_dicts);
            pending.push(store, None).expect("push");
        }
        assert_eq!(
            exec.spec.head_work.snapshot()[3],
            0,
            "no code read before merge"
        );
        let mut global_res = FusedReservation::new("global_heap", &pool);
        global_res
            .sync_exact(2 * size_of::<HeapEntry>())
            .expect("global");
        let (mut heap, mut heap_bytes) = (BinaryHeap::with_capacity(2), 0_usize);
        let mut resolver = SpanProbeDictResolver::new(Arc::clone(&shared_dicts), &pool, "g");
        let mut vctx = exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();
        let cancel = CancellationToken::new();
        if cancelled {
            cancel.cancel();
        }
        let drained = pending.drain(&mut Phase1SegmentIngestor {
            spec: &exec.spec,
            heap: &mut heap,
            heap_bytes: &mut heap_bytes,
            tracked: &mut global_res,
            resolver: &mut resolver,
            deferred: &mut DeferredDictHeads::default(),
            ctx: &mut vctx,
            cancel: Some(&cancel),
        });
        resolver.retire_span();
        let [_, _, counted, visits, fallbacks, _] = exec.spec.head_work.snapshot();
        if cancelled {
            assert!(drained.is_err(), "cancelled drain refuses");
        } else {
            drained.expect("drain");
            assert_eq!((counted, visits, fallbacks), (1, 64, 0), "only `a` is read");
            let got = extract_q25_string_window(std::mem::take(&mut heap), 0, 1);
            assert_eq!(got, [Some("a".to_owned())]);
        }
        drop((heap, global_res, resolver, shared_dicts));
        assert_eq!(pool.reserved(), 0, "cancelled={cancelled}");
    }
}

/// Exercises the production `execute_phase1_scan` coordinator when the startup
/// wave claims a losing dictionary segment (`"zz"`) and the parallel wave
/// claims the winner (`"aa"`): startup counting stays deferred until global
/// merge, so `"zz"` reads zero codes and only `"aa"` is counted.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn q25_coordinator_defers_startup_wave_counting_past_parallel_merge() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "search_phrase",
        DataType::Utf8,
        true,
    )]));
    let make_file = |prefix: &str| {
        let vals =
            StringArray::from_iter((0..4096).map(|i| Some(format!("{prefix}{:03}", i % 200))));
        RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(vals)]).expect("batch")
    };
    let (ctx, _, _, _) = setup_vortex_scan_fixture(&[make_file("z"), make_file("a")], None).await;
    let sql = "SELECT search_phrase FROM t ORDER BY search_phrase LIMIT 1";
    let (_, fused) = reference_and_fused_plans(&ctx, sql).await;
    let exec = find_top_k_exec(&fused).expect("VortexTopKScanExec");
    let pool = Arc::clone(&ctx.runtime_env().memory_pool);
    let store = ctx
        .runtime_env()
        .object_store(&exec.spec.file_scan_config.object_store_url)
        .expect("store");
    let metrics = ExecutionPlanMetricsSet::new();
    let run_metrics = TopKRunMetrics::new(&metrics);
    let cancel = CancellationToken::new();
    let mut schedule = build_top_k_schedule(&exec.spec, &store, &pool, 2, &run_metrics, &cancel)
        .await
        .expect("schedule")
        .expect("non-empty");
    assert_eq!(schedule.scheduled_morsels.len(), 2);
    // Place `"zz"` (file 0) first as ordered-prunable so the startup wave runs
    // on `"zz"` and the parallel wave runs on `"aa"`.
    schedule.scheduled_morsels.sort_by_key(|m| m.file_idx);
    schedule.scheduled_morsels[0].ordered_prunable = true;
    let (winners, global_res) = execute_phase1_scan(
        &exec.spec,
        &mut schedule,
        (&store, &pool, 2, None, cancel),
        &run_metrics,
    )
    .await
    .expect("phase1");
    let [_, _, counted, visits, fallbacks, _] = exec.spec.head_work.snapshot();
    assert_eq!((counted, visits, fallbacks), (1, 4096, 0));
    assert_eq!(winners.len(), 1);
    assert_eq!(winners[0].keys[0], SortVal::Bytes(b"a000".to_vec()));
    drop((winners, global_res, schedule));
    assert_eq!(pool.reserved(), 0);
}

/// Pruning against an improved boundary drops exactly the suspended records
/// it displaces (ties included), releasing each record and the shared
/// dictionary values only with their last retaining record.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn deferred_dict_heads_prune_releases_displaced_records() {
    let values = VarBinViewArray::from_iter_str(["k"]).into_array();
    let token = Arc::new(100_usize);
    let mut store = DeferredDictHeads {
        charged: 100,
        ..DeferredDictHeads::default()
    };
    for (seq, key) in ["m", "a", "z"].into_iter().enumerate() {
        store.segments.push(DeferredDictSegment {
            key: make_code_segment(&values, &[Some(0); 4]),
            selected: None,
            file_idx: 0,
            best: SortVal::Bytes(key.as_bytes().to_vec()),
            opts: SortOptions::default(),
            seq,
            bytes: 10,
            values: Arc::clone(&token),
        });
        store.charged += 10;
    }
    drop(token);
    store.prune(None);
    assert_eq!(store.segments.len(), 3, "a heap with room prunes nothing");
    store.prune(Some(&SortVal::Bytes(b"m".to_vec())));
    assert_eq!(store.segments.len(), 1, "`m` ties and `z` loses");
    assert_eq!(store.charged, 110, "the values stay with `a`");
    store.prune(Some(&SortVal::Bytes(b"a".to_vec())));
    assert_eq!((store.segments.len(), store.charged), (0, 0));
}

/// Unbounded pool recording the lowest non-zero level consumer `name`'s
/// reservation shrinks to once it has held `floor` bytes, so a test proves
/// retained bytes stay charged until the reservation is freed.
#[derive(Debug)]
struct FloorPool {
    /// Pool doing the accounting.
    inner: datafusion::execution::memory_pool::UnboundedMemoryPool,
    /// Consumer whose level is watched.
    name: &'static str,
    /// Level that arms the watch once reached.
    floor: usize,
    /// Whether `name` has held `floor` bytes.
    armed: AtomicBool,
    /// Lowest non-zero level `name` shrank to once armed.
    lowest: AtomicUsize,
}

impl FloorPool {
    /// Watches consumer `name` against `floor` bytes.
    fn new(name: &'static str, floor: usize) -> Self {
        Self {
            inner: datafusion::execution::memory_pool::UnboundedMemoryPool::default(),
            name,
            floor,
            armed: AtomicBool::new(false),
            lowest: AtomicUsize::new(usize::MAX),
        }
    }

    /// Arms the watch once `reservation`, grown by `additional`, holds the floor.
    fn note_grow(&self, reservation: &MemoryReservation, additional: usize) {
        if reservation.consumer().name() == self.name
            && reservation.size().saturating_add(additional) >= self.floor
        {
            self.armed.store(true, AtomicOrdering::SeqCst);
        }
    }
}

impl Display for FloorPool {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "FloorPool({})", self.name)
    }
}

impl MemoryPool for FloorPool {
    fn name(&self) -> &'static str {
        "FloorPool"
    }

    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.inner.grow(reservation, additional);
        self.note_grow(reservation, additional);
    }

    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.inner.shrink(reservation, shrink);
        let level = reservation.size();
        if reservation.consumer().name() == self.name
            && self.armed.load(AtomicOrdering::SeqCst)
            && level > 0
        {
            self.lowest.fetch_min(level, AtomicOrdering::SeqCst);
        }
    }

    /// Delegates to the inner pool, then arms the watch.
    ///
    /// # Errors
    ///
    /// Never fails: the inner pool is unbounded.
    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> DataFusionResult<()> {
        self.inner.try_grow(reservation, additional)?;
        self.note_grow(reservation, additional);
        Ok(())
    }

    fn reserved(&self) -> usize {
        self.inner.reserved()
    }
}

/// Two filtered segments share one large dictionary values array; the first
/// to arrive (and to resume) charges it. Until the reservation is freed the
/// worker never drops below the bytes the drain still holds, counted from
/// the inputs: the shared values, the last segment's copied selection, and
/// both records' backing. A drain cancelled before it resumes anything
/// fails and settles the pool to zero.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn dict_heads_drain_keeps_shared_values_and_selections_charged() {
    let exec = key_only_heads_exec(4, false).await;
    let entries: Vec<String> = (0..64_u8)
        .map(|i| format!("{:04}{}", i, "x".repeat(4096)))
        .collect();
    let values = VarBinViewArray::from_iter_str(entries.iter().map(String::as_str)).into_array();
    let segs = [0, 1].map(|code| make_code_segment(&values, &[Some(code); 64]));
    let selected: Vec<bool> = (0..64).map(|r| r % 2 == 0).collect();
    let values_bytes = usize::try_from(values.nbytes()).expect("values bytes");
    let floor = values_bytes + selected.len() + 2 * size_of::<DeferredDictSegment>();
    assert!(
        values_bytes > 64 << 10,
        "values dominate the heap's four keys"
    );

    let watch = Arc::new(FloorPool::new("dict_heads_worker", floor));
    let pool: Arc<dyn MemoryPool> = Arc::clone(&watch) as _;
    let got = ingest_heads_segments(&exec, &segs, &pool, (Some(&selected), None)).expect("ingest");
    assert_eq!(got, vec![Some(entries[0].clone()); 4]);
    assert!(
        watch.armed.load(AtomicOrdering::SeqCst),
        "shared values were charged"
    );
    let lowest = watch.lowest.load(AtomicOrdering::SeqCst);
    assert!(
        lowest >= floor,
        "released retained bytes mid-drain: {lowest} < {floor}"
    );
    assert_eq!(pool.reserved(), 0);

    let cancel = CancellationToken::new();
    cancel.cancel();
    let pool: Arc<dyn MemoryPool> = Arc::new(FloorPool::new("dict_heads_worker", floor));
    let cancelled = ingest_heads_segments(&exec, &segs, &pool, (Some(&selected), Some(&cancel)));
    assert!(
        matches!(&cancelled, Err(DataFusionError::Execution(m)) if m == "query cancelled"),
        "{cancelled:?}"
    );
    assert_eq!(pool.reserved(), 0, "cancelled drain released everything");
}

/// With `NULLS FIRST`, a segment proven NULL-free (all-valid codes and
/// dictionary values) that the heap has displaced resumes without reading a
/// code: only the winning segment's 64 codes are counted.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn dict_heads_nulls_first_skip_displaced_non_null_segments() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let exec = key_only_heads_exec(3, true).await;
    let values = VarBinViewArray::from_iter_str(["a", "b", "y", "z"]).into_array();
    let winners: Vec<_> = (0..64_u32).map(|r| Some(r % 2)).collect();
    let losers: Vec<_> = (0..64_u32).map(|r| Some(2 + r % 2)).collect();
    let segs = [
        make_code_segment(&values, &winners),
        make_code_segment(&values, &losers),
    ];
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let got = ingest_heads_segments(&exec, &segs, &pool, (None, None)).expect("ingest");
    let [_, _, _, visits, fallbacks, _] = exec.spec.head_work.snapshot();
    assert_eq!(
        (visits, fallbacks),
        (64, 0),
        "displaced segment read no code"
    );
    assert_eq!(
        got,
        [Some("a"), Some("a"), Some("a")].map(|s| s.map(str::to_owned))
    );
    assert_eq!(pool.reserved(), 0);
}

/// Finds the [`VortexTopKScanExec`] inside `plan`.
fn find_top_k(plan: &Arc<dyn ExecutionPlan>) -> Option<&VortexTopKScanExec> {
    plan.downcast_ref::<VortexTopKScanExec>()
        .or_else(|| plan.children().into_iter().find_map(find_top_k))
}

/// Q23 (`SELECT *`), which late-gathers winners, and a direct-emit plan whose
/// output columns are all sort keys both lift the `LIKE` into the Phase 1 row
/// filter while every other conjunct stays pushed; the wide plan keeps its
/// trailing `row_index()` projection. Both fused plans return exactly
/// DataFusion's rows.
///
/// # Errors
///
/// Returns an error if a plan is not fused, the `LIKE` does not lift, or a
/// projection, collection, or concatenation fails.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn q23_like_lifts_for_wide_and_key_only_projections() -> Result<(), Box<dyn std::error::Error>>
{
    let files: Vec<_> = (0..2).map(build_heads_file).collect();
    let (ctx, _, _, _) = setup_vortex_scan_fixture(&files, None).await;
    let pool = Arc::clone(&ctx.runtime_env().memory_pool);
    let pred = "WHERE url LIKE '%google%' AND event_time > 100 ORDER BY event_time DESC";
    for (select, wide) in [("*", true), ("event_time, url", false)] {
        let sql = format!("SELECT {select} FROM t {pred}, url LIMIT 5");
        let (reference, fused) = reference_and_fused_plans(&ctx, &sql).await;
        let exec = find_top_k(&fused).ok_or("Q23 admits VortexTopKScanExec")?;
        let lift = lift_phase1_row_filter(&exec.spec, &CancellationToken::new(), &pool);
        let (source, config, filter) = lift.ok_or("LIKE lifts")?;
        assert_eq!(filter.schema.field(0).name(), "url");
        let pushed = format!("{}", source.predicate().ok_or("remaining predicate")?);
        assert!(pushed.contains("event_time"), "remaining pushed: {pushed}");
        assert!(!pushed.contains("google"), "LIKE leaves the scan: {pushed}");
        let projected = config.projected_schema()?;
        let last = projected.fields().last().map(|f| f.name().as_str());
        assert_eq!(
            last == Some(ROW_INDEX_COL_NAME),
            wide,
            "{sql}: {projected:?}"
        );
        let schema = fused.schema();
        let got = collect(fused, ctx.task_ctx()).await?;
        let want = collect(reference, ctx.task_ctx()).await?;
        assert_eq!(
            concat_batches(&schema, &got)?,
            concat_batches(&schema, &want)?,
            "{sql}"
        );
    }
    Ok(())
}

/// Sweeps the pool limit under one lifted Arrow-evaluated (`ILIKE`) row
/// filter whose registry already caches three dictionaries: below the
/// evaluation peak the fourth lane is refused with nothing left reserved; once the cache cannot grow to admit
/// it, the lane is judged uncached and stays charged until its rows are
/// selected; above, the registry holds the charge. Every outcome selects the
/// same rows and releases the pool.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn row_filter_lane_stays_charged_through_cache_refusal_and_releases() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::physical_expr::expressions::{LikeExpr, lit};

    let dict = |tag: &str| {
        let urls = [
            format!("google.{tag}"),
            format!("example.{tag}"),
            "maps.google".to_owned(),
        ];
        make_code_segment(
            &VarBinViewArray::from_iter_str(urls).into_array(),
            &[Some(0), Some(1), Some(2), None, Some(1)],
        )
    };
    let (cached_segs, seg) = (["a", "b", "c"].map(dict), dict("d"));
    let schema: SchemaRef = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let mut outcomes = Vec::new();
    for limit in (0..16_384).step_by(8) {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let filter = Phase1RowFilter {
            expr: Arc::new(LikeExpr::new(
                false,
                true,
                Arc::new(Column::new("url", 0)),
                lit("%google%"),
            )),
            schema: Arc::clone(&schema),
            seg_col: 0,
            verdicts: crate::oracle::vortex_engine::dict_eval::SharedDictEvalRegistry::new(&pool),
        };
        let mut ctx = crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx();
        let cancel = CancellationToken::new();
        for pre in &cached_segs {
            drop(filter.resolve_lane(pre, &mut ctx, &cancel).await);
        }
        if filter.verdicts.entry_count() < cached_segs.len() {
            continue;
        }
        let held = pool.reserved();
        let outcome = match filter.resolve_lane(&seg, &mut ctx, &cancel).await {
            Err(DataFusionError::ResourcesExhausted(_)) => "refused",
            Err(other) => panic!("unexpected error: {other}"),
            Ok(lane) => {
                let lane = lane.expect("dictionary lane");
                assert!(pool.reserved() >= held + 3, "live lane is charged");
                let mut selected = Vec::new();
                let count = filter.select_rows(&seg, Some(&lane), &mut selected, &mut ctx);
                assert_eq!(count.expect("select"), 2);
                let cached = filter.verdicts.entry_count() > cached_segs.len();
                drop(lane);
                assert!(
                    cached || pool.reserved() == held,
                    "uncached lane releases its charge"
                );
                if cached { "cached" } else { "uncached" }
            }
        };
        drop(filter);
        assert_eq!(pool.reserved(), 0, "limit {limit}: {outcome}");
        outcomes.push(outcome);
    }
    outcomes.dedup();
    assert_eq!(outcomes, ["refused", "uncached", "cached"]);
}
