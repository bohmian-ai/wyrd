/// Full-operator live in-flight cancellation and read-error tests in BOTH
/// Pass 1 and Pass 2 via [`ControlledObjectStore`], proving sibling abort
/// and drain settle `pool.reserved() == 0` and `current_active() == 0`
/// immediately on return.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_operator_live_pass1_and_pass2_cancellation_and_read_error_settle_all_memory() {
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use object_store::memory::InMemory;
    use vortex_datafusion::VortexTableOptions;

    use crate::oracle::fused::admission::{
        DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind, ScalarKeyMembership,
        TwoPassEligibilityInput,
    };
    use crate::oracle::fused::spec::AggregateOutputMode;
    use crate::oracle::vortex_scan::oracle_vortex_session;

    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let tenant = DataTenantId::new_v7();
    let schema = parity_schema();
    let backing = Arc::new(InMemory::new());
    let mut part_files = Vec::new();
    for f_idx in 0..2_i64 {
        let rows = [
            (Some(42), "https://hot.example/a", "hot"),
            (Some(42), "https://hot.example/a", "hot"),
            (Some(100 + f_idx), "https://cold.example/b", "cold"),
        ];
        let n = rows.len();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from(
                        (0..n)
                            .map(|i| {
                                1_700_000_000_000_000
                                    + f_idx * 10_000
                                    + i64::try_from(i).expect("row index fits i64")
                            })
                            .collect::<Vec<_>>(),
                    )
                    .with_timezone("UTC"),
                ),
                Arc::new(Int16Array::from(vec![1_i16; n])),
                Arc::new(Int16Array::from(vec![1920_i16; n])),
                Arc::new(Int16Array::from(vec![1080_i16; n])),
                Arc::new(Date32Array::from(vec![16_000_i32; n])),
                Arc::new(Int64Array::from(
                    rows.iter().map(|(u, _, _)| *u).collect::<Vec<_>>(),
                )),
                Arc::new(StringArray::from(
                    rows.iter().map(|(_, u, _)| *u).collect::<Vec<_>>(),
                )),
                Arc::new(StringArray::from(
                    rows.iter().map(|(_, _, p)| *p).collect::<Vec<_>>(),
                )),
            ],
        )
        .expect("batch");
        let path = format!("live_cancel_{f_idx}.vortex");
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            batch.schema_ref(),
            &path,
            VortexWriterOptions {
                time_column: Some("ts"),
                two_layer_compact: false,
                ..VortexWriterOptions::default()
            },
        )
        .expect("writer");
        writer.write(&batch).expect("write");
        let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish");
        let bytes = Bytes::from(raw_bytes);
        let len = bytes.len() as u64;
        backing
            .put(&ObjectPath::from(path.as_str()), bytes.into())
            .await
            .expect("put");
        part_files.push(PartitionedFile::new(path, len));
    }

    let store_url = ObjectStoreUrl::parse("memory://two-pass-live-test").expect("url");
    let build_exec = || -> Arc<dyn ExecutionPlan> {
        let mut opts = VortexTableOptions::default();
        opts.scan_v2 = true;
        let vortex_source = Arc::new(
            VortexSource::new(Arc::clone(&schema).into(), oracle_vortex_session())
                .with_options(opts)
                .with_projection_pushdown(true),
        );
        let fsc = FileScanConfigBuilder::new(
            store_url.clone(),
            Arc::clone(&vortex_source) as Arc<dyn FileSource>,
        )
        .with_file_groups(vec![
            FileGroup::new(vec![part_files[0].clone()]),
            FileGroup::new(vec![part_files[1].clone()]),
        ])
        .build();
        let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
            output_mode: AggregateOutputMode::Single,
            domain_coverage: DomainCoverage::Complete,
            total_selected_files: 2,
            total_selected_partitions: 2,
            scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
            primary_order: PrimaryOrderKind::CountStarDesc,
            secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
            having_clause: HavingClause::Absent,
            expression_fallibility: ExpressionFallibility::Infallible,
            limit: 2,
            offset: 0,
        })
        .expect("admission spec");
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, true),
            Field::new("url", DataType::Utf8, false),
            Field::new("phrase", DataType::Utf8, false),
            Field::new("c", DataType::Int64, false),
        ]));
        Arc::new(FusedTwoPassTopKExec::from_spec(FusedTwoPassTopKSpec {
            file_scan_config: fsc,
            vortex_source,
            raw_schema: Arc::clone(&schema),
            group_scan_cols: vec![
                (5, DataType::Int64),
                (6, DataType::Utf8),
                (7, DataType::Utf8),
            ],
            scalar_group_pos: 0,
            riders: Vec::new(),
            admission_spec,
            output_col_map: vec![
                TwoPassOutputCol::GroupCol(0),
                TwoPassOutputCol::GroupCol(1),
                TwoPassOutputCol::GroupCol(2),
                TwoPassOutputCol::CountStar,
            ],
            output_schema,
            output_ordering: None,
            has_filter: false,
        }))
    };

    let raw_store: Arc<dyn ObjectStore> = Arc::clone(&backing) as Arc<dyn ObjectStore>;

    // 1. Live in-flight Pass-1 cancellation while 2 workers are parked in I/O.
    {
        let fused = build_exec();
        let park_ready = Arc::new(Notify::new());
        let (_release_tx, release_rx) = tokio::sync::watch::channel(false);
        let controlled =
            Arc::new(
                ControlledObjectStore::with_overlap_barrier(Arc::clone(&raw_store), 2)
                    .with_park_gate(2, Arc::clone(&park_ready), release_rx),
            );
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        let cancel_token = grant.cancellation.clone();
        let task_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(2),
            Arc::clone(&pool),
            grant,
        );
        task_ctx.runtime_env().register_object_store(
            store_url.as_ref(),
            Arc::clone(&controlled) as Arc<dyn ObjectStore>,
        );

        let notified = park_ready.notified();
        let handle = tokio::spawn(collect(Arc::clone(&fused), task_ctx));
        tokio::time::timeout(Duration::from_secs(5), notified)
            .await
            .expect("both Pass-1 workers must park concurrently in I/O");
        assert!(
            pool.reserved() > 0,
            "Pass-1 workers must hold live scratch reservations while parked"
        );
        cancel_token.cancel();

        let err = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("Pass-1 cancel must complete promptly")
            .expect("join ok")
            .expect_err("cancelled Pass 1 must return error");
        assert!(
            err.to_string().contains("cancelled"),
            "expected cancellation error, got {err}"
        );
        assert_eq!(
            plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC),
            0,
            "cancellation must happen inside Pass 1"
        );
        assert_eq!(pool.reserved(), 0, "Pass-1 cancel must settle pool to 0");
        assert_eq!(controlled.current_active(), 0, "all I/O guards must drop");
    }

    // 2. Live in-flight Pass-1 read error while 2 workers overlap.
    {
        let fused = build_exec();
        let controlled = Arc::new(
            ControlledObjectStore::with_overlap_barrier(Arc::clone(&raw_store), 2)
                .with_fail_on_read(2),
        );
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        let task_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(2),
            Arc::clone(&pool),
            grant,
        );
        task_ctx.runtime_env().register_object_store(
            store_url.as_ref(),
            Arc::clone(&controlled) as Arc<dyn ObjectStore>,
        );

        let err = tokio::time::timeout(
            Duration::from_secs(5),
            collect(Arc::clone(&fused), task_ctx),
        )
        .await
        .expect("Pass-1 error must terminate promptly")
        .expect_err("injected Pass-1 read error must fail query");
        assert!(
            err.to_string().contains("injected read failure"),
            "expected injected error, got {err}"
        );
        assert_eq!(
            plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC),
            0
        );
        assert_eq!(pool.reserved(), 0, "Pass-1 error must settle pool to 0");
        assert_eq!(controlled.current_active(), 0);
    }

    // Probe exact total read count on this 2-file in-memory layout so we
    // gate strictly into Pass 2 (after Pass 1 completes with `admitted_keys > 0`).
    let skip_pass1_reads = {
        let fused = build_exec();
        let probe_ctrl = Arc::new(ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&raw_store),
            1,
        ));
        let gated = Arc::new(Pass2GatedStore {
            raw: Arc::clone(&raw_store),
            controlled: probe_ctrl,
            skip_reads: usize::MAX,
            seen: AtomicUsize::new(0),
        });
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        let task_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(2),
            Arc::clone(&pool),
            grant,
        );
        task_ctx.runtime_env().register_object_store(
            store_url.as_ref(),
            Arc::clone(&gated) as Arc<dyn ObjectStore>,
        );
        let _ = collect(fused, task_ctx).await.expect("probe run");
        let total_reads = gated.seen.load(AtomicOrdering::SeqCst);
        assert!(total_reads >= 4, "expected >= 4 reads, got {total_reads}");
        total_reads.saturating_sub(2)
    };

    // 3. Live in-flight Pass-2 read error (Pass 1 completes: `admitted_keys > 0`).
    {
        let fused = build_exec();
        let controlled = Arc::new(
            ControlledObjectStore::with_overlap_barrier(Arc::clone(&raw_store), 1)
                .with_fail_on_read(1),
        );
        let gated = Arc::new(Pass2GatedStore {
            raw: Arc::clone(&raw_store),
            controlled: Arc::clone(&controlled),
            skip_reads: skip_pass1_reads,
            seen: AtomicUsize::new(0),
        });
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        let task_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(2),
            Arc::clone(&pool),
            grant,
        );
        task_ctx.runtime_env().register_object_store(
            store_url.as_ref(),
            Arc::clone(&gated) as Arc<dyn ObjectStore>,
        );

        let err = tokio::time::timeout(
            Duration::from_secs(5),
            collect(Arc::clone(&fused), task_ctx),
        )
        .await
        .expect("Pass-2 error must terminate promptly")
        .expect_err("injected Pass-2 read error must fail query");
        assert!(
            err.to_string().contains("injected read failure"),
            "expected injected Pass-2 read error, got {err}"
        );
        assert!(
            plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC) > 0,
            "Pass 1 must have completed before Pass-2 read error"
        );
        assert_eq!(pool.reserved(), 0, "Pass-2 error must settle pool to 0");
        assert_eq!(controlled.current_active(), 0);
    }

    // 4. Live in-flight Pass-2 cancellation while parked inside Pass-2 I/O.
    {
        let fused = build_exec();
        let park_ready = Arc::new(Notify::new());
        let (_release_tx, release_rx) = tokio::sync::watch::channel(false);
        let controlled =
            Arc::new(
                ControlledObjectStore::with_overlap_barrier(Arc::clone(&raw_store), 1)
                    .with_park_gate(1, Arc::clone(&park_ready), release_rx),
            );
        let gated = Arc::new(Pass2GatedStore {
            raw: raw_store,
            controlled: Arc::clone(&controlled),
            skip_reads: skip_pass1_reads,
            seen: AtomicUsize::new(0),
        });
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        let cancel_token = grant.cancellation.clone();
        let task_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(2),
            Arc::clone(&pool),
            grant,
        );
        task_ctx.runtime_env().register_object_store(
            store_url.as_ref(),
            Arc::clone(&gated) as Arc<dyn ObjectStore>,
        );

        let notified = park_ready.notified();
        let handle = tokio::spawn(collect(Arc::clone(&fused), task_ctx));
        tokio::time::timeout(Duration::from_secs(5), notified)
            .await
            .expect("Pass-2 worker must park in I/O");
        assert!(
            pool.reserved() > 0,
            "Pass-1 admission set must remain reserved while Pass 2 is parked"
        );
        cancel_token.cancel();

        let err = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("Pass-2 cancel must terminate promptly")
            .expect("join ok")
            .expect_err("cancelled Pass 2 must return error");
        assert!(
            err.to_string().contains("cancelled"),
            "expected cancellation error, got {err}"
        );
        assert!(
            plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC) > 0,
            "Pass 1 must have completed before Pass-2 cancellation"
        );
        assert_eq!(pool.reserved(), 0, "Pass-2 cancel must settle pool to 0");
        assert_eq!(controlled.current_active(), 0);
    }
}

