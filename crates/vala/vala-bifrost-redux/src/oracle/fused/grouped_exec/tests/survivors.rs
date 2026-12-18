/// Builds the input table schema with explicit Parquet field ID metadata for
/// the global-survivor Top-K fixture.
fn survivor_input_schema() -> SchemaRef {
    let field_key = Field::new("url", DataType::Utf8, true).with_metadata(HashMap::from([(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        "20".to_owned(),
    )]));
    Arc::new(Schema::new(vec![field_key]))
}

/// Builds the output `(url, c)` schema emitted by the global-survivor Top-K
/// `FusedDictGroupExec` fixture.
fn survivor_output_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]))
}

/// Returns the object-store URL used by the global-survivor Top-K test
/// fixture.
///
/// # Panics
///
/// Panics if the static test URL fails to parse.
fn survivor_store_url() -> ObjectStoreUrl {
    ObjectStoreUrl::parse("memory://late_topk_test/").expect("url")
}

/// Constructs the deterministic skewed key distribution and exact expected
/// count map used to verify late global survivor rendering.
///
/// Includes 8 strict top keys, 12 `K=10` boundary-tied keys, 90 `NULL` rows,
/// 984 mid-tier keys, 20 `K=1010` boundary-tied keys, and 3,000 low-count tail
/// keys that must be globally eliminated before output rendering.
///
/// # Panics
///
/// Panics if any fixture count does not fit in `i64`.
fn build_survivor_dataset() -> (Vec<Option<String>>, BTreeMap<Option<String>, i64>) {
    let mut all_rows: Vec<Option<String>> = Vec::with_capacity(28_000);
    let mut expected_counts: BTreeMap<Option<String>, i64> = BTreeMap::new();
    let mut push_key = |k: Option<String>, cnt: usize| {
        *expected_counts.entry(k.clone()).or_insert(0) += i64::try_from(cnt).expect("cnt fits i64");
        for _ in 0..cnt {
            all_rows.push(k.clone());
        }
    };

    for i in 0..8_usize {
        let cnt = 120 - i * 2;
        push_key(
            Some(format!("https://cdn.wyrd.internal/org-01/top/entry-{i:03}")),
            cnt,
        );
    }
    for i in 0..12_usize {
        push_key(
            Some(format!(
                "https://cdn.wyrd.internal/org-01/tie10/entry-{i:02}"
            )),
            90,
        );
    }
    push_key(None, 90);
    for i in 0..984_usize {
        push_key(
            Some(format!(
                "https://cdn.wyrd.internal/org-01/mid/shard-{:02}/entry-{i:04}",
                i / 32
            )),
            20,
        );
    }
    for i in 0..20_usize {
        push_key(
            Some(format!(
                "https://cdn.wyrd.internal/org-01/tie1010/entry-{i:02}"
            )),
            15,
        );
    }
    for i in 0..3_000_usize {
        push_key(
            Some(format!(
                "https://cdn.wyrd.internal/org-01/tail/shard-{:02}/entry-{i:04}",
                i / 64
            )),
            1,
        );
    }
    (all_rows, expected_counts)
}

/// Splits `all_rows` across 4 persisted compressed front-coded Vortex files so
/// parallel scan workers merge cross-file dictionaries into 64 radix
/// partitions.
///
/// # Panics
///
/// Panics if batch construction, Vortex sealing, or writing fixture files
/// fails.
async fn write_survivor_vortex_files(
    dir_path: &std::path::Path,
    schema: &SchemaRef,
    all_rows: Vec<Option<String>>,
) -> Vec<FileGroup> {
    let tenant = *crate::oracle::exec::tests::FIXTURE_TENANT;
    let num_files = 4_usize;
    let mut file_buckets: Vec<Vec<Option<String>>> = (0..num_files).map(|_| Vec::new()).collect();
    for (idx, row) in all_rows.into_iter().enumerate() {
        file_buckets[idx % num_files].push(row);
    }
    let mut file_groups: Vec<FileGroup> = Vec::with_capacity(num_files);
    for (f_idx, rows) in file_buckets.into_iter().enumerate() {
        let rb = RecordBatch::try_new(Arc::clone(schema), vec![Arc::new(StringArray::from(rows))])
            .expect("record batch");
        let rel_path = format!("late_topk_part_{f_idx}.vortex");
        let rel_owned = rel_path.clone();
        let file_bytes = tokio::task::spawn_blocking(move || {
            let mut writer = BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                rb.schema_ref(),
                &rel_owned,
                crate::vortex::VortexWriterOptions {
                    two_layer_compact: true,
                    ..crate::vortex::VortexWriterOptions::default()
                },
            )
            .expect("writer opens");
            writer.write(&rb).expect("write batch");
            writer.finish(tenant, None).expect("seal").2
        })
        .await
        .expect("join seal");
        std::fs::write(dir_path.join(&rel_path), &file_bytes).expect("write file");
        let file_size = u64::try_from(file_bytes.len()).expect("u64");
        file_groups.push(FileGroup::new(vec![PartitionedFile::new(
            rel_path, file_size,
        )]));
    }
    file_groups
}

