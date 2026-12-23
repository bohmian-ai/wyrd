/// Builds 3 multi-dictionary batches (6,000 rows each) with tied sort keys,
/// `NULL`s, empty strings, and mixed URLs for dictionary Top-K admission tests.
///
/// # Panics
///
/// Panics if batch construction fails.
fn build_dict_topk_multi_file_batches() -> (SchemaRef, Vec<RecordBatch>, usize) {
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
    (schema, batches, FILES * ROWS)
}

/// Verifies that `sql` fuses into [`VortexTopKScanExec`], matches unfused
/// `SortExec` output exactly, bounds payload gather by `window`, and settles
/// the memory pool to `0`.
///
/// # Panics
///
/// Panics if planning, execution, parity, metric bounds, or pool settlement fail.
async fn assert_dict_topk_sql_parity(
    ctx: &datafusion::prelude::SessionContext,
    label: &str,
    sql: &str,
    window: usize,
    total_rows: usize,
) {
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
    let top_k = find_top_k_exec(&fused)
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
        "{label}: payload gather {gathered} must stay within OFFSET+LIMIT {window}, not table size {total_rows}"
    );
    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "{label}: pool must settle to 0 after execution"
    );
}

/// Builds a 2,048-row numeric primary + string dictionary [`DecodedSegment`]
/// for verifying zero string-cache or verdict registrations on numeric Top-K.
fn build_numeric_primary_with_str_dict_segment(
    sorted_dict_vals: &VortexArrayRef,
) -> DecodedSegment {
    let dict_codes_arr =
        vortex::array::arrays::PrimitiveArray::from_iter((0..2048_u32).map(|i| (i * 17) % 64));
    DecodedSegment {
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
    }
}

/// Proves numeric primary-key Top-K with a string dictionary column present
/// performs zero string-cache or verdict registrations on success and settles
/// the memory pool to `0` on both success and tight-pool OOM.
///
/// # Panics
///
/// Panics if ingest results, registration counts, OOM error kind, or pool
/// settlement fail.
fn assert_numeric_primary_with_str_dict_and_oom(
    fsc: &FileScanConfig,
    vs: &VortexSource,
    schema: &SchemaRef,
    sorted_dict_vals: &VortexArrayRef,
    row_ids: &[u64],
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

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
        Arc::clone(schema),
        None,
    )
    .expect("num try_new");
    let num_seg = build_numeric_primary_with_str_dict_segment(sorted_dict_vals);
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
        Phase1SegmentIngestor {
            spec: &num_exec.spec,
            heap: &mut heap,
            heap_bytes: &mut heap_bytes,
            tracked: &mut tracked,
            resolver: &mut resolver,
            deferred: &mut DeferredDictHeads::default(),
            ctx: &mut vctx,
            cancel: None,
        }
        .ingest_segment(&num_seg, Some(row_ids), 0, 0, &mut scratch, None)
        .expect("numeric primary ingest with string dict present");
        resolver.retire_span();
        assert_eq!(resolver.string_cache_registrations(), 0);
        assert_eq!(resolver.verdict_entries(), 0);
        assert_eq!(heap.len(), 10);
    }
    assert_eq!(pool.reserved(), 0, "numeric Top-K success must settle pool");
    assert_numeric_primary_tight_pool_oom(&num_exec, &num_seg, row_ids);
}

/// Proves tight-pool OOM on numeric primary-key Top-K returns
/// `ResourcesExhausted` and settles `tight.reserved()` to `0`.
///
/// # Panics
///
/// Panics if OOM refusal or memory pool settlement fails.
fn assert_numeric_primary_tight_pool_oom(
    num_exec: &VortexTopKScanExec,
    num_seg: &DecodedSegment,
    row_ids: &[u64],
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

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
        let err = Phase1SegmentIngestor {
            spec: &num_exec.spec,
            heap: &mut heap,
            heap_bytes: &mut heap_bytes,
            tracked: &mut tracked,
            resolver: &mut resolver,
            deferred: &mut DeferredDictHeads::default(),
            ctx: &mut vctx,
            cancel: None,
        }
        .ingest_segment(num_seg, Some(row_ids), 0, 0, &mut scratch, None)
        .expect_err("tight pool must reject Top-K admission");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    }
    assert_eq!(tight.reserved(), 0, "tight-pool OOM must settle to 0");
}

/// Proves a byte-sorted non-null string dictionary primary-key Top-K uses the
/// O(1) integer-code cutoff without verdict-table allocation and settles the
/// memory pool to `0`.
///
/// # Panics
///
/// Panics if ingest, cutoff assertions, or pool settlement fail.
fn assert_sorted_str_dict_cutoff_ingest(
    fsc: FileScanConfig,
    vs: VortexSource,
    schema: SchemaRef,
    sorted_dict_vals: VortexArrayRef,
    row_ids: &[u64],
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let str_sort = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("search_phrase", 2)),
        SortOptions {
            descending: false,
            nulls_first: false,
        },
    )])
    .expect("lex");
    let str_exec =
        VortexTopKScanExec::try_new(str_sort, 0, 10, fsc, vs, schema, None).expect("str try_new");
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
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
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
        Phase1SegmentIngestor {
            spec: &str_exec.spec,
            heap: &mut heap,
            heap_bytes: &mut heap_bytes,
            tracked: &mut tracked,
            resolver: &mut resolver,
            deferred: &mut DeferredDictHeads::default(),
            ctx: &mut vctx,
            cancel: None,
        }
        .ingest_segment(&str_seg, Some(row_ids), 0, 0, &mut scratch, None)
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

/// Work-budget proof for dictionary Top-K admission over a multi-file,
/// multi-dictionary table with tied sort keys, `NULL`s, empty strings, and
/// `OFFSET`: deferred-payload Q24/Q25/Q26 and wide Q23 shapes are admitted
/// into [`VortexTopKScanExec`], return results identical to the unfused
/// `SortExec` plan, and late payload gathering stays bounded by the
/// retained `OFFSET + LIMIT` candidates regardless of table size.
#[tokio::test]
async fn dictionary_topk_100m_rows_narrow_wide_and_ties() {
    let (schema, batches, total_rows) = build_dict_topk_multi_file_batches();
    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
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
        assert_dict_topk_sql_parity(&ctx, label, sql, window, total_rows).await;
    }

    let sorted_dict_vals = vortex::array::arrays::VarBinViewArray::from_iter_str(
        (0..64).map(|i| format!("dict-{i:03}")),
    )
    .into_array();
    let row_ids: Vec<u64> = (0..2048_u64).collect();
    assert_numeric_primary_with_str_dict_and_oom(&fsc, &vs, &schema, &sorted_dict_vals, &row_ids);
    assert_sorted_str_dict_cutoff_ingest(fsc, vs, schema, sorted_dict_vals, &row_ids);
}

/// Builds one immutable byte-sorted dictionary backed by [`RetainedFlatDict`]
/// so sortedness proofs survive both span retirement and warm query repeats.
///
/// # Panics
///
/// Panics if encoded byte offsets overflow `u32`.
fn make_immutable_sorted_flat_dict(prefix: &str, count: usize) -> VortexArrayRef {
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
}

