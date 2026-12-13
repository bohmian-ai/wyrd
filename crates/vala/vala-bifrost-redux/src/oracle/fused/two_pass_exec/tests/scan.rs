/// Verifies that multi-file Vortex scans with split [`FileRange`]s under
/// `target_partitions = 16` and mixed primitive + `Dict` + `RunEnd`
/// encodings build exactly one scan per file per pass
/// (`scans_built == num_files` for single-pass scalar aggregate and
/// `scans_built == num_files * 2` for two-pass Top-K), record
/// `generic_decode_spans == 0`, match DataFusion SQL baselines exactly, and
/// settle `pool.reserved() == 0`.
///
/// # Panics
///
/// Panics if fusion does not trigger, if `scans_built` or
/// `generic_decode_spans` exceeds expectations, if SQL parity fails, or if
/// reserved memory leaks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_scan_per_file_and_zero_generic_decode_spans() {
    for num_files in [4, 16] {
        assert_scan_work(num_files).await;
    }
}

/// Exercises both an underfilled and a full worker round at width sixteen.
///
/// # Panics
///
/// Panics on a different result, excess scan work or outstanding charges.
async fn assert_scan_work(num_files: usize) {
    use datafusion::datasource::listing::{FileRange, PartitionedFile};
    use datafusion::datasource::memory::DataSourceExec;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
    use object_store::memory::InMemory;
    use vortex::array::arrays::{ConstantArray, DictArray, RunEnd};
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;

    /// TableProvider that splits each physical Vortex file into 4 contiguous
    /// [`FileRange`]s across 64 `FileGroup`s to exercise split-range coalescing
    /// under `target_partitions = 16`.
    #[derive(Debug)]
    struct SplitRangeVortexTable {
        schema: SchemaRef,
        store_url: ObjectStoreUrl,
        vx_session: vortex::session::VortexSession,
        files: Vec<(String, u64)>,
    }

    #[async_trait::async_trait]
    impl TableProvider for SplitRangeVortexTable {
        fn schema(&self) -> SchemaRef {
            Arc::clone(&self.schema)
        }

        fn table_type(&self) -> TableType {
            TableType::Base
        }

        async fn scan(
            &self,
            _state: &dyn Session,
            projection: Option<&[usize]>,
            _filters: &[Expr],
            _limit: Option<usize>,
        ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
            let source = Arc::new(VortexSource::new(
                Arc::clone(&self.schema).into(),
                self.vx_session.clone(),
            ));
            let mut groups = Vec::with_capacity(self.files.len() * 4);
            for (path, size) in &self.files {
                let size_i64 = i64::try_from(*size).expect("i64");
                let step = (size_i64 / 4).max(1);
                for part in 0..4_i64 {
                    let start = part * step;
                    let end = if part == 3 {
                        size_i64
                    } else {
                        (part + 1) * step
                    };
                    let mut pf = PartitionedFile::new(path.clone(), *size);
                    pf.range = Some(FileRange { start, end });
                    groups.push(FileGroup::new(vec![pf]));
                }
            }
            let mut builder =
                FileScanConfigBuilder::new(self.store_url.clone(), source as Arc<dyn FileSource>)
                    .with_file_groups(groups);
            if let Some(proj) = projection {
                builder = builder.with_projection_indices(Some(proj.to_vec()))?;
            }
            Ok(DataSourceExec::from_data_source(builder.build()))
        }
    }

    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;

    let vx_session = crate::oracle::vortex_scan::oracle_vortex_session();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let store = Arc::new(InMemory::new());
    let store_url = ObjectStoreUrl::parse("memory://wave-j2-test").expect("url");

    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, true),
        Field::new("search_engine_id", DataType::Int16, true),
        Field::new("client_ip", DataType::Int32, false),
        Field::new("is_refresh", DataType::Int16, false),
        Field::new("resolution_width", DataType::Int16, false),
        Field::new("search_phrase", DataType::Utf8, false),
        Field::new("referer", DataType::Utf8, false),
    ]));

    let rows_per_file = 4_096_usize;
    let mut file_entries: Vec<(String, u64)> = Vec::with_capacity(num_files);

    for f_idx in 0..num_files {
        // `user_id`: Dict-encoded Int64 (nullable) with skewed frequencies.
        let user_dict_vals = PrimitiveArray::from_option_iter([
            Some(10_001_i64),
            Some(10_002),
            Some(10_003),
            Some(10_004),
            Some(10_005),
            Some(10_006),
            Some(10_007),
            None,
        ])
        .into_array();
        let user_codes: Vec<u16> = (0..rows_per_file)
            .map(|r| {
                let bucket = (r + f_idx) % 64;
                let code = if bucket < 20 {
                    0
                } else if bucket < 35 {
                    1
                } else if bucket < 46 {
                    2
                } else if bucket < 54 {
                    3
                } else if bucket < 59 {
                    4
                } else if bucket < 62 {
                    5
                } else if bucket < 63 {
                    6
                } else {
                    7
                };
                u16::try_from(code).expect("u16")
            })
            .collect();
        let user_id_col = DictArray::try_new(
            PrimitiveArray::from_iter(user_codes).into_array(),
            user_dict_vals,
        )
        .expect("dict int64")
        .into_array();

        // `search_engine_id`: Dict-encoded Int16 (nullable).
        let engine_dict_vals = PrimitiveArray::from_option_iter([
            Some(1_i16),
            Some(2),
            Some(3),
            Some(7),
            Some(11),
            Some(19),
            Some(23),
            None,
        ])
        .into_array();
        let engine_codes: Vec<u16> = (0..rows_per_file)
            .map(|r| {
                let bucket = (r + f_idx) % 64;
                let code = if bucket < 20 {
                    0
                } else if bucket < 35 {
                    1
                } else if bucket < 46 {
                    2
                } else if bucket < 54 {
                    3
                } else if bucket < 59 {
                    4
                } else if bucket < 62 {
                    5
                } else if bucket < 63 {
                    6
                } else {
                    7
                };
                u16::try_from(code).expect("u16")
            })
            .collect();
        let engine_col = DictArray::try_new(
            PrimitiveArray::from_iter(engine_codes).into_array(),
            engine_dict_vals,
        )
        .expect("dict int16")
        .into_array();

        // `client_ip`: RunEnd-encoded Int32 (runs of 16 rows) with skewed
        // frequencies so top-10 COUNT(*) ordering is deterministic.
        let num_runs = rows_per_file / 16;
        let ends: Vec<u32> = (1..=num_runs)
            .map(|r| u32::try_from(r * 16).expect("u32"))
            .collect();
        let ip_vals: Vec<i32> = (0..num_runs)
            .map(|r| match r % 32 {
                0..=9 => 1001,
                10..=16 => 1002,
                17..=21 => 1003,
                22..=25 => 1004,
                26..=28 => 1005,
                29..=30 => 1006,
                _ => i32::try_from(2000 + f_idx * 100 + r).expect("i32"),
            })
            .collect();
        let client_ip_col = RunEnd::try_new(
            PrimitiveArray::from_iter(ends).into_array(),
            PrimitiveArray::from_iter(ip_vals).into_array(),
            &mut vx_ctx,
        )
        .expect("runend int32")
        .into_array();

        // `is_refresh`: Constant Int16.
        let is_refresh_col =
            ConstantArray::new(i16::try_from(f_idx % 2).expect("i16"), rows_per_file).into_array();

        // `resolution_width`: Primitive Int16.
        let widths: Vec<i16> = (0..rows_per_file)
            .map(|r| i16::try_from(800 + ((r + f_idx * 13) % 1200)).expect("i16"))
            .collect();
        let width_col = PrimitiveArray::from_iter(widths).into_array();

        // `search_phrase`: Dict-encoded Utf8 (skewed frequencies).
        let phrase_vals =
            VarBinViewArray::from_iter_str(["", "alpha", "beta", "gamma", "delta", "epsilon"])
                .into_array();
        let phrase_codes: Vec<u8> = (0..rows_per_file)
            .map(|r| {
                let code = match (r + f_idx) % 32 {
                    0..=11 => 1,
                    12..=19 => 2,
                    20..=24 => 3,
                    25..=28 => 4,
                    29..=30 => 5,
                    _ => 0,
                };
                u8::try_from(code).expect("u8")
            })
            .collect();
        let phrase_col = DictArray::try_new(
            PrimitiveArray::from_iter(phrase_codes).into_array(),
            phrase_vals,
        )
        .expect("dict utf8")
        .into_array();

        // `referer`: Dict-encoded Utf8 with skewed frequencies so top-10
        // counts have no ties.
        let ref_vals = VarBinViewArray::from_iter_str([
            "https://ref.example/a",
            "https://ref.example/b",
            "https://ref.example/c",
            "https://ref.example/d",
        ])
        .into_array();
        let ref_codes: Vec<u8> = (0..rows_per_file)
            .map(|r| {
                let code = match (r / 7 + f_idx) % 20 {
                    0..=9 => 0,
                    10..=15 => 1,
                    16..=18 => 2,
                    _ => 3,
                };
                u8::try_from(code).expect("u8")
            })
            .collect();
        let ref_col =
            DictArray::try_new(PrimitiveArray::from_iter(ref_codes).into_array(), ref_vals)
                .expect("dict referer")
                .into_array();

        let struct_arr = StructArray::try_new(
            FieldNames::from([
                "user_id",
                "search_engine_id",
                "client_ip",
                "is_refresh",
                "resolution_width",
                "search_phrase",
                "referer",
            ]),
            vec![
                user_id_col,
                engine_col,
                client_ip_col,
                is_refresh_col,
                width_col,
                phrase_col,
                ref_col,
            ],
            rows_per_file,
            Validity::NonNullable,
        )
        .expect("struct");

        let mut raw = Vec::new();
        vx_session
            .write_options()
            .write(&mut raw, struct_arr.into_array().to_array_stream())
            .await
            .expect("write vortex");
        let len = u64::try_from(raw.len()).expect("u64");
        let path = format!("j2/part_{f_idx}.vortex");
        store
            .put(&ObjectPath::from(path.as_str()), raw.into())
            .await
            .expect("put vortex");
        file_entries.push((path, len));
    }

    let runtime_env = Arc::new(
        datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build()
            .expect("runtime"),
    );
    runtime_env.register_object_store(
        store_url.as_ref(),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
    );
    let session_cfg = SessionConfig::new().with_target_partitions(16);
    let ctx = SessionContext::new_with_config_rt(session_cfg.clone(), runtime_env);
    ctx.register_table(
        "events",
        Arc::new(SplitRangeVortexTable {
            schema: Arc::clone(&schema),
            store_url: store_url.clone(),
            vx_session: vx_session.clone(),
            files: file_entries,
        }),
    )
    .expect("register events");

    // 1. Two-pass Top-K query over Dict Int64 + 2 Dict Utf8 + Constant/Primitive riders.
    let two_pass_sql = "SELECT user_id, search_phrase, referer, COUNT(*) AS c, \
                        SUM(is_refresh) AS s_ref, AVG(resolution_width) AS avg_w \
                        FROM events \
                        GROUP BY user_id, search_phrase, referer \
                        ORDER BY c DESC, user_id ASC LIMIT 10";
    let tp_baseline = ctx
        .sql(two_pass_sql)
        .await
        .expect("tp sql")
        .create_physical_plan()
        .await
        .expect("tp plan");
    let tp_fused = fuse_vortex_plans(Arc::clone(&tp_baseline));
    let tp_display = format!("{}", displayable(tp_fused.as_ref()).indent(true));
    assert!(
        tp_display.contains("FusedTwoPassTopKExec"),
        "two-pass query must fuse into FusedTwoPassTopKExec, got:\n{tp_display}"
    );

    let tp_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let tp_rt = Arc::new(
        datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&tp_pool))
            .build()
            .expect("tp rt"),
    );
    tp_rt.register_object_store(
        store_url.as_ref(),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
    );
    let tp_ctx = Arc::new(
        TaskContext::default()
            .with_session_config(session_cfg.clone())
            .with_runtime(tp_rt),
    );
    let tp_expected = collect(tp_baseline, Arc::clone(&tp_ctx))
        .await
        .expect("tp baseline");
    let tp_actual = collect(Arc::clone(&tp_fused), tp_ctx)
        .await
        .expect("tp fused");
    assert_eq!(
        format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&tp_actual).expect("fmt")
        ),
        format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&tp_expected).expect("fmt")
        ),
        "two-pass fused output must match DataFusion baseline exactly"
    );
    let tp_scans_built = plan_metric_sum(tp_fused.as_ref(), SCANS_BUILT_METRIC);
    let tp_generic_spans = plan_metric_sum(tp_fused.as_ref(), GENERIC_DECODE_SPANS_METRIC);
    let num_files_u64 = u64::try_from(num_files).expect("u64");
    assert_eq!(
        tp_scans_built,
        num_files_u64 * 2,
        "two-pass must build exactly 1 scan per file per pass (expected {}, got {tp_scans_built})",
        num_files_u64 * 2
    );
    assert_eq!(
        tp_generic_spans, 0,
        "two-pass must decode dict/primitive columns with generic_decode_spans == 0"
    );
    drop(tp_expected);
    drop(tp_actual);
    drop(tp_fused);
    assert_eq!(
        tp_pool.reserved(),
        0,
        "two-pass pool.reserved() must settle to 0"
    );

    // 2. Two-pass Top-K query over RunEnd Int32 + 2 Dict Utf8.
    let runend_sql = "SELECT client_ip, search_phrase, referer, COUNT(*) AS c \
                      FROM events \
                      GROUP BY client_ip, search_phrase, referer \
                      ORDER BY c DESC, client_ip ASC LIMIT 10";
    let re_baseline = ctx
        .sql(runend_sql)
        .await
        .expect("re sql")
        .create_physical_plan()
        .await
        .expect("re plan");
    let re_fused = fuse_vortex_plans(Arc::clone(&re_baseline));
    let re_display = format!("{}", displayable(re_fused.as_ref()).indent(true));
    assert!(
        re_display.contains("FusedTwoPassTopKExec"),
        "RunEnd two-pass query must fuse into FusedTwoPassTopKExec, got:\n{re_display}"
    );
    let re_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let re_rt = Arc::new(
        datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&re_pool))
            .build()
            .expect("re rt"),
    );
    re_rt.register_object_store(
        store_url.as_ref(),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
    );
    let re_ctx = Arc::new(
        TaskContext::default()
            .with_session_config(session_cfg.clone())
            .with_runtime(re_rt),
    );
    let re_expected = collect(re_baseline, Arc::clone(&re_ctx))
        .await
        .expect("re baseline");
    let re_actual = collect(Arc::clone(&re_fused), re_ctx)
        .await
        .expect("re fused");
    assert_eq!(
        format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&re_actual).expect("fmt")
        ),
        format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&re_expected).expect("fmt")
        ),
        "RunEnd two-pass fused output must match DataFusion baseline exactly"
    );
    let re_scans_built = plan_metric_sum(re_fused.as_ref(), SCANS_BUILT_METRIC);
    let re_generic_spans = plan_metric_sum(re_fused.as_ref(), GENERIC_DECODE_SPANS_METRIC);
    assert_eq!(
        re_scans_built,
        num_files_u64 * 2,
        "RunEnd two-pass must build exactly 1 scan per file per pass (expected {}, got {re_scans_built})",
        num_files_u64 * 2
    );
    assert_eq!(
        re_generic_spans, 0,
        "RunEnd two-pass must decode RunEnd/Dict columns with generic_decode_spans == 0"
    );
    drop(re_expected);
    drop(re_actual);
    drop(re_fused);
    assert_eq!(
        re_pool.reserved(),
        0,
        "RunEnd two-pass pool.reserved() must settle to 0"
    );

    // 3. Scalar aggregate query over the same split-range multi-file fixture.
    let scalar_sql = "SELECT COUNT(*) AS c, SUM(client_ip) AS s_ip, \
                      MIN(search_engine_id) AS min_eng, MAX(resolution_width) AS max_w \
                      FROM events";
    let sc_baseline = ctx
        .sql(scalar_sql)
        .await
        .expect("sc sql")
        .create_physical_plan()
        .await
        .expect("sc plan");
    let sc_fused = fuse_vortex_plans(Arc::clone(&sc_baseline));
    let sc_display = format!("{}", displayable(sc_fused.as_ref()).indent(true));
    assert!(
        sc_display.contains("FusedScalarAggregateExec"),
        "scalar query must fuse into FusedScalarAggregateExec, got:\n{sc_display}"
    );

    let sc_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let sc_rt = Arc::new(
        datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&sc_pool))
            .build()
            .expect("sc rt"),
    );
    sc_rt.register_object_store(
        store_url.as_ref(),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
    );
    let sc_ctx = Arc::new(
        TaskContext::default()
            .with_session_config(session_cfg)
            .with_runtime(sc_rt),
    );
    let sc_expected = collect(sc_baseline, Arc::clone(&sc_ctx))
        .await
        .expect("sc baseline");
    let sc_actual = collect(Arc::clone(&sc_fused), sc_ctx)
        .await
        .expect("sc fused");
    assert_eq!(
        format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&sc_actual).expect("fmt")
        ),
        format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&sc_expected).expect("fmt")
        ),
        "scalar fused output must match DataFusion baseline exactly"
    );
    let sc_scans_built = plan_metric_sum(sc_fused.as_ref(), SCANS_BUILT_METRIC);
    let sc_generic_spans = plan_metric_sum(sc_fused.as_ref(), GENERIC_DECODE_SPANS_METRIC);
    assert!(
        sc_scans_built <= num_files_u64,
        "scalar aggregate must build at most 1 scan per file (expected <= {num_files_u64}, got {sc_scans_built})"
    );
    assert_eq!(
        sc_generic_spans, 0,
        "scalar aggregate must decode primitive/dict/run-end columns with generic_decode_spans == 0"
    );
    drop(sc_expected);
    drop(sc_actual);
    drop(sc_fused);
    assert_eq!(
        sc_pool.reserved(),
        0,
        "scalar pool.reserved() must settle to 0"
    );
}

