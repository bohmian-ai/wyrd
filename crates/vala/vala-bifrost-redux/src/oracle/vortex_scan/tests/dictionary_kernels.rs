/// Serializes `batches` into a sealed front-coded dictionary Vortex file using
/// the requested row-block and dictionary layout parameters.
///
/// # Panics
///
/// Panics if Arrow-to-Vortex conversion, sealing, or writer completion fails.
async fn write_dict_kernel_vortex_file(
    vx_session: &VortexSession,
    schema: &Arc<Schema>,
    batches: &[RecordBatch],
    block_rows: usize,
    max_dict_len: usize,
    max_dict_rows: usize,
    label: &str,
) -> Bytes {
    let storage = storage_schema(schema);
    let strategy = WriteStrategyBuilder::from_session(vx_session)
        .with_row_block_size(block_rows)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(block_rows)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: u32::try_from(max_dict_len).expect("max_dict_len fits u32"),
            },
            probe_len: max_dict_len,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(max_dict_rows),
            sort_values: true,
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(vx_session)
                .with_compact()
                .exclude_zstd(),
        )
        .build();
    let mut dtype_opt = None;
    let mut v_batches = Vec::with_capacity(batches.len());
    for batch in batches {
        let arr = vx_session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &storage)
            .expect("arrow to vortex");
        if dtype_opt.is_none() {
            dtype_opt = Some(arr.dtype().clone());
        }
        v_batches.push(arr);
    }
    let mut sink = Vec::new();
    let mut writer = vx_session
        .write_options()
        .include_nested_statistics()
        .with_strategy(strategy)
        .writer(&mut sink, dtype_opt.expect("dtype"));
    for arr in v_batches {
        writer.push(arr).await.expect("push batch");
    }
    let seal = crate::vortex::VortexSeal::new(schema, label.to_owned(), *FIXTURE_TENANT, None);
    let _ = writer
        .finish_with_metadata(seal.segments().expect("seal segments"))
        .await
        .expect("finish");
    Bytes::from(sink)
}

/// Runs `sql` against both the reference DataFusion [`datafusion::prelude::SessionContext`]
/// and the fused Vortex warehouse path, asserting exact pretty-printed parity
/// and zero residual query-pool reservation.
///
/// # Panics
///
/// Panics if either query fails, formatted outputs differ, or `pool.reserved() != 0`.
async fn assert_dict_kernel_sql_parity(
    warehouse: &Arc<BifrostIcebergStorage>,
    ref_ctx: &datafusion::prelude::SessionContext,
    schema: &Arc<Schema>,
    path_str: &str,
    file_len: usize,
    sql: &str,
    context: &str,
) {
    let expected = ref_ctx
        .sql(sql)
        .await
        .expect("ref sql")
        .collect()
        .await
        .expect("ref collect");
    let expected_str = arrow::util::pretty::pretty_format_batches(&expected)
        .expect("format expected")
        .to_string();

    let q_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
    let actual = run_front_coded_test_sql(
        Arc::clone(warehouse),
        Arc::clone(schema),
        path_str.to_owned(),
        file_len,
        sql.to_owned(),
        Arc::clone(&q_pool),
    )
    .await;
    let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
        .expect("format actual")
        .to_string();
    assert_eq!(
        actual_str, expected_str,
        "{context}: must match DataFusion SQL exactly"
    );
    assert_eq!(
        q_pool.reserved(),
        0,
        "{context}: must settle pool.reserved() == 0"
    );
}

/// Forks `vx_session` with a fresh [`VortexAttemptContext`] bound to a
/// [`RecordingMemoryPool`] of `limit_bytes` capacity.
fn make_bound_attempt_session(
    vx_session: &VortexSession,
    limit_bytes: usize,
) -> (Arc<RecordingMemoryPool>, VortexSession) {
    let pool = RecordingMemoryPool::new(limit_bytes);
    let attempt = VortexAttemptContext::new();
    attempt.bind(
        None,
        Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
    );
    let session = vx_session.fork().with_some(VortexAttemptSession(attempt));
    (pool, session)
}

/// Tags both view and data buffers of a front-coded `VarBinViewArray` with
/// `seg_id` and `path_str` for direct [`FrontCodedDictCache`] length tests.
///
/// # Panics
///
/// Panics if executing `arr` into a `VarBinViewArray` or extracting validity fails.
fn tag_front_coded_varbinview(
    arr: vortex::array::ArrayRef,
    seg_id: SegmentIdentity,
    path_str: &str,
    ctx: &mut vortex::array::ExecutionCtx,
) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    let vbv = arr.execute::<VarBinViewArray>(ctx).expect("encoded vbv");
    let path_hash = path_hash_of(path_str);
    let tagged_views =
        SegmentExternalOwner::tag_buffer(vbv.views_handle().to_host_sync(), seg_id, path_hash);
    let tagged_data: Arc<[BufferHandle]> = vbv
        .data_buffers()
        .iter()
        .map(|h| {
            BufferHandle::new_host(SegmentExternalOwner::tag_buffer(
                h.to_host_sync(),
                seg_id,
                path_hash,
            ))
        })
        .collect();
    VarBinViewArray::new_handle(
        BufferHandle::new_host(tagged_views),
        tagged_data,
        vbv.dtype().clone(),
        vbv.validity().expect("validity").clone(),
    )
    .into_array()
}

/// Builds 256-entry ASCII and multi-byte UTF-8 front-coded dictionary test
/// fixtures containing long shared prefixes, empty strings, and `NULL`s.
fn build_front_coded_length_entries(
    long_ascii_prefix: &str,
    long_utf8_prefix: &str,
) -> (Vec<Option<String>>, Vec<Option<String>>) {
    let mut ascii_entries: Vec<Option<String>> = Vec::with_capacity(256);
    let mut utf8_entries: Vec<Option<String>> = Vec::with_capacity(256);
    for i in 0..256_usize {
        let ascii_val = match i {
            0 => Some(String::new()),
            33 | 127 | 200 => None,
            _ => Some(format!("{long_ascii_prefix}page-{i:04}/item-{}", i % 17)),
        };
        let utf8_val = match i {
            0 => Some(String::new()),
            17 | 64 | 199 => None,
            k if k.is_multiple_of(5) => Some(format!("{long_utf8_prefix}🚀-launch-{k:04}")),
            k if k.is_multiple_of(3) => Some(format!("{long_utf8_prefix}日本語-{k:04}")),
            k => Some(format!("{long_utf8_prefix}café-{k:04}")),
        };
        ascii_entries.push(ascii_val);
        utf8_entries.push(utf8_val);
    }
    (ascii_entries, utf8_entries)
}

/// Asserts that `lens` matches every slot's validity, byte length, character
/// length, emptiness metadata, and ASCII zero-copy invariant against `expected`.
///
/// # Panics
///
/// Panics if any slot validity, byte length, char length, or ASCII flag mismatches.
fn assert_cached_front_coded_lengths_match(
    lens: &CachedFrontCodedLengths,
    expected: &[Option<&str>],
    expect_ascii: bool,
    label: &str,
) {
    assert_eq!(
        lens.is_ascii(),
        expect_ascii,
        "{label}: unexpected ASCII classification"
    );
    if expect_ascii {
        assert!(
            Arc::ptr_eq(lens.byte_lengths(), lens.char_lengths()),
            "{label}: ASCII char_lengths must share byte_lengths Arc zero-copy"
        );
    }
    assert_eq!(lens.empty_code(), Some(0));
    assert_eq!(lens.empty_count(), 1);
    let validity = lens.validity().expect("nullable lengths mask");
    for (idx, exp) in expected.iter().enumerate() {
        match exp {
            None => {
                assert!(!validity.value(idx), "{label} slot {idx} must be NULL");
                assert_eq!(lens.byte_lengths()[idx], 0);
                assert_eq!(lens.char_lengths()[idx], 0);
            }
            Some(s) => {
                assert!(validity.value(idx), "{label} slot {idx} must be valid");
                assert_eq!(lens.byte_lengths()[idx] as usize, s.len());
                assert_eq!(lens.char_lengths()[idx] as usize, s.chars().count());
            }
        }
    }
}

