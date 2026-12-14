/// Builds the three-column schema (`cat_a`, `cat_b`, `val`) with field IDs for
/// front-coded dictionary test fixtures.
fn front_coded_test_schema(nullable: bool) -> Arc<Schema> {
    let field_with_id = |name: &str, dt: DataType, is_nullable: bool, id: i32| {
        Field::new(name, dt, is_nullable).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_string(),
        )]))
    };
    Arc::new(Schema::new(vec![
        field_with_id("cat_a", DataType::Utf8, nullable, 501),
        field_with_id("cat_b", DataType::Utf8, nullable, 502),
        field_with_id("val", DataType::Int64, false, 503),
    ]))
}

/// Builds one deterministic `RecordBatch` for [`build_front_coded_test_file`].
///
/// # Panics
///
/// Panics if row indices overflow `i64` or batch construction fails.
fn make_front_coded_test_batch(schema: &Arc<Schema>, offset: usize, len: usize) -> RecordBatch {
    RecordBatch::try_new(
        Arc::clone(schema),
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
}

/// Serializes front-coded dictionary test batches into a sealed Vortex file
/// with 8,192-row blocks and sorted string dictionaries.
///
/// # Panics
///
/// Panics if Arrow-to-Vortex conversion, sealing, or writer completion fails.
async fn write_front_coded_test_file_bytes(
    schema: &Arc<Schema>,
    batches: [RecordBatch; 2],
) -> Bytes {
    let storage = storage_schema(schema);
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
    let mut dtype_opt = None;
    let mut v_batches = Vec::with_capacity(batches.len());
    for batch in batches {
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch, &storage)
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
        schema,
        "test-r3-front-coded".to_owned(),
        *FIXTURE_TENANT,
        None,
    );
    let _ = writer
        .finish_with_metadata(seal.segments().expect("seal segments"))
        .await
        .expect("finish");
    Bytes::from(sink)
}

/// Builds a two-slice front-coded dictionary Vortex test file whose string
/// columns (`cat_a`, `cat_b`) carry `nullable` Arrow schema nullability
/// with all-valid dictionary entries.
///
/// # Panics
///
/// Panics if batch construction or Vortex file serialization fails.
async fn build_front_coded_test_file(nullable: bool) -> (Arc<Schema>, Bytes) {
    let schema = front_coded_test_schema(nullable);
    let batches = [
        make_front_coded_test_batch(&schema, 0, 8_192),
        make_front_coded_test_batch(&schema, 8_192, 8_192),
    ];
    let bytes = write_front_coded_test_file_bytes(&schema, batches).await;
    (schema, bytes)
}

/// Builds the base [`super::super::exec::hot_file_scan`] leaf plan over one
/// sealed Vortex file in `warehouse` for `tenant`.
///
/// # Panics
///
/// Panics if constructing the base hot-file scan fails.
fn build_front_coded_base_scan(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: &Arc<Schema>,
    path_str: String,
    size: usize,
    opts: &datafusion::config::ConfigOptions,
) -> Arc<dyn ExecutionPlan> {
    let source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        tenant,
        schema,
        true,
        None,
    );
    super::super::exec::hot_file_scan(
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
        schema,
        None,
        &Arc::new(opts.clone()),
        None,
    )
    .expect("base scan")
}

/// Replaces leaf scans in `plan` with a projection over `base_scan` matching
/// each leaf node's schema.
///
/// # Panics
///
/// Panics if any projected column is missing from `schema` or tree rewrite fails.
fn swap_front_coded_leaf_scans(
    plan: Arc<dyn ExecutionPlan>,
    schema: &Arc<Schema>,
    base_scan: &Arc<dyn ExecutionPlan>,
) -> Arc<dyn ExecutionPlan> {
    plan.transform_up(|node| {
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
                Arc::clone(base_scan),
            )?,
        )))
    })
    .expect("swap")
    .data
}