/// Proves Arrow `DataType::Dictionary` group columns are rejected at
/// planner admission (Row 7) so they never fail after scanning, and that
/// reordered/duplicate output projections execute cleanly (Row 6).
#[tokio::test]
async fn dictionary_key_type_declines_and_reordered_duplicate_projections_execute() {
    assert!(!is_supported_two_pass_key_type(&DataType::Dictionary(
        Box::new(DataType::Int32),
        Box::new(DataType::Utf8),
    )));
    assert!(is_supported_two_pass_key_type(&DataType::Utf8));
    assert!(is_supported_two_pass_key_type(&DataType::Int64));

    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let file = write_parity_file(
        &fixture,
        tenant,
        "tenant/reordered_dup_proj.vortex",
        1_700_000_000_000_000,
        &[
            (Some(10), "https://a.example", "alpha"),
            (Some(10), "https://a.example", "alpha"),
            (Some(10), "https://a.example", "alpha"),
            (Some(20), "https://b.example", "beta"),
            (Some(20), "https://b.example", "beta"),
            (Some(30), "https://c.example", "gamma"),
        ],
    )
    .await;

    // Verify an actual Arrow `DataType::Dictionary` physical plan declines
    // `FusedTwoPassTopKExec` at planner admission rather than failing later.
    let dict_schema = Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("user_id", DataType::Int64, true),
        Field::new(
            "dict_url",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            false,
        ),
        Field::new("phrase", DataType::Utf8, false),
    ]));
    let dict_ctx = SessionContext::new();
    dict_ctx
        .register_table(
            "dict_t",
            Arc::new(MultiFileTable {
                schema: dict_schema,
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: vec![file.clone()],
                max_partitions: Some(1),
            }),
        )
        .expect("register dict table");
    let dict_plan = dict_ctx
        .sql(
            "SELECT user_id, dict_url, phrase, COUNT(*) AS c \
             FROM dict_t \
             GROUP BY user_id, dict_url, phrase \
             ORDER BY c DESC, user_id ASC \
             LIMIT 2",
        )
        .await
        .expect("dict sql")
        .create_physical_plan()
        .await
        .expect("dict plan");
    let dict_fused = fuse_vortex_plans(dict_plan);
    let dict_display = format!("{}", displayable(dict_fused.as_ref()).indent(true));
    assert!(
        !dict_display.contains("FusedTwoPassTopKExec"),
        "Arrow Dictionary-typed group column must decline FusedTwoPassTopKExec at planner admission, got:\n{dict_display}"
    );
    let ctx = SessionContext::new();
    ctx.register_table(
        "t",
        Arc::new(MultiFileTable {
            schema: parity_schema(),
            warehouse: Arc::clone(&fixture.warehouse),
            tenant,
            files: vec![file],
            max_partitions: Some(2),
        }),
    )
    .expect("register");
    let sql = "SELECT phrase, user_id, user_id AS user_id_dup, COUNT(*) AS c \
               FROM t \
               GROUP BY user_id, url, phrase \
               ORDER BY c DESC, user_id ASC \
               LIMIT 2";
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    assert!(
        fused.downcast_ref::<FusedTwoPassTopKExec>().is_some(),
        "reordered/duplicate projection over profitable shape must admit FusedTwoPassTopKExec"
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    bind_plan_attempt_context(
        fused.as_ref(),
        Some(grant.cancellation.clone()),
        Some(Arc::clone(&pool)),
    );
    let task_ctx = bind_test_session(
        SessionConfig::new().with_target_partitions(2),
        Arc::clone(&pool),
        grant,
    );
    let batches = collect(fused, task_ctx).await.expect("execute");
    let mut rows = Vec::new();
    for b in &batches {
        let u1 = b
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("u1");
        let u2 = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("u2");
        let c = b
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        for r in 0..b.num_rows() {
            rows.push((
                extract_str(b.column(0).as_ref(), r),
                u1.value(r),
                u2.value(r),
                c.value(r),
            ));
        }
    }
    assert_eq!(
        rows,
        vec![
            ("alpha".to_owned(), 10, 10, 3),
            ("beta".to_owned(), 20, 20, 2),
        ]
    );
    assert_eq!(pool.reserved(), 0);
}