/// Returns `expected_counts` sorted by `(count DESC, key)` according to
/// `key_desc` and `nulls_first`.
fn sort_survivor_expected(
    expected_counts: &BTreeMap<Option<String>, i64>,
    key_desc: bool,
    nulls_first: bool,
) -> Vec<(Option<String>, i64)> {
    let mut rows: Vec<(Option<String>, i64)> = expected_counts
        .iter()
        .map(|(k, &c)| (k.clone(), c))
        .collect();
    rows.sort_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| match (&a.0, &b.0) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => {
                if nulls_first {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                }
            }
            (Some(_), None) => {
                if nulls_first {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                }
            }
            (Some(ka), Some(kb)) => {
                if key_desc {
                    kb.cmp(ka)
                } else {
                    ka.cmp(kb)
                }
            }
        })
    });
    rows
}

/// Constructs a warehouse-backed [`FusedDictGroupExec`] configured with
/// `top_k` and `hooks` over `file_groups`.
///
/// # Panics
///
/// Panics if the warehouse file source is not a [`VortexSource`].
fn make_survivor_exec(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    file_groups: &[FileGroup],
    top_k: DictTopKSpec,
    hooks: DictExecTestHooks,
) -> Arc<dyn ExecutionPlan> {
    let tenant = *crate::oracle::exec::tests::FIXTURE_TENANT;
    let url = survivor_store_url();
    let out_schema = survivor_output_schema();
    let file_src = crate::oracle::vortex_scan::vortex_source(
        &HotObjects::Warehouse(Arc::clone(warehouse)),
        tenant,
        schema,
    );
    let vortex_src = Arc::new(
        file_src
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone(),
    );
    let fsc = FileScanConfigBuilder::new(url, file_src)
        .with_file_groups(file_groups.to_vec())
        .build();
    let spec = FusedDictGroupSpec {
        file_scan_config: fsc,
        vortex_source: vortex_src,
        source_scan_col: 0,
        source_field: Arc::clone(&schema.fields()[0]),
        key_expr: None,
        key_output_type: DataType::Utf8,
        aggs: vec![DictGroupAggKind::CountStar],
        output_mode: AggregateOutputMode::Single,
        output_schema: out_schema,
        has_filter: false,
    };
    Arc::new(
        FusedDictGroupExec::from_spec(spec)
            .with_top_k(Some(top_k))
            .with_test_hooks(hooks),
    )
}

/// Builds a 16-partition [`TaskContext`] backed by `pool` and a local
/// filesystem object store rooted at `dir_path`.
///
/// # Panics
///
/// Panics if the local filesystem store or DataFusion runtime fails to build.
fn make_survivor_task_ctx(
    dir_path: &std::path::Path,
    pool: Arc<dyn MemoryPool>,
) -> Arc<TaskContext> {
    let url = survivor_store_url();
    let local_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(LocalFileSystem::new_with_prefix(dir_path).expect("local fs"));
    let runtime = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(pool)
            .build()
            .expect("runtime"),
    );
    runtime.register_object_store(url.as_ref(), local_store);
    let cfg = SessionConfig::new().with_target_partitions(16);
    Arc::new(
        TaskContext::default()
            .with_session_config(cfg)
            .with_runtime(runtime),
    )
}

/// Extracts ordered `(key, count)` pairs from emitted survivor result batches.
///
/// # Panics
///
/// Panics if column 0 is not `StringArray` or column 1 is not `Int64Array`.
fn extract_survivor_rows(batches: &[RecordBatch]) -> Vec<(Option<String>, i64)> {
    let mut out = Vec::new();
    for b in batches {
        let k_col = b
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8 key col");
        let c_col = b
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64 count col");
        for row in 0..b.num_rows() {
            let key = if k_col.is_null(row) {
                None
            } else {
                Some(k_col.value(row).to_owned())
            };
            out.push((key, c_col.value(row)));
        }
    }
    out
}

