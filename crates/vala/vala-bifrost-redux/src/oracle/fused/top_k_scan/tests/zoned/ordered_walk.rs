/// Dedicated Iceberg field ID for `event_time` in ordered zone-walk tests so
/// production scheduler decision observations stay isolated across parallel
/// tests.
const ORDERED_WALK_EVENT_TIME_FIELD_ID: u32 = 7_101;

/// Dedicated Iceberg field ID for `tie_key` in ordered zone-walk tests.
const ORDERED_WALK_TIE_KEY_FIELD_ID: u32 = 7_102;

/// Dedicated Iceberg field ID for the unsupported `Decimal128` sort column.
const ORDERED_WALK_UNSUPPORTED_FIELD_ID: u32 = 7_103;

/// Aggregates exact per-granule and file-level [`GranuleStats`] for 8 four-row
/// granules over `keys`.
///
/// # Panics
///
/// Panics if `keys.len() != 32`.
fn build_nullable_sorted_part_granules(keys: &[Option<i64>]) -> (GranuleStats, Vec<GranuleStats>) {
    assert_eq!(keys.len(), 32);
    let mut granules = Vec::with_capacity(8);
    let mut file_min: Option<i64> = None;
    let mut file_max: Option<i64> = None;
    let mut file_non_null = 0_u32;
    let mut file_nulls = 0_u32;
    for g in 0..8_usize {
        let lo = g * 4;
        let hi = lo + 4;
        let mut gmin: Option<i64> = None;
        let mut gmax: Option<i64> = None;
        let mut gnon_null = 0_u32;
        let mut gnulls = 0_u32;
        for &val in &keys[lo..hi] {
            if let Some(v) = val {
                gnon_null += 1;
                gmin = Some(gmin.map_or(v, |cur| cur.min(v)));
                gmax = Some(gmax.map_or(v, |cur| cur.max(v)));
            } else {
                gnulls += 1;
            }
        }
        file_non_null += gnon_null;
        file_nulls += gnulls;
        if let Some(v) = gmin {
            file_min = Some(file_min.map_or(v, |cur| cur.min(v)));
        }
        if let Some(v) = gmax {
            file_max = Some(file_max.map_or(v, |cur| cur.max(v)));
        }
        granules.push(make_granule(
            (lo as u64, hi as u64),
            gmin.map(StatScalar::I64),
            gmax.map(StatScalar::I64),
            Some(gnon_null),
            Some(gnulls),
            true,
        ));
    }
    let file_stats = make_granule(
        (0, 32),
        file_min.map(StatScalar::I64),
        file_max.map(StatScalar::I64),
        Some(file_non_null),
        Some(file_nulls),
        true,
    );
    (file_stats, granules)
}

/// Builds one persisted nullable sorted part with 8 granules of 4 rows each
/// (`32` rows total), including overlapping primary-key ranges, tied primary
/// keys with distinct secondary keys, and an all-null tail granule matching
/// `ASC NULLS LAST` physical order.
///
/// # Panics
///
/// Panics if `keys` or `ties` do not have length 32 or if batch construction
/// fails.
fn build_nullable_sorted_part_fixture(
    schema: &SchemaRef,
    keys: Vec<Option<i64>>,
    ties: Vec<i64>,
    part_tag: i64,
) -> (RecordBatch, PartSortEvidence) {
    let n = keys.len();
    assert_eq!(n, 32);
    assert_eq!(ties.len(), n);
    let ids: Vec<i64> = (0..i64::try_from(n).expect("fits i64"))
        .map(|r| part_tag * 1_000 + r)
        .collect();
    let payloads: Vec<String> = (0..n).map(|r| format!("p{part_tag}-row-{r:02}")).collect();
    let (file_stats, granules) = build_nullable_sorted_part_granules(&keys);
    let batch = RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from(keys)),
            Arc::new(Int64Array::from(ties)),
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(payloads)),
        ],
    )
    .expect("sorted nullable part batch");

    let prepared_index = SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
        row_count: 32,
        granule_rows: 4,
        columns: vec![PreparedColumnStats {
            col_id: ORDERED_WALK_EVENT_TIME_FIELD_ID,
            file_stats,
            granules,
        }],
    });
    let evidence = PartSortEvidence {
        sort_columns: vec![PartSortColumn {
            field_id: ORDERED_WALK_EVENT_TIME_FIELD_ID,
            descending: false,
            nulls_first: false,
        }],
        prepared_index: Some(prepared_index),
    };
    (batch, evidence)
}

