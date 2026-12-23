//! Dictionary evaluation, reuse, and compaction parity tests.

use super::support::assert_fallback_sql_parity;
use super::support::assert_partial_parity;
use super::support::assert_sql_parity;
use super::support::setup_vortex_table;
use crate::vortex_scan::vector::DictValuesCache;
use crate::vortex_scan::vector::peel_scan_batch;
use arrow::array::ArrayRef;
use arrow::array::Int32Array;
use arrow::array::Int64Array;
use arrow::array::RecordBatch;
use arrow::array::StringArray;
use arrow::array::StringViewArray;
use arrow::datatypes::DataType;
use arrow::datatypes::Field;
use arrow::datatypes::Schema;
use arrow::datatypes::SchemaRef;
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::GreedyMemoryPool;
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::prelude::SessionContext;
use std::sync::Arc;
use vortex::array::IntoArray as _;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::DictArray;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::StructArray;
use vortex::array::arrays::VarBinViewArray;
use vortex::array::validity::Validity;
use vortex::dtype::FieldNames;
use vortex::layout::arrays::shared::Shared;
use vortex_datafusion::VortexScanBatch;

/// Builds a `regexp_replace` [`crate::vortex_scan::dict_eval::ComputedColSpec`] targeting `col_name`,
/// returning `(input_schema, physical_expr, spec)`.
///
/// # Panics
///
/// Panics if the `regexp_replace` scalar UDF is missing from [`SessionContext`].
fn build_dict_regexp_replace_spec(
    col_name: &str,
    pattern: &str,
    replacement: &str,
    group_key: bool,
) -> (
    SchemaRef,
    Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    crate::vortex_scan::dict_eval::ComputedColSpec,
) {
    use datafusion::common::ScalarValue;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};

    let df_ctx = SessionContext::new();
    let re_fn = df_ctx.state().scalar_functions()["regexp_replace"].clone();
    let in_schema = crate::vortex_scan::dict_eval::single_col_schema(&Field::new(
        col_name,
        DataType::Utf8,
        true,
    ));
    let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        re_fn,
        vec![
            Arc::new(Column::new(col_name, 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(pattern.to_owned())))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                replacement.to_owned(),
            )))),
        ],
        Arc::new(Field::new("host", DataType::Utf8, true)),
        datafusion::config::ConfigOptions::default().into(),
    ));
    let mut spec = crate::vortex_scan::dict_eval::ComputedColSpec::new(
        Arc::clone(&expr),
        vec![0],
        Arc::clone(&in_schema),
        Arc::new(Field::new("host", DataType::Utf8, true)),
    );
    if group_key {
        spec = spec.with_group_key(true);
    }
    (in_schema, expr, spec)
}

/// Builds a nullable `OnPair`-compressed URL dictionary of length `n`, returning
/// `(raw_urls, onpair_array)`.
///
/// # Panics
///
/// Panics if `OnPair` compression fails.
pub(crate) fn build_nullable_onpair_url_dict(
    n: usize,
    null_mod: usize,
    host_mod: usize,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) -> (Vec<Option<String>>, vortex::array::ArrayRef) {
    let urls: Vec<Option<String>> = (0..n)
        .map(|i| {
            if i % null_mod == 0 {
                None
            } else {
                Some(format!(
                    "https://www.host-{:02}.example.com/shared/path/segment/{i:04}",
                    i % host_mod
                ))
            }
        })
        .collect();
    let vbv =
        VarBinViewArray::from_iter_nullable_str(urls.iter().map(Option::as_deref)).into_array();
    let onpair = vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), vx_ctx)
        .expect("onpair");
    (urls, onpair)
}

/// Builds a doubly-sliced nullable `VortexColumn::RunEnd` alongside its primitive
/// `ends` array and expected logical window values.
///
/// # Panics
///
/// Panics if `RunEnd` array construction or mask execution fails.
fn build_sliced_nullable_runend_col(
    ctx: &mut vortex::array::ExecutionCtx,
) -> (
    crate::vortex_scan::vector::VortexColumn,
    PrimitiveArray,
    Vec<Option<i64>>,
) {
    use vortex::array::arrays::RunEnd;
    use vortex::array::arrays::runend::RunEndArrayExt as _;

    // Runs: [10 x 5, NULL x 3, -7 x 4, 42 x 6] -> total 18 rows.
    let ends = PrimitiveArray::from_iter([5u32, 8, 12, 18]).into_array();
    let vals = PrimitiveArray::new(
        vortex::buffer::Buffer::from(vec![10i64, 0, -7, 42]),
        Validity::from_iter([true, false, true, true]),
    )
    .into_array();
    // Slice with non-zero ree.offset() = 3, length = 13 -> logical rows [3..16).
    let ree = RunEnd::try_new_offset_length(ends.clone(), vals.clone(), 3, 13, ctx).expect("ree");
    let expected: Vec<Option<i64>> = vec![
        Some(10),
        Some(10),
        None,
        None,
        None,
        Some(-7),
        Some(-7),
        Some(-7),
        Some(-7),
        Some(42),
        Some(42),
        Some(42),
        Some(42),
    ];
    let slice_off = 1usize;
    let slice_len = 10usize;
    let ends_prim = ends.execute::<PrimitiveArray>(ctx).expect("ends");
    let vals_prim = vals.execute::<PrimitiveArray>(ctx).expect("vals");
    let vals_validity = vals_prim
        .as_ref()
        .validity()
        .expect("validity")
        .execute_mask(vals_prim.len(), ctx)
        .expect("mask");
    let col = crate::vortex_scan::vector::VortexColumn::RunEnd {
        ends: ends_prim.clone(),
        values: vals_prim,
        values_validity: vals_validity,
        offset: ree.offset() + slice_off,
        len: slice_len,
        source: ree.into_array(),
        source_offset: slice_off,
    };
    (
        col,
        ends_prim,
        expected[slice_off..slice_off + slice_len].to_vec(),
    )
}

