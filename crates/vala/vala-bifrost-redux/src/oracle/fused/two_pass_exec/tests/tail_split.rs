/// Builds a synthetic [`FileScanConfig`] with `count` single-file [`FileGroup`]s.
///
/// # Panics
///
/// Panics if `url` fails to parse as an [`ObjectStoreUrl`].
fn build_synthetic_vortex_scan_cfg(
    source: &Arc<VortexSource>,
    url: &str,
    count: usize,
    file_size: u64,
    make_name: impl Fn(usize) -> String,
) -> FileScanConfig {
    let groups: Vec<FileGroup> = (0..count)
        .map(|i| FileGroup::new(vec![PartitionedFile::new(make_name(i), file_size)]))
        .collect();
    FileScanConfigBuilder::new(
        ObjectStoreUrl::parse(url).expect("url"),
        Arc::clone(source) as Arc<dyn FileSource>,
    )
    .with_file_groups(groups)
    .build()
}

/// Asserts that `morsels` carry contiguous non-empty [`FileRange`]s covering `0..file_size`
/// for `expected_path`.
///
/// # Panics
///
/// Panics if any morsel has a mismatched path, missing/non-contiguous range, or incomplete coverage.
fn assert_contiguous_tail_ranges(morsels: &[Morsel], expected_path: &str, file_size: u64) {
    let mut prev_end = 0_i64;
    for m in morsels {
        assert_eq!(m.file.object_meta.location.as_ref(), expected_path);
        let r = m
            .file
            .range
            .as_ref()
            .expect("split file morsels must carry byte FileRange");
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

/// Verifies 18 files / 16 workers rejects `est - 1`, admits `est`, keeps 16 whole files,
/// splits the last 2 tail files into 8 slices each, and settles to 0.
///
/// # Panics
///
/// Panics if pre-admission, unit count, tail-slice geometry, or memory settlement fails.
fn assert_tail_split_scheduler_18_files(source: &Arc<VortexSource>, file_size: u64) {
    let cfg_18 =
        build_synthetic_vortex_scan_cfg(source, "memory://tail-split-18", 18, file_size, |i| {
            format!("part_{i:02}.vortex")
        });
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
        assert_contiguous_tail_ranges(
            &morsels_18[tail_offset..tail_offset + 8],
            &expected_path,
            file_size,
        );
    }
    drop(morsels_18);
    drop(sched_18);
    drop(res_18);
    assert_eq!(pool_18.reserved(), 0);
}

/// Verifies 4 files / 16 workers splits all 4 files into 4 slices each, while
/// divisible 16 files / 16 workers keeps all 16 files indivisible.
///
/// # Panics
///
/// Panics if unit counts, split geometry, or zero-reservation settlement fail.
fn assert_tail_split_scheduler_4_and_16_files(source: &Arc<VortexSource>, file_size: u64) {
    let workers = 16_usize;
    let cfg_4 =
        build_synthetic_vortex_scan_cfg(source, "memory://tail-split-4", 4, file_size, |i| {
            format!("small_{i}.vortex")
        });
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
        assert_contiguous_tail_ranges(
            &morsels_4[file_idx * 4..(file_idx + 1) * 4],
            &expected_path,
            file_size,
        );
    }
    drop(morsels_4);
    drop(sched_4);
    drop(res_4);
    assert_eq!(pool_4.reserved(), 0);

    let cfg_16 =
        build_synthetic_vortex_scan_cfg(source, "memory://tail-split-16", 16, file_size, |i| {
            format!("even_{i:02}.vortex")
        });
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
}

/// Verifies small 1 MiB tail files use the exact same 8-slice worker geometry as large tails.
///
/// # Panics
///
/// Panics if slice geometry or zero-reservation settlement fails.
fn assert_tail_split_scheduler_small_tail(source: &Arc<VortexSource>) {
    let workers = 16_usize;
    let small_size: u64 = 1024 * 1024;
    let cfg_small =
        build_synthetic_vortex_scan_cfg(source, "memory://tail-split-small", 18, small_size, |i| {
            format!("tiny_{i:02}.vortex")
        });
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
}

