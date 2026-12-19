/// Verifies parallel global `COUNT(DISTINCT)` and parallel 64-sub-bucket skewed
/// grouped `COUNT(DISTINCT)` parity across integer and string value types.
#[tokio::test]
async fn parallel_count_distinct_global_and_skewed_grouped_parity() {
    // 1. Global parallel COUNT(DISTINCT) over multiple Vortex files with NULLs and `""`.
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, false),
        Field::new("uid", DataType::Int64, true),
        Field::new("tag", DataType::Utf8View, true),
    ]));
    let build_batch = |offset: i32, count: i32| -> RecordBatch {
        let g: Vec<i32> = (0..count)
            .map(|i| if i % 5 == 0 { 0 } else { (i % 7) + 1 })
            .collect();
        let uid: Vec<Option<i64>> = (0..count)
            .map(|i| {
                if i % 11 == 0 {
                    None
                } else {
                    Some(i64::from((offset + i) % 9_000))
                }
            })
            .collect();
        let tag: Vec<Option<String>> = (0..count)
            .map(|i| match i % 13 {
                0 => None,
                1 => Some(String::new()),
                _ => Some(format!("tag_{}", (offset + i) % 3_500)),
            })
            .collect();
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(g)),
                Arc::new(Int64Array::from(uid)),
                Arc::new(arrow::array::StringViewArray::from(tag)),
            ],
        )
        .expect("batch")
    };
    let ctx = setup_vortex_table(
        &[build_batch(0, 12_000), build_batch(6_000, 12_000)],
        4,
        None,
    )
    .await;

    assert_sql_parity(
        &ctx,
        "SELECT COUNT(DISTINCT uid), COUNT(DISTINCT tag), COUNT(*) FROM t",
        "layout=Empty",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT uid), COUNT(DISTINCT tag), COUNT(*) FROM t GROUP BY g ORDER BY g",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies hoisted same-dict co-pre-aggregation and L2 buffer reuse across
/// `INGEST_L2_MAX_ENTRIES` flush with `COUNT(*)`, `AVG`, `MIN`, and `MAX` bytes.
#[tokio::test]
async fn same_dict_co_pre_agg_l2_flush_reuse_parity() {
    // >16,384 distinct dictionary keys so `ingest_pre_resolved_dict_run` crosses
    // `INGEST_L2_MAX_ENTRIES` and exercises `flush_l2_to_parts(true)` L2 buffer reuse
    // with CountStar + Avg(octet_length) + MinBytes + MaxBytes.
    let schema = Arc::new(Schema::new(vec![Field::new(
        "referer",
        DataType::Utf8View,
        true,
    )]));
    let n = 40_000i32;
    let mut refs: Vec<Option<String>> = Vec::with_capacity(usize::try_from(n).expect("positive"));
    for i in 0..n {
        if i % 50 == 0 {
            refs.push(None);
        } else {
            let domain_id = i % 19_000;
            refs.push(Some(format!(
                "https://domain-{domain_id:05}.example.com/page/{}",
                i % 3
            )));
        }
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(arrow::array::StringViewArray::from(refs))],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 1, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT regexp_replace(referer, '^https?://([^/]+)/.*$', '$1') AS host, \
                COUNT(*) AS c, \
                AVG(octet_length(referer)) AS avg_len, \
                MIN(referer) AS min_ref, \
                MAX(referer) AS max_ref \
         FROM t \
         GROUP BY host \
         ORDER BY c DESC, host ASC \
         LIMIT 25",
        "layout=GermanStr",
    )
    .await;
}

/// Verifies monomorphized Phase 1 (`ResolvedScatterCol::scatter_by_indices`) and
/// Phase 2 (`TypedScatterCol::scatter_by_indices`) scatter with mixed nullable and
/// non-nullable `I16`, `I32`, `I64`, `F64`, `Bool`/`COUNT`, and `Str` columns,
/// skewing >32,768 rows into one partition so Phase 2 32-way sub-bucket scatter
/// is guaranteed to execute.
#[tokio::test]
async fn monomorphized_scatter_mixed_nullable_and_non_nullable_parity() {
    // First 20,000 rows have distinct keys (crossing INGEST_L2_MAX_ENTRIES into
    // Phase 1 Scattered mode); remaining 38,000 rows share key 0 so its partition
    // exceeds PHASE2_DIRECT_THRESHOLD (32,768) and runs Phase 2 32-way sub-bucket
    // `TypedScatterCol::scatter_by_indices`.
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("v_i16_nn", DataType::Int16, false),
        Field::new("v_i16_null", DataType::Int16, true),
        Field::new("v_i32_nn", DataType::Int32, false),
        Field::new("v_i32_null", DataType::Int32, true),
        Field::new("v_i64_null", DataType::Int64, true),
        Field::new("v_f64_nn", DataType::Float64, false),
        Field::new("v_f64_null", DataType::Float64, true),
        Field::new("v_str", DataType::Utf8View, true),
    ]));
    let n = 58_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k = Vec::with_capacity(cap);
    let mut v_i16_nn = Vec::with_capacity(cap);
    let mut v_i16_null = Vec::with_capacity(cap);
    let mut v_i32_nn = Vec::with_capacity(cap);
    let mut v_i32_null = Vec::with_capacity(cap);
    let mut v_i64_null = Vec::with_capacity(cap);
    let mut v_f64_nn = Vec::with_capacity(cap);
    let mut v_f64_null = Vec::with_capacity(cap);
    let mut v_str = Vec::with_capacity(cap);
    for i in 0..n {
        k.push(if i < 20_000 { i } else { 0 });
        let s16 = i16::try_from(i % 500).expect("fits i16");
        v_i16_nn.push(s16);
        v_i16_null.push((i % 7 != 0).then_some(s16));
        v_i32_nn.push(i % 10_000);
        v_i32_null.push((i % 9 != 0).then_some(i % 10_000));
        v_i64_null.push((i % 11 != 0).then_some(i64::from(i) * 3));
        v_f64_nn.push(f64::from(i % 250) * 0.5);
        v_f64_null.push((i % 5 != 0).then_some(f64::from(i % 250) * 1.25));
        v_str.push((i % 13 != 0).then(|| format!("val_{:05}", i % 1000)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(k)),
            Arc::new(arrow::array::Int16Array::from(v_i16_nn)),
            Arc::new(arrow::array::Int16Array::from(v_i16_null)),
            Arc::new(Int32Array::from(v_i32_nn)),
            Arc::new(Int32Array::from(v_i32_null)),
            Arc::new(Int64Array::from(v_i64_null)),
            Arc::new(arrow::array::Float64Array::from(v_f64_nn)),
            Arc::new(arrow::array::Float64Array::from(v_f64_null)),
            Arc::new(arrow::array::StringViewArray::from(v_str)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 1, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT k, \
                SUM(v_i16_nn), SUM(v_i16_null), \
                SUM(v_i32_nn), COUNT(v_i32_null), \
                SUM(v_i64_null), \
                AVG(v_f64_nn), MIN(v_f64_null), \
                MIN(v_str), MAX(v_str) \
         FROM t \
         GROUP BY k \
         ORDER BY k ASC \
         LIMIT 30",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies chunked Phase 1 `PartitionScatter` block rolling across
/// `SCATTER_BLOCK_CAP` (`8,192`) with >16,384 rows in a single partition for
/// both mixed nullable/non-nullable scatter columns and `COUNT(*)` RLE blocks.
#[tokio::test]
async fn chunked_ingest_scatter_block_rolling_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("v_i16", DataType::Int16, true),
        Field::new("v_i64", DataType::Int64, false),
        Field::new("v_f64", DataType::Float64, true),
        Field::new("v_str", DataType::Utf8View, true),
    ]));
    // First 20,000 rows overflow L2 into Scattered mode; next 25,000 rows alternate
    // between two keys in the same partition (breaking RLE) to roll multiple 8,192-row
    // scatter blocks in one partition.
    let n = 45_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k = Vec::with_capacity(cap);
    let mut v_i16 = Vec::with_capacity(cap);
    let mut v_i64 = Vec::with_capacity(cap);
    let mut v_f64 = Vec::with_capacity(cap);
    let mut v_str = Vec::with_capacity(cap);
    for i in 0..n {
        let key = if i < 20_000 {
            i
        } else if i % 2 == 0 {
            0
        } else {
            16
        };
        k.push(key);
        v_i16.push((i % 5 != 0).then(|| i16::try_from(i % 200).expect("fits i16")));
        v_i64.push(i64::from(i % 1000) * 7);
        v_f64.push((i % 7 != 0).then(|| f64::from(i % 300) * 0.25));
        v_str.push((i % 11 != 0).then(|| format!("blk_{:04}", i % 500)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(k)),
            Arc::new(arrow::array::Int16Array::from(v_i16)),
            Arc::new(Int64Array::from(v_i64)),
            Arc::new(arrow::array::Float64Array::from(v_f64)),
            Arc::new(arrow::array::StringViewArray::from(v_str)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 1, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*) AS c, SUM(v_i16), SUM(v_i64), AVG(v_f64), MIN(v_str), MAX(v_str) \
         FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 20",
        "layout=FixedU32",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*) AS c FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 20",
        "layout=FixedU32",
    )
    .await;
}