/// Verifies `pack_fixed_col_into_u128`, `read_f64_col_row`, and
/// `vortex_col_to_arrow_slice` parity on a sliced nullable `RunEnd` column.
///
/// # Panics
///
/// Panics if any packed key, float decode, or Arrow conversion mismatches `expected_win`.
fn assert_runend_pack_f64_and_arrow_parity(
    col: crate::vortex_scan::vector::VortexColumn,
    expected_win: &[Option<i64>],
    dict_cache: &mut DictValuesCache,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use arrow::array::Array as _;

    use crate::vortex_scan::vector::arrow::vortex_col_to_arrow_slice;
    use crate::vortex_scan::vector::{pack_fixed_col_into_u128, read_f64_col_row};

    let slice_len = expected_win.len();
    let mut packed = Vec::new();
    let mut pack_valid = Vec::new();
    let pack_seg = crate::vortex_scan::vector::DecodedSegment {
        len: slice_len,
        columns: vec![col],
    };
    let pack_key_col = crate::aggregate_exec::key_layout::FixedKeyCol {
        proj_col: 0,
        data_type: DataType::Int64,
        nullable: true,
        bit_offset: 0,
        bit_width: 64,
        null_bit: Some(64),
    };
    let pack_nulls = pack_fixed_col_into_u128(
        &pack_seg,
        &pack_key_col,
        crate::vortex_scan::vector::PackColMode {
            is_first: true,
            canonicalize_floats: true,
        },
        dict_cache,
        ctx,
        &mut packed,
        Some(&mut pack_valid),
    )
    .expect("pack_fixed");
    assert!(pack_nulls);
    for (r, &exp) in expected_win.iter().enumerate() {
        assert_eq!(pack_valid[r] != 0, exp.is_some());
        if let Some(v) = exp {
            let expected_word = (1u128 << 64) | u128::from(v.cast_unsigned());
            assert_eq!(packed[r], expected_word, "packed mismatch at row {r}");
        } else {
            assert_eq!(packed[r], 0, "null packed word must be 0 at row {r}");
        }
    }

    for (r, &exp) in expected_win.iter().enumerate() {
        let got =
            read_f64_col_row(&pack_seg.columns[0], r, dict_cache, ctx).expect("read_f64_col_row");
        assert_eq!(got, exp.map(|v| v as f64));
    }
    let arrow_arr =
        vortex_col_to_arrow_slice(&pack_seg.columns[0], &DataType::Int64, ctx).expect("arrow");
    let arrow_i64 = arrow_arr
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("Int64Array");
    assert_eq!(arrow_i64.len(), slice_len);
    for (r, &exp) in expected_win.iter().enumerate() {
        let got = (!arrow_i64.is_null(r)).then(|| arrow_i64.value(r));
        assert_eq!(got, exp);
    }
}

/// Verifies non-null unsigned `RunEnd` scanning via `resolve_u64_segment` and
/// `DictCodes::RunEnd` (`visit_dict_codes` and `read_at`).
///
/// # Panics
///
/// Panics if unsigned resolution or dictionary code visitation mismatches expected values.
fn assert_runend_unsigned_and_dict_codes_parity(
    ends_prim: PrimitiveArray,
    dict_cache: &mut DictValuesCache,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::array::arrays::RunEnd;
    use vortex::array::arrays::runend::RunEndArrayExt as _;

    use crate::vortex_scan::vector::{
        DictCodes, VortexColumn, resolve_u64_segment, visit_dict_codes,
    };

    let u_vals = PrimitiveArray::from_iter([1u32, 3, 2, 0]);
    let u_ree = RunEnd::try_new_offset_length(
        ends_prim.clone().into_array(),
        u_vals.clone().into_array(),
        2,
        14,
        ctx,
    )
    .expect("u_ree");
    let u_col = VortexColumn::RunEnd {
        ends: ends_prim.clone(),
        values: u_vals.clone(),
        values_validity: vortex::mask::Mask::new_true(u_vals.len()),
        offset: u_ree.offset(),
        len: 14,
        source: u_ree.clone().into_array(),
        source_offset: 0,
    };
    let mut out_u64 = Vec::new();
    let mut out_valid = Vec::new();
    let u_nulls = resolve_u64_segment(&u_col, 14, dict_cache, ctx, &mut out_u64, &mut out_valid)
        .expect("resolve_u64");
    assert!(!u_nulls);
    let expected_codes = vec![1u64, 1, 1, 3, 3, 3, 2, 2, 2, 2, 0, 0, 0, 0];
    assert_eq!(out_u64, expected_codes);

    let dict_codes = DictCodes::RunEnd {
        ends: ends_prim,
        values: u_vals,
        ree_offset: u_ree.offset(),
        source: u_ree.into_array(),
    };
    let mut visited = Vec::new();
    visit_dict_codes(&dict_codes, 1, 10, ctx, |r, c| {
        assert_eq!(r, visited.len());
        visited.push(u64::try_from(c).expect("u64"));
    })
    .expect("visit_dict_codes");
    assert_eq!(visited, expected_codes[1..11]);
    assert_eq!(dict_codes.read_at(4, ctx).expect("read_at"), 3);
}

/// Verifies direct run-aware `RunEnd` scanning across sliced windows
/// (non-zero `ree.offset()` + segment slice offset), with and without NULL runs,
/// and for `DictCodes::RunEnd` dictionary code iteration.
#[test]
fn runend_direct_scan_sliced_with_and_without_nulls_parity() {
    use crate::vortex_scan::vector::read_i64_col_row;

    let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    let (col, ends_prim, expected_win) = build_sliced_nullable_runend_col(&mut ctx);
    let mut dict_cache = DictValuesCache::default();
    for (r, &exp) in expected_win.iter().enumerate() {
        assert_eq!(
            read_i64_col_row(&col, r, &mut dict_cache, &mut ctx).expect("row"),
            exp,
            "read_i64_col_row mismatch at row {r}"
        );
    }

    assert_runend_pack_f64_and_arrow_parity(col, &expected_win, &mut dict_cache, &mut ctx);
    assert_runend_unsigned_and_dict_codes_parity(ends_prim, &mut dict_cache, &mut ctx);
}

/// String extrema order by bytes across prefix and length boundaries.
///
/// # Panics
///
/// Panics if any pairwise comparison diverges from byte-slice ordering.
fn verify_string_extrema_order_boundaries() {
    use crate::engine::byte_extrema::ByteExtremaRegistry;
    use crate::fused::distinct_exec::plan::TextPart;

    let samples = [
        "",
        "http",
        "http:",
        "http://a.com",
        "http://b.com",
        "http://www.example.org/a",
        "http://www.example.org/b",
        "https://a.com",
        "https://www.example.org/a",
    ];
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let registry = ByteExtremaRegistry::new(&pool);
    let part = registry
        .register_part(TextPart::DirectVarBinView(VarBinViewArray::from_iter_str(
            samples,
        )))
        .expect("register dictionary");
    let rep = |code: usize| {
        ByteExtremaRegistry::pack_dict_rep(part, u32::try_from(code).expect("small dictionary"))
    };
    for (i, sa) in samples.iter().enumerate() {
        for (j, sb) in samples.iter().enumerate() {
            assert_eq!(
                registry.compare_reps(rep(i), rep(j)).expect("compare"),
                sa.as_bytes().cmp(sb.as_bytes()),
                "mismatch for `{sa}` vs `{sb}`"
            );
        }
    }
}