/// Builds a 1,024-row single-column dictionary segment over `dict` with
/// deterministic rotated codes and optional `NULL`s every 37th row.
///
/// # Panics
///
/// Panics if code indices overflow `u32`.
fn make_str_dict_segment(
    dict: &VortexArrayRef,
    base_code: u32,
    with_nulls: bool,
) -> DecodedSegment {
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
}

/// Computes the exact reference `OFFSET + LIMIT` string window over the four
/// Q25 sorted-dictionary test segments.
///
/// # Panics
///
/// Panics if indices overflow `u32`.
fn compute_q25_sorted_dict_expected_window(skip: usize, fetch: usize) -> Vec<Option<String>> {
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
    expected_rows
        .into_iter()
        .skip(skip)
        .take(fetch)
        .map(|(v, _, _)| v)
        .collect()
}

/// Extracts the sorted `OFFSET + LIMIT` primary UTF-8 string window from a
/// Q25 candidate heap.
///
/// # Panics
///
/// Panics if a heap entry carries a non-bytes/non-null primary sort key or
/// invalid UTF-8 bytes.
fn extract_q25_string_window(
    heap: BinaryHeap<HeapEntry>,
    skip: usize,
    fetch: usize,
) -> Vec<Option<String>> {
    let mut winners: Vec<HeapEntry> = heap.into_vec();
    winners.sort_by(HeapEntry::cmp_order);
    winners
        .into_iter()
        .skip(skip)
        .take(fetch)
        .map(|e| match &e.keys[0] {
            SortVal::Bytes(b) => Some(String::from_utf8(b.clone()).expect("utf8")),
            SortVal::Null => None,
            other => panic!("unexpected primary key {other:?}"),
        })
        .collect()
}

/// Verifies cold Q25 sorted-dictionary ingestion executes sortedness proof
/// once per unique dictionary across 4 segments with span retirement, performs
/// zero verdict-table allocations or rejected-row byte reads, matches exact
/// tie/NULL/OFFSET order, and settles the pool to `0`.
///
/// # Panics
///
/// Panics if ingestion, proof counts, parity, or pool settlement fail.
fn assert_q25_sorted_dict_cold_run(
    q25_exec: &VortexTopKScanExec,
    segments: &[&DecodedSegment],
    row_ids: &[u64],
    onpair_cache: &Arc<DecodedOnPairCache>,
    pool: &Arc<dyn MemoryPool>,
    skip: usize,
    fetch: usize,
) {
    let expected_window = compute_q25_sorted_dict_expected_window(skip, fetch);
    let proofs_before_cold = global_sortedness_proof_runs();
    {
        let mut tracked = FusedReservation::new("q25_cold", pool);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(skip + fetch + 1);
        let mut heap_bytes = 0_usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(
            pool,
            Some(Arc::clone(onpair_cache)),
            None,
        ));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, pool, "q25_cold");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
        let mut vctx = q25_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();

        for (file_idx, seg) in segments.iter().enumerate() {
            Phase1SegmentIngestor {
                spec: &q25_exec.spec,
                heap: &mut heap,
                heap_bytes: &mut heap_bytes,
                tracked: &mut tracked,
                resolver: &mut resolver,
                deferred: &mut DeferredDictHeads::default(),
                ctx: &mut vctx,
                cancel: None,
            }
            .ingest_segment(
                seg,
                Some(row_ids),
                u32::try_from(file_idx).expect("u32"),
                0,
                &mut scratch,
                None,
            )
            .expect("q25 cold segment ingest");
            resolver.retire_span();
        }

        assert_eq!(resolver.sortedness_proof_runs(), 2);
        assert_eq!(global_sortedness_proof_runs() - proofs_before_cold, 2);
        assert_eq!(resolver.verdict_entries(), 0);
        assert_eq!(resolver.rejected_row_byte_reads(), 0);
        assert!(
            resolver.sorted_cutoff_rejections() > 3500,
            "sorted-dict cutoff must reject losing rows in O(1), got {}",
            resolver.sorted_cutoff_rejections()
        );
        assert_eq!(
            extract_q25_string_window(heap, skip, fetch),
            expected_window,
            "Q25 sorted-dict cutoff must match exact tie/NULL/OFFSET order"
        );
    }
    assert_eq!(pool.reserved(), 0, "Q25 cold run must settle pool to 0");
}

/// Verifies a warm repeat Q25 execution over the same immutable dictionaries
/// runs zero additional sortedness proofs and settles the pool to `0`.
///
/// # Panics
///
/// Panics if ingestion, warm proof deltas, cutoff counters, or pool settlement
/// fail.
fn assert_q25_sorted_dict_warm_run(
    q25_exec: &VortexTopKScanExec,
    segments: &[&DecodedSegment],
    row_ids: &[u64],
    onpair_cache: &Arc<DecodedOnPairCache>,
    pool: &Arc<dyn MemoryPool>,
    heap_cap: usize,
) {
    let proofs_before_warm = global_sortedness_proof_runs();
    {
        let mut tracked = FusedReservation::new("q25_warm", pool);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(heap_cap);
        let mut heap_bytes = 0_usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(
            pool,
            Some(Arc::clone(onpair_cache)),
            None,
        ));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, pool, "q25_warm");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
        let mut vctx = q25_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();

        for (file_idx, seg) in segments.iter().enumerate() {
            Phase1SegmentIngestor {
                spec: &q25_exec.spec,
                heap: &mut heap,
                heap_bytes: &mut heap_bytes,
                tracked: &mut tracked,
                resolver: &mut resolver,
                deferred: &mut DeferredDictHeads::default(),
                ctx: &mut vctx,
                cancel: None,
            }
            .ingest_segment(
                seg,
                Some(row_ids),
                u32::try_from(file_idx).expect("u32"),
                0,
                &mut scratch,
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
}

/// Proves a tight 64-byte pool rejects Q25 sorted-dictionary ingestion with
/// `ResourcesExhausted` and settles `reserved()` to `0`.
///
/// # Panics
///
/// Panics if OOM refusal or memory pool settlement fails.
fn assert_q25_sorted_dict_tight_pool_oom(
    q25_exec: &VortexTopKScanExec,
    seg: &DecodedSegment,
    row_ids: &[u64],
    heap_cap: usize,
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    {
        let mut tracked = FusedReservation::new("q25_tight_oom", &tight);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(heap_cap);
        let mut heap_bytes = 0_usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(&tight, None, None));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &tight, "q25_tight_oom");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
        let mut vctx = q25_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();
        let err = Phase1SegmentIngestor {
            spec: &q25_exec.spec,
            heap: &mut heap,
            heap_bytes: &mut heap_bytes,
            tracked: &mut tracked,
            resolver: &mut resolver,
            deferred: &mut DeferredDictHeads::default(),
            ctx: &mut vctx,
            cancel: None,
        }
        .ingest_segment(seg, Some(row_ids), 0, 0, &mut scratch, None)
        .expect_err("tight 64B pool must reject Q25 dict Top-K");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
    }
    assert_eq!(tight.reserved(), 0, "Q25 tight-pool OOM must settle to 0");
}

