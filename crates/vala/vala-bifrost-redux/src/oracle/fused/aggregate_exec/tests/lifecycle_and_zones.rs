/// Polls `stream` until `two_parked` fires, failing immediately if the stream
/// resolves unexpectedly while the park gate remains closed.
///
/// # Panics
///
/// Panics if the workers do not park within 5 seconds or if `stream` finishes
/// while parked.
async fn await_two_parked_on_stream(two_parked: &Notify, stream: &mut SendableRecordBatchStream) {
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

/// Polls until `hold_store` has zero active reads and `pool` has zero reserved
/// bytes, timing out after 5 seconds.
///
/// # Panics
///
/// Panics if parked workers or memory reservations fail to settle to zero.
async fn wait_for_store_and_pool_settlement(
    hold_store: &ControlledObjectStore,
    pool: &Arc<dyn MemoryPool>,
) {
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
}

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
    let schema = test_ts_val_schema();
    let backing = Arc::new(InMemory::new());
    let file_groups = put_two_live_vortex_files(
        &backing,
        tenant,
        &schema,
        "tenant/drop_live_0.vortex",
        "tenant/drop_live_1.vortex",
    )
    .await;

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
    // Plain TaskContext with NO external parent CancellationToken bound.
    let ctx = build_test_task_ctx(
        "memory://scalar-test",
        Arc::clone(&hold_store) as Arc<dyn ObjectStore>,
        Arc::clone(&pool),
        2,
    );
    let exec = build_scalar_exec(schema, file_groups, AggregateOutputMode::Single);

    let mut stream = exec.execute(0, ctx).expect("execute");
    await_two_parked_on_stream(&two_parked, &mut stream).await;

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
    wait_for_store_and_pool_settlement(&hold_store, &pool).await;

    // Keep `release_tx` alive past teardown assertions so the park gate
    // remained closed the entire time.
    drop(release_tx);
}

/// Writes `vals` as a single nullable `adv_engine_id: Int16` column encoded
/// with a `Zoned` layout of `zone_len`-row blocks and returns the raw Vortex
/// file bytes.
///
/// # Panics
///
/// Panics if `zone_len` is zero, struct creation fails, or Vortex writing fails.
async fn write_zoned_adv_engine_vortex(
    vx_session: &VortexSession,
    vals: Vec<Option<i16>>,
    zone_len: usize,
) -> Vec<u8> {
    use std::num::NonZeroUsize;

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

    let len = vals.len();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["adv_engine_id"]),
        vec![PrimitiveArray::from_option_iter(vals).into_array()],
        len,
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
    raw
}

/// Constructs a [`VortexSource`] over nullable `adv_engine_id: Int16` with the
/// pushed-down predicate `adv_engine_id <> 0`.
///
/// # Panics
///
/// Panics if filter pushdown fails or does not accept `adv_engine_id <> 0`.
fn build_adv_engine_not_eq_zero_source(vx_session: VortexSession) -> Arc<VortexSource> {
    use datafusion::datasource::physical_plan::FileSource;
    use datafusion::physical_plan::filter_pushdown::PushedDown;

    let schema = Arc::new(Schema::new(vec![Field::new(
        "adv_engine_id",
        DataType::Int16,
        true,
    )]));
    let base_source = VortexSource::new(schema.into(), vx_session);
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
    Arc::new(
        pushed
            .updated_node
            .expect("updated")
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone(),
    )
}

/// Builds a filtered `COUNT(*)` [`FusedScalarAggregateExec`] over `file_groups`
/// at `url` using `vortex_source`.
///
/// # Panics
///
/// Panics if `url` fails to parse as an [`ObjectStoreUrl`].
fn build_q01_count_star_exec(
    url: &str,
    vortex_source: Arc<VortexSource>,
    file_groups: Vec<FileGroup>,
) -> Arc<FusedScalarAggregateExec> {
    use datafusion::datasource::physical_plan::FileSource;

    let fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse(url).expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn FileSource>,
    )
    .with_file_groups(file_groups)
    .build();
    let out_schema = Arc::new(Schema::new(vec![Field::new("cnt", DataType::Int64, false)]));
    Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        file_scan_config: fsc,
        vortex_source,
        needed_scan_cols: Vec::new(),
        col_to_aggs: Vec::new(),
        aggs: vec![ScalarAggKind::CountStar],
        output_mode: AggregateOutputMode::Single,
        output_schema: out_schema,
        has_filter: true,
    }))
}

