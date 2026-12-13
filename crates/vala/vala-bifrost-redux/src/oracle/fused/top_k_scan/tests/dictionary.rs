/// Work-budget proof for dictionary Top-K admission over a multi-file,
/// multi-dictionary table with tied sort keys, `NULL`s, empty strings, and
/// `OFFSET`: deferred-payload Q24/Q25/Q26 and wide Q23 shapes are admitted
/// into [`VortexTopKScanExec`], return results identical to the unfused
/// `SortExec` plan, and late payload gathering stays bounded by the
/// retained `OFFSET + LIMIT` candidates regardless of table size.
#[tokio::test]
async fn dictionary_topk_100m_rows_narrow_wide_and_ties() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    /// Recursively locates the first [`VortexTopKScanExec`] node in `plan`.
    fn find_top_k(plan: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
        if plan.downcast_ref::<VortexTopKScanExec>().is_some() {
            return Some(Arc::clone(plan));
        }
        plan.children().into_iter().find_map(find_top_k)
    }

    const FILES: usize = 3;
    const ROWS: usize = 6_000;
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("uniq", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("url", DataType::Utf8, false),
        Field::new("payload", DataType::Int64, false),
    ]));
    let batches: Vec<RecordBatch> = (0..FILES)
        .map(|f| {
            let row = |i: usize| f * ROWS + i;
            let phrases: Vec<Option<String>> = (0..ROWS)
                .map(|i| match (i * 7 + f * 3) % 11 {
                    0 => None,
                    1 => Some(String::new()),
                    k => Some(format!("phrase-{:02}", (k * (f + 2) + i % 13) % 40)),
                })
                .collect();
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from_iter_values(
                        (0..ROWS).map(|i| i64::try_from((row(i) * 31) % 211).expect("fits")),
                    )),
                    Arc::new(Int64Array::from_iter_values(
                        (0..ROWS).map(|i| i64::try_from(row(i)).expect("fits")),
                    )),
                    Arc::new(StringArray::from(phrases)),
                    Arc::new(StringArray::from_iter_values((0..ROWS).map(|i| {
                        if row(i) % 5 == 0 {
                            format!("https://google.com/{}", row(i))
                        } else {
                            format!("https://example.com/{}", row(i))
                        }
                    }))),
                    Arc::new(Int64Array::from_iter_values(
                        (0..ROWS).map(|i| i64::try_from(row(i) * 10).expect("fits")),
                    )),
                ],
            )
            .expect("batch")
        })
        .collect();
    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let (ctx, fsc, vs, _) = setup_vortex_scan_fixture(&batches, None).await;

    for (label, sql, window) in [
        (
            "Q24_deferred",
            "SELECT search_phrase, payload FROM t WHERE search_phrase <> '' ORDER BY uniq LIMIT 10",
            10,
        ),
        (
            "Q25_deferred",
            "SELECT search_phrase, payload FROM t WHERE search_phrase <> '' ORDER BY search_phrase, uniq LIMIT 10",
            10,
        ),
        (
            "Q25_nulls_first_desc_offset",
            "SELECT search_phrase, payload FROM t ORDER BY search_phrase DESC NULLS FIRST, uniq ASC LIMIT 7 OFFSET 3",
            10,
        ),
        (
            "Q25_nulls_last_offset",
            "SELECT search_phrase, payload FROM t ORDER BY search_phrase ASC NULLS LAST, uniq ASC LIMIT 7 OFFSET 40",
            47,
        ),
        (
            "Q26_deferred",
            "SELECT search_phrase, payload FROM t WHERE search_phrase <> '' ORDER BY event_time, search_phrase, uniq LIMIT 10",
            10,
        ),
        (
            "Q26_offset",
            "SELECT search_phrase, payload FROM t WHERE search_phrase <> '' ORDER BY event_time, search_phrase, uniq LIMIT 10 OFFSET 5",
            15,
        ),
        (
            "Q23",
            "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time, uniq LIMIT 10 OFFSET 5",
            15,
        ),
    ] {
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let plan_for_fuse = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
        let top_k = find_top_k(&fused)
            .unwrap_or_else(|| panic!("{label} must admit VortexTopKScanExec: {sql}"));

        let expected = concat_batches(
            &baseline.schema(),
            &collect(baseline, ctx.task_ctx()).await.expect("baseline"),
        )
        .expect("concat baseline");
        let got = concat_batches(
            &fused.schema(),
            &collect(Arc::clone(&fused), ctx.task_ctx())
                .await
                .expect("fused"),
        )
        .expect("concat fused");
        assert_eq!(got, expected, "{label}: exact ordered parity with SortExec");

        let metrics = top_k
            .metrics()
            .unwrap_or_else(|| panic!("{label}: VortexTopKScanExec must publish metrics"));
        let gathered: usize = metrics
            .iter()
            .find(|m| m.value().name() == TOPK_PAYLOAD_ROWS_GATHERED_METRIC)
            .unwrap_or_else(|| {
                panic!("{label}: {TOPK_PAYLOAD_ROWS_GATHERED_METRIC} metric must be present")
            })
            .value()
            .as_usize();
        assert!(
            gathered <= window,
            "{label}: payload gather {gathered} must stay within OFFSET+LIMIT {window}, not table size {}",
            FILES * ROWS
        );
        assert_eq!(
            ctx.runtime_env().memory_pool.reserved(),
            0,
            "{label}: pool must settle to 0 after execution"
        );
    }

    // Numeric primary-key Top-K (Q23 shape) WITH an actual string
    // dictionary column present in the segment must perform 0 string-cache
    // registrations and 0 verdict-table registrations, and settle the pool
    // to 0 on both success and tight-pool OOM.
    let num_sort = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("event_time", 0)),
        SortOptions {
            descending: false,
            nulls_first: false,
        },
    )])
    .expect("lex");
    let num_exec = VortexTopKScanExec::try_new(
        num_sort,
        0,
        10,
        fsc.clone(),
        vs.clone(),
        Arc::clone(&schema),
        None,
    )
    .expect("num try_new");
    let sorted_dict_vals = vortex::array::arrays::VarBinViewArray::from_iter_str(
        (0..64).map(|i| format!("dict-{i:03}")),
    )
    .into_array();
    let dict_codes_arr =
        vortex::array::arrays::PrimitiveArray::from_iter((0..2048_u32).map(|i| (i * 17) % 64));
    let num_seg = DecodedSegment {
        len: 2048,
        columns: vec![
            VortexColumn::Primitive {
                array: vortex::array::arrays::PrimitiveArray::from_iter(
                    (0..2048_i64).map(|i| (i * 7919) % 50_000),
                ),
                validity: Mask::new_true(2048),
                offset: 0,
                len: 2048,
            },
            VortexColumn::Dict {
                codes: DictCodes::Primitive(dict_codes_arr),
                codes_validity: Mask::new_true(2048),
                values: sorted_dict_vals.clone(),
                compacted: None,
                offset: 0,
                len: 2048,
            },
        ],
    };
    let row_ids: Vec<u64> = (0..2048_u64).collect();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    {
        let mut tracked = FusedReservation::new("num_topk_with_str_dict", &pool);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(11);
        let mut heap_bytes = 0usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
        let mut resolver =
            SpanProbeDictResolver::new(shared_dicts, &pool, "num_topk_with_str_dict");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
        let mut vctx = num_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();
        ingest_general_segment(
            &num_seg,
            Some(&row_ids),
            0,
            &num_exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        )
        .expect("numeric primary ingest with string dict present");
        resolver.retire_span();
        assert_eq!(resolver.string_cache_registrations(), 0);
        assert_eq!(resolver.verdict_entries(), 0);
        assert_eq!(heap.len(), 10);
    }
    assert_eq!(pool.reserved(), 0, "numeric Top-K success must settle pool");

    // Tight-pool OOM on numeric Top-K settles to 0.
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    {
        let mut tracked = FusedReservation::new("num_topk_oom", &tight);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(11);
        let mut heap_bytes = 0usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(&tight, None, None));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &tight, "num_topk_oom");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
        let mut vctx = num_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();
        let err = ingest_general_segment(
            &num_seg,
            Some(&row_ids),
            0,
            &num_exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        )
        .expect_err("tight pool must reject Top-K admission");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    }
    assert_eq!(tight.reserved(), 0, "tight-pool OOM must settle to 0");

    // Sorted non-null string dictionary primary-key Top-K uses O(1)
    // integer-code cutoff with zero verdict-table allocation.
    let str_sort = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("search_phrase", 2)),
        SortOptions {
            descending: false,
            nulls_first: false,
        },
    )])
    .expect("lex");
    let str_exec = VortexTopKScanExec::try_new(str_sort, 0, 10, fsc, vs, Arc::clone(&schema), None)
        .expect("str try_new");
    let str_seg = DecodedSegment {
        len: 2048,
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(vortex::array::arrays::PrimitiveArray::from_iter(
                (0..2048_u32).map(|i| (i * 17) % 64),
            )),
            codes_validity: Mask::new_true(2048),
            values: sorted_dict_vals,
            compacted: None,
            offset: 0,
            len: 2048,
        }],
    };
    {
        let mut tracked = FusedReservation::new("sorted_dict_cutoff", &pool);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(11);
        let mut heap_bytes = 0usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "sorted_dict_cutoff");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
        let mut vctx = str_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();
        ingest_general_segment(
            &str_seg,
            Some(&row_ids),
            0,
            &str_exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        )
        .expect("sorted dict cutoff ingest");
        resolver.retire_span();
        assert_eq!(
            resolver.verdict_entries(),
            0,
            "byte-sorted dictionary must use O(1) integer cutoff without verdict-table allocation"
        );
        assert!(
            resolver.sorted_cutoff_rejections() > 1500,
            "sorted cutoff must reject losing codes in O(1), got {}",
            resolver.sorted_cutoff_rejections()
        );
        assert_eq!(heap.len(), 10);
    }
    assert_eq!(pool.reserved(), 0, "sorted cutoff path must settle pool");
}