/// Builds the three segments (`seed`, `eliminated`, `tie`) used to test Q26
/// secondary string dictionaries under numeric primary elimination and ties.
fn build_q26_primary_elim_segments() -> (DecodedSegment, DecodedSegment, DecodedSegment) {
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
    (seed_seg, eliminated_seg, tie_seg)
}

/// Extracts the sorted `(event_time, search_phrase)` `OFFSET 2 LIMIT 5` tail
/// from a Q26 phase-1 candidate heap.
///
/// # Panics
///
/// Panics if heap entries do not hold `(I64, Bytes)` UTF-8 keys.
fn extract_q26_tail_winners(heap: BinaryHeap<HeapEntry>) -> Vec<(i64, String)> {
    let mut winners: Vec<HeapEntry> = heap.into_vec();
    winners.sort_by(HeapEntry::cmp_order);
    winners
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
        .collect()
}

/// Constructs a Q26-shaped [`VortexTopKScanExec`] (`ORDER BY event_time ASC,
/// search_phrase ASC LIMIT 5 OFFSET 2`).
///
/// # Panics
///
/// Panics if [`VortexTopKScanExec::try_new`] fails.
fn build_q26_two_col_exec(
    fsc: FileScanConfig,
    vs: VortexSource,
    schema: SchemaRef,
) -> VortexTopKScanExec {
    let asc = SortOptions {
        descending: false,
        nulls_first: false,
    };
    let q26_sort = LexOrdering::new(vec![
        PhysicalSortExpr::new(Arc::new(Column::new("event_time", 0)), asc),
        PhysicalSortExpr::new(Arc::new(Column::new("search_phrase", 1)), asc),
    ])
    .expect("q26 lex");
    VortexTopKScanExec::try_new(q26_sort, 2, 5, fsc, vs, schema, None).expect("q26 try_new")
}

/// Proves Q26 (`ORDER BY event_time, search_phrase`) performs zero secondary
/// sortedness proofs both when numeric primary keys eliminate a segment and
/// when primary-key ties resolve secondary string dictionary entries.
///
/// # Panics
///
/// Panics if ingestion, proof counts, tie-break parity, or pool settlement fail.
fn assert_q26_zero_secondary_sortedness_proofs(
    fsc: FileScanConfig,
    vs: VortexSource,
    schema: SchemaRef,
    row_ids: &[u64],
    onpair_cache: &Arc<DecodedOnPairCache>,
    pool: &Arc<dyn MemoryPool>,
) {
    let q26_exec = build_q26_two_col_exec(fsc, vs, schema);
    let (seed_seg, eliminated_seg, tie_seg) = build_q26_primary_elim_segments();
    let proofs_before_q26 = global_sortedness_proof_runs();
    {
        let mut tracked = FusedReservation::new("q26_primary_elim", pool);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(8);
        let mut heap_bytes = 0_usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(
            pool,
            Some(Arc::clone(onpair_cache)),
            None,
        ));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, pool, "q26_primary_elim");
        let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
        let mut vctx = q26_exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();
        for (file_idx, (seg, rows, retire)) in [
            (&seed_seg, &row_ids[..7], false),
            (&eliminated_seg, row_ids, true),
            (&tie_seg, &row_ids[..64], true),
        ]
        .into_iter()
        .enumerate()
        {
            Phase1SegmentIngestor {
                spec: &q26_exec.spec,
                heap: &mut heap,
                heap_bytes: &mut heap_bytes,
                tracked: &mut tracked,
                resolver: &mut resolver,
                deferred: &mut DeferredDictHeads::default(),
                ctx: &mut vctx,
                cancel: None,
            }
            .ingest_segment(
                seg,
                Some(rows),
                u32::try_from(file_idx).expect("u32"),
                0,
                &mut scratch,
                None,
            )
            .expect("q26 segment ingest");
            if retire {
                resolver.retire_span();
            }
            if file_idx == 1 {
                assert_eq!(resolver.string_cache_registrations(), 0);
                assert_eq!(resolver.secondary_sortedness_proof_runs(), 0);
                assert_eq!(resolver.sortedness_proof_runs(), 0);
            }
        }
        assert_eq!(resolver.secondary_sortedness_proof_runs(), 0);
        assert_eq!(resolver.sortedness_proof_runs(), 0);
        assert_eq!(global_sortedness_proof_runs() - proofs_before_q26, 0);
        assert_eq!(
            extract_q26_tail_winners(heap),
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
}

/// Proves two concurrent cold workers racing on one brand-new immutable
/// dictionary execute the sortedness proof exactly once and settle the pool.
///
/// # Panics
///
/// Panics if worker threads panic, proof count differs from `1`, or pool does
/// not settle to `0`.
fn assert_concurrent_single_flight_sortedness_proof(
    onpair_cache: &Arc<DecodedOnPairCache>,
    pool: &Arc<dyn MemoryPool>,
) {
    let dict_race = make_immutable_sorted_flat_dict("race", 4096);
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let proofs_before_race = global_sortedness_proof_runs();
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let d = dict_race.clone();
            let b = Arc::clone(&barrier);
            let p = Arc::clone(pool);
            let c = Arc::clone(onpair_cache);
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
}

/// Proves open-addressed linear probing on [`ImmutableDictSortednessCache`]
/// preserves colliding keys (`A -> B -> A`) across in-flight single-flight
/// claims and concurrent warm re-lookups.
///
/// # Panics
///
/// Panics if collision probing evicts an entry or runs A's proof more than once.
fn assert_sortedness_cache_linear_probing_collision() {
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

    let cell_a_inflight = collision_cache.get_or_create_cell(&owner_a);
    assert!(cell_a_inflight.get_or_try_prove(|| Err(())).is_err());
    let cell_b = collision_cache.get_or_create_cell(&owner_b);
    assert!(!Arc::ptr_eq(&cell_a_inflight, &cell_b));
    assert_eq!(cell_b.get_or_try_prove(|| Ok::<_, ()>(false)), Ok(false));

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
                cell.get_or_try_prove(|| {
                    runs.fetch_add(1, AtomicOrdering::Relaxed);
                    Ok::<_, ()>(true)
                }) == Ok(true)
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
    assert!(Arc::ptr_eq(
        &cell_a_inflight,
        &collision_cache.get_or_create_cell(&owner_a)
    ));
    assert!(Arc::ptr_eq(
        &cell_b,
        &collision_cache.get_or_create_cell(&owner_b)
    ));
}