/// Asserts every retired and active tail block span in `scatter` has fixed
/// `expected_block_elems` capacity and filled retired spans.
///
/// # Panics
///
/// Panics if any retired span is under-filled or any block capacity differs.
fn assert_scatter_block_capacities(scatter: &Pass1PrimScatter<i64>, expected_block_elems: usize) {
    for (shard, retired) in scatter.shards.iter().zip(&scatter.retired) {
        for &span in retired {
            assert_eq!(
                span.len as usize, expected_block_elems,
                "retired spans must be completely filled before chaining"
            );
        }
        if shard.len > 0 {
            assert_eq!(
                usize::from(shard.cap),
                expected_block_elems,
                "active tail block must be fixed 32 KiB (4,096 u64s) for 4 partitions"
            );
        }
    }
}

/// Verifies `Pass1PrimScatter` subdivides worker slabs into fixed 32 KiB blocks
/// with pointer stability, admits repeated + NULL keys, settles to 0, and
/// parks consumed slabs in the governed root's depot, which keeps them
/// charged on the root after the query view settles to 0.
///
/// # Panics
///
/// Panics if block sizing, pointer stability, admission, settlement, or depot reuse fails.
async fn assert_pass1_prim_scatter_pointer_stability_and_depot() {
    let expected_block_elems = pass1_scatter_block_elems(4);
    assert_eq!(expected_block_elems, PASS1_SCATTER_BLOCK_ELEMS_SMALL_PARTS);
    let (root, scatter_pool) = crate::resources::GovernedMemoryRoot::view_for_test(16 << 20);
    let mut scatter = Pass1PrimScatter::<i64>::try_new(
        4,
        8,
        SecondaryScalarOrder::Asc { nulls_first: false },
        &scatter_pool,
    )
    .expect("scatter init");
    for k in 0..24_000_i64 {
        scatter
            .record_run(k, k.cast_unsigned(), k < 10)
            .expect("record run");
    }
    scatter.record_null();

    let first_chained_part = scatter
        .retired
        .iter()
        .position(|r| !r.is_empty())
        .expect("24,000 keys across 4 partitions must chain blocks");
    let first_span = scatter.retired[first_chained_part][0];
    let first_block_ptr = scatter.slabs.span_slice(first_span).as_ptr();
    assert_scatter_block_capacities(&scatter, expected_block_elems);

    for k in 24_000..28_000_i64 {
        scatter
            .record_run(k, k.cast_unsigned(), false)
            .expect("record extra run");
    }
    assert_eq!(
        scatter.slabs.span_slice(first_span).as_ptr(),
        first_block_ptr,
        "retired block must stay pointer-stable across further pushes"
    );

    let admission_spec =
        default_two_pass_admission_spec(1, 8, 0, SecondaryScalarOrder::Asc { nulls_first: false });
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
        assert!(admit_set.is_admitted(k.cast_unsigned()));
    }
    assert_eq!(admit_set.admitted_key_count(), 11);
    drop(admit_set);
    assert_eq!(scatter_pool.reserved(), 0);
    let parked = root.region_depot().parked_bytes();
    assert!(parked >= expected_block_elems * size_of::<u64>());
    assert_eq!(root.reserved(), parked);
}

/// Verifies tight-pool OOM refuses `Pass1PrimScatter` block leases before allocation and settles to 0.
///
/// # Panics
///
/// Panics if OOM is not triggered, returns a non-OOM error, or leaks reserved bytes.
fn assert_pass1_prim_scatter_oom_settlement() {
    let expected_block_elems = pass1_scatter_block_elems(4);
    let oom_limit =
        Pass1PrimScatter::<i64>::header_bytes(4) + 2 * expected_block_elems * size_of::<u64>() + 128;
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
}

/// Returns the 4-column `(ts, watch_id, url, phrase)` schema for tail-split SQL parity fixtures.
fn tail_split_events_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("watch_id", DataType::Int64, true),
        Field::new("url", DataType::Utf8, false),
        Field::new("phrase", DataType::Utf8, false),
    ]))
}