/// Verifies concurrent async warm hits reuse `utf8_lens` with zero extra
/// decodes and `SharedDictEvalRegistry` consumes cached lengths zero-copy.
///
/// # Panics
///
/// Panics if extra decodes occur, `Arc`s diverge, or registry pool leaks.
async fn verify_front_coded_lengths_warm_and_registry(
    cache: &Arc<FrontCodedDictCache>,
    session: &VortexSession,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    tagged_utf8: &vortex::array::ArrayRef,
    decoded_utf8: &vortex::array::ArrayRef,
    utf8_lens: &CachedFrontCodedLengths,
    decodes_after: u64,
) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    use crate::oracle::vortex_engine::dict_eval::SharedDictEvalRegistry;

    let (r1, r2) = tokio::join!(
        cache.decode_front_coded_async(tagged_utf8.clone(), session),
        cache.decode_front_coded_async(tagged_utf8.clone(), session),
    );
    let r1 = r1.expect("async warm hit 1");
    let r2 = r2.expect("async warm hit 2");
    assert_eq!(
        FRONT_CODED_LENGTHS_DECODE_CALLS.load(std::sync::atomic::Ordering::Relaxed),
        decodes_after,
        "warm async length-only calls must reuse cached lengths with 0 re-decodes"
    );
    assert!(Arc::ptr_eq(
        extract_front_coded_lengths(&r1)
            .expect("r1 lengths")
            .byte_lengths(),
        utf8_lens.byte_lengths(),
    ));
    assert!(Arc::ptr_eq(
        extract_front_coded_lengths(&r2)
            .expect("r2 lengths")
            .byte_lengths(),
        utf8_lens.byte_lengths(),
    ));

    let eval_pool: Arc<dyn MemoryPool> = RecordingMemoryPool::new(16 * 1024 * 1024);
    let shared_eval = SharedDictEvalRegistry::new(&eval_pool);
    let reg_bytes = shared_eval
        .get_or_compute_byte_lengths(decoded_utf8, exec_ctx)
        .expect("registry byte_lengths")
        .expect("some byte_lengths");
    let reg_chars = shared_eval
        .get_or_compute_char_lengths(decoded_utf8, exec_ctx)
        .expect("registry char_lengths")
        .expect("some char_lengths");
    assert!(Arc::ptr_eq(reg_bytes.lengths(), utf8_lens.byte_lengths()));
    assert!(Arc::ptr_eq(reg_chars.lengths(), utf8_lens.char_lengths()));

    drop(reg_bytes);
    drop(reg_chars);
    drop(shared_eval);
    assert_eq!(
        eval_pool.reserved(),
        0,
        "SharedDictEvalRegistry pool must settle to 0"
    );
}

/// Verifies a tiny query pool refuses front-coded length allocation before
/// expanding any `FlatDict` or leaking pool bytes.
///
/// Shared map of `(object, segment_id)` to `(start, end)` dictionary slice bounds.
type SharedDictSliceMap = Arc<RwLock<HashMap<(ObjectIdentity, u32), (u32, u32)>>>;

/// Tight-pool refusal assertions for front-coded length decoding.
///
/// # Panics
///
/// Panics if refusal succeeds, leaks bytes, or triggers `flat_dict_builds`.
fn verify_front_coded_lengths_tight_refusal(
    file_cache: &Arc<ImmutableFileCache>,
    dict_slices: &SharedDictSliceMap,
    tagged_ascii: vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let tight_pool = RecordingMemoryPool::new(64);
    let tight_attempt = VortexAttemptContext::new();
    tight_attempt.bind(None, Some(Arc::clone(&tight_pool) as Arc<dyn MemoryPool>));
    tight_attempt.bind_length_only_cols([(701, FrontCodedLengthDemand::ByteLengthsAndEmptiness)]);
    let tight_cache = FrontCodedDictCache::new(
        Arc::clone(file_cache),
        tight_attempt,
        Arc::clone(dict_slices),
    );
    let refusal = tight_cache.decode_front_coded(tagged_ascii, exec_ctx);
    assert!(
        refusal.is_err(),
        "constrained memory pool must refuse front-coded length allocation"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "refused length decode must leak 0 bytes"
    );
    assert_eq!(
        file_cache.dict_hot_path_stats().flat_dict_builds,
        0,
        "refused length decode must not trigger full FlatDict expansion"
    );
}

/// Uploads `file_bytes` to a fresh logged warehouse at `path_str` and registers
/// `batches` in a reference DataFusion [`datafusion::prelude::SessionContext`].
///
/// # Panics
///
/// Panics if tempdir creation, object upload, or table registration fails.
async fn setup_dict_kernel_warehouse_and_ref(
    schema: &Arc<Schema>,
    batches: Vec<RecordBatch>,
    path_str: &str,
    file_bytes: Bytes,
) -> (
    tempfile::TempDir,
    Arc<BifrostIcebergStorage>,
    datafusion::prelude::SessionContext,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    warehouse
        .storage()
        .objects()
        .put(&Path::from(path_str), file_bytes.into())
        .await
        .expect("put vortex file");
    let ref_ctx = datafusion::prelude::SessionContext::new();
    ref_ctx
        .register_table(
            "t",
            Arc::new(
                datafusion::datasource::MemTable::try_new(Arc::clone(schema), vec![batches])
                    .expect("memtable"),
            ),
        )
        .expect("register ref table");
    (dir, warehouse, ref_ctx)
}

/// Builds the tagged ASCII and UTF-8 front-coded test arrays along with their
/// slice-coordinate map for direct [`FrontCodedDictCache`] length testing.
///
/// # Panics
///
/// Panics if front-coded tagging fails.
fn build_tagged_length_test_arrays(
    ascii_refs: &[Option<&str>],
    utf8_refs: &[Option<&str>],
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> (
    vortex::array::ArrayRef,
    vortex::array::ArrayRef,
    SharedDictSliceMap,
) {
    let obj_ascii = ObjectIdentity::from_path("tenant/l1-ascii.vortex", None);
    let obj_utf8 = ObjectIdentity::from_path("tenant/l1-utf8.vortex", None);
    let tagged_ascii = tag_front_coded_varbinview(
        encode_front_coded_test_utf8(ascii_refs),
        SegmentIdentity {
            tenant_id: *FIXTURE_TENANT,
            object: obj_ascii,
            segment_id: 11,
        },
        "tenant/l1-ascii.vortex",
        exec_ctx,
    );
    let tagged_utf8 = tag_front_coded_varbinview(
        encode_front_coded_test_utf8(utf8_refs),
        SegmentIdentity {
            tenant_id: *FIXTURE_TENANT,
            object: obj_utf8,
            segment_id: 12,
        },
        "tenant/l1-utf8.vortex",
        exec_ctx,
    );
    let dict_slices = Arc::new(RwLock::new(HashMap::from([
        ((obj_ascii, 11), (701, 0)),
        ((obj_utf8, 12), (702, 0)),
    ])));
    (tagged_ascii, tagged_utf8, dict_slices)
}

/// Part 1 of `front_coded_length_and_emptiness_skip_full_string_expansion`:
/// exercises direct `FrontCodedDictCache` ASCII/UTF-8 length decoding, warm
/// concurrent async hits, `SharedDictEvalRegistry` zero-copy sharing, pool
/// drain on drop, and forced tight-pool refusal.
///
/// # Panics
///
/// Panics if any direct length-decode, zero-expansion, or refusal check fails.
async fn verify_front_coded_lengths_direct_part1(long_ascii_prefix: &str, long_utf8_prefix: &str) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    use crate::storage::file_cache::extract_retained_flat_dict_any;

    let session = oracle_vortex_session().fork();
    let mut exec_ctx = session.create_execution_ctx();
    let (ascii_entries, utf8_entries) =
        build_front_coded_length_entries(long_ascii_prefix, long_utf8_prefix);
    let ascii_refs: Vec<Option<&str>> = ascii_entries.iter().map(Option::as_deref).collect();
    let utf8_refs: Vec<Option<&str>> = utf8_entries.iter().map(Option::as_deref).collect();
    let (tagged_ascii, tagged_utf8, dict_slices) =
        build_tagged_length_test_arrays(&ascii_refs, &utf8_refs, &mut exec_ctx);

    let pool = RecordingMemoryPool::new(32 * 1024 * 1024);
    let file_cache = Arc::new(ImmutableFileCache::new(4 * 1024 * 1024, None));
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&pool) as Arc<dyn MemoryPool>));
    attempt.bind_length_only_cols([
        (701, FrontCodedLengthDemand::ByteLengthsAndEmptiness),
        (702, FrontCodedLengthDemand::CharLengthsAndEmptiness),
    ]);
    let cache = Arc::new(FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        Arc::clone(&attempt),
        Arc::clone(&dict_slices),
    ));

    let decodes_before =
        FRONT_CODED_LENGTHS_DECODE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
    let decoded_ascii = cache
        .decode_front_coded(tagged_ascii.clone(), &mut exec_ctx)
        .expect("decode ASCII front-coded lengths");
    let decoded_utf8 = cache
        .decode_front_coded(tagged_utf8.clone(), &mut exec_ctx)
        .expect("decode UTF-8 front-coded lengths");
    let decodes_after = FRONT_CODED_LENGTHS_DECODE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        decodes_after - decodes_before,
        2,
        "both length-only dictionaries must run demand-specific length decode"
    );
    assert_eq!(
        file_cache.dict_hot_path_stats().flat_dict_builds,
        0,
        "length-only decode must perform zero full FlatDict string expansions"
    );
    assert!(
        extract_retained_flat_dict_any(&decoded_ascii).is_none()
            && extract_retained_flat_dict_any(&decoded_utf8).is_none(),
        "length-only decoded arrays must not carry expanded FlatDict payloads"
    );

    let ascii_lens = extract_front_coded_lengths(&decoded_ascii)
        .expect("ASCII array must expose CachedFrontCodedLengths");
    assert_cached_front_coded_lengths_match(&ascii_lens, &ascii_refs, true, "ASCII");
    let utf8_lens = extract_front_coded_lengths(&decoded_utf8)
        .expect("UTF-8 array must expose CachedFrontCodedLengths");
    assert_cached_front_coded_lengths_match(&utf8_lens, &utf8_refs, false, "UTF-8");

    verify_front_coded_lengths_warm_and_registry(
        &cache,
        &session,
        &mut exec_ctx,
        &tagged_utf8,
        &decoded_utf8,
        &utf8_lens,
        decodes_after,
    )
    .await;

    drop(ascii_lens);
    drop(utf8_lens);
    drop(decoded_ascii);
    drop(decoded_utf8);
    drop(cache);
    assert_eq!(
        pool.reserved(),
        0,
        "query pool must settle to 0 after dropping length-only cache and views"
    );

    verify_front_coded_lengths_tight_refusal(
        &file_cache,
        &dict_slices,
        tagged_ascii,
        &mut exec_ctx,
    );
}