/// Builds a 22,000-row batch with 18,000 distinct keys to trigger mid-segment L2 overflow.
///
/// # Panics
///
/// Panics if [`RecordBatch::try_new`] fails.
fn build_mid_segment_overflow_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, true),
        Field::new("adv", DataType::Int32, true),
        Field::new("res", DataType::Int32, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("url", DataType::Utf8View, true),
    ]));
    let n = 22_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k = Vec::with_capacity(cap);
    let mut adv = Vec::with_capacity(cap);
    let mut res = Vec::with_capacity(cap);
    let mut uid = Vec::with_capacity(cap);
    let mut url = Vec::with_capacity(cap);
    for i in 0..n {
        let key = if i < 18_000 { i } else { i % 17_500 };
        k.push((i % 251 != 0).then_some(key));
        adv.push((i % 13 != 0).then_some(i % 7));
        res.push((i % 17 != 0).then_some(640 + (i % 5) * 160));
        uid.push((i % 19 != 0).then_some(i64::from(i % 9_000)));
        url.push((i % 23 != 0).then(|| {
            if i % 2 == 0 {
                format!("http://www.host{}.example.org/p/{}", i % 11, i % 97)
            } else {
                format!("https://www.host{}.example.org/p/{}", i % 11, i % 97)
            }
        }));
    }
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(k)),
            Arc::new(Int32Array::from(adv)),
            Arc::new(Int32Array::from(res)),
            Arc::new(Int64Array::from(uid)),
            Arc::new(StringViewArray::from(url)),
        ],
    )
    .expect("batch")
}

/// One segment with more than 16,384 distinct keys keeps `SUM`, `COUNT(*)`,
/// `AVG`, `MIN(str)` and `COUNT(DISTINCT)` exact in both `Final` and
/// `Partial -> Final` modes.
#[tokio::test]
async fn columnar_l2_mid_segment_overflow_and_cmp_fast_path_parity() {
    verify_string_extrema_order_boundaries();
    let batch = build_mid_segment_overflow_batch();
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;
    assert_fallback_sql_parity(
        &ctx,
        "SELECT k, SUM(adv) AS s, COUNT(*) AS c, AVG(res) AS a, MIN(url) AS m, COUNT(DISTINCT uid) AS d \
         FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30",
    )
    .await;
    assert_partial_parity(
        &ctx,
        "SELECT k, SUM(adv) AS s, COUNT(*) AS c, AVG(res) AS a, MIN(url) AS m \
         FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30",
    )
    .await;
}

/// Compares a materialized `Utf8` column against DataFusion's direct evaluation
/// of `expr` over `raw_vals`, asserting row-for-row null and string equality.
///
/// # Panics
///
/// Panics if Arrow conversion, DataFusion evaluation, or any row comparison fails.
fn assert_utf8_col_matches_df_expr(
    actual_col: &crate::vortex_scan::vector::VortexColumn,
    raw_vals: &[Option<&str>],
    in_schema: SchemaRef,
    expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    pattern: &str,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    use arrow::array::Array as _;

    let actual_arrow = crate::vortex_scan::vector::arrow::vortex_col_to_arrow_slice(
        actual_col,
        &DataType::Utf8,
        vx_ctx,
    )
    .expect("actual arrow");
    let actual = actual_arrow
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("Utf8 array");

    let ref_input: ArrayRef = Arc::new(StringArray::from(raw_vals.to_vec()));
    let ref_batch = RecordBatch::try_new(in_schema, vec![ref_input]).expect("ref batch");
    let expected_arrow = expr
        .evaluate(&ref_batch)
        .expect("df eval")
        .into_array(raw_vals.len())
        .expect("into_array");
    let expected = expected_arrow
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("expected Utf8");

    assert_eq!(actual.len(), expected.len());
    for (i, raw) in raw_vals.iter().enumerate() {
        assert_eq!(
            actual.is_null(i),
            expected.is_null(i),
            "null mismatch at row {i} ({raw:?}) for pattern {pattern}",
        );
        if !expected.is_null(i) {
            assert_eq!(
                actual.value(i),
                expected.value(i),
                "value mismatch at row {i} ({raw:?}) for pattern {pattern}",
            );
        }
    }
}

/// Evaluates `PrefixDelimExtract` over a `Dict(Shared(OnPair))` built from
/// `raw_vals`, asserting zero `Shared(OnPair)` decompression and exact DataFusion parity.
///
/// # Panics
///
/// Panics if kernel detection, zero-decompression, or parity assertions fail.
fn assert_prefix_delim_onpair_case(
    raw_vals: &[Option<&str>],
    pattern: &str,
    replacement: &str,
    expected_strip_www: bool,
    session: &vortex::session::VortexSession,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::layout::arrays::shared::SharedArrayExt as _;

    let vbv = VarBinViewArray::from_iter_nullable_str(raw_vals.iter().copied()).into_array();
    let onpair = vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), vx_ctx)
        .expect("onpair");
    let shared = Shared::new(onpair.into_array());
    let n = raw_vals.len();
    let codes =
        PrimitiveArray::from_iter((0..n).map(|i| u16::try_from(i).expect("u16"))).into_array();
    let dict_arr = DictArray::try_new(codes, shared.clone().into_array())
        .expect("dict")
        .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![dict_arr],
        n,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let mut segs =
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], vx_ctx).expect("peel");

    let (in_schema, expr, spec) =
        build_dict_regexp_replace_spec("url", pattern, replacement, false);
    assert_eq!(
        spec.native_kernel,
        Some(
            crate::vortex_scan::dict_eval::NativeKernel::PrefixDelimExtract(
                crate::storage::dictionary::derive::PrefixDelimPattern {
                    strip_www: expected_strip_www,
                }
            )
        ),
        "expected PrefixDelimExtract detection for pattern {pattern}"
    );

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let shared_eval = crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(&pool);
    let mut eval_cache = crate::vortex_scan::dict_eval::DictEvalCache::default();
    let mut eval_ctx = crate::vortex_scan::dict_eval::DictEvalCtx {
        cache: &mut eval_cache,
        shared_eval: &shared_eval,
        session,
        ctx: &mut *vx_ctx,
    };
    crate::vortex_scan::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
        .expect("materialize prefix_delim");
    assert!(
        !shared.is_cached(),
        "PrefixDelimExtract over OnPair must not decompress Shared(OnPair)"
    );
    assert_utf8_col_matches_df_expr(
        &segs[0].columns[1],
        raw_vals,
        in_schema,
        &expr,
        pattern,
        vx_ctx,
    );
}