/// Writes 6 Vortex files (1,500 rows each) exercising tail-split + adaptive Pass-1 blocks.
///
/// # Panics
///
/// Panics if batch construction or Vortex file writing fails.
async fn write_k2_tail_blocks_files(
    fixture: &ParityFixture,
    tenant: DataTenantId,
    table_schema: &SchemaRef,
) -> Vec<(String, usize)> {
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
            Arc::clone(table_schema),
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
        let file = fixture
            .write_vortex_batch(
                tenant,
                &format!("tenant/k2_tail_blocks_f{f_idx}.vortex"),
                &rb,
            )
            .await;
        files.push(file);
    }
    files
}

/// Runs `sql` through both DataFusion baseline and `FusedTwoPassTopKExec` and checks parity and 0 leak.
///
/// # Panics
///
/// Panics if fusion declines, outputs differ, or memory leaks.
async fn assert_fused_topk_sql_parity(ctx: &SessionContext, sql: &str, task_id: &str) {
    let baseline = plan_sql(ctx, sql).await;
    let fused = fuse_vortex_plans(Arc::clone(&baseline));
    let display = format!("{}", displayable(fused.as_ref()).indent(true));
    assert!(
        display.contains("FusedTwoPassTopKExec"),
        "query must fuse into FusedTwoPassTopKExec, got:\n{display}"
    );
    let e2e_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let task_ctx = make_pool_task_ctx(ctx, task_id, &e2e_pool);
    let expected = collect(baseline, Arc::clone(&task_ctx))
        .await
        .expect("baseline");
    let actual = collect(fused, task_ctx).await.expect("fused");
    assert_batches_pretty_eq(
        &actual,
        &expected,
        &format!("SQL parity mismatch for: {sql}"),
    );
    drop(expected);
    drop(actual);
    assert_eq!(e2e_pool.reserved(), 0);
}

/// Verifies end-to-end SQL parity across 6 files / 4 workers (tail-split + adaptive blocks).
///
/// # Panics
///
/// Panics if fixture creation, fusion, SQL parity, or zero-reservation settlement fails.
async fn assert_tail_split_e2e_sql_parity() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let table_schema = tail_split_events_schema();
    let files = write_k2_tail_blocks_files(&fixture, tenant, &table_schema).await;

    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
    MultiFileTable {
        schema: table_schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(4),
    }
    .register(&ctx, "events");
    let sql = "SELECT watch_id, url, phrase, COUNT(*) AS c \
               FROM events GROUP BY watch_id, url, phrase \
               ORDER BY c DESC, watch_id ASC LIMIT 12";
    assert_fused_topk_sql_parity(&ctx, sql, "k2_tail_blocks_e2e").await;
}