/// Executes `sql` against a single sealed Vortex file in `warehouse` for
/// `tenant` using the production physical optimizer and fused Vortex
/// scan/aggregate plan, returning the raw [`DataFusionResult`] so callers
/// can assert both success and typed memory refusal.
///
/// # Errors
///
/// Returns any execution or memory-pool error produced while collecting the
/// fused physical plan.
///
/// # Panics
///
/// Panics if SQL planning or physical optimization fails before execution.
async fn run_front_coded_test_sql_result(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: Arc<Schema>,
    path_str: String,
    size: usize,
    sql: String,
    pool: Arc<RecordingMemoryPool>,
) -> DataFusionResult<Vec<RecordBatch>> {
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
    let base_scan = build_front_coded_base_scan(warehouse, tenant, &schema, path_str, size, &opts);
    let physical = df_ctx
        .sql(&sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let swapped = swap_front_coded_leaf_scans(physical, &schema, &base_scan);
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

/// Builds a front-coded `VarBinViewArray` whose views buffer carries a
/// [`SegmentIdentity`] tag for direct [`FrontCodedDictCache`] tests.
///
/// # Panics
///
/// Panics if front-coded execution or validity extraction fails.
fn make_tagged_front_coded_values(
    path_str: &str,
    tenant: DataTenantId,
    prefix: &str,
    count: usize,
    seg_id: u32,
) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    let strs: Vec<String> = (0..count)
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
            object: ObjectIdentity::from_path(path_str, None),
            segment_id: seg_id,
        },
        *blake3::hash(path_str.as_bytes()).as_bytes(),
    );
    VarBinViewArray::new_handle(
        BufferHandle::new_host(views_buf),
        Arc::from(vbv.data_buffers().to_vec()),
        vbv.dtype().clone(),
        vbv.validity().expect("validity").clone(),
    )
    .into_array()
}