/// Verifies `eval_native_prefix_delim_with_stats` takes the prefix-only early-stop
/// path even when the production `OnPair` dictionary contains `b'\n'`.
///
/// # Panics
///
/// Panics if the dictionary lacks `b'\n'` or early-stop stats do not advance.
fn assert_prefix_delim_early_stop_with_newline_dict(
    newline_samples: &[Option<&str>],
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    let vbv_nl =
        VarBinViewArray::from_iter_nullable_str(newline_samples.iter().copied()).into_array();
    let onpair_nl =
        vortex_onpair::onpair_compress(&vbv_nl, vortex_onpair::Config::default(), vx_ctx)
            .expect("onpair with newline");
    assert!(
        onpair_nl
            .as_opt::<vortex_onpair::OnPair>()
            .expect("onpair array")
            .dict_bytes()
            .as_slice()
            .contains(&b'\n'),
        "expected OnPair dictionary to contain b'\\n' token"
    );
    let out_field = Field::new("host", DataType::Utf8, true);
    let (_, stats) = crate::vortex_scan::dict_eval::eval_native_prefix_delim_with_stats(
        &onpair_nl,
        crate::storage::dictionary::derive::PrefixDelimPattern { strip_www: true },
        &out_field,
        false,
        vx_ctx,
    )
    .expect("eval with stats")
    .expect("onpair fast path");
    assert!(
        stats.early_stopped_rows >= 3,
        "expected matching rows without tail newline to stop early at '/' even when OnPair dict contains b'\\n' (stats={stats:?})"
    );
    assert!(
        stats.tail_tokens_skipped > 0,
        "expected trailing URL tokens to be skipped without decoding (stats={stats:?})"
    );
}

/// Verifies `NativeKernel::PrefixDelimExtract` directly over compressed `OnPair`
/// dictionaries matches DataFusion's `regexp_replace` across `http://`, `https://`,
/// `www.`, `http://www./...` backtracking, empty host `http:///...`, missing
/// trailing `/`, non-matching strings, empty strings, NULLs, multi-byte UTF-8,
/// and embedded newlines without decompressing the `Shared(OnPair)` array.
#[tokio::test]
async fn prefix_delim_extract_onpair_parity_with_datafusion() {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();

    let samples: Vec<Option<&str>> = vec![
        Some("http://example.com/path/to/page?x=1&y=2"),
        Some("https://www.example.com/a/b/c/d/e"),
        Some("http://www.www.example.com/nested"),
        Some("http://www./only-www-host"),
        Some("http:///empty-host"),
        Some("https:///empty-https"),
        Some("http://no-trailing-slash.example.com"),
        Some("https://www.no-trailing-slash.example.com"),
        Some("foo/bar/no-scheme"),
        Some(""),
        None,
        Some("https://www.bücher.de/pfad/日本語"),
        Some("http://sub.домен.рф/путь"),
    ];

    assert_prefix_delim_onpair_case(
        &samples,
        r"^https?://(?:www\.)?([^/]+)/.*$",
        r"\1",
        true,
        &session,
        &mut vx_ctx,
    );
    assert_prefix_delim_onpair_case(
        &samples,
        r"^https?://([^/]+)/.*$",
        "$1",
        false,
        &session,
        &mut vx_ctx,
    );

    let newline_samples: Vec<Option<&str>> = vec![
        Some("http://example.com/line1\nline2/very/long/tail/after/newline"),
        Some("https://www.example.com/ok/path/with/a/very/long/tail/segment/0123456789/abcdef"),
        Some("http://host\nline/tail/with/many/trailing/bytes/0123456789/abcdef"),
        Some("https://www.alpha.example.org/deep/nested/url/path/query?foo=bar&baz=qux"),
        None,
    ];
    assert_prefix_delim_onpair_case(
        &newline_samples,
        r"^https?://(?:www\.)?([^/]+)/.*$",
        r"\1",
        true,
        &session,
        &mut vx_ctx,
    );
    assert_prefix_delim_early_stop_with_newline_dict(&newline_samples, &mut vx_ctx);
}

/// Spawns a thread calling `SharedDictEvalRegistry::get_or_eval` for `expr_idx = 0`,
/// tracking active/max/total build invocations and optionally synchronizing on
/// `(entered, release)` barriers. Returns `Ok(true)` if `Some` was produced.
fn spawn_gated_dict_eval_flight(
    registry: Arc<crate::vortex_scan::dict_eval::SharedDictEvalRegistry>,
    source_vals: vortex::array::ArrayRef,
    result_arr: Option<vortex::array::ArrayRef>,
    counters: [Arc<std::sync::atomic::AtomicUsize>; 3],
    barriers: Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>,
) -> std::thread::JoinHandle<datafusion::error::Result<bool>> {
    use std::sync::atomic::Ordering;

    let [active, max_c, att] = counters;
    std::thread::spawn(move || {
        registry
            .get_or_eval(&source_vals, 0, |_| {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(cur, Ordering::SeqCst);
                att.fetch_add(1, Ordering::SeqCst);
                if let Some((entered, release)) = &barriers {
                    entered.wait();
                    release.wait();
                }
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(result_arr.clone().map(|values| {
                    crate::vortex_scan::dict_eval::CachedEvalResult::Values {
                        values,
                        compacted: None,
                    }
                }))
            })
            .map(|opt| opt.is_some())
    })
}

/// Drives three concurrent threads (A fallback -> B retry -> C waiter) against
/// `registry` and asserts strict single-flight exclusion (`max_concurrent == 1`, `attempts == 2`).
///
/// # Panics
///
/// Panics if any thread fails or single-flight exclusion is violated.
fn run_single_flight_fallback_and_retry_threads(
    registry: &Arc<crate::vortex_scan::dict_eval::SharedDictEvalRegistry>,
    source_vals: &vortex::array::ArrayRef,
    result_arr_0: &vortex::array::ArrayRef,
) {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let active_builders = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::new(AtomicUsize::new(0));
    let counters = || {
        [
            Arc::clone(&active_builders),
            Arc::clone(&max_concurrent),
            Arc::clone(&attempts),
        ]
    };
    let a_in_flight = Arc::new(Barrier::new(2));
    let release_a = Arc::new(Barrier::new(2));
    let b_in_flight = Arc::new(Barrier::new(2));
    let release_b = Arc::new(Barrier::new(2));

    let thread_a = spawn_gated_dict_eval_flight(
        Arc::clone(registry),
        source_vals.clone(),
        None,
        counters(),
        Some((Arc::clone(&a_in_flight), Arc::clone(&release_a))),
    );
    a_in_flight.wait();

    let thread_b = spawn_gated_dict_eval_flight(
        Arc::clone(registry),
        source_vals.clone(),
        Some(result_arr_0.clone()),
        counters(),
        Some((Arc::clone(&b_in_flight), Arc::clone(&release_b))),
    );
    registry.wait_until_waiters(1);

    release_a.wait();
    assert!(
        !thread_a
            .join()
            .expect("thread A join")
            .expect("thread A ok")
    );
    b_in_flight.wait();

    let thread_c = spawn_gated_dict_eval_flight(
        Arc::clone(registry),
        source_vals.clone(),
        Some(result_arr_0.clone()),
        counters(),
        None,
    );
    registry.wait_until_waiters(1);

    release_b.wait();
    assert!(
        thread_b
            .join()
            .expect("thread B join")
            .expect("thread B ok")
    );
    assert!(
        thread_c
            .join()
            .expect("thread C join")
            .expect("thread C ok")
    );

    assert_eq!(
        max_concurrent.load(Ordering::SeqCst),
        1,
        "single-flight must never run two concurrent evaluations for the same key"
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "expected exactly 1 failed/fallback attempt + 1 successful retry"
    );
}

