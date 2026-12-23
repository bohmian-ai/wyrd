//! SQL result parity tests across encodings, NULLs, DISTINCT, and ordering.

use super::support::assert_fallback_sql_parity;
use super::support::assert_fused_scalar_parity;
use super::support::assert_native_parity;
use super::support::assert_partial_parity;
use super::support::assert_sql_parity;
use super::support::setup_vortex_table;
use crate::fused::fuse_vortex_plans;
use arrow::array::Float64Array;
use arrow::array::Int16Array;
use arrow::array::Int32Array;
use arrow::array::Int64Array;
use arrow::array::RecordBatch;
use arrow::array::StringViewArray;
use arrow::array::UInt64Array;
use arrow::datatypes::DataType;
use arrow::datatypes::Field;
use arrow::datatypes::Schema;
use datafusion::physical_plan::collect;
use std::sync::Arc;
use vortex::array::IntoArray as _;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::validity::Validity;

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
        "FusedDistinctRidersExec",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT uid), COUNT(DISTINCT tag), COUNT(*) FROM t GROUP BY g ORDER BY g",
        "FusedDistinctRidersExec",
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
        "FusedDictGroupExec, top_k_limit=25",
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
        "layout=FixedU32, top_k=30",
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
        "layout=FixedU32, top_k=20",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*) AS c FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 20",
        "layout=FixedU32, top_k=20",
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
        "layout=FixedU64, top_k=50",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT c_i32, c_u8, c_u16, SUM(val), COUNT(*) \
         FROM t GROUP BY c_i32, c_u8, c_u16 ORDER BY c_i32, c_u8, c_u16 LIMIT 50",
        "layout=FixedU64, top_k=50",
    )
    .await;
    // FixedU128 multi-column: nullable i64 + non-null u32 (65 + 32 = 97 bits).
    assert_sql_parity(
        &ctx,
        "SELECT c_i64, c_u32, SUM(val), COUNT(*) \
         FROM t GROUP BY c_i64, c_u32 ORDER BY c_i64, c_u32 LIMIT 50",
        "layout=FixedU128, top_k=50",
    )
    .await;
    // FixedU128: nullable u64 + non-null u8 (65 + 8 = 73 bits).
    assert_sql_parity(
        &ctx,
        "SELECT c_u64, c_u8, SUM(val), COUNT(*) \
         FROM t GROUP BY c_u64, c_u8 ORDER BY c_u64, c_u8 LIMIT 50",
        "layout=FixedU128, top_k=50",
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
        "layout=SingleString, top_k=25",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT uid, url, COUNT(*) AS c, SUM(v) \
         FROM t GROUP BY uid, url ORDER BY c DESC, uid ASC, url ASC LIMIT 25",
        "layout=FixedPlusStr, top_k=25",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT COUNT(DISTINCT url), COUNT(*) FROM t",
        "FusedDistinctRidersExec",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT uid, COUNT(DISTINCT url), COUNT(*) FROM t GROUP BY uid ORDER BY uid ASC",
        "FusedDistinctRidersExec",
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
        "FusedDistinctRidersExec",
    )
    .await;
    // Nullable Int64 stays FixedU64 (8 B) with NULL side accumulator + TopK NULLS LAST.
    assert_sql_parity(
        &ctx,
        "SELECT k64, COUNT(*) AS c, SUM(v), COUNT(DISTINCT uid) \
         FROM t GROUP BY k64 ORDER BY k64 DESC NULLS LAST LIMIT 15",
        "FusedDistinctRidersExec",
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
        "layout=SingleString, top_k=10",
    )
    .await;
    // Conjunctive HAVING with SUM and AVG.
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(*) AS c, SUM(v) AS s, AVG(v) AS a \
         FROM t GROUP BY g HAVING SUM(v) >= 500 AND AVG(v) > 20.0 ORDER BY s DESC LIMIT 12",
        "layout=FixedU32, top_k=12",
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
        "layout=FixedPlusStr, top_k=20",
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
        "FusedDistinctRidersExec",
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
        "layout=FixedU32",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT date_part('hour', to_timestamp_seconds(ts64)) AS h, \
                date_part('second', to_timestamp_seconds(ts32)) AS s, COUNT(*) \
         FROM t GROUP BY h, s ORDER BY h ASC NULLS FIRST, s ASC NULLS FIRST",
        "layout=FixedU128",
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
        "layout=FixedPlusStr, top_k=25",
    )
    .await;
    // Non-Dict FixedPlusStr COUNT(*).
    assert_sql_parity(
        &ctx,
        "SELECT uid, raw_phrase, COUNT(*) AS c \
         FROM t GROUP BY uid, raw_phrase ORDER BY c DESC, uid ASC, raw_phrase ASC LIMIT 25",
        "layout=FixedPlusStr, top_k=25",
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
        "FusedDistinctRidersExec",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT unif_key, COUNT(DISTINCT uid) AS d, COUNT(*) AS c \
         FROM t GROUP BY unif_key ORDER BY d DESC, unif_key ASC NULLS LAST LIMIT 30",
        "FusedDistinctRidersExec",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT COUNT(DISTINCT uid), COUNT(DISTINCT unif_key) FROM t",
        "FusedDistinctRidersExec",
    )
    .await;
}