/// Builds the two 8,192-row batches (`counter_id`, `url_ascii`, `url_utf8`) for
/// Q27-shaped length-only SQL parity tests.
///
/// # Panics
///
/// Panics if integer conversion or `RecordBatch::try_new` fails.
fn build_q27_length_only_batches(
    schema: &Arc<Schema>,
    long_ascii_prefix: &str,
    long_utf8_prefix: &str,
) -> Vec<RecordBatch> {
    let make_batch = |offset: usize, len: usize| {
        RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from(
                    (0..len)
                        .map(|i| {
                            let g = (i + offset) % 12;
                            i64::try_from(g * 50_003 + 17).expect("i64")
                        })
                        .collect::<Vec<_>>(),
                )),
                Arc::new(StringArray::from(
                    (0..len)
                        .map(|i| match (i + offset) % 40 {
                            0 => None,
                            1 => Some(String::new()),
                            k => Some(format!("{long_ascii_prefix}k-{k:02}/v-{}", k % 7)),
                        })
                        .collect::<Vec<_>>(),
                )),
                Arc::new(StringArray::from(
                    (0..len)
                        .map(|i| match (i + offset) % 40 {
                            0 => None,
                            1 => Some(String::new()),
                            k if k.is_multiple_of(4) => {
                                Some(format!("{long_utf8_prefix}🚀-{k:02}"))
                            }
                            k if k.is_multiple_of(3) => {
                                Some(format!("{long_utf8_prefix}日本語-{k:02}"))
                            }
                            k => Some(format!("{long_utf8_prefix}café-{k:02}")),
                        })
                        .collect::<Vec<_>>(),
                )),
            ],
        )
        .expect("q27 batch")
    };
    vec![make_batch(0, 8_192), make_batch(8_192, 8_192)]
}

/// Part 2 of `front_coded_length_and_emptiness_skip_full_string_expansion`:
/// verifies Q27-shaped SQL parity over a real front-coded Vortex file with
/// zero `FlatDict` expansion, plus mixed Unicode `length` + `bit_length` fallback.
///
/// # Panics
///
/// Panics if file setup, SQL parity, zero-expansion, or fallback assertions fail.
async fn verify_front_coded_lengths_sql_part2(long_ascii_prefix: &str, long_utf8_prefix: &str) {
    let field_with_id = |name: &str, dt: DataType, is_nullable: bool, id: i32| {
        Field::new(name, dt, is_nullable).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_string(),
        )]))
    };
    let schema = Arc::new(Schema::new(vec![
        field_with_id("counter_id", DataType::Int64, false, 801),
        field_with_id("url_ascii", DataType::Utf8, true, 802),
        field_with_id("url_utf8", DataType::Utf8, true, 803),
    ]));
    let batches = build_q27_length_only_batches(&schema, long_ascii_prefix, long_utf8_prefix);
    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let file_bytes = write_dict_kernel_vortex_file(
        &vx_session,
        &schema,
        &batches,
        8_192,
        8_192,
        8_192,
        "test-front-coded-length-only",
    )
    .await;

    let path_str = "warehouse/front-coded-length-only.vortex";
    let file_len = file_bytes.len();
    let (_dir, warehouse, ref_ctx) =
        setup_dict_kernel_warehouse_and_ref(&schema, batches, path_str, file_bytes).await;
    let wh_file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable_file_cache enabled");

    let zero_expansion_queries = [
        "SELECT counter_id, AVG(octet_length(url_ascii)) AS l, COUNT(*) AS c FROM t WHERE url_ascii <> '' GROUP BY counter_id ORDER BY counter_id",
        "SELECT counter_id, AVG(length(url_ascii)) AS l, COUNT(*) AS c FROM t WHERE url_ascii <> '' GROUP BY counter_id ORDER BY counter_id",
        "SELECT counter_id, AVG(length(url_utf8)) AS cl, COUNT(*) AS c FROM t WHERE url_utf8 <> '' GROUP BY counter_id ORDER BY counter_id",
        "SELECT counter_id, AVG(octet_length(url_utf8)) AS bl, COUNT(*) AS c FROM t WHERE url_utf8 <> '' GROUP BY counter_id ORDER BY counter_id",
        "SELECT counter_id, COUNT(*) AS c FROM t WHERE url_ascii = '' GROUP BY counter_id ORDER BY counter_id",
        "SELECT counter_id, SUM(bit_length(url_ascii)) AS bits FROM t GROUP BY counter_id ORDER BY counter_id",
    ];
    let sql_decodes_before =
        FRONT_CODED_LENGTHS_DECODE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
    for (q_idx, sql) in zero_expansion_queries.iter().enumerate() {
        assert_dict_kernel_sql_parity(
            &warehouse,
            &ref_ctx,
            &schema,
            path_str,
            file_len,
            sql,
            &format!("length-only query {q_idx}"),
        )
        .await;
        let stats = wh_file_cache.dict_hot_path_stats();
        assert_eq!(
            stats.flat_dict_builds, 0,
            "length-only query {q_idx} must perform ZERO full FlatDict string expansions"
        );
        assert_eq!(
            stats.legacy_dict_fallbacks, 0,
            "length-only query {q_idx} must have 0 legacy dictionary fallbacks"
        );
    }
    let sql_decodes_after =
        FRONT_CODED_LENGTHS_DECODE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        sql_decodes_after > sql_decodes_before,
        "Q27-shaped SQL queries must execute demand-specific front-coded length decoding"
    );

    let mixed_sql = "SELECT counter_id, SUM(length(url_utf8)) AS cl, SUM(bit_length(url_utf8)) AS bits FROM t WHERE url_utf8 <> '' GROUP BY counter_id ORDER BY counter_id";
    assert_dict_kernel_sql_parity(
        &warehouse,
        &ref_ctx,
        &schema,
        path_str,
        file_len,
        mixed_sql,
        "mixed Unicode length + bit_length query",
    )
    .await;
}

/// Verifies demand-specific front-coded dictionary length and emptiness
/// decoding across multiple dictionaries (long `> 140`-byte shared prefixes,
/// empty strings, NULLs, pure ASCII and multi-byte UTF-8, concurrent
/// single-flight, forced memory-pool refusal) and end-to-end Q27-shaped
/// `VortexAggregateExec` SQL queries (`octet_length`, `length`, `bit_length`,
/// `<> ''`, `= ''`), asserting exact parity and zero full `FlatDict` string
/// expansion.
///
/// # Panics
///
/// Panics if any length, emptiness, NULL, refusal, memory-accounting, or
/// SQL parity assertion fails, or if full `FlatDict` expansion occurs.
#[tokio::test]
async fn front_coded_length_and_emptiness_skip_full_string_expansion() {
    let long_ascii_prefix = "https://cdn.example.invalid/assets/v2/region-us-east-1/tenant-shard-0042/bucket-alpha/long-shared-prefix-segment-exceeding-127-bytes/";
    assert!(long_ascii_prefix.len() > 130);
    let long_utf8_prefix = "https://cdn.example.invalid/assets/v2/café-über/日本語パス/long-shared-utf8-prefix-segment-exceeding-127-bytes-for-extended-header/";
    assert!(long_utf8_prefix.len() > 130);

    verify_front_coded_lengths_direct_part1(long_ascii_prefix, long_utf8_prefix).await;
    verify_front_coded_lengths_sql_part2(long_ascii_prefix, long_utf8_prefix).await;
}