/// Verifies `SharedDictEvalRegistry` preserves strict single-flight exclusion
/// across fallback (`Ok(None)`) retries without splitting flights, duplicates
/// neither entries nor reservations, and accurately accounts for retained
/// `source_values` exactly once across multiple expressions on the same dict.
#[test]
fn shared_dict_eval_single_flight_fallback_retry_and_source_accounting() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let registry = Arc::new(crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(
        &pool,
    ));
    let source_vals =
        VarBinViewArray::from_iter_str((0..256).map(|i| {
            format!("https://www.example-{i:03}.com/very/long/shared/path/segment/{i:04}")
        }))
        .into_array();
    let source_bytes = usize::try_from(source_vals.nbytes()).expect("nbytes fits in usize");
    assert!(source_bytes > 0);

    let result_arr_0 =
        VarBinViewArray::from_iter_str((0..256).map(|i| format!("host-{i:03}"))).into_array();
    let result_0_bytes = usize::try_from(result_arr_0.nbytes()).expect("nbytes fits in usize");

    run_single_flight_fallback_and_retry_threads(&registry, &source_vals, &result_arr_0);
    assert_eq!(registry.entry_count(), 1);
    assert_eq!(
        registry.reserved_bytes(),
        result_0_bytes + source_bytes + registry.index_bytes(),
        "reservation must account for evaluated result + retained source_values once"
    );

    let result_arr_1 =
        VarBinViewArray::from_iter_str((0..256).map(|i| format!("alt-{i:03}"))).into_array();
    let result_1_bytes = usize::try_from(result_arr_1.nbytes()).expect("nbytes fits in usize");
    let res1 = registry
        .get_or_eval(&source_vals, 1, |_| {
            Ok(Some(
                crate::vortex_scan::dict_eval::CachedEvalResult::Values {
                    values: result_arr_1,
                    compacted: None,
                },
            ))
        })
        .expect("expr 1 ok");
    assert!(res1.is_some());
    assert_eq!(registry.entry_count(), 2);
    assert_eq!(
        registry.reserved_bytes(),
        result_0_bytes + result_1_bytes + source_bytes + registry.index_bytes(),
        "shared source_values must not be double-charged across expressions"
    );

    drop(res1);
    drop(registry);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping SharedDictEvalRegistry must release all result and source reservations"
    );
}

/// Unit-verifies automatic compaction (`512 -> 16` unique hosts) and reservation
/// release on drop for [`crate::vortex_scan::dict_eval::SharedDictEvalRegistry`].
///
/// # Panics
///
/// Panics if compaction does not activate, NULL remap entries mismatch, or memory leaks.
fn verify_compacted_dict_eval_unit_lifecycle(
    session: &vortex::session::VortexSession,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let dict_len = 512usize;
    let (_, onpair) = build_nullable_onpair_url_dict(dict_len, 37, 16, vx_ctx);
    let codes = PrimitiveArray::from_iter((0..1_024u16).map(|i| i % 512)).into_array();
    let dict_arr = DictArray::try_new(codes, onpair)
        .expect("dict")
        .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["referer"]),
        vec![dict_arr],
        1_024,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let mut segs =
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], vx_ctx).expect("peel");

    let (_, _, spec) =
        build_dict_regexp_replace_spec("referer", r"^https?://(?:www\.)?([^/]+)/.*$", r"\1", true);
    let shared_eval = crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(&pool);
    assert_eq!(shared_eval.reserved_bytes(), 0);
    let mut eval_cache = crate::vortex_scan::dict_eval::DictEvalCache::default();
    let mut eval_ctx = crate::vortex_scan::dict_eval::DictEvalCtx {
        cache: &mut eval_cache,
        shared_eval: &shared_eval,
        session,
        ctx: vx_ctx,
    };
    crate::vortex_scan::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
        .expect("materialize compacted");
    assert!(
        shared_eval.reserved_bytes() > 0,
        "SharedDictEvalRegistry must charge its MemoryReservation"
    );
    match &segs[0].columns[1] {
        crate::vortex_scan::vector::VortexColumn::Dict { compacted, .. } => {
            let comp = compacted
                .as_ref()
                .expect("512 -> 16 unique hosts must trigger automatic compaction");
            assert_eq!(comp.remap.len(), dict_len);
            assert_eq!(comp.unique_values.len(), 16);
            assert_eq!(
                comp.remap[0],
                crate::vortex_scan::dict_eval::COMPACT_NULL_ID
            );
            assert_eq!(
                comp.remap[37],
                crate::vortex_scan::dict_eval::COMPACT_NULL_ID
            );
        }
        _ => panic!("expected Dict column"),
    }
    drop(eval_cache);
    drop(segs);
    drop(shared_eval);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping SharedDictEvalRegistry must release all reserved memory"
    );
}