/// Builds the 5-zone `Q01` fixture values (all-zero, positive-with-nulls,
/// all-null, all-negative, and mixed) and returns `(vals, expected_nonzero_count)`.
///
/// # Panics
///
/// Panics if the non-zero row count overflows `i64`.
fn build_q01_five_zone_values(zone_len: usize) -> (Vec<Option<i16>>, i64) {
    let mut vals: Vec<Option<i16>> = Vec::with_capacity(zone_len * 5);
    vals.extend(std::iter::repeat_n(Some(0), zone_len));
    vals.extend((0..zone_len).map(|i| if i < 100 { None } else { Some(5) }));
    vals.extend(std::iter::repeat_n(None, zone_len));
    vals.extend(std::iter::repeat_n(Some(-3), zone_len));
    vals.extend((0..zone_len).map(|i| match i % 3 {
        0 => Some(0),
        1 => Some(7),
        _ => None,
    }));
    let expected_count = i64::try_from(
        vals.iter()
            .filter(|v| matches!(v, Some(x) if *x != 0))
            .count(),
    )
    .expect("count fits i64");
    (vals, expected_count)
}

/// Verifies `Q01` (`SELECT COUNT(*) WHERE adv_engine_id <> 0`) exact `Zoned`
/// summary path skips all-zero, all-null, and all-nonzero zones and decodes
/// ONLY mixed zones — even when the file is repartitioned into contiguous
/// `0..size` byte ranges.
///
/// # Panics
///
/// Panics if fixture construction, filter pushdown, count parity, or memory
/// settlement fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zoned_summary_q01_not_eq_zero_skips_pure_zones_and_decodes_only_mixed() {
    use datafusion::datasource::listing::FileRange;

    let vx_session = oracle_vortex_session();
    let zone_len = 512_usize;
    let (vals, expected_count) = build_q01_five_zone_values(zone_len);
    let raw = write_zoned_adv_engine_vortex(&vx_session, vals, zone_len).await;

    let file_size = raw.len() as u64;
    let mid = i64::try_from(file_size / 2).expect("mid");
    let end = i64::try_from(file_size).expect("end");

    let store = Arc::new(InMemory::new());
    let path = "q01/part-0.vortex";
    store
        .put(&ObjectPath::from(path), raw.into())
        .await
        .expect("put");

    let vortex_source = build_adv_engine_not_eq_zero_source(vx_session);

    // Repartition into 2 contiguous 0..size byte-range slices.
    let mut s0 = PartitionedFile::new(path, file_size);
    s0.range = Some(FileRange { start: 0, end: mid });
    let mut s1 = PartitionedFile::new(path, file_size);
    s1.range = Some(FileRange { start: mid, end });

    let exec = build_q01_count_star_exec(
        "memory://q01-test",
        vortex_source,
        vec![FileGroup::new(vec![s0]), FileGroup::new(vec![s1])],
    );

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let task_ctx = build_test_task_ctx(
        "memory://q01-test",
        store as Arc<dyn ObjectStore>,
        Arc::clone(&pool),
        2,
    );

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("collect");
    assert_eq!(batches.len(), 1);
    assert_eq!(
        col_i64(&batches[0], 0),
        expected_count,
        "Q01 mixed-zone COUNT(*) must be exact"
    );
    assert_eq!(pool.reserved(), 0, "pool must settle to 0");
}

/// Input columns `(adv_engine_id, resolution_width, user_id)` for `Q02`/`Q03`.
type Q02Q03Inputs = (Vec<Option<i16>>, Vec<Option<i32>>, Vec<Option<i64>>);