/// A proof that fails while a concurrent caller waits on its cell publishes
/// nothing: the waiter runs its own proof, only that success is published,
/// and the cell stays in its slot, idle and reclaimable.
#[test]
fn sortedness_proof_failure_is_retried_never_published() {
    let cache = Arc::new(ImmutableDictSortednessCache::new());
    let owner = SortednessOwnerHandle::CacheDigest([7; 32]);
    let cell = cache.get_or_create_cell(&owner);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let failing = std::thread::spawn({
        let cell = Arc::clone(&cell);
        move || {
            cell.get_or_try_prove(|| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Err("transient")
            })
        }
    });
    assert!(entered_rx.recv().is_ok());
    assert!(!cell.is_idle(), "an in-flight proof must not be reclaimable");
    let runs = Arc::new(AtomicUsize::new(0));
    let waiting = std::thread::spawn({
        let (cell, runs) = (Arc::clone(&cell), Arc::clone(&runs));
        move || {
            cell.get_or_try_prove(|| {
                runs.fetch_add(1, AtomicOrdering::Relaxed);
                Ok::<_, &str>(true)
            })
        }
    });
    assert!(release_tx.send(()).is_ok());
    assert!(matches!(failing.join(), Ok(Err("transient"))));
    assert!(
        matches!(waiting.join(), Ok(Ok(true))),
        "a waiter must retry the failed proof, never read a placeholder verdict"
    );
    assert_eq!(runs.load(AtomicOrdering::Relaxed), 1);
    assert!(cell.is_idle(), "a settled cell stays reclaimable");
    assert!(Arc::ptr_eq(&cell, &cache.get_or_create_cell(&owner)));
    assert_eq!(cell.get_or_try_prove(|| Err("unused")), Ok(true));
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
    let dict_a = make_immutable_sorted_flat_dict("alpha", 128);
    let dict_b = make_immutable_sorted_flat_dict("beta", 128);

    let q25_sort = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("search_phrase", 1)),
        SortOptions {
            descending: false,
            nulls_first: false,
        },
    )])
    .expect("q25 lex");
    let (skip, fetch) = (3_usize, 7_usize);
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

    let seg_a0 = make_str_dict_segment(&dict_a, 0, true);
    let seg_a1 = make_str_dict_segment(&dict_a, 11, false);
    let seg_b0 = make_str_dict_segment(&dict_b, 5, true);
    let seg_b1 = make_str_dict_segment(&dict_b, 23, false);
    let segments = [&seg_a0, &seg_a1, &seg_b0, &seg_b1];
    let row_ids: Vec<u64> = (0..1024_u64).collect();

    assert_q25_sorted_dict_cold_run(
        &q25_exec,
        &segments,
        &row_ids,
        &onpair_cache,
        &pool,
        skip,
        fetch,
    );
    assert_q25_sorted_dict_warm_run(
        &q25_exec,
        &segments,
        &row_ids,
        &onpair_cache,
        &pool,
        skip + fetch + 1,
    );
    assert_q25_sorted_dict_tight_pool_oom(&q25_exec, &seg_a0, &row_ids, skip + fetch + 1);
    assert_q26_zero_secondary_sortedness_proofs(fsc, vs, schema, &row_ids, &onpair_cache, &pool);
    assert_concurrent_single_flight_sortedness_proof(&onpair_cache, &pool);
    assert_sortedness_cache_linear_probing_collision();
}

/// Builds a two-column [`DecodedSegment`] backed by `ArrowFallback` slices
/// over columns `0` and `1` of `batch`.
fn make_two_col_fallback_segment(batch: &RecordBatch, offset: usize, len: usize) -> DecodedSegment {
    DecodedSegment {
        len,
        columns: vec![
            VortexColumn::ArrowFallback {
                array: Arc::clone(batch.column(0)),
                offset,
                len,
            },
            VortexColumn::ArrowFallback {
                array: Arc::clone(batch.column(1)),
                offset,
                len,
            },
        ],
    }
}

/// Runs the three primary-tie segments (`[0, 1]`, `[2, 3]` huge losers, `[4]`
/// winner) under a tight `PeakTrackingPool` and asserts zero reservation grows
/// or transient peak increases on the losing 32 KiB tie rows.
///
/// # Panics
///
/// Panics if ingestion, memory reservation bounds, or final winner rows fail.
fn assert_primary_tie_segments_borrow_without_alloc(
    exec: &VortexTopKScanExec,
    batch: &RecordBatch,
) {
    use crate::fused::test_support::PeakTrackingPool;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
    let peak_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        scratch.allocated_bytes() + 4 * 1024,
    ))));
    let tight_pool: Arc<dyn MemoryPool> = Arc::clone(&peak_pool) as Arc<dyn MemoryPool>;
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

    let (seg_init, seg_losers, seg_winner) = (
        make_two_col_fallback_segment(batch, 0, 2),
        make_two_col_fallback_segment(batch, 2, 2),
        make_two_col_fallback_segment(batch, 4, 1),
    );
    let (mut grows_after_winners, mut peak_after_winners) = (0_usize, 0_usize);
    for (step, (seg, rows)) in [
        (&seg_init, &[0_u64, 1][..]),
        (&seg_losers, &[2_u64, 3][..]),
        (&seg_winner, &[4_u64][..]),
    ]
    .into_iter()
    .enumerate()
    {
        Phase1SegmentIngestor {
            spec: &exec.spec,
            heap: &mut heap,
            heap_bytes: &mut heap_bytes,
            tracked: &mut tracked,
            resolver: &mut resolver,
            deferred: &mut DeferredDictHeads::default(),
            ctx: &mut vctx,
            cancel: None,
        }
        .ingest_segment(seg, Some(rows), 0, 0, &mut scratch, None)
        .expect("primary-tie segment ingest");
        if step == 0 {
            grows_after_winners = peak_pool.grow_calls();
            peak_after_winners = peak_pool.peak_reserved();
        } else if step == 1 {
            assert_eq!(peak_pool.grow_calls(), grows_after_winners);
            assert_eq!(peak_pool.peak_reserved(), peak_after_winners);
        }
    }
    assert!(
        heap_bytes <= 256,
        "losing 32 KiB primary-tie strings must never be allocated into heap (heap_bytes={heap_bytes})"
    );
    resolver.retire_span();
    let mut winners: Vec<u64> = heap.into_iter().map(|e| e.row_idx).collect();
    winners.sort_unstable();
    assert_eq!(winners, vec![0, 4]);
}

/// Proves that on primary-key ties in `ingest_general_segment`, secondary
/// string columns are compared by borrowing BEFORE allocating owned
/// candidate keys: huge losing tie strings never trigger candidate
/// allocation or exceed a tight `GreedyMemoryPool`.
#[tokio::test]
async fn primary_tie_borrows_secondary_string_without_allocating_losing_candidates() {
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

    assert_primary_tie_segments_borrow_without_alloc(&exec, &batch);
    drop(ctx);
}

/// Complete 5-column Q23 payload tuple `(event_time, url, p1, p2, p3)`.
type Q23WideRow = (i64, String, i64, i64, i64);

/// Builds `n_parts` deterministic wide Q23 batches (`n_per_part` rows each)
/// together with the expected Top-3 `url LIKE '%google%'` rows ordered by
/// `event_time ASC`.
///
/// # Panics
///
/// Panics if integer conversions or batch construction fail.
fn build_q23_wide_part_batches(
    n_parts: usize,
    n_per_part: usize,
) -> (SchemaRef, Vec<RecordBatch>, Vec<Q23WideRow>) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
        Field::new("p1", DataType::Int64, false),
        Field::new("p2", DataType::Int64, false),
        Field::new("p3", DataType::Int64, false),
    ]));
    let mut part_batches: Vec<RecordBatch> = Vec::with_capacity(n_parts);
    let mut expected_google_rows: Vec<Q23WideRow> = Vec::new();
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
    (schema, part_batches, expected_google_rows)
}