/// Verifies `evaluate_part_zone_walk` across all four SQL `ASC/DESC` x
/// `NULLS FIRST/LAST` combinations and all four decline reasons, returning
/// `(inexact_evidence, missing_metadata_evidence)` for full-scan parity checks.
fn assert_zone_walk_decision_matrix(
    ev0: &PartSortEvidence,
) -> (PartSortEvidence, PartSortEvidence) {
    let asc_nl = SortOptions {
        descending: false,
        nulls_first: false,
    };
    let cases = [
        (
            asc_nl,
            ZoneWalkEligibility::Eligible {
                direction: WalkDirection::Forward,
            },
        ),
        (
            SortOptions {
                descending: true,
                nulls_first: true,
            },
            ZoneWalkEligibility::Eligible {
                direction: WalkDirection::Reverse,
            },
        ),
        (
            SortOptions {
                descending: false,
                nulls_first: true,
            },
            ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch),
        ),
        (
            SortOptions {
                descending: true,
                nulls_first: false,
            },
            ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch),
        ),
    ];
    for (opts, expected) in cases {
        assert_eq!(
            evaluate_part_zone_walk(
                ev0,
                ORDERED_WALK_EVENT_TIME_FIELD_ID,
                &DataType::Int64,
                opts
            ),
            expected
        );
    }

    let missing_meta = PartSortEvidence {
        sort_columns: Vec::new(),
        prepared_index: ev0.prepared_index.clone(),
    };
    assert_eq!(
        evaluate_part_zone_walk(
            &missing_meta,
            ORDERED_WALK_EVENT_TIME_FIELD_ID,
            &DataType::Int64,
            asc_nl,
        ),
        ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingSortMetadata)
    );
    assert_eq!(
        evaluate_part_zone_walk(ev0, ORDERED_WALK_TIE_KEY_FIELD_ID, &DataType::Int64, asc_nl,),
        ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::SortKeyMismatch)
    );
    assert_eq!(
        evaluate_part_zone_walk(
            ev0,
            ORDERED_WALK_EVENT_TIME_FIELD_ID,
            &DataType::List(Arc::new(Field::new("item", DataType::Int64, true))),
            asc_nl,
        ),
        ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::UnsupportedSortType)
    );
    let mut inexact_idx = ev0
        .prepared_index
        .as_ref()
        .expect("prepared index")
        .as_ref()
        .clone();
    inexact_idx.columns[0].granules[3].exact = false;
    let inexact_ev = PartSortEvidence {
        sort_columns: ev0.sort_columns.clone(),
        prepared_index: Some(SharedPreparedFileIndex::from_uncharged(inexact_idx)),
    };
    assert_eq!(
        evaluate_part_zone_walk(
            &inexact_ev,
            ORDERED_WALK_EVENT_TIME_FIELD_ID,
            &DataType::Int64,
            asc_nl,
        ),
        ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::InexactStatistics)
    );
    (inexact_ev, missing_meta)
}

/// Attaches per-file `PartSortEvidence` entries onto a cloned [`FileScanConfig`].
fn attach_part_sort_evidence(fsc: &FileScanConfig, evs: &[PartSortEvidence]) -> FileScanConfig {
    use datafusion::datasource::physical_plan::FileGroup;

    let mut cloned = fsc.clone();
    let mut idx = 0_usize;
    for group in &mut cloned.file_groups {
        let files: Vec<PartitionedFile> = group
            .iter()
            .map(|file| {
                let mut f = file.clone();
                f.range = None;
                f.extensions.insert(evs[idx.min(evs.len() - 1)].clone());
                idx += 1;
                f
            })
            .collect();
        *group = FileGroup::new(files);
    }
    cloned
}