/// Builds an 8,000-row batch covering all 8 signed/unsigned integer primitive types
/// (`Int8`..`UInt64`, mixed nullable and non-nullable) plus a `val` payload column.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch::try_new`] fail.
fn build_all_ptypes_pack_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("c_i8", DataType::Int8, true),
        Field::new("c_i16", DataType::Int16, false),
        Field::new("c_i32", DataType::Int32, true),
        Field::new("c_i64", DataType::Int64, true),
        Field::new("c_u8", DataType::UInt8, false),
        Field::new("c_u16", DataType::UInt16, true),
        Field::new("c_u32", DataType::UInt32, false),
        Field::new("c_u64", DataType::UInt64, true),
        Field::new("val", DataType::Int64, false),
    ]));
    let n = 8_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut c_i8 = Vec::with_capacity(cap);
    let mut c_i16 = Vec::with_capacity(cap);
    let mut c_i32 = Vec::with_capacity(cap);
    let mut c_i64 = Vec::with_capacity(cap);
    let mut c_u8 = Vec::with_capacity(cap);
    let mut c_u16 = Vec::with_capacity(cap);
    let mut c_u32 = Vec::with_capacity(cap);
    let mut c_u64 = Vec::with_capacity(cap);
    let mut val = Vec::with_capacity(cap);
    for i in 0..n {
        c_i8.push((i % 9 != 0).then(|| i8::try_from((i % 11) - 5).expect("fits i8")));
        c_i16.push(i16::try_from((i % 23) - 10).expect("fits i16"));
        c_i32.push((i % 7 != 0).then_some((i % 31) - 15));
        c_i64.push((i % 13 != 0).then_some(i64::from((i % 19) - 9) * 1_000_000_000));
        c_u8.push(u8::try_from(i % 7).expect("fits u8"));
        c_u16.push((i % 5 != 0).then(|| u16::try_from(i % 13).expect("fits u16")));
        c_u32.push(u32::try_from(i % 17).expect("fits u32"));
        c_u64.push((i % 11 != 0).then(|| u64::try_from(i % 29).expect("fits u64") + (1u64 << 62)));
        val.push(i64::from(i));
    }
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(arrow::array::Int8Array::from(c_i8)),
            Arc::new(Int16Array::from(c_i16)),
            Arc::new(Int32Array::from(c_i32)),
            Arc::new(Int64Array::from(c_i64)),
            Arc::new(arrow::array::UInt8Array::from(c_u8)),
            Arc::new(arrow::array::UInt16Array::from(c_u16)),
            Arc::new(arrow::array::UInt32Array::from(c_u32)),
            Arc::new(UInt64Array::from(c_u64)),
            Arc::new(Int64Array::from(val)),
        ],
    )
    .expect("batch")
}

/// Verifies hoisted `FixedKeySchema::pack_segment_u128` (zero-`memset` first column
/// and hoisted `PType` / `Dict` code dispatch) across signed/unsigned integer types,
/// nullable columns, dictionary-encoded integers, and multi-column key packing.
#[tokio::test]
async fn hoisted_pack_segment_u128_all_ptypes_and_dict_parity() {
    let batch = build_all_ptypes_pack_batch();
    let ctx = setup_vortex_table(&[batch], 2, None).await;

    // FixedU32 multi-column: nullable i8 + non-null i16 (9 + 16 = 25 bits).
    assert_sql_parity(
        &ctx,
        "SELECT c_i8, c_i16, SUM(val), COUNT(*) FROM t GROUP BY c_i8, c_i16 ORDER BY c_i8, c_i16",
        "layout=FixedU32",
    )
    .await;
    // FixedU64 multi-column (COUNT(*) stays FixedU64; non-null SUM(i64) promotes
    // to FixedU128 with inline payload packing since 58 + 64 = 122 <= 128 bits).
    assert_sql_parity(
        &ctx,
        "SELECT c_i32, c_u8, c_u16, COUNT(*) \
         FROM t GROUP BY c_i32, c_u8, c_u16 ORDER BY c_i32, c_u8, c_u16 LIMIT 50",
        "layout=FixedU64",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT c_i32, c_u8, c_u16, SUM(val), COUNT(*) \
         FROM t GROUP BY c_i32, c_u8, c_u16 ORDER BY c_i32, c_u8, c_u16 LIMIT 50",
        "layout=FixedU128",
    )
    .await;
    // FixedU128 multi-column: nullable i64 + non-null u32 (65 + 32 = 97 bits).
    assert_sql_parity(
        &ctx,
        "SELECT c_i64, c_u32, SUM(val), COUNT(*) \
         FROM t GROUP BY c_i64, c_u32 ORDER BY c_i64, c_u32 LIMIT 50",
        "layout=FixedU128",
    )
    .await;
    // FixedU128: nullable u64 + non-null u8 (65 + 8 = 73 bits).
    assert_sql_parity(
        &ctx,
        "SELECT c_u64, c_u8, SUM(val), COUNT(*) \
         FROM t GROUP BY c_u64, c_u8 ORDER BY c_u64, c_u8 LIMIT 50",
        "layout=FixedU128",
    )
    .await;
}

/// Verifies worker-scoped `redecode_dirty_workers` parity when multiple Vortex
/// files across multiple workers mix compressed `OnPair` dictionaries with
/// distinct dictionaries and plain/short strings (some workers `saw_compressed = true`,
/// others `false`).
#[tokio::test]
async fn worker_scoped_redecode_mixed_compressed_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("uid", DataType::Int64, true),
        Field::new("url", DataType::Utf8View, true),
        Field::new("v", DataType::Int64, false),
    ]));
    // Build 4 distinct files with different string distributions so Vortex produces
    // distinct OnPair dictionaries across files while parallel workers process them.
    let make_file_batch = |prefix: &str, seed: i32| -> RecordBatch {
        let n = 6_000i32;
        let cap = usize::try_from(n).expect("positive");
        let mut uid = Vec::with_capacity(cap);
        let mut url = Vec::with_capacity(cap);
        let mut v = Vec::with_capacity(cap);
        for i in 0..n {
            uid.push((i % 19 != 0).then_some(i64::from((i + seed) % 40)));
            let u = match i % 23 {
                0 => None,
                1 => Some(String::new()),
                _ => Some(format!(
                    "https://{prefix}.wyrd-analytics.example.org/events/segment-{}/item-{}?src=redecode",
                    (i + seed) % 120,
                    (i * 7 + seed) % 35
                )),
            };
            url.push(u);
            v.push(i64::from(i % 100));
        }
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(uid)),
                Arc::new(arrow::array::StringViewArray::from(url)),
                Arc::new(Int64Array::from(v)),
            ],
        )
        .expect("batch")
    };
    let batches = vec![
        make_file_batch("alpha-region-east", 0),
        make_file_batch("beta-region-west", 13),
        make_file_batch("gamma-region-north", 29),
        make_file_batch("delta-region-south", 47),
    ];
    let ctx = setup_vortex_table(&batches, 4, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT url, COUNT(*) AS c, SUM(v) FROM t GROUP BY url ORDER BY c DESC, url ASC LIMIT 25",
        "layout=GermanStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT uid, url, COUNT(*) AS c, SUM(v) \
         FROM t GROUP BY uid, url ORDER BY c DESC, uid ASC, url ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT COUNT(DISTINCT url), COUNT(*) FROM t",
        "layout=Empty",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT uid, COUNT(DISTINCT url), COUNT(*) FROM t GROUP BY uid ORDER BY uid ASC",
        "layout=FixedU64",
    )
    .await;
}