/// Verifies that the fused Q23 [`VortexTopKScanExec`] pushes only `url` as a
/// Phase-1 predicate column and projects only `[event_time, row_index]` with
/// zero deferred payload columns.
///
/// # Panics
///
/// Panics if [`VortexTopKScanExec`] is absent, stream opening fails, or
/// projected/predicate columns mismatch.
async fn assert_q23_phase1_projection_and_predicate(
    fused: &Arc<dyn ExecutionPlan>,
    task_ctx: &Arc<TaskContext>,
) {
    let topk = find_top_k_exec(fused).expect("wide Q23 must fuse into VortexTopKScanExec");
    let pred_cols: Vec<String> = topk
        .spec
        .phase1_source
        .predicate()
        .map(|p| {
            let mut cols: Vec<String> = datafusion::physical_expr::utils::collect_columns(p)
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
    let store = task_ctx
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

/// Extracts complete 5-column [`Q23WideRow`] tuples from `combined`.
///
/// # Panics
///
/// Panics if column types do not match `(Int64, Utf8, Int64, Int64, Int64)`.
fn extract_q23_wide_rows(combined: &RecordBatch) -> Vec<Q23WideRow> {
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
    (0..combined.num_rows())
        .map(|r| {
            (
                et.value(r),
                url_col.value(r).to_owned(),
                p1_col.value(r),
                p2_col.value(r),
                p3_col.value(r),
            )
        })
        .collect()
}

/// Builds the single-column `event_time` [`VortexTopKScanExec`] and matching
/// `total_n`-row primitive [`DecodedSegment`] for prepared tile verification.
///
/// # Panics
///
/// Panics if `total_n` overflows `i64` or [`VortexTopKScanExec::try_new`] fails.
fn build_q23_prepared_exec_and_segment(
    fsc: FileScanConfig,
    vs: VortexSource,
    schema: SchemaRef,
    total_n: usize,
) -> (VortexTopKScanExec, DecodedSegment) {
    let total_n_i64 = i64::try_from(total_n).expect("total_n fits in i64");
    let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("event_time", 0)),
        SortOptions {
            descending: false,
            nulls_first: false,
        },
    )])
    .expect("lex");
    let exec =
        VortexTopKScanExec::try_new(sort_exprs, 0, 3, fsc, vs, schema, None).expect("try_new");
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
    (exec, seg)
}

/// Proves prepared `EventTime` segment ingestion consumes exact
/// `PreparedPrimitive<i64>` tiles with zero string-dictionary or verdict
/// registrations and produces exact Top-3 keys.
///
/// # Panics
///
/// Panics if ingestion, counter assertions, or Top-3 key parity fail.
fn assert_q23_prepared_event_time_ingestion(
    fsc: FileScanConfig,
    vs: VortexSource,
    schema: SchemaRef,
    total_n: usize,
) {
    let total_n_i64 = i64::try_from(total_n).expect("total_n fits in i64");
    let (exec, seg) = build_q23_prepared_exec_and_segment(fsc, vs, schema, total_n);
    let mut vctx = exec
        .spec
        .phase1_source
        .vortex_session()
        .create_execution_ctx();
    let row_indices: Vec<u64> = (0..total_n as u64).collect();
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(4 * 1024 * 1024),
    );
    let mut tracked = FusedReservation::new("q23_prepared_test", &pool);
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(4);
    let mut heap_bytes = 0usize;
    let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
    let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "q23_prepared_dict");
    let mut primary_tile_scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
    let prepared_counter = datafusion::physical_plan::metrics::Count::new();
    Phase1SegmentIngestor {
        spec: &exec.spec,
        heap: &mut heap,
        heap_bytes: &mut heap_bytes,
        tracked: &mut tracked,
        resolver: &mut resolver,
        deferred: &mut DeferredDictHeads::default(),
        ctx: &mut vctx,
        cancel: None,
    }
    .ingest_segment(
        &seg,
        Some(&row_indices),
        0,
        0,
        &mut primary_tile_scratch,
        Some(&prepared_counter),
    )
    .expect("prepared EventTime ingestion");
    resolver.retire_span();
    assert_eq!(resolver.string_cache_registrations(), 0);
    assert_eq!(resolver.verdict_entries(), 0);
    assert_eq!(prepared_counter.value(), total_n.div_ceil(FL_CHUNK_SIZE));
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

/// Class B + Class C proof for wide Q23-style `SELECT * ORDER BY event_time LIMIT 3`:
/// proves `PreparedPrimitive<i64>` tiles are consumed on compressed `EventTime`,
/// `topk_payload_rows_gathered <= 3`, and output is identical across `W = 1, 2, 4`.
#[tokio::test]
async fn q23_wide_prepared_event_time_tiles_and_bounded_payload_gather() {
    let _work_diag = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let n_per_part = 1024_usize;
    let n_parts = 4_usize;
    let total_n = n_per_part * n_parts;
    let (schema, part_batches, expected_google_rows) =
        build_q23_wide_part_batches(n_parts, n_per_part);

    // 4 separate Vortex files so W = 1, 2, 4 genuinely spawns multiple workers.
    let (ctx, fsc, vs, _) = setup_vortex_scan_fixture(&part_batches, None).await;
    let sql = "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time ASC LIMIT 3";

    let mut baseline_rows: Option<Vec<Q23WideRow>> = None;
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
            assert_q23_phase1_projection_and_predicate(&fused, &width_task_ctx).await;
        }
        let batches = collect(Arc::clone(&fused), width_task_ctx)
            .await
            .expect("collect");
        let combined = concat_batches(&schema, &batches).expect("concat");
        let got_rows = extract_q23_wide_rows(&combined);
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

    assert_q23_prepared_event_time_ingestion(fsc, vs, schema, total_n);
}

