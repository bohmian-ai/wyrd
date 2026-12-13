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
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use bytes::Bytes;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    use crate::oracle::vortex_engine::dict_eval::SharedDictEvalRegistry;
    use crate::storage::file_cache::extract_retained_flat_dict_any;
    use crate::tables::fields::PARQUET_FIELD_ID;

    // --- Part 1: Direct FrontCodedDictCache length/emptiness decode (ASCII + UTF-8 + NULLs + refusal + single-flight) ---
    let session = oracle_vortex_session().fork();
    let mut exec_ctx = session.create_execution_ctx();

    let long_ascii_prefix = "https://cdn.example.invalid/assets/v2/region-us-east-1/tenant-shard-0042/bucket-alpha/long-shared-prefix-segment-exceeding-127-bytes/";
    assert!(long_ascii_prefix.len() > 130);
    let long_utf8_prefix = "https://cdn.example.invalid/assets/v2/café-über/日本語パス/long-shared-utf8-prefix-segment-exceeding-127-bytes-for-extended-header/";
    assert!(long_utf8_prefix.len() > 130);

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
            k if k % 5 == 0 => Some(format!("{long_utf8_prefix}🚀-launch-{k:04}")),
            k if k % 3 == 0 => Some(format!("{long_utf8_prefix}日本語-{k:04}")),
            k => Some(format!("{long_utf8_prefix}café-{k:04}")),
        };
        ascii_entries.push(ascii_val);
        utf8_entries.push(utf8_val);
    }
    let ascii_refs: Vec<Option<&str>> = ascii_entries.iter().map(Option::as_deref).collect();
    let utf8_refs: Vec<Option<&str>> = utf8_entries.iter().map(Option::as_deref).collect();

    let ascii_fc = encode_front_coded_test_utf8(&ascii_refs);
    let utf8_fc = encode_front_coded_test_utf8(&utf8_refs);

    let obj_ascii = ObjectIdentity::from_path("tenant/l1-ascii.vortex", None);
    let obj_utf8 = ObjectIdentity::from_path("tenant/l1-utf8.vortex", None);
    let id_ascii = SegmentIdentity {
        tenant_id: *FIXTURE_TENANT,
        object: obj_ascii,
        segment_id: 11,
    };
    let id_utf8 = SegmentIdentity {
        tenant_id: *FIXTURE_TENANT,
        object: obj_utf8,
        segment_id: 12,
    };
    let tag_fc = |arr: vortex::array::ArrayRef,
                  seg_id: SegmentIdentity,
                  path_str: &str,
                  ctx: &mut vortex::array::ExecutionCtx| {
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
    };
    let tagged_ascii = tag_fc(ascii_fc, id_ascii, "tenant/l1-ascii.vortex", &mut exec_ctx);
    let tagged_utf8 = tag_fc(utf8_fc, id_utf8, "tenant/l1-utf8.vortex", &mut exec_ctx);

    let pool = RecordingMemoryPool::new(32 * 1024 * 1024);
    let file_cache = Arc::new(ImmutableFileCache::new(4 * 1024 * 1024, None));
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&pool) as Arc<dyn MemoryPool>));
    attempt.bind_length_only_cols([
        (701, FrontCodedLengthDemand::ByteLengthsAndEmptiness),
        (702, FrontCodedLengthDemand::CharLengthsAndEmptiness),
    ]);
    let dict_slices = Arc::new(RwLock::new(HashMap::from([
        ((obj_ascii, 11), (701, 0)),
        ((obj_utf8, 12), (702, 0)),
    ])));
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
    assert!(
        ascii_lens.is_ascii(),
        "pure ASCII dictionary must use zero-copy byte_lengths for char_lengths"
    );
    assert!(
        Arc::ptr_eq(ascii_lens.byte_lengths(), ascii_lens.char_lengths()),
        "ASCII char_lengths must share byte_lengths Arc zero-copy"
    );
    assert_eq!(ascii_lens.empty_code(), Some(0));
    assert_eq!(ascii_lens.empty_count(), 1);
    for (idx, expected) in ascii_refs.iter().enumerate() {
        match expected {
            None => {
                assert!(
                    !ascii_lens
                        .validity()
                        .expect("nullable ASCII mask")
                        .value(idx),
                    "ASCII slot {idx} must be NULL"
                );
                assert_eq!(ascii_lens.byte_lengths()[idx], 0);
                assert_eq!(ascii_lens.char_lengths()[idx], 0);
            }
            Some(s) => {
                assert!(
                    ascii_lens
                        .validity()
                        .expect("nullable ASCII mask")
                        .value(idx),
                    "ASCII slot {idx} must be valid"
                );
                assert_eq!(ascii_lens.byte_lengths()[idx] as usize, s.len());
                assert_eq!(ascii_lens.char_lengths()[idx] as usize, s.chars().count());
            }
        }
    }

    let utf8_lens = extract_front_coded_lengths(&decoded_utf8)
        .expect("UTF-8 array must expose CachedFrontCodedLengths");
    assert!(
        !utf8_lens.is_ascii(),
        "multi-byte UTF-8 dictionary must compute distinct char_lengths"
    );
    assert_eq!(utf8_lens.empty_code(), Some(0));
    assert_eq!(utf8_lens.empty_count(), 1);
    for (idx, expected) in utf8_refs.iter().enumerate() {
        match expected {
            None => {
                assert!(
                    !utf8_lens
                        .validity()
                        .expect("nullable UTF-8 mask")
                        .value(idx),
                    "UTF-8 slot {idx} must be NULL"
                );
                assert_eq!(utf8_lens.byte_lengths()[idx], 0);
                assert_eq!(utf8_lens.char_lengths()[idx], 0);
            }
            Some(s) => {
                assert!(
                    utf8_lens
                        .validity()
                        .expect("nullable UTF-8 mask")
                        .value(idx),
                    "UTF-8 slot {idx} must be valid"
                );
                assert_eq!(utf8_lens.byte_lengths()[idx] as usize, s.len());
                assert_eq!(utf8_lens.char_lengths()[idx] as usize, s.chars().count());
            }
        }
    }

    // Concurrent async calls for the same key hit lengths_cache with 0 extra decodes.
    let (r1, r2) = tokio::join!(
        cache.decode_front_coded_async(tagged_utf8.clone(), &session),
        cache.decode_front_coded_async(tagged_utf8.clone(), &session),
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

    // SharedDictEvalRegistry consumes CachedFrontCodedLengths zero-copy.
    let eval_pool: Arc<dyn MemoryPool> = RecordingMemoryPool::new(16 * 1024 * 1024);
    let shared_eval = SharedDictEvalRegistry::new(&eval_pool);
    let reg_bytes = shared_eval
        .get_or_compute_byte_lengths(&decoded_utf8, &mut exec_ctx)
        .expect("registry byte_lengths")
        .expect("some byte_lengths");
    let reg_chars = shared_eval
        .get_or_compute_char_lengths(&decoded_utf8, &mut exec_ctx)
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

    drop(r1);
    drop(r2);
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

    // Forced memory-pool refusal: tiny pool refuses BEFORE allocating lengths, 0 FlatDict builds.
    let tight_pool = RecordingMemoryPool::new(64);
    let tight_attempt = VortexAttemptContext::new();
    tight_attempt.bind(None, Some(Arc::clone(&tight_pool) as Arc<dyn MemoryPool>));
    tight_attempt.bind_length_only_cols([(701, FrontCodedLengthDemand::ByteLengthsAndEmptiness)]);
    let tight_cache = FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        tight_attempt,
        Arc::clone(&dict_slices),
    );
    let refusal = tight_cache.decode_front_coded(tagged_ascii, &mut exec_ctx);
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

    // --- Part 2: End-to-end Q27-shaped VortexAggregateExec SQL parity over real front-coded files ---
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
    let make_batch = |offset: usize, len: usize| {
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(
                    (0..len)
                        .map(|i| {
                            let g = (i + offset) % 12;
                            // Mix dense and sparse CounterIDs (> 131,072 span).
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
                            k if k % 4 == 0 => Some(format!("{long_utf8_prefix}🚀-{k:02}")),
                            k if k % 3 == 0 => Some(format!("{long_utf8_prefix}日本語-{k:02}")),
                            k => Some(format!("{long_utf8_prefix}café-{k:02}")),
                        })
                        .collect::<Vec<_>>(),
                )),
            ],
        )
        .expect("q27 batch")
    };

    let batches = vec![make_batch(0, 8_192), make_batch(8_192, 8_192)];
    let storage = storage_schema(&schema);
    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let strategy = WriteStrategyBuilder::from_session(&vx_session)
        .with_row_block_size(8_192)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(8_192)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: 8_192,
            },
            probe_len: 8_192,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(8_192),
            sort_values: true,
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(&vx_session)
                .with_compact()
                .exclude_zstd(),
        )
        .build();
    let mut dtype_opt = None;
    let mut v_batches = Vec::with_capacity(batches.len());
    for b in &batches {
        let arr = vx_session
            .arrow()
            .from_arrow_record_batch(b.clone(), &storage)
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
    let seal = crate::vortex::VortexSeal::new(
        &schema,
        "test-front-coded-length-only".to_owned(),
        *FIXTURE_TENANT,
        None,
    );
    let _ = writer
        .finish_with_metadata(seal.segments().expect("seal segments"))
        .await
        .expect("finish");
    let file_bytes = Bytes::from(sink);

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let path_str = "warehouse/front-coded-length-only.vortex".to_owned();
    warehouse
        .storage()
        .objects()
        .put(
            &object_store::path::Path::from(path_str.as_str()),
            file_bytes.clone().into(),
        )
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
                datafusion::datasource::MemTable::try_new(Arc::clone(&schema), vec![batches])
                    .expect("memtable"),
            ),
        )
        .expect("register ref table");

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
            Arc::clone(&warehouse),
            Arc::clone(&schema),
            path_str.clone(),
            file_bytes.len(),
            (*sql).to_owned(),
            Arc::clone(&q_pool),
        )
        .await;
        let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
            .expect("format actual")
            .to_string();
        assert_eq!(
            actual_str, expected_str,
            "length-only query {q_idx} must match DataFusion SQL exactly"
        );
        assert_eq!(
            q_pool.reserved(),
            0,
            "length-only query {q_idx} must settle pool.reserved() == 0"
        );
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

    // Mixed byte + character length query over non-ASCII UTF-8 must fall
    // back cleanly to full decode and produce exact SQL parity with 0 leaks.
    let mixed_sql = "SELECT counter_id, SUM(length(url_utf8)) AS cl, SUM(bit_length(url_utf8)) AS bits FROM t WHERE url_utf8 <> '' GROUP BY counter_id ORDER BY counter_id";
    let expected_mixed = ref_ctx
        .sql(mixed_sql)
        .await
        .expect("ref mixed sql")
        .collect()
        .await
        .expect("ref mixed collect");
    let q_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
    let actual_mixed = run_front_coded_test_sql(
        Arc::clone(&warehouse),
        Arc::clone(&schema),
        path_str,
        file_bytes.len(),
        mixed_sql.to_owned(),
        Arc::clone(&q_pool),
    )
    .await;
    assert_eq!(
        arrow::util::pretty::pretty_format_batches(&actual_mixed)
            .expect("format actual mixed")
            .to_string(),
        arrow::util::pretty::pretty_format_batches(&expected_mixed)
            .expect("format expected mixed")
            .to_string(),
        "mixed Unicode length + bit_length query must preserve exact SQL parity"
    );
    assert_eq!(
        q_pool.reserved(),
        0,
        "mixed Unicode length + bit_length query must settle pool.reserved() == 0"
    );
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
    use arrow::array::{Float64Array, Int32Array, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use vortex::array::VortexSessionExecute as _;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    use crate::oracle::vortex_engine::key_layout::FixedKeyCol;
    use crate::oracle::vortex_engine::vector::{
        DecodedSegment, DictValuesCache, PackColMode, VortexColumn, pack_fixed_col_into_u128,
        resolve_f64_segment, resolve_i64_segment, resolve_u64_segment,
    };
    use crate::vortex::storage_schema;

    let schema = Arc::new(Schema::new(vec![
        Field::new("counter_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));

    // 2,400 distinct URLs (including ASCII, multi-byte UTF-8, and empty
    // string) so dictionary cardinality exceeds a 2,048-row batch slice
    // while still compressing cleanly as a front-coded dictionary.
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

    // 20 batches x 2,048 rows = 40,960 rows across 400 wide sparse
    // CounterIDs (spanning > 10M, well beyond dense u32 range).
    let mut batches = Vec::with_capacity(20);
    for b in 0..20usize {
        let mut cids = Vec::with_capacity(2_048);
        let mut urls = Vec::with_capacity(2_048);
        for r in 0..2_048usize {
            let g = b * 2_048 + r;
            let group = i32::try_from(g % 400).expect("group fits");
            cids.push(100_000 + group * 25_013);
            let url_idx = if g.is_multiple_of(13) {
                0 // empty string ""
            } else if g.is_multiple_of(19) {
                1 // NULL
            } else {
                2 + ((g * 37 + b * 13) % 2_400)
            };
            urls.push(dict_pool[url_idx].as_deref());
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

    let vx_session = oracle_vortex_session();
    let storage = storage_schema(&schema);
    let strategy = WriteStrategyBuilder::from_session(&vx_session)
        .with_row_block_size(2_048)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(2_048)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: 8_192,
            },
            probe_len: 8_192,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(40_960),
            sort_values: true,
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(&vx_session)
                .with_compact()
                .exclude_zstd(),
        )
        .build();
    let mut dtype_opt = None;
    let mut v_batches = Vec::with_capacity(batches.len());
    for b in &batches {
        let arr = vx_session
            .arrow()
            .from_arrow_record_batch(b.clone(), &storage)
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
    let seal = crate::vortex::VortexSeal::new(
        &schema,
        "test-q27-dict-length-lane".to_owned(),
        *FIXTURE_TENANT,
        None,
    );
    let _ = writer
        .finish_with_metadata(seal.segments().expect("seal segments"))
        .await
        .expect("finish");
    let file_bytes = Bytes::from(sink);

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let path_str = "warehouse/q27-dict-length-lane.vortex".to_owned();
    warehouse
        .storage()
        .objects()
        .put(
            &object_store::path::Path::from(path_str.as_str()),
            file_bytes.clone().into(),
        )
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
                datafusion::datasource::MemTable::try_new(Arc::clone(&schema), vec![batches])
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
            Arc::clone(&warehouse),
            Arc::clone(&schema),
            path_str.clone(),
            file_bytes.len(),
            (*sql).to_owned(),
            Arc::clone(&q_pool),
        )
        .await;
        let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
            .expect("format actual")
            .to_string();
        assert_eq!(
            actual_str, expected_str,
            "Q27 query {q_idx} must match DataFusion SQL exactly"
        );
        assert_eq!(
            q_pool.reserved(),
            0,
            "Q27 query {q_idx} must settle pool.reserved() == 0"
        );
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

    // Verify DictByteLengthKernel and DictCharLengthKernel fire directly
    // on `oracle_vortex_session()` when `values.len() > codes.len()`
    // (the ClickBench Q27 regime where Vortex's built-in scalar-fn
    // dictionary pushdown declines).
    {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
        use vortex::array::validity::Validity;
        use vortex::expr::{ArrayExprExt as _, byte_length, char_length, root};

        let mut exec_ctx = vx_session.create_execution_ctx();
        let values_vec: Vec<Option<&str>> = dict_pool.iter().map(Option::as_deref).collect();
        let values_arr = VarBinViewArray::from_iter_nullable_str(values_vec).into_array();
        // 512 codes < 2,402 dictionary values -> values.len() > codes.len().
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
        let hits_after = dict_length_kernel_hits();
        assert!(
            hits_after >= hits_before + 2,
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
            let code_valid = !r.is_multiple_of(31);
            let expected = if code_valid {
                dict_pool[code as usize].as_deref()
            } else {
                None
            };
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

        // Verify memory-pool admission, lifetime binding, and OOM rejection
        // for DictByteLengthKernel, DictCharLengthKernel, and VarBinByteLengthKernel.
        {
            use vortex::array::arrays::VarBinArray;

            let charged_pool = RecordingMemoryPool::new(1024 * 1024);
            let charged_attempt = Arc::new(VortexAttemptContext::new());
            charged_attempt.bind(
                None,
                Some(Arc::clone(&charged_pool)
                    as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let charged_session = vx_session
                .fork()
                .with_some(VortexAttemptSession(Arc::clone(&charged_attempt)));
            let mut charged_ctx = charged_session.create_execution_ctx();

            let charged_bl = dict_arr
                .clone()
                .apply(&byte_length(root()))
                .expect("apply charged dict byte_length")
                .execute::<PrimitiveArray>(&mut charged_ctx)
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
                .execute::<PrimitiveArray>(&mut charged_ctx)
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
            let vb_arr = VarBinArray::from_nullable_strs(
                vb_vals.iter().map(Option::as_deref).collect::<Vec<_>>(),
            )
            .into_array();
            let charged_vb = vb_arr
                .clone()
                .apply(&byte_length(root()))
                .expect("apply charged varbin byte_length")
                .execute::<PrimitiveArray>(&mut charged_ctx)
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

            // Tight rejecting pool must fail both kernels cleanly with 0 leaked bytes.
            let tiny_pool = RecordingMemoryPool::new(128);
            let tiny_attempt = Arc::new(VortexAttemptContext::new());
            tiny_attempt.bind(
                None,
                Some(Arc::clone(&tiny_pool)
                    as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let tiny_session = vx_session
                .fork()
                .with_some(VortexAttemptSession(Arc::clone(&tiny_attempt)));
            let mut tiny_ctx = tiny_session.create_execution_ctx();

            let dict_bl_oom = dict_arr
                .clone()
                .apply(&byte_length(root()))
                .expect("apply oom dict byte_length")
                .execute::<PrimitiveArray>(&mut tiny_ctx);
            assert!(
                dict_bl_oom.is_err(),
                "DictByteLengthKernel must reject allocation exceeding query memory pool"
            );
            assert_eq!(
                tiny_pool.reserved(),
                0,
                "DictByteLengthKernel OOM must leave pool.reserved() == 0"
            );

            let dict_cl_oom = dict_arr
                .apply(&char_length(root()))
                .expect("apply oom dict char_length")
                .execute::<PrimitiveArray>(&mut tiny_ctx);
            assert!(
                dict_cl_oom.is_err(),
                "DictCharLengthKernel must reject allocation exceeding query memory pool"
            );
            assert_eq!(
                tiny_pool.reserved(),
                0,
                "DictCharLengthKernel OOM must leave pool.reserved() == 0"
            );

            let vb_oom = vb_arr
                .apply(&byte_length(root()))
                .expect("apply oom varbin byte_length")
                .execute::<PrimitiveArray>(&mut tiny_ctx);
            assert!(
                vb_oom.is_err(),
                "VarBinByteLengthKernel must reject allocation exceeding query memory pool"
            );
            assert_eq!(
                tiny_pool.reserved(),
                0,
                "VarBinByteLengthKernel OOM must leave pool.reserved() == 0"
            );

            // FastLanes BitPacked dictionary codes on a pool large enough
            // for mask + output (8 * 512 + mask_bytes) but NOT large enough
            // for the FastLanes unpack scratch reservation must fail cleanly
            // with 0 leaked bytes, and succeed with exact parity on a
            // sufficient pool.
            let prim_codes = PrimitiveArray::new(
                vortex::buffer::Buffer::from(codes_vec.clone()),
                Validity::NonNullable,
            );
            let packed_codes = vortex::encodings::fastlanes::BitPackedData::encode(
                &prim_codes.into_array(),
                12,
                &mut exec_ctx,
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

            // Budget fits mask + 8 * 512 output (~4.5 KiB) but not the
            // >= 4 KiB FastLanes unpack scratch reservation on top.
            let tight_unpack_pool = RecordingMemoryPool::new(512 * 8 + 1024);
            let tight_unpack_attempt = Arc::new(VortexAttemptContext::new());
            tight_unpack_attempt.bind(
                None,
                Some(Arc::clone(&tight_unpack_pool)
                    as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let tight_unpack_session = vx_session
                .fork()
                .with_some(VortexAttemptSession(Arc::clone(&tight_unpack_attempt)));
            let mut tight_unpack_ctx = tight_unpack_session.create_execution_ctx();
            let packed_oom = packed_dict
                .clone()
                .apply(&byte_length(root()))
                .expect("apply packed dict byte_length")
                .execute::<PrimitiveArray>(&mut tight_unpack_ctx);
            assert!(
                packed_oom.is_err(),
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
                .execute::<PrimitiveArray>(&mut charged_ctx)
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
    }

    // Direct parity check for hoisted ArrowFallback fast paths in
    // `pack_fixed_col_into_u128` and `resolve_{i64,u64,f64}_segment`.
    let mut exec_ctx = vx_session.create_execution_ctx();
    let mut dict_cache = DictValuesCache::default();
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
    let seg = DecodedSegment {
        len: 3,
        columns: vec![
            VortexColumn::ArrowFallback {
                array: Arc::clone(&i32_arr),
                offset: 1,
                len: 3,
            },
            VortexColumn::ArrowFallback {
                array: Arc::clone(&i64_arr),
                offset: 1,
                len: 3,
            },
            VortexColumn::ArrowFallback {
                array: Arc::clone(&f64_arr),
                offset: 1,
                len: 3,
            },
        ],
    };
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
    use arrow::array::{Int32Array, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use datafusion::error::DataFusionError;
    use vortex::array::IntoArray as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::dict::DictArraySlotsExt as _;
    use vortex::array::arrays::{Dict, DictArray, Primitive, PrimitiveArray, VarBinViewArray};
    use vortex::array::dtype::{DType, Nullability, PType};
    use vortex::array::validity::Validity;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::expr::{ArrayExprExt as _, byte_length, char_length, root};
    use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    use crate::vortex::storage_schema;

    let vx_session = oracle_vortex_session();
    let dict_entries: Vec<Option<String>> = (0..2_400usize)
        .map(|i| match i {
            0 => Some(String::new()),
            1 => None,
            _ if i % 7 == 0 => Some(format!("https://ex.io/café/日本語/{i:04}")),
            _ => Some(format!("https://example.org/p/{i:04}/item")),
        })
        .collect();
    let non_null_entries: Vec<String> = (0..2_400usize)
        .map(|i| {
            if i == 0 {
                String::new()
            } else if i % 7 == 0 {
                format!("https://ex.io/café/日本語/{i:04}")
            } else {
                format!("https://example.org/p/{i:04}/item")
            }
        })
        .collect();

    // 1,024 codes over 2,400 values: values.len() > codes.len() (so Vortex's
    // built-in pushdown declines and DictByteLengthKernel / DictCharLengthKernel
    // fire), while dict_len <= codes.len() * 4 (so both kernels return DictArray).
    let num_rows = 1_024usize;
    let codes_vec: Vec<u32> = (0..num_rows)
        .map(|r| u32::try_from((r * 29 + 3) % dict_entries.len()).expect("code fits"))
        .collect();

    let charged_pool = RecordingMemoryPool::new(4 * 1024 * 1024);
    let charged_attempt = Arc::new(VortexAttemptContext::new());
    charged_attempt.bind(
        None,
        Some(Arc::clone(&charged_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
    );
    let charged_session = vx_session
        .fork()
        .with_some(VortexAttemptSession(Arc::clone(&charged_attempt)));
    let mut charged_ctx = charged_session.create_execution_ctx();

    // Test all 4 combinations of (codes_nullable, values_nullable), plus BitPacked codes.
    for &(codes_nullable, values_nullable, bitpack_codes) in &[
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, true, true),
    ] {
        let base_codes = PrimitiveArray::new(
            vortex::buffer::Buffer::from(codes_vec.clone()),
            if codes_nullable {
                Validity::from_iter((0..num_rows).map(|r| !r.is_multiple_of(37)))
            } else {
                Validity::NonNullable
            },
        )
        .into_array();
        let codes_arr = if bitpack_codes {
            vortex::encodings::fastlanes::BitPackedData::encode(&base_codes, 12, &mut charged_ctx)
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
        let dict_arr = DictArray::try_new(codes_arr, values_arr)
            .expect("dict array")
            .into_array();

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
            .execute::<vortex::array::ArrayRef>(&mut charged_ctx)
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
            .execute::<vortex::array::ArrayRef>(&mut charged_ctx)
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

        // Verify exact row-by-row values and nullability parity.
        let bl_prim = bl_arr
            .clone()
            .execute::<PrimitiveArray>(&mut charged_ctx)
            .expect("canon bl");
        let cl_prim = cl_arr
            .clone()
            .execute::<PrimitiveArray>(&mut charged_ctx)
            .expect("canon cl");
        let bl_mask = bl_prim
            .validity()
            .expect("bl validity")
            .execute_mask(num_rows, &mut charged_ctx)
            .expect("bl mask");
        let cl_mask = cl_prim
            .validity()
            .expect("cl validity")
            .execute_mask(num_rows, &mut charged_ctx)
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

        drop(bl_prim);
        drop(cl_prim);
        drop(bl_arr);
        drop(cl_arr);
        assert_eq!(
            charged_pool.reserved(),
            0,
            "pool.reserved() must return to 0 after dropping DictArray length outputs"
        );
    }

    // Tight-pool OOM on DictArray return path must fail cleanly with 0 leaked bytes.
    {
        let tiny_pool = RecordingMemoryPool::new(512);
        let tiny_attempt = Arc::new(VortexAttemptContext::new());
        tiny_attempt.bind(
            None,
            Some(Arc::clone(&tiny_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        );
        let tiny_session = vx_session
            .fork()
            .with_some(VortexAttemptSession(Arc::clone(&tiny_attempt)));
        let mut tiny_ctx = tiny_session.create_execution_ctx();
        let codes_arr = PrimitiveArray::new(
            vortex::buffer::Buffer::from(codes_vec.clone()),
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

    // Concurrent 2-reader tight-pool test on CachedFrontCodedLengths::get_or_build_u64_values:
    // pool budget fits only ONE u64 dictionary buffer (not two), proving cold-path
    // initialization is serialized and concurrent readers share the single reservation.
    {
        let dict_len = 2_048usize;
        let byte_lens: Arc<[u32]> = Arc::from(
            (0..dict_len)
                .map(|i| u32::try_from(4 + (i % 64)).expect("len fits"))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let cached_fc = Arc::new(CachedFrontCodedLengths {
            byte_lengths: byte_lens,
            char_lengths: None,
            validity: None,
            empty_code: None,
            empty_count: 0,
            byte_lengths_u64: std::sync::OnceLock::new(),
            char_lengths_u64: std::sync::OnceLock::new(),
            u64_init_lock: std::sync::Mutex::new(()),
            _reservation: None,
        });
        // Budget fits 1x (2_048 * 8 = 16,384 B) but strictly < 2x (32,768 B).
        let single_buf_pool = RecordingMemoryPool::new(dict_len * std::mem::size_of::<u64>());
        let single_attempt = Arc::new(VortexAttemptContext::new());
        single_attempt.bind(
            None,
            Some(Arc::clone(&single_buf_pool)
                as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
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

    // End-to-end Q27 SQL parity over front-coded Vortex file (verifying O(1)
    // CachedFrontCodedLengths DictArray reuse across segments + 0 flat_dict_builds).
    {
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
        let storage = storage_schema(&schema);
        let strategy = WriteStrategyBuilder::from_session(&vx_session)
            .with_row_block_size(2_048)
            .with_data_block_target_bytes(None)
            .with_segment_row_multiple(2_048)
            .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
            .with_dict_options(DictLayoutOptions {
                constraints: DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: 4_096,
                },
                probe_len: 4_096,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(16_384),
                sort_values: true,
            })
            .with_btrblocks_builder(
                BtrBlocksCompressorBuilder::from_session(&vx_session)
                    .with_compact()
                    .exclude_zstd(),
            )
            .build();
        let mut dtype_opt = None;
        let mut v_batches = Vec::with_capacity(batches.len());
        for b in &batches {
            let arr = vx_session
                .arrow()
                .from_arrow_record_batch(b.clone(), &storage)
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
        let seal = crate::vortex::VortexSeal::new(
            &schema,
            "test-dict-return-q27".to_owned(),
            *FIXTURE_TENANT,
            None,
        );
        let _ = writer
            .finish_with_metadata(seal.segments().expect("seal segments"))
            .await
            .expect("finish");
        let file_bytes = Bytes::from(sink);

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path_str = "warehouse/dict-return-q27.vortex".to_owned();
        warehouse
            .storage()
            .objects()
            .put(
                &object_store::path::Path::from(path_str.as_str()),
                file_bytes.clone().into(),
            )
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
                    datafusion::datasource::MemTable::try_new(Arc::clone(&schema), vec![batches])
                        .expect("memtable"),
                ),
            )
            .expect("register ref table");

        for sql in [
            "SELECT counter_id, AVG(OCTET_LENGTH(url)) AS l, COUNT(*) AS c \
             FROM t WHERE url <> '' GROUP BY counter_id HAVING COUNT(*) > 5 \
             ORDER BY l DESC, counter_id ASC LIMIT 25",
            "SELECT counter_id, AVG(LENGTH(url)) AS l, COUNT(*) AS c \
             FROM t WHERE url <> '' GROUP BY counter_id HAVING COUNT(*) > 5 \
             ORDER BY l DESC, counter_id ASC LIMIT 25",
        ] {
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
                Arc::clone(&warehouse),
                Arc::clone(&schema),
                path_str.clone(),
                file_bytes.len(),
                sql.to_owned(),
                Arc::clone(&q_pool),
            )
            .await;
            let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
                .expect("format actual")
                .to_string();
            assert_eq!(actual_str, expected_str, "Q27 parity mismatch for {sql}");
            assert_eq!(q_pool.reserved(), 0, "Q27 must settle pool.reserved() == 0");
        }
        assert_eq!(
            wh_file_cache.dict_hot_path_stats().flat_dict_builds,
            0,
            "Q27 DictArray length path must perform 0 FlatDict string expansions"
        );
    }

    // Q16 independent destination-stream RLE parity on `ingest_fixed_plus_str_flat_dict_count_only`
    // across both L2-only and scattered modes with interleaved empty/non-empty/NULL rows.
    {
        let schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("phrase", DataType::Utf8, true),
        ]));
        let phrases = ["alpha-query", "beta-search", "gamma-hit", "delta-café"];

        // Build L2-scale batch (interleaved empty + non-empty runs that stay in L2)
        // and scattered-scale batches (> 16,384 groups in both `main` and `es`).
        let build_q16_batches = |scattered: bool| -> Vec<RecordBatch> {
            let mut batches = Vec::new();
            let num_batches = if scattered { 2 } else { 1 };
            for b in 0..num_batches {
                let mut uids = Vec::new();
                let mut phs: Vec<Option<&str>> = Vec::new();

                // Interleaved pattern: (U1, ""), (U2, "alpha"), (U1, ""), (U2, "alpha")
                // specifically exercising independent `main` vs `es` RLE coalescing!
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
                    // Overflow both `main` and `es` past INGEST_L2_MAX_ENTRIES (16,384).
                    for g in 0..10_000i64 {
                        let global_g = i64::from(b) * 10_000 + g;
                        let main_uid = 1_000_000 + global_g * 997;
                        let es_uid = 500_000_000 + global_g * 1_009;
                        let p = if g % 19 == 0 {
                            None
                        } else {
                            Some(phrases[usize::try_from(g).expect("pos") % phrases.len()])
                        };
                        // Interleave es and main rows so each stream maintains its own run.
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
                        Arc::clone(&schema),
                        vec![
                            Arc::new(Int64Array::from(uids)),
                            Arc::new(StringArray::from(phs)),
                        ],
                    )
                    .expect("q16 batch"),
                );
            }
            batches
        };

        let q16_sql = "SELECT user_id, phrase, COUNT(*) AS c \
                       FROM t GROUP BY user_id, phrase \
                       ORDER BY c DESC, user_id ASC, phrase ASC NULLS FIRST LIMIT 50";

        for scattered in [false, true] {
            let batches = build_q16_batches(scattered);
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
            let expected = ref_ctx
                .sql(q16_sql)
                .await
                .expect("q16 ref sql")
                .collect()
                .await
                .expect("q16 ref collect");
            let expected_str = arrow::util::pretty::pretty_format_batches(&expected)
                .expect("format q16 expected")
                .to_string();

            let storage = storage_schema(&schema);
            let strategy = WriteStrategyBuilder::from_session(&vx_session)
                .with_row_block_size(4_096)
                .with_data_block_target_bytes(None)
                .with_segment_row_multiple(4_096)
                .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
                .with_dict_options(DictLayoutOptions {
                    constraints: DictLayoutConstraints {
                        max_bytes: 64 << 20,
                        max_len: 4_096,
                    },
                    probe_len: 4_096,
                    strings_only: true,
                    max_ndv_ratio: Some(0.65),
                    max_rows: Some(128_000),
                    sort_values: true,
                })
                .with_btrblocks_builder(
                    BtrBlocksCompressorBuilder::from_session(&vx_session)
                        .with_compact()
                        .exclude_zstd(),
                )
                .build();
            let mut dtype_opt = None;
            let mut v_batches = Vec::with_capacity(batches.len());
            for b in &batches {
                let arr = vx_session
                    .arrow()
                    .from_arrow_record_batch(b.clone(), &storage)
                    .expect("q16 arrow to vortex");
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
                writer.push(arr).await.expect("push q16 batch");
            }
            let seal = crate::vortex::VortexSeal::new(
                &schema,
                format!("test-q16-rle-{scattered}"),
                *FIXTURE_TENANT,
                None,
            );
            let _ = writer
                .finish_with_metadata(seal.segments().expect("seal segments"))
                .await
                .expect("finish q16");
            let file_bytes = Bytes::from(sink);

            let dir = tempfile::tempdir().expect("tempdir");
            let log = Arc::new(ReadLog::default());
            let warehouse = logged_warehouse(dir.path(), &log);
            let path_str = format!("warehouse/q16-rle-{scattered}.vortex");
            warehouse
                .storage()
                .objects()
                .put(
                    &object_store::path::Path::from(path_str.as_str()),
                    file_bytes.clone().into(),
                )
                .await
                .expect("put q16 file");

            let q_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
            let actual = run_front_coded_test_sql(
                Arc::clone(&warehouse),
                Arc::clone(&schema),
                path_str.clone(),
                file_bytes.len(),
                q16_sql.to_owned(),
                Arc::clone(&q_pool),
            )
            .await;
            let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
                .expect("format q16 actual")
                .to_string();
            assert_eq!(
                actual_str, expected_str,
                "Q16 independent RLE parity mismatch (scattered={scattered})"
            );
            assert_eq!(
                q_pool.reserved(),
                0,
                "Q16 must settle pool.reserved() == 0 (scattered={scattered})"
            );

            if scattered {
                // Tight-pool OOM on scattered Q16 must fail cleanly with 0 leaked bytes.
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
}