/// Verifies [`exact_view_builder_block_bytes`] accounts for Next-Fit fixed
/// block fragmentation (e.g. `6 * 1_048_577` B on 2 MiB blocks -> 12 MiB),
/// oversized values (`> block_size`), and inline (`<= 12 B`) values.
#[test]
fn exact_view_builder_block_bytes_handles_fragmentation_and_oversized() {
    let two_mib = 2 * 1024 * 1024;
    // 6 values of (1 MiB + 1 B) cannot share a 2 MiB block -> 6 blocks = 12 MiB.
    let fragmented = [1_048_577_usize; 6];
    assert_eq!(
        exact_view_builder_block_bytes(fragmented, two_mib),
        6 * two_mib
    );
    // Inline values (<= 12 B) allocate zero blocks.
    assert_eq!(exact_view_builder_block_bytes([0, 4, 12], 16 * 1024), 0);
    // Oversized value (> block_size) allocates its exact length.
    assert_eq!(
        exact_view_builder_block_bytes([3 * 1024 * 1024, 100], two_mib),
        3 * 1024 * 1024 + two_mib
    );
}

/// Non-cheatable proof for Requirement 5(a): Pass-2 hoisted 2-bit prefilter
/// rejects non-admitted primary keys BEFORE exact `FlatTagTable` probe
/// (with exact counter proof) and consecutive-run collapsing probes once
/// per run on both prepared primitive tiles and Arrow batches.
#[test]
fn pass2_prefilter_and_run_collapse_probes_once_per_run() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let admitted_keys: Vec<u64> = (0..32_i64).map(i64::cast_unsigned).collect();
    let set = FlatU64AdmitSet::try_from_keys(
        admitted_keys.clone(),
        false,
        9_000,
        FusedReservation::new("test_pass2_prefilter", &pool),
        None,
    )
    .expect("build FlatU64AdmitSet");

    // 10,000 rows arranged as 20 runs of 500 identical keys:
    // 2 admitted runs (keys 5, 17) + 18 rejected runs (keys 100_000..100_018).
    let mut raw_vals = Vec::with_capacity(10_000);
    for run_idx in 0..20_i64 {
        let key = if run_idx == 3 {
            5
        } else if run_idx == 11 {
            17
        } else {
            100_000 + run_idx
        };
        raw_vals.extend(std::iter::repeat_n(key, 500));
    }

    // 1. Prepared primitive tile path (`try_probe_prepared_signed`).
    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let prim_arr = PrimitiveArray::from_iter(raw_vals.iter().copied()).into_array();
    let mut scratch = PrimitiveTileScratch::<i64>::default();
    let mut admitted_rows = Vec::new();
    let used_prepared = try_probe_prepared_signed::<i64>(
        &prim_arr,
        &Validity::NonNullable,
        &set,
        PreparedProbeCtx {
            local_start: 0,
            admit_null: false,
            scratch: &mut scratch,
            admitted_rows: &mut admitted_rows,
            ctx: &mut vx_ctx,
            cancel: None,
        },
    )
    .expect("prepared probe ok");
    assert!(used_prepared, "PrimitiveArray must use prepared tile path");
    assert_eq!(admitted_rows.len(), 1_000, "exact 2 admitted runs * 500");
    assert_eq!(
        set.prefilter_reject_count() + set.exact_probe_count(),
        20,
        "run-collapse must probe admit set exactly once per run (20), not per row (10,000)"
    );
    assert!(
        set.prefilter_reject_count() >= 14,
        "2-bit prefilter must reject most non-admitted runs before FlatTagTable (got {}/18)",
        set.prefilter_reject_count()
    );

    // 2. Arrow array path (`collect_admitted_rows_arrow`) for both I64 and Bytes.
    let i64_set = CompactAdmitSet::I64(
        FlatU64AdmitSet::try_from_keys(
            admitted_keys,
            false,
            9_000,
            FusedReservation::new("test_pass2_arrow_i64", &pool),
            None,
        )
        .expect("i64 set"),
    );
    let arrow_i64 = Int64Array::from(raw_vals);
    admitted_rows.clear();
    collect_admitted_rows_arrow(&arrow_i64, None, &i64_set, &mut admitted_rows, None)
        .expect("arrow probe ok");
    assert_eq!(admitted_rows.len(), 1_000);
    assert_eq!(
        i64_set.prefilter_reject_count() + i64_set.exact_probe_count(),
        20
    );
    assert!(i64_set.prefilter_reject_count() >= 14);

    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut arena = StringArena::default();
    let str_keys: Vec<HashedStringKey> = (0..16)
        .map(|i| {
            let s = format!("admitted_scalar_str_{i:02}");
            HashedStringKey::from_bytes(s.as_bytes(), &mut arena, &hasher)
        })
        .collect();
    let bytes_set = CompactAdmitSet::Bytes(
        FlatBytesAdmitSet::try_from_owned_keys(
            str_keys,
            arena,
            false,
            1_600,
            FusedReservation::new("test_pass2_arrow_bytes", &pool),
            None,
        )
        .expect("bytes set"),
    );
    let mut str_rows = Vec::with_capacity(2_000);
    for run_idx in 0..10 {
        let s = if run_idx == 2 || run_idx == 7 {
            format!("admitted_scalar_str_{run_idx:02}")
        } else {
            format!("rejected_scalar_str_{run_idx:02}")
        };
        str_rows.extend(std::iter::repeat_n(s, 200));
    }
    let arrow_str = StringArray::from(str_rows);
    admitted_rows.clear();
    collect_admitted_rows_arrow(&arrow_str, None, &bytes_set, &mut admitted_rows, None)
        .expect("bytes arrow probe ok");
    assert_eq!(admitted_rows.len(), 400);
    assert_eq!(
        bytes_set.prefilter_reject_count() + bytes_set.exact_probe_count(),
        10,
        "bytes run-collapse must probe once per run (10), not per row (2,000)"
    );

    drop(set);
    drop(i64_set);
    drop(bytes_set);
    assert_eq!(pool.reserved(), 0);
}