/// Verifies Case 1 (`K = 10`, `ORDER BY count DESC, key ASC NULLS LAST`)
/// parity, elimination metrics, tie-comparison decode bounds, and pool
/// settlement.
///
/// # Panics
///
/// Panics if execution fails or any parity, metric, or reservation assertion
/// fails.
async fn verify_survivor_k10_asc_nulls_last(
    dir_path: &std::path::Path,
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    file_groups: &[FileGroup],
    expected_counts: &BTreeMap<Option<String>, i64>,
) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let hooks = DictExecTestHooks::default();
    let metrics = Arc::clone(&hooks.compact_render_metrics);
    let exec = make_survivor_exec(
        warehouse,
        schema,
        file_groups,
        DictTopKSpec {
            limit: 10,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        hooks,
    );
    let batches = collect(exec, make_survivor_task_ctx(dir_path, Arc::clone(&pool)))
        .await
        .expect("K=10 ASC NULLS LAST");
    let actual = extract_survivor_rows(&batches);
    let expected: Vec<_> = sort_survivor_expected(expected_counts, false, false)
        .into_iter()
        .take(10)
        .collect();
    assert_eq!(actual, expected, "K=10 ASC NULLS LAST exact parity");
    assert!(
        metrics.radix_partitions.load(Ordering::Relaxed) >= 64,
        "must run across >= 64 radix partitions"
    );
    assert!(
        metrics
            .globally_eliminated_candidates
            .load(Ordering::Relaxed)
            > 0,
        "must globally eliminate lower-count candidates before rendering"
    );
    assert_eq!(
        metrics.eliminated_output_renderings.load(Ordering::Relaxed),
        0,
        "zero output-payload renderings for globally eliminated candidates"
    );
    assert!(
        metrics.output_payload_renderings.load(Ordering::Relaxed) <= 10,
        "output renderings must be <= K (10), got {}",
        metrics.output_payload_renderings.load(Ordering::Relaxed)
    );
    assert_eq!(
        metrics.tie_comparison_decodes.load(Ordering::Relaxed),
        12,
        "only the 12 K=10 boundary-tied keys may decode for tie comparison"
    );
    assert!(
        metrics
            .max_compressed_restart_entries
            .load(Ordering::Relaxed)
            <= FRONT_CODE_BLOCK_SIZE,
        "each touched compressed restart block must decode <= 32 entries"
    );
    drop(batches);
    assert_eq!(pool.reserved(), 0, "K=10 ASC pool must settle to 0");
}

/// Verifies Case 2 (`K = 10`, `ORDER BY count DESC, key DESC NULLS FIRST`)
/// parity, exact non-null rendering count, tie decodes, and pool settlement.
///
/// # Panics
///
/// Panics if execution fails or any parity, metric, or reservation assertion
/// fails.
async fn verify_survivor_k10_desc_nulls_first(
    dir_path: &std::path::Path,
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    file_groups: &[FileGroup],
    expected_counts: &BTreeMap<Option<String>, i64>,
) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let hooks = DictExecTestHooks::default();
    let metrics = Arc::clone(&hooks.compact_render_metrics);
    let exec = make_survivor_exec(
        warehouse,
        schema,
        file_groups,
        DictTopKSpec {
            limit: 10,
            count_agg_idx: 0,
            key_tie_break: Some((true, true)),
        },
        hooks,
    );
    let batches = collect(exec, make_survivor_task_ctx(dir_path, Arc::clone(&pool)))
        .await
        .expect("K=10 DESC NULLS FIRST");
    let actual = extract_survivor_rows(&batches);
    let expected: Vec<_> = sort_survivor_expected(expected_counts, true, true)
        .into_iter()
        .take(10)
        .collect();
    assert_eq!(actual, expected, "K=10 DESC NULLS FIRST exact parity");
    assert_eq!(
        metrics.eliminated_output_renderings.load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        metrics.output_payload_renderings.load(Ordering::Relaxed),
        9,
        "9 non-null survivors + 1 NULL row = 10 rows"
    );
    assert_eq!(metrics.tie_comparison_decodes.load(Ordering::Relaxed), 12);
    assert!(
        metrics
            .max_compressed_restart_entries
            .load(Ordering::Relaxed)
            <= FRONT_CODE_BLOCK_SIZE
    );
    drop(batches);
    assert_eq!(pool.reserved(), 0, "K=10 DESC NULLS FIRST pool must settle");
}