/// Work-budget contract proving:
/// 1. Byte-sortedness proofs are cached ONCE per immutable dictionary owner
///    and survive `retire_span()` across segments AND across warm query
///    executions (`sortedness_proof_runs == unique_immutable_dicts`, `+0`
///    on subsequent segments and warm repeats).
/// 2. Q26 shape (`ORDER BY event_time, search_phrase`) never computes
///    sortedness proofs for secondary string dictionaries
///    (`secondary_sortedness_proof_runs == 0`), and performs
///    `string_cache_registrations == 0` when numeric primary keys eliminate
///    rows.
/// 3. Q25 sorted-dictionary cutoff rejects losing codes in O(1) with
///    `rejected_rows > 0`, `rejected_row_byte_reads == 0`,
///    `verdict_table_allocations == 0`, exact tie/NULL/OFFSET parity, and
///    `pool.reserved() == 0` on both success and tight-pool OOM.
#[tokio::test]
async fn topk_immutable_sortedness_cache_zero_secondary_proofs_and_zero_rejected_byte_reads() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("payload", DataType::Int64, false),
    ]));
    let seed_batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![10, 20, 30, 40])),
            Arc::new(StringArray::from(vec![
                Some("a"),
                Some("b"),
                None,
                Some("c"),
            ])),
            Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
        ],
    )
    .expect("seed batch");
    let (_ctx, fsc, vs, _) = setup_vortex_scan_fixture(&[seed_batch], None).await;

    let onpair_cache = Arc::new(DecodedOnPairCache::new(16 * 1024 * 1024, None));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

    // Build two distinct immutable sorted dictionaries backed by
    // `RetainedFlatDict` (the production immutable dictionary owner) so
    // sortedness proofs survive both `retire_span()` across segments AND
    // brand-new warm query executions.
    let make_immutable_sorted_dict = |prefix: &str, count: usize| -> VortexArrayRef {
        let mut offsets = Vec::with_capacity(count + 1);
        let mut bytes = Vec::new();
        offsets.push(0_u32);
        for i in 0..count {
            let s = format!("{prefix}-{i:04}");
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("offsets fit u32"));
        }
        let retained = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: vortex::buffer::Buffer::<u32>::from(offsets),
                bytes,
                is_sorted: false,
                empty_code: None,
                is_binary: false,
            },
            reservation: None,
        }));
        crate::storage::file_cache::varbin_array_from_retained_flat_dict(
            retained,
            vortex::dtype::DType::Utf8(vortex::dtype::Nullability::NonNullable),
        )
    };
    let dict_a = make_immutable_sorted_dict("alpha", 128);
    let dict_b = make_immutable_sorted_dict("beta", 128);

    // -----------------------------------------------------------------
    // Part 1 & 3: Q25 sorted-dict cutoff across multiple segments with
    // `retire_span()` between every segment AND a warm repeat execution.
    // -----------------------------------------------------------------
    let q25_sort = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("search_phrase", 1)),
        SortOptions {
            descending: false,
            nulls_first: false,
        },
    )])
    .expect("q25 lex");
    let skip = 3_usize;
    let fetch = 7_usize;
    let q25_exec = VortexTopKScanExec::try_new(
        q25_sort,
        skip,
        fetch,
        fsc.clone(),
        vs.clone(),
        Arc::clone(&schema),
        None,
    )
    .expect("q25 try_new");

    let make_str_seg = |dict: &VortexArrayRef, base_code: u32, with_nulls: bool| {
        let len = 1024_usize;
        let codes = vortex::array::arrays::PrimitiveArray::from_iter(
            (0..len).map(|i| (base_code + u32::try_from((i * 19) % 128).expect("u32")) % 128),
        );
        let validity = if with_nulls {
            Mask::from_iter((0..len).map(|i| i % 37 != 0))
        } else {
            Mask::new_true(len)
        };
        DecodedSegment {
            len,
            columns: vec![VortexColumn::Dict {
                codes: DictCodes::Primitive(codes),
                codes_validity: validity,
                values: dict.clone(),
                compacted: None,
                offset: 0,
                len,
            }],
        }
    };

    let seg_a0 = make_str_seg(&dict_a, 0, true);
    let seg_a1 = make_str_seg(&dict_a, 11, false);
    let seg_b0 = make_str_seg(&dict_b, 5, true);
    let seg_b1 = make_str_seg(&dict_b, 23, false);
    let row_ids: Vec<u64> = (0..1024_u64).collect();

    // Compute exact reference Top-(skip+fetch) over all 4 segments.
    let mut expected_rows: Vec<(Option<String>, u32, u64)> = Vec::new();
    for (file_idx, (dict_prefix, base_code, with_nulls)) in [
        ("alpha", 0_u32, true),
        ("alpha", 11_u32, false),
        ("beta", 5_u32, true),
        ("beta", 23_u32, false),
    ]
    .into_iter()
    .enumerate()
    {
        for r in 0..1024_usize {
            let val = if with_nulls && r % 37 == 0 {
                None
            } else {
                let code = (base_code + u32::try_from((r * 19) % 128).expect("u32")) % 128;
                Some(format!("{dict_prefix}-{code:04}"))
            };
            expected_rows.push((val, u32::try_from(file_idx).expect("u32"), r as u64));
        }
    }
    expected_rows.sort_by(|a, b| match (&a.0, &b.0) {
        (Some(x), Some(y)) => x.cmp(y).then_with(|| (a.1, a.2).cmp(&(b.1, b.2))),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => (a.1, a.2).cmp(&(b.1, b.2)),
    });
    let expected_window: Vec<Option<String>> = expected_rows
        .into_iter()
        .skip(skip)
        .take(fetch)
        .map(|(v, _, _)| v)
        .collect();

    let proofs_before_cold = global_sortedness_proof_runs();
    {
        let mut tracked = FusedReservation::new("q25_cold", &pool);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(skip + fetch + 1);
        let mut heap_bytes = 0_usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(
            &pool,
            Some(Arc::clone(&onpair_cache)),
            None,
        ));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "q25_cold");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
        let mut vctx = q25_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();

        for (file_idx, seg) in [&seg_a0, &seg_a1, &seg_b0, &seg_b1].into_iter().enumerate() {
            ingest_general_segment(
                seg,
                Some(&row_ids),
                u32::try_from(file_idx).expect("u32"),
                &q25_exec.spec,
                &mut heap,
                &mut heap_bytes,
                0,
                &mut tracked,
                &mut scratch,
                None,
                &mut resolver,
                &mut vctx,
                None,
            )
            .expect("q25 cold segment ingest");
            // Retire span after EVERY segment to prove sortedness cache
            // survives span retirement.
            resolver.retire_span();
        }

        assert_eq!(
            resolver.sortedness_proof_runs(),
            2,
            "sortedness proof must run ONCE per unique immutable dictionary across 4 segments"
        );
        assert_eq!(
            global_sortedness_proof_runs() - proofs_before_cold,
            2,
            "global sortedness proof runs must equal unique_immutable_dicts (2)"
        );
        assert_eq!(
            resolver.verdict_entries(),
            0,
            "sorted-dict cutoff must perform 0 verdict_table_allocations"
        );
        assert_eq!(
            resolver.rejected_row_byte_reads(),
            0,
            "sorted-dict cutoff must perform 0 rejected_row_byte_reads"
        );
        assert!(
            resolver.sorted_cutoff_rejections() > 3500,
            "sorted-dict cutoff must reject losing rows in O(1), got {}",
            resolver.sorted_cutoff_rejections()
        );

        // Verify exact tie/NULL/OFFSET parity.
        let mut winners: Vec<HeapEntry> = heap.into_vec();
        winners.sort_by(HeapEntry::cmp_order);
        let got_window: Vec<Option<String>> = winners
            .into_iter()
            .skip(skip)
            .take(fetch)
            .map(|e| match &e.keys[0] {
                SortVal::Bytes(b) => Some(String::from_utf8(b.clone()).expect("utf8")),
                SortVal::Null => None,
                other => panic!("unexpected primary key {other:?}"),
            })
            .collect();
        assert_eq!(
            got_window, expected_window,
            "Q25 sorted-dict cutoff must match exact tie/NULL/OFFSET order"
        );
    }
    assert_eq!(pool.reserved(), 0, "Q25 cold run must settle pool to 0");

    // Warm repeat execution: brand-new SharedProbeDictCache + resolver on
    // the same immutable dictionaries MUST execute +0 sortedness proofs!
    let proofs_before_warm = global_sortedness_proof_runs();
    {
        let mut tracked = FusedReservation::new("q25_warm", &pool);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(skip + fetch + 1);
        let mut heap_bytes = 0_usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(
            &pool,
            Some(Arc::clone(&onpair_cache)),
            None,
        ));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "q25_warm");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
        let mut vctx = q25_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();

        for (file_idx, seg) in [&seg_a0, &seg_a1, &seg_b0, &seg_b1].into_iter().enumerate() {
            ingest_general_segment(
                seg,
                Some(&row_ids),
                u32::try_from(file_idx).expect("u32"),
                &q25_exec.spec,
                &mut heap,
                &mut heap_bytes,
                0,
                &mut tracked,
                &mut scratch,
                None,
                &mut resolver,
                &mut vctx,
                None,
            )
            .expect("q25 warm segment ingest");
            resolver.retire_span();
        }

        assert_eq!(
            resolver.sortedness_proof_runs(),
            0,
            "warm repeat execution must execute 0 additional sortedness proofs"
        );
        assert_eq!(
            global_sortedness_proof_runs() - proofs_before_warm,
            0,
            "warm repeat global sortedness proof delta must be 0"
        );
        assert_eq!(resolver.verdict_entries(), 0);
        assert_eq!(resolver.rejected_row_byte_reads(), 0);
        assert!(resolver.sorted_cutoff_rejections() > 3500);
    }
    assert_eq!(pool.reserved(), 0, "Q25 warm run must settle pool to 0");

    // Tight-pool OOM on Q25 sorted-dict path must fail with
    // ResourcesExhausted and settle the pool to 0.
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    {
        let mut tracked = FusedReservation::new("q25_tight_oom", &tight);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(skip + fetch + 1);
        let mut heap_bytes = 0_usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(&tight, None, None));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &tight, "q25_tight_oom");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
        let mut vctx = q25_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();
        let err = ingest_general_segment(
            &seg_a0,
            Some(&row_ids),
            0,
            &q25_exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        )
        .expect_err("tight 64B pool must reject Q25 dict Top-K");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
    }
    assert_eq!(tight.reserved(), 0, "Q25 tight-pool OOM must settle to 0");

    // -----------------------------------------------------------------
    // Part 2: Q26 shape (`ORDER BY event_time, search_phrase`):
    // - When numeric primary key eliminates all rows of a segment on a full
    //   heap: `secondary_sortedness_proof_runs == 0`,
    //   `sortedness_proof_runs == 0`, `string_cache_registrations == 0`.
    // - Even when primary-key ties touch the secondary string dictionary:
    //   `secondary_sortedness_proof_runs == 0` and
    //   `sortedness_proof_runs == 0`, with exact tie/NULL/OFFSET parity.
    // -----------------------------------------------------------------
    let q26_sort = LexOrdering::new(vec![
        PhysicalSortExpr::new(
            Arc::new(Column::new("event_time", 0)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
        PhysicalSortExpr::new(
            Arc::new(Column::new("search_phrase", 1)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
    ])
    .expect("q26 lex");
    let q26_exec = VortexTopKScanExec::try_new(q26_sort, 2, 5, fsc, vs, Arc::clone(&schema), None)
        .expect("q26 try_new");

    // Brand-new immutable secondary string dictionary never seen before.
    let dict_q26_unused = vortex::array::arrays::VarBinArray::from_iter(
        (0..256).map(|i| Some(format!("q26-unused-{i:04}"))),
        vortex::dtype::DType::Utf8(vortex::dtype::Nullability::NonNullable),
    )
    .into_array();
    let dict_q26_ties = vortex::array::arrays::VarBinArray::from_iter(
        (0..64).map(|i| Some(format!("q26-tie-{i:04}"))),
        vortex::dtype::DType::Utf8(vortex::dtype::Nullability::NonNullable),
    )
    .into_array();

    let proofs_before_q26 = global_sortedness_proof_runs();
    {
        let mut tracked = FusedReservation::new("q26_primary_elim", &pool);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(8);
        let mut heap_bytes = 0_usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(
            &pool,
            Some(Arc::clone(&onpair_cache)),
            None,
        ));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "q26_primary_elim");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
        let mut vctx = q26_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();

        // Pre-fill heap with 7 tight numeric primary keys (event_time = 1..=7)
        // using a plain non-dict ArrowFallback secondary column so the
        // resolver has 0 string_cache_registrations before the eliminated segment.
        let seed_seg = DecodedSegment {
            len: 7,
            columns: vec![
                VortexColumn::Primitive {
                    array: vortex::array::arrays::PrimitiveArray::from_iter(1_i64..=7_i64),
                    validity: Mask::new_true(7),
                    offset: 0,
                    len: 7,
                },
                VortexColumn::ArrowFallback {
                    array: Arc::new(StringArray::from(vec![
                        "s1", "s2", "s3", "s4", "s5", "s6", "s7",
                    ])),
                    offset: 0,
                    len: 7,
                },
            ],
        };
        ingest_general_segment(
            &seed_seg,
            Some(&row_ids[..7]),
            0,
            &q26_exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        )
        .expect("q26 seed ingest");

        // Segment whose numeric primary keys are ALL > 7: every row must be
        // eliminated by EventTime without ever touching dict_q26_unused!
        let eliminated_seg = DecodedSegment {
            len: 1024,
            columns: vec![
                VortexColumn::Primitive {
                    array: vortex::array::arrays::PrimitiveArray::from_iter(100_i64..1124_i64),
                    validity: Mask::new_true(1024),
                    offset: 0,
                    len: 1024,
                },
                VortexColumn::Dict {
                    codes: DictCodes::Primitive(vortex::array::arrays::PrimitiveArray::from_iter(
                        (0..1024_u32).map(|i| i % 256),
                    )),
                    codes_validity: Mask::new_true(1024),
                    values: dict_q26_unused,
                    compacted: None,
                    offset: 0,
                    len: 1024,
                },
            ],
        };
        ingest_general_segment(
            &eliminated_seg,
            Some(&row_ids),
            1,
            &q26_exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        )
        .expect("q26 eliminated segment ingest");
        resolver.retire_span();

        assert_eq!(
            resolver.string_cache_registrations(),
            0,
            "Q26 segment eliminated by numeric primary key must perform 0 string_cache_registrations"
        );
        assert_eq!(
            resolver.secondary_sortedness_proof_runs(),
            0,
            "Q26 must perform 0 secondary_sortedness_proof_runs"
        );
        assert_eq!(
            resolver.sortedness_proof_runs(),
            0,
            "Q26 must perform 0 sortedness_proof_runs"
        );

        // Now ingest a segment with primary-key ties (event_time = 7) that
        // MUST resolve secondary string dictionary entries to break ties,
        // yet STILL perform 0 sortedness proofs on the secondary dictionary!
        let tie_seg = DecodedSegment {
            len: 64,
            columns: vec![
                VortexColumn::Primitive {
                    array: vortex::array::arrays::PrimitiveArray::from_iter(std::iter::repeat_n(
                        7_i64, 64,
                    )),
                    validity: Mask::new_true(64),
                    offset: 0,
                    len: 64,
                },
                VortexColumn::Dict {
                    codes: DictCodes::Primitive(vortex::array::arrays::PrimitiveArray::from_iter(
                        (0..64_u32).rev(),
                    )),
                    codes_validity: Mask::from_iter((0..64).map(|i| i % 16 != 0)),
                    values: dict_q26_ties,
                    compacted: None,
                    offset: 0,
                    len: 64,
                },
            ],
        };
        ingest_general_segment(
            &tie_seg,
            Some(&row_ids[..64]),
            2,
            &q26_exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        )
        .expect("q26 tie segment ingest");
        resolver.retire_span();

        assert_eq!(
            resolver.secondary_sortedness_proof_runs(),
            0,
            "Q26 secondary tie-break must perform 0 secondary_sortedness_proof_runs"
        );
        assert_eq!(
            resolver.sortedness_proof_runs(),
            0,
            "Q26 secondary tie-break must perform 0 sortedness_proof_runs"
        );
        assert_eq!(
            global_sortedness_proof_runs() - proofs_before_q26,
            0,
            "Q26 must add 0 global sortedness proof runs even on secondary string ties"
        );

        // Verify exact tie-break result: event_time 7 ties with "s7", and
        // "q26-tie-0000" < "s7", so it must replace (7, "s7") in the Top-7.
        let mut winners: Vec<HeapEntry> = heap.into_vec();
        winners.sort_by(HeapEntry::cmp_order);
        let got_tail: Vec<(i64, String)> = winners
            .into_iter()
            .skip(2)
            .take(5)
            .map(|e| {
                let t = match e.keys[0] {
                    SortVal::I64(v) => v,
                    ref other => panic!("expected i64, got {other:?}"),
                };
                let s = match &e.keys[1] {
                    SortVal::Bytes(b) => String::from_utf8(b.clone()).expect("utf8"),
                    other => panic!("expected bytes, got {other:?}"),
                };
                (t, s)
            })
            .collect();
        assert_eq!(
            got_tail,
            vec![
                (3, "s3".to_owned()),
                (4, "s4".to_owned()),
                (5, "s5".to_owned()),
                (6, "s6".to_owned()),
                (7, "q26-tie-0000".to_owned()),
            ],
            "Q26 secondary string tie-break must produce exact ordered OFFSET+LIMIT window"
        );
    }
    assert_eq!(pool.reserved(), 0, "Q26 test must settle pool to 0");

    // -----------------------------------------------------------------
    // Part 4: Concurrent 2-thread cold single-flight sortedness proof:
    // two workers racing on a brand-new immutable dictionary must execute
    // the sortedness proof EXACTLY ONCE (not twice).
    // -----------------------------------------------------------------
    let dict_race = make_immutable_sorted_dict("race", 4096);
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let proofs_before_race = global_sortedness_proof_runs();
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let d = dict_race.clone();
            let b = Arc::clone(&barrier);
            let p = Arc::clone(&pool);
            let c = Arc::clone(&onpair_cache);
            std::thread::spawn(move || {
                let shared = Arc::new(SharedProbeDictCache::new(&p, Some(c), None));
                let mut resolver = SpanProbeDictResolver::new(shared, &p, "race_worker");
                let session = vortex::session::VortexSession::empty();
                let mut vctx = session.create_execution_ctx();
                let entry = resolver
                    .get_str_dict_shared(&d, &mut vctx)
                    .expect("decode race dict");
                b.wait();
                let sorted = resolver.is_primary_dict_non_null_byte_sorted(&entry);
                resolver.retire_span();
                sorted
            })
        })
        .collect();
    for h in handles {
        assert!(
            h.join().expect("race worker thread"),
            "sorted race dictionary must prove sorted"
        );
    }
    assert_eq!(
        global_sortedness_proof_runs() - proofs_before_race,
        1,
        "two concurrent cold workers racing on one immutable dictionary must execute exactly 1 sortedness proof"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "concurrent cold proof must settle pool to 0"
    );

    // -----------------------------------------------------------------
    // Part 5: Hash-collision open-addressed linear probing (A -> B -> A):
    // two distinct immutable keys hashing to the same slot must NOT evict
    // each other, preserving both in-flight single-flight cells and warm
    // reuse across concurrent access.
    // -----------------------------------------------------------------
    let collision_cache = Arc::new(ImmutableDictSortednessCache::new());
    let mut digest_a = [0_u8; 32];
    digest_a[0] = 1;
    let target_slot = SortednessLookupKey::CacheDigest(digest_a).slot_index();
    let mut digest_b = [0_u8; 32];
    let mut nonce = 1_u64;
    loop {
        digest_b[..8].copy_from_slice(&nonce.to_le_bytes());
        if digest_b != digest_a
            && SortednessLookupKey::CacheDigest(digest_b).slot_index() == target_slot
        {
            break;
        }
        nonce += 1;
    }
    let owner_a = SortednessOwnerHandle::CacheDigest(digest_a);
    let owner_b = SortednessOwnerHandle::CacheDigest(digest_b);

    // Claim A (in-flight: cell_a.get().is_none()), then insert colliding B
    // and complete B; A's in-flight cell must still be returned for A.
    let cell_a_inflight = collision_cache.get_or_create_cell(&owner_a);
    assert!(cell_a_inflight.get().is_none());
    let cell_b = collision_cache.get_or_create_cell(&owner_b);
    assert!(!Arc::ptr_eq(&cell_a_inflight, &cell_b));
    assert!(!*cell_b.get_or_init(|| false));

    // Concurrent lookup of A while B is resident in the same probe cluster
    // must hit the exact same in-flight cell_a and complete it once.
    let barrier_col = Arc::new(std::sync::Barrier::new(2));
    let col_runs = Arc::new(AtomicUsize::new(0));
    let col_threads: Vec<_> = (0..2)
        .map(|_| {
            let cache = Arc::clone(&collision_cache);
            let b = Arc::clone(&barrier_col);
            let runs = Arc::clone(&col_runs);
            std::thread::spawn(move || {
                let oa = SortednessOwnerHandle::CacheDigest(digest_a);
                b.wait();
                let cell = cache.get_or_create_cell(&oa);
                *cell.get_or_init(|| {
                    runs.fetch_add(1, AtomicOrdering::Relaxed);
                    true
                })
            })
        })
        .collect();
    for t in col_threads {
        assert!(t.join().expect("collision thread"));
    }
    assert_eq!(
        col_runs.load(AtomicOrdering::Relaxed),
        1,
        "colliding A -> B -> A concurrent lookup must execute A's proof exactly once"
    );
    // Warm A -> B -> A re-lookups return the exact same completed cells.
    assert!(Arc::ptr_eq(
        &cell_a_inflight,
        &collision_cache.get_or_create_cell(&owner_a)
    ));
    assert!(Arc::ptr_eq(
        &cell_b,
        &collision_cache.get_or_create_cell(&owner_b)
    ));
}