/// Every aggregate kind keeps independent per-group state in both `Final` and
/// `Partial -> Final` modes.
#[tokio::test]
async fn compact_acc_words_all_aggs_final_and_partial_parity() {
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
        "layout=FixedU32, top_k=40",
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
    packed: &crate::vortex_scan::vector::DictCodes,
    full_expected: &[usize],
    slices: &[(usize, usize)],
    label: &str,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    for &(off, slice_len) in slices {
        let mut got = Vec::with_capacity(slice_len);
        crate::vortex_scan::vector::visit_dict_codes(packed, off, slice_len, ctx, |r, c| {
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

    use crate::vortex_scan::vector::DictCodes;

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

/// Verifies zero-copy [`CompressedOnPairDict`] (token codes, decoded bytes,
/// empty strings, NULLs, and sliced `OnPair` arrays)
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

    assert!(comp_full.allocated_bytes() > 0);
    assert_eq!(comp_full.len(), rows.len());
    assert_eq!(comp_slice.len(), 300);

    let full_view =
        OnPairCompressedView::try_new(onpair_arr.as_opt::<OnPair>().expect("onpair"), &mut ctx)
            .expect("full view");
    let mut decoded = Vec::new();
    for (i, expected_opt) in rows.iter().enumerate() {
        assert_eq!(comp_full.validity().value(i), expected_opt.is_some());
        if let Some(expected) = expected_opt {
            decoded.clear();
            comp_full.decode_row_into(i, &mut decoded);
            assert_eq!(decoded, expected.as_bytes(), "row {i}");
        }
        assert_eq!(comp_full.row_codes(i), full_view.row_codes(i));
    }

    let slice_view =
        OnPairCompressedView::try_new(sliced_arr.as_opt::<OnPair>().expect("onpair"), &mut ctx)
            .expect("slice view");
    for i in 0..300 {
        assert_eq!(comp_slice.validity().value(i), slice_view.is_valid(i));
        assert_eq!(comp_slice.row_codes(i), slice_view.row_codes(i));
    }
}

/// Wide output fanout matches `DataFusion` for `COUNT(DISTINCT)`, `HAVING`,
/// and Top-K.
#[tokio::test]
async fn num_partitions_32_and_merge_shift5_parity() {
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
        "FusedDistinctRidersExec",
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
        "layout=FixedU32, top_k=25",
    )
    .await;
    // FixedU64 with SUM + MIN (non-empty scatter_spec fused scatter).
    assert_sql_parity(
        &ctx,
        "SELECT k64, COUNT(*) AS c, SUM(v), MIN(v) \
         FROM t GROUP BY k64 ORDER BY c DESC, k64 ASC LIMIT 25",
        "layout=FixedU64, top_k=25",
    )
    .await;
    // FixedU128 (two Int64 keys -> u128) with SUM + MIN (Q32 shape).
    assert_sql_parity(
        &ctx,
        "SELECT k64, k64b, COUNT(*) AS c, SUM(v), MIN(v) \
         FROM t GROUP BY k64, k64b ORDER BY c DESC, k64 ASC, k64b ASC LIMIT 25",
        "layout=FixedU128, top_k=25",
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
        "FusedDistinctRidersExec",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT d_str) AS c FROM t GROUP BY g ORDER BY g ASC NULLS FIRST",
        "FusedDistinctRidersExec",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT d_int) AS ci, COUNT(DISTINCT d_str) AS cs \
         FROM t GROUP BY g ORDER BY g ASC NULLS FIRST",
        "FusedDistinctRidersExec",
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
        "layout=FixedU32, top_k=12",
    )
    .await;
    // Same tie-breaking test on signed SUM(Int64).
    assert_sql_parity(
        &ctx,
        "SELECT k, SUM(v) AS sv FROM t GROUP BY k ORDER BY sv DESC, k ASC LIMIT 12",
        "layout=FixedU32, top_k=12",
    )
    .await;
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
        "layout=FixedPlusStr, top_k=25",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k1, phrase, COUNT(*) AS c, SUM(v) FROM t GROUP BY k1, phrase ORDER BY c DESC, k1 ASC, phrase ASC LIMIT 25",
        "layout=FixedPlusStr, top_k=25",
    )
    .await;
    // Wide u128 empty_str (k1 + k2: 128 bits > 64) with COUNT(*) and SUM(v).
    assert_sql_parity(
        &ctx,
        "SELECT k1, k2, phrase, COUNT(*) AS c FROM t GROUP BY k1, k2, phrase ORDER BY c DESC, k1 ASC, k2 ASC, phrase ASC LIMIT 25",
        "layout=FixedPlusStr, top_k=25",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k1, k2, phrase, COUNT(*) AS c, SUM(v) FROM t GROUP BY k1, k2, phrase ORDER BY c DESC, k1 ASC, k2 ASC, phrase ASC LIMIT 25",
        "layout=FixedPlusStr, top_k=25",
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

    assert_sql_parity(&ctx, q_expr, "FusedDictGroupExec").await;
    assert_sql_parity(&ctx, q_raw, "FusedDictGroupExec, top_k_limit=25").await;
    assert_partial_parity(&ctx, q_expr).await;
    assert_partial_parity(&ctx, q_raw).await;
}

