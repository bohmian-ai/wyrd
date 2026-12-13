/// Verifies Wave K2 invariants end-to-end:
/// 1. [`MorselScheduler::try_new_per_file_reserved`] with 18 files and 16
///    workers keeps the first 16 files whole and splits the last 2 tail
///    files into 8 contiguous byte-range slices each (and with 4 files / 16
///    workers splits all 4 files into 4 slices each), with exact
///    `FusedReservation` pre-admission and zero leaks.
/// 2. [`Pass1PrimScatter`] chains partition-count-adaptive [`oracle_region_depot`]
///    blocks (`32 KiB` for `<= 128` partitions) with zero geometric
///    reallocation, returns blocks to the depot during merge and drop,
///    matches DataFusion SQL parity end-to-end across tail-split files, and
///    settles `pool.reserved() == 0` on both success and OOM.
///
/// # Panics
///
/// Panics if fixture construction, scheduler pre-admission, tail-split
/// unit or row-identity coverage, fixed-size block pointer stability,
/// depot reuse, OOM rejection, SQL parity, or zero-reservation settlement
/// assertions fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tail_split_saturates_workers_and_pass1_blocks_avoid_geometric_realloc() {
    use crate::oracle::fused::admission::{
        DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind, ScalarKeyMembership,
        TwoPassEligibilityInput,
    };
    use crate::oracle::fused::spec::AggregateOutputMode;
    use crate::oracle::vortex_scan::oracle_vortex_session;
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};

    // --- Part A: MorselScheduler::try_new_per_file_reserved tail splitting ---
    let sched_schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
    let source = Arc::new(VortexSource::new(
        Arc::clone(&sched_schema).into(),
        oracle_vortex_session(),
    ));
    let file_size: u64 = 64 * 1024 * 1024; // 64 MiB

    // 18 files / 16 workers -> first 16 whole, last 2 split into 8 slices each (32 units).
    let groups_18: Vec<FileGroup> = (0..18_usize)
        .map(|i| {
            FileGroup::new(vec![PartitionedFile::new(
                format!("part_{i:02}.vortex"),
                file_size,
            )])
        })
        .collect();
    let cfg_18 = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://tail-split-18").expect("url"),
        Arc::clone(&source) as Arc<dyn FileSource>,
    )
    .with_file_groups(groups_18)
    .build();

    let workers = 16_usize;
    let est_18 = MorselScheduler::estimated_per_file_bytes(&cfg_18, workers);
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est_18 - 1));
    let mut tight_res = FusedReservation::new("tail-split-18-tight", &tight_pool);
    let Err(err) = MorselScheduler::try_new_per_file_reserved(&cfg_18, workers, 0, &mut tight_res)
    else {
        panic!("tight pool must reject 18-file scheduler pre-admission");
    };
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(tight_res);
    assert_eq!(tight_pool.reserved(), 0);

    let pool_18: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est_18));
    let mut res_18 = FusedReservation::new("tail-split-18", &pool_18);
    let sched_18 = MorselScheduler::try_new_per_file_reserved(&cfg_18, workers, 0, &mut res_18)
        .expect("exact pool must admit 18-file scheduler");
    assert_eq!(
        sched_18.total_units(),
        32,
        "18 files / 16 workers must emit 16 whole files + 2 * 8 tail slices = 32 units"
    );
    let mut morsels_18 = Vec::with_capacity(32);
    while let Some(m) = sched_18.next_for_worker(0) {
        morsels_18.push(m);
    }
    assert_eq!(morsels_18.len(), 32);
    for (i, m) in morsels_18.iter().take(16).enumerate() {
        assert_eq!(
            m.file.object_meta.location.as_ref(),
            format!("part_{i:02}.vortex")
        );
        assert!(
            m.file.range.is_none(),
            "first 16 files must stay indivisible whole-file scans"
        );
    }
    for (tail_offset, file_idx) in [(16_usize, 16_usize), (24_usize, 17_usize)] {
        let expected_path = format!("part_{file_idx:02}.vortex");
        let mut prev_end = 0_i64;
        for m in &morsels_18[tail_offset..tail_offset + 8] {
            assert_eq!(m.file.object_meta.location.as_ref(), expected_path);
            let r = m
                .file
                .range
                .as_ref()
                .expect("tail file morsels must carry byte FileRange");
            assert_eq!(r.start, prev_end, "tail slices must be contiguous");
            assert!(r.end > r.start, "tail slices must be non-empty");
            prev_end = r.end;
        }
        assert_eq!(
            prev_end,
            i64::try_from(file_size).expect("fits"),
            "tail slices must cover the full file"
        );
    }
    drop(morsels_18);
    drop(sched_18);
    drop(res_18);
    assert_eq!(pool_18.reserved(), 0);

    // 4 files / 16 workers -> all 4 files split into 4 slices each (16 units).
    let groups_4: Vec<FileGroup> = (0..4_usize)
        .map(|i| {
            FileGroup::new(vec![PartitionedFile::new(
                format!("small_{i}.vortex"),
                file_size,
            )])
        })
        .collect();
    let cfg_4 = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://tail-split-4").expect("url"),
        Arc::clone(&source) as Arc<dyn FileSource>,
    )
    .with_file_groups(groups_4)
    .build();
    let est_4 = MorselScheduler::estimated_per_file_bytes(&cfg_4, workers);
    let pool_4: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est_4));
    let mut res_4 = FusedReservation::new("tail-split-4", &pool_4);
    let sched_4 = MorselScheduler::try_new_per_file_reserved(&cfg_4, workers, 0, &mut res_4)
        .expect("exact pool must admit 4-file scheduler");
    assert_eq!(
        sched_4.total_units(),
        16,
        "4 files / 16 workers must split all 4 files into 4 slices each = 16 units"
    );
    let mut morsels_4 = Vec::with_capacity(16);
    while let Some(m) = sched_4.next_for_worker(0) {
        morsels_4.push(m);
    }
    for file_idx in 0..4_usize {
        let expected_path = format!("small_{file_idx}.vortex");
        let mut prev_end = 0_i64;
        for m in &morsels_4[file_idx * 4..(file_idx + 1) * 4] {
            assert_eq!(m.file.object_meta.location.as_ref(), expected_path);
            let r = m
                .file
                .range
                .as_ref()
                .expect("all 4 files must be split when num_files < workers");
            assert_eq!(r.start, prev_end);
            assert!(r.end > r.start);
            prev_end = r.end;
        }
        assert_eq!(prev_end, i64::try_from(file_size).expect("fits"));
    }
    drop(morsels_4);
    drop(sched_4);
    drop(res_4);
    assert_eq!(pool_4.reserved(), 0);

    // Divisible 16 files / 16 workers -> all 16 stay indivisible whole files.
    let groups_16: Vec<FileGroup> = (0..16_usize)
        .map(|i| {
            FileGroup::new(vec![PartitionedFile::new(
                format!("even_{i:02}.vortex"),
                file_size,
            )])
        })
        .collect();
    let cfg_16 = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://tail-split-16").expect("url"),
        Arc::clone(&source) as Arc<dyn FileSource>,
    )
    .with_file_groups(groups_16)
    .build();
    let est_16 = MorselScheduler::estimated_per_file_bytes(&cfg_16, workers);
    let pool_16: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est_16));
    let mut res_16 = FusedReservation::new("tail-split-16", &pool_16);
    let sched_16 = MorselScheduler::try_new_per_file_reserved(&cfg_16, workers, 0, &mut res_16)
        .expect("admit 16-file scheduler");
    assert_eq!(
        sched_16.total_units(),
        16,
        "divisible 16 files / 16 workers must remain 16 whole-file units"
    );
    while let Some(m) = sched_16.next_for_worker(0) {
        assert!(m.file.range.is_none());
    }
    drop(sched_16);
    drop(res_16);
    assert_eq!(pool_16.reserved(), 0);

    // Small tails use the same worker geometry as large tails.
    let small_size: u64 = 1024 * 1024;
    let groups_small: Vec<FileGroup> = (0..18_usize)
        .map(|i| {
            FileGroup::new(vec![PartitionedFile::new(
                format!("tiny_{i:02}.vortex"),
                small_size,
            )])
        })
        .collect();
    let cfg_small = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://tail-split-small").expect("url"),
        source as Arc<dyn FileSource>,
    )
    .with_file_groups(groups_small)
    .build();
    let est_small = MorselScheduler::estimated_per_file_bytes(&cfg_small, workers);
    let pool_small: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est_small));
    let mut res_small = FusedReservation::new("tail-split-small", &pool_small);
    let sched_small =
        MorselScheduler::try_new_per_file_reserved(&cfg_small, workers, 0, &mut res_small)
            .expect("admit small-tail scheduler");
    assert_eq!(sched_small.total_units(), 32);
    for i in 0..32 {
        let m = sched_small.next_for_worker(0).expect("scheduled scan unit");
        let file = if i < 16 { i } else { 16 + (i - 16) / 8 };
        assert_eq!(
            m.file.object_meta.location.as_ref(),
            format!("tiny_{file:02}.vortex")
        );
        if i < 16 {
            assert!(m.file.range.is_none());
        } else {
            let slice = m.file.range.expect("split tail");
            let step = i64::try_from(small_size / 8).expect("slice size");
            let start = (i % 8) * step;
            assert_eq!(slice.start..slice.end, start..start + step);
        }
    }
    assert!(sched_small.next_for_worker(0).is_none());
    drop(sched_small);
    drop(res_small);
    assert_eq!(pool_small.reserved(), 0);

    // --- Part B: Pass1PrimScatter adaptive RegionDepot blocks ---
    let expected_block_elems = pass1_scatter_block_elems(4);
    assert_eq!(
        expected_block_elems, PASS1_SCATTER_BLOCK_ELEMS_SMALL_PARTS,
        "4 partitions must select 32 KiB (4,096 u64) blocks"
    );
    let scatter_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut scatter = Pass1PrimScatter::<i64>::try_new(
        4,
        8,
        SecondaryScalarOrder::Asc { nulls_first: false },
        &scatter_pool,
    )
    .expect("scatter init");
    for k in 0..24_000_i64 {
        let is_dup = k < 10;
        scatter
            .record_run(k, k.cast_unsigned(), is_dup)
            .expect("record run");
    }
    scatter.record_null();

    let first_chained_part = scatter
        .shards
        .iter()
        .position(|s| !s.full.is_empty())
        .expect("24,000 keys across 4 partitions must chain multiple 32 KiB blocks");
    let first_block_ptr = scatter.shards[first_chained_part].full[0].as_ptr();
    for shard in &scatter.shards {
        for block in &shard.full {
            assert_eq!(
                block.capacity(),
                expected_block_elems,
                "every retired block must be fixed 32 KiB (4,096 u64s) for 4 partitions"
            );
            assert_eq!(
                block.len(),
                expected_block_elems,
                "retired blocks must be completely filled before chaining"
            );
        }
        if !shard.cur.is_empty() {
            assert_eq!(
                shard.cur.capacity(),
                expected_block_elems,
                "active tail block must be fixed 32 KiB (4,096 u64s) for 4 partitions"
            );
        }
    }
    // Push 4,000 more keys; already-chained block pointer must never move (zero realloc/copy).
    for k in 24_000..28_000_i64 {
        scatter
            .record_run(k, k.cast_unsigned(), false)
            .expect("record extra run");
    }
    assert_eq!(
        scatter.shards[first_chained_part].full[0].as_ptr(),
        first_block_ptr,
        "retired block must never be reallocated or copied on further pushes"
    );

    let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
        output_mode: AggregateOutputMode::Single,
        domain_coverage: DomainCoverage::Complete,
        total_selected_files: 1,
        total_selected_partitions: 1,
        scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
        primary_order: PrimaryOrderKind::CountStarDesc,
        secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
        having_clause: HavingClause::Absent,
        expression_fallibility: ExpressionFallibility::Infallible,
        limit: 8,
        offset: 0,
    })
    .expect("spec");
    let admit_set = finalize_pass1_prim_scatter(
        vec![scatter],
        4,
        admission_spec,
        4,
        &scatter_pool,
        None,
        i64::cast_unsigned,
    )
    .await
    .expect("finalize pass1 scatter");
    for k in 0..10_i64 {
        assert!(
            admit_set.is_admitted(k.cast_unsigned()),
            "repeated key {k} must be admitted"
        );
    }
    assert_eq!(
        admit_set.admitted_key_count(),
        11,
        "10 repeated keys + 1 NULL must be admitted (top-8 floor overlaps 0..8)"
    );
    drop(admit_set);
    assert_eq!(
        scatter_pool.reserved(),
        0,
        "scatter pool must settle to 0 after finalize + drop"
    );
    assert!(
        oracle_region_depot().parked_bytes() >= expected_block_elems * size_of::<u64>(),
        "merge workers must return consumed adaptive blocks to oracle_region_depot"
    );

    // OOM path: tight pool refuses block lease before allocation and settles to 0 on drop.
    let oom_limit =
        4 * size_of::<Pass1PrimShard>() + 2 * expected_block_elems * size_of::<u64>() + 128;
    let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(oom_limit));
    let mut oom_scatter = Pass1PrimScatter::<i64>::try_new(
        4,
        4,
        SecondaryScalarOrder::Asc { nulls_first: false },
        &oom_pool,
    )
    .expect("oom scatter init");
    let mut hit_oom = false;
    for k in 0..5_000_i64 {
        if let Err(err) = oom_scatter.record_run(k, k.cast_unsigned(), false) {
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted on tight pool, got {err:?}"
            );
            hit_oom = true;
            break;
        }
    }
    assert!(hit_oom, "tight pool must trigger ResourcesExhausted");
    drop(oom_scatter);
    assert_eq!(
        oom_pool.reserved(),
        0,
        "OOM scatter pool must settle to 0 after drop"
    );

    // End-to-end SQL parity across 6 files / 4 workers (exercising tail-split + 4 KiB blocks).
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let table_schema = Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("watch_id", DataType::Int64, true),
        Field::new("url", DataType::Utf8, false),
        Field::new("phrase", DataType::Utf8, false),
    ]));
    let mut files = Vec::with_capacity(6);
    for f_idx in 0..6_usize {
        let rows = 1_500_usize;
        let base_ts =
            1_700_000_000_000_000_i64 + i64::try_from(f_idx).expect("fits") * 1_000_000_000;
        let mut wids: Vec<Option<i64>> = Vec::with_capacity(rows);
        let mut urls: Vec<String> = Vec::with_capacity(rows);
        let mut phrases: Vec<String> = Vec::with_capacity(rows);
        for r in 0..rows {
            let global = f_idx * rows + r;
            if r == 0 {
                wids.push(None);
                urls.push("https://example.test/null".to_owned());
                phrases.push("null_phrase".to_owned());
            } else if r <= 5 {
                wids.push(Some(900_000 + i64::try_from(r).expect("fits")));
                urls.push(format!("https://example.test/dup/{r}"));
                phrases.push(format!("dup_phrase_{r}"));
            } else {
                wids.push(Some(i64::try_from(global).expect("fits")));
                urls.push(format!("https://example.test/u/{}", global % 128));
                phrases.push(format!("phrase_{}", global % 64));
            }
        }
        let rb = RecordBatch::try_new(
            Arc::clone(&table_schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from(
                        (0..rows)
                            .map(|i| base_ts + i64::try_from(i).expect("fits"))
                            .collect::<Vec<_>>(),
                    )
                    .with_timezone("UTC"),
                ),
                Arc::new(Int64Array::from(wids)),
                Arc::new(StringArray::from(urls)),
                Arc::new(StringArray::from(phrases)),
            ],
        )
        .expect("batch");
        let rel_path = format!("tenant/k2_tail_blocks_f{f_idx}.vortex");
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            rb.schema_ref(),
            &rel_path,
            VortexWriterOptions {
                time_column: Some("ts"),
                two_layer_compact: false,
                ..VortexWriterOptions::default()
            },
        )
        .expect("writer");
        writer.write(&rb).expect("write");
        let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish");
        let bytes = Bytes::from(raw_bytes);
        let len = bytes.len();
        fixture
            .warehouse
            .storage()
            .objects()
            .put(&ObjectPath::from(rel_path.as_str()), bytes.into())
            .await
            .expect("put");
        files.push((rel_path, len));
    }

    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
    ctx.register_table(
        "events",
        Arc::new(MultiFileTable {
            schema: Arc::clone(&table_schema),
            warehouse: Arc::clone(&fixture.warehouse),
            tenant,
            files,
            max_partitions: Some(4),
        }),
    )
    .expect("register");
    let sql = "SELECT watch_id, url, phrase, COUNT(*) AS c \
               FROM events GROUP BY watch_id, url, phrase \
               ORDER BY c DESC, watch_id ASC LIMIT 12";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(Arc::clone(&baseline));
    let display = format!("{}", displayable(fused.as_ref()).indent(true));
    assert!(
        display.contains("FusedTwoPassTopKExec"),
        "query must fuse into FusedTwoPassTopKExec, got:\n{display}"
    );

    let e2e_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let runtime = Arc::new(
        datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&e2e_pool))
            .build()
            .expect("runtime"),
    );
    let task_ctx = Arc::new(TaskContext::new(
        None,
        "k2_tail_blocks_e2e".to_owned(),
        ctx.copied_config(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        runtime,
    ));
    let expected = collect(baseline, Arc::clone(&task_ctx))
        .await
        .expect("baseline");
    let actual = collect(fused, task_ctx).await.expect("fused");
    let expected_str = format!(
        "{}",
        arrow::util::pretty::pretty_format_batches(&expected).expect("fmt expected")
    );
    let actual_str = format!(
        "{}",
        arrow::util::pretty::pretty_format_batches(&actual).expect("fmt actual")
    );
    assert_eq!(actual_str, expected_str);
    drop(expected);
    drop(actual);
    assert_eq!(e2e_pool.reserved(), 0);

    // One row range supplies four workers. Verify every row identity after scanning.
    let split_rows = 600_000_usize;
    let split_schema = Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("row_id", DataType::Int64, false),
    ]));
    let split_rb = RecordBatch::try_new(
        Arc::clone(&split_schema),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from(
                    (0..split_rows)
                        .map(|i| 1_700_000_000_000_000_i64 + i64::try_from(i).expect("fits"))
                        .collect::<Vec<_>>(),
                )
                .with_timezone("UTC"),
            ),
            Arc::new(Int64Array::from(
                (0..split_rows)
                    .map(|i| i64::try_from(i).expect("fits"))
                    .collect::<Vec<_>>(),
            )),
        ],
    )
    .expect("split batch");
    let split_rel = "tenant/k2_real_row_range_tail_split.vortex";
    let mut split_writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        split_rb.schema_ref(),
        split_rel,
        VortexWriterOptions {
            time_column: Some("ts"),
            two_layer_compact: false,
            ..VortexWriterOptions::default()
        },
    )
    .expect("split writer");
    split_writer.write(&split_rb).expect("write split batch");
    let (_, _, split_raw) = split_writer.finish(tenant, None).expect("finish split");
    let split_bytes = Bytes::from(split_raw);
    let split_len = u64::try_from(split_bytes.len()).expect("fits");
    let obj_store = fixture.warehouse.storage().objects();
    obj_store
        .put(&ObjectPath::from(split_rel), split_bytes.into())
        .await
        .expect("put split vortex");

    let mut split_pf = PartitionedFile::new(split_rel, split_len);
    split_pf.extensions.insert(
        vortex_datafusion::VortexAccessPlan::default()
            .with_row_range(0..u64::try_from(split_rows).expect("fits")),
    );
    let split_source = Arc::new(VortexSource::new(
        Arc::clone(&split_schema).into(),
        oracle_vortex_session(),
    ));
    let split_cfg = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://k2-real-split").expect("url"),
        Arc::clone(&split_source) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![split_pf])])
    .build();
    let split_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut split_res = FusedReservation::new("k2-real-split", &split_pool);
    let split_sched = MorselScheduler::try_new_per_file_reserved(&split_cfg, 4, 0, &mut split_res)
        .expect("admit real row-range split scheduler");
    assert_eq!(split_sched.total_units(), 4);
    let mut scanned_ids: Vec<i64> = Vec::with_capacity(split_rows);
    let mut sub_morsel_count = 0_usize;
    while let Some(morsel) = split_sched.next_for_worker(0) {
        sub_morsel_count += 1;
        let mut stream = split_source
            .open_scan_batches(
                Arc::clone(obj_store),
                &split_cfg,
                morsel.group_idx,
                morsel.file,
            )
            .expect("open split morsel")
            .await
            .expect("await split stream");
        let mut vx_ctx = oracle_vortex_session().create_execution_ctx();
        while let Some(batch) = stream.next().await {
            let rb = match batch.expect("split batch") {
                VortexScanBatch::Arrow(rb) => rb,
                VortexScanBatch::Vortex(arr) => {
                    let arrow_arr = arr.execute_arrow(None, &mut vx_ctx).expect("to arrow");
                    let struct_arr = arrow_arr
                        .as_any()
                        .downcast_ref::<arrow::array::StructArray>()
                        .expect("struct batch");
                    RecordBatch::from(struct_arr)
                }
            };
            let col = rb
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("row_id Int64Array");
            scanned_ids.extend_from_slice(col.values());
        }
    }
    assert_eq!(sub_morsel_count, 4);
    assert_eq!(
        scanned_ids.len(),
        split_rows,
        "tail-split scan must yield exact row count with zero missed or duplicate rows"
    );
    scanned_ids.sort_unstable();
    for (expected, &actual) in scanned_ids.iter().enumerate() {
        assert_eq!(
            actual,
            i64::try_from(expected).expect("fits"),
            "row identity mismatch at index {expected}"
        );
    }
    drop(split_sched);
    drop(split_res);
    assert_eq!(split_pool.reserved(), 0);
}