/// Verifies Cases 3 and 3b (`K = 1010`, `LIMIT 10 OFFSET 1000`) for the given
/// `(key_desc, nulls_first)` tie-breaking order.
///
/// # Panics
///
/// Panics if execution fails or any parity, elimination, or reservation
/// assertion fails.
async fn verify_survivor_k1010_offset(
    dir_path: &std::path::Path,
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    file_groups: &[FileGroup],
    expected_counts: &BTreeMap<Option<String>, i64>,
    key_tie_break: (bool, bool),
) {
    let (key_desc, nulls_first) = key_tie_break;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let hooks = DictExecTestHooks::default();
    let metrics = Arc::clone(&hooks.compact_render_metrics);
    let inner = make_survivor_exec(
        warehouse,
        schema,
        file_groups,
        DictTopKSpec {
            limit: 1010,
            count_agg_idx: 0,
            key_tie_break: Some(key_tie_break),
        },
        hooks,
    );
    let limited: Arc<dyn ExecutionPlan> = Arc::new(GlobalLimitExec::new(inner, 1000, Some(10)));
    let batches = collect(limited, make_survivor_task_ctx(dir_path, Arc::clone(&pool)))
        .await
        .expect("K=1010 LIMIT 10 OFFSET 1000");
    let actual = extract_survivor_rows(&batches);
    let expected: Vec<_> = sort_survivor_expected(expected_counts, key_desc, nulls_first)
        .into_iter()
        .skip(1000)
        .take(10)
        .collect();
    assert_eq!(actual.len(), 10, "OFFSET 1000 LIMIT 10 must emit 10 rows");
    assert_eq!(
        actual, expected,
        "K=1010 (key_desc={key_desc}, nulls_first={nulls_first}) OFFSET 1000 exact parity"
    );
    assert!(metrics.radix_partitions.load(Ordering::Relaxed) >= 64);
    assert!(
        metrics
            .globally_eliminated_candidates
            .load(Ordering::Relaxed)
            >= 3_000,
        "all 3_000 low-count tail keys must be eliminated by global count reduction"
    );
    assert_eq!(
        metrics.eliminated_output_renderings.load(Ordering::Relaxed),
        0
    );
    assert!(
        metrics.output_payload_renderings.load(Ordering::Relaxed) <= 1010,
        "output renderings before OFFSET must be <= K (1010), got {}",
        metrics.output_payload_renderings.load(Ordering::Relaxed)
    );
    assert_eq!(
        metrics.tie_comparison_decodes.load(Ordering::Relaxed),
        20,
        "only the 20 K=1010 boundary-tied keys may decode for tie comparison"
    );
    assert!(
        metrics
            .max_compressed_restart_entries
            .load(Ordering::Relaxed)
            <= FRONT_CODE_BLOCK_SIZE
    );
    drop(batches);
    assert_eq!(
        pool.reserved(),
        0,
        "K=1010 (key_desc={key_desc}, nulls_first={nulls_first}) pool must settle to 0"
    );
}

/// Verifies Case 4 (`K = 8`, clean cut with zero boundary ties) performs zero
/// tie-comparison decodes and renders exactly 8 output payloads.
///
/// # Panics
///
/// Panics if execution fails or any parity, metric, or reservation assertion
/// fails.
async fn verify_survivor_k8_no_ties(
    dir_path: &std::path::Path,
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    file_groups: &[FileGroup],
    expected_counts: &BTreeMap<Option<String>, i64>,
) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let hooks = DictExecTestHooks::default();
    let metrics = Arc::clone(&hooks.compact_render_metrics);
    let exec = make_survivor_exec(
        warehouse,
        schema,
        file_groups,
        DictTopKSpec {
            limit: 8,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        hooks,
    );
    let batches = collect(exec, make_survivor_task_ctx(dir_path, Arc::clone(&pool)))
        .await
        .expect("K=8 no ties");
    let actual = extract_survivor_rows(&batches);
    let expected: Vec<_> = sort_survivor_expected(expected_counts, false, false)
        .into_iter()
        .take(8)
        .collect();
    assert_eq!(actual, expected, "K=8 exact parity");
    assert_eq!(metrics.tie_comparison_decodes.load(Ordering::Relaxed), 0);
    assert_eq!(metrics.output_payload_renderings.load(Ordering::Relaxed), 8);
    assert_eq!(
        metrics.eliminated_output_renderings.load(Ordering::Relaxed),
        0
    );
    drop(batches);
    assert_eq!(pool.reserved(), 0, "K=8 pool must settle to 0");
}