/// Verifies single-column nullable fixed-key 1-slot `NULL` side accumulators
/// (`Int32` -> `FixedU32`, `Int64` -> `FixedU64`) with real `NULL` rows,
/// `COUNT(DISTINCT)`, `ORDER BY ... NULLS FIRST/LAST LIMIT K`, and unordered `LIMIT K`.
#[tokio::test]
async fn single_col_null_side_accumulator_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k32", DataType::Int32, true),
        Field::new("k64", DataType::Int64, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let n = 10_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k32 = Vec::with_capacity(cap);
    let mut k64 = Vec::with_capacity(cap);
    let mut uid = Vec::with_capacity(cap);
    let mut v = Vec::with_capacity(cap);
    for i in 0..n {
        k32.push((i % 10 != 0).then_some(i % 25));
        k64.push((i % 8 != 0).then_some(i64::from(i % 30) * 100_000_000_000));
        uid.push((i % 13 != 0).then_some(i64::from(i % 500)));
        v.push((i % 7 != 0).then_some(i64::from(i % 100)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(k32)),
            Arc::new(Int64Array::from(k64)),
            Arc::new(Int64Array::from(uid)),
            Arc::new(Int64Array::from(v)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Nullable Int32 stays FixedU32 (4 B) with NULL side accumulator + COUNT(DISTINCT).
    assert_sql_parity(
        &ctx,
        "SELECT k32, COUNT(*) AS c, SUM(v), AVG(v), COUNT(DISTINCT uid) \
         FROM t GROUP BY k32 ORDER BY k32 ASC NULLS FIRST",
        "layout=FixedU32",
    )
    .await;
    // Nullable Int64 stays FixedU64 (8 B) with NULL side accumulator + TopK NULLS LAST.
    assert_sql_parity(
        &ctx,
        "SELECT k64, COUNT(*) AS c, SUM(v), COUNT(DISTINCT uid) \
         FROM t GROUP BY k64 ORDER BY k64 DESC NULLS LAST LIMIT 15",
        "layout=FixedU64",
    )
    .await;
    // Unordered LIMIT K with nullable Int32 (FixedU32) including NULL key.
    let df_vortex = ctx
        .sql("SELECT k32, COUNT(*) AS c FROM t GROUP BY k32 LIMIT 5")
        .await
        .expect("sql");
    let rows: usize = df_vortex
        .collect()
        .await
        .expect("collect")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    assert_eq!(rows, 5);
}

/// Verifies generic `HAVING` predicate pushdown (standalone and fused with
/// `SortExec(fetch = K)`) plus fast numeric single-column `StreamingTopK`.
#[tokio::test]
async fn having_pushdown_and_fast_numeric_topk_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, false),
        Field::new("host", DataType::Utf8View, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let n = 12_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut g = Vec::with_capacity(cap);
    let mut host = Vec::with_capacity(cap);
    let mut v = Vec::with_capacity(cap);
    for i in 0..n {
        let grp = if i % 3 == 0 { i % 10 } else { 10 + (i % 400) };
        g.push(grp);
        host.push(Some(format!("host-{grp:04}.example.com")));
        v.push((i % 17 != 0).then_some(i64::from(grp) * 10 + i64::from(i % 5)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(g)),
            Arc::new(arrow::array::StringViewArray::from(host)),
            Arc::new(Int64Array::from(v)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Q28-shaped HAVING COUNT(*) > N ORDER BY COUNT(*) DESC LIMIT 10 -> pushes BOTH having & top_k!
    assert_sql_parity(
        &ctx,
        "SELECT host, COUNT(*) AS c, AVG(v) AS a \
         FROM t GROUP BY host HAVING COUNT(*) > 100 ORDER BY c DESC, host ASC LIMIT 10",
        "having=1, top_k=10",
    )
    .await;
    // Conjunctive HAVING with SUM and AVG.
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(*) AS c, SUM(v) AS s, AVG(v) AS a \
         FROM t GROUP BY g HAVING SUM(v) >= 500 AND AVG(v) > 20.0 ORDER BY s DESC LIMIT 12",
        "having=2, top_k=12",
    )
    .await;
    // Standalone HAVING on global scalar aggregate (FilterExec over FusedScalarAggregateExec -> 0 rows).
    assert_fused_scalar_parity(
        &ctx,
        "SELECT COUNT(*) AS c FROM t HAVING COUNT(*) > 1000000",
    )
    .await;
    // Unsupported HAVING expression stays in outer FilterExec with exact parity.
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(*) AS c, SUM(v) AS s \
         FROM t GROUP BY g HAVING SUM(v) + COUNT(*) > 1000 ORDER BY g ASC LIMIT 15",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies `Q17` fixed-first short-circuit on `LockedKeys::FixedPlusStr` and
/// vectorized `FixedPlusStr` batched split across L2 and scattered modes.
#[tokio::test]
async fn fixed_first_locked_key_and_fixed_plus_str_batched_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("uid", DataType::Int64, true),
        Field::new("phrase", DataType::Utf8View, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let n = 28_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut uid = Vec::with_capacity(cap);
    let mut phrase = Vec::with_capacity(cap);
    let mut v = Vec::with_capacity(cap);
    for i in 0..n {
        uid.push(Some(i64::from(i % 20_000)));
        phrase.push(match i % 7 {
            0 => Some(String::new()),
            1 => None,
            _ => Some(format!("search-phrase-{}", i % 200)),
        });
        v.push((i % 9 != 0).then_some(i64::from(i % 50)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(uid)),
            Arc::new(arrow::array::StringViewArray::from(phrase)),
            Arc::new(Int64Array::from(v)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Batched FixedPlusStr split crossing L2 -> Scattered mode with empty, NULL, and non-empty strings.
    assert_sql_parity(
        &ctx,
        "SELECT uid, phrase, COUNT(*) AS c, SUM(v) \
         FROM t GROUP BY uid, phrase ORDER BY c DESC, uid ASC, phrase ASC LIMIT 20",
        "layout=FixedPlusStr",
    )
    .await;
    // Unordered LIMIT 10 (Q17-shaped) hitting FixedPlusStr fixed-first short-circuit.
    let df = ctx
        .sql("SELECT uid, phrase, COUNT(*) AS c FROM t GROUP BY uid, phrase LIMIT 10")
        .await
        .expect("sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("plan"));
    let display = datafusion::physical_plan::displayable(plan.as_ref())
        .indent(true)
        .to_string();
    assert!(
        display.contains("FusedUnorderedLimitExec: limit=10"),
        "expected FusedUnorderedLimitExec: limit=10 in plan:\n{display}"
    );
    let rows: usize = collect(plan, ctx.task_ctx())
        .await
        .expect("collect")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    assert_eq!(rows, 10);
}

/// Verifies skew-free `pair_hash` 2-stage grouped `COUNT(DISTINCT)` and chunked
/// 8,192-entry `DistinctWorkerStream` blocks under heavy Moscow-style key skew.
#[tokio::test]
async fn skewed_pair_hash_grouped_count_distinct_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("region", DataType::Int32, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("tag", DataType::Utf8View, true),
    ]));
    let n = 36_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut region = Vec::with_capacity(cap);
    let mut uid = Vec::with_capacity(cap);
    let mut tag = Vec::with_capacity(cap);
    for i in 0..n {
        // 50% of rows hit region 229 (heavy skew), crossing multiple 8,192-entry blocks.
        let r = if i % 2 == 0 {
            Some(229)
        } else if i % 31 == 0 {
            None
        } else {
            Some(i % 20)
        };
        region.push(r);
        uid.push((i % 19 != 0).then_some(i64::from((i * 13) % 15_000)));
        tag.push((i % 17 != 0).then(|| format!("t_{}", (i * 7) % 4_000)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(region)),
            Arc::new(Int64Array::from(uid)),
            Arc::new(arrow::array::StringViewArray::from(tag)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT region, COUNT(DISTINCT uid), COUNT(DISTINCT tag), COUNT(*) \
         FROM t GROUP BY region ORDER BY region ASC NULLS FIRST",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies native `TimestampSecondsPart` kernel (`second`, `minute`, `hour`)
/// against DataFusion `date_part(to_timestamp_seconds(...))` across positive,
/// zero, negative, and `NULL` epoch timestamps.
#[tokio::test]
async fn native_timestamp_seconds_part_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("ts32", DataType::Int32, true),
        Field::new("ts64", DataType::Int64, true),
    ]));
    let ts32_vals: Vec<Option<i32>> = vec![
        None,
        Some(0),
        Some(1),
        Some(59),
        Some(60),
        Some(3599),
        Some(3600),
        Some(86_399),
        Some(1_374_739_200),
        Some(-1),
        Some(-60),
        Some(-61),
        Some(-3600),
        Some(-3601),
        Some(-86_401),
    ];
    let ts64_vals: Vec<Option<i64>> = ts32_vals.iter().map(|v| v.map(i64::from)).collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(ts32_vals)),
            Arc::new(Int64Array::from(ts64_vals)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT date_part('minute', to_timestamp_seconds(ts32)) AS m, COUNT(*) \
         FROM t GROUP BY m ORDER BY m ASC NULLS FIRST",
        "VortexAggregateExec",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT date_part('hour', to_timestamp_seconds(ts64)) AS h, \
                date_part('second', to_timestamp_seconds(ts32)) AS s, COUNT(*) \
         FROM t GROUP BY h, s ORDER BY h ASC NULLS FIRST, s ASC NULLS FIRST",
        "VortexAggregateExec",
    )
    .await;
}

/// Verifies fused single-pass `FixedPlusStr` `COUNT(*)` scatter
/// (`scatter_spec.cols.is_empty()`) across `L2 -> Scattered` transitions with
/// `""`, `NULL`, and non-empty strings for both Vortex `Dict` and non-`Dict` columns.
#[tokio::test]
async fn fused_fixed_plus_str_count_only_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("uid", DataType::Int64, false),
        Field::new("dict_phrase", DataType::Utf8View, true),
        Field::new("raw_phrase", DataType::Utf8View, true),
    ]));
    // Two 38,000-row batches on a single worker: batch 1 overflows BOTH `main`
    // and `empty_str` past INGEST_L2_MAX_ENTRIES (16,384) into `scattered_mode`,
    // and batch 2 enters the hoisted `main.scattered_mode && es.scattered_mode` path.
    let make_batch = |offset: i32| {
        let n = 38_000i32;
        let cap = usize::try_from(n).expect("positive");
        let mut uid = Vec::with_capacity(cap);
        let mut dict_phrase = Vec::with_capacity(cap);
        let mut raw_phrase = Vec::with_capacity(cap);
        for j in 0..n {
            let i = offset + j;
            // ~19,000 distinct empty-string keys (j % 2 == 0) + ~19,000 non-empty/NULL
            // keys (j % 2 == 1) per batch so both L2 tables overflow on batch 1.
            uid.push(i64::from(i / 2));
            let kind = if j % 2 == 0 {
                0
            } else if j % 6 == 1 {
                1
            } else {
                2
            };
            dict_phrase.push(match kind {
                0 => Some(String::new()),
                1 => None,
                _ => Some(format!("d-{}", i % 32)),
            });
            raw_phrase.push(match kind {
                0 => Some(String::new()),
                1 => None,
                _ => Some(format!("unique-payload-row-{i}-{}", i % 7_919)),
            });
        }
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(uid)),
                Arc::new(arrow::array::StringViewArray::from(dict_phrase)),
                Arc::new(arrow::array::StringViewArray::from(raw_phrase)),
            ],
        )
        .expect("batch")
    };
    let ctx = setup_vortex_table(&[make_batch(0), make_batch(10_000)], 1, None).await;

    // Dict FixedPlusStr COUNT(*) (Q16/Q18 shape).
    assert_sql_parity(
        &ctx,
        "SELECT uid, dict_phrase, COUNT(*) AS c \
         FROM t GROUP BY uid, dict_phrase ORDER BY c DESC, uid ASC, dict_phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
    // Non-Dict FixedPlusStr COUNT(*).
    assert_sql_parity(
        &ctx,
        "SELECT uid, raw_phrase, COUNT(*) AS c \
         FROM t GROUP BY uid, raw_phrase ORDER BY c DESC, uid ASC, raw_phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
}

/// Verifies runtime `PartitionPlan` (`group_hash & plan.mask`) grouped `COUNT(DISTINCT)` parity across
/// both uniform high-cardinality groups (`Q13` shape) and heavily skewed groups
/// (`Q09` shape), plus global `COUNT(DISTINCT)` without thread oversubscription.
#[tokio::test]
async fn skewed_and_uniform_group_hash_count_distinct_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("skew_key", DataType::Int32, false),
        Field::new("unif_key", DataType::Utf8View, true),
        Field::new("uid", DataType::Int64, true),
    ]));
    let n = 24_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut skew_key = Vec::with_capacity(cap);
    let mut unif_key = Vec::with_capacity(cap);
    let mut uid = Vec::with_capacity(cap);
    for i in 0..n {
        skew_key.push(if i % 2 == 0 { 229 } else { i % 15 });
        unif_key.push((i % 23 != 0).then(|| format!("phrase_{}", i % 2_000)));
        uid.push((i % 17 != 0).then_some(i64::from((i * 11) % 6_000)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(skew_key)),
            Arc::new(arrow::array::StringViewArray::from(unif_key)),
            Arc::new(Int64Array::from(uid)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT skew_key, COUNT(DISTINCT uid) AS d, COUNT(*) AS c \
         FROM t GROUP BY skew_key ORDER BY d DESC, skew_key ASC",
        "layout=FixedU32",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT unif_key, COUNT(DISTINCT uid) AS d, COUNT(*) AS c \
         FROM t GROUP BY unif_key ORDER BY d DESC, unif_key ASC NULLS LAST LIMIT 30",
        "layout=GermanStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT COUNT(DISTINCT uid), COUNT(DISTINCT unif_key) FROM t",
        "layout=Empty",
    )
    .await;
}

/// Verifies `AccWordLayout` word offsets and stride for a full mixed aggregate list.
///
/// # Panics
///
/// Panics if computed offsets or stride diverge from the compact 1-word/2-word layout.
fn verify_compact_acc_word_layout() {
    use super::agg_state::AccWordLayout;

    let sample_aggs = vec![
        AggKind::CountStar,
        AggKind::Count {
            proj_col: 1,
            input_type: DataType::Int64,
        },
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::Avg {
            proj_col: 2,
            input_type: DataType::Float64,
            input_nullable: true,
        },
        AggKind::Min {
            proj_col: 1,
            data_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::Max {
            proj_col: 1,
            data_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::MinBytes {
            proj_col: 3,
            data_type: DataType::Utf8View,
        },
        AggKind::MaxBytes {
            proj_col: 3,
            data_type: DataType::Utf8View,
        },
    ];
    let wl = AccWordLayout::new(&sample_aggs);
    assert_eq!(wl.offsets, vec![0, 1, 2, 4, 6, 8, 10, 12]);
    assert_eq!(
        wl.stride, 14,
        "2x 1-word + 6x 2-word = 14 words (112 B vs 128 B)"
    );
}

/// Verifies compact word-packed `AccWordLayout` (`1 word = 8 B` for
/// `CountStar`/`Count`/`CountDistinct`, `2 words = 16 B` for `Sum`/`Avg`/`Min`/
/// `Max`/`MinBytes`/`MaxBytes`) across both `Final` and `Partial -> Final` modes.
#[tokio::test]
async fn compact_acc_words_all_aggs_final_and_partial_parity() {
    verify_compact_acc_word_layout();

    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("vi", DataType::Int64, true),
        Field::new("vf", DataType::Float64, true),
        Field::new("vs", DataType::Utf8View, true),
        Field::new("vd", DataType::Int32, true),
    ]));
    let n = 6_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k = Vec::with_capacity(cap);
    let mut vi = Vec::with_capacity(cap);
    let mut vf = Vec::with_capacity(cap);
    let mut vs = Vec::with_capacity(cap);
    let mut vd = Vec::with_capacity(cap);
    for i in 0..n {
        k.push(i % 250);
        vi.push((i % 7 != 0).then_some(i64::from(i % 97) - 30));
        vf.push((i % 9 != 0).then_some(f64::from(i % 53) * 0.5));
        vs.push((i % 11 != 0).then(|| format!("s_{:03}", i % 40)));
        vd.push((i % 13 != 0).then_some(i % 31));
    }
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(k)),
            Arc::new(Int64Array::from(vi)),
            Arc::new(Float64Array::from(vf)),
            Arc::new(StringViewArray::from(vs)),
            Arc::new(Int32Array::from(vd)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    assert_fallback_sql_parity(
        &ctx,
        "SELECT k, COUNT(*), COUNT(vi), SUM(vi), AVG(vf), MIN(vi), MAX(vi), MIN(vs), MAX(vs), COUNT(DISTINCT vd) \
         FROM t GROUP BY k ORDER BY k ASC LIMIT 40",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*), COUNT(vi), SUM(vi), AVG(vf), MIN(vi), MAX(vi), MIN(vs), MAX(vs) \
         FROM t GROUP BY k ORDER BY k ASC LIMIT 40",
        "VortexAggregateExec",
    )
    .await;
}