/// Verifies partition-count-adaptive [`RegionDepot`] block sizing and
/// tightened [`Pass1PrimScatter::record_run`] / [`Pass1TopKFloor`] behavior
/// at realistic scale:
/// 1. Selects exact power-of-two [`RegionDepot`] classes across
///    `num_partitions` in `{64, 256, 1024, 2048}` (`32 KiB`, `16 KiB`,
///    `8 KiB`, `8 KiB`) and allocates strictly fewer blocks than fixed
///    `4 KiB` (`512`-element) blocks while retiring only completely filled
///    blocks (including duplicate runs straddling the last tail slot).
/// 2. Preserves single-branch [`Pass1TopKFloor`] threshold exactness on
///    extreme `i64`/`u64` boundaries (`MIN`, `MAX`, `limit == 0`, Asc/Desc)
///    and duplicate/singleton tie-break admission parity.
/// 3. Matches DataFusion SQL parity end-to-end across both Asc and Desc
///    secondary orders with duplicates, singleton floor ties, and `NULL`s.
/// 4. Refuses tight-pool OOM before allocation and settles
///    `pool.reserved() == 0` on drop.
///
/// # Panics
///
/// Panics if adaptive block sizing, turnover reduction, boundary-straddle
/// rollover, floor threshold exactness, SQL parity, OOM rejection, or
/// zero-reservation settlement assertions fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pass1_prim_scatter_adaptive_block_sizing_reduces_turnover_and_preserves_parity() {
    use crate::oracle::fused::admission::{
        DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind, ScalarKeyMembership,
        TwoPassEligibilityInput,
    };
    use crate::oracle::fused::spec::AggregateOutputMode;

    const FIXED_4K_ELEMS: usize = 512;

    // 1. Adaptive block sizing and turnover reduction across {64, 256, 1024, 2048}.
    for (num_partitions, expected_elems, runs_per_part) in [
        (64_usize, 4_096_usize, 6_000_usize),
        (256_usize, 2_048_usize, 3_000_usize),
        (1_024_usize, 1_024_usize, 1_500_usize),
        (2_048_usize, 1_024_usize, 1_200_usize),
    ] {
        assert_eq!(
            pass1_scatter_block_elems(num_partitions),
            expected_elems,
            "num_partitions={num_partitions} must select {expected_elems} u64s/block"
        );
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let mut scatter = Pass1PrimScatter::<i64>::try_new(
            num_partitions,
            16,
            SecondaryScalarOrder::Asc { nulls_first: false },
            &pool,
        )
        .expect("scatter init");
        assert_eq!(scatter.block_elems, expected_elems);

        let total_runs = num_partitions * runs_per_part;
        for idx in 0..total_runs {
            let k = i64::try_from(idx).expect("fits") - 5_000;
            let is_dup = idx < 12;
            scatter
                .record_run(k, k.cast_unsigned(), is_dup)
                .expect("record run");
        }

        let mut actual_blocks = 0usize;
        let mut fixed_4k_blocks = 0usize;
        let mut retired_blocks = 0usize;
        for shard in &scatter.shards {
            for block in &shard.full {
                assert_eq!(
                    block.capacity(),
                    expected_elems,
                    "retired block capacity mismatch for num_partitions={num_partitions}"
                );
                assert_eq!(
                    block.len(),
                    expected_elems,
                    "retired block must be completely filled for num_partitions={num_partitions}"
                );
                retired_blocks += 1;
            }
            if !shard.cur.is_empty() {
                assert_eq!(
                    shard.cur.capacity(),
                    expected_elems,
                    "active tail block capacity mismatch for num_partitions={num_partitions}"
                );
            }
            actual_blocks += shard.full.len() + usize::from(shard.cur.capacity() > 0);
            fixed_4k_blocks += shard.total_len().div_ceil(FIXED_4K_ELEMS);
        }
        assert!(
            retired_blocks > 0,
            "realistic scatter workload for num_partitions={num_partitions} must retire blocks"
        );
        assert!(
            actual_blocks < fixed_4k_blocks,
            "adaptive blocks ({actual_blocks}) must allocate strictly fewer blocks than fixed 4 KiB ({fixed_4k_blocks}) for num_partitions={num_partitions}"
        );

        let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
            output_mode: AggregateOutputMode::Single,
            domain_coverage: DomainCoverage::Complete,
            total_selected_files: 1,
            total_selected_partitions: 1,
            scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
            primary_order: PrimaryOrderKind::CountStarDesc,
            secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
            having_clause: HavingClause::Absent,
            expression_fallibility: ExpressionFallibility::Infallible,
            limit: 16,
            offset: 0,
        })
        .expect("spec");
        let admit_set = finalize_pass1_prim_scatter(
            vec![scatter],
            num_partitions,
            admission_spec,
            4,
            &pool,
            None,
            i64::cast_unsigned,
        )
        .await
        .expect("finalize");
        // Keys -5000..-4988 are duplicated (12 keys) and -5000..-4984 are the top-16 Asc floor.
        for idx in 0..16_usize {
            let k = i64::try_from(idx).expect("fits") - 5_000;
            assert!(
                admit_set.is_admitted(k.cast_unsigned()),
                "duplicate/floor key {k} must be admitted for num_partitions={num_partitions}"
            );
        }
        assert_eq!(
            admit_set.admitted_key_count(),
            16,
            "exact 16 admitted keys (12 dup + 4 singleton floor ties) for num_partitions={num_partitions}"
        );
        drop(admit_set);
        assert_eq!(
            pool.reserved(),
            0,
            "pool must settle to 0 for num_partitions={num_partitions}"
        );
    }

    // 2. Duplicate run straddling the exact `block_elems - 1` boundary fills retired block completely.
    {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let mut scatter = Pass1PrimScatter::<u64>::try_new(
            1,
            4,
            SecondaryScalarOrder::Desc { nulls_first: false },
            &pool,
        )
        .expect("single-shard scatter");
        let block_elems = scatter.block_elems;
        for k in 0..(block_elems - 1) as u64 {
            scatter.record_run(k, k, false).expect("fill to cap - 1");
        }
        let straddle_key = u64::MAX;
        scatter
            .record_run(straddle_key, straddle_key, true)
            .expect("straddling duplicate run");
        assert_eq!(scatter.shards[0].full.len(), 1);
        assert_eq!(scatter.shards[0].full[0].len(), block_elems);
        assert_eq!(
            scatter.shards[0].full[0][block_elems - 1],
            straddle_key,
            "first copy of straddling duplicate must fill last slot of retired block"
        );
        assert_eq!(scatter.shards[0].cur.as_slice(), &[straddle_key]);
        assert_eq!(scatter.shards[0].total_len(), block_elems + 1);

        let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
            output_mode: AggregateOutputMode::Single,
            domain_coverage: DomainCoverage::Complete,
            total_selected_files: 1,
            total_selected_partitions: 1,
            scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
            primary_order: PrimaryOrderKind::CountStarDesc,
            secondary_scalar_order: Some(SecondaryScalarOrder::Desc { nulls_first: false }),
            having_clause: HavingClause::Absent,
            expression_fallibility: ExpressionFallibility::Infallible,
            limit: 4,
            offset: 0,
        })
        .expect("spec");
        let admit_set =
            finalize_pass1_prim_scatter(vec![scatter], 1, admission_spec, 2, &pool, None, |v| v)
                .await
                .expect("finalize u64");
        assert!(admit_set.is_admitted(u64::MAX));
        assert!(admit_set.is_admitted((block_elems - 2) as u64));
        assert!(admit_set.is_admitted((block_elems - 3) as u64));
        assert!(admit_set.is_admitted((block_elems - 4) as u64));
        assert_eq!(admit_set.admitted_key_count(), 4);
        drop(admit_set);
        assert_eq!(pool.reserved(), 0);
    }

    // 3. Single-branch Pass1TopKFloor boundary exactness (`MIN`/`MAX`/`limit == 0`).
    {
        let mut empty_floor =
            Pass1TopKFloor::<i64>::new(0, SecondaryScalarOrder::Asc { nulls_first: false });
        assert!(!empty_floor.should_consider(i64::MIN));
        assert!(!empty_floor.should_consider(i64::MAX));
        empty_floor.insert_preallocated(i64::MIN);
        assert_eq!(empty_floor.len(), 0);

        let mut asc_i64 =
            Pass1TopKFloor::<i64>::new(2, SecondaryScalarOrder::Asc { nulls_first: false });
        assert!(asc_i64.should_consider(i64::MAX));
        asc_i64.insert_preallocated(i64::MAX);
        assert!(asc_i64.should_consider(i64::MIN));
        asc_i64.insert_preallocated(i64::MIN);
        assert!(!asc_i64.should_consider(i64::MAX));
        assert!(asc_i64.should_consider(0));
        asc_i64.insert_preallocated(0);
        assert!(!asc_i64.should_consider(0));
        assert!(!asc_i64.should_consider(1));
        assert!(asc_i64.should_consider(-1));
        assert_eq!(asc_i64.into_iter().collect::<Vec<_>>(), vec![i64::MIN, 0]);

        let mut desc_i64 =
            Pass1TopKFloor::<i64>::new(2, SecondaryScalarOrder::Desc { nulls_first: false });
        assert!(desc_i64.should_consider(i64::MIN));
        desc_i64.insert_preallocated(i64::MIN);
        desc_i64.insert_preallocated(i64::MAX);
        assert!(!desc_i64.should_consider(i64::MIN));
        assert!(desc_i64.should_consider(0));
        desc_i64.insert_preallocated(0);
        assert!(!desc_i64.should_consider(-1));
        assert!(desc_i64.should_consider(1));
        assert_eq!(desc_i64.into_iter().collect::<Vec<_>>(), vec![i64::MAX, 0]);

        let mut desc_u64 =
            Pass1TopKFloor::<u64>::new(2, SecondaryScalarOrder::Desc { nulls_first: false });
        assert!(desc_u64.should_consider(0));
        desc_u64.insert_preallocated(0);
        desc_u64.insert_preallocated(u64::MAX);
        assert!(!desc_u64.should_consider(0));
        assert!(desc_u64.should_consider(1));
        desc_u64.insert_preallocated(1);
        assert_eq!(desc_u64.into_iter().collect::<Vec<_>>(), vec![u64::MAX, 1]);
    }

    // 4. End-to-end SQL parity with duplicates, singleton floor ties, and NULLs (Asc & Desc).
    {
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();
        let table_schema = Arc::new(Schema::new(vec![
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("watch_id", DataType::Int64, true),
            Field::new("url", DataType::Utf8, false),
            Field::new("phrase", DataType::Utf8, false),
        ]));
        let mut files = Vec::with_capacity(4);
        for f_idx in 0..4_usize {
            let rows = 2_048_usize;
            let base_ts =
                1_700_000_000_000_000_i64 + i64::try_from(f_idx).expect("fits") * 1_000_000_000;
            let mut wids: Vec<Option<i64>> = Vec::with_capacity(rows);
            let mut urls: Vec<String> = Vec::with_capacity(rows);
            let mut phrases: Vec<String> = Vec::with_capacity(rows);
            for r in 0..rows {
                let global = f_idx * rows + r;
                if r == 0 {
                    wids.push(None);
                    urls.push("https://example.test/null".to_owned());
                    phrases.push("null_phrase".to_owned());
                } else if r <= 3 {
                    wids.push(Some(700_000 + i64::try_from(r).expect("fits")));
                    urls.push(format!("https://example.test/dup/{r}"));
                    phrases.push(format!("dup_phrase_{r}"));
                } else {
                    wids.push(Some(i64::try_from(global).expect("fits") - 1_000));
                    urls.push(format!("https://example.test/u/{}", global % 64));
                    phrases.push(format!("phrase_{}", global % 32));
                }
            }
            let rb = RecordBatch::try_new(
                Arc::clone(&table_schema),
                vec![
                    Arc::new(
                        TimestampMicrosecondArray::from(
                            (0..rows)
                                .map(|i| base_ts + i64::try_from(i).expect("fits"))
                                .collect::<Vec<_>>(),
                        )
                        .with_timezone("UTC"),
                    ),
                    Arc::new(Int64Array::from(wids)),
                    Arc::new(StringArray::from(urls)),
                    Arc::new(StringArray::from(phrases)),
                ],
            )
            .expect("batch");
            let rel_path = format!("tenant/n4_adaptive_blocks_f{f_idx}.vortex");
            let mut writer = BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                rb.schema_ref(),
                &rel_path,
                VortexWriterOptions {
                    time_column: Some("ts"),
                    two_layer_compact: false,
                    ..VortexWriterOptions::default()
                },
            )
            .expect("writer");
            writer.write(&rb).expect("write");
            let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish");
            let bytes = Bytes::from(raw_bytes);
            let len = bytes.len();
            fixture
                .warehouse
                .storage()
                .objects()
                .put(&ObjectPath::from(rel_path.as_str()), bytes.into())
                .await
                .expect("put");
            files.push((rel_path, len));
        }

        let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
        ctx.register_table(
            "events",
            Arc::new(MultiFileTable {
                schema: Arc::clone(&table_schema),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files,
                max_partitions: Some(4),
            }),
        )
        .expect("register");

        for sql in [
            "SELECT watch_id, url, phrase, COUNT(*) AS c \
             FROM events GROUP BY watch_id, url, phrase \
             ORDER BY c DESC, watch_id ASC LIMIT 12",
            "SELECT watch_id, url, phrase, COUNT(*) AS c \
             FROM events GROUP BY watch_id, url, phrase \
             ORDER BY c DESC, watch_id DESC LIMIT 12",
        ] {
            let baseline = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = fuse_vortex_plans(Arc::clone(&baseline));
            let display = format!("{}", displayable(fused.as_ref()).indent(true));
            assert!(
                display.contains("FusedTwoPassTopKExec"),
                "query must fuse into FusedTwoPassTopKExec, got:\n{display}"
            );
            let e2e_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let runtime = Arc::new(
                datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                    .with_memory_pool(Arc::clone(&e2e_pool))
                    .build()
                    .expect("runtime"),
            );
            let task_ctx = Arc::new(TaskContext::new(
                None,
                "n4_parity".to_owned(),
                ctx.copied_config(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                runtime,
            ));
            let expected_batches =
                datafusion::physical_plan::collect(baseline, Arc::clone(&task_ctx))
                    .await
                    .expect("baseline collect");
            let actual_batches = datafusion::physical_plan::collect(fused, task_ctx)
                .await
                .expect("fused collect");
            let expected_str = format!(
                "{}",
                arrow::util::pretty::pretty_format_batches(&expected_batches)
                    .expect("fmt expected")
            );
            let actual_str = format!(
                "{}",
                arrow::util::pretty::pretty_format_batches(&actual_batches).expect("fmt actual")
            );
            assert_eq!(actual_str, expected_str, "SQL parity mismatch for: {sql}");
            drop(expected_batches);
            drop(actual_batches);
            assert_eq!(e2e_pool.reserved(), 0);
        }
    }

    // 5. Tight-pool OOM across adaptive partition regimes settles `pool.reserved() == 0`.
    for num_partitions in [64_usize, 256_usize, 1_024_usize] {
        let block_bytes = RegionDepot::pooled_vec_capacity_bytes::<u64>(pass1_scatter_block_elems(
            num_partitions,
        ));
        let oom_limit = num_partitions * size_of::<Pass1PrimShard>() + 2 * block_bytes + 128;
        let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(oom_limit));
        let mut oom_scatter = Pass1PrimScatter::<i64>::try_new(
            num_partitions,
            4,
            SecondaryScalarOrder::Asc { nulls_first: false },
            &oom_pool,
        )
        .expect("oom scatter init");
        let mut hit_oom = false;
        for k in 0..5_000_i64 {
            if let Err(err) = oom_scatter.record_run(k, k.cast_unsigned(), false) {
                assert!(
                    matches!(err, DataFusionError::ResourcesExhausted(_)),
                    "expected ResourcesExhausted on tight pool (num_partitions={num_partitions}), got {err:?}"
                );
                hit_oom = true;
                break;
            }
        }
        assert!(
            hit_oom,
            "tight pool must trigger ResourcesExhausted for num_partitions={num_partitions}"
        );
        drop(oom_scatter);
        assert_eq!(
            oom_pool.reserved(),
            0,
            "OOM scatter pool must settle to 0 on drop for num_partitions={num_partitions}"
        );
    }
}