/// Generates the 100-row `Q02`/`Q03` fixture columns `(adv_engine_id,
/// resolution_width, user_id)` where `SUM(user_id)` exceeds `i64::MAX`.
///
/// # Panics
///
/// Panics if fixture indices fail integer conversion.
fn build_q02_q03_inputs() -> Q02Q03Inputs {
    let n0 = 100_usize;
    let adv0 = (0..n0)
        .map(|i| (!i.is_multiple_of(5)).then(|| i16::try_from(i % 10).expect("fits i16")))
        .collect();
    let res0 = (0..n0)
        .map(|i| (!i.is_multiple_of(7)).then(|| 1000 + i32::try_from(i).expect("fits i32")))
        .collect();
    let uid0 = (0..n0)
        .map(|i| {
            (!i.is_multiple_of(10)).then(|| (i64::MAX / 20) + i64::try_from(i).expect("fits i64"))
        })
        .collect();
    (adv0, res0, uid0)
}

/// Writes one `Q02`/`Q03` three-column Vortex partition buffer.
///
/// # Panics
///
/// Panics if batch construction or Vortex writing fails.
fn write_q02_q03_part(
    schema: &Arc<Schema>,
    tenant: DataTenantId,
    adv: &[Option<i16>],
    res: &[Option<i32>],
    uid: &[Option<i64>],
) -> Vec<u8> {
    let batch = RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(arrow::array::Int16Array::from(adv.to_vec())),
            Arc::new(arrow::array::Int32Array::from(res.to_vec())),
            Arc::new(Int64Array::from(uid.to_vec())),
        ],
    )
    .expect("batch");
    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::<u8>::new(),
        schema,
        "q02_q03",
        VortexWriterOptions::default(),
    )
    .expect("writer");
    writer.write(&batch).expect("write");
    let (_, _, bytes) = writer.finish(tenant, None).expect("finish");
    bytes
}

/// Stores the repartitioned non-null file (`f0`) and all-null file (`f1`) into
/// an [`InMemory`] store and returns `(store, file_scan_config, vortex_source)`.
///
/// # Panics
///
/// Panics if object-store writes or URL parsing fail.
async fn store_q02_q03_files(
    schema: &Arc<Schema>,
    adv0: &[Option<i16>],
    res0: &[Option<i32>],
    uid0: &[Option<i64>],
    null_rows: usize,
) -> (Arc<InMemory>, FileScanConfig, Arc<VortexSource>) {
    use datafusion::datasource::listing::FileRange;
    use datafusion::datasource::physical_plan::FileSource;

    let tenant = DataTenantId::new_v7();
    let raw0 = write_q02_q03_part(schema, tenant, adv0, res0, uid0);
    let raw1 = write_q02_q03_part(
        schema,
        tenant,
        &vec![None; null_rows],
        &vec![None; null_rows],
        &vec![None; null_rows],
    );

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

    let vortex_source = Arc::new(VortexSource::new(
        Arc::clone(schema).into(),
        oracle_vortex_session(),
    ));
    let fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://q02-q03").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![
        FileGroup::new(vec![f0_a, f1]),
        FileGroup::new(vec![f0_b]),
    ])
    .build();
    (store, fsc, vortex_source)
}

/// Builds the combined unfiltered `Q02`/`Q03` [`FusedScalarAggregateExec`]
/// computing `COUNT(*)`, `SUM(adv)`, `AVG(res)`, `AVG(uid)`, `MIN(uid)`, and
/// `MAX(uid)`.
fn build_q02_q03_exec(
    fsc: FileScanConfig,
    vortex_source: Arc<VortexSource>,
) -> Arc<FusedScalarAggregateExec> {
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
    Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        file_scan_config: fsc,
        vortex_source,
        needed_scan_cols: vec![0, 1, 2],
        col_to_aggs: FusedScalarSpec::build_col_to_aggs(3, &aggs),
        aggs,
        output_mode: AggregateOutputMode::Single,
        output_schema: out_schema,
        has_filter: false,
    }))
}