/// Verifies Case 5: mid-flight execution cancellation across all 4 scan
/// workers settles every memory reservation to `0`.
///
/// # Panics
///
/// Panics if cancellation does not fail with a cancellation error or leaves
/// reserved bytes behind.
async fn verify_survivor_mid_flight_cancellation(
    dir_path: &std::path::Path,
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    file_groups: &[FileGroup],
) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let cancel = CancellationToken::new();
    // 4 files => 4 scan workers + 1 test driver = 5 barrier participants.
    // Cancelling right after workers reach the barrier exercises real
    // in-flight cancellation while sibling workers hold admitted memory.
    let barrier = Arc::new(Barrier::new(5));
    let hooks = DictExecTestHooks {
        worker_barrier: Some(Arc::clone(&barrier)),
        cancel_override: Some(cancel.clone()),
        ..DictExecTestHooks::default()
    };
    let exec = make_survivor_exec(
        warehouse,
        schema,
        file_groups,
        DictTopKSpec {
            limit: 10,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        hooks,
    );
    let cancel_driver = cancel.clone();
    let driver = tokio::spawn(async move {
        barrier.wait().await;
        cancel_driver.cancel();
    });
    let err = collect(exec, make_survivor_task_ctx(dir_path, Arc::clone(&pool)))
        .await
        .expect_err("mid-flight cancelled query must fail");
    driver.await.expect("cancel driver");
    assert!(
        err.to_string().contains("cancelled"),
        "expected cancellation error, got {err}"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "mid-flight cancellation must settle pool to 0"
    );
}

/// Verifies Case 6a: stage-specific refusal inside `reduce_and_emit_engine_top_k`
/// refuses the 16 x 2 KiB key payload allocation with `ResourcesExhausted` and
/// settles `stage_pool.reserved() == 0`.
///
/// # Panics
///
/// Panics if offset conversions fail or the stage refusal does not settle to 0.
fn verify_survivor_stage_refusal() {
    use std::sync::atomic::AtomicUsize;

    use crate::oracle::engine::key::CodeRepresentative;

    let out_schema = survivor_output_schema();
    let mut raw_bytes = Vec::new();
    let mut offsets = vec![0_u32];
    for i in 0..64_usize {
        let s = format!(
            "https://cdn.wyrd.internal/long-key-{i:04}-{}",
            "x".repeat(2_048)
        );
        raw_bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(raw_bytes.len()).expect("u32 offset"));
    }
    let flat = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: vortex::buffer::Buffer::<u32>::from(offsets),
            bytes: raw_bytes,
            is_sorted: true,
            empty_code: None,
            is_binary: false,
        },
        reservation: None,
    }));
    let tk = DictTopKSpec {
        limit: 16,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let source = Arc::new(VortexSource::new(
        datafusion_datasource::TableSchema::from(survivor_input_schema()),
        VortexSession::empty(),
    ));
    let spec = Arc::new(FusedDictGroupSpec {
        file_scan_config: datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
            survivor_store_url(),
            Arc::clone(&source) as Arc<_>,
        )
        .build(),
        vortex_source: source,
        source_scan_col: 0,
        source_field: Arc::new(Field::new("k", DataType::Utf8, true)),
        key_expr: None,
        key_output_type: DataType::Utf8,
        output_mode: AggregateOutputMode::Single,
        aggs: vec![DictGroupAggKind::CountStar],
        output_schema: Arc::clone(&out_schema),
        has_filter: false,
    });
    let layout =
        Arc::new(super::EngineCountLayout::try_new(&spec, Some(tk), None).expect("layout"));
    let cands: Vec<_> = (0..64_u32)
        .map(|code| super::EngineCandidateRow {
            is_null: false,
            count_star: 50,
            count_nonnull: 50,
            sort_cnt: 50,
            rep: CodeRepresentative::new(0, code),
            resolved_bytes: None,
        })
        .collect();
    let stage_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4_096));
    let cancel = tokio_util::sync::CancellationToken::new();
    let merge_shared = super::EngineMergeShared {
        stores: Vec::new(),
        parts_by_id: vec![Some(super::RetainedPartSource::Dict(
            DictValuesSlice::Flat(flat),
        ))],
        layout,
        spec,
        pbits: super::FRONT_LIGHT_PBITS,
        top_k: Some(tk),
        global_floor: None,
        next_part: AtomicUsize::new(0),
        cancel: cancel.clone(),
        cancel_flag: crate::oracle::engine::topk::CancelFlag::new(cancel),
        pool: Arc::clone(&stage_pool),
        work_diag: None,
        render_metrics: None,
    };
    let stage_err = super::reduce_and_emit_engine_top_k(cands, &merge_shared, tk, &stage_pool)
        .expect_err("stage-specific tight pool must refuse survivor payload rendering");
    assert!(matches!(stage_err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(stage_pool.reserved(), 0);
}

/// Verifies Case 6b: end-to-end tight-pool refusal returns
/// `ResourcesExhausted` and settles `tight_pool.reserved() == 0`.
///
/// # Panics
///
/// Panics if tight-pool execution succeeds, returns a non-OOM error, or leaks
/// reservations.
async fn verify_survivor_end_to_end_tight_pool_refusal(
    dir_path: &std::path::Path,
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    file_groups: &[FileGroup],
) {
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4_096));
    let hooks = DictExecTestHooks::default();
    let exec = make_survivor_exec(
        warehouse,
        schema,
        file_groups,
        DictTopKSpec {
            limit: 1010,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        },
        hooks,
    );
    let err = collect(
        exec,
        make_survivor_task_ctx(dir_path, Arc::clone(&tight_pool)),
    )
    .await
    .expect_err("tight pool must refuse allocation");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "memory refusal must settle pool to 0"
    );
}