/// Builds the 2,402-entry dictionary pool and 20x2,048-row Q27 fixture batches
/// with wide sparse `counter_id` values, empty strings, and `NULL`s.
///
/// # Panics
///
/// Panics if `Int32Array` conversion or `RecordBatch::try_new` fails.
fn build_q27_dict_pool_and_batches(
    schema: &Arc<Schema>,
) -> (Vec<Option<String>>, Vec<RecordBatch>) {
    use arrow::array::Int32Array;

    let mut dict_pool: Vec<Option<String>> = Vec::with_capacity(2_402);
    dict_pool.push(Some(String::new()));
    dict_pool.push(None);
    for d in 0..2_400usize {
        let url = if d.is_multiple_of(5) {
            format!("https://shop.example.com/caf\u{00e9}/item/{d:05}/slug-\u{2603}")
        } else {
            format!(
                "https://news.example.com/2026/article/{d:05}/page-{}",
                d % 17
            )
        };
        dict_pool.push(Some(url));
    }

    let mut batches = Vec::with_capacity(20);
    for b in 0..20usize {
        let mut cids = Vec::with_capacity(2_048);
        let mut urls = Vec::with_capacity(2_048);
        for r in 0..2_048usize {
            let g = b * 2_048 + r;
            let group = i32::try_from(g % 400).expect("group fits");
            cids.push(100_000 + group * 25_013);
            let url_idx = if g.is_multiple_of(13) {
                0
            } else if g.is_multiple_of(19) {
                1
            } else {
                2 + ((g * 37 + b * 13) % 2_400)
            };
            urls.push(dict_pool[url_idx].as_deref());
        }
        batches.push(
            RecordBatch::try_new(
                Arc::clone(schema),
                vec![
                    Arc::new(Int32Array::from(cids)),
                    Arc::new(StringArray::from(urls)),
                ],
            )
            .expect("q27 batch"),
        );
    }
    (dict_pool, batches)
}

/// Writes the Q27 fixture batches to a warehouse Vortex file and verifies both
/// `OCTET_LENGTH` and `LENGTH` Q27 SQL queries match DataFusion with zero
/// `FlatDict` expansion and zero legacy fallbacks.
///
/// # Panics
///
/// Panics if file setup, SQL parity, or zero-expansion assertions fail.
async fn verify_q27_sql_parity_without_expansion(
    vx_session: &VortexSession,
    schema: &Arc<Schema>,
    batches: Vec<RecordBatch>,
) {
    let file_bytes = write_dict_kernel_vortex_file(
        vx_session,
        schema,
        &batches,
        2_048,
        8_192,
        40_960,
        "test-q27-dict-length-lane",
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let path_str = "warehouse/q27-dict-length-lane.vortex".to_owned();
    warehouse
        .storage()
        .objects()
        .put(&Path::from(path_str.as_str()), file_bytes.clone().into())
        .await
        .expect("put vortex file");
    let wh_file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable_file_cache enabled");

    let ref_ctx = datafusion::prelude::SessionContext::new();
    ref_ctx
        .register_table(
            "t",
            Arc::new(
                datafusion::datasource::MemTable::try_new(Arc::clone(schema), vec![batches])
                    .expect("memtable"),
            ),
        )
        .expect("register ref table");

    let queries = [
        "SELECT counter_id, AVG(OCTET_LENGTH(url)) AS l, COUNT(*) AS c \
         FROM t WHERE url <> '' GROUP BY counter_id HAVING COUNT(*) > 10 \
         ORDER BY l DESC, counter_id ASC LIMIT 25",
        "SELECT counter_id, AVG(LENGTH(url)) AS l, COUNT(*) AS c \
         FROM t WHERE url <> '' GROUP BY counter_id HAVING COUNT(*) > 10 \
         ORDER BY l DESC, counter_id ASC LIMIT 25",
    ];
    for (q_idx, sql) in queries.iter().enumerate() {
        assert_dict_kernel_sql_parity(
            &warehouse,
            &ref_ctx,
            schema,
            &path_str,
            file_bytes.len(),
            sql,
            &format!("Q27 query {q_idx}"),
        )
        .await;
        let stats = wh_file_cache.dict_hot_path_stats();
        assert_eq!(
            stats.flat_dict_builds, 0,
            "Q27 query {q_idx} must perform ZERO full FlatDict string expansions"
        );
        assert_eq!(
            stats.legacy_dict_fallbacks, 0,
            "Q27 query {q_idx} must have 0 legacy dictionary fallbacks"
        );
    }
}

/// Verifies `DictByteLengthKernel` and `DictCharLengthKernel` fire directly
/// when `values.len() > codes.len()` and match row-by-row lengths and `NULL`s,
/// returning `(codes_vec, dict_arr)` for charging and OOM checks.
///
/// # Panics
///
/// Panics if kernel hit counts, validity masks, or per-row lengths mismatch.
fn verify_q27_dict_length_kernels_parity(
    vx_session: &VortexSession,
    dict_pool: &[Option<String>],
) -> (Vec<u32>, vortex::array::ArrayRef) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::expr::{ArrayExprExt as _, byte_length, char_length, root};

    let mut exec_ctx = vx_session.create_execution_ctx();
    let values_vec: Vec<Option<&str>> = dict_pool.iter().map(Option::as_deref).collect();
    let values_arr = VarBinViewArray::from_iter_nullable_str(values_vec).into_array();
    let codes_vec: Vec<u32> = (0..512u32)
        .map(|r| (r * 17) % u32::try_from(dict_pool.len()).expect("fits"))
        .collect();
    let codes_arr = PrimitiveArray::new(
        vortex::buffer::Buffer::from(codes_vec.clone()),
        Validity::from_iter((0..512usize).map(|r| !r.is_multiple_of(31))),
    )
    .into_array();
    let dict_arr = DictArray::try_new(codes_arr, values_arr)
        .expect("dict array")
        .into_array();

    let hits_before = dict_length_kernel_hits();
    let bl_prim = dict_arr
        .clone()
        .apply(&byte_length(root()))
        .expect("apply byte_length")
        .execute::<PrimitiveArray>(&mut exec_ctx)
        .expect("execute byte_length");
    let cl_prim = dict_arr
        .clone()
        .apply(&char_length(root()))
        .expect("apply char_length")
        .execute::<PrimitiveArray>(&mut exec_ctx)
        .expect("execute char_length");
    assert!(
        dict_length_kernel_hits() >= hits_before + 2,
        "DictByteLengthKernel and DictCharLengthKernel must both fire when values.len() > codes.len()"
    );

    let bl_mask = bl_prim
        .validity()
        .expect("bl validity")
        .execute_mask(512, &mut exec_ctx)
        .expect("bl mask");
    let cl_mask = cl_prim
        .validity()
        .expect("cl validity")
        .execute_mask(512, &mut exec_ctx)
        .expect("cl mask");
    let bl_slice = bl_prim.as_slice::<u64>();
    let cl_slice = cl_prim.as_slice::<u64>();
    for (r, &code) in codes_vec.iter().enumerate() {
        let expected = (!r.is_multiple_of(31))
            .then(|| dict_pool[code as usize].as_deref())
            .flatten();
        match expected {
            None => {
                assert!(!bl_mask.value(r), "row {r} byte_length must be NULL");
                assert!(!cl_mask.value(r), "row {r} char_length must be NULL");
            }
            Some(s) => {
                assert!(bl_mask.value(r), "row {r} byte_length must be valid");
                assert!(cl_mask.value(r), "row {r} char_length must be valid");
                assert_eq!(bl_slice[r], s.len() as u64, "row {r} byte_length mismatch");
                assert_eq!(
                    cl_slice[r],
                    s.chars().count() as u64,
                    "row {r} char_length mismatch"
                );
            }
        }
    }
    (codes_vec, dict_arr)
}