/// Verifies cold front-coded SQL admission into `ImmutableFileCache::flat_dicts`
/// without populating the legacy `DecodedOnPairCache`, returning post-query
/// `flat_dicts` cache statistics.
///
/// # Panics
///
/// Panics if query output, cache miss count, or resident byte assertions fail.
async fn verify_flat_dict_cold_query(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &Arc<Schema>,
    file_cache: &Arc<ImmutableFileCache>,
    path: &Path,
    file_size: usize,
) -> crate::storage::file_cache::CacheStatsSnapshot {
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(path, *FIXTURE_TENANT);
    let q1_batches = run_front_coded_test_sql(
        Arc::clone(warehouse),
        Arc::clone(schema),
        path.to_string(),
        file_size,
        "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
         WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
            .to_owned(),
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await;
    assert_eq!(
        extract_front_coded_group_rows(&q1_batches),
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
    dict_stats_after_q1
}

/// Verifies a repeat front-coded SQL query with cleared `RangeCache` hits
/// retained `FlatDict` entries with zero extra misses.
///
/// # Panics
///
/// Panics if query output, hit increment, or zero-miss assertions fail.
async fn verify_flat_dict_warm_reuse(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &Arc<Schema>,
    file_cache: &Arc<ImmutableFileCache>,
    path: &Path,
    file_size: usize,
    stats_before: crate::storage::file_cache::CacheStatsSnapshot,
) {
    warehouse
        .storage()
        .data_cache()
        .expect("data cache")
        .clear_for_test();
    let q2_batches = run_front_coded_test_sql(
        Arc::clone(warehouse),
        Arc::clone(schema),
        path.to_string(),
        file_size,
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
        dict_stats_after_q2.hits > stats_before.hits,
        "second query must hit retained FlatDicts in ImmutableFileCache: {dict_stats_after_q2:?}"
    );
    assert_eq!(
        dict_stats_after_q2.misses, stats_before.misses,
        "second query must not decode or rebuild a second FlatDict"
    );
}

/// Verifies `FlatDict` expanded offsets and payload bytes are reserved
/// in-flight before decoding starts via `TestFlightPause`.
///
/// # Panics
///
/// Panics if in-flight accounting is zero or the paused leader fails.
async fn verify_flat_dict_in_flight_reservation(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &Arc<Schema>,
    file_cache: &Arc<ImmutableFileCache>,
    path: &Path,
    file_size: usize,
) {
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(path, *FIXTURE_TENANT);
    let dict_pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_flat_dict_pause(Some(Arc::clone(&dict_pause)));
    let leader = tokio::spawn(run_front_coded_test_sql(
        Arc::clone(warehouse),
        Arc::clone(schema),
        path.to_string(),
        file_size,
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
}

/// Verifies two tenants sharing the same object path retain distinct
/// `FlatDict` entries with isolated payloads.
///
/// # Panics
///
/// Panics if tenant entries alias or return the wrong tenant's strings.
fn verify_flat_dict_two_tenant_isolation(file_cache: &Arc<ImmutableFileCache>, path: &Path) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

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
    let slice_map = Arc::new(RwLock::new(HashMap::from([(
        (ObjectIdentity::from_path(path.as_ref(), None), 901_u32),
        (501_u32, 0_u32),
    )])));
    let fc_cache = FrontCodedDictCache::new(
        Arc::clone(file_cache),
        VortexAttemptContext::new(),
        slice_map,
    );
    let tenant_b_vals =
        make_tagged_front_coded_values(path.as_ref(), other_tenant, "gamma-tenant-b", 16, 901);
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

/// Verifies namespace refusal (`flat_dicts` ceiling = 0) combined with a
/// constrained execution pool refuses SQL before starting `FlatDict` expansion.
///
/// # Panics
///
/// Panics if SQL succeeds, starts a build, falls back, or leaks cache bytes.
async fn verify_flat_dict_sql_refusal(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &Arc<Schema>,
    file_cache: &Arc<ImmutableFileCache>,
    path: &Path,
    file_size: usize,
) {
    file_cache.set_flat_dicts_cap_for_test(Some(0));
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(path, *FIXTURE_TENANT);
    let builds_before = file_cache.dict_hot_path_stats().flat_dict_builds;
    let fallbacks_before = file_cache.dict_hot_path_stats().legacy_dict_fallbacks;
    let tight_sql_pool = RecordingMemoryPool::new(128);
    let refused_sql_err = run_front_coded_test_sql_result(
        Arc::clone(warehouse),
        *FIXTURE_TENANT,
        Arc::clone(schema),
        path.to_string(),
        file_size,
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
        builds_before,
        "refused front-coded SQL must NOT start FlatDict expansion before execution admission"
    );
    assert_eq!(
        file_cache.dict_hot_path_stats().legacy_dict_fallbacks,
        fallbacks_before,
        "refused front-coded SQL must NOT fall back to uncharged default decode"
    );
    assert_eq!(file_cache.flat_dicts_accounted_bytes(), (0, 0));
}

/// Builds a [`FrontCodedDictCache`] bound to a fresh [`RecordingMemoryPool`]
/// with `limit_bytes` capacity.
fn make_front_coded_cache_with_pool(
    file_cache: &Arc<ImmutableFileCache>,
    limit_bytes: usize,
) -> (Arc<RecordingMemoryPool>, FrontCodedDictCache) {
    let pool = RecordingMemoryPool::new(limit_bytes);
    let attempt = VortexAttemptContext::new();
    attempt.bind(
        None,
        Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
    );
    let fc_cache = FrontCodedDictCache::new(
        Arc::clone(file_cache),
        attempt,
        Arc::new(RwLock::new(HashMap::new())),
    );
    (pool, fc_cache)
}

/// Verifies direct sync, async, and nullable-fallback `FrontCodedDictCache`
/// refusal under a constrained pool while `flat_dicts` cap is `0`.
///
/// # Panics
///
/// Panics if any direct refusal route fails to reject before expansion or leaks
/// query-pool bytes.
async fn verify_direct_front_coded_tight_refusal(
    file_cache: &Arc<ImmutableFileCache>,
    session: &VortexSession,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    tagged_fc: &vortex::array::ArrayRef,
    nullable_fc: &vortex::array::ArrayRef,
) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let (tight_pool, fc_cache) = make_front_coded_cache_with_pool(file_cache, 128);
    let builds_before = file_cache.dict_hot_path_stats().flat_dict_builds;
    let sync_err = fc_cache
        .decode_front_coded(tagged_fc.clone(), exec_ctx)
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
        .decode_front_coded_async(tagged_fc.clone(), session)
        .await
        .expect_err("async decode_front_coded_async must refuse under constrained execution pool");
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

    let fallback_err = fc_cache
        .decode_front_coded(nullable_fc.clone(), exec_ctx)
        .expect_err("nullable default fallback must refuse under constrained pool");
    assert!(
        fallback_err
            .to_string()
            .contains("query memory pool exhausted"),
        "expected memory refusal on nullable fallback, got: {fallback_err}"
    );
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies direct sync, async, and nullable-fallback `FrontCodedDictCache`
/// refusal under a constrained pool, followed by live borrow charging and
/// drop-release under an ample execution pool while `flat_dicts` cap is `0`.
///
/// # Panics
///
/// Panics if refusal fails to reject before expansion or borrow charging leaks.
async fn verify_direct_front_coded_refusal_routes(file_cache: &Arc<ImmutableFileCache>) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let session = oracle_vortex_session();
    let mut exec_ctx = session.create_execution_ctx();
    let tagged_fc = make_tagged_front_coded_values(
        "tenant/r4_direct_refusal.vortex",
        *FIXTURE_TENANT,
        "refusal-cat",
        32,
        77,
    );
    let nullable_strs: Vec<Option<String>> = (0..32)
        .map(|i| (i != 0).then(|| format!("nullable-cat-{i:02}-long-prefix-for-front-code")))
        .collect();
    let nullable_refs: Vec<Option<&str>> = nullable_strs.iter().map(Option::as_deref).collect();
    let nullable_fc = encode_front_coded_test_utf8(&nullable_refs);

    verify_direct_front_coded_tight_refusal(
        file_cache,
        &session,
        &mut exec_ctx,
        &tagged_fc,
        &nullable_fc,
    )
    .await;

    let (ample_pool, ample_fc_cache) =
        make_front_coded_cache_with_pool(file_cache, 64 * 1024 * 1024);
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

/// Verifies front-coded SQL under `flat_dicts` cap = 0 succeeds with sufficient
/// execution pool capacity, charges the query pool, and retains output buffer
/// charges across cloned batch aliases until final drop.
///
/// # Panics
///
/// Panics if SQL output or pool reservation lifetime assertions fail.
async fn verify_flat_dict_ample_sql_refusal_and_aliases(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &Arc<Schema>,
    file_cache: &Arc<ImmutableFileCache>,
    path: &Path,
    file_size: usize,
) {
    let refusal_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
    let refused_batches = run_front_coded_test_sql(
        Arc::clone(warehouse),
        Arc::clone(schema),
        path.to_string(),
        file_size,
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
}

/// Builds a compressed, `SegmentIdentity`-tagged front-coded values leaf whose
/// expanded byte footprint (`> 130 KiB`) far exceeds its compressed size.
///
/// # Panics
///
/// Panics if compression, serialization, tagging, or scan reopen fails.
async fn build_compressed_long_prefix_leaf(
    session: &VortexSession,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> (Vec<String>, usize, vortex::array::ArrayRef) {
    use futures_util::TryStreamExt as _;

    let shared_prefix = "p".repeat(512);
    let long_strs: Vec<String> = (0..256)
        .map(|i| format!("{shared_prefix}-item-{i:04}"))
        .collect();
    let expected_expanded_payload: usize = long_strs.iter().map(String::len).sum();
    let expected_expanded_total = expected_expanded_payload + (257 * std::mem::size_of::<u32>());
    assert!(expected_expanded_total > 130_000);
    let long_refs: Vec<Option<&str>> = long_strs.iter().map(|s| Some(s.as_str())).collect();
    let fc_long = encode_front_coded_test_utf8(&long_refs);
    let compressed_leaf = BtrBlocksCompressorBuilder::from_session(session)
        .build()
        .compress(&fc_long, exec_ctx)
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
    let leaf_obj = ObjectIdentity::from_path("tenant/r4_compressed_long_prefix.vortex", None);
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
    let tagged_compressed = stream.try_next().await.expect("next").expect("chunk");
    assert!(
        extract_segment_identity_from_array(&tagged_compressed).is_some(),
        "compressed values leaf must carry SegmentIdentity"
    );
    (long_strs, expected_expanded_total, tagged_compressed)
}

/// Verifies compressed long-prefix front-coded values leaves refuse before
/// expansion under a tight cap/pool and reserve exact expanded bytes in-flight
/// on the admitted path.
///
/// # Panics
///
/// Panics if refusal starts expansion, in-flight reservation under-reserves, or
/// decoded strings mismatch.
async fn verify_compressed_long_prefix_admission(file_cache: &Arc<ImmutableFileCache>) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let session = oracle_vortex_session();
    let mut exec_ctx = session.create_execution_ctx();
    let (long_strs, expected_expanded_total, tagged_compressed) =
        build_compressed_long_prefix_leaf(&session, &mut exec_ctx).await;

    file_cache.set_flat_dicts_cap_for_test(Some(16 * 1024));
    let (_tight_pool, fc_cache_tight) = make_front_coded_cache_with_pool(file_cache, 16 * 1024);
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

    let lp_pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_flat_dict_pause(Some(Arc::clone(&lp_pause)));
    let (_ample_pool, fc_cache_ample) =
        make_front_coded_cache_with_pool(file_cache, 64 * 1024 * 1024);
    let fc_cache_ample = Arc::new(fc_cache_ample);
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

/// Verifies generic dictionary SQL expressions under a `Utf8View` physical
/// schema return exact grouped results.
///
/// # Panics
///
/// Panics if the `Utf8View` SQL query fails or produces mismatched rows.
async fn verify_flat_dict_utf8_view_sql(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &Arc<Schema>,
    path: &Path,
    file_size: usize,
) {
    let view_schema = Arc::new(Schema::new(vec![
        Field::new("cat_a", DataType::Utf8View, false)
            .with_metadata(schema.field(0).metadata().clone()),
        Field::new("cat_b", DataType::Utf8View, false)
            .with_metadata(schema.field(1).metadata().clone()),
        schema.field(2).clone(),
    ]));
    let view_sql_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
    let view_batches = run_front_coded_test_sql_result(
        Arc::clone(warehouse),
        *FIXTURE_TENANT,
        Arc::clone(&view_schema),
        path.to_string(),
        file_size,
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
}

/// Builds a single-input `Utf8View` scalar [`super::super::vortex_engine::dict_eval::ComputedColSpec`]
/// targeting column 0 of `input_schema`.
fn make_utf8_view_computed_spec(
    fn_name: &str,
    udf: Arc<datafusion::logical_expr::ScalarUDF>,
    input_schema: &Arc<Schema>,
    out_name: &str,
) -> super::super::vortex_engine::dict_eval::ComputedColSpec {
    let col_expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(
        datafusion::physical_expr::expressions::Column::new("cat_a", 0),
    );
    let out_field = Arc::new(Field::new(out_name, DataType::Utf8View, false));
    let expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
        Arc::new(datafusion::physical_expr::ScalarFunctionExpr::new(
            fn_name,
            udf,
            vec![col_expr],
            Arc::clone(&out_field),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));
    super::super::vortex_engine::dict_eval::ComputedColSpec::new(
        expr,
        vec![0],
        Arc::clone(input_schema),
        out_field,
    )
}

/// Wraps a 128-row dictionary column into a [`super::super::vortex_engine::vector::DecodedSegment`]
/// for direct `materialize_computed_cols` tests.
fn make_single_dict_test_segment(
    codes: vortex::array::arrays::PrimitiveArray,
    values: vortex::array::ArrayRef,
) -> super::super::vortex_engine::vector::DecodedSegment {
    super::super::vortex_engine::vector::DecodedSegment {
        len: 128,
        columns: vec![super::super::vortex_engine::vector::VortexColumn::Dict {
            codes: super::super::vortex_engine::vector::DictCodes::Primitive(codes),
            codes_validity: vortex::mask::Mask::new_true(128),
            values,
            compacted: None,
            offset: 0,
            len: 128,
        }],
    }
}

/// Directly observes `DictEvalCache` + `SharedDictEvalRegistry` view-descriptor
/// charging for `Utf8View` over a retained `FlatDict` through
/// `materialize_computed_cols`, verifying shared single charge and clear release.
///
/// # Panics
///
/// Panics if descriptor bytes are mischarged, duplicated, or leaked on clear.
fn verify_flat_dict_utf8_view_descriptor_charging(
    file_cache: &Arc<ImmutableFileCache>,
    path: &Path,
) {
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
    let input_schema = Arc::new(Schema::new(vec![Field::new(
        "cat_a",
        DataType::Utf8View,
        false,
    )]));
    let spec1 = make_utf8_view_computed_spec(
        "upper",
        datafusion::functions::string::upper(),
        &input_schema,
        "c1",
    );
    let spec2 = make_utf8_view_computed_spec(
        "lower",
        datafusion::functions::string::lower(),
        &input_schema,
        "c2",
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
    let mut dctx = super::super::vortex_engine::dict_eval::DictEvalCtx {
        cache: &mut eval_cache,
        shared_eval: &shared_eval,
        shared_dicts: None,
        session: &session,
        ctx: &mut exec_ctx,
    };
    let mut seg1 = make_single_dict_test_segment(codes_arr.clone(), source_values.clone());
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
    let mut seg2 = make_single_dict_test_segment(codes_arr, source_values);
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

    let stats_after_q1 =
        verify_flat_dict_cold_query(&warehouse, &schema, file_cache, &path, file_bytes.len()).await;
    verify_flat_dict_warm_reuse(
        &warehouse,
        &schema,
        file_cache,
        &path,
        file_bytes.len(),
        stats_after_q1,
    )
    .await;
    verify_flat_dict_in_flight_reservation(
        &warehouse,
        &schema,
        file_cache,
        &path,
        file_bytes.len(),
    )
    .await;
    verify_flat_dict_two_tenant_isolation(file_cache, &path);
    verify_flat_dict_sql_refusal(&warehouse, &schema, file_cache, &path, file_bytes.len()).await;
    verify_direct_front_coded_refusal_routes(file_cache).await;
    verify_flat_dict_ample_sql_refusal_and_aliases(
        &warehouse,
        &schema,
        file_cache,
        &path,
        file_bytes.len(),
    )
    .await;
    verify_compressed_long_prefix_admission(file_cache).await;
    verify_flat_dict_utf8_view_sql(&warehouse, &schema, &path, file_bytes.len()).await;
    verify_flat_dict_utf8_view_descriptor_charging(file_cache, &path);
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