/// Verifies late global survivor rendering for compact count-descending
/// Top-K over persisted compressed front-coded dictionaries across at
/// least 64 owner radix partitions with a large tied low-count tail:
/// - Exact parity for explicit `key ASC`/`DESC`, `NULLS FIRST`/`LAST`, and
///   `LIMIT 10 OFFSET 1000` (`K = 1010`)
/// - Zero output-payload string rendering for candidates eliminated by
///   global count reduction
/// - Output rendering `<= K` before `OFFSET` (and 10 final rows after
///   `OFFSET 1000`)
/// - Tie-comparison decoding tracked separately on boundary ties only with
///   `<= 32` entries decoded per touched compressed restart block
/// - Clean `pool.reserved() == 0` settlement on success, cancellation, and
///   tight-pool refusal
#[tokio::test]
async fn count_topk_renders_only_global_survivors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let schema = survivor_input_schema();
    let (all_rows, expected_counts) = build_survivor_dataset();
    let file_groups = write_survivor_vortex_files(dir.path(), &schema, all_rows).await;
    let storage = BifrostStorage::for_test(dir.path(), true);
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::clone(&storage),
        &format!("file://{}", dir.path().display()),
    ));

    verify_survivor_k10_asc_nulls_last(
        dir.path(),
        &warehouse,
        &schema,
        &file_groups,
        &expected_counts,
    )
    .await;
    verify_survivor_k10_desc_nulls_first(
        dir.path(),
        &warehouse,
        &schema,
        &file_groups,
        &expected_counts,
    )
    .await;
    verify_survivor_k1010_offset(
        dir.path(),
        &warehouse,
        &schema,
        &file_groups,
        &expected_counts,
        (false, false),
    )
    .await;
    verify_survivor_k1010_offset(
        dir.path(),
        &warehouse,
        &schema,
        &file_groups,
        &expected_counts,
        (true, true),
    )
    .await;
    verify_survivor_k8_no_ties(
        dir.path(),
        &warehouse,
        &schema,
        &file_groups,
        &expected_counts,
    )
    .await;
    verify_survivor_mid_flight_cancellation(dir.path(), &warehouse, &schema, &file_groups).await;
    verify_survivor_stage_refusal();
    verify_survivor_end_to_end_tight_pool_refusal(dir.path(), &warehouse, &schema, &file_groups)
        .await;
}

/// Builds a compressed front-coded multi-file Q28 dataset with unsorted
/// dictionaries, differing codes across files, repeated derived hostnames,
/// regex nonmatches, multi-byte UTF-8, empty strings, and NULLs.
fn build_q28_front_coded_rows() -> Vec<Option<String>> {
    let mut rows = Vec::new();
    for _ in 0..8 {
        rows.push(Some("https://www.alpha.example/zzz".to_owned()));
        rows.push(Some("http://alpha.example/aaa".to_owned()));
        rows.push(Some("https://alpha.example/café".to_owned()));
        rows.push(Some("no-scheme-url".to_owned()));
        rows.push(Some(String::new()));
        rows.push(None);
    }
    rows
}

