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
    let tenant = *crate::oracle::exec::tests::FIXTURE_TENANT;
    let field_key = Field::new("url", DataType::Utf8, true).with_metadata(HashMap::from([(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        "20".to_owned(),
    )]));
    let schema = Arc::new(Schema::new(vec![field_key]));

    // Construct deterministic key distribution:
    // - 8 strict top keys: counts 120, 118, ..., 106
    // - 12 K=10 boundary-tied keys: count 90 each
    // - 90 NULL rows (ties K=10 boundary; strict survivor for K=1010)
    // - 984 mid-tier keys: count 20 each (total >=20 groups = 8+12+1+984 = 1005)
    // - 20 K=1010 boundary-tied keys: count 15 each (need 5 of 20 at K=1010)
    // - 3_000 tied low-count tail keys: count 1 each (globally eliminated!)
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

    // Split across 4 persisted compressed front-coded Vortex files so
    // parallel scan workers merge cross-file dictionaries into 64 radix
    // partitions.
    let num_files = 4_usize;
    let mut file_buckets: Vec<Vec<Option<String>>> = (0..num_files).map(|_| Vec::new()).collect();
    for (idx, row) in all_rows.into_iter().enumerate() {
        file_buckets[idx % num_files].push(row);
    }
    let mut file_groups: Vec<FileGroup> = Vec::with_capacity(num_files);
    for (f_idx, rows) in file_buckets.into_iter().enumerate() {
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringArray::from(rows))])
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
        std::fs::write(dir.path().join(&rel_path), &file_bytes).expect("write file");
        let file_size = u64::try_from(file_bytes.len()).expect("u64");
        file_groups.push(FileGroup::new(vec![PartitionedFile::new(
            rel_path, file_size,
        )]));
    }

    let expected_sorted = |key_desc: bool, nulls_first: bool| -> Vec<(Option<String>, i64)> {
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
    };

    let out_schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let url = ObjectStoreUrl::parse("memory://late_topk_test/").expect("url");
    let storage = BifrostStorage::for_test(dir.path(), true);
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::clone(&storage),
        &format!("file://{}", dir.path().display()),
    ));

    let make_exec = |top_k: DictTopKSpec, hooks: DictExecTestHooks| -> Arc<dyn ExecutionPlan> {
        let file_src = crate::oracle::vortex_scan::vortex_source(
            &HotObjects::Warehouse(Arc::clone(&warehouse)),
            tenant,
            &schema,
        );
        let vortex_src = Arc::new(
            file_src
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .clone(),
        );
        let fsc = FileScanConfigBuilder::new(url.clone(), file_src)
            .with_file_groups(file_groups.clone())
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
            output_schema: Arc::clone(&out_schema),
            has_filter: false,
        };
        Arc::new(
            FusedDictGroupExec::from_spec(spec)
                .with_top_k(Some(top_k))
                .with_test_hooks(hooks),
        )
    };

    let make_task_ctx = |pool: Arc<dyn MemoryPool>| -> Arc<TaskContext> {
        let local_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(LocalFileSystem::new_with_prefix(dir.path()).expect("local fs"));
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
    };

    let extract_rows = |batches: &[RecordBatch]| -> Vec<(Option<String>, i64)> {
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
    };

    // --- Case 1: K = 10, ORDER BY count DESC, key ASC NULLS LAST ---
    {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let hooks = DictExecTestHooks::default();
        let metrics = Arc::clone(&hooks.compact_render_metrics);
        let exec = make_exec(
            DictTopKSpec {
                limit: 10,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            hooks,
        );
        let batches = collect(exec, make_task_ctx(Arc::clone(&pool)))
            .await
            .expect("K=10 ASC NULLS LAST");
        let actual = extract_rows(&batches);
        let expected: Vec<_> = expected_sorted(false, false).into_iter().take(10).collect();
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

    // --- Case 2: K = 10, ORDER BY count DESC, key DESC NULLS FIRST ---
    {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let hooks = DictExecTestHooks::default();
        let metrics = Arc::clone(&hooks.compact_render_metrics);
        let exec = make_exec(
            DictTopKSpec {
                limit: 10,
                count_agg_idx: 0,
                key_tie_break: Some((true, true)),
            },
            hooks,
        );
        let batches = collect(exec, make_task_ctx(Arc::clone(&pool)))
            .await
            .expect("K=10 DESC NULLS FIRST");
        let actual = extract_rows(&batches);
        let expected: Vec<_> = expected_sorted(true, true).into_iter().take(10).collect();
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

    // --- Case 3: K = 1010 (LIMIT 10 OFFSET 1000), ORDER BY count DESC, key ASC NULLS LAST ---
    {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let hooks = DictExecTestHooks::default();
        let metrics = Arc::clone(&hooks.compact_render_metrics);
        let inner = make_exec(
            DictTopKSpec {
                limit: 1010,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            hooks,
        );
        let limited: Arc<dyn ExecutionPlan> = Arc::new(GlobalLimitExec::new(inner, 1000, Some(10)));
        let batches = collect(limited, make_task_ctx(Arc::clone(&pool)))
            .await
            .expect("K=1010 LIMIT 10 OFFSET 1000");
        let actual = extract_rows(&batches);
        let expected: Vec<_> = expected_sorted(false, false)
            .into_iter()
            .skip(1000)
            .take(10)
            .collect();
        assert_eq!(actual.len(), 10, "OFFSET 1000 LIMIT 10 must emit 10 rows");
        assert_eq!(actual, expected, "K=1010 OFFSET 1000 exact parity");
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
        assert_eq!(pool.reserved(), 0, "K=1010 pool must settle to 0");
    }

    // --- Case 3b: K = 1010 (LIMIT 10 OFFSET 1000), ORDER BY count DESC, key DESC NULLS FIRST ---
    {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let hooks = DictExecTestHooks::default();
        let metrics = Arc::clone(&hooks.compact_render_metrics);
        let inner = make_exec(
            DictTopKSpec {
                limit: 1010,
                count_agg_idx: 0,
                key_tie_break: Some((true, true)),
            },
            hooks,
        );
        let limited: Arc<dyn ExecutionPlan> = Arc::new(GlobalLimitExec::new(inner, 1000, Some(10)));
        let batches = collect(limited, make_task_ctx(Arc::clone(&pool)))
            .await
            .expect("K=1010 DESC NULLS FIRST LIMIT 10 OFFSET 1000");
        let actual = extract_rows(&batches);
        let expected: Vec<_> = expected_sorted(true, true)
            .into_iter()
            .skip(1000)
            .take(10)
            .collect();
        assert_eq!(actual.len(), 10, "OFFSET 1000 LIMIT 10 must emit 10 rows");
        assert_eq!(
            actual, expected,
            "K=1010 DESC NULLS FIRST OFFSET 1000 exact parity"
        );
        assert!(metrics.radix_partitions.load(Ordering::Relaxed) >= 64);
        assert!(
            metrics
                .globally_eliminated_candidates
                .load(Ordering::Relaxed)
                >= 3_000
        );
        assert_eq!(
            metrics.eliminated_output_renderings.load(Ordering::Relaxed),
            0
        );
        assert!(
            metrics.output_payload_renderings.load(Ordering::Relaxed) <= 1010,
            "output renderings before OFFSET must be <= K (1010)"
        );
        assert_eq!(metrics.tie_comparison_decodes.load(Ordering::Relaxed), 20);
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
            "K=1010 DESC NULLS FIRST pool must settle to 0"
        );
    }

    // --- Case 4: K = 8 (clean cut, zero boundary ties) ---
    {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let hooks = DictExecTestHooks::default();
        let metrics = Arc::clone(&hooks.compact_render_metrics);
        let exec = make_exec(
            DictTopKSpec {
                limit: 8,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            hooks,
        );
        let batches = collect(exec, make_task_ctx(Arc::clone(&pool)))
            .await
            .expect("K=8 no ties");
        let actual = extract_rows(&batches);
        let expected: Vec<_> = expected_sorted(false, false).into_iter().take(8).collect();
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

    // --- Case 5: Mid-flight execution cancellation settles all reservations to 0 ---
    {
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
        let exec = make_exec(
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
        let err = collect(exec, make_task_ctx(Arc::clone(&pool)))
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

    // --- Case 6: Stage-specific refusal inside `reduce_and_emit_compact_top_k_candidates`
    //             and end-to-end tight-pool refusal both settle `pool.reserved() == 0` ---
    {
        // 6a: Direct stage-specific refusal inside `reduce_and_emit_compact_top_k_candidates`
        // (admits `all_candidates` and tie-heap header, refuses 2 KiB key payload allocation).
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
        let mut dict_reg = DictRegistry::default();
        let slot = dict_reg.register(DictValuesSlice::Flat(flat));
        let workers = vec![CompactWorkerRegistry::from_registry_for_test(dict_reg)];

        let mut cands: Vec<CompactTopKCandidate> = (0..64_u32)
            .map(|code| CompactTopKCandidate {
                count: 50,
                worker_idx: 0,
                dict_slot: slot,
                code,
            })
            .collect();
        let cand_bytes = compact_candidates_allocated_bytes(&cands);
        // Budget admits `cands` + small heap header (~2.5 KiB) but refuses
        // 16 x 2 KiB = 32 KiB of rendered survivor payloads.
        let stage_pool: Arc<dyn MemoryPool> =
            Arc::new(GreedyMemoryPool::new(cand_bytes.saturating_add(4_096)));
        let mut cands_res = FusedReservation::new("stage_refusal_cands", &stage_pool);
        cands_res
            .sync_exact(cand_bytes)
            .expect("stage pool admits candidate vec");
        let mut output_res = FusedReservation::new("stage_refusal_out", &stage_pool);
        let emit_opts = CompactEmitOpts {
            total_null_count: 0,
            has_null_group: false,
            aggs: &[DictGroupAggKind::CountStar],
            top_k: DictTopKSpec {
                limit: 16,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            output_schema: &out_schema,
            key_output_type: &DataType::Utf8,
        };
        let stage_err = reduce_and_emit_compact_top_k_candidates(
            std::mem::take(&mut cands),
            cands_res,
            CompactLateReduceCtx {
                workers: &workers,
                opts: &emit_opts,
                exec_ctx: None,
                cancel: None,
                pool: &stage_pool,
                render_metrics: None,
            },
            &mut output_res,
        )
        .expect_err("stage-specific tight pool must refuse survivor payload rendering");
        assert!(
            matches!(stage_err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted inside reduce_and_emit_compact_top_k_candidates, got {stage_err:?}"
        );
        drop(output_res);
        assert_eq!(
            stage_pool.reserved(),
            0,
            "stage-specific refusal must settle pool to 0"
        );

        // 6b: End-to-end tight-pool refusal.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4_096));
        let hooks = DictExecTestHooks::default();
        let exec = make_exec(
            DictTopKSpec {
                limit: 1010,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            hooks,
        );
        let err = collect(exec, make_task_ctx(Arc::clone(&tight_pool)))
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
}