/// Verifies memory-pool lifetime binding and clone retention for
/// `DictByteLengthKernel`, `DictCharLengthKernel`, and `VarBinByteLengthKernel`,
/// returning the `VarBinArray` fixture for subsequent OOM verification.
///
/// # Panics
///
/// Panics if any kernel fails to charge, retain across clones, or release on drop.
fn verify_q27_dict_length_kernel_charging(
    charged_pool: &RecordingMemoryPool,
    charged_ctx: &mut vortex::array::ExecutionCtx,
    dict_arr: &vortex::array::ArrayRef,
) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinArray};
    use vortex::expr::{ArrayExprExt as _, byte_length, char_length, root};

    let charged_bl = dict_arr
        .clone()
        .apply(&byte_length(root()))
        .expect("apply charged dict byte_length")
        .execute::<PrimitiveArray>(charged_ctx)
        .expect("execute charged dict byte_length");
    assert!(
        charged_pool.reserved() >= 512 * std::mem::size_of::<u64>(),
        "DictByteLengthKernel must retain reservation until output buffer drops"
    );
    let charged_bl_clone = charged_bl.clone();
    drop(charged_bl);
    assert!(
        charged_pool.reserved() >= 512 * std::mem::size_of::<u64>(),
        "cloned DictByteLengthKernel output must keep reservation alive"
    );
    drop(charged_bl_clone);
    assert_eq!(
        charged_pool.reserved(),
        0,
        "dropping last DictByteLengthKernel output must release reservation"
    );

    let charged_cl = dict_arr
        .clone()
        .apply(&char_length(root()))
        .expect("apply charged dict char_length")
        .execute::<PrimitiveArray>(charged_ctx)
        .expect("execute charged dict char_length");
    assert!(
        charged_pool.reserved() >= 512 * std::mem::size_of::<u64>(),
        "DictCharLengthKernel must retain reservation until output buffer drops"
    );
    let charged_cl_clone = charged_cl.clone();
    drop(charged_cl);
    assert!(
        charged_pool.reserved() >= 512 * std::mem::size_of::<u64>(),
        "cloned DictCharLengthKernel output must keep reservation alive"
    );
    drop(charged_cl_clone);
    assert_eq!(
        charged_pool.reserved(),
        0,
        "dropping last DictCharLengthKernel output must release reservation"
    );

    let vb_vals: Vec<Option<String>> = (0..256usize)
        .map(|i| (!i.is_multiple_of(11)).then(|| format!("val-{i:04}")))
        .collect();
    let vb_arr =
        VarBinArray::from_nullable_strs(vb_vals.iter().map(Option::as_deref).collect::<Vec<_>>())
            .into_array();
    let charged_vb = vb_arr
        .clone()
        .apply(&byte_length(root()))
        .expect("apply charged varbin byte_length")
        .execute::<PrimitiveArray>(charged_ctx)
        .expect("execute charged varbin byte_length");
    assert!(
        charged_pool.reserved() >= 256 * std::mem::size_of::<u64>(),
        "VarBinByteLengthKernel must retain reservation until output buffer drops"
    );
    drop(charged_vb);
    assert_eq!(
        charged_pool.reserved(),
        0,
        "dropping VarBinByteLengthKernel output must release reservation"
    );
    vb_arr
}

/// Verifies tight-pool OOM rejection with zero leaked bytes across
/// `DictByteLengthKernel`, `DictCharLengthKernel`, and `VarBinByteLengthKernel`.
///
/// # Panics
///
/// Panics if any OOM path succeeds or leaves `pool.reserved() != 0`.
fn verify_q27_dict_length_kernel_oom(
    vx_session: &VortexSession,
    dict_arr: vortex::array::ArrayRef,
    vb_arr: vortex::array::ArrayRef,
) {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::expr::{ArrayExprExt as _, byte_length, char_length, root};

    let (tiny_pool, tiny_session) = make_bound_attempt_session(vx_session, 128);
    let mut tiny_ctx = tiny_session.create_execution_ctx();

    assert!(
        dict_arr
            .clone()
            .apply(&byte_length(root()))
            .expect("apply oom dict byte_length")
            .execute::<PrimitiveArray>(&mut tiny_ctx)
            .is_err(),
        "DictByteLengthKernel must reject allocation exceeding query memory pool"
    );
    assert_eq!(
        tiny_pool.reserved(),
        0,
        "DictByteLengthKernel OOM must leave pool.reserved() == 0"
    );
    assert!(
        dict_arr
            .apply(&char_length(root()))
            .expect("apply oom dict char_length")
            .execute::<PrimitiveArray>(&mut tiny_ctx)
            .is_err(),
        "DictCharLengthKernel must reject allocation exceeding query memory pool"
    );
    assert_eq!(
        tiny_pool.reserved(),
        0,
        "DictCharLengthKernel OOM must leave pool.reserved() == 0"
    );
    assert!(
        vb_arr
            .apply(&byte_length(root()))
            .expect("apply oom varbin byte_length")
            .execute::<PrimitiveArray>(&mut tiny_ctx)
            .is_err(),
        "VarBinByteLengthKernel must reject allocation exceeding query memory pool"
    );
    assert_eq!(
        tiny_pool.reserved(),
        0,
        "VarBinByteLengthKernel OOM must leave pool.reserved() == 0"
    );
}

/// Verifies FastLanes `BitPacked` dictionary codes reject unpack-scratch OOM
/// with zero leaked bytes and retain/release output reservations on an ample pool.
///
/// # Panics
///
/// Panics if unpack-scratch OOM succeeds, leaks pool bytes, or ample execution fails.
fn verify_q27_bitpacked_codes_oom_and_charging(
    vx_session: &VortexSession,
    charged_pool: &RecordingMemoryPool,
    charged_ctx: &mut vortex::array::ExecutionCtx,
    codes_vec: &[u32],
    dict_pool: &[Option<String>],
) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::expr::{ArrayExprExt as _, byte_length, root};

    let mut encode_ctx = vx_session.create_execution_ctx();
    let prim_codes = PrimitiveArray::new(
        vortex::buffer::Buffer::from(codes_vec.to_vec()),
        Validity::NonNullable,
    );
    let packed_codes = vortex::encodings::fastlanes::BitPackedData::encode(
        &prim_codes.into_array(),
        12,
        &mut encode_ctx,
    )
    .expect("bitpack codes")
    .into_array();
    let packed_dict = DictArray::try_new(
        packed_codes,
        VarBinViewArray::from_iter_nullable_str(
            dict_pool.iter().map(Option::as_deref).collect::<Vec<_>>(),
        )
        .into_array(),
    )
    .expect("packed dict")
    .into_array();

    let (tight_unpack_pool, tight_unpack_session) =
        make_bound_attempt_session(vx_session, 512 * 8 + 1024);
    let mut tight_unpack_ctx = tight_unpack_session.create_execution_ctx();
    assert!(
        packed_dict
            .clone()
            .apply(&byte_length(root()))
            .expect("apply packed dict byte_length")
            .execute::<PrimitiveArray>(&mut tight_unpack_ctx)
            .is_err(),
        "DictByteLengthKernel must reject FastLanes unpack scratch exceeding pool"
    );
    assert_eq!(
        tight_unpack_pool.reserved(),
        0,
        "FastLanes unpack scratch OOM must leave pool.reserved() == 0"
    );

    let packed_ok = packed_dict
        .apply(&byte_length(root()))
        .expect("apply packed dict byte_length charged")
        .execute::<PrimitiveArray>(charged_ctx)
        .expect("execute packed dict byte_length charged");
    assert!(
        charged_pool.reserved() >= 512 * std::mem::size_of::<u64>(),
        "packed DictByteLengthKernel must retain output reservation"
    );
    drop(packed_ok);
    assert_eq!(
        charged_pool.reserved(),
        0,
        "dropping packed DictByteLengthKernel output must settle pool.reserved() == 0"
    );
}

/// Builds a 3-row sliced `ArrowFallback` [`crate::oracle::vortex_engine::vector::DecodedSegment`]
/// covering nullable `Int32`, non-null `Int64`, and nullable `Float64` arrays.
fn build_arrow_fallback_test_segment() -> crate::oracle::vortex_engine::vector::DecodedSegment {
    use arrow::array::{Float64Array, Int32Array};

    use crate::oracle::vortex_engine::vector::{DecodedSegment, VortexColumn};

    let i32_arr: arrow::array::ArrayRef = Arc::new(Int32Array::from(vec![
        Some(-7),
        None,
        Some(42),
        Some(1_000_003),
    ]));
    let i64_arr: arrow::array::ArrayRef = Arc::new(Int64Array::from(vec![10, 20, 30, 40]));
    let f64_arr: arrow::array::ArrayRef = Arc::new(Float64Array::from(vec![
        Some(1.5),
        None,
        Some(3.25),
        Some(4.0),
    ]));
    DecodedSegment {
        len: 3,
        columns: vec![
            VortexColumn::ArrowFallback {
                array: i32_arr,
                offset: 1,
                len: 3,
            },
            VortexColumn::ArrowFallback {
                array: i64_arr,
                offset: 1,
                len: 3,
            },
            VortexColumn::ArrowFallback {
                array: f64_arr,
                offset: 1,
                len: 3,
            },
        ],
    }
}