/// Verifies compacted `SharedDictEvalRegistry` evaluation, bounded-pool
/// reservation accounting, and exact SQL parity in both `Final` and `Partial`
/// aggregation modes with NULLs and low-cardinality extracted GROUP BY keys.
#[tokio::test]
async fn shared_dict_eval_compaction_parity_final_and_partial_modes() {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    verify_compacted_dict_eval_unit_lifecycle(&session, &mut vx_ctx);

    let schema = Arc::new(Schema::new(vec![Field::new(
        "referer",
        DataType::Utf8View,
        true,
    )]));
    let mut refs: Vec<Option<String>> = Vec::with_capacity(4_096);
    for i in 0..4_096usize {
        if i % 29 == 0 {
            refs.push(None);
        } else if i % 41 == 0 {
            refs.push(Some(String::new()));
        } else {
            let host_id = i % 16;
            let path_id = i % 512;
            refs.push(Some(format!(
                "https://www.domain-{host_id:02}.example.com/shared/prefix/segment/{path_id:04}"
            )));
        }
    }
    let batch =
        RecordBatch::try_new(schema, vec![Arc::new(StringViewArray::from(refs))]).expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;
    let sql = "SELECT regexp_replace(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS host, \
                      COUNT(*) AS c, \
                      AVG(octet_length(referer)) AS avg_len, \
                      MIN(referer) AS min_ref, \
                      MAX(referer) AS max_ref \
               FROM t \
               GROUP BY host \
               ORDER BY c DESC, host ASC";

    assert_sql_parity(&ctx, sql, "FusedDictGroupExec").await;
    assert_partial_parity(&ctx, sql).await;
}

/// Verifies high-cardinality `OnPair` dictionaries (`unique_len > N/2`) abort
/// fused `FlatTagTable` compaction cleanly and match DataFusion row-for-row.
///
/// # Panics
///
/// Panics if compaction fails to abort or output values diverge from DataFusion.
fn verify_fused_compaction_abort_parity(vx_ctx: &mut vortex::array::ExecutionCtx) {
    use arrow::array::Array as _;

    let n_abort = 300usize;
    let abort_urls: Vec<Option<String>> = (0..n_abort)
        .map(|i| {
            if i % 29 == 0 {
                None
            } else if i % 43 == 0 {
                Some(format!("no-scheme-entry-{i}"))
            } else {
                Some(format!("https://www.uniq-{i:04}.example.com/tail/path/{i}"))
            }
        })
        .collect();
    let abort_refs: Vec<Option<&str>> = abort_urls.iter().map(Option::as_deref).collect();
    let vbv_abort = VarBinViewArray::from_iter_nullable_str(abort_refs.clone()).into_array();
    let onpair_abort =
        vortex_onpair::onpair_compress(&vbv_abort, vortex_onpair::Config::default(), vx_ctx)
            .expect("onpair abort");
    let out_field = Field::new("host", DataType::Utf8, true);
    let (res_abort, stats_abort) =
        crate::vortex_scan::dict_eval::eval_native_prefix_delim_with_stats(
            &onpair_abort,
            crate::storage::dictionary::derive::PrefixDelimPattern { strip_www: true },
            &out_field,
            true,
            vx_ctx,
        )
        .expect("eval abort")
        .expect("onpair fast path");
    assert!(
        stats_abort.early_stopped_rows > 0 && stats_abort.tail_tokens_skipped > 0,
        "expected prefix-only early stopping during compaction abort path"
    );
    let abort_vals = match res_abort {
        crate::vortex_scan::dict_eval::CachedEvalResult::Values { values, compacted } => {
            assert!(
                compacted.is_none(),
                "unique_len > N/2 must abort compaction and return compacted = None"
            );
            assert_eq!(values.len(), n_abort);
            values
        }
        crate::vortex_scan::dict_eval::CachedEvalResult::Constant(_) => panic!("expected Values"),
    };

    let (in_schema, expr, _) =
        build_dict_regexp_replace_spec("referer", r"^https?://(?:www\.)?([^/]+)/.*$", r"\1", false);
    let ref_batch = RecordBatch::try_new(
        in_schema,
        vec![Arc::new(StringArray::from(abort_refs)) as ArrayRef],
    )
    .expect("ref batch");
    let expected_arr = expr
        .evaluate(&ref_batch)
        .expect("df eval")
        .into_array(n_abort)
        .expect("into_array");
    let expected_utf8 = expected_arr
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("expected Utf8");
    let actual_arr =
        vortex::arrow::ExecuteArrowExt::execute_arrow(abort_vals, Some(&out_field), vx_ctx)
            .expect("actual arrow");
    let actual_utf8 = actual_arr
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("actual Utf8");
    for i in 0..n_abort {
        assert_eq!(actual_utf8.is_null(i), expected_utf8.is_null(i));
        if !expected_utf8.is_null(i) {
            assert_eq!(actual_utf8.value(i), expected_utf8.value(i));
        }
    }
}

/// Builds a 64-row peeled segment with a materialized compacted `Dict` column
/// (`values.len() == 8 < raw_dict_len == 512`) and returns `(seg_codes, seg)`.
///
/// # Panics
///
/// Panics if compression, materialization, or compaction assertions fail.
fn build_compacted_consumer_segment(
    session: &vortex::session::VortexSession,
    pool: &Arc<dyn MemoryPool>,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) -> (Vec<u16>, crate::vortex_scan::vector::DecodedSegment) {
    let n_comp = 512usize;
    let comp_urls: Vec<Option<String>> = (0..n_comp)
        .map(|i| {
            if i % 19 == 0 {
                None
            } else {
                Some(format!(
                    "https://www.site-{:02}.example.org/long/path/{i:04}",
                    i % 8
                ))
            }
        })
        .collect();
    let vbv_comp = VarBinViewArray::from_iter_nullable_str(comp_urls.iter().map(Option::as_deref))
        .into_array();
    let onpair_comp =
        vortex_onpair::onpair_compress(&vbv_comp, vortex_onpair::Config::default(), vx_ctx)
            .expect("onpair comp");
    let seg_rows = 64usize;
    let seg_codes: Vec<u16> = (0..seg_rows)
        .map(|r| u16::try_from((r * 7) % n_comp).expect("u16"))
        .collect();
    let codes_arr = PrimitiveArray::new(
        vortex::buffer::Buffer::from(seg_codes.clone()),
        Validity::from_iter((0..seg_rows).map(|r| r % 11 != 0)),
    )
    .into_array();
    let dict_arr = DictArray::try_new(codes_arr, onpair_comp)
        .expect("dict")
        .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["referer"]),
        vec![dict_arr],
        seg_rows,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let mut segs =
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], vx_ctx).expect("peel");

    let (_, _, spec) =
        build_dict_regexp_replace_spec("referer", r"^https?://(?:www\.)?([^/]+)/.*$", r"\1", true);
    let shared_eval = crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(pool);
    let mut eval_cache = crate::vortex_scan::dict_eval::DictEvalCache::default();
    let mut eval_ctx = crate::vortex_scan::dict_eval::DictEvalCtx {
        cache: &mut eval_cache,
        shared_eval: &shared_eval,
        session,
        ctx: vx_ctx,
    };
    crate::vortex_scan::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
        .expect("materialize compacted");
    match &segs[0].columns[1] {
        crate::vortex_scan::vector::VortexColumn::Dict {
            values, compacted, ..
        } => {
            assert_eq!(
                values.len(),
                8,
                "fused compaction must skip 512-entry array"
            );
            assert_eq!(compacted.as_ref().expect("compacted").remap.len(), n_comp);
        }
        _ => panic!("expected Dict column"),
    }
    (seg_codes, segs.remove(0))
}

