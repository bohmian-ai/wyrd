/// Proves that dropping an active [`FusedScalarAggregateExec`] stream
/// directly — WITHOUT cancelling an external parent [`CancellationToken`]
/// and with [`ControlledObjectStore`]'s park gate left CLOSED — aborts all
/// parked in-flight workers and settles all governed memory reservations to
/// `0`.
///
/// # Panics
///
/// Panics if workers fail to overlap at the barrier/gate with live memory
/// charges, if dropping the stream fails to abort workers while the gate
/// remains closed, or if memory does not settle to zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_stream_drop_aborts_parked_workers_and_settles_memory_to_zero() {
    let tenant = DataTenantId::new_v7();
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("val", DataType::Int8, false),
    ]));
    let backing = Arc::new(InMemory::new());
    let (raw0, _, _, _) = make_test_vortex_bytes(tenant, &schema, 1, 1_024);
    let (raw1, _, _, _) = make_test_vortex_bytes(tenant, &schema, 30, 1_024);
    let p0 = "tenant/drop_live_0.vortex";
    let p1 = "tenant/drop_live_1.vortex";
    backing
        .put(&ObjectPath::from(p0), raw0.clone().into())
        .await
        .expect("put p0");
    backing
        .put(&ObjectPath::from(p1), raw1.clone().into())
        .await
        .expect("put p1");

    let two_parked = Arc::new(Notify::new());
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let hold_store = Arc::new(
        ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&backing) as Arc<dyn ObjectStore>,
            2,
        )
        .with_park_gate(2, Arc::clone(&two_parked), release_rx),
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let runtime_env = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build()
            .expect("runtime env"),
    );
    runtime_env.register_object_store(
        ObjectStoreUrl::parse("memory://scalar-test")
            .expect("url")
            .as_ref(),
        Arc::clone(&hold_store) as Arc<dyn ObjectStore>,
    );
    // Plain TaskContext with NO external parent CancellationToken bound.
    let ctx = Arc::new(
        TaskContext::default()
            .with_session_config(SessionConfig::new().with_target_partitions(2))
            .with_runtime(runtime_env),
    );
    let exec = build_scalar_exec(
        schema,
        vec![FileGroup::new(vec![
            PartitionedFile::new(p0, raw0.len() as u64),
            PartitionedFile::new(p1, raw1.len() as u64),
        ])],
        AggregateOutputMode::Single,
    );

    let mut stream = exec.execute(0, ctx).expect("execute");
    {
        let notified = two_parked.notified();
        tokio::pin!(notified);
        let next_fut = stream.next();
        tokio::pin!(next_fut);
        tokio::select! {
            biased;
            res = tokio::time::timeout(Duration::from_secs(5), &mut notified) => {
                res.expect("two workers must pass barrier and park at closed gate");
            }
            item = &mut next_fut => {
                panic!("stream resolved unexpectedly while park gate remained closed: {item:?}");
            }
        }
    }

    assert!(
        hold_store.peak_active() >= 2,
        "two workers must have overlapped at the barrier, got peak_active={}",
        hold_store.peak_active()
    );
    assert_eq!(
        hold_store.current_active(),
        2,
        "both workers must still be parked inside ControlledObjectStore before drop(stream)"
    );
    assert!(
        pool.reserved() >= 2 * MIN_SCRATCH_RESERVATION_BYTES,
        "both parked workers must hold live memory reservations before drop(stream), got {} B",
        pool.reserved()
    );

    // Drop the active stream directly with the park gate still CLOSED and
    // no external parent token cancellation.
    drop(stream);

    let settled = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if hold_store.current_active() == 0 && pool.reserved() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        settled.is_ok(),
        "active stream drop must abort parked workers and settle memory to 0 without opening gate (active={}, reserved={})",
        hold_store.current_active(),
        pool.reserved()
    );
    assert_eq!(hold_store.current_active(), 0);
    assert_eq!(pool.reserved(), 0);

    // Keep `release_tx` alive past teardown assertions so the park gate
    // remained closed the entire time.
    drop(release_tx);
}