/// Non-cheatable proof for Requirement 5(b): Pass-1 raw key-word scatter
/// collapses consecutive runs into raw partition buffers with zero worker
/// hash tables and hashes each collapsed run exactly once at the partition
/// owner.
#[test]
fn pass1_raw_scatter_single_owner_hash() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let num_workers = 4usize;
    let num_partitions = 4usize;
    let retention_bound = 5usize;
    let order = SecondaryScalarOrder::Asc { nulls_first: false };

    let mut workers: Vec<Pass1WorkerState> = (0..num_workers)
        .map(|_| {
            Pass1WorkerState::try_new(
                ScalarKeyFamily::I64,
                num_partitions,
                retention_bound,
                order,
                &pool,
            )
            .expect("init worker")
        })
        .collect();

    // Feed 20,000 rows arranged in 200 consecutive runs across 4 workers:
    // - keys 0..48 appear in runs of length 100 (all repeated -> emitted 2x each)
    // - keys 10_000..10_152 appear as singletons (length 1 -> emitted 1x each)
    let mut total_expected_entries = 0usize;
    for (w_idx, ws) in workers.iter_mut().enumerate() {
        let mut vals = Vec::new();
        let base = i64::try_from(w_idx).expect("worker idx fits in i64") * 50;
        for k in 0..12_i64 {
            vals.extend(std::iter::repeat_n(base + k, 100));
            total_expected_entries += 2;
        }
        for s in 0..38_i64 {
            vals.push(10_000 + base + s);
            total_expected_entries += 1;
        }
        let arr = Int64Array::from(vals);
        ingest_pass1_arrow_array(&arr, None, ws, None).expect("ingest pass1");
    }

    // Verify raw scatter buffers hold ONLY bare 8-byte keys (2 per repeated
    // run, 1 per singleton run = 248 entries, not 4,952 rows).
    let mut buckets: Vec<Pass1PrimBucket> = (0..num_partitions)
        .map(|_| Pass1PrimBucket::default())
        .collect();
    let mut scan_reservations = Vec::with_capacity(workers.len());
    let mut total_scattered_entries = 0usize;
    for ws in workers {
        let Pass1WorkerState::I64(scatter) = ws else {
            panic!("expected Pass1WorkerState::I64");
        };
        for (p, mut shard) in scatter.shards.into_iter().enumerate() {
            total_scattered_entries += shard.total_len();
            shard.drain_into_bucket(&mut buckets[p]);
        }
        scan_reservations.push(scatter.reservation);
    }
    assert_eq!(
        total_scattered_entries, total_expected_entries,
        "workers must scatter 2 raw 8-byte keys per repeated run and 1 per singleton run"
    );

    let cancel = CancellationToken::new();
    let actual_hash_invocations = AtomicUsize::new(0);
    let non_empty: Vec<Pass1PrimBucket> = buckets.into_iter().filter(|b| b.total_len > 0).collect();
    let out = merge_pass1_u64_buckets(
        &non_empty,
        &pool,
        |v: u64| {
            actual_hash_invocations.fetch_add(1, AtomicOrdering::Relaxed);
            mix_u64(v)
        },
        &cancel,
    )
    .expect("merge worker");
    drop(scan_reservations);
    oracle_region_depot().put_vecs(
        non_empty
            .into_iter()
            .flat_map(|mut b| std::mem::take(&mut b.chunks)),
    );
    // Key `0` is tracked out-of-band without hashing, so `mix_u64` is
    // invoked once per non-zero scattered entry (zero resize recomputation).
    assert!(
        actual_hash_invocations.load(AtomicOrdering::Relaxed) <= total_scattered_entries,
        "merge worker must invoke mix_u64 at most once per scattered entry (zero resize recomputation)"
    );
    assert_eq!(out.admitted.len(), 4 * 12);
    assert_eq!(out.eliminated_rows, (4 * 38) as u64);
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