/// Visits each `(off, slice_len)` window of a `DictCodes::Packed` array and
/// asserts exact parity with `full_expected[off..off + slice_len]`.
///
/// # Panics
///
/// Panics if `visit_dict_codes` fails or visited codes mismatch `full_expected`.
fn assert_bitpacked_code_slices_parity(
    packed: &super::vector::DictCodes,
    full_expected: &[usize],
    slices: &[(usize, usize)],
    label: &str,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    for &(off, slice_len) in slices {
        let mut got = Vec::with_capacity(slice_len);
        super::vector::visit_dict_codes(packed, off, slice_len, ctx, |r, c| {
            assert_eq!(r, got.len());
            got.push(c);
        })
        .expect("visit bitpacked codes");
        assert_eq!(
            got.as_slice(),
            &full_expected[off..off + slice_len],
            "{label} packed mismatch at off={off}, len={slice_len}"
        );
    }
}

/// Verifies streaming L1 `FastLanes` `BitPacked` dictionary code unpack
/// (`DictCodes::Packed` + `visit_dict_codes`) across `U8`, `U16`, and `U32`
/// codes, non-zero slice offsets, and nullable validity masks.
#[test]
fn fastlanes_bitpacked_dict_codes_streaming_parity() {
    use vortex::VortexSessionDefault as _;
    use vortex::buffer::Buffer;
    use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;
    use vortex::session::VortexSession;

    use super::vector::DictCodes;

    let session = VortexSession::default();
    let mut ctx = session.create_execution_ctx();
    let len = 3_100usize;

    let u8_vals: Vec<u8> = (0..len)
        .map(|i| u8::try_from(i % 29).expect("u8"))
        .collect();
    let u8_prim = PrimitiveArray::new(
        Buffer::from_iter(u8_vals.iter().copied()),
        Validity::NonNullable,
    );
    let u8_packed = DictCodes::Packed(
        bitpack_encode(&u8_prim, 5, None, &mut ctx)
            .expect("bitpack u8")
            .into_array(),
    );
    let u8_exp: Vec<usize> = u8_vals.iter().map(|&v| usize::from(v)).collect();
    assert_bitpacked_code_slices_parity(
        &u8_packed,
        &u8_exp,
        &[(0, len), (17, 2_050), (1_024, 1_025), (2_900, 200)],
        "u8",
        &mut ctx,
    );

    let u16_vals: Vec<u16> = (0..len)
        .map(|i| u16::try_from((i * 37) % 1_900).expect("u16"))
        .collect();
    let validity = Validity::from_iter((0..len).map(|i| i % 13 != 0));
    let u16_prim = PrimitiveArray::new(Buffer::from_iter(u16_vals.iter().copied()), validity);
    let u16_packed = DictCodes::Packed(
        bitpack_encode(&u16_prim, 11, None, &mut ctx)
            .expect("bitpack u16")
            .into_array(),
    );
    let u16_exp: Vec<usize> = u16_vals.iter().map(|&v| usize::from(v)).collect();
    assert_bitpacked_code_slices_parity(
        &u16_packed,
        &u16_exp,
        &[(0, len), (513, 1_537), (2_048, 1_052)],
        "u16",
        &mut ctx,
    );

    let u32_vals: Vec<u32> = (0..len)
        .map(|i| u32::try_from((i * 1_009) % 120_000).expect("u32"))
        .collect();
    let u32_prim = PrimitiveArray::new(
        Buffer::from_iter(u32_vals.iter().copied()),
        Validity::NonNullable,
    );
    let u32_packed = DictCodes::Packed(
        bitpack_encode(&u32_prim, 17, None, &mut ctx)
            .expect("bitpack u32")
            .into_array(),
    );
    let u32_exp: Vec<usize> = u32_vals
        .iter()
        .map(|&v| usize::try_from(v).expect("usize"))
        .collect();
    assert_bitpacked_code_slices_parity(
        &u32_packed,
        &u32_exp,
        &[(0, len), (33, 2_500)],
        "u32",
        &mut ctx,
    );
}