/// Specification for one production ordered zone-walk SQL parity test case.
struct OrderedWalkCaseSpec<'a> {
    /// Physical sort ordering executed by `VortexTopKScanExec`.
    sort_exprs: LexOrdering,
    /// Leading Iceberg field ID expected in scheduler instrumentation.
    leading_field_id: u32,
    /// Leading query sort options expected in scheduler instrumentation.
    leading_opts: SortOptions,
    /// Baseline SQL query against `MemTable` `t`.
    sql: &'a str,
    /// Exact per-part [`ZoneWalkEligibility`] decisions expected from the
    /// production scheduler (`plan_option_a_granule_order`).
    expected_decisions: Vec<ZoneWalkEligibility>,
    /// Whether granule pruning must be strictly positive (`true`) or zero (`false`).
    expect_pruning: bool,
}

/// Executes one `VortexTopKScanExec` query (`LIMIT 4 OFFSET 2`) and compares
/// exact ordered tuples against DataFusion baseline `spec.sql`, asserting the
/// exact production scheduler ordered-walk decisions, granule claim/prune
/// bounds, and zero pool retention.
async fn assert_ordered_walk_case_parity(
    single_ctx: &datafusion::prelude::SessionContext,
    fsc: FileScanConfig,
    vs: vortex_datafusion::VortexSource,
    scan_schema: SchemaRef,
    spec: OrderedWalkCaseSpec<'_>,
) {
    use datafusion::physical_plan::collect;

    let _ = take_zone_walk_plan_decisions(spec.leading_field_id);
    let exec = Arc::new(
        VortexTopKScanExec::try_new(
            spec.sort_exprs,
            2,
            4,
            fsc,
            vs,
            Arc::clone(&scan_schema),
            None,
        )
        .expect("top-k scan"),
    );
    let topk_batches = collect(
        Arc::clone(&exec) as Arc<dyn ExecutionPlan>,
        single_ctx.task_ctx(),
    )
    .await
    .expect("collect top-k");
    let recorded = take_zone_walk_plan_decisions(spec.leading_field_id);
    assert_eq!(
        recorded.len(),
        1,
        "{}: expected exactly one production scheduler decision batch",
        spec.sql
    );
    assert_eq!(recorded[0].leading_opts, spec.leading_opts);
    assert_eq!(
        recorded[0].decisions, spec.expected_decisions,
        "{}: production scheduler selected unexpected ordered-walk decision",
        spec.sql
    );

    let base_batches = single_ctx
        .sql(spec.sql)
        .await
        .expect("baseline sql")
        .collect()
        .await
        .expect("collect baseline");
    let topk_cat = concat_batches(&exec.schema(), &topk_batches).expect("topk concat");
    let base_cat = concat_batches(&scan_schema, &base_batches).expect("base concat");
    assert_eq!(
        topk_cat, base_cat,
        "{}: exact tuple parity mismatch",
        spec.sql
    );
    assert_eq!(topk_cat.num_rows(), 4);

    let claimed = metric_count(exec.as_ref(), TOPK_GRANULES_CLAIMED_METRIC).unwrap_or(0);
    let pruned = metric_count(exec.as_ref(), TOPK_GRANULES_PRUNED_METRIC).unwrap_or(0);
    if spec.expect_pruning {
        assert!(
            claimed > 0 && claimed < 16,
            "{}: claimed={claimed}",
            spec.sql
        );
        assert!(pruned > 0, "{}: pruned={pruned}", spec.sql);
    } else {
        assert_eq!(
            pruned, 0,
            "{}: declined ordered walk must not prune granules, got pruned={pruned}",
            spec.sql
        );
    }
    assert_eq!(single_ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Builds the default `ORDER BY event_time <leading_opts>, tie_key ASC, row_id ASC`
/// physical ordering.
fn make_event_time_lex_ordering(leading_opts: SortOptions) -> LexOrdering {
    let asc_nl = SortOptions {
        descending: false,
        nulls_first: false,
    };
    LexOrdering::new(vec![
        PhysicalSortExpr::new(Arc::new(Column::new("event_time", 0)), leading_opts),
        PhysicalSortExpr::new(Arc::new(Column::new("tie_key", 1)), asc_nl),
        PhysicalSortExpr::new(Arc::new(Column::new("row_id", 2)), asc_nl),
    ])
    .expect("lex ordering")
}

/// Verifies an unsupported leading sort column type (`Decimal128(10, 2)`)
/// declines both `VortexTopKScanExec` admission in the production SQL planner
/// and `plan_option_a_granule_order`, falling back cleanly to DataFusion sort
/// with exact ordered SQL parity and zero memory retention.
async fn assert_unsupported_sort_type_sql_decline() {
    use arrow::array::Decimal128Array;
    use datafusion::execution::memory_pool::UnboundedMemoryPool;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    let mut dec_meta = std::collections::HashMap::new();
    dec_meta.insert(
        "PARQUET:field_id".to_owned(),
        ORDERED_WALK_UNSUPPORTED_FIELD_ID.to_string(),
    );
    let schema = Arc::new(Schema::new(vec![
        Field::new("dec_key", DataType::Decimal128(10, 2), true).with_metadata(dec_meta),
        Field::new("tie_key", DataType::Int64, false),
        Field::new("row_id", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let part_keys: [Vec<Option<i128>>; 2] = [
        vec![Some(100), Some(200), Some(300), Some(400), None, Some(500)],
        vec![Some(150), Some(200), Some(250), None, Some(350), Some(600)],
    ];
    for (p_idx, vals) in part_keys.into_iter().enumerate() {
        let n = vals.len();
        let dec_arr = Decimal128Array::from(vals)
            .with_precision_and_scale(10, 2)
            .expect("decimal128");
        let ties: Vec<i64> = (0..i64::try_from(n).expect("i64"))
            .map(|r| 50 - r * 3 - i64::try_from(p_idx).expect("i64"))
            .collect();
        let ids: Vec<i64> = (0..i64::try_from(n).expect("i64"))
            .map(|r| i64::try_from(p_idx).expect("i64") * 100 + r)
            .collect();
        let payloads: Vec<String> = (0..n).map(|r| format!("dec-p{p_idx}-r{r}")).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(dec_arr),
                Arc::new(Int64Array::from(ties)),
                Arc::new(Int64Array::from(ids)),
                Arc::new(StringArray::from(payloads)),
            ],
        )
        .expect("decimal batch");
        let path = format!("unsupported_walk/part-{p_idx}.vortex");
        write_zoned_vortex_batch(&session, &store, &path, &batch, None).await;
    }

    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let ctx = register_zoned_vortex_table_ctx(
        session,
        store,
        Arc::clone(&schema),
        "memory://ordered-walk-unsupported/",
        "memory://ordered-walk-unsupported/unsupported_walk/",
        Some(Arc::clone(&pool)),
    );
    let sql = "SELECT dec_key, tie_key, row_id, payload FROM t ORDER BY dec_key ASC NULLS LAST, tie_key ASC, row_id ASC LIMIT 4 OFFSET 2";
    let (base_cat, fused_cat, fused) = collect_zoned_baseline_and_fused_topk(&ctx, sql).await;
    assert!(
        find_top_k_exec(&fused).is_none(),
        "unsupported Decimal128 sort key must decline VortexTopKScanExec in production planner"
    );
    assert_eq!(
        fused_cat, base_cat,
        "unsupported sort key fallback must match SQL baseline exactly"
    );
    assert_eq!(fused_cat.num_rows(), 4);
    assert_eq!(pool.reserved(), 0);

    let dummy_ev = PartSortEvidence {
        sort_columns: vec![PartSortColumn {
            field_id: ORDERED_WALK_UNSUPPORTED_FIELD_ID,
            descending: false,
            nulls_first: false,
        }],
        prepared_index: None,
    };
    let _ = take_zone_walk_plan_decisions(ORDERED_WALK_UNSUPPORTED_FIELD_ID);
    let planned = plan_option_a_granule_order(
        &[dummy_ev.clone(), dummy_ev],
        ORDERED_WALK_UNSUPPORTED_FIELD_ID,
        &DataType::Decimal128(10, 2),
        SortOptions {
            descending: false,
            nulls_first: false,
        },
    );
    assert!(planned.iter().all(|g| !g.eligible_sorted));
    let dec_decisions = take_zone_walk_plan_decisions(ORDERED_WALK_UNSUPPORTED_FIELD_ID);
    assert_eq!(dec_decisions.len(), 1);
    assert_eq!(
        dec_decisions[0].decisions,
        vec![
            ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::UnsupportedSortType),
            ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::UnsupportedSortType),
        ]
    );
}

/// Constructs the two overlapping nullable sorted parts (`ASC NULLS LAST`)
/// with tied primary keys, secondary keys, mixed null granules, and all-null
/// tail granules for ordered zone-walk testing.
fn make_overlapping_nullable_sorted_parts() -> (
    SchemaRef,
    (RecordBatch, PartSortEvidence),
    (RecordBatch, PartSortEvidence),
) {
    let mut key_meta = std::collections::HashMap::new();
    key_meta.insert(
        "PARQUET:field_id".to_owned(),
        ORDERED_WALK_EVENT_TIME_FIELD_ID.to_string(),
    );
    let mut tie_meta = std::collections::HashMap::new();
    tie_meta.insert(
        "PARQUET:field_id".to_owned(),
        ORDERED_WALK_TIE_KEY_FIELD_ID.to_string(),
    );
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, true).with_metadata(key_meta),
        Field::new("tie_key", DataType::Int64, false).with_metadata(tie_meta),
        Field::new("row_id", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let part0_raw: [i64; 28] = [
        10, 10, 15, 18, 20, 20, 22, 25, 30, 32, 34, 36, 40, 42, 44, 46, 50, 52, 54, 56, 60, 62, 64,
        66, 70, 72, 74, 76,
    ];
    let mut part0_keys: Vec<Option<i64>> = part0_raw.into_iter().map(Some).collect();
    part0_keys.extend([None; 4]);
    let part1_raw: [i64; 26] = [
        12, 14, 20, 20, 28, 31, 35, 39, 45, 48, 50, 55, 80, 82, 84, 86, 90, 92, 94, 96, 100, 102,
        104, 106, 110, 112,
    ];
    let mut part1_keys: Vec<Option<i64>> = part1_raw.into_iter().map(Some).collect();
    part1_keys.extend([None; 6]);
    let p0 = build_nullable_sorted_part_fixture(
        &schema,
        part0_keys,
        (0..32).map(|i| 100 - i).collect(),
        0,
    );
    let p1 = build_nullable_sorted_part_fixture(
        &schema,
        part1_keys,
        (0..32).map(|i| i * 3).collect(),
        1,
    );
    (schema, p0, p1)
}

/// Runs all four SQL `ASC/DESC` x `NULLS FIRST/LAST` ordered-walk cases over
/// `fsc_sorted`, asserting the exact production scheduler direction/decline
/// decisions, ordered SQL parity, and granule claims/pruning.
async fn run_four_ordered_walk_directions(
    single_ctx: &datafusion::prelude::SessionContext,
    fsc_sorted: &FileScanConfig,
    vs: &vortex_datafusion::VortexSource,
    scan_schema: &SchemaRef,
) {
    let cases = [
        (
            SortOptions {
                descending: false,
                nulls_first: false,
            },
            "SELECT event_time, tie_key, row_id, payload FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC, row_id ASC LIMIT 4 OFFSET 2",
            vec![
                ZoneWalkEligibility::Eligible {
                    direction: WalkDirection::Forward,
                },
                ZoneWalkEligibility::Eligible {
                    direction: WalkDirection::Forward,
                },
            ],
            true,
        ),
        (
            SortOptions {
                descending: true,
                nulls_first: true,
            },
            "SELECT event_time, tie_key, row_id, payload FROM t ORDER BY event_time DESC NULLS FIRST, tie_key ASC, row_id ASC LIMIT 4 OFFSET 2",
            vec![
                ZoneWalkEligibility::Eligible {
                    direction: WalkDirection::Reverse,
                },
                ZoneWalkEligibility::Eligible {
                    direction: WalkDirection::Reverse,
                },
            ],
            true,
        ),
        (
            SortOptions {
                descending: false,
                nulls_first: true,
            },
            "SELECT event_time, tie_key, row_id, payload FROM t ORDER BY event_time ASC NULLS FIRST, tie_key ASC, row_id ASC LIMIT 4 OFFSET 2",
            vec![
                ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch),
                ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch),
            ],
            false,
        ),
        (
            SortOptions {
                descending: true,
                nulls_first: false,
            },
            "SELECT event_time, tie_key, row_id, payload FROM t ORDER BY event_time DESC NULLS LAST, tie_key ASC, row_id ASC LIMIT 4 OFFSET 2",
            vec![
                ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch),
                ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch),
            ],
            false,
        ),
    ];
    for (opts, sql, expected_decisions, expect_pruning) in cases {
        assert_ordered_walk_case_parity(
            single_ctx,
            fsc_sorted.clone(),
            vs.clone(),
            Arc::clone(scan_schema),
            OrderedWalkCaseSpec {
                sort_exprs: make_event_time_lex_ordering(opts),
                leading_field_id: ORDERED_WALK_EVENT_TIME_FIELD_ID,
                leading_opts: opts,
                sql,
                expected_decisions,
                expect_pruning,
            },
        )
        .await;
    }
}

