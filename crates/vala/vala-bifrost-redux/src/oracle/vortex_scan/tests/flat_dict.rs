/// Builds a two-slice front-coded dictionary Vortex test file whose string
/// columns (`cat_a`, `cat_b`) carry `nullable` Arrow schema nullability
/// with all-valid dictionary entries.
async fn build_front_coded_test_file(nullable: bool) -> (Arc<Schema>, Bytes) {
    use crate::tables::fields::PARQUET_FIELD_ID;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    let field_with_id = |name: &str, dt: DataType, is_nullable: bool, id: i32| {
        Field::new(name, dt, is_nullable).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_string(),
        )]))
    };
    let schema = Arc::new(Schema::new(vec![
        field_with_id("cat_a", DataType::Utf8, nullable, 501),
        field_with_id("cat_b", DataType::Utf8, nullable, 502),
        field_with_id("val", DataType::Int64, false, 503),
    ]));
    let make_batch = |offset: usize, len: usize| {
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(
                    (0..len)
                        .map(|i| {
                            format!(
                                "alpha-cat-{:02}-long-prefix-for-front-code",
                                (i + offset) % 16
                            )
                        })
                        .collect::<Vec<_>>(),
                )),
                Arc::new(StringArray::from(
                    (0..len)
                        .map(|i| {
                            format!(
                                "beta-dept-{:02}-long-prefix-for-front-code",
                                (i + offset) % 8
                            )
                        })
                        .collect::<Vec<_>>(),
                )),
                Arc::new(Int64Array::from(
                    (0..len)
                        .map(|i| i64::try_from(i + offset).expect("offset fits i64"))
                        .collect::<Vec<_>>(),
                )),
            ],
        )
        .expect("batch")
    };

    let storage = storage_schema(&schema);
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let strategy = WriteStrategyBuilder::from_session(&session)
        .with_row_block_size(8_192)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(8_192)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: 8_192,
            },
            probe_len: 8_192,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(8_192),
            sort_values: true,
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(&session)
                .with_compact()
                .exclude_zstd(),
        )
        .build();
    let batches = [make_batch(0, 8_192), make_batch(8_192, 8_192)];
    let mut dtype_opt = None;
    let mut v_batches = Vec::with_capacity(2);
    for b in batches {
        let arr = session
            .arrow()
            .from_arrow_record_batch(b, &storage)
            .expect("arrow to vortex");
        if dtype_opt.is_none() {
            dtype_opt = Some(arr.dtype().clone());
        }
        v_batches.push(arr);
    }
    let mut sink = Vec::new();
    let mut writer = session
        .write_options()
        .include_nested_statistics()
        .with_strategy(strategy)
        .writer(&mut sink, dtype_opt.expect("dtype"));
    for arr in v_batches {
        writer.push(arr).await.expect("push batch");
    }
    let seal = crate::vortex::VortexSeal::new(
        &schema,
        "test-r3-front-coded".to_owned(),
        *FIXTURE_TENANT,
        None,
    );
    let _ = writer
        .finish_with_metadata(seal.segments().expect("seal segments"))
        .await
        .expect("finish");
    (schema, Bytes::from(sink))
}

/// Executes `sql` against a single sealed Vortex file in `warehouse` for
/// `tenant` using the production physical optimizer and fused Vortex
/// scan/aggregate plan, returning the raw [`DataFusionResult`] so callers
/// can assert both success and typed memory refusal.
async fn run_front_coded_test_sql_result(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: Arc<Schema>,
    path_str: String,
    size: usize,
    sql: String,
    pool: Arc<RecordingMemoryPool>,
) -> DataFusionResult<Vec<RecordBatch>> {
    use datafusion::common::tree_node::{Transformed, TreeNode as _};
    use datafusion::physical_optimizer::PhysicalOptimizerRule as _;

    let df_ctx = datafusion::prelude::SessionContext::new();
    df_ctx
        .register_table(
            "t",
            Arc::new(
                datafusion::datasource::MemTable::try_new(Arc::clone(&schema), vec![Vec::new()])
                    .expect("memtable"),
            ),
        )
        .expect("register");
    let opts = crate::resources::OracleSessionShape::for_test().config_options();
    let source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        tenant,
        &schema,
        true,
        None,
    );
    let base_scan = super::super::exec::hot_file_scan(
        source,
        vec![super::super::exec::HotFileSource {
            location: path_str,
            size_bytes: size,
            row_count: Some(16_384),
            event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                crate::catalog::event_time::EventTimeBoundsDefect::Missing,
            ),
        }],
        &HotObjects::Warehouse(warehouse),
        &schema,
        None,
        &Arc::new(opts.clone()),
        None,
    )
    .expect("base scan");
    let swapped = df_ctx
        .sql(&sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan")
        .transform_up(|node| {
            if !node.children().is_empty() {
                return Ok(Transformed::no(node));
            }
            let cols = node
                .schema()
                .fields()
                .iter()
                .map(|f| {
                    let idx = schema.index_of(f.name()).expect("col");
                    datafusion::physical_expr::projection::ProjectionExpr::new(
                        Arc::new(datafusion::physical_expr::expressions::Column::new(
                            f.name(),
                            idx,
                        )),
                        f.name(),
                    )
                })
                .collect::<Vec<_>>();
            Ok(Transformed::yes(Arc::new(
                datafusion::physical_plan::projection::ProjectionExec::try_new(
                    cols,
                    Arc::clone(&base_scan),
                )?,
            )))
        })
        .expect("swap")
        .data;
    let filtered = datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new()
        .optimize(swapped, &opts)
        .expect("filter pushdown");
    let projected = datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
        .optimize(filtered, &opts)
        .expect("projection pushdown");
    let fused = super::super::vortex_engine::planner::fuse_vortex_plans(projected);
    let grant = super::super::bindings::OracleExecutionGrant::for_test(
        crate::oracle::QueryClass::Analytical,
    );
    bind_plan_attempt_context(
        fused.as_ref(),
        Some(grant.cancellation.clone()),
        Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
    );
    let task_ctx = super::super::bindings::bind_test_session(
        datafusion::prelude::SessionConfig::new(),
        pool,
        grant,
    );
    datafusion::physical_plan::collect(fused, task_ctx).await
}