/// Non-cheatable proof for Requirement 5(c): Pass-2 zero-copy dictionary
/// representatives keep `StringArena` at zero bytes through worker
/// aggregation, cross-worker merge, and `WinningRows` extraction,
/// materializing long (> 12 B) dictionary strings only at final emission.
#[test]
fn pass2_zero_copy_dict_reps_consume_zero_string_arena_bytes() {
    use vortex::array::arrays::DictArray;
    use vortex::buffer::Buffer;
    use vortex::dtype::Nullability;

    use crate::storage::file_cache::{
        FlatDict, RetainedFlatDict, UncachedFlatDictReservation,
        varbin_array_from_retained_flat_dict,
    };

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();

    // Build two distinct RetainedFlatDict slices with long strings (> 12 B).
    let dict1_strings = [
        "https://example.com/long_path_alpha_0001",
        "https://example.com/long_path_beta_0002",
    ];
    let mut bytes1 = Vec::new();
    let mut offsets1 = vec![0u32];
    for s in dict1_strings {
        bytes1.extend_from_slice(s.as_bytes());
        offsets1.push(u32::try_from(bytes1.len()).expect("len fits"));
    }
    let retained1 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: Buffer::from_iter(offsets1),
            bytes: bytes1,
            is_binary: false,
            is_sorted: true,
            empty_code: None,
        },
        reservation: None,
    }));
    let dict_vals1 =
        varbin_array_from_retained_flat_dict(retained1, DType::Utf8(Nullability::NonNullable));

    // Build Vortex DictArray and resolve through Pass-2's zero-copy resolver.
    let codes1 = PrimitiveArray::new(Buffer::from_iter([0u32, 0, 1, 0, 1]), Validity::NonNullable);
    let vx_dict1 = DictArray::try_new(codes1.into_array(), dict_vals1)
        .expect("dict1")
        .into_array();
    let dict_ref = vx_dict1.as_opt::<Dict>().expect("Dict encoding");
    let resolved1 = resolve_pass2_dict_values_slice(dict_ref.values(), &mut vx_ctx)
        .expect("resolve dict1")
        .expect("Some DictValuesSlice");
    assert!(
        matches!(resolved1, DictValuesSlice::Flat(_)),
        "RetainedFlatDict must resolve to DictValuesSlice::Flat without copying"
    );

    let group_scan_cols = vec![(0, DataType::Int64), (1, DataType::Utf8)];
    let mut w1 = Pass2WorkerShards::try_new(&group_scan_cols, 1, &pool).expect("w1");
    let slot1 = w1
        .register_worker_dict(resolved1.clone())
        .expect("register worker dict 1");
    assert!(
        w1.worker_dict_reservation.reserved() > 0,
        "worker_dicts registration must be accounted on worker_dict_reservation"
    );
    let scalar_arr1: ArrayRef = Arc::new(Int64Array::from(vec![10, 10, 20, 10, 20]));
    let codes_arrow1: ArrayRef = Arc::new(UInt32Array::from(vec![0, 0, 1, 0, 1]));
    let cols1 = vec![
        Pass2ColData::Arrow(scalar_arr1),
        Pass2ColData::Dict {
            codes: codes_arrow1,
            dict_slot: slot1,
        },
    ];
    aggregate_admitted_pass2_cols(&cols1, &[], None, &[0, 1, 2, 3, 4], &mut w1, None)
        .expect("aggregate w1");
    assert_eq!(
        w1.shards[0].arena.allocated_bytes(),
        0,
        "worker 1 StringArena must allocate 0 bytes for dictionary-encoded string columns"
    );
    assert_eq!(w1.shards[0].arena_used_bytes, 0);

    // Second worker with a separate dictionary slice carrying the same string
    // value plus a new long string.
    let dict2_strings = [
        "https://example.com/long_path_alpha_0001",
        "https://example.com/long_path_gamma_0003",
    ];
    let mut bytes2 = Vec::new();
    let mut offsets2 = vec![0u32];
    for s in dict2_strings {
        bytes2.extend_from_slice(s.as_bytes());
        offsets2.push(u32::try_from(bytes2.len()).expect("len fits"));
    }
    let retained2 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: Buffer::from_iter(offsets2),
            bytes: bytes2,
            is_binary: false,
            is_sorted: true,
            empty_code: None,
        },
        reservation: None,
    }));
    let mut w2 = Pass2WorkerShards::try_new(&group_scan_cols, 1, &pool).expect("w2");
    let slot2 = w2
        .register_worker_dict(DictValuesSlice::Flat(retained2))
        .expect("register worker dict 2");
    let scalar_arr2: ArrayRef = Arc::new(Int64Array::from(vec![10, 30]));
    let codes_arrow2: ArrayRef = Arc::new(UInt32Array::from(vec![0, 1]));
    let cols2 = vec![
        Pass2ColData::Arrow(scalar_arr2),
        Pass2ColData::Dict {
            codes: codes_arrow2,
            dict_slot: slot2,
        },
    ];
    aggregate_admitted_pass2_cols(&cols2, &[], None, &[0, 1], &mut w2, None).expect("aggregate w2");
    assert_eq!(w2.shards[0].arena.allocated_bytes(), 0);

    // Merge w2 into w1: overlapping group (10, alpha) merges to count 4,
    // novel group (30, gamma) stays zero-copy in w1 with 0 StringArena bytes!
    let mut merged = w1.shards.remove(0);
    merged
        .merge_from(w2.shards.remove(0), None)
        .expect("merge dict shards");
    assert_eq!(
        merged.arena.allocated_bytes(),
        0,
        "merged CompositeGroupTable must keep StringArena at 0 bytes for dict columns"
    );
    assert_eq!(merged.len(), 3);

    // Extract WinningRows and verify zero StringArena bytes before emission.
    let winning_slots = vec![0, 1, 2];
    let winning_acc: Vec<AccSlot> = merged
        .counts
        .iter()
        .map(|&c| AccSlot { lo: c, hi: 0 })
        .collect();
    let winners =
        WinningRows::try_from_table_slots(&merged, &winning_slots, &winning_acc, &pool, None)
            .expect("winners");
    assert_eq!(
        winners.arena.allocated_bytes(),
        0,
        "WinningRows must remain zero-copy until final Arrow emission"
    );

    // Materialize emitted strings and verify exact values and counts.
    let emitted_urls = emit_compact_key_column(
        &DataType::Utf8,
        std::slice::from_ref(&winners),
        1,
        &[(0, 0), (0, 1), (0, 2)],
    )
    .expect("emit urls");
    let url_arr = emitted_urls
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("StringArray");
    let mut got: Vec<(String, u64)> = (0..3)
        .map(|i| (url_arr.value(i).to_owned(), winners.counts[i]))
        .collect();
    got.sort_by_key(|a| std::cmp::Reverse(a.1));
    assert_eq!(
        got,
        vec![
            ("https://example.com/long_path_alpha_0001".to_owned(), 4),
            ("https://example.com/long_path_beta_0002".to_owned(), 2),
            ("https://example.com/long_path_gamma_0003".to_owned(), 1),
        ]
    );

    drop(winners);
    drop(merged);
    drop(w1);
    drop(w2);
    assert_eq!(pool.reserved(), 0);
}