/// Writes one 600,000-row Vortex file with sequential `row_id`s for real row-range tail-split checks.
///
/// # Panics
///
/// Panics if batch construction or Vortex file writing fails.
async fn write_real_row_range_split_file(
    fixture: &ParityFixture,
    tenant: DataTenantId,
    split_schema: &SchemaRef,
    split_rows: usize,
) -> (String, u64) {
    let split_rb = RecordBatch::try_new(
        Arc::clone(split_schema),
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
    let (rel_path, size) = fixture
        .write_vortex_batch(
            tenant,
            "tenant/k2_real_row_range_tail_split.vortex",
            &split_rb,
        )
        .await;
    (rel_path, u64::try_from(size).expect("fits"))
}

/// Scans one scheduled [`Morsel`] through `split_source` and appends its `row_id` values to `out`.
///
/// # Panics
///
/// Panics if opening the scan stream, decoding batches, or downcasting column 1 fails.
async fn collect_morsel_row_ids(
    split_source: &VortexSource,
    obj_store: &Arc<dyn ObjectStore>,
    split_cfg: &FileScanConfig,
    morsel: Morsel,
    out: &mut Vec<i64>,
) {
    let mut stream = split_source
        .open_scan_batches(
            Arc::clone(obj_store),
            split_cfg,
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
        out.extend_from_slice(col.values());
    }
}

/// Splits one real 600,000-row Vortex file across 4 workers and verifies exact row-identity coverage.
///
/// # Panics
///
/// Panics if scanning misses/duplicates any row ID or leaves memory reserved.
async fn assert_real_row_range_tail_split_identity() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let split_rows = 600_000_usize;
    let split_schema = Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("row_id", DataType::Int64, false),
    ]));
    let (split_rel, split_len) =
        write_real_row_range_split_file(&fixture, tenant, &split_schema, split_rows).await;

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

    let obj_store = fixture.warehouse.storage().objects();
    let mut scanned_ids: Vec<i64> = Vec::with_capacity(split_rows);
    let mut sub_morsel_count = 0_usize;
    while let Some(morsel) = split_sched.next_for_worker(0) {
        sub_morsel_count += 1;
        collect_morsel_row_ids(
            &split_source,
            obj_store,
            &split_cfg,
            morsel,
            &mut scanned_ids,
        )
        .await;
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

/// Verifies Wave K2 invariants end-to-end:
/// 1. [`MorselScheduler::try_new_per_file_reserved`] with 18 files and 16
///    workers keeps the first 16 files whole and splits the last 2 tail
///    files into 8 contiguous byte-range slices each (and with 4 files / 16
///    workers splits all 4 files into 4 slices each), with exact
///    `FusedReservation` pre-admission and zero leaks.
/// 2. [`Pass1PrimScatter`] chains partition-count-adaptive governed [`RegionDepot`]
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
    let sched_schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
    let source = Arc::new(VortexSource::new(
        Arc::clone(&sched_schema).into(),
        oracle_vortex_session(),
    ));
    let file_size: u64 = 64 * 1024 * 1024; // 64 MiB

    assert_tail_split_scheduler_18_files(&source, file_size);
    assert_tail_split_scheduler_4_and_16_files(&source, file_size);
    assert_tail_split_scheduler_small_tail(&source);
    assert_pass1_prim_scatter_pointer_stability_and_depot().await;
    assert_pass1_prim_scatter_oom_settlement();
    assert_tail_split_e2e_sql_parity().await;
    assert_real_row_range_tail_split_identity().await;
}

/// Verifies adaptive block capacities and strictly lower block turnover than fixed 4 KiB blocks.
///
/// # Panics
///
/// Panics if retired/tail capacities mismatch or turnover is not strictly reduced.
fn assert_adaptive_block_turnover(
    scatter: &Pass1PrimScatter<i64>,
    num_partitions: usize,
    expected_elems: usize,
) {
    const FIXED_4K_ELEMS: usize = 512;

    let mut actual_blocks = 0usize;
    let mut fixed_4k_blocks = 0usize;
    let mut retired_blocks = 0usize;
    for (part, (shard, retired)) in scatter.shards.iter().zip(&scatter.retired).enumerate() {
        for &span in retired {
            assert_eq!(
                span.len as usize, expected_elems,
                "retired block must be completely filled for num_partitions={num_partitions}"
            );
            retired_blocks += 1;
        }
        if shard.len > 0 {
            assert_eq!(
                usize::from(shard.cap),
                expected_elems,
                "active tail block capacity mismatch for num_partitions={num_partitions}"
            );
        }
        actual_blocks += retired.len() + usize::from(shard.cap > 0);
        fixed_4k_blocks += scatter.partition_len(part).div_ceil(FIXED_4K_ELEMS);
    }
    assert!(
        retired_blocks > 0,
        "realistic scatter workload for num_partitions={num_partitions} must retire blocks"
    );
    assert!(
        actual_blocks < fixed_4k_blocks,
        "adaptive blocks ({actual_blocks}) must allocate strictly fewer blocks than fixed 4 KiB ({fixed_4k_blocks}) for num_partitions={num_partitions}"
    );
}

/// Verifies adaptive block sizing, turnover reduction, admission exactness, and 0 settlement
/// for a single `num_partitions` regime.
///
/// # Panics
///
/// Panics if block sizing, turnover reduction, admitted keys, or memory settlement fail.
async fn assert_adaptive_block_sizing_for_partitions(
    num_partitions: usize,
    expected_elems: usize,
    runs_per_part: usize,
) {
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
        scatter
            .record_run(k, k.cast_unsigned(), idx < 12)
            .expect("record run");
    }
    assert_adaptive_block_turnover(&scatter, num_partitions, expected_elems);

    let admission_spec =
        default_two_pass_admission_spec(1, 16, 0, SecondaryScalarOrder::Asc { nulls_first: false });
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