/// Verifies zero-copy [`CompressedOnPairDict`] (token bytes, offsets,
/// empty strings, NULLs, dictionary identity, and sliced `OnPair` arrays)
/// against [`vortex_onpair::OnPairCompressedView`].
#[test]
fn zero_copy_compressed_onpair_dict_parity() {
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::optimizer::ArrayOptimizer as _;
    use vortex::session::VortexSession;
    use vortex_onpair::{Config as OnPairConfig, OnPair, OnPairCompressedView, onpair_compress};

    use crate::storage::dictionary::onpair::CompressedOnPairDict;

    let session = VortexSession::default();
    let mut ctx = session.create_execution_ctx();
    let rows: Vec<Option<String>> = (0..500)
        .map(|i| match i % 11 {
            0 => None,
            1 => Some(String::new()),
            _ => Some(format!(
                "https://example.com/path/segment-{}/item-{}",
                i % 17,
                i % 43
            )),
        })
        .collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(rows.iter().map(|s| s.as_deref()));
    let onpair_arr = onpair_compress(&vbv.into_array(), OnPairConfig::default(), &mut ctx)
        .expect("onpair compress")
        .into_array();
    let sliced_arr = onpair_arr
        .slice(25..325)
        .expect("slice onpair")
        .optimize_ctx(&ctx)
        .expect("optimize slice");

    let comp_full = CompressedOnPairDict::try_new(&onpair_arr, &mut ctx)
        .expect("try_new full")
        .expect("is OnPair");
    let comp_slice = CompressedOnPairDict::try_new(&sliced_arr, &mut ctx)
        .expect("try_new slice")
        .expect("is OnPair");

    assert!(comp_full.shares_dictionary_with(&comp_slice));
    assert!(comp_full.allocated_bytes() > 0);
    assert_eq!(comp_full.len(), rows.len());
    assert_eq!(comp_slice.len(), 300);

    let full_view =
        OnPairCompressedView::try_new(onpair_arr.as_opt::<OnPair>().expect("onpair"), &mut ctx)
            .expect("full view");
    for (i, expected_opt) in rows.iter().enumerate() {
        assert_eq!(comp_full.validity().value(i), expected_opt.is_some());
        assert_eq!(
            comp_full.is_empty_str(i),
            matches!(expected_opt.as_deref(), Some(""))
        );
        let expected_bytes: Vec<u8> = full_view
            .row_codes(i)
            .iter()
            .flat_map(|c| c.to_le_bytes())
            .collect();
        assert_eq!(comp_full.token_bytes_at(i), expected_bytes.as_slice());
    }

    let slice_view =
        OnPairCompressedView::try_new(sliced_arr.as_opt::<OnPair>().expect("onpair"), &mut ctx)
            .expect("slice view");
    for i in 0..300 {
        assert_eq!(comp_slice.validity().value(i), slice_view.is_valid(i));
        let expected_bytes: Vec<u8> = slice_view
            .row_codes(i)
            .iter()
            .flat_map(|c| c.to_le_bytes())
            .collect();
        assert_eq!(comp_slice.token_bytes_at(i), expected_bytes.as_slice());
    }
}

/// Builds a sliced sparse `VortexColumn::Dict` (`slice_len * 4 < dict_len`)
/// backed by an `OnPair` dictionary, returning `(col, values_arr, slice_len)`.
///
/// # Panics
///
/// Panics if `OnPair` compression fails.
fn build_sparse_dict_take_col(
    ctx: &mut vortex::array::ExecutionCtx,
) -> (super::vector::VortexColumn, vortex::array::ArrayRef, usize) {
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;
    use vortex_onpair::{Config as OnPairConfig, onpair_compress};

    use super::vector::{DictCodes, VortexColumn};

    let dict_len = 2_000usize;
    let dict_rows: Vec<Option<String>> = (0..dict_len)
        .map(|i| match i {
            0 => Some(String::new()),
            1 => None,
            _ => Some(format!("https://news.example.org/article/{i}/title-body")),
        })
        .collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(dict_rows.iter().map(Option::as_deref));
    let values_arr = onpair_compress(&vbv.into_array(), OnPairConfig::default(), ctx)
        .expect("onpair")
        .into_array();

    let total_codes = 200usize;
    let offset = 37usize;
    let slice_len = 120usize;
    let codes_vec: Vec<u16> = (0..total_codes)
        .map(|i| u16::try_from((i * 19) % 40).expect("u16"))
        .collect();
    let codes_prim = PrimitiveArray::new(Buffer::from(codes_vec), Validity::NonNullable);
    let codes_validity = Mask::from_iter((0..total_codes).map(|i| i % 9 != 0));
    let col = VortexColumn::Dict {
        codes: DictCodes::Primitive(codes_prim),
        codes_validity,
        values: values_arr.clone(),
        compacted: None,
        offset,
        len: slice_len,
    };
    (col, values_arr, slice_len)
}

/// Resolves `col` via `resolve_str_segment` (optionally pre-populating the full
/// dictionary cache when `pre_decode` is `true`) and returns `(resolved, frozen_dicts, arenas, registered_full)`.
///
/// # Panics
///
/// Resolved dictionary key/hash pairs, frozen borrowed dictionaries, local
/// string arenas, and fast-path indicator.
type ResolvedDictColStore = (
    Vec<(GermanStr, u64)>,
    Arc<super::german_str::SharedBorrowedDicts>,
    Vec<Vec<u8>>,
    bool,
);

/// Panics if resolution or freezing fails.
fn resolve_dict_col_into_store(
    col: &super::vector::VortexColumn,
    values_arr: &vortex::array::ArrayRef,
    slice_len: usize,
    pre_decode: bool,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut vortex::array::ExecutionCtx,
) -> ResolvedDictColStore {
    let shared = SharedBorrowedDictRegistry::new(pool, false);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut out = Vec::new();
    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx,
        };
        if pre_decode {
            let _ = scratch.get_or_decode_str(values_arr).expect("full decode");
        }
        super::vector::resolve_str_segment(col, slice_len, &mut scratch, &mut out)
            .expect("resolve str segment");
    }
    let registered_full = shared.contains(values_arr).expect("contains");
    let frozen = shared.freeze().expect("freeze");
    (out, frozen, vec![arena.into_vec()], registered_full)
}