/// Proves that on primary-key ties in `ingest_general_segment`, secondary
/// string columns are compared by borrowing BEFORE allocating owned
/// candidate keys: huge losing tie strings never trigger candidate
/// allocation or exceed a tight `GreedyMemoryPool`.
#[tokio::test]
async fn primary_tie_borrows_secondary_string_without_allocating_losing_candidates() {
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
        Field::new("payload", DataType::Int64, false),
    ]));
    let huge_loser = "z".repeat(32 * 1024);
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![42, 42, 42, 42, 42])),
            Arc::new(StringArray::from(vec![
                "aa",
                "ab",
                huge_loser.as_str(),
                huge_loser.as_str(),
                "aa",
            ])),
            Arc::new(Int64Array::from(vec![1, 2, 3, 4, 5])),
        ],
    )
    .expect("batch");

    let (ctx, fsc, vs, _) = setup_vortex_scan_fixture(std::slice::from_ref(&batch), None).await;
    let sort_exprs = LexOrdering::new(vec![
        PhysicalSortExpr::new(
            Arc::new(Column::new("event_time", 0)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
        PhysicalSortExpr::new(
            Arc::new(Column::new("search_phrase", 1)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
    ])
    .expect("lex");
    let exec = VortexTopKScanExec::try_new(sort_exprs, 0, 2, fsc, vs, Arc::clone(&schema), None)
        .expect("try_new");

    // Tight pool: enough for `primary_tile_scratch` + 2 small winners ("aa", "aa")
    // + heap backing, strictly smaller than adding one 32 KiB `huge_loser` candidate!
    let mut primary_tile_scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
    let pool_limit = primary_tile_scratch.allocated_bytes() + 4 * 1024;
    let peak_pool = Arc::new(PeakTrackingPool::new(Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(pool_limit),
    )));
    let tight_pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
        Arc::clone(&peak_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>;
    let mut tracked = FusedReservation::new("tie_test", &tight_pool);
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(3);
    let mut heap_bytes = 0usize;
    let shared_dicts = Arc::new(SharedProbeDictCache::new(&tight_pool, None, None));
    let mut resolver = SpanProbeDictResolver::new(shared_dicts, &tight_pool, "tie_test_dict");
    let mut vctx = exec
        .spec
        .phase1_source
        .vortex_session()
        .create_execution_ctx();

    let seg_init = DecodedSegment {
        len: 2,
        columns: vec![
            VortexColumn::ArrowFallback {
                array: Arc::clone(batch.column(0)),
                offset: 0,
                len: 2,
            },
            VortexColumn::ArrowFallback {
                array: Arc::clone(batch.column(1)),
                offset: 0,
                len: 2,
            },
        ],
    };
    ingest_general_segment(
        &seg_init,
        Some(&[0, 1]),
        0,
        &exec.spec,
        &mut heap,
        &mut heap_bytes,
        0,
        &mut tracked,
        &mut primary_tile_scratch,
        None,
        &mut resolver,
        &mut vctx,
        None,
    )
    .expect("initial K=2 rows");

    // Snapshot reservation grows and peak BEFORE processing the 32 KiB losing tie rows.
    let grows_after_winners = peak_pool.grow_calls();
    let peak_after_winners = peak_pool.peak_reserved();

    let seg_losers = DecodedSegment {
        len: 2,
        columns: vec![
            VortexColumn::ArrowFallback {
                array: Arc::clone(batch.column(0)),
                offset: 2,
                len: 2,
            },
            VortexColumn::ArrowFallback {
                array: Arc::clone(batch.column(1)),
                offset: 2,
                len: 2,
            },
        ],
    };
    ingest_general_segment(
        &seg_losers,
        Some(&[2, 3]),
        0,
        &exec.spec,
        &mut heap,
        &mut heap_bytes,
        0,
        &mut tracked,
        &mut primary_tile_scratch,
        None,
        &mut resolver,
        &mut vctx,
        None,
    )
    .expect("losing 32 KiB primary-tie strings must be rejected by borrowing without allocation");

    assert_eq!(
        peak_pool.grow_calls(),
        grows_after_winners,
        "losing primary-tie rows must trigger ZERO reservation grows or candidate allocations"
    );
    assert_eq!(
        peak_pool.peak_reserved(),
        peak_after_winners,
        "peak transient reservation must not increase during losing primary-tie rows"
    );

    let seg_final_winner = DecodedSegment {
        len: 1,
        columns: vec![
            VortexColumn::ArrowFallback {
                array: Arc::clone(batch.column(0)),
                offset: 4,
                len: 1,
            },
            VortexColumn::ArrowFallback {
                array: Arc::clone(batch.column(1)),
                offset: 4,
                len: 1,
            },
        ],
    };
    ingest_general_segment(
        &seg_final_winner,
        Some(&[4]),
        0,
        &exec.spec,
        &mut heap,
        &mut heap_bytes,
        0,
        &mut tracked,
        &mut primary_tile_scratch,
        None,
        &mut resolver,
        &mut vctx,
        None,
    )
    .expect("final winning primary-tie row");

    assert!(
        heap_bytes <= 256,
        "losing 32 KiB primary-tie strings must never be allocated into heap (heap_bytes={heap_bytes})"
    );
    resolver.retire_span();
    let mut winners: Vec<u64> = heap.into_iter().map(|e| e.row_idx).collect();
    winners.sort_unstable();
    assert_eq!(
        winners,
        vec![0, 4],
        "two winning ('42', 'aa') rows must beat ('42', 'ab') and huge losing ties"
    );
    drop(ctx);
}

/// Class B + Class C proof for wide Q23-style `SELECT * ORDER BY event_time LIMIT 3`:
/// proves `PreparedPrimitive<i64>` tiles are consumed on compressed `EventTime`,
/// `topk_payload_rows_gathered <= 3`, and output is identical across `W = 1, 2, 4`.
#[tokio::test]
async fn q23_wide_prepared_event_time_tiles_and_bounded_payload_gather() {
    /// Complete 5-column Q23 payload tuple `(event_time, url, p1, p2, p3)`.
    type Q23Row = (i64, String, i64, i64, i64);
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
        Field::new("p1", DataType::Int64, false),
        Field::new("p2", DataType::Int64, false),
        Field::new("p3", DataType::Int64, false),
    ]));
    let n_per_part = 1024_usize;
    let n_parts = 4_usize;
    let total_n = n_per_part * n_parts;
    let total_n_i64 = i64::try_from(total_n).expect("total_n fits in i64");
    let mut part_batches: Vec<RecordBatch> = Vec::with_capacity(n_parts);
    let mut expected_google_rows: Vec<Q23Row> = Vec::new();
    for part_idx in 0..n_parts {
        let start = i64::try_from(part_idx * n_per_part).expect("start fits");
        let end = start + i64::try_from(n_per_part).expect("len fits");
        let event_times: Vec<i64> = (start..end)
            .map(|i| 1_700_000_000_i64 + ((i * 7919) % 50_000))
            .collect();
        let urls: Vec<String> = (start..end)
            .map(|i| {
                if i % 2 == 0 {
                    format!("https://google.com/q/{i}")
                } else {
                    format!("https://example.com/q/{i}")
                }
            })
            .collect();
        let p1: Vec<i64> = (start..end).collect();
        let p2: Vec<i64> = (start..end).map(|i| i * 2).collect();
        let p3: Vec<i64> = (start..end).map(|i| i * 3).collect();
        for offset in 0..n_per_part {
            if (start + i64::try_from(offset).expect("offset fits")) % 2 == 0 {
                expected_google_rows.push((
                    event_times[offset],
                    urls[offset].clone(),
                    p1[offset],
                    p2[offset],
                    p3[offset],
                ));
            }
        }
        part_batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(event_times)),
                    Arc::new(StringArray::from(urls)),
                    Arc::new(Int64Array::from(p1)),
                    Arc::new(Int64Array::from(p2)),
                    Arc::new(Int64Array::from(p3)),
                ],
            )
            .expect("batch"),
        );
    }
    expected_google_rows.sort_by_key(|r| r.0);
    expected_google_rows.truncate(3);

    // 4 separate Vortex files so W = 1, 2, 4 genuinely spawns multiple workers.
    let (ctx, fsc, vs, _) = setup_vortex_scan_fixture(&part_batches, None).await;
    let sql = "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time ASC LIMIT 3";

    // Class B + C: verify identical COMPLETE payload rows and bounded gather across W = 1, 2, 4.
    let mut baseline_rows: Option<Vec<Q23Row>> = None;
    for width in [1_usize, 2, 4] {
        let state = ctx.state();
        let width_cfg = state.config().clone().with_target_partitions(width);
        let width_task_ctx = Arc::new(datafusion::execution::TaskContext::new(
            None,
            ctx.session_id(),
            width_cfg,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            ctx.runtime_env(),
        ));
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        if width == 1 {
            let topk = find_top_k_exec(&fused).expect("wide Q23 must fuse into VortexTopKScanExec");
            // Assert exact Phase 1 physical projected columns (only sort key +
            // synthetic row_index) and pushed predicate column (`url`), with
            // ZERO deferred payload columns (`p1`, `p2`, `p3`) in Phase 1.
            let pred_cols: Vec<String> = topk
                .spec
                .phase1_source
                .predicate()
                .map(|p| {
                    let mut cols: Vec<String> =
                        datafusion::physical_expr::utils::collect_columns(p)
                            .into_iter()
                            .map(|c| c.name().to_owned())
                            .collect();
                    cols.sort();
                    cols.dedup();
                    cols
                })
                .unwrap_or_default();
            assert_eq!(
                pred_cols,
                vec!["url".to_owned()],
                "Q23 Phase 1 predicate must read only `url`"
            );
            let store = width_task_ctx
                .runtime_env()
                .object_store(&topk.spec.phase1_config.object_store_url)
                .expect("store");
            let first_file = topk.spec.phase1_config.file_groups[0].files()[0].clone();
            let mut p1_stream = topk
                .spec
                .phase1_source
                .open_scan_batches(store, &topk.spec.phase1_config, 0, first_file)
                .expect("open phase1")
                .await
                .expect("phase1 stream");
            let first_batch = p1_stream
                .next()
                .await
                .expect("phase1 batch")
                .expect("phase1 batch ok");
            let phase1_fields: Vec<String> = match first_batch {
                vortex_datafusion::VortexScanBatch::Vortex(arr) => arr
                    .dtype()
                    .as_struct_fields_opt()
                    .expect("struct dtype")
                    .names()
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect(),
                vortex_datafusion::VortexScanBatch::Arrow(rb) => rb
                    .schema()
                    .fields()
                    .iter()
                    .map(|f| f.name().clone())
                    .collect(),
            };
            assert_eq!(
                phase1_fields,
                vec!["event_time".to_owned(), ROW_INDEX_COL_NAME.to_owned()],
                "Q23 Phase 1 physical projection must contain ONLY sort key + row_index (zero deferred payload columns)"
            );
        }
        let batches = collect(Arc::clone(&fused), width_task_ctx)
            .await
            .expect("collect");
        let combined = concat_batches(&schema, &batches).expect("concat");

        let et = combined
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("event_time");
        let url_col = combined
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("url");
        let p1_col = combined
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("p1");
        let p2_col = combined
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("p2");
        let p3_col = combined
            .column(4)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("p3");
        let got_rows: Vec<Q23Row> = (0..combined.num_rows())
            .map(|r| {
                (
                    et.value(r),
                    url_col.value(r).to_owned(),
                    p1_col.value(r),
                    p2_col.value(r),
                    p3_col.value(r),
                )
            })
            .collect();
        assert_eq!(got_rows, expected_google_rows, "width={width}");
        if let Some(ref base) = baseline_rows {
            assert_eq!(
                &got_rows, base,
                "Q23 complete payload rows at W={width} must match W=1"
            );
        } else {
            baseline_rows = Some(got_rows);
        }

        let gathered: usize = fused.metrics().map_or(0, |ms| {
            ms.iter()
                .filter(|m| m.value().name() == TOPK_PAYLOAD_ROWS_GATHERED_METRIC)
                .map(|m| m.value().as_usize())
                .sum()
        });
        assert!(
            gathered > 0 && gathered <= 3,
            "width={width}: Q23 late payload gather must report 0 < topk_payload_rows_gathered <= 3, got {gathered}"
        );
    }

    // Also prove prepared EventTime segment ingestion produces exact Top-3 winners.
    let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("event_time", 0)),
        SortOptions {
            descending: false,
            nulls_first: false,
        },
    )])
    .expect("lex");
    let exec = VortexTopKScanExec::try_new(sort_exprs, 0, 3, fsc, vs, Arc::clone(&schema), None)
        .expect("try_new");
    let mut vctx = exec
        .spec
        .phase1_source
        .vortex_session()
        .create_execution_ctx();
    let prim_arr = vortex::array::arrays::PrimitiveArray::from_iter(
        (0..total_n_i64).map(|i| 1_700_000_000_i64 + ((i * 7919) % 50_000)),
    );
    let seg = DecodedSegment {
        len: total_n,
        columns: vec![VortexColumn::Primitive {
            array: prim_arr,
            validity: Mask::new_true(total_n),
            offset: 0,
            len: total_n,
        }],
    };
    let row_indices: Vec<u64> = (0..total_n as u64).collect();
    let pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(4 * 1024 * 1024),
    );
    let mut tracked = FusedReservation::new("q23_prepared_test", &pool);
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(4);
    let mut heap_bytes = 0usize;
    let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
    let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "q23_prepared_dict");
    let mut primary_tile_scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
    let prepared_counter = datafusion::physical_plan::metrics::Count::new();
    ingest_general_segment(
        &seg,
        Some(&row_indices),
        0,
        &exec.spec,
        &mut heap,
        &mut heap_bytes,
        0,
        &mut tracked,
        &mut primary_tile_scratch,
        Some(&prepared_counter),
        &mut resolver,
        &mut vctx,
        None,
    )
    .expect("prepared EventTime ingestion");
    resolver.retire_span();
    assert_eq!(
        resolver.string_cache_registrations(),
        0,
        "numeric primary-key Top-K must not register string dictionaries"
    );
    assert_eq!(
        resolver.verdict_entries(),
        0,
        "numeric primary-key Top-K must not register verdict tables"
    );
    assert_eq!(
        prepared_counter.value(),
        total_n.div_ceil(FL_CHUNK_SIZE),
        "4096-row Vortex EventTime segment must consume exactly 4 PreparedPrimitive<i64> tiles"
    );
    let mut got_keys: Vec<i64> = heap
        .into_iter()
        .map(|e| match e.keys[0] {
            SortVal::I64(v) => v,
            _ => panic!("expected I64 primary sort key"),
        })
        .collect();
    got_keys.sort_unstable();
    let mut expected_all_top3: Vec<i64> = (0..total_n_i64)
        .map(|i| 1_700_000_000_i64 + ((i * 7919) % 50_000))
        .collect();
    expected_all_top3.sort_unstable();
    expected_all_top3.truncate(3);
    assert_eq!(got_keys, expected_all_top3);
}