/// The generic Arrow consumer reads a compacted dictionary column through its
/// remap, keeping code nulls and dictionary nulls.
///
/// # Panics
///
/// Panics if the consumer returns an unexpected string or validity value.
fn verify_generic_compacted_dict_consumer(
    session: &vortex::session::VortexSession,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    use crate::vortex_scan::vector::arrow::vortex_col_to_arrow_slice;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let (seg_codes, seg) = build_compacted_consumer_segment(session, &pool, vx_ctx);
    let actual = vortex_col_to_arrow_slice(&seg.columns[1], &DataType::Utf8, vx_ctx)
        .expect("vortex_col_to_arrow_slice");
    let expected: StringArray = seg_codes
        .iter()
        .enumerate()
        .map(|(r, &code)| {
            let null = r % 11 == 0 || code.is_multiple_of(19);
            (!null).then(|| format!("site-{:02}.example.org", code % 8))
        })
        .collect();
    assert_eq!(
        actual.as_any().downcast_ref::<StringArray>(),
        Some(&expected)
    );
}

/// Verifies end-to-end SQL parity for `FixedPlusStr` and `COUNT(DISTINCT)` over
/// a compacted `GROUP BY` key expression.
///
/// # Panics
///
/// Panics if batch construction or SQL parity assertions fail.
async fn verify_compacted_fixed_plus_str_and_distinct_sql_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int32, false),
        Field::new("referer", DataType::Utf8View, true),
        Field::new("user_id", DataType::Int32, false),
    ]));
    let mut grps = Vec::with_capacity(2_048);
    let mut refs = Vec::with_capacity(2_048);
    let mut uids = Vec::with_capacity(2_048);
    for i in 0..2_048usize {
        grps.push(i32::try_from(i % 4).expect("i32"));
        uids.push(i32::try_from(i % 50).expect("i32"));
        if i % 23 == 0 {
            refs.push(None);
        } else {
            refs.push(Some(format!(
                "https://www.host-{:02}.example.com/path/{:04}",
                i % 10,
                i % 400
            )));
        }
    }
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(grps)),
            Arc::new(StringViewArray::from(refs)),
            Arc::new(Int32Array::from(uids)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;
    assert_sql_parity(
        &ctx,
        "SELECT grp, \
                regexp_replace(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS host, \
                COUNT(*) AS c \
         FROM t \
         GROUP BY grp, host \
         ORDER BY grp ASC, host ASC",
        "layout=FixedPlusStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT regexp_replace(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS host, \
                COUNT(DISTINCT user_id) AS u \
         FROM t \
         GROUP BY host \
         ORDER BY host ASC",
        "layout=FixedPlusStr",
    )
    .await;
}

/// Verifies (1) fused `FlatTagTable` compaction abort fallback when
/// `unique_len > n / 2` (reconstructing `0..row` cleanly and producing an
/// exact full `N`-entry `VarBinViewArray` matching DataFusion) and (2) safe
/// consumption of compacted `VortexColumn::Dict` (where `values.len() == unique_len`)
/// across `vortex_col_to_arrow_slice`, `FixedPlusStr`, and `COUNT(DISTINCT)`.
#[tokio::test]
async fn fused_compaction_abort_and_non_preagg_compacted_consumers_parity() {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();

    verify_fused_compaction_abort_parity(&mut vx_ctx);
    verify_generic_compacted_dict_consumer(&session, &mut vx_ctx);
    verify_compacted_fixed_plus_str_and_distinct_sql_parity().await;
}

/// Asserts `SharedDictEvalRegistry::get_or_build_onpair_view` rejects under a
/// tight memory pool of `limit` bytes and rolls back all reservations cleanly.
///
/// # Panics
///
/// Panics if the call succeeds, returns a non-OOM error, or leaks reservations.
fn assert_tight_pool_onpair_view_oom(
    onpair: &vortex::array::ArrayRef,
    limit: usize,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let tight_reg = crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(&tight_pool);
    let err = tight_reg
        .get_or_build_onpair_view(onpair, vx_ctx)
        .err()
        .expect("tight pool must reject SharedOnPairView reservation");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert_eq!(tight_reg.onpair_view_count(), 0);
    assert_eq!(tight_reg.reserved_bytes(), 0);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies `SharedDictEvalRegistry::get_or_build_onpair_view` single-flight
/// concurrent reuse (one unpacked `SharedOnPairView` shared across threads),
/// exact `MemoryReservation` accounting (including nullable `Mask::Values`
/// bytes and deduplicated `source_values`), OOM rollback on a tight pool, and
/// full reservation release on drop.
#[tokio::test]
async fn shared_onpair_view_single_flight_reuse_oom_and_release() {
    use std::sync::Barrier;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let (_, onpair) = build_nullable_onpair_url_dict(512, 17, 16, &mut vx_ctx);
    let source_bytes = usize::try_from(onpair.nbytes()).expect("nbytes fits in usize");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let registry = Arc::new(crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(
        &pool,
    ));
    let n_threads = 4usize;
    let start_barrier = Arc::new(Barrier::new(n_threads));
    let mut handles = Vec::with_capacity(n_threads);
    for _ in 0..n_threads {
        let reg = Arc::clone(&registry);
        let src = onpair.clone();
        let sess = session.clone();
        let bar = Arc::clone(&start_barrier);
        handles.push(std::thread::spawn(move || {
            let mut local_ctx = sess.create_execution_ctx();
            bar.wait();
            reg.get_or_build_onpair_view(&src, &mut local_ctx)
                .expect("build onpair view")
                .expect("is onpair")
        }));
    }
    let views: Vec<Arc<crate::storage::dictionary::onpair::CompressedOnPairDict>> = handles
        .into_iter()
        .map(|h| h.join().expect("join"))
        .collect();
    for v in &views[1..] {
        assert!(
            Arc::ptr_eq(&views[0], v),
            "all concurrent callers must share one unpacked SharedOnPairView"
        );
    }
    assert_eq!(registry.onpair_view_count(), 1);
    let expected_reserved = views[0].allocated_bytes().saturating_add(source_bytes);
    assert_eq!(
        registry.reserved_bytes(),
        expected_reserved + registry.index_bytes(),
        "reservation must equal index + view.allocated_bytes() (including Mask::Values) + source_bytes"
    );
    drop(views);
    drop(registry);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping SharedDictEvalRegistry must release all SharedOnPairView reservations"
    );

    assert_tight_pool_onpair_view_oom(&onpair, expected_reserved.saturating_sub(1), &mut vx_ctx);
}