/// Verifies hoisted `ArrowFallback` slice fast paths in
/// `pack_fixed_col_into_u128` and `resolve_{i64,u64,f64}_segment` for both
/// non-null and nullable primitive Arrow arrays.
///
/// # Panics
///
/// Panics if packing or segment resolution outputs or validity flags mismatch.
fn verify_hoisted_arrow_fallback_pack_and_resolve(vx_session: &VortexSession) {
    use crate::oracle::vortex_engine::key_layout::FixedKeyCol;
    use crate::oracle::vortex_engine::vector::{
        DictValuesCache, PackColMode, pack_fixed_col_into_u128, resolve_f64_segment,
        resolve_i64_segment, resolve_u64_segment,
    };

    let mut exec_ctx = vx_session.create_execution_ctx();
    let mut dict_cache = DictValuesCache::default();
    let seg = build_arrow_fallback_test_segment();
    let key_col = FixedKeyCol {
        proj_col: 0,
        data_type: DataType::Int32,
        nullable: true,
        bit_offset: 0,
        bit_width: 32,
        null_bit: None,
    };
    let mut packed = Vec::new();
    let mut valid = Vec::new();
    let has_nulls = pack_fixed_col_into_u128(
        &seg,
        &key_col,
        PackColMode {
            is_first: true,
            canonicalize_floats: true,
        },
        &mut dict_cache,
        &mut exec_ctx,
        &mut packed,
        Some(&mut valid),
    )
    .expect("pack arrow i32");
    assert!(has_nulls);
    assert_eq!(packed, vec![0u128, 42u128, 1_000_003u128]);
    assert_eq!(valid, vec![0u8, 1, 1]);

    let mut i64_vals = Vec::new();
    let i64_nulls = resolve_i64_segment(
        &seg.columns[0],
        3,
        &mut dict_cache,
        &mut exec_ctx,
        &mut i64_vals,
        &mut valid,
    )
    .expect("resolve arrow i32");
    assert!(i64_nulls);
    assert_eq!(i64_vals, vec![0, 42, 1_000_003]);
    assert_eq!(valid, vec![0, 1, 1]);

    let mut u64_vals = Vec::new();
    let u64_nulls = resolve_u64_segment(
        &seg.columns[1],
        3,
        &mut dict_cache,
        &mut exec_ctx,
        &mut u64_vals,
        &mut valid,
    )
    .expect("resolve arrow i64 as u64");
    assert!(!u64_nulls);
    assert_eq!(u64_vals, vec![20, 30, 40]);

    let mut f64_vals = Vec::new();
    let f64_nulls = resolve_f64_segment(
        &seg.columns[2],
        3,
        &mut dict_cache,
        &mut exec_ctx,
        &mut f64_vals,
        &mut valid,
    )
    .expect("resolve arrow f64");
    assert!(f64_nulls);
    assert_eq!(f64_vals, vec![0.0, 3.25, 4.0]);
    assert_eq!(valid, vec![0, 1, 1]);
}

/// Deterministic realistic-scale Q27 test verifying that:
/// 1. `SELECT counter_id, AVG(OCTET_LENGTH(url)), COUNT(*) FROM t WHERE url <> ''
///    GROUP BY counter_id HAVING COUNT(*) > 10 ORDER BY ... LIMIT 25` (and its
///    `LENGTH(url)` Unicode variant) matches DataFusion SQL exactly on a
///    front-coded dictionary `url` column with wide sparse `counter_id`,
///    empty strings, and `NULL`s;
/// 2. `DictByteLengthKernel` / `DictCharLengthKernel` fire directly on
///    `Dict(codes, values)` even when `values.len() > codes.len()` (where
///    Vortex's built-in scalar-fn pushdown declines), with zero full
///    `FlatDict` string expansion (`flat_dict_builds == 0`) and
///    `pool.reserved() == 0`;
/// 3. `pack_fixed_col_into_u128` and `resolve_{i64,u64,f64}_segment`
///    hoisted `ArrowFallback` slice fast paths match expected values for
///    both non-null and nullable primitive Arrow arrays.
#[tokio::test]
async fn q27_dict_length_lane_avoids_varbinview_expansion_and_u128_packing() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("counter_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));
    let vx_session = oracle_vortex_session();
    let (dict_pool, batches) = build_q27_dict_pool_and_batches(&schema);

    verify_q27_sql_parity_without_expansion(&vx_session, &schema, batches).await;

    let (codes_vec, dict_arr) = verify_q27_dict_length_kernels_parity(&vx_session, &dict_pool);
    let (charged_pool, charged_session) = make_bound_attempt_session(&vx_session, 1024 * 1024);
    let mut charged_ctx = charged_session.create_execution_ctx();
    let vb_arr = verify_q27_dict_length_kernel_charging(&charged_pool, &mut charged_ctx, &dict_arr);
    verify_q27_dict_length_kernel_oom(&vx_session, dict_arr, vb_arr);
    verify_q27_bitpacked_codes_oom_and_charging(
        &vx_session,
        &charged_pool,
        &mut charged_ctx,
        &codes_vec,
        &dict_pool,
    );

    verify_hoisted_arrow_fallback_pack_and_resolve(&vx_session);
}

/// Builds nullable and non-null 2,400-entry dictionary string fixtures for
/// `DictArray` length-kernel return tests.
fn build_dict_return_test_entries() -> (Vec<Option<String>>, Vec<String>) {
    let dict_entries: Vec<Option<String>> = (0..2_400usize)
        .map(|i| match i {
            0 => Some(String::new()),
            1 => None,
            _ if i.is_multiple_of(7) => Some(format!("https://ex.io/café/日本語/{i:04}")),
            _ => Some(format!("https://example.org/p/{i:04}/item")),
        })
        .collect();
    let non_null_entries: Vec<String> = (0..2_400usize)
        .map(|i| {
            if i == 0 {
                String::new()
            } else if i.is_multiple_of(7) {
                format!("https://ex.io/café/日本語/{i:04}")
            } else {
                format!("https://example.org/p/{i:04}/item")
            }
        })
        .collect();
    (dict_entries, non_null_entries)
}

/// Asserts canonicalized `bl_arr` and `cl_arr` match row-by-row byte/char
/// lengths and nullability for one `(codes_nullable, values_nullable)` case.
///
/// # Panics
///
/// Panics if canonicalization, validity masks, or per-row lengths mismatch.
fn assert_dict_return_rows_match(
    bl_arr: &vortex::array::ArrayRef,
    cl_arr: &vortex::array::ArrayRef,
    charged_ctx: &mut vortex::array::ExecutionCtx,
    codes_vec: &[u32],
    dict_entries: &[Option<String>],
    non_null_entries: &[String],
    null_flags: (bool, bool),
) {
    use vortex::array::arrays::PrimitiveArray;

    let (codes_nullable, values_nullable) = null_flags;
    let num_rows = codes_vec.len();
    let bl_prim = bl_arr
        .clone()
        .execute::<PrimitiveArray>(charged_ctx)
        .expect("canon bl");
    let cl_prim = cl_arr
        .clone()
        .execute::<PrimitiveArray>(charged_ctx)
        .expect("canon cl");
    let bl_mask = bl_prim
        .validity()
        .expect("bl validity")
        .execute_mask(num_rows, charged_ctx)
        .expect("bl mask");
    let cl_mask = cl_prim
        .validity()
        .expect("cl validity")
        .execute_mask(num_rows, charged_ctx)
        .expect("cl mask");
    let bl_slice = bl_prim.as_slice::<u64>();
    let cl_slice = cl_prim.as_slice::<u64>();
    for (r, &code) in codes_vec.iter().enumerate() {
        let code_ok = !codes_nullable || !r.is_multiple_of(37);
        let expected = if !code_ok {
            None
        } else if values_nullable {
            dict_entries[code as usize].as_deref()
        } else {
            Some(non_null_entries[code as usize].as_str())
        };
        match expected {
            None => {
                assert!(!bl_mask.value(r), "row {r} byte_length must be NULL");
                assert!(!cl_mask.value(r), "row {r} char_length must be NULL");
            }
            Some(s) => {
                assert!(bl_mask.value(r), "row {r} byte_length must be valid");
                assert!(cl_mask.value(r), "row {r} char_length must be valid");
                assert_eq!(bl_slice[r], s.len() as u64, "row {r} byte_length");
                assert_eq!(cl_slice[r], s.chars().count() as u64, "row {r} char_length");
            }
        }
    }
}

/// Builds a `DictArray` configured according to `(codes_nullable, values_nullable, bitpack_codes)`.
///
/// # Panics
///
/// Panics if BitPacked encoding or `DictArray::try_new` fails.
fn build_dict_return_test_array(
    charged_ctx: &mut vortex::array::ExecutionCtx,
    codes_vec: &[u32],
    dict_entries: &[Option<String>],
    non_null_entries: &[String],
    flags: (bool, bool, bool),
) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let (codes_nullable, values_nullable, bitpack_codes) = flags;
    let base_codes = PrimitiveArray::new(
        vortex::buffer::Buffer::from(codes_vec.to_vec()),
        if codes_nullable {
            Validity::from_iter((0..codes_vec.len()).map(|r| !r.is_multiple_of(37)))
        } else {
            Validity::NonNullable
        },
    )
    .into_array();
    let codes_arr = if bitpack_codes {
        vortex::encodings::fastlanes::BitPackedData::encode(&base_codes, 12, charged_ctx)
            .expect("bitpack codes")
            .into_array()
    } else {
        base_codes
    };
    let values_arr = if values_nullable {
        VarBinViewArray::from_iter_nullable_str(dict_entries.iter().map(Option::as_deref))
            .into_array()
    } else {
        VarBinViewArray::from_iter_str(non_null_entries.iter().map(String::as_str)).into_array()
    };
    DictArray::try_new(codes_arr, values_arr)
        .expect("dict array")
        .into_array()
}