/// Verifies sparse `Dict` active-code `take()` decompression
/// (`len * 4 < values.len()`) matches full-dictionary decoding bit-for-bit
/// across duplicate codes, `NULL` codes, empty strings, and non-zero offsets,
/// without registering/decompressing the full dictionary.
#[test]
fn sparse_dict_active_code_take_parity() {
    use vortex::VortexSessionDefault as _;
    use vortex::session::VortexSession;

    let session = VortexSession::default();
    let mut ctx = session.create_execution_ctx();
    let (col, values_arr, slice_len) = build_sparse_dict_take_col(&mut ctx);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));

    let (out_sparse, frozen_sparse, arenas_sparse, registered_sparse) =
        resolve_dict_col_into_store(&col, &values_arr, slice_len, false, &pool, &mut ctx);
    assert!(
        !registered_sparse,
        "sparse take() must NOT decompress or register the full dictionary"
    );
    let (out_full, frozen_full, arenas_full, _) =
        resolve_dict_col_into_store(&col, &values_arr, slice_len, true, &pool, &mut ctx);

    let store_sparse = StrStore::new(frozen_sparse.as_slice(), &arenas_sparse);
    let store_full = StrStore::new(frozen_full.as_slice(), &arenas_full);
    assert_eq!(out_sparse.len(), slice_len);
    assert_eq!(out_full.len(), slice_len);
    for r in 0..slice_len {
        let (gs_s, h_s) = out_sparse[r];
        let (gs_f, h_f) = out_full[r];
        assert_eq!(h_s, h_f, "hash mismatch at row {r}");
        let bs_s = store_sparse.resolve_resident_bytes(gs_s, |b| b.map(<[u8]>::to_vec));
        let bs_f = store_full.resolve_resident_bytes(gs_f, |b| b.map(<[u8]>::to_vec));
        assert_eq!(bs_s, bs_f, "string bytes mismatch at row {r}");
    }
}

/// Verifies runtime [`crate::oracle::hash_partition::PartitionPlan`] wide-width
/// fanout (`>= 64` partitions for 16 output partitions) and dynamic merge radix
/// shift parity with `COUNT(DISTINCT)`, `HAVING`, and `TopK`.
#[tokio::test]
async fn num_partitions_32_and_merge_shift5_parity() {
    use crate::oracle::hash_partition::{PartitionPlan, T1_DEFAULT_BYTES};

    let plan = PartitionPlan::for_estimate(0, 32, 16, 0, T1_DEFAULT_BYTES);
    assert_eq!(plan.num_partitions(), 64);
    assert_eq!(plan.radix_shift(), 6);

    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("d", DataType::Int64, true),
        Field::new("v", DataType::Int64, false),
    ]));
    let n = 40_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k = Vec::with_capacity(cap);
    let mut d = Vec::with_capacity(cap);
    let mut v = Vec::with_capacity(cap);
    for i in 0..n {
        k.push(i % 2_500);
        d.push((i % 13 != 0).then_some(i64::from((i * 7) % 500)));
        v.push(i64::from(i % 31));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(k)),
            Arc::new(Int64Array::from(d)),
            Arc::new(Int64Array::from(v)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 16, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*) AS c, SUM(v) AS sv, COUNT(DISTINCT d) AS cd \
         FROM t GROUP BY k HAVING COUNT(*) > 10 ORDER BY cd DESC, k ASC LIMIT 30",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies fused single-pass `Fixed` ingest scatter (`FixedU32`,
/// `FixedU64`, `FixedU128`) in `scattered_mode` across both `COUNT(*)` and
/// scattered-column aggregates (`SUM`, `MIN`).
#[tokio::test]
async fn fused_fixed_ingest_scatter_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k32", DataType::Int32, false),
        Field::new("k64", DataType::Int64, false),
        Field::new("k64b", DataType::Int64, false),
        Field::new("v", DataType::Int64, true),
    ]));
    // Two 22,000-row batches on 1 worker: batch 1 overflows INGEST_L2_MAX_ENTRIES
    // (16,384) into `scattered_mode`, and batch 2 enters `scatter_fixed_segment_fused`.
    let make_batch = |offset: i32| {
        let n = 22_000i32;
        let cap = usize::try_from(n).expect("positive");
        let mut k32 = Vec::with_capacity(cap);
        let mut k64 = Vec::with_capacity(cap);
        let mut k64b = Vec::with_capacity(cap);
        let mut v = Vec::with_capacity(cap);
        for j in 0..n {
            let i = offset + j;
            k32.push(i % 20_000);
            k64.push(i64::from(i % 20_000) * 1_000_003);
            k64b.push(i64::from(i % 20_000) * 7);
            v.push((j % 11 != 0).then_some(i64::from(j % 97)));
        }
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(k32)),
                Arc::new(Int64Array::from(k64)),
                Arc::new(Int64Array::from(k64b)),
                Arc::new(Int64Array::from(v)),
            ],
        )
        .expect("batch")
    };
    let ctx = setup_vortex_table(&[make_batch(0), make_batch(5_000)], 1, None).await;

    // FixedU32 COUNT(*) (count-only fused scatter).
    assert_sql_parity(
        &ctx,
        "SELECT k32, COUNT(*) AS c FROM t GROUP BY k32 ORDER BY c DESC, k32 ASC LIMIT 25",
        "layout=FixedU32",
    )
    .await;
    // FixedU64 with SUM + MIN (non-empty scatter_spec fused scatter).
    assert_sql_parity(
        &ctx,
        "SELECT k64, COUNT(*) AS c, SUM(v), MIN(v) \
         FROM t GROUP BY k64 ORDER BY c DESC, k64 ASC LIMIT 25",
        "layout=FixedU64",
    )
    .await;
    // FixedU128 (two Int64 keys -> u128) with SUM + MIN (Q32 shape).
    assert_sql_parity(
        &ctx,
        "SELECT k64, k64b, COUNT(*) AS c, SUM(v), MIN(v) \
         FROM t GROUP BY k64, k64b ORDER BY c DESC, k64 ASC, k64b ASC LIMIT 25",
        "layout=FixedU128",
    )
    .await;
}

/// Verifies `COUNT(DISTINCT)`-only ingest skip fast path preserves
/// `COUNT(DISTINCT) = 0` for groups whose distinct inputs are ALL `NULL`,
/// exact counts for mixed `NULL`/non-`NULL` groups, and exact counts for
/// non-null groups across both integer and string distinct columns.
#[tokio::test]
async fn count_distinct_only_all_null_and_mixed_groups_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, true),
        Field::new("d_int", DataType::Int64, true),
        Field::new("d_str", DataType::Utf8View, true),
    ]));
    let mut g = Vec::new();
    let mut d_int = Vec::new();
    let mut d_str = Vec::new();
    for i in 0..12_000i32 {
        match i % 4 {
            0 => {
                // Group 100..110: ALL distinct inputs are NULL -> MUST emit 0!
                g.push(Some(100 + (i % 10)));
                d_int.push(None);
                d_str.push(None);
            }
            1 => {
                // Group 200..210: mixed NULL and non-NULL distinct inputs.
                g.push(Some(200 + (i % 10)));
                d_int.push((i % 3 != 0).then_some(i64::from(i % 40)));
                d_str.push((i % 5 != 0).then(|| format!("s_{}", i % 25)));
            }
            2 => {
                // Group 300..310: zero NULLs (hits pure skip fast path).
                g.push(Some(300 + (i % 10)));
                d_int.push(Some(i64::from(i % 60)));
                d_str.push(Some(format!("p_{}", i % 35)));
            }
            _ => {
                // NULL group key with mixed NULL / non-NULL distinct inputs.
                g.push(None);
                d_int.push((i % 7 != 0).then_some(i64::from(i % 20)));
                d_str.push((i % 7 != 0).then(|| format!("n_{}", i % 15)));
            }
        }
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(g)),
            Arc::new(Int64Array::from(d_int)),
            Arc::new(arrow::array::StringViewArray::from(d_str)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT d_int) AS c FROM t GROUP BY g ORDER BY g ASC NULLS FIRST",
        "layout=FixedU32",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT d_str) AS c FROM t GROUP BY g ORDER BY g ASC NULLS FIRST",
        "layout=FixedU32",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT d_int) AS ci, COUNT(DISTINCT d_str) AS cs \
         FROM t GROUP BY g ORDER BY g ASC NULLS FIRST",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies `PrimaryWordThreshold` fast-reject preserves exact
/// multi-column `ORDER BY` tie-breaking at the Top-K cutoff boundary for both
/// `COUNT(*)` and signed `SUM(Int64)`.
#[tokio::test]
async fn topk_primary_word_fast_reject_tie_breaking_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("v", DataType::Int64, true),
    ]));
    let mut k = Vec::new();
    let mut v = Vec::new();
    // 5 winners with count=10 (sum=100), 200 tied groups at count=5 (sum=50),
    // and 500 losers with count=1..3 (rejected by PrimaryWordThreshold).
    for g in 0..5i32 {
        for _ in 0..10 {
            k.push(1_000 + g);
            v.push(Some(10));
        }
    }
    for g in 0..200i32 {
        for _ in 0..5 {
            k.push(2_000 + g);
            v.push(Some(10));
        }
    }
    for g in 0..500i32 {
        let reps = (g % 3) + 1;
        for _ in 0..reps {
            k.push(3_000 + g);
            v.push(Some(10));
        }
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int32Array::from(k)), Arc::new(Int64Array::from(v))],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Limit 12 crosses the 200-way tie at count=5; secondary `k ASC` must pick 2000..2006.
    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*) AS c FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 12",
        "top_k=12",
    )
    .await;
    // Same tie-breaking test on signed SUM(Int64).
    assert_sql_parity(
        &ctx,
        "SELECT k, SUM(v) AS sv FROM t GROUP BY k ORDER BY sv DESC, k ASC LIMIT 12",
        "top_k=12",
    )
    .await;
}