/// Verifies `Q01` (`SELECT COUNT(*) WHERE adv_engine_id <> 0`) exact `Zoned`
/// summary path skips all-zero, all-null, and all-nonzero zones and decodes
/// ONLY mixed zones — even when the file is repartitioned into contiguous
/// `0..size` byte ranges.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zoned_summary_q01_not_eq_zero_skips_pure_zones_and_decodes_only_mixed() {
    use std::num::NonZeroUsize;

    use datafusion::datasource::listing::FileRange;
    use datafusion::datasource::physical_plan::FileSource;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_plan::filter_pushdown::PushedDown;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, StructArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

    let vx_session = oracle_vortex_session();
    let zone_len = 512_usize;
    // 5 zones x 512 rows = 2,560 rows:
    // Zone 0: all 0s -> skipped (contributes 0)
    // Zone 1: all >0 with 100 NULLs -> skipped (contributes 412)
    // Zone 2: all NULLs -> skipped (contributes 0)
    // Zone 3: all <0 -> skipped (contributes 512)
    // Zone 4: mixed (0, 7, NULL) -> decoded!
    let mut vals: Vec<Option<i16>> = Vec::with_capacity(zone_len * 5);
    for _ in 0..zone_len {
        vals.push(Some(0));
    }
    for i in 0..zone_len {
        vals.push(if i < 100 { None } else { Some(5) });
    }
    for _ in 0..zone_len {
        vals.push(None);
    }
    for _ in 0..zone_len {
        vals.push(Some(-3));
    }
    for i in 0..zone_len {
        vals.push(match i % 3 {
            0 => Some(0),
            1 => Some(7),
            _ => None,
        });
    }
    let expected_count = i64::try_from(
        vals.iter()
            .filter(|v| matches!(v, Some(x) if *x != 0))
            .count(),
    )
    .expect("count fits i64");

    let struct_arr = StructArray::try_new(
        FieldNames::from(["adv_engine_id"]),
        vec![PrimitiveArray::from_option_iter(vals).into_array()],
        zone_len * 5,
        Validity::NonNullable,
    )
    .expect("struct");

    let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
    let chunked_flat: Arc<dyn LayoutStrategy> =
        Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
    let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
        chunked_flat,
        Arc::clone(&flat),
        ZonedLayoutOptions {
            block_size: NonZeroUsize::new(zone_len).expect("non-zero"),
            ..ZonedLayoutOptions::default()
        },
    ));
    let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
        zoned,
        RepartitionWriterOptions {
            block_size_minimum: 0,
            block_len_multiple: zone_len,
            block_size_target: None,
            canonicalize: false,
        },
    ));
    let root_strategy: Arc<dyn LayoutStrategy> =
        Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));
    let mut raw = Vec::new();
    vx_session
        .write_options()
        .with_strategy(root_strategy)
        .write(&mut raw, struct_arr.into_array().to_array_stream())
        .await
        .expect("write zoned");

    let file_size = raw.len() as u64;
    let mid = i64::try_from(file_size / 2).expect("mid");
    let end = i64::try_from(file_size).expect("end");

    let store = Arc::new(InMemory::new());
    let path = "q01/part-0.vortex";
    store
        .put(&ObjectPath::from(path), raw.into())
        .await
        .expect("put");

    let schema = Arc::new(Schema::new(vec![Field::new(
        "adv_engine_id",
        DataType::Int16,
        true,
    )]));
    let base_source = VortexSource::new(Arc::clone(&schema).into(), vx_session);
    let pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("adv_engine_id", 0)),
        Operator::NotEq,
        Arc::new(Literal::new(ScalarValue::Int16(Some(0)))),
    ));
    let pushed = FileSource::try_pushdown_filters(
        &base_source,
        vec![pred],
        &datafusion::config::ConfigOptions::default(),
    )
    .expect("pushdown");
    assert!(
        pushed.filters.iter().all(|p| matches!(p, PushedDown::Yes)),
        "VortexSource must accept adv_engine_id <> 0"
    );
    let vortex_source = Arc::new(
        pushed
            .updated_node
            .expect("updated")
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone(),
    );

    // Repartition into 2 contiguous 0..size byte-range slices.
    let mut s0 = PartitionedFile::new(path, file_size);
    s0.range = Some(FileRange { start: 0, end: mid });
    let mut s1 = PartitionedFile::new(path, file_size);
    s1.range = Some(FileRange { start: mid, end });

    let fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://q01-test").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![s0]), FileGroup::new(vec![s1])])
    .build();

    let out_schema = Arc::new(Schema::new(vec![Field::new("cnt", DataType::Int64, false)]));
    let exec = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        file_scan_config: fsc,
        vortex_source,
        needed_scan_cols: Vec::new(),
        col_to_aggs: Vec::new(),
        aggs: vec![ScalarAggKind::CountStar],
        output_mode: AggregateOutputMode::Single,
        output_schema: out_schema,
        has_filter: true,
    }));

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let runtime_env = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build()
            .expect("runtime"),
    );
    runtime_env.register_object_store(
        ObjectStoreUrl::parse("memory://q01-test")
            .expect("url")
            .as_ref(),
        store,
    );
    let task_ctx = Arc::new(
        TaskContext::default()
            .with_session_config(SessionConfig::new().with_target_partitions(2))
            .with_runtime(runtime_env),
    );

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("collect");
    assert_eq!(batches.len(), 1);
    let got = batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt")
        .value(0);
    assert_eq!(got, expected_count, "Q01 mixed-zone COUNT(*) must be exact");
    assert_eq!(pool.reserved(), 0, "pool must settle to 0");
}