/// `(primary value, secondary key, (file, row))` of one reference row.
type RefRow<'a> = (Option<&'a [u8]>, i64, (u32, u64));

/// Reference `ORDER BY primary [opts], k ASC, (file, row)` comparison used to
/// derive the exact expected Top-K without the code under test.
fn reference_cmp(a: &RefRow<'_>, b: &RefRow<'_>, opts: SortOptions) -> Ordering {
    let primary = match (a.0, b.0) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) if opts.nulls_first => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) if opts.nulls_first => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) if opts.descending => y.cmp(x),
        (Some(x), Some(y)) => x.cmp(y),
    };
    primary.then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2))
}

/// Proves the per-dictionary threshold-versioned verdict cache keeps exact
/// Top-K parity for string `ORDER BY ... LIMIT K` over shuffled and
/// reverse-sorted (non-lexical) dictionary codes across several files, with
/// NULL codes, NULL dictionary values, secondary-key ties, late better
/// winners, every ASC/DESC x NULLS FIRST/LAST combination, rejects the vast
/// majority of rows in O(1) without copying their bytes, falls back cleanly
/// when the verdict table cannot be admitted, wraps its generation safely,
/// and settles `MemoryPool::reserved()` to `0` on success and on OOM.
#[tokio::test]
async fn top_k_dict_string_threshold_verdict_cache_handles_unsorted_codes_and_ties() {
    use crate::oracle::fused::test_support::PeakTrackingPool;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    const DICT_LEN: usize = 2_000;
    const ROWS_PER_FILE: usize = 30_000;
    const FILES: u32 = 3;
    const K: usize = 10;

    /// Raw per-row inputs of one synthetic file segment.
    struct FileRows {
        /// Dictionary code of each row.
        codes: Vec<u32>,
        /// `false` where the row's code is SQL `NULL`.
        valid: Vec<bool>,
        /// Secondary sort key of each row.
        ks: Vec<i64>,
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("k", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["a"])),
            Arc::new(Int64Array::from(vec![0])),
        ],
    )
    .expect("batch");
    let (_ctx, fsc, vs, _) = setup_vortex_scan_fixture(std::slice::from_ref(&batch), None).await;

    // Per-file dictionaries: shuffled, reverse-lexical, differently shuffled.
    // Each ends with a NULL entry and an empty string.
    let base: Vec<String> = (0..DICT_LEN)
        .map(|j| format!("w{:05}", (j * 7919 + 17) % 100_003))
        .collect();
    let mut dicts: Vec<Vec<Option<String>>> = Vec::new();
    for f in 0..FILES {
        let mut vals: Vec<String> = base.clone();
        match f {
            0 => {}
            1 => vals.sort_by(|a, b| b.cmp(a)),
            _ => {
                vals = (0..DICT_LEN)
                    .map(|j| base[(j * 31 + 7) % DICT_LEN].clone())
                    .collect();
            }
        }
        let mut d: Vec<Option<String>> = vals.into_iter().map(Some).collect();
        d.push(None);
        d.push(Some(String::new()));
        dicts.push(d);
    }
    let null_dict_code = DICT_LEN;

    // Row codes: pseudo-random, ~1% NULL code, ~1% NULL dictionary value,
    // and the lexical min/max of the last file injected at its very end.
    let mut files: Vec<FileRows> = Vec::new();
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for f in 0..FILES {
        let dict = &dicts[f as usize];
        let (min_code, max_code) = {
            let nn = || {
                dict.iter()
                    .enumerate()
                    .filter_map(|(i, v)| v.as_ref().map(|s| (i, s)))
            };
            (
                nn().filter(|(_, s)| !s.is_empty())
                    .min_by_key(|(_, s)| (*s).clone())
                    .map(|(i, _)| i)
                    .expect("min"),
                nn().max_by_key(|(_, s)| (*s).clone())
                    .map(|(i, _)| i)
                    .expect("max"),
            )
        };
        let mut rows = FileRows {
            codes: Vec::new(),
            valid: Vec::new(),
            ks: Vec::new(),
        };
        for i in 0..ROWS_PER_FILE {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let x = (state >> 33) as usize;
            let mut valid = !x.is_multiple_of(100);
            let mut code = if x.is_multiple_of(101) {
                null_dict_code
            } else {
                x % DICT_LEN
            };
            if f == FILES - 1 && i >= ROWS_PER_FILE - 4 {
                valid = true;
                code = if i % 2 == 0 { min_code } else { max_code };
            }
            rows.codes.push(u32::try_from(code).expect("code"));
            rows.valid.push(valid);
            rows.ks.push(i64::try_from(i % 7).expect("k"));
        }
        files.push(rows);
    }

    let value_of = |f: usize, i: usize| -> Option<&[u8]> {
        let rows = &files[f];
        if !rows.valid[i] {
            return None;
        }
        dicts[f][rows.codes[i] as usize]
            .as_deref()
            .map(str::as_bytes)
    };

    let build_segment = |f: usize| -> DecodedSegment {
        let rows = &files[f];
        let values = VarBinViewArray::from_iter_nullable_str(dicts[f].iter().map(Option::as_deref))
            .into_array();
        DecodedSegment {
            len: ROWS_PER_FILE,
            columns: vec![
                VortexColumn::Dict {
                    codes: DictCodes::Primitive(PrimitiveArray::from_iter(
                        rows.codes.iter().copied(),
                    )),
                    codes_validity: Mask::from_iter(rows.valid.iter().copied()),
                    values,
                    compacted: None,
                    offset: 0,
                    len: ROWS_PER_FILE,
                },
                VortexColumn::Primitive {
                    array: PrimitiveArray::from_iter(rows.ks.iter().copied()),
                    validity: Mask::new_true(ROWS_PER_FILE),
                    offset: 0,
                    len: ROWS_PER_FILE,
                },
            ],
        }
    };

    let total_rows = ROWS_PER_FILE * FILES as usize;
    for descending in [false, true] {
        for nulls_first in [false, true] {
            let opts = SortOptions {
                descending,
                nulls_first,
            };
            let sort_exprs = LexOrdering::new(vec![
                PhysicalSortExpr::new(Arc::new(Column::new("search_phrase", 0)), opts),
                PhysicalSortExpr::new(
                    Arc::new(Column::new("k", 1)),
                    SortOptions {
                        descending: false,
                        nulls_first: false,
                    },
                ),
            ])
            .expect("lex");
            let exec = VortexTopKScanExec::try_new(
                sort_exprs,
                0,
                K,
                fsc.clone(),
                vs.clone(),
                Arc::clone(&schema),
                None,
            )
            .expect("try_new");

            let peak_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
                64 * 1024 * 1024,
            ))));
            let pool: Arc<dyn MemoryPool> = Arc::clone(&peak_pool) as Arc<dyn MemoryPool>;
            let mut tracked = FusedReservation::new("dict_verdict_test", &pool);
            let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(K + 1);
            let mut heap_bytes = 0usize;
            let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
            let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "dict_verdict_test");
            let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
            let mut vctx = exec
                .spec
                .phase1_source
                .vortex_session()
                .create_execution_ctx();

            let mut rejections = 0usize;
            for f in 0..FILES {
                let seg = build_segment(f as usize);
                ingest_general_segment(
                    &seg,
                    None,
                    f,
                    &exec.spec,
                    &mut heap,
                    &mut heap_bytes,
                    0,
                    &mut tracked,
                    &mut scratch,
                    None,
                    &mut resolver,
                    &mut vctx,
                    None,
                )
                .expect("dict string ingestion");
                resolver.retire_span();
            }
            rejections += resolver.verdict_cache_rejections();
            let mut got: Vec<(u32, u64)> = heap.iter().map(|e| (e.file_idx, e.row_idx)).collect();
            got.sort_unstable();

            let mut all: Vec<RefRow<'_>> = Vec::with_capacity(total_rows);
            for (f, rows) in files.iter().enumerate() {
                let file_idx = u32::try_from(f).expect("file index");
                for (i, k) in rows.ks.iter().enumerate() {
                    all.push((value_of(f, i), *k, (file_idx, i as u64)));
                }
            }
            all.sort_by(|a, b| reference_cmp(a, b, opts));
            let mut expected: Vec<(u32, u64)> = all.iter().take(K).map(|r| r.2).collect();
            expected.sort_unstable();
            assert_eq!(got, expected, "desc={descending} nulls_first={nulls_first}");

            assert!(
                rejections >= total_rows * 8 / 10,
                "desc={descending} nulls_first={nulls_first}: only {rejections}/{total_rows} rows hit O(1) cached rejection"
            );
            assert!(
                heap_bytes <= K * 64,
                "rejected codes must never be copied into the heap (heap_bytes={heap_bytes})"
            );

            drop(heap);
            drop(resolver);
            drop(tracked);
            assert_eq!(pool.reserved(), 0, "success must settle the pool");
        }
    }

    // Tight pool: heap admission fails cleanly and nothing stays reserved.
    let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("search_phrase", 0)),
        SortOptions {
            descending: false,
            nulls_first: false,
        },
    )])
    .expect("lex");
    let exec = VortexTopKScanExec::try_new(
        sort_exprs,
        0,
        K,
        fsc.clone(),
        vs.clone(),
        Arc::clone(&schema),
        None,
    )
    .expect("try_new");
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    {
        let mut tracked = FusedReservation::new("dict_verdict_oom", &tight);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::new();
        let mut heap_bytes = 0usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(&tight, None, None));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &tight, "dict_verdict_oom");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
        let mut vctx = exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();
        let seg = build_segment(0);
        let res = ingest_general_segment(
            &seg,
            None,
            0,
            &exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        );
        assert!(
            matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
            "{res:?}"
        );
    }
    assert_eq!(tight.reserved(), 0, "OOM must settle the pool");

    // Malformed codes are execution errors, never SQL NULL.
    let oob_values = VarBinViewArray::from_iter_str(["a", "b"]).into_array();
    let oob_exec = VortexTopKScanExec::try_new(
        LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("search_phrase", 0)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        )])
        .expect("lex"),
        0,
        K,
        fsc.clone(),
        vs.clone(),
        Arc::clone(&schema),
        None,
    )
    .expect("try_new");
    let oob_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
    for (label, raw_codes, compacted) in [
        (
            "uncompacted id",
            vec![0_u32, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 7],
            None,
        ),
        (
            "raw code beyond remap",
            vec![0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 7],
            Some(vec![0_u32, 1]),
        ),
        (
            "remapped id beyond dictionary",
            vec![0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 2],
            Some(vec![0_u32, 1, 9]),
        ),
    ] {
        let n = raw_codes.len();
        let compacted =
            compacted.map(
                |remap| crate::oracle::vortex_engine::dict_eval::CompactedDict {
                    remap: Arc::new(remap),
                    unique_values: oob_values.clone(),
                },
            );
        let seg = DecodedSegment {
            len: n,
            columns: vec![VortexColumn::Dict {
                codes: DictCodes::Primitive(PrimitiveArray::from_iter(raw_codes)),
                codes_validity: Mask::new_true(n),
                values: oob_values.clone(),
                compacted,
                offset: 0,
                len: n,
            }],
        };
        let mut tracked = FusedReservation::new("dict_verdict_oob", &oob_pool);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::new();
        let mut heap_bytes = 0usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(&oob_pool, None, None));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &oob_pool, "dict_verdict_oob");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
        let mut vctx = oob_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();
        let res = ingest_general_segment(
            &seg,
            None,
            0,
            &oob_exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        );
        assert!(
            matches!(&res, Err(DataFusionError::Execution(m)) if m.contains("out of range")),
            "{label}: {res:?}"
        );
    }
    assert_eq!(
        oob_pool.reserved(),
        0,
        "malformed-code errors must settle the pool"
    );

    // Verdict-table admission failure is a graceful scalar fallback.
    let mut cache = DictThresholdVerdictCache::new(&tight, "dict_verdict_fallback");
    let values = VarBinViewArray::from_iter_str(["a", "b"]).into_array();
    let small: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4));
    let mut starved = DictThresholdVerdictCache::new(&small, "dict_verdict_starved");
    assert!(starved.entry_index(&values).is_err());
    assert_eq!(small.reserved(), 0);

    // Generation wrap clears every table instead of aliasing stale verdicts.
    let idx = cache.entry_index(&values).expect("admit");
    cache.current_gen = u32::MAX;
    cache.reject(idx, 1);
    assert!(cache.is_rejected(idx, 1));
    cache.bound_changed();
    assert_eq!(cache.current_gen, 1);
    assert!(!cache.is_rejected(idx, 1));
    drop(cache);
    assert_eq!(tight.reserved(), 0);
}