/// Builds a [`FusedDictGroupSpec`] for Q28-shaped `REGEXP_REPLACE` + `AVG(octet_length)` + `MIN`
/// with a pushed `url <> ''` filter over front-coded Vortex files.
fn build_q28_front_coded_spec(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    file_groups: Vec<FileGroup>,
) -> FusedDictGroupSpec {
    use datafusion::common::ScalarValue;
    use datafusion::functions::regex::regexp_replace;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};

    let tenant = *crate::oracle::exec::tests::FIXTURE_TENANT;
    let url = survivor_store_url();
    let file_src = crate::oracle::vortex_scan::vortex_source(
        &HotObjects::Warehouse(Arc::clone(warehouse)),
        tenant,
        schema,
    );
    let pred_ne_empty: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("url", 0)),
        Operator::NotEq,
        Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))),
    ));
    let filtered_src = file_src
        .try_pushdown_filters(vec![pred_ne_empty], &datafusion::config::ConfigOptions::default())
        .expect("push")
        .updated_node
        .expect("updated");
    let vortex_src = Arc::new(
        filtered_src
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone(),
    );
    let fsc = FileScanConfigBuilder::new(url, filtered_src)
        .with_file_groups(file_groups)
        .build();
    let key_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        regexp_replace(),
        vec![
            Arc::new(Column::new("url", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
        ],
        Arc::new(Field::new("k", DataType::Utf8, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
        Field::new("l", DataType::Float64, true),
        Field::new("mn", DataType::Utf8, true),
    ]));
    FusedDictGroupSpec {
        file_scan_config: fsc,
        vortex_source: vortex_src,
        source_scan_col: 0,
        source_field: Arc::clone(&schema.fields()[0]),
        key_expr: Some(key_expr),
        key_output_type: DataType::Utf8,
        aggs: vec![
            super::DictGroupAggKind::CountStar,
            super::DictGroupAggKind::AvgLengthSameCol {
                metric: crate::oracle::fused::dictionary::countwalk::LengthMetric::ByteLength,
            },
            super::DictGroupAggKind::MinSameCol {
                data_type: DataType::Utf8,
            },
        ],
        output_mode: super::AggregateOutputMode::Single,
        output_schema: out_schema,
        has_filter: true,
    }
}

/// Verifies CountWalk Q28 (`REGEXP_REPLACE` + `AVG(octet_length)` + `COUNT(*)`
/// + `MIN(url)` + `WHERE url <> ''`) over real front-coded Vortex files
/// performs zero `FlatDict` builds (`flat_dict_builds == 0`), preserves exact
/// unsorted `MIN` & UTF-8 lengths, and settles the memory pool to `0`.
///
/// # Panics
///
/// Panics if fixture setup or execution fails, a group's count, average
/// length, or `MIN` differs, a dictionary expands, or memory stays reserved.
#[tokio::test]
async fn countwalk_q28_unsorted_front_coded_zero_flat_dict_builds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let schema = survivor_input_schema();
    let all_rows = build_q28_front_coded_rows();
    let file_groups = write_survivor_vortex_files(dir.path(), &schema, all_rows).await;
    let storage = BifrostStorage::for_test(dir.path(), true);
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::clone(&storage),
        &format!("file://{}", dir.path().display()),
    ));
    let spec = build_q28_front_coded_spec(&warehouse, &schema, file_groups);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let task_ctx = make_survivor_task_ctx(dir.path(), Arc::clone(&pool));
    let exec: Arc<dyn ExecutionPlan> = Arc::new(FusedDictGroupExec::from_spec(spec));
    let batches = collect(exec, task_ctx).await.expect("collect q28");
    let mut got: BTreeMap<String, (i64, f64, String)> = BTreeMap::new();
    for rb in &batches {
        let ks = rb.column(0).as_any().downcast_ref::<StringArray>().expect("k");
        let cs = rb.column(1).as_any().downcast_ref::<Int64Array>().expect("c");
        let ls = rb
            .column(2)
            .as_any()
            .downcast_ref::<arrow::array::Float64Array>()
            .expect("l");
        let mns = rb.column(3).as_any().downcast_ref::<StringArray>().expect("mn");
        for i in 0..rb.num_rows() {
            got.insert(
                ks.value(i).to_owned(),
                (cs.value(i), ls.value(i), mns.value(i).to_owned()),
            );
        }
    }
    assert_eq!(got.len(), 2);
    let alpha = &got["alpha.example"];
    assert_eq!(alpha.0, 24);
    assert!((alpha.1 - (f64::from(29 + 24 + 27) / 3.0)).abs() < 1e-9);
    assert_eq!(alpha.2, "http://alpha.example/aaa");
    assert_eq!(got["no-scheme-url"], (8, 13.0, "no-scheme-url".to_owned()));
    let stats = storage.immutable_file_cache().expect("fc").dict_hot_path_stats();
    assert_eq!(stats.flat_dict_builds, 0);
    drop(batches);
    assert_eq!(pool.reserved(), 0);
}