/// Builds compressed [`GermanStr`] handles for every row of `dict1_rows` and
/// asserts that both inline (`<= 12` token bytes) and out-of-line handles occur.
///
/// # Panics
///
/// Panics if either inline or out-of-line compressed handles are absent.
fn build_inline_and_ool_compressed_handles(
    dict1_rows: &[Option<String>],
    comp1: &crate::storage::dictionary::onpair::CompressedOnPairDict,
    slot1: u32,
) -> Vec<GermanStr> {
    let mut handles = Vec::with_capacity(dict1_rows.len());
    let mut saw_inline_compressed = false;
    let mut saw_out_of_line_compressed = false;
    for (idx, row_opt) in dict1_rows.iter().enumerate() {
        let gs = if row_opt.is_none() {
            GermanStr::NULL
        } else {
            let tok = comp1.token_bytes_at(idx);
            let h =
                GermanStr::from_compressed_dict_entry(tok, slot1, u32::try_from(idx).expect("u32"));
            if h.is_compressed_inline() {
                saw_inline_compressed = true;
            } else if h.is_compressed_ref() {
                saw_out_of_line_compressed = true;
            }
            h
        };
        handles.push(gs);
    }
    assert!(
        saw_inline_compressed,
        "must exercise inline compressed OnPair"
    );
    assert!(
        saw_out_of_line_compressed,
        "must exercise out-of-line compressed OnPair"
    );
    handles
}

/// Verifies reflexive equality, UTF-8 decoding, and simulated Mixed-mode arena
/// redecoding across all compressed [`GermanStr`] handles.
///
/// # Panics
///
/// Panics if reflexive equality, decoded bytes, or redecoded hashes mismatch.
fn assert_compressed_handles_decode_and_redecode(
    handles: &[GermanStr],
    expected_rows: &[Option<String>],
    store: &StrStore<'_>,
) {
    use super::german_str::{StrComparisonScratch, StrOutputDecoder, hash_opt_bytes};

    let mut decoder = StrOutputDecoder::new();
    let mut redecode_arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut cmp_scratch = StrComparisonScratch::default();

    for (idx, (&gs, expected_opt)) in handles.iter().zip(expected_rows.iter()).enumerate() {
        assert!(
            store
                .try_eq_with_scratch(gs, gs, &mut cmp_scratch.left, &mut cmp_scratch.right)
                .expect("eq"),
            "reflexive eq failed at {idx}"
        );
        let decoded: Option<String> = decoder
            .with_decoded_bytes(store, gs, |opt| {
                opt.map(|b| String::from_utf8(b.to_vec()).expect("utf8"))
            })
            .expect("decode");
        assert_eq!(
            &decoded,
            expected_opt,
            "decoded mismatch at idx={idx} (inline={})",
            gs.is_compressed_inline()
        );
        if gs.is_compressed_ref() {
            let (redec_gs, redec_h) = decoder
                .with_decoded_bytes(store, gs, |opt| {
                    (
                        GermanStr::from_opt_bytes_in_arena(opt, &mut redecode_arena),
                        hash_opt_bytes(&hasher, opt),
                    )
                })
                .expect("redecode");
            assert!(!redec_gs.is_compressed_ref());
            assert_eq!(
                redec_h,
                hash_opt_bytes(&hasher, expected_opt.as_deref().map(str::as_bytes))
            );
        }
    }
}

/// Verifies inline compressed `OnPair` [`GermanStr`] handles (`<= 12`
/// token bytes) and out-of-line compressed handles (`> 12` token bytes) across
/// both `SingleCompressed` register equality/decoding AND `SingleCompressed ->
/// Mixed` reconciliation.
#[test]
fn inline_compressed_onpair_single_and_mixed_parity() {
    use vortex::VortexSessionDefault as _;
    use vortex::session::VortexSession;
    use vortex_onpair::{Config as OnPairConfig, onpair_compress};

    use crate::storage::dictionary::onpair::CompressedOnPairDict;

    let session = VortexSession::default();
    let mut ctx = session.create_execution_ctx();
    let dict1_rows: Vec<Option<String>> = (0..300)
        .map(|i| match i % 5 {
            0 => Some(String::new()),
            1 => None,
            2 => Some(format!("short-{i}")),
            3 => Some(format!("https://a.io/{i}")),
            _ => Some(format!(
                "https://very-long-domain.example.com/section-{i}/subpath/alpha/beta/gamma/delta/epsilon/zeta/eta/theta/{i}"
            )),
        })
        .collect();
    let vbv1 = VarBinViewArray::from_iter_nullable_str(dict1_rows.iter().map(Option::as_deref));
    let onpair1 = onpair_compress(&vbv1.into_array(), OnPairConfig::default(), &mut ctx)
        .expect("onpair1")
        .into_array();

    let dict2_rows: Vec<Option<String>> = (0..200)
        .map(|i| Some(format!("completely-different-vocab-{i}-zzzz-qqqq-xxxx")))
        .collect();
    let vbv2 = VarBinViewArray::from_iter_nullable_str(dict2_rows.iter().map(Option::as_deref));
    let onpair2 = onpair_compress(&vbv2.into_array(), OnPairConfig::default(), &mut ctx)
        .expect("onpair2")
        .into_array();

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, true);
    let comp1 = Arc::new(
        CompressedOnPairDict::try_new(&onpair1, &mut ctx)
            .expect("try_new 1")
            .expect("is OnPair"),
    );
    let (slot1, _) = reg
        .try_register_compressed(&onpair1, &comp1)
        .expect("reg1")
        .expect("single compressed");
    let handles = build_inline_and_ool_compressed_handles(&dict1_rows, &comp1, slot1);

    let comp2 = Arc::new(
        CompressedOnPairDict::try_new(&onpair2, &mut ctx)
            .expect("try_new 2")
            .expect("is OnPair"),
    );
    assert!(
        reg.try_register_compressed(&onpair2, &comp2)
            .expect("reg2")
            .is_none(),
        "incompatible dict must trigger Mixed mode"
    );
    let frozen = reg.freeze().expect("freeze");
    assert!(frozen.has_mixed_compressed());

    let arenas: Vec<Vec<u8>> = Vec::new();
    let store = StrStore::new(frozen.as_slice(), &arenas);
    assert_compressed_handles_decode_and_redecode(&handles, &dict1_rows, &store);
}

/// Verifies narrow `u64` (`total_bits <= 64`) AND wide `u128`
/// (`total_bits > 64`) `EmptyStrKeyState` sides in `FixedPlusStr` with empty
/// strings `""`, `NULL`s, and non-empty strings.
#[tokio::test]
async fn narrow_u64_and_wide_u128_empty_str_fixed_plus_str_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k1", DataType::Int64, false),
        Field::new("k2", DataType::Int64, false),
        Field::new("phrase", DataType::Utf8View, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let n = 10_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k1 = Vec::with_capacity(cap);
    let mut k2 = Vec::with_capacity(cap);
    let mut phrase = Vec::with_capacity(cap);
    let mut v = Vec::with_capacity(cap);
    for i in 0..n {
        k1.push(i64::from(i % 2_000));
        k2.push(i64::from((i * 7) % 1_500));
        phrase.push(match i % 4 {
            0 => Some(String::new()),
            1 => None,
            _ => Some(format!("p_{}", i % 40)),
        });
        v.push((i % 9 != 0).then_some(i64::from(i % 23)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(k1)),
            Arc::new(Int64Array::from(k2)),
            Arc::new(arrow::array::StringViewArray::from(phrase)),
            Arc::new(Int64Array::from(v)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Narrow u64 empty_str (k1: Int64 -> 64 bits <= 64) with COUNT(*) and SUM(v).
    assert_sql_parity(
        &ctx,
        "SELECT k1, phrase, COUNT(*) AS c FROM t GROUP BY k1, phrase ORDER BY c DESC, k1 ASC, phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k1, phrase, COUNT(*) AS c, SUM(v) FROM t GROUP BY k1, phrase ORDER BY c DESC, k1 ASC, phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
    // Wide u128 empty_str (k1 + k2: 128 bits > 64) with COUNT(*) and SUM(v).
    assert_sql_parity(
        &ctx,
        "SELECT k1, k2, phrase, COUNT(*) AS c FROM t GROUP BY k1, k2, phrase ORDER BY c DESC, k1 ASC, k2 ASC, phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k1, k2, phrase, COUNT(*) AS c, SUM(v) FROM t GROUP BY k1, k2, phrase ORDER BY c DESC, k1 ASC, k2 ASC, phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
}

/// Builds 4 multi-segment `referer` batches containing `NULL`, `""`, and shared
/// URL host patterns for cross-segment dictionary pre-aggregation tests.
///
/// # Panics
///
/// Panics if [`RecordBatch::try_new`] fails.
fn build_cross_segment_referer_batches() -> Vec<RecordBatch> {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "referer",
        DataType::Utf8View,
        true,
    )]));
    let mut batches = Vec::new();
    for b in 0..4i32 {
        let mut refs = Vec::with_capacity(3_000);
        for i in 0..3_000i32 {
            let v = match (i + b) % 17 {
                0 => None,
                1 => Some(String::new()),
                _ => {
                    let dom = (i + b * 3) % 12;
                    let path = (i * 7 + b) % 80;
                    Some(format!(
                        "https://www.host{dom}.example.org/page/{path}?q={b}"
                    ))
                }
            };
            refs.push(v);
        }
        batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(StringViewArray::from(refs))],
            )
            .expect("batch"),
        );
    }
    batches
}