/// Verifies `DictByteLengthKernel` and `DictCharLengthKernel` return
/// dictionary-encoded `DictArray(codes, Primitive(U64))` with exact dtype,
/// row parity, reservation retention, and pool release for one flag tuple.
///
/// # Panics
///
/// Panics if kernel return encoding, dtype, row parity, or pool drain fails.
fn verify_dict_return_nullability_case(
    charged_ctx: &mut vortex::array::ExecutionCtx,
    charged_pool: &RecordingMemoryPool,
    codes_vec: &[u32],
    dict_entries: &[Option<String>],
    non_null_entries: &[String],
    flags: (bool, bool, bool),
) {
    use vortex::array::arrays::dict::DictArraySlotsExt as _;
    use vortex::array::arrays::{Dict, Primitive};
    use vortex::array::dtype::{DType, Nullability, PType};
    use vortex::expr::{ArrayExprExt as _, byte_length, char_length, root};

    let (codes_nullable, values_nullable, bitpack_codes) = flags;
    let dict_arr = build_dict_return_test_array(
        charged_ctx,
        codes_vec,
        dict_entries,
        non_null_entries,
        flags,
    );
    let expected_nullability = if codes_nullable || values_nullable {
        Nullability::Nullable
    } else {
        Nullability::NonNullable
    };

    let hits_before = dict_length_kernel_hits();
    let bl_arr = dict_arr
        .clone()
        .apply(&byte_length(root()))
        .expect("apply byte_length")
        .execute::<vortex::array::ArrayRef>(charged_ctx)
        .expect("execute byte_length");
    assert!(
        bl_arr.as_opt::<Dict>().is_some(),
        "DictByteLengthKernel must return DictArray (codes_null={codes_nullable}, vals_null={values_nullable}, bp={bitpack_codes})"
    );
    assert_eq!(
        bl_arr.dtype(),
        &DType::Primitive(PType::U64, expected_nullability),
        "DictByteLengthKernel dtype/nullability mismatch"
    );
    let bl_dict = bl_arr.as_opt::<Dict>().expect("bl dict");
    assert!(
        bl_dict.values().as_opt::<Primitive>().is_some(),
        "DictByteLengthKernel values must be Primitive(U64)"
    );
    assert_eq!(bl_dict.values().len(), dict_entries.len());
    assert!(
        charged_pool.reserved() >= dict_entries.len() * std::mem::size_of::<u64>(),
        "DictByteLengthKernel must retain dictionary-sized reservation"
    );

    let cl_arr = dict_arr
        .apply(&char_length(root()))
        .expect("apply char_length")
        .execute::<vortex::array::ArrayRef>(charged_ctx)
        .expect("execute char_length");
    assert!(
        cl_arr.as_opt::<Dict>().is_some(),
        "DictCharLengthKernel must return DictArray"
    );
    assert_eq!(
        cl_arr.dtype(),
        &DType::Primitive(PType::U64, expected_nullability),
        "DictCharLengthKernel dtype/nullability mismatch"
    );
    assert!(
        dict_length_kernel_hits() >= hits_before + 2,
        "DictByteLengthKernel and DictCharLengthKernel must both fire"
    );

    assert_dict_return_rows_match(
        &bl_arr,
        &cl_arr,
        charged_ctx,
        codes_vec,
        dict_entries,
        non_null_entries,
        (codes_nullable, values_nullable),
    );
    drop(bl_arr);
    drop(cl_arr);
    assert_eq!(
        charged_pool.reserved(),
        0,
        "pool.reserved() must return to 0 after dropping DictArray length outputs"
    );
}

/// Verifies tight-pool OOM on the `DictArray` return path fails cleanly with
/// zero leaked bytes for both byte-length and char-length kernels.
///
/// # Panics
///
/// Panics if either OOM path succeeds or leaves `pool.reserved() != 0`.
fn verify_dict_return_tight_oom(
    vx_session: &VortexSession,
    codes_vec: &[u32],
    dict_entries: &[Option<String>],
) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::expr::{ArrayExprExt as _, byte_length, char_length, root};

    let (tiny_pool, tiny_session) = make_bound_attempt_session(vx_session, 512);
    let mut tiny_ctx = tiny_session.create_execution_ctx();
    let codes_arr = PrimitiveArray::new(
        vortex::buffer::Buffer::from(codes_vec.to_vec()),
        Validity::NonNullable,
    )
    .into_array();
    let values_arr =
        VarBinViewArray::from_iter_nullable_str(dict_entries.iter().map(Option::as_deref))
            .into_array();
    let dict_arr = DictArray::try_new(codes_arr, values_arr)
        .expect("oom dict")
        .into_array();

    assert!(
        dict_arr
            .clone()
            .apply(&byte_length(root()))
            .expect("apply oom bl")
            .execute::<vortex::array::ArrayRef>(&mut tiny_ctx)
            .is_err(),
        "DictByteLengthKernel DictArray path must reject tight pool"
    );
    assert_eq!(tiny_pool.reserved(), 0, "bl OOM must leak 0 bytes");
    assert!(
        dict_arr
            .apply(&char_length(root()))
            .expect("apply oom cl")
            .execute::<vortex::array::ArrayRef>(&mut tiny_ctx)
            .is_err(),
        "DictCharLengthKernel DictArray path must reject tight pool"
    );
    assert_eq!(tiny_pool.reserved(), 0, "cl OOM must leak 0 bytes");
}

/// Verifies concurrent 2-reader initialization of
/// [`CachedFrontCodedLengths::get_or_build_u64_values`] on a pool sized for
/// exactly one `u64` dictionary buffer serializes cleanly without double-reserving.
///
/// # Panics
///
/// Panics if either reader OOMs, lengths mismatch, or reservations leak on drop.
fn verify_cached_front_coded_lengths_concurrent_u64_init() {
    let dict_len = 2_048usize;
    let byte_lens: Arc<[u32]> = Arc::from(
        (0..dict_len)
            .map(|i| u32::try_from(4 + (i % 64)).expect("len fits"))
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let cached_fc = Arc::new(CachedFrontCodedLengths {
        byte_lengths: ChargedByteLengths::uncharged(byte_lens),
        char_lengths: None,
        validity: None,
        empty_code: None,
        empty_count: 0,
        byte_lengths_u64: std::sync::OnceLock::new(),
        char_lengths_u64: std::sync::OnceLock::new(),
        u64_init_lock: std::sync::Mutex::new(()),
        _reservation: None,
    });
    let single_buf_pool = RecordingMemoryPool::new(dict_len * std::mem::size_of::<u64>());
    let single_attempt = VortexAttemptContext::new();
    single_attempt.bind(
        None,
        Some(Arc::clone(&single_buf_pool) as Arc<dyn MemoryPool>),
    );
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let mut handles = Vec::with_capacity(2);
    for _ in 0..2 {
        let fc = Arc::clone(&cached_fc);
        let att = Arc::clone(&single_attempt);
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            bar.wait();
            fc.get_or_build_u64_values(DictLengthKind::Byte, false, Some(att.as_ref()))
                .expect("serialized concurrent init must not double-reserve or OOM")
        }));
    }
    let out_a = handles.remove(0).join().expect("reader 1");
    let out_b = handles.remove(0).join().expect("reader 2");
    assert_eq!(out_a.len(), dict_len);
    assert_eq!(out_b.len(), dict_len);
    assert_eq!(
        single_buf_pool.reserved(),
        dict_len * std::mem::size_of::<u64>(),
        "concurrent readers must charge exactly one u64 buffer reservation"
    );
    drop(out_a);
    drop(out_b);
    drop(cached_fc);
    assert_eq!(
        single_buf_pool.reserved(),
        0,
        "dropping cached front-coded lengths and outputs must release reservation to 0"
    );
}