/// Verifies a duplicate run straddling the exact `block_elems - 1` slot fills the retired block completely.
///
/// # Panics
///
/// Panics if block rollover, top-4 Desc admission, or zero settlement fails.
async fn assert_straddling_duplicate_fills_retired_block() {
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
    assert_eq!(scatter.retired[0].len(), 1);
    let retired = scatter.retired[0][0];
    let retired_slice = scatter.slabs.span_slice(retired);
    assert_eq!(retired_slice.len(), block_elems);
    assert_eq!(
        retired_slice[block_elems - 1],
        straddle_key,
        "first copy of straddling duplicate must fill last slot of retired block"
    );
    assert_eq!(scatter.shard_cur_slice(0), &[straddle_key]);
    assert_eq!(scatter.partition_len(0), block_elems + 1);

    let admission_spec =
        default_two_pass_admission_spec(1, 4, 0, SecondaryScalarOrder::Desc { nulls_first: false });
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

/// Verifies [`Pass1TopKFloor`] empty (`limit == 0`) and `Asc` boundary exactness on `i64::MIN`/`MAX`.
///
/// # Panics
///
/// Panics if threshold consideration or retained floor contents mismatch.
fn assert_pass1_topk_floor_asc_boundaries() {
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
}

/// Verifies [`Pass1TopKFloor`] `Desc` boundary exactness on `i64` and `u64` extremes.
///
/// # Panics
///
/// Panics if threshold consideration or retained floor contents mismatch.
fn assert_pass1_topk_floor_desc_boundaries() {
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

/// Writes 4 Vortex files (2,048 rows each) with duplicates, singleton floor ties, and NULLs.
///
/// # Panics
///
/// Panics if batch construction or Vortex file writing fails.
async fn write_n4_adaptive_blocks_files(
    fixture: &ParityFixture,
    tenant: DataTenantId,
    table_schema: &SchemaRef,
) -> Vec<(String, usize)> {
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
            Arc::clone(table_schema),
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
        let file = fixture
            .write_vortex_batch(
                tenant,
                &format!("tenant/n4_adaptive_blocks_f{f_idx}.vortex"),
                &rb,
            )
            .await;
        files.push(file);
    }
    files
}

/// Verifies end-to-end SQL parity for both Asc and Desc secondary orders with duplicates and NULLs.
///
/// # Panics
///
/// Panics if fixture creation, fusion, SQL parity, or zero-reservation settlement fails.
async fn assert_adaptive_blocks_sql_parity() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let table_schema = tail_split_events_schema();
    let files = write_n4_adaptive_blocks_files(&fixture, tenant, &table_schema).await;

    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
    MultiFileTable {
        schema: table_schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(4),
    }
    .register(&ctx, "events");

    for sql in [
        "SELECT watch_id, url, phrase, COUNT(*) AS c \
         FROM events GROUP BY watch_id, url, phrase \
         ORDER BY c DESC, watch_id ASC LIMIT 12",
        "SELECT watch_id, url, phrase, COUNT(*) AS c \
         FROM events GROUP BY watch_id, url, phrase \
         ORDER BY c DESC, watch_id DESC LIMIT 12",
    ] {
        assert_fused_topk_sql_parity(&ctx, sql, "n4_parity").await;
    }
}