/// Wide Q23 (`SELECT *`) lifts its `LIKE` out of the Phase 1 scan while
/// late-gathering winners: the lifted scan projects `[event_time, url,
/// row_index]`, each file delivers every row as raw Vortex batches whose
/// trailing field holds file-relative positions, and the duplicated file
/// yields every winner twice with its exact payload, as DataFusion does.
///
/// # Errors
///
/// Returns an error if opening, decoding or collecting a scan fails.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn q23_late_gather_lifts_like_with_raw_positions_and_duplicate_winners()
-> Result<(), Box<dyn std::error::Error>> {
    use vortex::array::arrays::struct_::StructArrayExt as _;
    let (schema, parts, google) = build_q23_wide_part_batches(1, 512);
    let files = [parts[0].clone(), parts[0].clone()];
    let (ctx, _, _, _) = setup_vortex_scan_fixture(&files, None).await;
    let pool = Arc::clone(&ctx.runtime_env().memory_pool);
    let sql = "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time LIMIT 4";
    let (reference, fused) = reference_and_fused_plans(&ctx, sql).await;
    let exec = find_top_k(&fused).ok_or("Q23 admits VortexTopKScanExec")?;
    assert!(exec.spec.direct_emit_map.is_none(), "Q23 late-gathers winners");
    let lift = lift_phase1_row_filter(&exec.spec, &CancellationToken::new(), &pool);
    let (source, config, _) = lift.ok_or("late-gather LIKE lifts")?;
    let (source, config) = (&source, &config);
    let fields = config.projected_schema()?;
    let names: Vec<_> = fields.fields().iter().map(|f| f.name().as_str()).collect();
    assert_eq!(names, ["event_time", "url", ROW_INDEX_COL_NAME]);
    let row_col = names.len() - 1;
    let store = ctx
        .task_ctx()
        .runtime_env()
        .object_store(&config.object_store_url)?;
    let mut exec_ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    for file in config.file_groups.iter().flat_map(|g| g.files().iter()) {
        let mut stream = source
            .open_scan_batches(Arc::clone(&store), config, 0, file.clone())?
            .await?;
        let mut seen = 0_usize;
        while let Some(batch) = stream.next().await {
            let vortex_datafusion::VortexScanBatch::Vortex(chunk) = batch? else {
                panic!("late-gather scan must stay raw");
            };
            let rows = chunk
                .execute::<vortex::array::arrays::StructArray>(&mut exec_ctx)?
                .unmasked_field(row_col)
                .clone()
                .execute::<PrimitiveArray>(&mut exec_ctx)?;
            assert!(rows.as_slice::<u64>().iter().all(|&pos| pos < 512));
            seen += rows.len();
        }
        assert_eq!(seen, 512, "the lifted LIKE leaves every row to the row filter");
    }
    let got = collect(fused, ctx.task_ctx()).await?;
    let want = collect(reference, ctx.task_ctx()).await?;
    let got = concat_batches(&schema, &got)?;
    assert_eq!(got, concat_batches(&schema, &want)?);
    let rows = extract_q23_wide_rows(&got);
    assert_eq!(rows, [&google[0], &google[0], &google[1], &google[1]].map(Clone::clone));
    Ok(())
}

/// Finds the underlying `(FileScanConfig, VortexSource)` inside a DataFusion plan.
fn find_q23_vortex_scan(plan: &Arc<dyn ExecutionPlan>) -> Option<(FileScanConfig, VortexSource)> {
    if let Some(dse) = (plan.as_ref() as &dyn std::any::Any).downcast_ref::<DataSourceExec>()
        && let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>()
        && let Some(vs) = fsc.file_source().downcast_ref::<VortexSource>()
    {
        return Some((fsc.clone(), vs.clone()));
    }
    for child in plan.children() {
        if let Some(found) = find_q23_vortex_scan(child) {
            return Some(found);
        }
    }
    None
}

/// Proves the specialized Q23 late-materialization branch settles the standard
/// DataFusion `output_rows` counter exactly once for a predicated single-sort
/// deferred-payload query with a nonzero `OFFSET`, including when optional
/// diagnostics are disabled, and reports zero for empty results.
///
/// # Panics
///
/// Panics if fixture setup fails or standard `output_rows` disagrees with the
/// independently collected batch row count.
#[tokio::test]
async fn q23_late_mat_settles_standard_output_rows_with_offset_and_diagnostics_off()
-> Result<(), Box<dyn std::error::Error>> {
    use datafusion::physical_expr::expressions::Column;
    use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from_iter_values((1..=256_i64).rev())),
            Arc::new(StringArray::from_iter_values(
                (1..=256_i64).map(|i| format!("payload-row-{i}")),
            )),
        ],
    )?;
    let files = [batch.clone(), batch];
    let (ctx, _, _, _) = setup_vortex_scan_fixture(&files, None).await;

    let build_q23_exec = |where_clause: &str| {
        let ctx = ctx.clone();
        let sql = format!("SELECT * FROM t WHERE {where_clause}");
        async move {
            let scan_plan = ctx.sql(&sql).await?.create_physical_plan().await?;
            let (fsc, vs) = find_q23_vortex_scan(&scan_plan)
                .ok_or("predicated scan must contain VortexSource")?;
            let scan_schema = fsc.projected_schema()?;
            let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
                Arc::new(Column::new("event_time", 0)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            )])
            .ok_or("sort ordering")?;
            let exec = Arc::new(
                VortexTopKScanExec::try_new(sort_exprs, 1, 2, fsc, vs, scan_schema, None)
                    .ok_or("Q23 VortexTopKScanExec must construct")?,
            );
            Ok::<_, Box<dyn std::error::Error>>(exec)
        }
    };

    // Nonzero OFFSET (skip=1, fetch=2) with nonempty winners selecting the
    // specialized single-sort deferred-payload Q23 branch (`resolve_q23_payload_plan`).
    let exec = build_q23_exec("event_time > 10").await?;
    assert!(
        exec.spec.direct_emit_map.is_none(),
        "Q23 query must use deferred payload late materialization"
    );
    assert!(
        super::resolve_q23_payload_plan(&exec.spec).is_some(),
        "Q23 offset query must select the specialized single-sort deferred-payload Q23 branch"
    );
    let plan: Arc<dyn ExecutionPlan> = Arc::clone(&exec) as Arc<dyn ExecutionPlan>;
    let batches = collect(plan, ctx.task_ctx()).await?;
    let actual_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(actual_rows, 2, "expected 2 winners after OFFSET 1 LIMIT 2");
    let metrics = exec.metrics_set().clone_inner();
    let reported_output_rows = metrics
        .output_rows()
        .expect("VortexTopKScanExec must always settle standard output_rows");
    assert_eq!(
        reported_output_rows, actual_rows,
        "Q23 late-mat must report exact output_rows matching collected batches"
    );
    // Confirm the exact `MetricValue::OutputRows` entry Oracle's
    // `fold_scan_metrics` folds into `OracleQueryScanStats::physical_rows_scanned`.
    let folded_output_rows: usize = metrics
        .iter()
        .filter_map(|m| match m.value() {
            datafusion::physical_plan::metrics::MetricValue::OutputRows(count) => {
                Some(count.value())
            }
            _ => None,
        })
        .sum();
    assert_eq!(
        folded_output_rows, actual_rows,
        "Oracle fold_scan_metrics OutputRows observation must match collected winners"
    );

    // Zero-result control on the same specialized Q23 branch reports 0 output_rows.
    let empty_exec = build_q23_exec("event_time < 0").await?;
    assert!(super::resolve_q23_payload_plan(&empty_exec.spec).is_some());
    let empty_plan: Arc<dyn ExecutionPlan> = Arc::clone(&empty_exec) as Arc<dyn ExecutionPlan>;
    let empty_batches = collect(empty_plan, ctx.task_ctx()).await?;
    let empty_rows: usize = empty_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(empty_rows, 0);
    assert_eq!(
        empty_exec.metrics_set().clone_inner().output_rows(),
        Some(0)
    );
    Ok(())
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