/// Serves files of `(id, phrase)` rows whose dictionaries list the same 256
/// strings in different orders, beside `NULL` and empty strings.
///
/// # Panics
///
/// Panics if the table cannot be built.
async fn phrase_table(rows: i64, partitions: usize) -> SessionContext {
    let file = |salt: i64| {
        let phrase = |i: i64| match i % 97 {
            0 => None,
            1 => Some(String::new()),
            _ => Some(format!("fp128-composite-phrase-{:04}", (i * salt) % 256)),
        };
        RecordBatch::try_from_iter_with_nullable([
            (
                "id",
                Arc::new(Int64Array::from_iter_values((0..rows).map(|i| i % 4_001))) as ArrayRef,
                false,
            ),
            (
                "wide",
                Arc::new(Int64Array::from_iter_values((0..rows).map(|i| i % 3))),
                false,
            ),
            (
                "phrase",
                Arc::new((0..rows).map(phrase).collect::<StringArray>()),
                true,
            ),
        ])
        .expect("file")
    };
    setup_vortex_table(&[file(1), file(3)], partitions, None).await
}

/// Fixed-plus-string groups are identified by 128-bit fingerprints: narrow and
/// wide keys over differing dictionaries merge exactly on one and four
/// partitions, string ties order lexically, and no key text is copied into the
/// worker arena because every string arrives as a dictionary code.
#[tokio::test]
async fn test_wave_s4_fixed_plus_str_fp128_zero_byte_eq_and_zero_arena_copy() {
    use super::support::{
        assert_native_parity, collect_native_and_baseline, find_vortex_agg, metric,
    };
    use crate::diagnostics::DICT_SLICES_MATERIALIZED_METRIC;

    for partitions in [1, 4] {
        let ctx = phrase_table(60_000, partitions).await;
        for keys in ["id, phrase", "id, wide, phrase"] {
            let sql = format!(
                "SELECT {keys}, COUNT(*) AS c, SUM(id) AS s FROM t GROUP BY {keys} \
                 ORDER BY c DESC, phrase, {keys}"
            );
            assert_native_parity(&ctx, &sql).await;
            assert_native_parity(&ctx, &format!("{sql} LIMIT 25")).await;
        }
        let sql = "SELECT id, phrase, COUNT(*) AS c, SUM(id) AS s FROM t \
                   GROUP BY id, phrase ORDER BY id, phrase";
        let (plan, _, _) = collect_native_and_baseline(&ctx, sql).await;
        let agg = find_vortex_agg(&plan).expect("native");
        assert!(
            metric(agg, DICT_SLICES_MATERIALIZED_METRIC) > 0,
            "codes, not copied text"
        );
    }
}

/// Serves URL rows over `files`, each with its own dictionary: shared-prefix
/// URLs of varying length, URLs that match no domain, and `NULL`s.
///
/// # Panics
///
/// Panics if the table cannot be built.
async fn referer_table(files: &[(usize, usize)], pool: Option<usize>) -> SessionContext {
    let batches: Vec<RecordBatch> = files
        .iter()
        .enumerate()
        .map(|(file, &(urls, rows))| {
            let url = |i: usize| match i % 41 {
                0 => None,
                1 => Some(format!("no-domain-{i}")),
                _ => {
                    let id = (i * 7_919 + file) % urls;
                    Some(format!(
                        "https://www.domain-{:03}.example.com/s/{id:06}/{}",
                        id % 100,
                        "p".repeat(id % 17)
                    ))
                }
            };
            RecordBatch::try_from_iter_with_nullable([(
                "referer",
                Arc::new((0..rows).map(url).collect::<StringArray>()) as ArrayRef,
                true,
            )])
            .expect("file")
        })
        .collect();
    setup_vortex_table(&batches, 1, pool).await
}

/// Groups referers by extracted host with every aggregate a dictionary can
/// answer per entry.
const BY_HOST: &str = "SELECT regexp_replace(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS h, \
                       COUNT(*) AS c, AVG(octet_length(referer)) AS l, MIN(referer) AS lo, \
                       MAX(referer) AS hi FROM t GROUP BY h ORDER BY h NULLS FIRST";

/// String extrema and raw string keys with shared prefixes and `NULL`s are
/// exact when grouped by a value derived from the same dictionary.
#[tokio::test]
async fn lazy_onpair_minmax_compacted_preagg_parity() {
    let ctx = referer_table(&[(512, 20_000)], None).await;
    assert_sql_parity(&ctx, BY_HOST, "FusedDictGroupExec").await;
}

/// A dictionary far larger than its set of derived hosts groups exactly across
/// two files.
#[tokio::test]
async fn pending_dict_pre_agg_admits_large_compacted_sorted_flat_dict_with_exact_parity() {
    let ctx = referer_table(&[(30_000, 60_000), (30_000, 60_000)], Some(256 << 20)).await;
    assert_sql_parity(&ctx, BY_HOST, "FusedDictGroupExec").await;
}

/// A pool too small for the dictionary refuses the query and keeps no charge.
#[tokio::test]
async fn pending_dict_pre_agg_rejects_oversized_alloc_under_tight_pool_with_zero_reserved() {
    let ctx = referer_table(&[(30_000, 60_000)], Some(64 << 10)).await;
    let plan = crate::fused::fuse_vortex_plans(super::support::plan_sql(&ctx, BY_HOST).await);
    let text = datafusion::physical_plan::displayable(plan.as_ref())
        .indent(true)
        .to_string();
    assert!(text.contains("FusedDictGroupExec"), "{text}");
    let err = datafusion::physical_plan::collect(plan, ctx.task_ctx())
        .await
        .expect_err("the dictionary does not fit");
    assert!(
        matches!(err.find_root(), DataFusionError::ResourcesExhausted(_)),
        "{err}"
    );
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Files moving between small, large, and again small dictionaries with
/// overlapping hosts leave no state behind between dictionaries.
#[tokio::test]
async fn pending_dict_pre_agg_fallback_compacted_to_direct_compacted_exact_parity() {
    let files = [
        (24, 9_000),
        (20_000, 30_000),
        (600, 9_000),
        (20_000, 30_000),
        (12, 9_000),
    ];
    let ctx = referer_table(&files, None).await;
    assert_sql_parity(&ctx, BY_HOST, "FusedDictGroupExec").await;
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}