/// Verifies tight-pool OOM rejects adaptive scatter growth and settles to 0 for `num_partitions`.
///
/// # Panics
///
/// Panics if OOM is not triggered, returns a non-OOM error, or leaks memory on drop.
fn assert_adaptive_blocks_oom_for_partitions(num_partitions: usize) {
    let block_bytes =
        RegionDepot::pooled_vec_capacity_bytes::<u64>(pass1_scatter_block_elems(num_partitions));
    let oom_limit = Pass1PrimScatter::<i64>::header_bytes(num_partitions) + 2 * block_bytes + 128;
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
    for (num_partitions, expected_elems, runs_per_part) in [
        (64_usize, 4_096_usize, 6_000_usize),
        (256_usize, 2_048_usize, 3_000_usize),
        (1_024_usize, 1_024_usize, 1_500_usize),
        (2_048_usize, 1_024_usize, 1_200_usize),
    ] {
        assert_adaptive_block_sizing_for_partitions(num_partitions, expected_elems, runs_per_part)
            .await;
    }

    assert_straddling_duplicate_fills_retired_block().await;
    assert_pass1_topk_floor_asc_boundaries();
    assert_pass1_topk_floor_desc_boundaries();
    assert_adaptive_blocks_sql_parity().await;

    for num_partitions in [64_usize, 256_usize, 1_024_usize] {
        assert_adaptive_blocks_oom_for_partitions(num_partitions);
    }
}

/// Verifies worker-owned scatter slabs subdivide across multiple partitions
/// with disjoint spans and `PooledInitializedU64` settles to 0 on tight OOM.
#[test]
fn scatter_region_subdivision_and_tight_oom_cleanup() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut scatter = Pass1PrimScatter::<i64>::try_new(
        8,
        4,
        SecondaryScalarOrder::Asc { nulls_first: false },
        &pool,
    )
    .expect("scatter init");
    for k in 0..40_000_i64 {
        scatter
            .record_run(k, k.cast_unsigned(), k % 17 == 0)
            .expect("record run");
    }
    let total_blocks: usize = scatter
        .shards
        .iter()
        .zip(&scatter.retired)
        .map(|(s, r)| r.len() + usize::from(s.cap > 0))
        .sum();
    assert!(total_blocks >= 8);
    assert!(
        scatter.slabs.slabs.len() < total_blocks,
        "slabs ({}) must be subdivided across multiple partition blocks ({total_blocks})",
        scatter.slabs.slabs.len()
    );
    drop(scatter);
    assert_eq!(pool.reserved(), 0);

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4096));
    let err = crate::resources::memory::PooledInitializedU64::try_take(
        RegionDepot::governing(&tight),
        4_096,
        "tight_t1",
        &tight,
    )
    .err()
    .expect("32 KiB checkout must fail under 4 KiB limit");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight.reserved(), 0);

    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let (gov_depot, gov_pool) = RegionDepot::for_pool(raw);
    gov_depot.put_initialized_u64_vec(vec![7_u64; 1_024]);
    gov_depot.put_vec(Vec::<u64>::with_capacity(1_024));
    let mut gov_res = FusedReservation::new("gov_u64", &gov_pool);
    let popped = gov_depot
        .try_take_initialized_u64_vec(1_024, &mut gov_res)
        .expect("lazy checkout from governed depot");
    assert_eq!(popped.len(), 1_024);
    assert_eq!(gov_depot.parked_bytes(), 8_192);
    drop((popped, gov_res));
    assert_eq!(gov_depot.trim_to(0), 8_192);
    assert_eq!(gov_pool.reserved(), 0);
}

/// Verifies recycled `t1_storage` preserves stale non-zero tail words without
/// full-buffer `memset(0)` while `T1::try_open` produces exact group sums.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn recycled_t1_storage_stale_data_safety() {
    use crate::oracle::engine::block_store::BlockStore;
    use crate::oracle::engine::owner::PartitionInput;
    use crate::oracle::engine::{RecordDesc, SlotKind};

    let depot = Arc::new(RegionDepot::with_max_bytes(4 << 30));
    let parked_words = 6_144_usize;
    let t1_words = 6_144_usize;
    let stale_word = 0xDEAD_BEEF_CAFE_BABE_u64;
    let stale_vec = vec![stale_word; parked_words];
    let stale_ptr = stale_vec.as_ptr() as usize;
    depot.put_initialized_u64_vec(stale_vec);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut storage = crate::resources::memory::PooledInitializedU64::try_take(
        Arc::clone(&depot),
        t1_words,
        "stale_t1",
        &pool,
    )
    .expect("checkout recycled t1_storage");
    assert_eq!(storage.buf.as_ptr() as usize, stale_ptr);
    assert_eq!(storage.buf[t1_words - 1], stale_word);

    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let plan = T1Plan {
        pinned_partition_bits: Some(4),
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut storage.buf[..t1_words], &desc, plan).expect("t1 open");
    let num_parts = 16_usize;
    let mut store = BlockStore::new(num_parts, desc.words(), FusedReservation::new("bs", &pool))
        .expect("store");
    for g in 0..32_u64 {
        t1.push(&[g, 1], &mut store).expect("push 1");
        t1.push(&[g, 2], &mut store).expect("push 2");
    }
    t1.finish(&mut store).expect("finish");
    let total_count: u64 = (0..u32::try_from(num_parts).expect("parts fit u32"))
        .map(|p| {
            let mut sum = 0_u64;
            let _ = store.visit_partition(p, &mut |chunk| {
                for rec in chunk.chunks_exact(desc.words()) {
                    sum += rec[1];
                }
                Ok(std::ops::ControlFlow::Continue(()))
            });
            sum
        })
        .sum();
    assert_eq!(total_count, 32 * 3);
    drop(storage);
    drop(store);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies the compact 2,048-partition Pass-1 scatter preserves every