/// Verifies end-to-end Q27 SQL parity over a front-coded Vortex file exercising
/// `O(1)` `CachedFrontCodedLengths` `DictArray` reuse across segments with zero
/// `FlatDict` string expansion.
///
/// # Panics
///
/// Panics if file setup, SQL parity, or `flat_dict_builds == 0` fails.
async fn verify_dict_return_q27_sql_parity(
    vx_session: &VortexSession,
    dict_entries: &[Option<String>],
) {
    use arrow::array::Int32Array;

    let schema = Arc::new(Schema::new(vec![
        Field::new("counter_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));
    let mut batches = Vec::with_capacity(8);
    for b in 0..8usize {
        let mut cids = Vec::with_capacity(2_048);
        let mut urls = Vec::with_capacity(2_048);
        for r in 0..2_048usize {
            let g = b * 2_048 + r;
            cids.push(i32::try_from(100_000 + (g % 64) * 997).expect("cid"));
            urls.push(dict_entries[(g * 31 + b) % dict_entries.len()].as_deref());
        }
        batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(cids)),
                    Arc::new(StringArray::from(urls)),
                ],
            )
            .expect("q27 batch"),
        );
    }
    let file_bytes = write_dict_kernel_vortex_file(
        vx_session,
        &schema,
        &batches,
        2_048,
        4_096,
        16_384,
        "test-dict-return-q27",
    )
    .await;

    let path_str = "warehouse/dict-return-q27.vortex";
    let file_len = file_bytes.len();
    let (_dir, warehouse, ref_ctx) =
        setup_dict_kernel_warehouse_and_ref(&schema, batches, path_str, file_bytes).await;
    let wh_file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable_file_cache enabled");

    for sql in [
        "SELECT counter_id, AVG(OCTET_LENGTH(url)) AS l, COUNT(*) AS c \
         FROM t WHERE url <> '' GROUP BY counter_id HAVING COUNT(*) > 5 \
         ORDER BY l DESC, counter_id ASC LIMIT 25",
        "SELECT counter_id, AVG(LENGTH(url)) AS l, COUNT(*) AS c \
         FROM t WHERE url <> '' GROUP BY counter_id HAVING COUNT(*) > 5 \
         ORDER BY l DESC, counter_id ASC LIMIT 25",
    ] {
        assert_dict_kernel_sql_parity(
            &warehouse,
            &ref_ctx,
            &schema,
            path_str,
            file_len,
            sql,
            &format!("Q27 parity for {sql}"),
        )
        .await;
    }
    assert_eq!(
        wh_file_cache.dict_hot_path_stats().flat_dict_builds,
        0,
        "Q27 DictArray length path must perform 0 FlatDict string expansions"
    );
}

/// Builds Q16 batches exercising independent `main` vs `es` destination-stream
/// RLE coalescing in either L2-only (`scattered == false`) or scattered overflow
/// (`scattered == true`) mode.
///
/// # Panics
///
/// Panics if integer conversion or `RecordBatch::try_new` fails.
fn build_q16_rle_batches(schema: &Arc<Schema>, scattered: bool) -> Vec<RecordBatch> {
    let phrases = ["alpha-query", "beta-search", "gamma-hit", "delta-café"];
    let mut batches = Vec::new();
    let num_batches = if scattered { 2 } else { 1 };
    for b in 0..num_batches {
        let mut uids = Vec::new();
        let mut phs: Vec<Option<&str>> = Vec::new();

        for rep in 0..200i64 {
            let base_uid = 42_000 + (rep % 5);
            for _ in 0..4 {
                uids.push(base_uid);
                phs.push(Some(""));
                uids.push(base_uid + 10_000);
                phs.push(if rep % 11 == 0 {
                    None
                } else {
                    Some(phrases[usize::try_from(rep).expect("pos") % phrases.len()])
                });
            }
        }

        if scattered {
            for g in 0..10_000i64 {
                let global_g = i64::from(b) * 10_000 + g;
                let main_uid = 1_000_000 + global_g * 997;
                let es_uid = 500_000_000 + global_g * 1_009;
                let p = if g % 19 == 0 {
                    None
                } else {
                    Some(phrases[usize::try_from(g).expect("pos") % phrases.len()])
                };
                uids.push(es_uid);
                phs.push(Some(""));
                uids.push(main_uid);
                phs.push(p);
                uids.push(es_uid);
                phs.push(Some(""));
                uids.push(main_uid);
                phs.push(p);
            }
        }

        batches.push(
            RecordBatch::try_new(
                Arc::clone(schema),
                vec![
                    Arc::new(Int64Array::from(uids)),
                    Arc::new(StringArray::from(phs)),
                ],
            )
            .expect("q16 batch"),
        );
    }
    batches
}

/// Verifies Q16 independent destination-stream RLE parity across both L2-only
/// and scattered modes, including tight-pool `ResourcesExhausted` OOM on the
/// scattered path with zero leaked bytes.
///
/// # Panics
///
/// Panics if Q16 parity, pool drain, or scattered OOM refusal fails.
async fn verify_q16_independent_rle_parity(vx_session: &VortexSession) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("phrase", DataType::Utf8, true),
    ]));
    let q16_sql = "SELECT user_id, phrase, COUNT(*) AS c \
                   FROM t GROUP BY user_id, phrase \
                   ORDER BY c DESC, user_id ASC, phrase ASC NULLS FIRST LIMIT 50";

    for scattered in [false, true] {
        let batches = build_q16_rle_batches(&schema, scattered);
        let ref_ctx = datafusion::prelude::SessionContext::new();
        ref_ctx
            .register_table(
                "t",
                Arc::new(
                    datafusion::datasource::MemTable::try_new(
                        Arc::clone(&schema),
                        vec![batches.clone()],
                    )
                    .expect("q16 ref memtable"),
                ),
            )
            .expect("register q16 ref");

        let file_bytes = write_dict_kernel_vortex_file(
            vx_session,
            &schema,
            &batches,
            4_096,
            4_096,
            128_000,
            &format!("test-q16-rle-{scattered}"),
        )
        .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path_str = format!("warehouse/q16-rle-{scattered}.vortex");
        warehouse
            .storage()
            .objects()
            .put(&Path::from(path_str.as_str()), file_bytes.clone().into())
            .await
            .expect("put q16 file");

        assert_dict_kernel_sql_parity(
            &warehouse,
            &ref_ctx,
            &schema,
            &path_str,
            file_bytes.len(),
            q16_sql,
            &format!("Q16 independent RLE (scattered={scattered})"),
        )
        .await;

        if scattered {
            let oom_pool = RecordingMemoryPool::new(64 * 1024);
            let err = run_front_coded_test_sql_result(
                Arc::clone(&warehouse),
                *FIXTURE_TENANT,
                Arc::clone(&schema),
                path_str,
                file_bytes.len(),
                q16_sql.to_owned(),
                Arc::clone(&oom_pool),
            )
            .await
            .expect_err("64 KiB pool must trigger ResourcesExhausted");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_))
                    || err.to_string().contains("Resources exhausted"),
                "expected ResourcesExhausted, got: {err}"
            );
            assert_eq!(
                oom_pool.reserved(),
                0,
                "Q16 OOM must settle pool.reserved() == 0"
            );
        }
    }
}

/// Verifies that:
/// 1. `DictByteLengthKernel` and `DictCharLengthKernel` return
///    dictionary-encoded `DictArray(codes, Primitive(U64))` with exact
///    nullability across all four `(codes, values)` nullability
///    combinations, FastLanes `BitPacked` codes, and O(1) cached
///    `CachedFrontCodedLengths` reuse across segments, with `pool.reserved() == 0`
///    on both success and tight-pool OOM.
/// 2. End-to-end Q27 SQL (`AVG(OCTET_LENGTH(url))` and `AVG(LENGTH(url))`)
///    with NULLs and multi-byte UTF-8 matches DataFusion exactly with
///    `pool.reserved() == 0`.
/// 3. `ingest_fixed_plus_str_flat_dict_count_only` preserves exact Q16
///    parity under independent destination-stream RLE (`main` vs `es`) in
///    both L2 and scattered modes with interleaved empty strings, non-empty
///    strings, and NULLs, settling `pool.reserved() == 0` on success and OOM.
///
/// # Panics
///
/// Panics if any test fixture setup, SQL execution, memory-pool accounting,
/// or parity assertion fails.
#[tokio::test]
async fn dict_length_kernel_returns_dict_array_and_composite_independent_rle_parity() {
    let vx_session = oracle_vortex_session();
    let (dict_entries, non_null_entries) = build_dict_return_test_entries();
    let num_rows = 1_024usize;
    let codes_vec: Vec<u32> = (0..num_rows)
        .map(|r| u32::try_from((r * 29 + 3) % dict_entries.len()).expect("code fits"))
        .collect();

    let (charged_pool, charged_session) = make_bound_attempt_session(&vx_session, 4 * 1024 * 1024);
    let mut charged_ctx = charged_session.create_execution_ctx();

    for flags in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, true, true),
    ] {
        verify_dict_return_nullability_case(
            &mut charged_ctx,
            &charged_pool,
            &codes_vec,
            &dict_entries,
            &non_null_entries,
            flags,
        );
    }

    verify_dict_return_tight_oom(&vx_session, &codes_vec, &dict_entries);
    verify_cached_front_coded_lengths_concurrent_u64_init();
    verify_dict_return_q27_sql_parity(&vx_session, &dict_entries).await;
    verify_q16_independent_rle_parity(&vx_session).await;
}