/// Runs the combined `Q02`/`Q03` plan and asserts exact stats answers with
/// zero tile decodes (`prepared_tiles_consumed == 0`).
///
/// # Panics
///
/// Panics if fixture overflow preconditions, any aggregate column, or the
/// zero-tile-decode invariant fails.
async fn assert_q02_q03_stats_output(
    exec: &Arc<FusedScalarAggregateExec>,
    task_ctx: Arc<TaskContext>,
    adv0: &[Option<i16>],
    res0: &[Option<i32>],
    uid0: &[Option<i64>],
    total_rows: usize,
) {
    let expected_count_star = i64::try_from(total_rows).expect("fits i64");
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

    let batches = collect(Arc::clone(exec) as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("collect q02/q03");
    let rb = &batches[0];
    assert_eq!(col_i64(rb, 0), expected_count_star);
    assert_eq!(col_i64(rb, 1), expected_adv_sum);
    assert!((col_f64(rb, 2) - expected_res_avg).abs() < 1e-9);
    assert!((col_f64(rb, 3) - expected_uid_avg).abs() / expected_uid_avg.abs() < 1e-12);
    assert_eq!(col_i64(rb, 4), expected_uid_min);
    assert_eq!(col_i64(rb, 5), expected_uid_max);
    let tiles_q02_q03 = metric_usize(exec, PREPARED_TILES_CONSUMED_METRIC);
    assert_eq!(
        tiles_q02_q03, 0,
        "Q02/Q03 exact Zoned/file stats must answer with 0 tile decodes"
    );
}

/// Runs `SUM(user_id)` whose sum exceeds `i64::MAX` and asserts clean fallback
/// to tile scanning matching DataFusion wrapping `Int64` addition.
///
/// # Panics
///
/// Panics if execution fails, the wrapping sum differs, or tile fallback did
/// not execute.
async fn assert_q02_q03_i64_sum_overflow_fallback(
    fsc: FileScanConfig,
    vortex_source: Arc<VortexSource>,
    task_ctx: Arc<TaskContext>,
    uid0: &[Option<i64>],
) {
    let expected_uid_wrap_sum: i64 = uid0
        .iter()
        .flatten()
        .copied()
        .fold(0_i64, i64::wrapping_add);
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
    assert_eq!(col_i64(&overflow_batches[0], 0), expected_uid_wrap_sum);
    let overflow_tiles = metric_usize(&overflow_exec, PREPARED_TILES_CONSUMED_METRIC);
    assert!(
        overflow_tiles > 0,
        "i64 SUM overflow must fall back to tile scan, got tiles={overflow_tiles}"
    );
}

/// Verifies that a 64-byte [`MemoryPool`] rejects `Q02`/`Q03` pre-admission
/// cleanly with [`DataFusionError::ResourcesExhausted`] and settles to zero.
///
/// # Panics
///
/// Panics if execution succeeds, returns a different error, or leaks memory.
async fn assert_q02_q03_tight_pool_refusal(
    exec: Arc<FusedScalarAggregateExec>,
    store: Arc<InMemory>,
) {
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let tight_ctx = build_test_task_ctx(
        "memory://q02-q03",
        store as Arc<dyn ObjectStore>,
        Arc::clone(&tight_pool),
        2,
    );
    let err = collect(exec as Arc<dyn ExecutionPlan>, tight_ctx)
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

/// Verifies `Q02`/`Q03` unfiltered exact `Zoned` / file-stats summary
/// answers `COUNT(*)`, `SUM`, `AVG` (including `SumI128 > i64::MAX`),
/// `MIN`, `MAX`, and all-null files with ZERO tile decodes
/// (`prepared_tiles_consumed == 0`), AND falls back cleanly to tile scan on
/// `SUM(i64)` overflow.
///
/// # Panics
///
/// Panics if stats parity, overflow fallback, tight-pool refusal, or memory
/// settlement fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zoned_summary_q02_q03_unfiltered_exact_stats_and_overflow_fallback() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("adv_engine_id", DataType::Int16, true),
        Field::new("resolution_width", DataType::Int32, true),
        Field::new("user_id", DataType::Int64, true),
    ]));
    let (adv0, res0, uid0) = build_q02_q03_inputs();
    let null_rows = 32_usize;
    let total_rows = adv0.len() + null_rows;
    let (store, fsc, vortex_source) =
        store_q02_q03_files(&schema, &adv0, &res0, &uid0, null_rows).await;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let task_ctx = build_test_task_ctx(
        "memory://q02-q03",
        Arc::clone(&store) as Arc<dyn ObjectStore>,
        Arc::clone(&pool),
        2,
    );
    let exec = build_q02_q03_exec(fsc.clone(), Arc::clone(&vortex_source));

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    // 1. Q02 + Q03 combined: COUNT(*), SUM(adv), AVG(res), AVG(uid), MIN(uid), MAX(uid).
    assert_q02_q03_stats_output(
        &exec,
        Arc::clone(&task_ctx),
        &adv0,
        &res0,
        &uid0,
        total_rows,
    )
    .await;

    // 2. Overflow fallback: SUM(user_id) exceeds i64::MAX -> tile scan wrapping sum.
    assert_q02_q03_i64_sum_overflow_fallback(fsc, vortex_source, task_ctx, &uid0).await;
    assert_eq!(pool.reserved(), 0, "pool must settle to 0");

    // 3. Tight MemoryPool pre-admission: 64-byte pool must fail cleanly with 0 reserved.
    assert_q02_q03_tight_pool_refusal(exec, store).await;
}