/// Fuses follower `AggregateMode::Partial` operators in `sql` and asserts exact
/// sorted-row parity against baseline DataFusion.
///
/// # Panics
///
/// Panics if follower Partial fusion or sorted output parity fails.
async fn assert_distributed_partial_sql_parity(ctx: &SessionContext, sql: &str) {
    let df = ctx.sql(sql).await.expect("sql");
    let baseline_plan = df.create_physical_plan().await.expect("plan");
    let distributed_plan = Arc::clone(&baseline_plan)
        .transform_down(|node| {
            if let Some(agg) = node.downcast_ref::<AggregateExec>()
                && *agg.mode() == datafusion::physical_plan::aggregates::AggregateMode::Partial
            {
                return Ok(Transformed::yes(fuse_vortex_plans(Arc::clone(&node))));
            }
            Ok(Transformed::no(node))
        })
        .expect("transform")
        .data;
    let explain = displayable(distributed_plan.as_ref())
        .indent(true)
        .to_string();
    assert!(
        explain.contains("VortexAggregateExec: mode=Partial")
            || explain.contains("FusedScalarAggregateExec: mode=Partial")
            || explain.contains("FusedDictGroupExec: mode=Partial"),
        "expected follower Partial fusion for `{sql}`:\n{explain}"
    );
    let baseline = collect(baseline_plan, ctx.task_ctx())
        .await
        .expect("baseline");
    let distributed = collect(distributed_plan, ctx.task_ctx())
        .await
        .expect("distributed");
    assert_eq!(
        batches_to_sorted_lines(&baseline),
        batches_to_sorted_lines(&distributed),
        "K1 distributed Partial -> Final parity mismatch for `{sql}`"
    );
}

/// Verifies cross-segment L1 same-dict pre-aggregation across multiple
/// segments sharing a computed `Dict` key (`REGEXP_REPLACE(referer, ...)`) with
/// `COUNT(*)`, `AVG(octet_length(referer))`, `MIN(referer)`, `HAVING`, and `NULL`s
/// (both `Final` and `Partial` modes).
#[tokio::test]
async fn cross_segment_same_dict_pre_agg_parity() {
    let batches = build_cross_segment_referer_batches();
    let ctx = setup_vortex_table(&batches, 2, None).await;
    let q_expr = "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                         AVG(octet_length(referer)) AS l, COUNT(*) AS c, MIN(referer) AS m \
                  FROM t \
                  WHERE referer <> '' \
                  GROUP BY k \
                  HAVING COUNT(*) > 50 \
                  ORDER BY l DESC, k ASC LIMIT 20";
    let q_raw = "SELECT referer, COUNT(*) AS c FROM t GROUP BY referer ORDER BY c DESC, referer ASC LIMIT 25";

    assert_sql_parity(&ctx, q_expr, "layout=GermanStr").await;
    assert_sql_parity(&ctx, q_raw, "layout=GermanStr").await;
    assert_distributed_partial_sql_parity(&ctx, q_expr).await;
    assert_distributed_partial_sql_parity(&ctx, q_raw).await;
}

/// Spawns `n_threads` concurrent callers to `get_or_try_register_compressed` on
/// `onpair_arr`, asserting the builder executes once and all callers share one slot/Arc.
///
/// # Panics
///
/// Panics if more than one build runs or any thread receives a different slot or pointer.
fn verify_concurrent_compressed_dict_register(
    registry: &Arc<SharedBorrowedDictRegistry>,
    onpair_arr: &vortex::array::ArrayRef,
    n_threads: usize,
) {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::storage::dictionary::onpair::CompressedOnPairDict;

    let barrier = Arc::new(Barrier::new(n_threads));
    let comp_builds = Arc::new(AtomicUsize::new(0));
    let comp_results: Vec<(u32, usize)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(n_threads);
        for _ in 0..n_threads {
            let reg = Arc::clone(registry);
            let arr = onpair_arr.clone();
            let bar = Arc::clone(&barrier);
            let cnt = Arc::clone(&comp_builds);
            handles.push(s.spawn(move || {
                let mut local_ctx =
                    vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
                bar.wait();
                let (slot, comp) = reg
                    .get_or_try_register_compressed(&arr, || {
                        cnt.fetch_add(1, Ordering::SeqCst);
                        CompressedOnPairDict::try_new(&arr, &mut local_ctx).map(|o| o.map(Arc::new))
                    })
                    .expect("compressed register")
                    .expect("compressed hit");
                (slot, Arc::as_ptr(&comp) as usize)
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    assert_eq!(
        comp_builds.load(Ordering::SeqCst),
        1,
        "concurrent compressed OnPair registration must unpack at most once"
    );
    for r in &comp_results[1..] {
        assert_eq!(
            *r, comp_results[0],
            "all threads must share identical slot & Arc"
        );
    }
}

/// Spawns `n_threads` concurrent callers to `get_or_register_decoded` on
/// `onpair_arr`, asserting decompression executes once and all callers share one slot/Arc.
///
/// # Panics
///
/// Panics if more than one decode runs or any thread receives a different slot or pointer.
fn verify_concurrent_decoded_dict_register(
    registry: &Arc<SharedBorrowedDictRegistry>,
    onpair_arr: &vortex::array::ArrayRef,
    n_threads: usize,
) {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::german_str::varbinview_allocated_bytes;

    let barrier = Arc::new(Barrier::new(n_threads));
    let dec_builds = Arc::new(AtomicUsize::new(0));
    let dec_results: Vec<(u32, usize)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(n_threads);
        for _ in 0..n_threads {
            let reg = Arc::clone(registry);
            let arr = onpair_arr.clone();
            let bar = Arc::clone(&barrier);
            let cnt = Arc::clone(&dec_builds);
            handles.push(s.spawn(move || {
                let mut local_ctx =
                    vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
                bar.wait();
                let (slot, dec) = reg
                    .get_or_register_decoded(&arr, || {
                        cnt.fetch_add(1, Ordering::SeqCst);
                        let decoded = arr
                            .clone()
                            .execute::<VarBinViewArray>(&mut local_ctx)
                            .expect("decode");
                        let validity = decoded
                            .validity()
                            .expect("validity")
                            .execute_mask(decoded.len(), &mut local_ctx)
                            .expect("mask");
                        let bytes = varbinview_allocated_bytes(&decoded, &validity);
                        Ok(Arc::new(
                            crate::storage::CachedDecodedVarBinView::new_uncached_with_bytes(
                                decoded, bytes,
                            ),
                        ))
                    })
                    .expect("decoded register");
                (slot, Arc::as_ptr(&dec) as usize)
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    assert_eq!(
        dec_builds.load(Ordering::SeqCst),
        1,
        "concurrent decoded dictionary registration must decompress at most once"
    );
    for r in &dec_results[1..] {
        assert_eq!(
            *r, dec_results[0],
            "all threads must share identical slot & Arc"
        );
    }
}

/// Verifies single-flight deduplication in [`SharedBorrowedDictRegistry`]
/// across 8 concurrent threads simultaneously requesting both compressed `OnPair`
/// registration and decoded `VarBinViewArray` registration on the same dictionary.
#[test]
fn shared_dict_registry_single_flight_dedup_concurrent() {
    use datafusion::execution::memory_pool::UnboundedMemoryPool;

    let strings: Vec<&str> = (0..128)
        .map(|i| match i % 4 {
            0 => "https://alpha.example.com/path/segment/one",
            1 => "https://beta.example.com/path/segment/two",
            2 => "https://gamma.example.com/path/segment/three",
            _ => "https://delta.example.com/path/segment/four",
        })
        .collect();
    let vbv = VarBinViewArray::from_iter_str(strings);
    let mut vx_ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    let onpair_arr = vortex_onpair::onpair_compress(
        &vbv.into_array(),
        vortex_onpair::Config::default(),
        &mut vx_ctx,
    )
    .expect("onpair compress")
    .into_array();

    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let registry = Arc::new(SharedBorrowedDictRegistry::new(&pool, true));
    let n_threads = 8usize;

    verify_concurrent_compressed_dict_register(&registry, &onpair_arr, n_threads);
    verify_concurrent_decoded_dict_register(&registry, &onpair_arr, n_threads);
}