/// Verifies `Q02`/`Q03` unfiltered exact `Zoned` / file-stats summary
/// answers `COUNT(*)`, `SUM`, `AVG` (including `SumI128 > i64::MAX`),
/// `MIN`, `MAX`, and all-null files with ZERO tile decodes
/// (`prepared_tiles_consumed == 0`), AND falls back cleanly to tile scan on
/// `SUM(i64)` overflow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zoned_summary_q02_q03_unfiltered_exact_stats_and_overflow_fallback() {
    use datafusion::datasource::listing::FileRange;
    use datafusion::datasource::physical_plan::FileSource;

    let schema = Arc::new(Schema::new(vec![
        Field::new("adv_engine_id", DataType::Int16, true),
        Field::new("resolution_width", DataType::Int32, true),
        Field::new("user_id", DataType::Int64, true),
    ]));

    // File 0: normal values + huge `user_id` values whose sum exceeds `i64::MAX`.
    let n0 = 100_usize;
    let adv0: Vec<Option<i16>> = (0..n0)
        .map(|i| (i % 5 != 0).then(|| i16::try_from(i % 10).expect("fits i16")))
        .collect();
    let res0: Vec<Option<i32>> = (0..n0)
        .map(|i| (i % 7 != 0).then(|| 1000 + i32::try_from(i).expect("fits i32")))
        .collect();
    let uid0: Vec<Option<i64>> = (0..n0)
        .map(|i| (i % 10 != 0).then(|| (i64::MAX / 20) + i64::try_from(i).expect("fits i64")))
        .collect();

    // File 1: all-null file.
    let n1 = 32_usize;
    let adv1: Vec<Option<i16>> = vec![None; n1];
    let res1: Vec<Option<i32>> = vec![None; n1];
    let uid1: Vec<Option<i64>> = vec![None; n1];

    let expected_count_star = i64::try_from(n0 + n1).expect("fits i64");
    let expected_adv_sum: i64 = adv0.iter().flatten().map(|&v| i64::from(v)).sum();
    let res_non_null: Vec<i32> = res0.iter().flatten().copied().collect();
    let expected_res_avg =
        res_non_null.iter().map(|&v| f64::from(v)).sum::<f64>() / (res_non_null.len() as f64);
    let uid_non_null: Vec<i64> = uid0.iter().flatten().copied().collect();
    let expected_uid_sum_i128: i128 = uid_non_null.iter().map(|&v| i128::from(v)).sum();
    assert!(
        expected_uid_sum_i128 > i128::from(i64::MAX),
        "test fixture user_id sum must exceed i64::MAX"
    );
    let expected_uid_avg = (expected_uid_sum_i128 as f64) / (uid_non_null.len() as f64);
    let expected_uid_min = *uid_non_null.iter().min().expect("min");
    let expected_uid_max = *uid_non_null.iter().max().expect("max");
    let expected_uid_wrap_sum: i64 = uid_non_null.iter().copied().fold(0_i64, i64::wrapping_add);

    let tenant = DataTenantId::new_v7();
    let write_part = |adv: Vec<Option<i16>>, res: Vec<Option<i32>>, uid: Vec<Option<i64>>| {
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(arrow::array::Int16Array::from(adv)),
                Arc::new(arrow::array::Int32Array::from(res)),
                Arc::new(Int64Array::from(uid)),
            ],
        )
        .expect("batch");
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::<u8>::new(),
            &schema,
            "q02_q03",
            VortexWriterOptions::default(),
        )
        .expect("writer");
        writer.write(&batch).expect("write");
        let (_, _, bytes) = writer.finish(tenant, None).expect("finish");
        bytes
    };

    let raw0 = write_part(adv0, res0, uid0);
    let raw1 = write_part(adv1, res1, uid1);

    let store = Arc::new(InMemory::new());
    store
        .put(&ObjectPath::from("q02_q03/f0.vortex"), raw0.clone().into())
        .await
        .expect("put f0");
    store
        .put(&ObjectPath::from("q02_q03/f1.vortex"), raw1.clone().into())
        .await
        .expect("put f1");

    // Repartition f0 into 2 contiguous 0..size slices to verify coalescing.
    let s0 = raw0.len() as u64;
    let m0 = i64::try_from(s0 / 2).expect("m0");
    let e0 = i64::try_from(s0).expect("e0");
    let mut f0_a = PartitionedFile::new("q02_q03/f0.vortex", s0);
    f0_a.range = Some(FileRange { start: 0, end: m0 });
    let mut f0_b = PartitionedFile::new("q02_q03/f0.vortex", s0);
    f0_b.range = Some(FileRange { start: m0, end: e0 });
    let f1 = PartitionedFile::new("q02_q03/f1.vortex", raw1.len() as u64);

    let vx_session = oracle_vortex_session();
    let vortex_source = Arc::new(VortexSource::new(Arc::clone(&schema).into(), vx_session));
    let fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://q02-q03").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![
        FileGroup::new(vec![f0_a, f1]),
        FileGroup::new(vec![f0_b]),
    ])
    .build();

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let runtime_env = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build()
            .expect("runtime"),
    );
    runtime_env.register_object_store(
        ObjectStoreUrl::parse("memory://q02-q03")
            .expect("url")
            .as_ref(),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
    );
    let task_ctx = Arc::new(
        TaskContext::default()
            .with_session_config(SessionConfig::new().with_target_partitions(2))
            .with_runtime(runtime_env),
    );

    // 1. Q02 + Q03 combined: COUNT(*), SUM(adv), AVG(res), AVG(uid), MIN(uid), MAX(uid).
    let aggs = vec![
        ScalarAggKind::CountStar,
        ScalarAggKind::Sum {
            col_idx: 0,
            input_type: DataType::Int16,
            output_type: DataType::Int64,
            input_nullable: true,
        },
        ScalarAggKind::Avg {
            col_idx: 1,
            input_type: DataType::Int32,
            input_nullable: true,
        },
        ScalarAggKind::Avg {
            col_idx: 2,
            input_type: DataType::Int64,
            input_nullable: true,
        },
        ScalarAggKind::Min {
            col_idx: 2,
            data_type: DataType::Int64,
            input_nullable: true,
        },
        ScalarAggKind::Max {
            col_idx: 2,
            data_type: DataType::Int64,
            input_nullable: true,
        },
    ];
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("cnt", DataType::Int64, false),
        Field::new("sum_adv", DataType::Int64, true),
        Field::new("avg_res", DataType::Float64, true),
        Field::new("avg_uid", DataType::Float64, true),
        Field::new("min_uid", DataType::Int64, true),
        Field::new("max_uid", DataType::Int64, true),
    ]));
    let exec = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        file_scan_config: fsc.clone(),
        vortex_source: Arc::clone(&vortex_source),
        needed_scan_cols: vec![0, 1, 2],
        col_to_aggs: FusedScalarSpec::build_col_to_aggs(3, &aggs),
        aggs,
        output_mode: AggregateOutputMode::Single,
        output_schema: out_schema,
        has_filter: false,
    }));

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let batches = collect(
        Arc::clone(&exec) as Arc<dyn ExecutionPlan>,
        Arc::clone(&task_ctx),
    )
    .await
    .expect("collect q02/q03");
    let rb = &batches[0];
    assert_eq!(
        rb.column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt")
            .value(0),
        expected_count_star
    );
    assert_eq!(
        rb.column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum_adv")
            .value(0),
        expected_adv_sum
    );
    assert!(
        (rb.column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avg_res")
            .value(0)
            - expected_res_avg)
            .abs()
            < 1e-9
    );
    assert!(
        (rb.column(3)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avg_uid")
            .value(0)
            - expected_uid_avg)
            .abs()
            / expected_uid_avg.abs()
            < 1e-12
    );
    assert_eq!(
        rb.column(4)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("min_uid")
            .value(0),
        expected_uid_min
    );
    assert_eq!(
        rb.column(5)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("max_uid")
            .value(0),
        expected_uid_max
    );
    let tiles_q02_q03 = exec
        .metrics()
        .expect("metrics")
        .sum_by_name(PREPARED_TILES_CONSUMED_METRIC)
        .map_or(0, |v| v.as_usize());
    assert_eq!(
        tiles_q02_q03, 0,
        "Q02/Q03 exact Zoned/file stats must answer with 0 tile decodes"
    );

    // 2. Overflow fallback: SUM(user_id) exceeds i64::MAX -> must fall back
    //    cleanly to tile scan and match DataFusion wrapping Int64 sum.
    let overflow_aggs = vec![ScalarAggKind::Sum {
        col_idx: 0,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: true,
    }];
    let overflow_exec = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        file_scan_config: fsc,
        vortex_source,
        needed_scan_cols: vec![2],
        col_to_aggs: vec![vec![0]],
        aggs: overflow_aggs,
        output_mode: AggregateOutputMode::Single,
        output_schema: Arc::new(Schema::new(vec![Field::new(
            "sum_uid",
            DataType::Int64,
            true,
        )])),
        has_filter: false,
    }));
    let overflow_batches = collect(
        Arc::clone(&overflow_exec) as Arc<dyn ExecutionPlan>,
        task_ctx,
    )
    .await
    .expect("collect overflow");
    assert_eq!(
        overflow_batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum_uid")
            .value(0),
        expected_uid_wrap_sum
    );
    let overflow_tiles = overflow_exec
        .metrics()
        .expect("metrics")
        .sum_by_name(PREPARED_TILES_CONSUMED_METRIC)
        .map_or(0, |v| v.as_usize());
    assert!(
        overflow_tiles > 0,
        "i64 SUM overflow must fall back to tile scan, got tiles={overflow_tiles}"
    );
    assert_eq!(pool.reserved(), 0, "pool must settle to 0");

    // 3. Tight MemoryPool pre-admission: a 64-byte pool cannot admit
    //    zoned_sched_res or scheduler and must fail cleanly with 0 reserved.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let tight_rt = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&tight_pool))
            .build()
            .expect("tight runtime"),
    );
    tight_rt.register_object_store(
        ObjectStoreUrl::parse("memory://q02-q03")
            .expect("url")
            .as_ref(),
        store,
    );
    let tight_ctx = Arc::new(
        TaskContext::default()
            .with_session_config(SessionConfig::new().with_target_partitions(2))
            .with_runtime(tight_rt),
    );
    let err = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, tight_ctx)
        .await
        .expect_err("64 B pool must reject scalar execution");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted under 64 B pool, got {err:?}"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "tight pool must settle to 0 after pre-admission refusal"
    );
}