/// Verifies all four SQL `ASC/DESC` x `NULLS FIRST/LAST` ordered zone-walk
/// combinations over real persisted nullable sorted parts with stable field
/// IDs, exact prepared statistics, overlapping part ranges, all-null granules,
/// tied primary keys, secondary keys, and nonzero `OFFSET` (with zero
/// NULL-removing predicates), matching DataFusion exactly and declining safely
/// on missing sort metadata, wrong field, unsupported type, and inexact stats.
///
/// # Panics
///
/// Panics if walk direction decisions, DataFusion tuple parity, granule
/// claim/prune bounds, decline paths, or memory-pool settlement fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn g4_zone_ordered_walk_asc_desc_nulls() {
    use datafusion::prelude::SessionConfig;

    let (schema, (batch0, ev0), (batch1, ev1)) = make_overlapping_nullable_sorted_parts();
    let (inexact_ev, missing_meta) = assert_zone_walk_decision_matrix(&ev0);

    let (ctx, base_fsc, vs, scan_schema) =
        setup_vortex_scan_fixture(&[batch0.clone(), batch1.clone()], None).await;
    let single_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(1),
        Arc::clone(&ctx.runtime_env()),
    );
    let mem_table =
        datafusion::datasource::MemTable::try_new(Arc::clone(&schema), vec![vec![batch0, batch1]])
            .expect("mem table");
    single_ctx
        .register_table("t", Arc::new(mem_table))
        .expect("register baseline table");

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fsc_sorted = attach_part_sort_evidence(&base_fsc, &[ev0, ev1]);
    run_four_ordered_walk_directions(&single_ctx, &fsc_sorted, &vs, &scan_schema).await;

    let asc_nl = SortOptions {
        descending: false,
        nulls_first: false,
    };
    let fsc_declined = attach_part_sort_evidence(&base_fsc, &[inexact_ev, missing_meta]);
    assert_ordered_walk_case_parity(
        &single_ctx,
        fsc_declined,
        vs.clone(),
        Arc::clone(&scan_schema),
        OrderedWalkCaseSpec {
            sort_exprs: make_event_time_lex_ordering(asc_nl),
            leading_field_id: ORDERED_WALK_EVENT_TIME_FIELD_ID,
            leading_opts: asc_nl,
            sql: "SELECT event_time, tie_key, row_id, payload FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC, row_id ASC LIMIT 4 OFFSET 2",
            expected_decisions: vec![
                ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::InexactStatistics),
                ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingSortMetadata),
            ],
            expect_pruning: false,
        },
    )
    .await;

    // Wrong-field SQL decline: parts are sorted by `event_time` (7101) while
    // query orders by `tie_key` (7102).
    let wrong_field_order = LexOrdering::new(vec![
        PhysicalSortExpr::new(Arc::new(Column::new("tie_key", 1)), asc_nl),
        PhysicalSortExpr::new(Arc::new(Column::new("row_id", 2)), asc_nl),
    ])
    .expect("wrong-field lex ordering");
    assert_ordered_walk_case_parity(
        &single_ctx,
        fsc_sorted,
        vs,
        scan_schema,
        OrderedWalkCaseSpec {
            sort_exprs: wrong_field_order,
            leading_field_id: ORDERED_WALK_TIE_KEY_FIELD_ID,
            leading_opts: asc_nl,
            sql: "SELECT event_time, tie_key, row_id, payload FROM t ORDER BY tie_key ASC NULLS LAST, row_id ASC LIMIT 4 OFFSET 2",
            expected_decisions: vec![
                ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::SortKeyMismatch),
                ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::SortKeyMismatch),
            ],
            expect_pruning: false,
        },
    )
    .await;

    // Unsupported-type SQL decline (`Decimal128(10, 2)`).
    assert_unsupported_sort_type_sql_decline().await;
}