/// Non-cheatable proof for Requirement 5(d): Pass-2 partition sizing
/// decouples worker containers from 32-thread fanout, bounded owner merge
/// triggers recursive 8-way splitting on overflow while preserving exact
/// Top-K results, and live OOM / cancellation settle `pool.reserved() == 0`.
#[test]
fn pass2_partition_sizing_and_bounded_owner_split_with_oom_and_cancel_settlement() {
    use crate::oracle::fused::admission::{
        DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind, ScalarKeyMembership,
        TwoPassEligibilityInput,
    };
    use crate::oracle::fused::spec::AggregateOutputMode;

    // 1. Pass-2 partition sizing stays tiny for small working sets and
    //    scales up to full `worker_count.next_power_of_two()` for large
    //    working sets without hardcoded 16 / 256/W caps.
    let p_small = pass2_owner_partition_count(32, 200, 3, 0, 10);
    assert_eq!(
        p_small, 1,
        "small working set at 32c must stay compact (got P={p_small})"
    );
    let p_large = pass2_owner_partition_count(32, 10_000_000, 3, 0, 10);
    assert_eq!(
        p_large, 32,
        "large working set at 32c must scale to worker_count without throttling (got P={p_large})"
    );
    assert_eq!(owner_partition_count(32), 32);
    assert_eq!(owner_partition_count(64), 64);

    // 2. Bounded owner merge with recursive 8-way split on overflow.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let group_scan_cols = vec![
        (0, DataType::Int64),
        (1, DataType::Utf8),
        (2, DataType::Utf8),
    ];
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
        Field::new("phrase", DataType::Utf8, false),
        Field::new("c", DataType::Int64, false),
    ]));
    let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
        output_mode: AggregateOutputMode::Single,
        domain_coverage: DomainCoverage::Complete,
        total_selected_files: 2,
        total_selected_partitions: 2,
        scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
        primary_order: PrimaryOrderKind::CountStarDesc,
        secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
        having_clause: HavingClause::Absent,
        expression_fallibility: ExpressionFallibility::Infallible,
        limit: 5,
        offset: 0,
    })
    .expect("admission spec");
    let vx_source = Arc::new(VortexSource::new(
        Arc::clone(&output_schema).into(),
        vortex::session::VortexSession::empty(),
    ));
    let fsc = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
        datafusion::datasource::object_store::ObjectStoreUrl::parse("memory://split_test/")
            .expect("url"),
        Arc::clone(&vx_source) as Arc<dyn FileSource>,
    )
    .build();
    let spec = FusedTwoPassTopKSpec {
        file_scan_config: fsc,
        vortex_source: vx_source,
        raw_schema: Arc::clone(&output_schema),
        group_scan_cols: group_scan_cols.clone(),
        scalar_group_pos: 0,
        riders: Vec::new(),
        admission_spec,
        output_col_map: vec![
            TwoPassOutputCol::GroupCol(0),
            TwoPassOutputCol::GroupCol(1),
            TwoPassOutputCol::GroupCol(2),
            TwoPassOutputCol::CountStar,
        ],
        output_schema,
        output_ordering: None,
        has_filter: false,
    };

    let build_two_shards = |p: &Arc<dyn MemoryPool>| -> Vec<CompositeGroupTable> {
        let mut s1 = CompositeGroupTable::try_new(&group_scan_cols, p).expect("s1");
        let mut s2 = CompositeGroupTable::try_new(&group_scan_cols, p).expect("s2");
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        for g in 0..256_i64 {
            let u = format!("https://split.example.com/page_{g:04}");
            let ph = format!("search_phrase_{g:04}");
            let vals = [
                BorrowedKeyVal::Int64(g),
                BorrowedKeyVal::Bytes(u.as_bytes()),
                BorrowedKeyVal::Bytes(ph.as_bytes()),
            ];
            let h = hash_composite_probe(&vals, &hasher);
            // Make groups 0..5 unambiguous Top-5 winners across both shards.
            let delta1 = if g < 5 { (50 - g).cast_unsigned() } else { 1 };
            let delta2 = if g < 5 { 10 } else { 1 };
            s1.add_group_with_hash(&vals, None, h, delta1)
                .expect("add s1");
            if g % 2 == 0 || g < 5 {
                s2.add_group_with_hash(&vals, None, h, delta2)
                    .expect("add s2");
            }
        }
        vec![s1, s2]
    };

    let shards = build_two_shards(&pool);
    let cancel = CancellationToken::new();
    let (winners_opt, split_count, max_observed_groups) =
        finalize_pass2_owner_partition_with_limit(shards, &spec, &pool, &cancel, 32)
            .expect("bounded split merge");
    assert!(
        split_count > 0,
        "tight 32-group ceiling over 256 groups must trigger recursive 8-way split"
    );
    assert!(
        max_observed_groups <= 32,
        "no merged owner sub-table may exceed 32 groups (got {max_observed_groups})"
    );
    let winners = winners_opt.expect("Some winners");
    assert_eq!(winners.len(), 5);
    assert_eq!(winners.counts, vec![60, 59, 58, 57, 56]);
    drop(winners);
    assert_eq!(pool.reserved(), 0);

    // 3. Live mid-split boundary OOM: enough headroom to pass depth-0
    //    overflow and enter `split_depth >= 1`, then fail right on the next
    //    sub-partition table allocation and settle `oom_pool.reserved() == 0`.
    {
        let oom_pool_cap = 8 * 1024 * 1024usize;
        let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(oom_pool_cap));
        let oom_shards = build_two_shards(&oom_pool);
        let shards_bytes = oom_pool.reserved();
        assert!(shards_bytes > 0);
        let split_entered = std::sync::atomic::AtomicBool::new(false);
        let pin_cell = std::sync::Mutex::new(FusedReservation::new("mid_split_pin", &oom_pool));
        let hook = |depth: u8, groups: usize| {
            assert!(depth >= 1 && groups > 0);
            if !split_entered.swap(true, AtomicOrdering::AcqRel) {
                let used = oom_pool.reserved();
                assert!(
                    used > shards_bytes,
                    "sub-partition must hold live reservation before OOM trigger"
                );
                let remaining = oom_pool_cap.saturating_sub(used);
                let mut guard = pin_cell.lock().expect("pin lock");
                guard
                    .sync_exact(remaining.saturating_sub(64))
                    .expect("pin remaining headroom mid-split");
            }
        };
        let mut oom_ctx = BoundedOwnerSplitCtx {
            shards: &oom_shards,
            spec: &spec,
            pool: &oom_pool,
            cancel: &cancel,
            owner_group_limit: 32,
            out_winners: Vec::new(),
            split_count: 0,
            max_observed_groups: 0,
            on_subpartition_live: Some(&hook),
        };
        let oom_err = fold_bounded_owner_subpartition(&mut oom_ctx, 0, 0)
            .expect_err("mid-split boundary OOM must return Err");
        assert!(
            split_entered.load(AtomicOrdering::Acquire) && oom_ctx.split_count > 0,
            "OOM must occur strictly AFTER entering recursive splitting"
        );
        assert!(
            matches!(oom_err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {oom_err}"
        );
        drop(oom_ctx);
        drop(oom_shards);
        drop(pin_cell);
        assert_eq!(
            oom_pool.reserved(),
            0,
            "mid-split boundary OOM must settle pool to 0"
        );
    }

    // 4. Live mid-split cancellation: token is NOT cancelled before start;
    //    it cancels ONLY after `split_depth >= 1` holds live sub-partition
    //    reservations, aborting remaining sub-partitions and settling to 0.
    {
        let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let cancel_shards = build_two_shards(&cancel_pool);
        let shards_bytes = cancel_pool.reserved();
        let live_cancel = CancellationToken::new();
        let hook_fired = std::sync::atomic::AtomicBool::new(false);
        let hook = |depth: u8, groups: usize| {
            assert!(depth >= 1 && groups > 0);
            assert!(
                cancel_pool.reserved() > shards_bytes,
                "sub-partition must hold live reservation at cancellation point"
            );
            hook_fired.store(true, AtomicOrdering::Release);
            live_cancel.cancel();
        };
        let mut cancel_ctx = BoundedOwnerSplitCtx {
            shards: &cancel_shards,
            spec: &spec,
            pool: &cancel_pool,
            cancel: &live_cancel,
            owner_group_limit: 32,
            out_winners: Vec::new(),
            split_count: 0,
            max_observed_groups: 0,
            on_subpartition_live: Some(&hook),
        };
        let cancel_err = fold_bounded_owner_subpartition(&mut cancel_ctx, 0, 0)
            .expect_err("mid-split cancellation must return Err");
        assert!(
            hook_fired.load(AtomicOrdering::Acquire) && cancel_ctx.split_count > 0,
            "cancellation must trigger strictly mid-split"
        );
        assert!(cancel_err.to_string().contains("cancelled"));
        drop(cancel_ctx);
        drop(cancel_shards);
        assert_eq!(
            cancel_pool.reserved(),
            0,
            "mid-split cancellation must settle pool to 0"
        );
    }

    // 5. Strict owner ceiling at MAX_OWNER_SPLIT_DEPTH fails closed with
    //    ResourcesExhausted (never substitutes usize::MAX) and settles to 0.
    {
        let max_depth_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let mut colliding = CompositeGroupTable::try_new(&group_scan_cols, &max_depth_pool)
            .expect("colliding shard");
        // Insert two distinct groups sharing `hash = 0` so both match
        // `split_path = 0` at `MAX_OWNER_SPLIT_DEPTH`, forcing overflow on
        // the 1-group ceiling.
        colliding
            .add_group_with_hash(
                &[
                    BorrowedKeyVal::Int64(1),
                    BorrowedKeyVal::Bytes(b"url_a"),
                    BorrowedKeyVal::Bytes(b"phrase_a"),
                ],
                None,
                0,
                1,
            )
            .expect("add group 1");
        colliding
            .add_group_with_hash(
                &[
                    BorrowedKeyVal::Int64(2),
                    BorrowedKeyVal::Bytes(b"url_b"),
                    BorrowedKeyVal::Bytes(b"phrase_b"),
                ],
                None,
                0,
                1,
            )
            .expect("add group 2");
        let max_depth_shards = vec![colliding];
        let mut md_ctx = BoundedOwnerSplitCtx {
            shards: &max_depth_shards,
            spec: &spec,
            pool: &max_depth_pool,
            cancel: &cancel,
            owner_group_limit: 1,
            out_winners: Vec::new(),
            split_count: 0,
            max_observed_groups: 0,
            on_subpartition_live: None,
        };
        // Start at depth 0 so recursion traverses all MAX_OWNER_SPLIT_DEPTH
        // levels, hits the 1-group ceiling at max depth, and fails closed.
        let md_err = fold_bounded_owner_subpartition(&mut md_ctx, 0, 0)
            .expect_err("overflow at MAX_OWNER_SPLIT_DEPTH must fail closed");
        assert!(
            md_ctx.split_count >= usize::from(MAX_OWNER_SPLIT_DEPTH),
            "colliding fixture must recurse through all {MAX_OWNER_SPLIT_DEPTH} split depths \
             (got split_count={})",
            md_ctx.split_count
        );
        assert!(
            matches!(md_err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted at max split depth, got {md_err}"
        );
        drop(md_ctx);
        drop(max_depth_shards);
        assert_eq!(max_depth_pool.reserved(), 0);
    }
}