/// scattered copy exactly: duplicate runs that
/// straddle block and slab boundaries land twice and singletons once in their
/// own radix partition, every retired block is full, and draining moves every
/// span into its partition bucket before the pool settles to 0.
///
/// # Errors
///
/// Propagates a failed scatter init, run count conversion, or recorded run.
///
/// # Panics
///
/// Panics if a copy is lost, duplicated, or misrouted, or
/// memory does not settle.
#[test]
fn pass1_compact_cursors_preserve_runs_across_blocks_and_slabs(
) -> Result<(), Box<dyn std::error::Error>> {
    let parts = 2_048_usize;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
    let mut scatter = Pass1PrimScatter::<i64>::try_new(
        parts,
        8,
        SecondaryScalarOrder::Asc { nulls_first: false },
        &pool,
    )?;
    let runs = i64::try_from(parts * scatter.block_elems + parts * 64)?;
    let is_dup = |k: i64| k % 3 == 0;
    for k in 0..runs {
        scatter.record_run(k, k.cast_unsigned(), is_dup(k))?;
    }
    assert!(scatter.retired.iter().any(|r| !r.is_empty()), "blocks must roll over");
    assert!(scatter.slabs.slabs.len() > 1, "blocks must span several slabs");

    let mut copies = Vec::new();
    for (part, (shard, retired)) in scatter.shards.iter().zip(&scatter.retired).enumerate() {
        let tail = scatter.shard_cur_slice(part);
        for &span in retired {
            assert_eq!(span.len as usize, scatter.block_elems, "retired block must be full");
        }
        let keys = retired
            .iter()
            .flat_map(|&span| scatter.slabs.span_slice(span))
            .chain(tail);
        for &raw in keys {
            assert_eq!(partition_for_raw_key(raw, parts - 1), part, "key misrouted");
            copies.push(raw);
        }
        assert_eq!(usize::from(shard.len), tail.len());
    }
    copies.sort_unstable();
    let mut cursor = copies.iter().copied().peekable();
    for k in 0..runs {
        let expected = if is_dup(k) { 2 } else { 1 };
        for _ in 0..expected {
            assert_eq!(cursor.next(), Some(k.cast_unsigned()), "missing copy of {k}");
        }
    }
    assert_eq!(cursor.next(), None, "no extra copies");

    let span_counts: Vec<usize> = (0..parts).map(|p| scatter.non_empty_block_count(p)).collect();
    let lens: Vec<usize> = (0..parts).map(|p| scatter.partition_len(p)).collect();
    let mut buckets: Vec<Pass1PrimBucket> = (0..parts).map(|_| Pass1PrimBucket::default()).collect();
    scatter.drain_into_buckets(0, &mut buckets);
    for (part, bucket) in buckets.iter().enumerate() {
        assert_eq!(bucket.spans.len(), span_counts[part]);
        assert_eq!(bucket.total_len, lens[part]);
        assert_eq!(scatter.partition_len(part), 0, "drain must reset partition {part}");
    }
    drop(buckets);
    drop(scatter);
    assert_eq!(pool.reserved(), 0);
    Ok(())
}