/// Executes `sql` against a single sealed Vortex file in `warehouse` using
/// the production physical optimizer and fused Vortex scan/aggregate plan.
async fn run_front_coded_test_sql(
    warehouse: Arc<BifrostIcebergStorage>,
    schema: Arc<Schema>,
    path_str: String,
    size: usize,
    sql: String,
    pool: Arc<RecordingMemoryPool>,
) -> Vec<RecordBatch> {
    run_front_coded_test_sql_result(
        warehouse,
        *FIXTURE_TENANT,
        schema,
        path_str,
        size,
        sql,
        pool,
    )
    .await
    .expect("collect query")
}

/// Extracts sorted `(cat_a, count, sum_len)` rows from grouped front-coded
/// test query batches.
fn extract_front_coded_group_rows(batches: &[RecordBatch]) -> Vec<(String, i64, i64)> {
    let mut rows = Vec::new();
    for b in batches {
        let cats = b
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("cat_a utf8");
        let c1 = arrow::compute::cast(b.column(1), &DataType::Int64).expect("c1 i64");
        let c2 = arrow::compute::cast(b.column(2), &DataType::Int64).expect("c2 i64");
        let c1 = c1.as_any().downcast_ref::<Int64Array>().expect("c1");
        let c2 = c2.as_any().downcast_ref::<Int64Array>().expect("c2");
        for i in 0..b.num_rows() {
            rows.push((cats.value(i).to_owned(), c1.value(i), c2.value(i)));
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

/// Encodes `values` into Vortex's front-coded UTF-8 wire representation
/// (32-entry restart blocks, 1-byte `< 127` prefix or `[127][decimal][0x1F]`
/// extended prefix) for direct `FrontCodedDictCache` boundary tests.
fn encode_front_coded_test_utf8(values: &[Option<&str>]) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

    let mut encoded: Vec<Option<String>> = Vec::with_capacity(values.len());
    let mut prev: Option<&str> = None;
    for (idx, val) in values.iter().enumerate() {
        let Some(cur) = val else {
            encoded.push(None);
            prev = None;
            continue;
        };
        if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            encoded.push(Some((*cur).to_owned()));
        } else if let Some(p) = prev {
            let mut shared = p
                .bytes()
                .zip(cur.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            while shared > 0 && !cur.is_char_boundary(shared) {
                shared -= 1;
            }
            let mut buf = Vec::new();
            if shared < 127 {
                buf.push(u8::try_from(shared).expect("fits u8"));
            } else {
                buf.push(127_u8);
                buf.extend_from_slice(shared.to_string().as_bytes());
                buf.push(0x1F_u8);
            }
            buf.extend_from_slice(&cur.as_bytes()[shared..]);
            encoded.push(Some(String::from_utf8(buf).expect("valid utf8")));
        } else {
            let mut buf = Vec::with_capacity(cur.len() + 1);
            buf.push(0_u8);
            buf.extend_from_slice(cur.as_bytes());
            encoded.push(Some(String::from_utf8(buf).expect("valid utf8")));
        }
        prev = Some(cur);
    }
    if values.iter().all(Option::is_some) {
        VarBinViewArray::from_iter_str(encoded.iter().map(|s| s.as_deref().expect("some")))
            .into_array()
    } else {
        VarBinViewArray::from_iter_nullable_str(encoded.iter().map(Option::as_deref)).into_array()
    }
}

/// R3 proof for FIND-R12-03: real current-edition front-coded dictionary
/// files with two fields and two slices admit expanded offsets + payload
/// bytes into `ImmutableFileCache::flat_dicts` before build and reuse that
/// single `FlatDict` across code lookup, pushed predicate, and length
/// consumers without rebuilding `VarBinViewArray::from_iter_str` copies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r3_real_front_coded_dictionary_reuses_flat_dict() {
    let (schema, file_bytes) = build_front_coded_test_file(false).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable file cache");
    let path = Path::from("tenant/r3_front_coded_2x2.vortex");
    warehouse
        .storage()
        .objects()
        .put(&path, file_bytes.clone().into())
        .await
        .expect("put file");

    // Helper running real DataFusion queries (predicate pushdown + VortexAggregateExec lookup + ByteLength).
    let run_sql = |sql: String, pool: Arc<RecordingMemoryPool>| {
        run_front_coded_test_sql(
            Arc::clone(&warehouse),
            Arc::clone(&schema),
            path.to_string(),
            file_bytes.len(),
            sql,
            pool,
        )
    };

    // 1. Cold query exercising pushed predicate on `cat_b` AND code lookup + `octet_length(cat_a)`.
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
    let q1_batches = run_sql(
        "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
         WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
            .to_owned(),
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await;
    let q1_rows = extract_front_coded_group_rows(&q1_batches);
    assert_eq!(
        q1_rows,
        vec![
            (
                "alpha-cat-03-long-prefix-for-front-code".to_owned(),
                1_024,
                39_936
            ),
            (
                "alpha-cat-11-long-prefix-for-front-code".to_owned(),
                1_024,
                39_936
            ),
        ]
    );
    assert_eq!(
        warehouse
            .storage()
            .decoded_onpair_cache()
            .expect("onpair cache")
            .total_bytes(),
        0,
        "front-coded FlatDict scans must not populate duplicate legacy VarBinView cache"
    );
    let dict_stats_after_q1 = file_cache.stats()[2];
    assert!(
        dict_stats_after_q1.misses >= 4,
        "2 fields x 2 front-coded slices must admit 4 FlatDict entries (stats={dict_stats_after_q1:?})"
    );
    let (flat_resident_bytes, _) = file_cache.flat_dicts_accounted_bytes();
    assert!(
        flat_resident_bytes > 0,
        "FlatDict entries must retain expanded offsets + payload charge"
    );

    // 2. Second query with cleared RangeCache must hit `ImmutableFileCache::flat_dicts`
    //    without eager re-decode or extra misses.
    let hits_before_q2 = dict_stats_after_q1.hits;
    let misses_before_q2 = dict_stats_after_q1.misses;
    warehouse
        .storage()
        .data_cache()
        .expect("data cache")
        .clear_for_test();
    let q2_batches = run_sql(
        "SELECT cat_a, SUM(octet_length(cat_a)), SUM(octet_length(cat_b)) FROM t \
         WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
            .to_owned(),
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await;
    assert_eq!(
        extract_front_coded_group_rows(&q2_batches),
        vec![
            (
                "alpha-cat-03-long-prefix-for-front-code".to_owned(),
                39_936,
                39_936
            ),
            (
                "alpha-cat-11-long-prefix-for-front-code".to_owned(),
                39_936,
                39_936
            ),
        ]
    );
    assert_eq!(
        warehouse
            .storage()
            .decoded_onpair_cache()
            .expect("onpair cache")
            .total_bytes(),
        0,
        "repeat front-coded FlatDict query must keep legacy DecodedOnPairCache empty"
    );
    let dict_stats_after_q2 = file_cache.stats()[2];
    assert!(
        dict_stats_after_q2.hits > hits_before_q2,
        "second query must hit retained FlatDicts in ImmutableFileCache: {dict_stats_after_q2:?}"
    );
    assert_eq!(
        dict_stats_after_q2.misses, misses_before_q2,
        "second query must not decode or rebuild a second FlatDict"
    );

    // 3. Expanded payload + offsets must be reserved (`in_flight_bytes > 0`) before build.
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
    let dict_pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_flat_dict_pause(Some(Arc::clone(&dict_pause)));
    let leader = tokio::spawn(run_sql(
        "SELECT cat_a, COUNT(*) FROM t GROUP BY cat_a".to_owned(),
        RecordingMemoryPool::new(64 * 1024 * 1024),
    ));
    dict_pause.wait_leader_entered().await;
    let (_, dict_in_flight) = file_cache.flat_dicts_accounted_bytes();
    assert!(
        dict_in_flight > 0,
        "FlatDict expanded offsets + payload must be reserved in-flight before decoding"
    );
    dict_pause.release();
    file_cache.set_flat_dict_pause(None);
    let leader_rows: usize = leader
        .await
        .expect("join")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    assert_eq!(leader_rows, 16);

    // 4. Two-tenant isolation with SAME object key and DIFFERENT dictionary contents.
    let other_tenant = DataTenantId::new_v7();
    assert!(
        file_cache
            .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
                tenant_id: other_tenant,
                object: ObjectIdentity::from_path(path.as_ref(), None),
                col_id: 501,
                dict_slice_id: 0,
            })
            .is_none()
    );
    {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::VarBinViewArray;
        use vortex::layout::layouts::dict::FrontCodedDictCache as _;

        let make_tagged_fc_values =
            |tenant: DataTenantId, prefix: &str, seg_id: u32| -> vortex::array::ArrayRef {
                let strs: Vec<String> = (0..16)
                    .map(|i| format!("{prefix}-{i:02}-long-prefix-for-front-code"))
                    .collect();
                let refs: Vec<Option<&str>> = strs.iter().map(|s| Some(s.as_str())).collect();
                let mut ctx = oracle_vortex_session().create_execution_ctx();
                let fc = encode_front_coded_test_utf8(&refs);
                let vbv = fc.execute::<VarBinViewArray>(&mut ctx).expect("vbv");
                let views_buf = SegmentExternalOwner::tag_buffer(
                    vbv.views_handle().to_host_sync(),
                    SegmentIdentity {
                        tenant_id: tenant,
                        object: ObjectIdentity::from_path(path.as_ref(), None),
                        segment_id: seg_id,
                    },
                    *blake3::hash(path.as_ref().as_bytes()).as_bytes(),
                );
                VarBinViewArray::new_handle(
                    BufferHandle::new_host(views_buf),
                    Arc::from(vbv.data_buffers().to_vec()),
                    vbv.dtype().clone(),
                    vbv.validity().expect("validity").clone(),
                )
                .into_array()
            };
        let slice_map = Arc::new(RwLock::new(HashMap::from([(
            (ObjectIdentity::from_path(path.as_ref(), None), 901_u32),
            (501_u32, 0_u32),
        )])));
        let fc_cache = FrontCodedDictCache::new(
            Arc::clone(file_cache),
            VortexAttemptContext::new(),
            slice_map,
        );
        let tenant_b_vals = make_tagged_fc_values(other_tenant, "gamma-tenant-b", 901);
        let mut exec_ctx = oracle_vortex_session().create_execution_ctx();
        let decoded_b = fc_cache
            .decode_front_coded(tenant_b_vals, &mut exec_ctx)
            .expect("decode tenant B same object key");
        let entry_a = file_cache
            .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
                tenant_id: *FIXTURE_TENANT,
                object: ObjectIdentity::from_path(path.as_ref(), None),
                col_id: 501,
                dict_slice_id: 0,
            })
            .expect("tenant A FlatDict still resident");
        let entry_b = file_cache
            .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
                tenant_id: other_tenant,
                object: ObjectIdentity::from_path(path.as_ref(), None),
                col_id: 501,
                dict_slice_id: 0,
            })
            .expect("tenant B FlatDict admitted under same object key");
        assert!(
            !Arc::ptr_eq(&entry_a, &entry_b),
            "two tenants reading the same object key must retain distinct FlatDict entries"
        );
        let arrow_b = decoded_b
            .execute_arrow(
                Some(&Field::new("cat_a", DataType::Utf8, false)),
                &mut exec_ctx,
            )
            .expect("arrow b");
        let str_b = arrow_b
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8 b");
        assert_eq!(
            str_b.value(0),
            "gamma-tenant-b-00-long-prefix-for-front-code"
        );
        assert_eq!(
            entry_a.value().get_bytes(0),
            Some(b"alpha-cat-00-long-prefix-for-front-code".as_slice())
        );
    }

    // 5. R4 FIND-R12-03: Namespace refusal (`flat_dicts` ceiling = 0) with
    //    constrained execution pool (< expanded payload + offsets) MUST refuse
    //    BEFORE expansion starts (zero `flat_dict_builds`, zero retained bytes,
    //    no late charge masking) across both sync and async cache routes and SQL.
    file_cache.set_flat_dicts_cap_for_test(Some(0));
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
    let builds_before_sql_refusal = file_cache.dict_hot_path_stats().flat_dict_builds;
    let fallbacks_before_sql_refusal = file_cache.dict_hot_path_stats().legacy_dict_fallbacks;
    let tight_sql_pool = RecordingMemoryPool::new(128);
    let refused_sql_err = run_front_coded_test_sql_result(
        Arc::clone(&warehouse),
        *FIXTURE_TENANT,
        Arc::clone(&schema),
        path.to_string(),
        file_bytes.len(),
        "SELECT cat_a, COUNT(*) FROM t WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a".to_owned(),
        Arc::clone(&tight_sql_pool),
    )
    .await
    .expect_err("SQL under flat_dicts refusal + constrained execution pool must fail");
    assert!(
        refused_sql_err
            .to_string()
            .contains("query memory pool exhausted")
            || refused_sql_err.to_string().contains("memory")
            || refused_sql_err.to_string().contains("Memory"),
        "expected typed memory refusal on front-coded SQL, got: {refused_sql_err}"
    );
    assert_eq!(
        file_cache.dict_hot_path_stats().flat_dict_builds,
        builds_before_sql_refusal,
        "refused front-coded SQL must NOT start FlatDict expansion before execution admission"
    );
    assert_eq!(
        file_cache.dict_hot_path_stats().legacy_dict_fallbacks,
        fallbacks_before_sql_refusal,
        "refused front-coded SQL must NOT fall back to uncharged default decode"
    );
    assert_eq!(file_cache.flat_dicts_accounted_bytes(), (0, 0));

    // Direct sync & async FrontCodedDictCache refusal routes + nullable default fallback control.
    {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::VarBinViewArray;
        use vortex::layout::layouts::dict::FrontCodedDictCache as _;

        let session = oracle_vortex_session();
        let mut exec_ctx = session.create_execution_ctx();
        let raw_strs: Vec<String> = (0..32)
            .map(|i| format!("refusal-cat-{i:02}-long-prefix-for-front-code"))
            .collect();
        let raw_refs: Vec<Option<&str>> = raw_strs.iter().map(|s| Some(s.as_str())).collect();
        let fc_raw = encode_front_coded_test_utf8(&raw_refs);
        let vbv = fc_raw
            .execute::<VarBinViewArray>(&mut exec_ctx)
            .expect("vbv");
        let views_tagged = SegmentExternalOwner::tag_buffer(
            vbv.views_handle().to_host_sync(),
            SegmentIdentity {
                tenant_id: *FIXTURE_TENANT,
                object: ObjectIdentity::from_path("tenant/r4_direct_refusal.vortex", None),
                segment_id: 77,
            },
            *blake3::hash(b"tenant/r4_direct_refusal.vortex").as_bytes(),
        );
        let tagged_fc = VarBinViewArray::new_handle(
            BufferHandle::new_host(views_tagged),
            Arc::from(vbv.data_buffers().to_vec()),
            vbv.dtype().clone(),
            vbv.validity().expect("validity").clone(),
        )
        .into_array();

        let tight_pool = RecordingMemoryPool::new(128);
        let tight_attempt = VortexAttemptContext::new();
        tight_attempt.bind(
            None,
            Some(Arc::clone(&tight_pool)
                as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        );
        let fc_cache = FrontCodedDictCache::new(
            Arc::clone(file_cache),
            Arc::clone(&tight_attempt),
            Arc::new(RwLock::new(HashMap::new())),
        );

        let builds_before = file_cache.dict_hot_path_stats().flat_dict_builds;
        let sync_err = fc_cache
            .decode_front_coded(tagged_fc.clone(), &mut exec_ctx)
            .expect_err("sync decode_front_coded must refuse under constrained execution pool");
        assert!(
            sync_err.to_string().contains("query memory pool exhausted"),
            "expected sync memory refusal, got: {sync_err}"
        );
        assert_eq!(
            file_cache.dict_hot_path_stats().flat_dict_builds,
            builds_before,
            "sync decode_front_coded refusal must not start expansion"
        );
        assert_eq!(tight_pool.reserved(), 0);

        let async_err = fc_cache
            .decode_front_coded_async(tagged_fc.clone(), &session)
            .await
            .expect_err(
                "async decode_front_coded_async must refuse under constrained execution pool",
            );
        assert!(
            async_err
                .to_string()
                .contains("query memory pool exhausted"),
            "expected async memory refusal, got: {async_err}"
        );
        assert_eq!(
            file_cache.dict_hot_path_stats().flat_dict_builds,
            builds_before,
            "async decode_front_coded_async refusal must not start expansion"
        );
        assert_eq!(tight_pool.reserved(), 0);

        // Nullable dictionary control (default fallback): constrained pool must refuse BEFORE decoding.
        let nullable_strs: Vec<Option<String>> = (0..32)
            .map(|i| {
                if i == 0 {
                    None
                } else {
                    Some(format!("nullable-cat-{i:02}-long-prefix-for-front-code"))
                }
            })
            .collect();
        let nullable_refs: Vec<Option<&str>> = nullable_strs.iter().map(Option::as_deref).collect();
        let nullable_fc = encode_front_coded_test_utf8(&nullable_refs);
        let fallback_err = fc_cache
            .decode_front_coded(nullable_fc.clone(), &mut exec_ctx)
            .expect_err("nullable default fallback must refuse under constrained pool");
        assert!(
            fallback_err
                .to_string()
                .contains("query memory pool exhausted"),
            "expected memory refusal on nullable fallback, got: {fallback_err}"
        );
        assert_eq!(tight_pool.reserved(), 0);

        // Sufficient execution capacity (still cap = 0): succeeds, charges execution
        // pool throughout live borrow, and releases on drop.
        let ample_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        let ample_attempt = VortexAttemptContext::new();
        ample_attempt.bind(
            None,
            Some(Arc::clone(&ample_pool)
                as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        );
        let ample_fc_cache = FrontCodedDictCache::new(
            Arc::clone(file_cache),
            Arc::clone(&ample_attempt),
            Arc::new(RwLock::new(HashMap::new())),
        );
        let borrowed_dict = ample_fc_cache
            .decode_front_coded_async(tagged_fc, &session)
            .await
            .expect("ample execution pool succeeds on namespace refusal");
        assert!(
            ample_pool.reserved() > 0,
            "uncached FlatDict borrow must hold execution pool charge while live"
        );
        drop(borrowed_dict);
        assert_eq!(
            ample_pool.reserved(),
            0,
            "dropping uncached FlatDict borrow must release execution pool charge"
        );
        let borrowed_nullable = ample_fc_cache
            .decode_front_coded(nullable_fc, &mut exec_ctx)
            .expect("ample pool decodes nullable fallback");
        assert!(
            ample_pool.reserved() > 0,
            "nullable fallback must hold execution charge while live"
        );
        drop(borrowed_nullable);
        assert_eq!(ample_pool.reserved(), 0);
    }

    // With sufficient execution capacity (cap = 0): exact code/value, LIKE, and length results.
    let refusal_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
    let refused_batches = run_sql(
        "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
         WHERE cat_b LIKE 'beta-dept-03%' GROUP BY cat_a"
            .to_owned(),
        Arc::clone(&refusal_pool),
    )
    .await;
    file_cache.set_flat_dicts_cap_for_test(None);
    assert_eq!(
        extract_front_coded_group_rows(&refused_batches),
        vec![
            (
                "alpha-cat-03-long-prefix-for-front-code".to_owned(),
                1_024,
                39_936
            ),
            (
                "alpha-cat-11-long-prefix-for-front-code".to_owned(),
                1_024,
                39_936
            ),
        ]
    );
    assert!(
        refusal_pool.peak() > 0,
        "FlatDict namespace refusal must charge decoded dictionary bytes to query MemoryPool"
    );
    // Aggregate emission attaches its charge to the Arrow buffers. Clones
    // retain the same allocation after the original result is dropped.
    let output_bytes = refusal_pool.reserved();
    assert!(
        output_bytes > 0,
        "returned aggregate buffers must stay charged"
    );
    let aliases = refused_batches.clone();
    drop(refused_batches);
    assert_eq!(refusal_pool.reserved(), output_bytes);
    drop(aliases);
    assert_eq!(refusal_pool.reserved(), 0);

    // 6. R4 FIND-R12-03: Separate admitted-path case with an actual compressed values
    //    leaf with long shared prefixes so expanded bytes (>130 KiB) far exceed the
    //    naive `values.nbytes() * 2` / `n * 16` estimate (~4 KiB).
    {
        use vortex::compressor::BtrBlocksCompressorBuilder;
        use vortex::layout::layouts::dict::FrontCodedDictCache as _;

        let session = oracle_vortex_session();
        let mut exec_ctx = session.create_execution_ctx();
        let shared_prefix = "p".repeat(512);
        let long_strs: Vec<String> = (0..256)
            .map(|i| format!("{shared_prefix}-item-{i:04}"))
            .collect();
        let expected_expanded_payload: usize = long_strs.iter().map(String::len).sum();
        let expected_expanded_total =
            expected_expanded_payload + (257 * std::mem::size_of::<u32>());
        assert!(expected_expanded_total > 130_000);
        let long_refs: Vec<Option<&str>> = long_strs.iter().map(|s| Some(s.as_str())).collect();
        let fc_long = encode_front_coded_test_utf8(&long_refs);
        // Compress the front-coded values leaf so `values.as_opt::<VarBinView>()` is None
        // and compressed `nbytes()` is tiny compared to `expected_expanded_total`.
        let compressed_leaf = BtrBlocksCompressorBuilder::from_session(&session)
            .build()
            .compress(&fc_long, &mut exec_ctx)
            .expect("compress front-coded values leaf");
        assert!(
            compressed_leaf
                .as_opt::<vortex::array::arrays::VarBinView>()
                .is_none(),
            "compressed values leaf must not already be canonical VarBinView"
        );
        assert!(
            usize::try_from(compressed_leaf.nbytes()).unwrap_or(usize::MAX) * 2
                < expected_expanded_total / 4,
            "compressed leaf estimate must be far below expanded bytes"
        );
        // Wrap compressed leaf buffers with a real SegmentIdentity via Zstd/raw buffer tag:
        // write a 1-column sealed Vortex file or tag the compressed leaf buffer directly.
        let leaf_obj = ObjectIdentity::from_path("tenant/r4_compressed_long_prefix.vortex", None);
        let tagged_compressed = {
            use futures_util::TryStreamExt as _;
            use vortex::file::WriteOptionsSessionExt as _;
            let mut buf = Vec::new();
            session
                .write_options()
                .write(&mut buf, compressed_leaf.clone().to_array_stream())
                .await
                .expect("serialize compressed leaf");
            let tagged_buf = SegmentExternalOwner::tag_buffer(
                ByteBuffer::from(buf),
                SegmentIdentity {
                    tenant_id: *FIXTURE_TENANT,
                    object: leaf_obj,
                    segment_id: 55,
                },
                *blake3::hash(b"tenant/r4_compressed_long_prefix.vortex").as_bytes(),
            );
            let opened_leaf = session
                .open_options()
                .open_buffer(tagged_buf)
                .expect("open tagged compressed leaf");
            let mut stream = opened_leaf
                .scan()
                .expect("scan")
                .into_array_stream()
                .expect("stream");
            stream.try_next().await.expect("next").expect("chunk")
        };
        assert!(
            extract_segment_identity_from_array(&tagged_compressed).is_some(),
            "compressed values leaf must carry SegmentIdentity"
        );

        // (a) Tight shard cap (16 KiB) + tight execution pool (16 KiB): bigger than naive
        //     estimate (~4 KiB) but smaller than exact expanded (~134 KiB) -> MUST refuse
        //     BEFORE expanding (`flat_dict_builds` unchanged).
        file_cache.set_flat_dicts_cap_for_test(Some(16 * 1024));
        let tight_pool = RecordingMemoryPool::new(16 * 1024);
        let tight_attempt = VortexAttemptContext::new();
        tight_attempt.bind(
            None,
            Some(Arc::clone(&tight_pool)
                as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        );
        let fc_cache_tight = FrontCodedDictCache::new(
            Arc::clone(file_cache),
            Arc::clone(&tight_attempt),
            Arc::new(RwLock::new(HashMap::new())),
        );
        let builds_before = file_cache.dict_hot_path_stats().flat_dict_builds;
        let err = fc_cache_tight
            .decode_front_coded(tagged_compressed.clone(), &mut exec_ctx)
            .expect_err("compressed long-prefix leaf exceeding tight cap+pool must refuse");
        assert!(
            err.to_string().contains("query memory pool exhausted"),
            "expected memory refusal before exact expanded allocation, got: {err}"
        );
        assert_eq!(
            file_cache.dict_hot_path_stats().flat_dict_builds,
            builds_before,
            "compressed long-prefix refusal must not start expansion"
        );
        file_cache.set_flat_dicts_cap_for_test(None);

        // (b) Admitted path with TestFlightPause: witness in_flight reservation covers
        //     exact expanded payload + offsets (>= expected_expanded_total) BEFORE expansion.
        let lp_pause = crate::storage::file_cache::TestFlightPause::new();
        file_cache.set_flat_dict_pause(Some(Arc::clone(&lp_pause)));
        let ample_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        let ample_attempt = VortexAttemptContext::new();
        ample_attempt.bind(
            None,
            Some(Arc::clone(&ample_pool)
                as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        );
        let fc_cache_ample = Arc::new(FrontCodedDictCache::new(
            Arc::clone(file_cache),
            Arc::clone(&ample_attempt),
            Arc::new(RwLock::new(HashMap::new())),
        ));
        let lp_task = tokio::spawn({
            let cache = Arc::clone(&fc_cache_ample);
            let arr = tagged_compressed.clone();
            let sess = session.clone();
            async move { cache.decode_front_coded_async(arr, &sess).await }
        });
        lp_pause.wait_leader_entered().await;
        let (_, in_flight_lp) = file_cache.flat_dicts_accounted_bytes();
        assert!(
            in_flight_lp >= expected_expanded_total,
            "compressed long-prefix leaf must reserve exact expanded bytes ({expected_expanded_total}) before expansion (observed in_flight={in_flight_lp})"
        );
        lp_pause.release();
        file_cache.set_flat_dict_pause(None);
        let lp_decoded = lp_task.await.expect("lp join").expect("lp decode succeeds");
        let lp_arrow = lp_decoded
            .execute_arrow(Some(&Field::new("s", DataType::Utf8, false)), &mut exec_ctx)
            .expect("lp arrow");
        let lp_str = lp_arrow
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("lp utf8");
        assert_eq!(lp_str.len(), 256);
        assert_eq!(lp_str.value(0), long_strs[0]);
        assert_eq!(lp_str.value(255), long_strs[255]);
    }

    // 7. R4 FIND-R12-03: Generic dictionary SQL expression under normal physical
    //    `Utf8View` schema must charge newly allocated Arrow `BinaryView` descriptors
    //    (`n * 16` bytes) before materialization and while retained, share that charge
    //    on repeated use, and keep `FlatDict` payload+offsets charged once at its owner.
    {
        let view_schema = Arc::new(Schema::new(vec![
            Field::new("cat_a", DataType::Utf8View, false)
                .with_metadata(schema.field(0).metadata().clone()),
            Field::new("cat_b", DataType::Utf8View, false)
                .with_metadata(schema.field(1).metadata().clone()),
            schema.field(2).clone(),
        ]));
        let view_sql_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        let view_batches = run_front_coded_test_sql_result(
            Arc::clone(&warehouse),
            *FIXTURE_TENANT,
            Arc::clone(&view_schema),
            path.to_string(),
            file_bytes.len(),
            "SELECT upper(cat_a) AS up_cat, COUNT(*) FROM t \
             WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY upper(cat_a)"
                .to_owned(),
            Arc::clone(&view_sql_pool),
        )
        .await
        .expect("generic dict SQL under Utf8View schema succeeds");
        let mut up_rows: Vec<(String, i64)> = Vec::new();
        for b in &view_batches {
            let col_str = arrow::compute::cast(b.column(0), &DataType::Utf8).expect("utf8");
            let strs = col_str.as_any().downcast_ref::<StringArray>().expect("str");
            let cnt = arrow::compute::cast(b.column(1), &DataType::Int64).expect("i64");
            let cnts = cnt.as_any().downcast_ref::<Int64Array>().expect("cnt");
            for i in 0..b.num_rows() {
                up_rows.push((strs.value(i).to_owned(), cnts.value(i)));
            }
        }
        up_rows.sort();
        assert_eq!(
            up_rows,
            vec![
                ("ALPHA-CAT-03-LONG-PREFIX-FOR-FRONT-CODE".to_owned(), 1_024),
                ("ALPHA-CAT-11-LONG-PREFIX-FOR-FRONT-CODE".to_owned(), 1_024),
            ]
        );

        // Directly observe `DictEvalCache` + `SharedDictEvalRegistry` view-descriptor
        // charging for `Utf8View` over a retained `FlatDict` through the production
        // `materialize_computed_cols` entry point: descriptor bytes (`n * 16`) must
        // be charged separately from `FlatDict` payload+offsets, shared on repeat use,
        // and released on clear.
        let retained_entry = file_cache
            .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
                tenant_id: *FIXTURE_TENANT,
                object: ObjectIdentity::from_path(path.as_ref(), None),
                col_id: 501,
                dict_slice_id: 0,
            })
            .expect("cached FlatDict entry");
        let dict_len = retained_entry.value().len();
        let expected_descriptor_bytes = dict_len * std::mem::size_of::<u128>();
        let flat_dict_retained = retained_entry.retained_bytes();
        let source_values = varbin_array_from_retained_flat_dict(
            RetainedFlatDict::Cached(retained_entry),
            vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::NonNullable),
        );
        let input_field = Arc::new(Field::new("cat_a", DataType::Utf8View, false));
        let input_schema = Arc::new(Schema::new(vec![input_field.as_ref().clone()]));
        // Two distinct generic expressions on the same `source_values` share the
        // single decoded `Utf8View` Arrow input allocation.
        let upper_udf = datafusion::functions::string::upper();
        let lower_udf = datafusion::functions::string::lower();
        let col_expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(
            datafusion::physical_expr::expressions::Column::new("cat_a", 0),
        );
        let out_field1 = Arc::new(Field::new("c1", DataType::Utf8View, false));
        let out_field2 = Arc::new(Field::new("c2", DataType::Utf8View, false));
        let expr1: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
            Arc::new(datafusion::physical_expr::ScalarFunctionExpr::new(
                "upper",
                upper_udf,
                vec![Arc::clone(&col_expr)],
                Arc::clone(&out_field1),
                Arc::new(datafusion::config::ConfigOptions::default()),
            ));
        let expr2: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
            Arc::new(datafusion::physical_expr::ScalarFunctionExpr::new(
                "lower",
                lower_udf,
                vec![col_expr],
                Arc::clone(&out_field2),
                Arc::new(datafusion::config::ConfigOptions::default()),
            ));
        let spec1 = super::super::vortex_engine::dict_eval::ComputedColSpec::new(
            expr1,
            vec![0],
            Arc::clone(&input_schema),
            out_field1,
        );
        let spec2 = super::super::vortex_engine::dict_eval::ComputedColSpec::new(
            expr2,
            vec![0],
            Arc::clone(&input_schema),
            out_field2,
        );
        let dict_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        let dict_pool_dyn: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
            Arc::clone(&dict_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>;
        let shared_eval =
            super::super::vortex_engine::dict_eval::SharedDictEvalRegistry::new(&dict_pool_dyn);
        let mut eval_cache = super::super::vortex_engine::dict_eval::DictEvalCache::default();
        let session = oracle_vortex_session();
        let mut exec_ctx = session.create_execution_ctx();
        let codes_arr = vortex::array::arrays::PrimitiveArray::from_iter(
            (0..128_u32).map(|i| i % u32::try_from(dict_len).expect("u32")),
        );
        let mut seg1 = super::super::vortex_engine::vector::DecodedSegment {
            len: 128,
            columns: vec![super::super::vortex_engine::vector::VortexColumn::Dict {
                codes: super::super::vortex_engine::vector::DictCodes::Primitive(codes_arr.clone()),
                codes_validity: vortex::mask::Mask::new_true(128),
                values: source_values.clone(),
                compacted: None,
                offset: 0,
                len: 128,
            }],
        };
        let mut dctx = super::super::vortex_engine::dict_eval::DictEvalCtx {
            cache: &mut eval_cache,
            shared_eval: &shared_eval,
            shared_dicts: None,
            session: &session,
            ctx: &mut exec_ctx,
        };
        super::super::vortex_engine::dict_eval::materialize_computed_cols(
            &mut seg1,
            &[spec1],
            &mut dctx,
        )
        .expect("materialize first generic dict expr under Utf8View");
        let charged_first = dctx.cache.allocated_bytes();
        assert!(
            charged_first >= expected_descriptor_bytes && charged_first < flat_dict_retained,
            "Utf8View descriptor backing ({expected_descriptor_bytes}B) must be charged separately from FlatDict payload+offsets ({flat_dict_retained}B), got {charged_first}"
        );
        // Second distinct generic expression over the SAME `source_values` reuses the
        // cached `Utf8View` descriptors and shares its single charge (zero growth).
        let mut seg2 = super::super::vortex_engine::vector::DecodedSegment {
            len: 128,
            columns: vec![super::super::vortex_engine::vector::VortexColumn::Dict {
                codes: super::super::vortex_engine::vector::DictCodes::Primitive(codes_arr),
                codes_validity: vortex::mask::Mask::new_true(128),
                values: source_values,
                compacted: None,
                offset: 0,
                len: 128,
            }],
        };
        super::super::vortex_engine::dict_eval::materialize_computed_cols(
            &mut seg2,
            &[spec2],
            &mut dctx,
        )
        .expect("materialize second generic dict expr sharing Utf8View descriptors");
        assert_eq!(
            dctx.cache.allocated_bytes(),
            charged_first,
            "repeated use of cached Utf8View descriptors must share the single charge"
        );
        dctx.cache.clear();
        assert_eq!(dctx.cache.allocated_bytes(), 0);
    }
}

/// Regression test for Gate 2a ClickBench panic: nullable `utf8?` columns
/// with all-valid front-coded dictionary entries must decode through
/// `FrontCodedDictCache`, `varbin_array_from_retained_flat_dict`, and
/// `CachedDecodedVarBinView::to_arrow_array` without panicking on
/// `Validity::NonNullable`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r3_real_front_coded_dictionary_nullable_utf8_reuses_flat_dict() {
    let (schema, file_bytes) = build_front_coded_test_file(true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable file cache");
    let path = Path::from("tenant/r3_front_coded_nullable_utf8.vortex");
    warehouse
        .storage()
        .objects()
        .put(&path, file_bytes.clone().into())
        .await
        .expect("put file");

    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
    let batches = run_front_coded_test_sql(
        Arc::clone(&warehouse),
        Arc::clone(&schema),
        path.to_string(),
        file_bytes.len(),
        "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
         WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
            .to_owned(),
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await;
    assert_eq!(
        extract_front_coded_group_rows(&batches),
        vec![
            (
                "alpha-cat-03-long-prefix-for-front-code".to_owned(),
                1_024,
                39_936
            ),
            (
                "alpha-cat-11-long-prefix-for-front-code".to_owned(),
                1_024,
                39_936
            ),
        ]
    );
    assert_eq!(
        warehouse
            .storage()
            .decoded_onpair_cache()
            .expect("onpair cache")
            .total_bytes(),
        0
    );

    let retained = file_cache
        .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path(path.as_ref(), None),
            col_id: 501,
            dict_slice_id: 0,
        })
        .expect("nullable front-coded column must admit FlatDict");
    let dict = crate::storage::CachedDecodedVarBinView::from_retained_flat_dict(
        crate::storage::file_cache::RetainedFlatDict::Cached(retained),
    );
    let mut exec_ctx = vortex::session::VortexSession::empty().create_execution_ctx();
    let nullable_view_field = Field::new("cat_a", DataType::Utf8View, true);
    let (arrow_vals, _did_cast) = dict
        .to_arrow_array(&DataType::Utf8View, &nullable_view_field, &mut exec_ctx)
        .expect("to_arrow_array for nullable Utf8View");
    assert_eq!(arrow_vals.data_type(), &DataType::Utf8View);
    assert_eq!(arrow_vals.len(), 16);
    assert_eq!(arrow_vals.null_count(), 0);
}