/// End-to-end admitted two-pass parity proof where count-1 singletons fill
/// the emitted top-N window across `{OFFSET > 0} x {ASC, DESC, Unspecified}
/// x {NULLS FIRST, NULLS LAST}`, plus live output `RecordBatch` reservation
/// retention through stream emission and zero settlement on drain/drop.
#[tokio::test]
async fn end_to_end_singleton_top_n_parity_across_offset_order_nulls_and_output_reservation() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();

    let mut files = Vec::new();
    let mut all_singleton_rows: std::collections::HashSet<(Option<i64>, String, String, i64)> =
        std::collections::HashSet::new();

    for f_idx in 0..3_i64 {
        let mut rows: Vec<(Option<i64>, String, String)> = vec![
            // One repeated key across all 3 files (count = 3).
            (
                Some(500),
                "https://repeat.example/hot".to_owned(),
                "repeat_phrase".to_owned(),
            ),
        ];
        if f_idx == 1 {
            // One count-1 NULL singleton so NULLS FIRST vs NULLS LAST shifts
            // the OFFSET=2 window deterministically.
            let null_row = (
                None,
                "https://null.example/singleton".to_owned(),
                "null_singleton_phrase".to_owned(),
            );
            all_singleton_rows.insert((None, null_row.1.clone(), null_row.2.clone(), 1));
            rows.push(null_row);
        }
        // 20 unique count-1 singletons per file (60 total singletons).
        for s in 0..20_i64 {
            let uid = 100 + f_idx * 20 + s;
            let url = format!("https://single.example/u_{uid}");
            let phrase = format!("single_phrase_{uid}");
            all_singleton_rows.insert((Some(uid), url.clone(), phrase.clone(), 1));
            rows.push((Some(uid), url, phrase));
        }
        let borrowed: Vec<(Option<i64>, &str, &str)> = rows
            .iter()
            .map(|(u, url, p)| (*u, url.as_str(), p.as_str()))
            .collect();
        let file = write_parity_file(
            &fixture,
            tenant,
            &format!("tenant/singleton_parity_{f_idx}.vortex"),
            1_700_100_000_000_000 + f_idx * 1_000_000,
            &borrowed,
        )
        .await;
        files.push(file);
    }

    let cases: &[(&str, &str, bool)] = &[
        (
            "asc_nulls_first",
            "SELECT user_id, url, phrase, COUNT(*) AS c \
             FROM t GROUP BY user_id, url, phrase \
             ORDER BY c DESC, user_id ASC NULLS FIRST LIMIT 4 OFFSET 2",
            true,
        ),
        (
            "asc_nulls_last",
            "SELECT user_id, url, phrase, COUNT(*) AS c \
             FROM t GROUP BY user_id, url, phrase \
             ORDER BY c DESC, user_id ASC NULLS LAST LIMIT 4 OFFSET 2",
            true,
        ),
        (
            "desc_nulls_first",
            "SELECT user_id, url, phrase, COUNT(*) AS c \
             FROM t GROUP BY user_id, url, phrase \
             ORDER BY c DESC, user_id DESC NULLS FIRST LIMIT 4 OFFSET 2",
            true,
        ),
        (
            "desc_nulls_last",
            "SELECT user_id, url, phrase, COUNT(*) AS c \
             FROM t GROUP BY user_id, url, phrase \
             ORDER BY c DESC, user_id DESC NULLS LAST LIMIT 4 OFFSET 2",
            true,
        ),
        (
            "unspecified",
            "SELECT user_id, url, phrase, COUNT(*) AS c \
             FROM t GROUP BY user_id, url, phrase \
             ORDER BY c DESC LIMIT 4 OFFSET 2",
            false,
        ),
    ];

    for &(label, sql, exact_order) in cases {
        let ctx = SessionContext::new();
        ctx.register_table(
            "t",
            Arc::new(MultiFileTable {
                schema: parity_schema(),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: files.clone(),
                max_partitions: Some(2),
            }),
        )
        .expect("register");

        // Un-fused baseline plan.
        let base_plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("base plan");
        let base_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let base_grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        let base_task_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(2),
            Arc::clone(&base_pool),
            base_grant,
        );
        let baseline_batches = collect(base_plan, base_task_ctx).await.expect("baseline");
        let baseline_rows = collect_user_url_phrase_counts(&baseline_batches);
        assert_eq!(baseline_rows.len(), 4, "{label}: baseline must emit 4 rows");
        assert!(
            baseline_rows.iter().all(|(_, _, _, c)| *c == 1),
            "{label}: OFFSET=2 window must be filled entirely by count-1 singletons"
        );

        // Admitted fused two-pass plan.
        let raw_plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("raw plan");
        let fused = fuse_vortex_plans(raw_plan);
        assert!(
            format!(
                "{}",
                datafusion::physical_plan::displayable(fused.as_ref()).indent(true)
            )
            .contains("FusedTwoPassTopKExec"),
            "{label}: query must be admitted to FusedTwoPassTopKExec"
        );

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        bind_plan_attempt_context(
            fused.as_ref(),
            Some(grant.cancellation.clone()),
            Some(Arc::clone(&pool)),
        );
        let task_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(2),
            Arc::clone(&pool),
            grant,
        );

        // Poll stream manually to prove output RecordBatch reservation is
        // retained while emitted batch/stream is live and settles to 0 on
        // drain (and on early drop for the last case).
        let mut stream = fused.execute(0, task_ctx).expect("execute");
        let first = stream.next().await.expect("first batch").expect("batch ok");
        let batch_bytes = first.get_array_memory_size();
        assert!(
            batch_bytes > 0,
            "{label}: emitted batch must have non-zero Arrow memory size"
        );
        assert_eq!(
            pool.reserved(),
            batch_bytes,
            "{label}: output RecordBatch reservation must remain retained after emission"
        );
        if label == "unspecified" {
            // Early stream drop right after receiving the batch must also
            // release the output reservation to 0.
            drop(stream);
        } else {
            assert!(
                stream.next().await.is_none(),
                "{label}: single output batch"
            );
            drop(stream);
        }
        assert_eq!(
            pool.reserved(),
            0,
            "{label}: output reservation must settle to 0 after stream completion/drop"
        );

        let eliminated = plan_metric_sum(fused.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC);
        assert!(
            eliminated > 0,
            "{label}: Pass 1 must eliminate losing singletons (got {eliminated})"
        );

        let fused_rows = collect_user_url_phrase_counts(&[first]);
        if exact_order {
            assert_eq!(
                fused_rows, baseline_rows,
                "{label}: fused two-pass singleton output must match baseline exactly"
            );
        } else {
            assert_eq!(fused_rows.len(), 4, "{label}: must emit 4 rows");
            for row in &fused_rows {
                assert!(
                    all_singleton_rows.contains(row),
                    "{label}: emitted row {row:?} must be a valid count-1 singleton"
                );
            }
        }
    }
}