/// Builds one file of `(url, v)` rows drawn from `vocabulary`.
///
/// # Panics
///
/// Panics if the batch cannot be built.
fn url_file(rows: usize, vocabulary: &dyn Fn(usize) -> Option<String>) -> RecordBatch {
    RecordBatch::try_from_iter_with_nullable([
        (
            "url",
            Arc::new(
                (0..rows)
                    .map(vocabulary)
                    .collect::<arrow::array::StringArray>(),
            ) as arrow::array::ArrayRef,
            true,
        ),
        (
            "v",
            Arc::new(Int64Array::from_iter_values(
                (0..91).map(|v| v - 40).cycle().take(rows),
            )),
            false,
        ),
    ])
    .expect("file")
}

/// Counts, sums, and string extrema per URL, ordered completely.
const BY_URL: &str = "SELECT url, COUNT(*) AS c, SUM(v) AS s, MAX(url) AS hi FROM t \
                      GROUP BY url ORDER BY url NULLS FIRST";

/// A filter leaving 40 live codes of a 2,000-entry dictionary groups exactly,
/// with duplicate codes, `NULL`s, and empty strings.
#[tokio::test]
async fn sparse_dict_active_code_take_parity() {
    let url = |i: usize| match i % 2_000 {
        0 => Some(String::new()),
        1 => None,
        n => Some(format!("https://news.example.org/article/{n}/title-body")),
    };
    let ctx = setup_vortex_table(&[url_file(60_000, &url)], 1, None).await;
    let sql = "SELECT url, COUNT(*) AS c, SUM(v) AS s, MAX(url) AS hi FROM t \
               WHERE v = 7 AND url < 'https://news.example.org/article/12' \
               GROUP BY url ORDER BY url NULLS FIRST";
    assert_native_parity(&ctx, sql).await;
    assert_native_parity(&ctx, BY_URL).await;
}

/// Short and long strings compressed against unrelated vocabularies merge into
/// one group per text, whichever dictionary spelled it.
#[tokio::test]
async fn inline_compressed_onpair_single_and_mixed_parity() {
    let first = |i: usize| match i % 5 {
        0 => Some(String::new()),
        1 => None,
        2 => Some(format!("short-{}", i % 300)),
        3 => Some(format!("https://a.io/{}", i % 300)),
        _ => Some(format!(
            "https://very-long.example.com/section-{0}/alpha/beta/{0}",
            i % 300
        )),
    };
    let second = |i: usize| match i % 7 {
        0 => first(i / 7),
        _ => Some(format!("different-vocabulary-{}-zzzz-qqqq", i % 200)),
    };
    let files = [url_file(12_000, &first), url_file(12_000, &second)];
    for partitions in [1, 2] {
        assert_native_parity(&setup_vortex_table(&files, partitions, None).await, BY_URL).await;
    }
}

/// Eight workers reading files that repeat four long strings agree on one
/// group per string.
#[tokio::test]
async fn shared_dict_registry_single_flight_dedup_concurrent() {
    let url = |i: usize| {
        let host = ["alpha", "beta", "gamma", "delta"][i % 4];
        Some(format!("https://{host}.example.com/path/segment/shared"))
    };
    let files = vec![url_file(4_096, &url); 8];
    let ctx = setup_vortex_table(&files, 8, None).await;
    assert_native_parity(&ctx, BY_URL).await;
}

/// Counts and sums are conserved for key counts that select small, medium, and
/// large partition fanouts.
#[tokio::test]
async fn runtime_partition_fanout_up_to_2048_conserves_counts_and_sums() {
    for groups in [64_i64, 20_000, 400_000] {
        let rows = groups.max(100_000);
        let batch = RecordBatch::try_from_iter([
            (
                "k",
                Arc::new(Int64Array::from_iter_values(
                    (0..rows).map(|i| i * 7_919 % groups),
                )) as arrow::array::ArrayRef,
            ),
            (
                "v",
                Arc::new(Int64Array::from_iter_values(
                    (0..rows).map(|i| i % 1_003 - 500),
                )),
            ),
        ])
        .expect("batch");
        let ctx = setup_vortex_table(&[batch], 2, Some(512 << 20)).await;
        let sql = "SELECT k, COUNT(*) AS c, SUM(v) AS s FROM t GROUP BY k ORDER BY k";
        assert_native_parity(&ctx, sql).await;
    }
}