/// Verifies that a valid (non-NULL) out-of-bounds dictionary code returns
/// [`DataFusionError::Execution`] in both Pass 1 (`try_pass1_dict_primitive`)
/// and Pass 2 (`try_probe_dict_primitive`), while an invalid/NULL code
/// payload is safely ignored as NULL and all reservations settle to zero.
///
/// # Panics
///
/// Panics if an out-of-bounds valid code is silently treated as NULL, if an
/// invalid/NULL code triggers a spurious error, or if reserved memory leaks.
#[test]
fn dict_out_of_bounds_valid_code_returns_execution_error() {
    use datafusion::datasource::physical_plan::FileScanConfigBuilder;
    use vortex::array::arrays::DictArray;
    use vortex::buffer::Buffer;

    use super::super::admission::{
        DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind, ScalarKeyMembership,
        TwoPassEligibilityInput,
    };
    use super::super::spec::AggregateOutputMode;

    let vx_session = crate::oracle::vortex_scan::oracle_vortex_session();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

    // Build a Dict array of 2 values `[10, 20]` with codes `[0, 99]` where
    // code `99` is valid (AllValid) -> must return Execution error.
    let dict_vals = PrimitiveArray::from_iter([10_i64, 20_i64]).into_array();
    let oob_valid_codes =
        PrimitiveArray::new(Buffer::from(vec![0_u16, 99_u16]), Validity::AllValid).into_array();
    let oob_dict = DictArray::try_new(oob_valid_codes, dict_vals.clone())
        .expect("dict with oob code")
        .into_array();

    // 1. Pass 1 must return DataFusionError::Execution on valid OOB code.
    let mut state = Pass1WorkerState::try_new(
        ScalarKeyFamily::I64,
        1,
        10,
        SecondaryScalarOrder::Unspecified,
        &pool,
    )
    .expect("pass1 state");
    let mut scratch = ScalarTileScratch::default();
    let mut scratch_res = FusedReservation::new("oob-pass1", &pool);
    let mut span_ctx = Pass1SpanCtx {
        state: &mut state,
        scratch: &mut scratch,
        scratch_res: &mut scratch_res,
        ctx: &mut vx_ctx,
        cancel: None,
        diag: None,
    };
    let err = try_pass1_dict_primitive(&oob_dict, &Validity::AllValid, &mut span_ctx)
        .expect_err("Pass 1 must reject valid out-of-bounds dictionary code");
    assert!(
        matches!(err, DataFusionError::Execution(_)),
        "expected Execution error in Pass 1, got {err:?}"
    );
    assert!(
        err.to_string().contains("out of bounds"),
        "error message must mention out of bounds: {err}"
    );

    // 2. Pass 1 must ignore an OOB code when its row is marked NULL.
    let oob_null_codes = PrimitiveArray::new(
        Buffer::from(vec![0_u16, 99_u16]),
        Validity::from_iter([true, false]),
    )
    .into_array();
    let oob_null_dict = DictArray::try_new(oob_null_codes, dict_vals)
        .expect("dict with null oob code")
        .into_array();
    let ok = try_pass1_dict_primitive(&oob_null_dict, &Validity::AllValid, &mut span_ctx)
        .expect("NULL OOB code must be ignored");
    assert!(ok, "Pass 1 must consume NULL-masked Dict span");

    drop(state);
    drop(scratch);
    drop(scratch_res);

    // 3. Pass 2 probe must return DataFusionError::Execution on valid OOB code
    //    and ignore NULL-masked OOB code.
    let admit_res = FusedReservation::new("oob-admit", &pool);
    let admit_set = CompactAdmitSet::I64(
        FlatU64AdmitSet::try_from_keys(vec![10_u64], true, 0, admit_res, None).expect("admit set"),
    );
    let dummy_schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, true)]));
    let dummy_source = Arc::new(VortexSource::new(
        Arc::clone(&dummy_schema).into(),
        vx_session,
    ));
    let dummy_fsc = FileScanConfigBuilder::new(
        datafusion::datasource::object_store::ObjectStoreUrl::parse("memory://oob-test")
            .expect("url"),
        Arc::clone(&dummy_source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .build();
    let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
        output_mode: AggregateOutputMode::Single,
        domain_coverage: DomainCoverage::Complete,
        total_selected_files: 1,
        total_selected_partitions: 1,
        scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
        primary_order: PrimaryOrderKind::CountStarDesc,
        secondary_scalar_order: Some(SecondaryScalarOrder::Unspecified),
        having_clause: HavingClause::Absent,
        expression_fallibility: ExpressionFallibility::Infallible,
        limit: 10,
        offset: 0,
    })
    .expect("admission spec");
    let dummy_spec = FusedTwoPassTopKSpec {
        file_scan_config: dummy_fsc,
        vortex_source: dummy_source,
        raw_schema: Arc::clone(&dummy_schema),
        group_scan_cols: vec![(0, DataType::Int64)],
        scalar_group_pos: 0,
        riders: Vec::new(),
        admission_spec,
        output_col_map: vec![TwoPassOutputCol::GroupCol(0), TwoPassOutputCol::CountStar],
        output_schema: dummy_schema,
        output_ordering: None,
        has_filter: false,
    };
    let mut shards = Pass2WorkerShards::try_new_with_riders(
        &dummy_spec.group_scan_cols,
        Arc::from([]),
        1,
        &pool,
    )
    .expect("shards");
    let mut aux_reservation = FusedReservation::new("oob-pass2-aux", &pool);
    let mut scratch2 = ScalarTileScratch::default();
    let mut admitted_rows = Vec::new();
    let mut bctx = Pass2BatchCtx {
        spec: &dummy_spec,
        admission: &admit_set,
        shards: &mut shards,
        aux_reservation: &mut aux_reservation,
        scratch: &mut scratch2,
        admitted_rows: &mut admitted_rows,
        ctx: &mut vx_ctx,
        cancel: None,
        diag: None,
    };
    let err2 = try_probe_dict_primitive(&oob_dict, &Validity::AllValid, 0, true, &mut bctx)
        .expect_err("Pass 2 must reject valid out-of-bounds dictionary code");
    assert!(
        matches!(err2, DataFusionError::Execution(_)),
        "expected Execution error in Pass 2, got {err2:?}"
    );
    bctx.admitted_rows.clear();
    let ok2 = try_probe_dict_primitive(&oob_null_dict, &Validity::AllValid, 0, true, &mut bctx)
        .expect("Pass 2 must ignore NULL-masked OOB code");
    assert!(ok2);
    assert_eq!(bctx.admitted_rows.as_slice(), &[0_u32, 1_u32]);

    drop(shards);
    drop(admit_set);
    drop(scratch2);
    drop(aux_reservation);
    assert_eq!(pool.reserved(), 0, "pool.reserved() must settle to 0");
}