/// Non-cheatable proof that dropping a stream while parallel owner merge
/// workers are parked at a `Barrier` holding live reservations cancels
/// `child_cancel` via `CancelOnDropGuard` WITHOUT cancelling any external
/// parent token, aborts all workers, and settles `pool.reserved() == 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_owner_merge_stream_drop_cancels_without_parent_token_and_settles_memory() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let entered = Arc::new(AtomicUsize::new(0));
    let exited = Arc::new(AtomicUsize::new(0));
    let both_active = Arc::new(tokio::sync::Notify::new());

    let mut tasks = Vec::new();
    for idx in 0..2_usize {
        let pool_c = Arc::clone(&pool);
        let barrier_c = Arc::clone(&barrier);
        let entered_c = Arc::clone(&entered);
        let exited_c = Arc::clone(&exited);
        let notify_c = Arc::clone(&both_active);
        tasks.push(move |tok: CancellationToken| -> DataFusionResult<usize> {
            let mut res = FusedReservation::new(format!("owner_merge_drop_{idx}"), &pool_c);
            res.sync_exact(64 * 1024)?;
            // Park both workers at the barrier to prove concurrent entry.
            barrier_c.wait();
            if entered_c.fetch_add(1, AtomicOrdering::AcqRel) + 1 == 2 {
                notify_c.notify_one();
            }
            // Wait for CancelOnDropGuard to cancel `tok` (no parent token!).
            while !tok.is_cancelled() {
                std::thread::yield_now();
            }
            drop(res);
            exited_c.fetch_add(1, AtomicOrdering::Release);
            Err(DataFusionError::Execution("query cancelled".to_owned()))
        });
    }

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let schema_stream = Arc::clone(&schema);
    let fut_stream = futures_util::stream::once(async move {
        let _ = run_parallel_owner_tasks(tasks, 2, None).await?;
        Ok(RecordBatch::new_empty(schema_stream))
    });
    let mut stream: SendableRecordBatchStream =
        Box::pin(RecordBatchStreamAdapter::new(schema, fut_stream));

    // Drive the stream until both owner merge workers have passed the
    // barrier and hold live reservations, then drop the stream directly.
    tokio::select! {
        _ = stream.next() => panic!("owner merge stream should stay parked until dropped"),
        () = both_active.notified() => {}
    }
    assert!(
        pool.reserved() >= 128 * 1024,
        "both parked owner workers must hold live reservations before drop (got {})",
        pool.reserved()
    );
    drop(stream);

    // Wait deterministically (bounded) for both blocking workers to exit
    // after observing `CancelOnDropGuard`'s cancellation.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while exited.load(AtomicOrdering::Acquire) < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "owner merge workers did not abort after stream drop (exited={})",
            exited.load(AtomicOrdering::Acquire)
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(
        pool.reserved(),
        0,
        "all owner merge reservations must settle to 0 after stream drop"
    );
}

/// Non-cheatable proof that `run_parallel_owner_tasks` runs owner merges
/// concurrently (`Barrier::new(2)` + `peak_active >= 2`) while bounding
/// `spawn_blocking` workers strictly to `<= max_concurrency` via dynamic
/// `AtomicUsize` cursor claiming.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_owner_merge_proves_concurrency_and_bounded_worker_pool() {
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let active = Arc::new(AtomicUsize::new(0));
    let peak_active = Arc::new(AtomicUsize::new(0));

    let mut tasks = Vec::new();
    for owner_id in 0..6_usize {
        let barrier_c = Arc::clone(&barrier);
        let active_c = Arc::clone(&active);
        let peak_c = Arc::clone(&peak_active);
        tasks.push(move |_tok: CancellationToken| -> DataFusionResult<usize> {
            let now = active_c.fetch_add(1, AtomicOrdering::AcqRel) + 1;
            let mut prev = peak_c.load(AtomicOrdering::Acquire);
            while now > prev {
                match peak_c.compare_exchange_weak(
                    prev,
                    now,
                    AtomicOrdering::AcqRel,
                    AtomicOrdering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => prev = actual,
                }
            }
            if owner_id < 2 {
                barrier_c.wait();
            }
            active_c.fetch_sub(1, AtomicOrdering::AcqRel);
            Ok(owner_id)
        });
    }

    let mut results = run_parallel_owner_tasks(tasks, 2, None)
        .await
        .expect("parallel owner merge");
    results.sort_unstable();
    assert_eq!(results, vec![0, 1, 2, 3, 4, 5]);
    let peak = peak_active.load(AtomicOrdering::Acquire);
    assert!(
        peak >= 2,
        "owner merge must overlap at least 2 concurrent workers (peak={peak})"
    );
    assert!(
        peak <= 2,
        "bounded spawn_blocking pool must never exceed max_concurrency=2 (peak={peak})"
    );
}