/// Verifies that `FusedScalarAggregateExec` opens and scans each file once
/// per claim rather than once per morsel or once per mixed zone:
///
/// 1. A `Zoned` file with 4 non-contiguous mixed zones under `col <> 0`
///    (`Q01` pattern) opens and builds a scan exactly once (`files_opened == 1`,
///    `scans_built == 1`) instead of 4 times.
/// 2. A multi-morsel `VortexAccessPlan` row-range file with 16 atomic
///    morsel units across 2 workers (`startup_claim_units = 2`, 8 claims)
///    opens and builds a scan once per claim (`files_opened == 8`,
///    `scans_built == 8`) instead of once per morsel (`16`).
///
/// # Panics
///
/// Panics if fixture construction, execution, or metric/count assertions fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_morsel_and_multi_mixed_zone_scan_once_per_claim() {
    use std::num::NonZeroUsize;

    use datafusion::datasource::physical_plan::FileSource;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_plan::filter_pushdown::PushedDown;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{ConstantArray, PrimitiveArray, StructArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

    let vx_session = oracle_vortex_session();
    let store = Arc::new(InMemory::new());

    // Part 1: 1 Zoned file with 8 zones (4 non-contiguous mixed zones
    // interleaved with 4 pure-zero / pure-nonzero zones).
    let zone_len = 512_usize;
    let mut vals: Vec<Option<i16>> = Vec::with_capacity(zone_len * 8);
    for z in 0..8_usize {
        if z % 2 == 0 {
            // Mixed zone: 0, 5, NULL.
            for i in 0..zone_len {
                vals.push(match i % 3 {
                    0 => Some(0),
                    1 => Some(5),
                    _ => None,
                });
            }
        } else if z == 1 || z == 5 {
            // Pure zero zone -> skipped.
            for _ in 0..zone_len {
                vals.push(Some(0));
            }
        } else {
            // Pure nonzero zone -> answered from zone stats.
            for _ in 0..zone_len {
                vals.push(Some(9));
            }
        }
    }
    let expected_q01 = i64::try_from(
        vals.iter()
            .filter(|v| matches!(v, Some(x) if *x != 0))
            .count(),
    )
    .expect("fits i64");

    let struct_arr = StructArray::try_new(
        FieldNames::from(["adv_engine_id"]),
        vec![PrimitiveArray::from_option_iter(vals).into_array()],
        zone_len * 8,
        Validity::NonNullable,
    )
    .expect("struct");

    let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
    let chunked_flat: Arc<dyn LayoutStrategy> =
        Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
    let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
        chunked_flat,
        Arc::clone(&flat),
        ZonedLayoutOptions {
            block_size: NonZeroUsize::new(zone_len).expect("non-zero"),
            ..ZonedLayoutOptions::default()
        },
    ));
    let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
        zoned,
        RepartitionWriterOptions {
            block_size_minimum: 0,
            block_len_multiple: zone_len,
            block_size_target: None,
            canonicalize: false,
        },
    ));
    let root_strategy: Arc<dyn LayoutStrategy> =
        Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));
    let mut raw_q01 = Vec::new();
    vx_session
        .write_options()
        .with_strategy(root_strategy)
        .write(&mut raw_q01, struct_arr.into_array().to_array_stream())
        .await
        .expect("write zoned");
    let q01_size = u64::try_from(raw_q01.len()).expect("fits u64");
    let q01_path = "multi_claim/q01_mixed.vortex";
    store
        .put(&ObjectPath::from(q01_path), raw_q01.into())
        .await
        .expect("put q01");

    let schema = Arc::new(Schema::new(vec![Field::new(
        "adv_engine_id",
        DataType::Int16,
        true,
    )]));
    let base_source = VortexSource::new(Arc::clone(&schema).into(), vx_session.clone());
    let pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("adv_engine_id", 0)),
        Operator::NotEq,
        Arc::new(Literal::new(ScalarValue::Int16(Some(0)))),
    ));
    let pushed = FileSource::try_pushdown_filters(
        &base_source,
        vec![pred],
        &datafusion::config::ConfigOptions::default(),
    )
    .expect("pushdown");
    assert!(pushed.filters.iter().all(|p| matches!(p, PushedDown::Yes)));
    let vortex_source = Arc::new(
        pushed
            .updated_node
            .expect("updated")
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone(),
    );
    let fsc_q01 = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://multi-claim").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
        q01_path, q01_size,
    )])])
    .build();
    let out_schema = Arc::new(Schema::new(vec![Field::new("cnt", DataType::Int64, false)]));
    let exec_q01 = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        file_scan_config: fsc_q01,
        vortex_source: Arc::clone(&vortex_source),
        needed_scan_cols: Vec::new(),
        col_to_aggs: Vec::new(),
        aggs: vec![ScalarAggKind::CountStar],
        output_mode: AggregateOutputMode::Single,
        output_schema: Arc::clone(&out_schema),
        has_filter: true,
    }));

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let runtime_env = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build()
            .expect("runtime"),
    );
    runtime_env.register_object_store(
        ObjectStoreUrl::parse("memory://multi-claim")
            .expect("url")
            .as_ref(),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
    );
    let task_ctx = Arc::new(
        TaskContext::default()
            .with_session_config(SessionConfig::new().with_target_partitions(2))
            .with_runtime(Arc::clone(&runtime_env)),
    );

    let batches = collect(
        Arc::clone(&exec_q01) as Arc<dyn ExecutionPlan>,
        Arc::clone(&task_ctx),
    )
    .await
    .expect("collect q01");
    let got_q01 = batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt")
        .value(0);
    assert_eq!(
        got_q01, expected_q01,
        "multi-mixed-zone COUNT(*) must be exact"
    );
    let metrics_q01 = exec_q01.metrics().expect("q01 metrics");
    assert_eq!(
        metrics_q01
            .sum_by_name(FILES_OPENED_METRIC)
            .map(|m| m.as_usize()),
        Some(1),
        "4 non-contiguous mixed zones in 1 file must open the file once, not 4 times"
    );
    assert_eq!(
        metrics_q01
            .sum_by_name(SCANS_BUILT_METRIC)
            .map(|m| m.as_usize()),
        Some(1),
        "4 non-contiguous mixed zones in 1 file must build 1 scan, not 4"
    );
    drop(batches);
    assert_eq!(pool.reserved(), 0);

    // Part 2: 1 file with 16 atomic row-morsel units (16 * 262,144 = 4,194,304 rows)
    // under target_partitions = 2 -> startup_claim_units(16, 2, 1, 64) = 2 ->
    // 8 claims of 2 units each. Coalescing each claim opens/scans <= 8 times
    // instead of 16 times (once per morsel unit).
    let total_rows = 16 * 262_144_usize;
    let const_col = ConstantArray::new(1_i16, total_rows).into_array();
    let big_struct = StructArray::try_new(
        FieldNames::from(["adv_engine_id"]),
        vec![const_col],
        total_rows,
        Validity::NonNullable,
    )
    .expect("big struct");
    let mut raw_big = Vec::new();
    vx_session
        .write_options()
        .write(&mut raw_big, big_struct.into_array().to_array_stream())
        .await
        .expect("write big constant file");
    let big_size = u64::try_from(raw_big.len()).expect("fits u64");
    let big_path = "multi_claim/big_16_units.vortex";
    store
        .put(&ObjectPath::from(big_path), raw_big.into())
        .await
        .expect("put big");

    let mut big_pf = PartitionedFile::new(big_path, big_size);
    big_pf.extensions.insert(
        VortexAccessPlan::default().with_row_range(0..u64::try_from(total_rows).expect("u64")),
    );
    let fsc_big = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://multi-claim").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![big_pf])])
    .build();
    let exec_big = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        file_scan_config: fsc_big,
        vortex_source,
        needed_scan_cols: Vec::new(),
        col_to_aggs: Vec::new(),
        aggs: vec![ScalarAggKind::CountStar],
        output_mode: AggregateOutputMode::Single,
        output_schema: out_schema,
        has_filter: true,
    }));

    let batches_big = collect(Arc::clone(&exec_big) as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("collect big");
    let got_big = batches_big[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt")
        .value(0);
    assert_eq!(
        got_big,
        i64::try_from(total_rows).expect("fits i64"),
        "multi-morsel COUNT(*) must be exact"
    );
    let metrics_big = exec_big.metrics().expect("big metrics");
    let opens_big = metrics_big
        .sum_by_name(FILES_OPENED_METRIC)
        .map_or(0, |m| m.as_usize());
    let scans_big = metrics_big
        .sum_by_name(SCANS_BUILT_METRIC)
        .map_or(0, |m| m.as_usize());
    assert_eq!(
        opens_big, 8,
        "16 units with startup_claim_units=2 must open once per claim (8), not once per morsel (16)"
    );
    assert_eq!(
        scans_big, 8,
        "16 units with startup_claim_units=2 must build 1 scan per claim (8), not once per morsel (16)"
    );
    drop(batches_big);
    assert_eq!(pool.reserved(), 0);
}