/// Builds an 8-zone `adv_engine_id` sequence with 4 non-contiguous mixed zones
/// interleaved with pure-zero and pure-nonzero zones, returning `(vals, expected_nonzero)`.
///
/// # Panics
///
/// Panics if the non-zero row count overflows `i64`.
fn build_interleaved_mixed_zone_values(zone_len: usize) -> (Vec<Option<i16>>, i64) {
    let mut vals: Vec<Option<i16>> = Vec::with_capacity(zone_len * 8);
    for z in 0..8_usize {
        if z.is_multiple_of(2) {
            // Mixed zone: 0, 5, NULL.
            vals.extend((0..zone_len).map(|i| match i % 3 {
                0 => Some(0),
                1 => Some(5),
                _ => None,
            }));
        } else if z == 1 || z == 5 {
            // Pure zero zone -> skipped.
            vals.extend(std::iter::repeat_n(Some(0), zone_len));
        } else {
            // Pure nonzero zone -> answered from zone stats.
            vals.extend(std::iter::repeat_n(Some(9), zone_len));
        }
    }
    let expected = i64::try_from(
        vals.iter()
            .filter(|v| matches!(v, Some(x) if *x != 0))
            .count(),
    )
    .expect("fits i64");
    (vals, expected)
}

/// Verifies that 4 non-contiguous mixed zones in a single `Zoned` file under
/// `adv_engine_id <> 0` open the file once and build one scan.
///
/// # Panics
///
/// Panics if count parity, open/scan metrics, or memory settlement fails.
async fn assert_multi_mixed_zone_opens_once(
    vx_session: &VortexSession,
    store: &Arc<InMemory>,
    vortex_source: &Arc<VortexSource>,
    task_ctx: Arc<TaskContext>,
    pool: &Arc<dyn MemoryPool>,
) {
    let zone_len = 512_usize;
    let (vals, expected_q01) = build_interleaved_mixed_zone_values(zone_len);
    let raw_q01 = write_zoned_adv_engine_vortex(vx_session, vals, zone_len).await;
    let q01_size = u64::try_from(raw_q01.len()).expect("fits u64");
    let q01_path = "multi_claim/q01_mixed.vortex";
    store
        .put(&ObjectPath::from(q01_path), raw_q01.into())
        .await
        .expect("put q01");

    let exec_q01 = build_q01_count_star_exec(
        "memory://multi-claim",
        Arc::clone(vortex_source),
        vec![FileGroup::new(vec![PartitionedFile::new(
            q01_path, q01_size,
        )])],
    );
    let batches = collect(Arc::clone(&exec_q01) as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("collect q01");
    assert_eq!(
        col_i64(&batches[0], 0),
        expected_q01,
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
}

/// Verifies that a 16-unit row-range file under `target_partitions = 2`
/// (`startup_claim_units = 2`, 8 claims) builds 1 scan per claim (`8`)
/// instead of once per morsel (`16`), and that each of the 2 workers opens
/// the file once and keeps it across its claims (`2` opens).
///
/// # Panics
///
/// Panics if file writing, count parity, open/scan metrics, or memory
/// settlement fails.
async fn assert_multi_morsel_claim_scans_once_per_claim(
    vx_session: &VortexSession,
    store: &Arc<InMemory>,
    vortex_source: Arc<VortexSource>,
    task_ctx: Arc<TaskContext>,
    pool: &Arc<dyn MemoryPool>,
) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{ConstantArray, StructArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;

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
    let exec_big = build_q01_count_star_exec(
        "memory://multi-claim",
        vortex_source,
        vec![FileGroup::new(vec![big_pf])],
    );
    let batches_big = collect(Arc::clone(&exec_big) as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("collect big");
    assert_eq!(
        col_i64(&batches_big[0], 0),
        i64::try_from(total_rows).expect("fits i64"),
        "multi-morsel COUNT(*) must be exact"
    );
    assert_eq!(
        metric_usize(&exec_big, FILES_OPENED_METRIC),
        2,
        "each of 2 workers must open the file once across its claims, not once per claim (8)"
    );
    assert_eq!(
        metric_usize(&exec_big, SCANS_BUILT_METRIC),
        8,
        "16 units with startup_claim_units=2 must build 1 scan per claim (8), not once per morsel (16)"
    );
    drop(batches_big);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that `FusedScalarAggregateExec` scans each file once per claim
/// rather than once per morsel or once per mixed zone, opening it at most once
/// per worker:
///
/// 1. A `Zoned` file with 4 non-contiguous mixed zones under `col <> 0`
///    (`Q01` pattern) opens and builds a scan exactly once (`files_opened == 1`,
///    `scans_built == 1`) instead of 4 times.
/// 2. A multi-morsel `VortexAccessPlan` row-range file with 16 atomic
///    morsel units across 2 workers (`startup_claim_units = 2`, 8 claims)
///    builds a scan once per claim (`scans_built == 8`) instead of once per
///    morsel (`16`), and opens once per worker (`files_opened == 2`).
///
/// # Panics
///
/// Panics if fixture construction, execution, or metric/count assertions fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_morsel_and_multi_mixed_zone_scan_once_per_claim() {
    let vx_session = oracle_vortex_session();
    let store = Arc::new(InMemory::new());
    let vortex_source = build_adv_engine_not_eq_zero_source(vx_session.clone());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let task_ctx = build_test_task_ctx(
        "memory://multi-claim",
        Arc::clone(&store) as Arc<dyn ObjectStore>,
        Arc::clone(&pool),
        2,
    );

    // Part 1: 1 Zoned file with 8 zones (4 non-contiguous mixed zones).
    assert_multi_mixed_zone_opens_once(
        &vx_session,
        &store,
        &vortex_source,
        Arc::clone(&task_ctx),
        &pool,
    )
    .await;

    // Part 2: 1 file with 16 atomic row-morsel units across 8 claims.
    assert_multi_morsel_claim_scans_once_per_claim(
        &vx_session,
        &store,
        vortex_source,
        task_ctx,
        &pool,
    )
    .await;
}

/// A query cancelled during the asynchronous work that precedes seed
/// collection takes no seed claim: building the scheduler and its seeds
/// returns the cancellation error instead of handing claims to workers.
///
/// # Panics
///
/// Panics if seed collection ignores the cancelled token.
#[test]
fn cancelled_scan_takes_no_seed_claims() {
    let source = build_adv_engine_not_eq_zero_source(oracle_vortex_session());
    let files = (0..4).map(|i| PartitionedFile::new(format!("t/{i}.vortex"), 1_024));
    let exec = build_q01_count_star_exec(
        "memory://",
        source,
        vec![FileGroup::new(files.collect())],
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut reservation = FusedReservation::new("seed_cancel_test", &pool);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let seeded = build_scalar_scheduler_and_seeds(
        &exec.spec.file_scan_config,
        4,
        &mut reservation,
        &cancel,
        |_| None,
    );
    let Err(err) = seeded else {
        panic!("a cancelled query takes no seed claim");
    };
    assert!(err.to_string().contains("query cancelled"), "{err}");
}