/// Raw per-row inputs of one synthetic file segment for unsorted dictionary
/// threshold verdict-cache parity testing.
struct DictVerdictFileRows {
    /// Dictionary code of each row.
    codes: Vec<u32>,
    /// `false` where the row's code is SQL `NULL`.
    valid: Vec<bool>,
    /// Secondary sort key of each row.
    ks: Vec<i64>,
}

/// Builds per-file non-lexical dictionaries (shuffled, reverse-lexical,
/// differently shuffled), each ending with a `NULL` entry and an empty string.
fn build_unsorted_dict_verdict_dicts(dict_len: usize, files: u32) -> Vec<Vec<Option<String>>> {
    let base: Vec<String> = (0..dict_len)
        .map(|j| format!("w{:05}", (j * 7919 + 17) % 100_003))
        .collect();
    let mut dicts = Vec::with_capacity(files as usize);
    for f in 0..files {
        let mut vals: Vec<String> = base.clone();
        match f {
            0 => {}
            1 => vals.sort_by(|a, b| b.cmp(a)),
            _ => {
                vals = (0..dict_len)
                    .map(|j| base[(j * 31 + 7) % dict_len].clone())
                    .collect();
            }
        }
        let mut d: Vec<Option<String>> = vals.into_iter().map(Some).collect();
        d.push(None);
        d.push(Some(String::new()));
        dicts.push(d);
    }
    dicts
}

/// Generates synthetic per-file rows with ~1% `NULL` codes, ~1% `NULL`
/// dictionary values, and late lexical min/max winners injected at the end of
/// the last file.
///
/// # Panics
///
/// Panics if dictionaries have no non-empty values or indices overflow `u32`/`i64`.
fn build_unsorted_dict_verdict_files(
    dicts: &[Vec<Option<String>>],
    dict_len: usize,
    rows_per_file: usize,
) -> Vec<DictVerdictFileRows> {
    let null_dict_code = dict_len;
    let file_count = dicts.len();
    let mut files = Vec::with_capacity(file_count);
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for (f, dict) in dicts.iter().enumerate() {
        let nn = || {
            dict.iter()
                .enumerate()
                .filter_map(|(i, v)| v.as_ref().map(|s| (i, s)))
        };
        let min_code = nn()
            .filter(|(_, s)| !s.is_empty())
            .min_by_key(|(_, s)| (*s).clone())
            .map(|(i, _)| i)
            .expect("min");
        let max_code = nn()
            .max_by_key(|(_, s)| (*s).clone())
            .map(|(i, _)| i)
            .expect("max");
        let mut rows = DictVerdictFileRows {
            codes: Vec::with_capacity(rows_per_file),
            valid: Vec::with_capacity(rows_per_file),
            ks: Vec::with_capacity(rows_per_file),
        };
        for i in 0..rows_per_file {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let x = (state >> 33) as usize;
            let mut valid = !x.is_multiple_of(100);
            let mut code = if x.is_multiple_of(101) {
                null_dict_code
            } else {
                x % dict_len
            };
            if f + 1 == file_count && i >= rows_per_file - 4 {
                valid = true;
                code = if i % 2 == 0 { min_code } else { max_code };
            }
            rows.codes.push(u32::try_from(code).expect("code"));
            rows.valid.push(valid);
            rows.ks.push(i64::try_from(i % 7).expect("k"));
        }
        files.push(rows);
    }
    files
}

/// Builds a two-column [`DecodedSegment`] (`search_phrase` dict + `k` primitive)
/// for one synthetic file in the dictionary verdict-cache test.
fn build_dict_verdict_segment(
    dict: &[Option<String>],
    rows: &DictVerdictFileRows,
) -> DecodedSegment {
    let n = rows.codes.len();
    let values =
        VarBinViewArray::from_iter_nullable_str(dict.iter().map(Option::as_deref)).into_array();
    DecodedSegment {
        len: n,
        columns: vec![
            VortexColumn::Dict {
                codes: DictCodes::Primitive(PrimitiveArray::from_iter(rows.codes.iter().copied())),
                codes_validity: Mask::from_iter(rows.valid.iter().copied()),
                values,
                compacted: None,
                offset: 0,
                len: n,
            },
            VortexColumn::Primitive {
                array: PrimitiveArray::from_iter(rows.ks.iter().copied()),
                validity: Mask::new_true(n),
                offset: 0,
                len: n,
            },
        ],
    }
}

/// Computes the exact sorted `(file_idx, row_idx)` Top-`k` reference set for
/// `files` under primary sort options `opts` without using the code under test.
///
/// # Panics
///
/// Panics if file index overflows `u32`.
fn compute_dict_verdict_reference_top_k(
    dicts: &[Vec<Option<String>>],
    files: &[DictVerdictFileRows],
    opts: SortOptions,
    k: usize,
) -> Vec<(u32, u64)> {
    let total_rows: usize = files.iter().map(|r| r.ks.len()).sum();
    let mut all: Vec<RefRow<'_>> = Vec::with_capacity(total_rows);
    for (f, rows) in files.iter().enumerate() {
        let file_idx = u32::try_from(f).expect("file index");
        for (i, &secondary) in rows.ks.iter().enumerate() {
            let val = if rows.valid[i] {
                dicts[f][rows.codes[i] as usize]
                    .as_deref()
                    .map(str::as_bytes)
            } else {
                None
            };
            all.push((val, secondary, (file_idx, i as u64)));
        }
    }
    all.sort_by(|a, b| reference_cmp(a, b, opts));
    let mut expected: Vec<(u32, u64)> = all.iter().take(k).map(|r| r.2).collect();
    expected.sort_unstable();
    expected
}

/// Builds a two-column [`VortexTopKScanExec`] (`ORDER BY search_phrase [opts],
/// k ASC LIMIT k`) for unsorted dictionary verdict-cache parity checks.
///
/// # Panics
///
/// Panics if [`VortexTopKScanExec::try_new`] fails.
fn build_dict_verdict_exec(
    fsc: &FileScanConfig,
    vs: &VortexSource,
    schema: &SchemaRef,
    opts: SortOptions,
    k: usize,
) -> VortexTopKScanExec {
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
    VortexTopKScanExec::try_new(
        sort_exprs,
        0,
        k,
        fsc.clone(),
        vs.clone(),
        Arc::clone(schema),
        None,
    )
    .expect("try_new")
}