/// Renders Q28 `(k, c, l, mn)` batches as a key-ordered map of display strings.
///
/// # Errors
///
/// Returns [`ArrowError`](arrow::error::ArrowError) if a cell cannot be displayed.
///
/// # Panics
///
/// Panics if a batch has fewer than four columns: every batch must carry
/// `(k, c, l, mn)` at column indices `0..4`.
fn q28_display_rows(batches: &[RecordBatch]) -> Result<BTreeMap<String, Vec<String>>, arrow::error::ArrowError> {
    use arrow::util::display::array_value_to_string;
    let row = |rb: &RecordBatch, r: usize| -> Result<(String, Vec<String>), arrow::error::ArrowError> {
        let cells = (1..4).map(|c| array_value_to_string(rb.column(c), r)).collect::<Result<_, _>>()?;
        Ok((array_value_to_string(rb.column(0), r)?, cells))
    };
    batches.iter().flat_map(|rb| (0..rb.num_rows()).map(move |r| row(rb, r))).collect()
}

/// A repeat Q28 (`REGEXP_REPLACE` host key, `url <> ''`, byte-length `AVG`,
/// `MIN(url)`) over front-coded files keeps every dictionary encoded and folds
/// every live code from the governed derived table: the cold run builds it,
/// the warm run hits it with zero derived-table or dictionary builds and zero
/// unprepared folds, nothing expands, and both runs match DataFusion.
///
/// # Errors
///
/// Propagates fixture, execution, or reference-query failures.
///
/// # Panics
///
/// Panics if a run differs from DataFusion, the warm run misses or builds a
/// governed table or folds an unprepared code, a dictionary expands, or
/// memory stays reserved.
#[tokio::test]
async fn countwalk_q28_repeat_folds_from_governed_derived_table() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let schema = survivor_input_schema();
    let rows = build_q28_front_coded_rows();
    let file_groups = write_survivor_vortex_files(dir.path(), &schema, rows.clone()).await;
    let storage = BifrostStorage::for_test(dir.path(), true);
    let warehouse = Arc::new(BifrostIcebergStorage::new(Arc::clone(&storage), &format!("file://{}", dir.path().display())));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let scope = crate::oracle::fused::DictLifecycleScope::enter().await;
    let mut runs = Vec::new();
    for _ in 0..2 {
        scope.reset_counters();
        let unprepared = super::FOLD_UNPREPARED_CALLS.load(Ordering::Relaxed);
        let spec = build_q28_front_coded_spec(&warehouse, &schema, file_groups.clone());
        let exec: Arc<dyn ExecutionPlan> = Arc::new(FusedDictGroupExec::from_spec(spec));
        let batches = collect(exec, make_survivor_task_ctx(dir.path(), Arc::clone(&pool))).await?;
        let unprepared = super::FOLD_UNPREPARED_CALLS.load(Ordering::Relaxed) - unprepared;
        runs.push((q28_display_rows(&batches)?, unprepared, scope.snapshot()));
    }
    drop(scope);
    let ctx = SessionContext::new();
    ctx.register_batch("t", RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringArray::from(rows))])?)?;
    let sql = r"SELECT regexp_replace(url, '^https?://(?:www\.)?([^/]+)/.*$', '\1') AS k, COUNT(*) AS c,
               AVG(octet_length(url)) AS l, MIN(url) AS mn FROM t WHERE url <> '' GROUP BY 1";
    let expected = q28_display_rows(&ctx.sql(sql).await?.collect().await?)?;
    assert_eq!(runs[0].0, expected, "cold run matches DataFusion");
    assert_eq!(runs[1].0, expected, "warm run matches DataFusion");
    assert!(runs[0].2.derived_table_builds > 0, "the cold run builds the governed table");
    let warm = runs[1].2;
    assert!(warm.derived_table_hits > 0, "the warm run hits the governed table");
    assert_eq!(warm.derived_table_builds, 0, "the warm run builds no governed table");
    assert_eq!(runs[1].1, 0, "the warm run resolves no unprepared code");
    let stats = storage.immutable_file_cache().ok_or("immutable file cache")?.dict_hot_path_stats();
    assert_eq!(stats.flat_dict_builds, 0, "no dictionary expands");
    assert_eq!(stats.warm_dictionary_builds, 0, "no resident dictionary rebuilds");
    assert_eq!(pool.reserved(), 0);
    Ok(())
}