/// Verifies exact Top-`k` parity, >=80% O(1) verdict-cache rejections, bounded
/// heap byte usage, and zero memory-pool retention for one `SortOptions`
/// combination over unsorted multi-file string dictionaries.
///
/// # Panics
///
/// Panics if ingestion, Top-K parity, rejection threshold, heap byte cap, or
/// pool settlement fail.
fn assert_dict_verdict_order_parity(
    fsc: &FileScanConfig,
    vs: &VortexSource,
    schema: &SchemaRef,
    dicts: &[Vec<Option<String>>],
    files: &[DictVerdictFileRows],
    opts: SortOptions,
    k: usize,
) {
    use crate::fused::test_support::PeakTrackingPool;
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let exec = build_dict_verdict_exec(fsc, vs, schema, opts, k);
    let peak_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let pool: Arc<dyn MemoryPool> = Arc::clone(&peak_pool) as Arc<dyn MemoryPool>;
    let mut tracked = FusedReservation::new("dict_verdict_test", &pool);
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(k + 1);
    let mut heap_bytes = 0usize;
    let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
    let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "dict_verdict_test");
    let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
    let mut vctx = exec
        .spec
        .phase1_source
        .vortex_session()
        .create_execution_ctx();

    for (f, rows) in files.iter().enumerate() {
        let seg = build_dict_verdict_segment(&dicts[f], rows);
        Phase1SegmentIngestor {
            spec: &exec.spec,
            heap: &mut heap,
            heap_bytes: &mut heap_bytes,
            tracked: &mut tracked,
            resolver: &mut resolver,
            deferred: &mut DeferredDictHeads::default(),
            ctx: &mut vctx,
            cancel: None,
        }
        .ingest_segment(
            &seg,
            None,
            u32::try_from(f).expect("file index"),
            0,
            &mut scratch,
            None,
        )
        .expect("dict string ingestion");
        resolver.retire_span();
    }
    let rejections = resolver.verdict_cache_rejections();
    let total_rows: usize = files.iter().map(|r| r.ks.len()).sum();
    let mut got: Vec<(u32, u64)> = heap.iter().map(|e| (e.file_idx, e.row_idx)).collect();
    got.sort_unstable();
    let expected = compute_dict_verdict_reference_top_k(dicts, files, opts, k);
    assert_eq!(
        got, expected,
        "desc={} nf={}",
        opts.descending, opts.nulls_first
    );
    assert!(
        rejections >= total_rows * 8 / 10,
        "desc={} nf={}: only {rejections}/{total_rows} rows hit O(1) cached rejection",
        opts.descending,
        opts.nulls_first
    );
    assert!(heap_bytes <= k * 64, "heap_bytes={heap_bytes}");
    drop(heap);
    drop(resolver);
    drop(tracked);
    assert_eq!(pool.reserved(), 0, "success must settle the pool");
}

/// Proves tight-pool OOM on unsorted dictionary verdict-cache ingestion returns
/// `ResourcesExhausted` and settles `reserved()` to `0`, and verifies graceful
/// verdict-table admission fallback and generation-wrap clearing.
///
/// # Panics
///
/// Panics if OOM refusal, admission fallback, generation wrap, or pool
/// settlement fail.
fn assert_dict_verdict_oom_fallback_and_gen_wrap(
    fsc: &FileScanConfig,
    vs: &VortexSource,
    schema: &SchemaRef,
    seg: &DecodedSegment,
    k: usize,
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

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
        k,
        fsc.clone(),
        vs.clone(),
        Arc::clone(schema),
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
        let res = Phase1SegmentIngestor {
            spec: &exec.spec,
            heap: &mut heap,
            heap_bytes: &mut heap_bytes,
            tracked: &mut tracked,
            resolver: &mut resolver,
            deferred: &mut DeferredDictHeads::default(),
            ctx: &mut vctx,
            cancel: None,
        }
        .ingest_segment(seg, None, 0, 0, &mut scratch, None);
        assert!(
            matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
            "{res:?}"
        );
    }
    assert_eq!(tight.reserved(), 0, "OOM must settle the pool");

    let mut cache = DictThresholdVerdictCache::new(&tight, "dict_verdict_fallback");
    let values = VarBinViewArray::from_iter_str(["a", "b"]).into_array();
    let small: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4));
    let mut starved = DictThresholdVerdictCache::new(&small, "dict_verdict_starved");
    assert!(starved.entry_index(&values).is_err());
    assert_eq!(small.reserved(), 0);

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

/// Verifies one malformed dictionary-code case fails with an `"out of range"`
/// execution error rather than treating the code as SQL `NULL`.
///
/// # Panics
///
/// Panics if ingestion succeeds or returns a different error kind.
fn assert_one_malformed_dict_code_case(
    oob_exec: &VortexTopKScanExec,
    oob_pool: &Arc<dyn MemoryPool>,
    oob_values: &VortexArrayRef,
    label: &str,
    raw_codes: Vec<u32>,
    compacted: Option<Vec<u32>>,
) {
    let n = raw_codes.len();
    let compacted = compacted.map(
        |remap| crate::vortex_engine::dict_eval::CompactedDict {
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
    let mut tracked = FusedReservation::new("dict_verdict_oob", oob_pool);
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::new();
    let mut heap_bytes = 0usize;
    let shared_dicts = Arc::new(SharedProbeDictCache::new(oob_pool, None, None));
    let mut resolver = SpanProbeDictResolver::new(shared_dicts, oob_pool, "dict_verdict_oob");
    let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
    let mut vctx = oob_exec
        .spec
        .phase1_source
        .vortex_session()
        .create_execution_ctx();
    let res = Phase1SegmentIngestor {
        spec: &oob_exec.spec,
        heap: &mut heap,
        heap_bytes: &mut heap_bytes,
        tracked: &mut tracked,
        resolver: &mut resolver,
        deferred: &mut DeferredDictHeads::default(),
        ctx: &mut vctx,
        cancel: None,
    }
    .ingest_segment(&seg, None, 0, 0, &mut scratch, None);
    assert!(
        matches!(&res, Err(DataFusionError::Execution(m)) if m.contains("out of range")),
        "{label}: {res:?}"
    );
}

/// Proves out-of-range dictionary codes (uncompacted, raw beyond remap, and
/// remapped beyond dictionary) return execution errors rather than SQL `NULL`,
/// and settle the memory pool to `0`.
///
/// # Panics
///
/// Panics if malformed-code error reporting or memory pool settlement fails.
fn assert_dict_verdict_malformed_codes_error(
    fsc: &FileScanConfig,
    vs: &VortexSource,
    schema: &SchemaRef,
    k: usize,
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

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
        k,
        fsc.clone(),
        vs.clone(),
        Arc::clone(schema),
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
        assert_one_malformed_dict_code_case(
            &oob_exec,
            &oob_pool,
            &oob_values,
            label,
            raw_codes,
            compacted,
        );
    }
    assert_eq!(
        oob_pool.reserved(),
        0,
        "malformed-code errors must settle the pool"
    );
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
    const DICT_LEN: usize = 2_000;
    const ROWS_PER_FILE: usize = 30_000;
    const FILES: u32 = 3;
    const K: usize = 10;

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

    let dicts = build_unsorted_dict_verdict_dicts(DICT_LEN, FILES);
    let files = build_unsorted_dict_verdict_files(&dicts, DICT_LEN, ROWS_PER_FILE);

    for descending in [false, true] {
        for nulls_first in [false, true] {
            let opts = SortOptions {
                descending,
                nulls_first,
            };
            assert_dict_verdict_order_parity(&fsc, &vs, &schema, &dicts, &files, opts, K);
        }
    }

    let first_seg = build_dict_verdict_segment(&dicts[0], &files[0]);
    assert_dict_verdict_oom_fallback_and_gen_wrap(&fsc, &vs, &schema, &first_seg, K);
    assert_dict_verdict_malformed_codes_error(&fsc, &vs, &schema, K);
}

include!("native_dictionary.rs");
