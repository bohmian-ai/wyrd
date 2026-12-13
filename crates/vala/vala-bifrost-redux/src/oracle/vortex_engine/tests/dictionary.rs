/// Verifies direct run-aware `RunEnd` scanning across sliced windows
/// (non-zero `ree.offset()` + segment slice offset), with and without NULL runs,
/// and for `DictCodes::RunEnd` dictionary code iteration.
#[test]
fn runend_direct_scan_sliced_with_and_without_nulls_parity() {
    use arrow::array::Array as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::runend::RunEndArrayExt as _;
    use vortex::array::arrays::{PrimitiveArray, RunEnd};
    use vortex::array::validity::Validity;

    use super::key_layout::vortex_col_to_arrow_slice;
    use super::vector::{
        DictCodes, DictValuesCache, VortexColumn, pack_fixed_col_into_u128, read_i64_col_row,
        resolve_f64_segment, resolve_i64_segment, resolve_u64_segment, visit_dict_codes,
    };

    let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());

    // Runs: [10 x 5, NULL x 3, -7 x 4, 42 x 6] -> total 18 rows.
    let ends = PrimitiveArray::from_iter([5u32, 8, 12, 18]).into_array();
    let vals = PrimitiveArray::new(
        vortex::buffer::Buffer::from(vec![10i64, 0, -7, 42]),
        Validity::from_iter([true, false, true, true]),
    )
    .into_array();
    // Slice with non-zero ree.offset() = 3, length = 13 -> logical rows [3..16):
    // [10, 10, NULL, NULL, NULL, -7, -7, -7, -7, 42, 42, 42, 42]
    let ree =
        RunEnd::try_new_offset_length(ends.clone(), vals.clone(), 3, 13, &mut ctx).expect("ree");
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

    // Further slice window inside VortexColumn::RunEnd (source_offset = 1, len = 10 -> expected[1..11]).
    let slice_off = 1usize;
    let slice_len = 10usize;
    let expected_win = &expected[slice_off..slice_off + slice_len];

    let ends_prim = ends.execute::<PrimitiveArray>(&mut ctx).expect("ends");
    let vals_prim = vals.execute::<PrimitiveArray>(&mut ctx).expect("vals");
    let vals_validity = vals_prim
        .as_ref()
        .validity()
        .expect("validity")
        .execute_mask(vals_prim.len(), &mut ctx)
        .expect("mask");
    let col = VortexColumn::RunEnd {
        ends: ends_prim.clone(),
        values: vals_prim,
        values_validity: vals_validity,
        offset: ree.offset() + slice_off,
        len: slice_len,
        source: ree.into_array(),
        source_offset: slice_off,
    };

    let mut dict_cache = DictValuesCache::default();
    let mut out_i64 = Vec::new();
    let mut out_valid = Vec::new();
    let has_nulls = resolve_i64_segment(
        &col,
        slice_len,
        &mut dict_cache,
        &mut ctx,
        &mut out_i64,
        &mut out_valid,
    )
    .expect("resolve_i64");
    assert!(has_nulls);
    for (r, &exp) in expected_win.iter().enumerate() {
        let got = (out_valid[r] != 0).then_some(out_i64[r]);
        assert_eq!(got, exp, "resolve_i64 mismatch at row {r}");
        assert_eq!(
            read_i64_col_row(&col, r, &mut dict_cache, &mut ctx).expect("row"),
            exp,
            "read_i64_col_row mismatch at row {r}"
        );
    }

    // Verify pack_fixed_col_into_u128 parity against expected window.
    let mut packed = Vec::new();
    let mut pack_valid = Vec::new();
    let pack_seg = super::vector::DecodedSegment {
        len: slice_len,
        columns: vec![col],
    };
    let pack_key_col = super::key_layout::FixedKeyCol {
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
        super::vector::PackColMode {
            is_first: true,
            canonicalize_floats: true,
        },
        &mut dict_cache,
        &mut ctx,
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

    // Verify resolve_f64_segment & vortex_col_to_arrow_slice parity.
    let mut out_f64 = Vec::new();
    let f64_nulls = resolve_f64_segment(
        &pack_seg.columns[0],
        slice_len,
        &mut dict_cache,
        &mut ctx,
        &mut out_f64,
        &mut out_valid,
    )
    .expect("resolve_f64");
    assert!(f64_nulls);
    for (r, &exp) in expected_win.iter().enumerate() {
        let got = (out_valid[r] != 0).then_some(out_f64[r]);
        assert_eq!(got, exp.map(|v| v as f64));
    }
    let arrow_arr =
        vortex_col_to_arrow_slice(&pack_seg.columns[0], &DataType::Int64, &mut ctx).expect("arrow");
    let arrow_i64 = arrow_arr
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("Int64Array");
    assert_eq!(arrow_i64.len(), slice_len);
    for (r, &exp) in expected_win.iter().enumerate() {
        let got = (!arrow_i64.is_null(r)).then(|| arrow_i64.value(r));
        assert_eq!(got, exp);
    }

    // Verify non-null unsigned RunEnd (`resolve_u64_segment`) + `DictCodes::RunEnd`.
    let u_vals = PrimitiveArray::from_iter([1u32, 3, 2, 0]);
    let u_ree = RunEnd::try_new_offset_length(
        ends_prim.clone().into_array(),
        u_vals.clone().into_array(),
        2,
        14,
        &mut ctx,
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
    let u_nulls = resolve_u64_segment(
        &u_col,
        14,
        &mut dict_cache,
        &mut ctx,
        &mut out_u64,
        &mut out_valid,
    )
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
    visit_dict_codes(&dict_codes, 1, 10, &mut ctx, |r, c| {
        assert_eq!(r, visited.len());
        visited.push(u64::try_from(c).expect("u64"));
    })
    .expect("visit_dict_codes");
    assert_eq!(visited, expected_codes[1..11]);
    assert_eq!(dict_codes.read_at(4, &mut ctx).expect("read_at"), 3);
}

/// Verifies agg-outer, row-inner L2 accumulator updates across
/// mid-segment L2-to-scattered overflow (`> INGEST_L2_MAX_ENTRIES = 16,384`
/// distinct keys in a single segment) with `SUM`, `COUNT(*)`, `AVG`, `MIN(str)`
/// (exercising `StrStore::cmp_non_null` common-prefix register fast path), and
/// `COUNT(DISTINCT)` in both `Final` and `Partial -> Final` modes.
#[tokio::test]
async fn columnar_l2_mid_segment_overflow_and_cmp_fast_path_parity() {
    use super::german_str::{GermanStr, StrArena, StrStore};

    // 1. Unit-verify `StrStore::cmp_non_null` across every prefix/length boundary.
    let mut arena = StrArena::default();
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
    let gstrs: Vec<GermanStr> = samples
        .iter()
        .map(|s| GermanStr::from_bytes_in_arena(s.as_bytes(), &mut arena))
        .collect();
    let store = StrStore::single(&[], arena.as_slice());
    for (i, &sa) in samples.iter().enumerate() {
        for (j, &sb) in samples.iter().enumerate() {
            assert_eq!(
                store.cmp_non_null(gstrs[i], gstrs[j]),
                sa.as_bytes().cmp(sb.as_bytes()),
                "cmp_non_null mismatch for `{sa}` vs `{sb}`"
            );
        }
    }

    // 2. Mid-segment L2-to-scattered overflow (> 16,384 distinct keys in one batch)
    //    with SUM, COUNT(*), AVG, MIN(str), and COUNT(DISTINCT).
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
        // First 18,000 rows insert 18,000 distinct keys (triggering L2 overflow at 16,384
        // mid-segment); remaining 4,000 rows hit existing keys across both L2 and scattered!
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
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(k)),
            Arc::new(Int32Array::from(adv)),
            Arc::new(Int32Array::from(res)),
            Arc::new(Int64Array::from(uid)),
            Arc::new(arrow::array::StringViewArray::from(url)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;
    // COUNT(DISTINCT) with a string MIN(url) rider declines to ordinary DataFusion
    // execution now that `vortex_engine/count_distinct.rs` is retired; verify exact parity.
    assert_fallback_sql_parity(
        &ctx,
        "SELECT k, SUM(adv) AS s, COUNT(*) AS c, AVG(res) AS a, MIN(url) AS m, COUNT(DISTINCT uid) AS d \
         FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30",
    )
    .await;
    // Also verify non-distinct Partial -> Final parity on the exact same mid-segment overflow table.
    let partial_sql = "SELECT k, SUM(adv) AS s, COUNT(*) AS c, AVG(res) AS a, MIN(url) AS m \
                       FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30";
    let df = ctx.sql(partial_sql).await.expect("sql");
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
        explain.contains("VortexAggregateExec: mode=Partial"),
        "expected follower Partial fusion:\n{explain}"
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
        "L4 mid-segment overflow Partial -> Final parity mismatch"
    );
}

/// Verifies that `WorkerState::flush_pending_dict_pre_agg` retires
/// `PendingDictPreAgg` scratch capacities before final reservation
/// synchronization so freed dictionary scratch does not remain charged against
/// a tight [`GreedyMemoryPool`] during merge.
#[test]
fn pending_dict_pre_agg_retires_reservation_before_merge_under_tight_pool() {
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
    use vortex::session::VortexSession;

    use super::agg_state::{AggKind, ScatterSpec};
    use super::german_str::{BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena};
    use super::ingest::{SegmentScratchBufs, WorkerState};
    use super::key_layout::{KeyLayout, StrKeySchema};
    use super::memory::TrackedReservation;
    use super::vector::{DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch};

    // Build a large dictionary (65,536 entries => >= 512 KiB `dict_counts` vector)
    // with only 4 distinct active codes touched so the flushed L2 output is tiny
    // while `PendingDictPreAgg` temporarily allocates > 512 KiB.
    let dict_len = 65_536usize;
    let dict_strs: Vec<String> = (0..dict_len).map(|i| format!("k{i:06}")).collect();
    let dict_refs: Vec<&str> = dict_strs.iter().map(String::as_str).collect();
    let dict_values = VarBinViewArray::from_iter_str(dict_refs).into_array();
    let codes_arr = PrimitiveArray::from_iter((0..1_024u32).map(|i| i % 4));
    let _dict_check = DictArray::try_new(codes_arr.clone().into_array(), dict_values.clone())
        .expect("valid dict");

    let seg = DecodedSegment {
        len: 1_024,
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(codes_arr),
            codes_validity: vortex::mask::Mask::new_true(1_024),
            values: dict_values,
            compacted: None,
            offset: 0,
            len: 1_024,
        }],
    };

    let layout = KeyLayout::GermanStr(StrKeySchema {
        proj_col: 0,
        data_type: DataType::Utf8View,
        nullable: false,
    });
    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);

    let pool_limit = 4 * 1024 * 1024;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_limit));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let session = VortexSession::default();
    let mut vx_ctx = session.create_execution_ctx();

    let mut state = WorkerState::new(&layout, &aggs, &scatter_spec, None);
    let mut bufs = SegmentScratchBufs::default();
    let mut tracked = TrackedReservation::new("test::ingest_dict_retire", &pool);

    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        state
            .ingest_segment(&seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
            .expect("ingest dict segment");
    }
    let bytes_during_ingest = state.allocated_bytes();
    tracked
        .sync_exact(bytes_during_ingest)
        .expect("reserve during ingest");
    let reserved_during_ingest = pool.reserved();
    assert!(
        reserved_during_ingest >= dict_len * size_of::<u64>(),
        "expected PendingDictPreAgg::dict_counts to be pre-reserved during ingest (got {reserved_during_ingest})"
    );

    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        state
            .flush_pending_dict_pre_agg(&aggs, &mut scratch)
            .expect("flush and retire pending dict");
    }
    state.flush_l2();
    let final_bytes = state.allocated_bytes();
    assert!(
        final_bytes < 64 * 1024,
        "expected retired PendingDictPreAgg scratch to be released before merge handoff (got {final_bytes})"
    );
    tracked
        .sync_exact(final_bytes)
        .expect("shrink reservation to final handoff bytes");

    let reserved_after_sync = pool.reserved();

    // Verify the reclaimed headroom is genuinely available in the tight pool
    // while `shared_dicts` remains live for merge: request strictly more than
    // would have fit if the >= 512 KiB dict scratch had remained charged.
    let headroom_without_reclaim =
        pool_limit.saturating_sub(reserved_after_sync.saturating_add(reserved_during_ingest));
    let merge_request = headroom_without_reclaim + dict_len * size_of::<u64>() / 2;
    let mut merge_probe = TrackedReservation::new("test::merge_headroom", &pool);
    merge_probe
        .sync_exact(merge_request)
        .expect("reclaimed dict scratch headroom must be available during merge");
    drop(merge_probe);

    // Dropping `shared_dicts` proves zero `PendingDictPreAgg` scratch remains
    // charged (only `tracked`'s `final_bytes` remain).
    drop(shared_dicts);
    assert_eq!(
        pool.reserved(),
        final_bytes,
        "expected only final handoff bytes to remain reserved after retiring PendingDictPreAgg"
    );
}

/// Verifies `NativeKernel::PrefixDelimExtract` directly over compressed `OnPair`
/// dictionaries matches DataFusion's `regexp_replace` across `http://`, `https://`,
/// `www.`, `http://www./...` backtracking, empty host `http:///...`, missing
/// trailing `/`, non-matching strings, empty strings, NULLs, multi-byte UTF-8,
/// and embedded newlines without decompressing the `Shared(OnPair)` array.
#[tokio::test]
async fn prefix_delim_extract_onpair_parity_with_datafusion() {
    use arrow::array::Array as _;
    use datafusion::common::ScalarValue;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;
    use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let df_ctx = SessionContext::new();
    let re_fn = df_ctx.state().scalar_functions()["regexp_replace"].clone();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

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

    let check_cases = |raw_vals: &[Option<&str>],
                       pattern: &str,
                       replacement: &str,
                       expected_strip_www: bool,
                       vx_ctx: &mut vortex::array::ExecutionCtx| {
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

        let in_schema =
            super::dict_eval::single_col_schema(&Field::new("url", DataType::Utf8, true));
        let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "regexp_replace",
            Arc::clone(&re_fn),
            vec![
                Arc::new(Column::new("url", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(pattern.to_owned())))),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(
                    replacement.to_owned(),
                )))),
            ],
            Arc::new(Field::new("host", DataType::Utf8, true)),
            datafusion::config::ConfigOptions::default().into(),
        ));
        let spec = super::dict_eval::ComputedColSpec::new(
            Arc::clone(&expr),
            vec![0],
            Arc::clone(&in_schema),
            Arc::new(Field::new("host", DataType::Utf8, true)),
        );
        assert_eq!(
            spec.native_kernel,
            Some(super::dict_eval::NativeKernel::PrefixDelimExtract(
                super::dict_eval::PrefixDelimPattern {
                    strip_www: expected_strip_www,
                }
            )),
            "expected PrefixDelimExtract detection for pattern {pattern}"
        );

        let shared_eval = super::dict_eval::SharedDictEvalRegistry::new(&pool);
        let mut eval_cache = super::dict_eval::DictEvalCache::default();
        let mut eval_ctx = super::dict_eval::DictEvalCtx {
            cache: &mut eval_cache,
            shared_eval: &shared_eval,
            shared_dicts: None,
            session: &session,
            ctx: vx_ctx,
        };
        super::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
            .expect("materialize prefix_delim");
        assert!(
            !shared.is_cached(),
            "PrefixDelimExtract over OnPair must not decompress Shared(OnPair)"
        );

        let actual_arrow = super::key_layout::vortex_col_to_arrow_slice(
            &segs[0].columns[1],
            &DataType::Utf8,
            vx_ctx,
        )
        .expect("actual arrow");
        let actual = actual_arrow
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .expect("Utf8 array");

        // Compare element-by-element against DataFusion's own regexp_replace.
        let ref_input: ArrayRef = Arc::new(arrow::array::StringArray::from(raw_vals.to_vec()));
        let ref_batch = RecordBatch::try_new(in_schema, vec![ref_input]).expect("ref batch");
        let expected_arrow = expr
            .evaluate(&ref_batch)
            .expect("df eval")
            .into_array(n)
            .expect("into_array");
        let expected = expected_arrow
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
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
    };

    check_cases(
        &samples,
        r"^https?://(?:www\.)?([^/]+)/.*$",
        r"\1",
        true,
        &mut vx_ctx,
    );
    check_cases(&samples, r"^https?://([^/]+)/.*$", "$1", false, &mut vx_ctx);

    let newline_samples: Vec<Option<&str>> = vec![
        Some("http://example.com/line1\nline2/very/long/tail/after/newline"),
        Some("https://www.example.com/ok/path/with/a/very/long/tail/segment/0123456789/abcdef"),
        Some("http://host\nline/tail/with/many/trailing/bytes/0123456789/abcdef"),
        Some("https://www.alpha.example.org/deep/nested/url/path/query?foo=bar&baz=qux"),
        None,
    ];
    check_cases(
        &newline_samples,
        r"^https?://(?:www\.)?([^/]+)/.*$",
        r"\1",
        true,
        &mut vx_ctx,
    );

    // Explicitly verify that production OnPair dictionaries (which always seed
    // all 256 single-byte tokens including `b'\n'`) still take the prefix-only
    // early-stop path and skip decoding trailing tokens on matching rows.
    let vbv_nl =
        VarBinViewArray::from_iter_nullable_str(newline_samples.iter().copied()).into_array();
    let onpair_nl =
        vortex_onpair::onpair_compress(&vbv_nl, vortex_onpair::Config::default(), &mut vx_ctx)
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
    let (_, stats) = super::dict_eval::eval_native_prefix_delim_with_stats(
        &onpair_nl,
        super::dict_eval::PrefixDelimPattern { strip_www: true },
        &out_field,
        false,
        &mut vx_ctx,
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

/// Verifies `SharedDictEvalRegistry` preserves strict single-flight exclusion
/// across fallback (`Ok(None)`) retries without splitting flights, duplicates
/// neither entries nor reservations, and accurately accounts for retained
/// `source_values` exactly once across multiple expressions on the same dict.
#[test]
fn shared_dict_eval_single_flight_fallback_retry_and_source_accounting() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use vortex::array::arrays::VarBinViewArray;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let registry = Arc::new(super::dict_eval::SharedDictEvalRegistry::new(&pool));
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

    let active_builders = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::new(AtomicUsize::new(0));
    let a_in_flight = Arc::new(Barrier::new(2));
    let release_a = Arc::new(Barrier::new(2));
    let b_in_flight = Arc::new(Barrier::new(2));
    let release_b = Arc::new(Barrier::new(2));

    // 1. Thread A enters flight #1 and blocks inside `build`.
    let thread_a = {
        let reg = Arc::clone(&registry);
        let src = source_vals.clone();
        let active = Arc::clone(&active_builders);
        let max_c = Arc::clone(&max_concurrent);
        let att = Arc::clone(&attempts);
        let entered = Arc::clone(&a_in_flight);
        let release = Arc::clone(&release_a);
        std::thread::spawn(move || {
            reg.get_or_eval(&src, 0, |_| {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(cur, Ordering::SeqCst);
                att.fetch_add(1, Ordering::SeqCst);
                entered.wait();
                release.wait();
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(None)
            })
        })
    };
    a_in_flight.wait();

    // 2. Thread B joins and deterministically parks waiting on Thread A's flight.
    let thread_b = {
        let reg = Arc::clone(&registry);
        let src = source_vals.clone();
        let res_arr = result_arr_0.clone();
        let active = Arc::clone(&active_builders);
        let max_c = Arc::clone(&max_concurrent);
        let att = Arc::clone(&attempts);
        let entered = Arc::clone(&b_in_flight);
        let release = Arc::clone(&release_b);
        std::thread::spawn(move || {
            reg.get_or_eval(&src, 0, |_| {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(cur, Ordering::SeqCst);
                att.fetch_add(1, Ordering::SeqCst);
                entered.wait();
                release.wait();
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(Some(super::dict_eval::CachedEvalResult::Values {
                    values: res_arr,
                    compacted: None,
                }))
            })
        })
    };
    registry.wait_until_waiters(1);

    // 3. Release Thread A to return fallback (`Ok(None)`), waking Thread B to start flight #2.
    release_a.wait();
    assert!(
        thread_a
            .join()
            .expect("thread A join")
            .expect("thread A ok")
            .is_none()
    );

    // 4. Wait until Thread B is actively inside flight #2.
    b_in_flight.wait();

    // 5. Spawn newcomer Thread C while Thread B is actively inside flight #2 and
    //    verify Thread C deterministically parks waiting instead of starting flight #3.
    let thread_c = {
        let reg = Arc::clone(&registry);
        let src = source_vals.clone();
        let res_arr = result_arr_0.clone();
        let active = Arc::clone(&active_builders);
        let max_c = Arc::clone(&max_concurrent);
        let att = Arc::clone(&attempts);
        std::thread::spawn(move || {
            reg.get_or_eval(&src, 0, |_| {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(cur, Ordering::SeqCst);
                att.fetch_add(1, Ordering::SeqCst);
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(Some(super::dict_eval::CachedEvalResult::Values {
                    values: res_arr,
                    compacted: None,
                }))
            })
        })
    };
    registry.wait_until_waiters(1);

    // 6. Release Thread B to succeed; Thread C must wake and receive the cached entry.
    release_b.wait();
    assert!(
        thread_b
            .join()
            .expect("thread B join")
            .expect("thread B ok")
            .is_some()
    );
    assert!(
        thread_c
            .join()
            .expect("thread C join")
            .expect("thread C ok")
            .is_some()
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
    assert_eq!(registry.entry_count(), 1);
    assert_eq!(
        registry.reserved_bytes(),
        result_0_bytes + source_bytes + registry.index_bytes(),
        "reservation must account for evaluated result + retained source_values once"
    );

    // Evaluating a second expression (`expr_idx = 1`) over the SAME `source_values`
    // must charge only the second result, never double-charging `source_values`.
    let result_arr_1 =
        VarBinViewArray::from_iter_str((0..256).map(|i| format!("alt-{i:03}"))).into_array();
    let result_1_bytes = usize::try_from(result_arr_1.nbytes()).expect("nbytes fits in usize");
    let res1 = registry
        .get_or_eval(&source_vals, 1, |_| {
            Ok(Some(super::dict_eval::CachedEvalResult::Values {
                values: result_arr_1,
                compacted: None,
            }))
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

/// Verifies compacted `SharedDictEvalRegistry` evaluation, bounded-pool
/// reservation accounting, and exact SQL parity in both `Final` and `Partial`
/// aggregation modes with NULLs and low-cardinality extracted GROUP BY keys.
#[tokio::test]
async fn shared_dict_eval_compaction_parity_final_and_partial_modes() {
    use datafusion::common::ScalarValue;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;

    // 1. Direct unit check of compaction + SharedDictEvalRegistry reservation lifecycle.
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let df_ctx = SessionContext::new();
    let re_fn = df_ctx.state().scalar_functions()["regexp_replace"].clone();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

    let dict_len = 512usize;
    let urls: Vec<Option<String>> = (0..dict_len)
        .map(|i| {
            if i % 37 == 0 {
                None
            } else {
                Some(format!(
                    "https://www.host-{:02}.example.com/path/segment/{i}",
                    i % 16
                ))
            }
        })
        .collect();
    let url_refs: Vec<Option<&str>> = urls.iter().map(|s| s.as_deref()).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(url_refs).into_array();
    let onpair =
        vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair")
            .into_array();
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
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], &mut vx_ctx).expect("peel");

    let in_schema =
        super::dict_eval::single_col_schema(&Field::new("referer", DataType::Utf8, true));
    let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        re_fn,
        vec![
            Arc::new(Column::new("referer", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
        ],
        Arc::new(Field::new("host", DataType::Utf8, true)),
        datafusion::config::ConfigOptions::default().into(),
    ));
    let spec = super::dict_eval::ComputedColSpec::new(
        expr,
        vec![0],
        in_schema,
        Arc::new(Field::new("host", DataType::Utf8, true)),
    )
    .with_group_key(true);

    let shared_eval = super::dict_eval::SharedDictEvalRegistry::new(&pool);
    assert_eq!(shared_eval.reserved_bytes(), 0);
    let mut eval_cache = super::dict_eval::DictEvalCache::default();
    let mut eval_ctx = super::dict_eval::DictEvalCtx {
        cache: &mut eval_cache,
        shared_eval: &shared_eval,
        shared_dicts: None,
        session: &session,
        ctx: &mut vx_ctx,
    };
    super::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
        .expect("materialize compacted");
    assert!(
        shared_eval.reserved_bytes() > 0,
        "SharedDictEvalRegistry must charge its MemoryReservation"
    );
    match &segs[0].columns[1] {
        super::vector::VortexColumn::Dict { compacted, .. } => {
            let comp = compacted
                .as_ref()
                .expect("512 -> 16 unique hosts must trigger automatic compaction");
            assert_eq!(comp.remap.len(), dict_len);
            assert_eq!(comp.unique_values.len(), 16);
            assert_eq!(comp.remap[0], super::dict_eval::COMPACT_NULL_ID);
            assert_eq!(comp.remap[37], super::dict_eval::COMPACT_NULL_ID);
        }
        _ => panic!("expected Dict column"),
    }
    eval_cache.clear();
    drop(segs);
    drop(shared_eval);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping SharedDictEvalRegistry must release all reserved memory"
    );

    // 2. End-to-end SQL parity in Final AND Partial modes over a Vortex file.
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
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(arrow::array::StringViewArray::from(refs))],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;
    let sql = "SELECT regexp_replace(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS host, \
                      COUNT(*) AS c, \
                      AVG(octet_length(referer)) AS avg_len, \
                      MIN(referer) AS min_ref, \
                      MAX(referer) AS max_ref \
               FROM t \
               GROUP BY host \
               ORDER BY c DESC, host ASC";

    // Final mode parity.
    assert_sql_parity(&ctx, sql, "layout=GermanStr").await;

    // Partial mode parity: fuse the Partial AggregateExec inside a 2-phase plan.
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let expected = datafusion::physical_plan::collect(Arc::clone(&plan), ctx.task_ctx())
        .await
        .expect("ref");
    let fused_partial = datafusion::common::tree_node::TreeNode::transform_down(plan, |node| {
        if let Some(agg) = node.downcast_ref::<AggregateExec>()
            && matches!(agg.mode(), AggregateMode::Partial)
        {
            let transformed = super::planner::fuse_vortex_plans(Arc::clone(&node));
            return Ok(datafusion::common::tree_node::Transformed::yes(transformed));
        }
        Ok(datafusion::common::tree_node::Transformed::no(node))
    })
    .expect("transform")
    .data;
    let explain = datafusion::physical_plan::displayable(fused_partial.as_ref())
        .indent(true)
        .to_string();
    assert!(
        explain.contains("VortexAggregateExec: mode=Partial"),
        "expected Partial AggregateExec to fuse:\n{explain}"
    );
    let actual = datafusion::physical_plan::collect(fused_partial, ctx.task_ctx())
        .await
        .expect("partial exec");
    assert_eq!(
        batches_to_sorted_lines(&actual),
        batches_to_sorted_lines(&expected),
        "Partial mode compacted SharedDictEvalRegistry mismatch"
    );
}

/// Verifies lazy prefix-first `MIN`/`MAX` (`OnPairCompressedView::cmp_rows_lazy`)
/// over a compressed `OnPair` dictionary inside `PendingDictPreAgg` with shared
/// URL prefixes and NULLs, matching full decompressed `MIN`/`MAX` without
/// registering the full `OnPair` dictionary in `SharedBorrowedDictRegistry`.
#[tokio::test]
async fn lazy_onpair_minmax_compacted_preagg_parity() {
    use std::collections::BTreeMap;

    use datafusion::common::ScalarValue;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;

    use super::agg_state::{AggKind, ScatterSpec};
    use super::german_str::{BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena, StrStore};
    use super::ingest::{SegmentScratchBufs, WorkerState};
    use super::key_layout::{KeyLayout, StrKeySchema};
    use super::vector::{DictValuesCache, WorkerScratch};

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let df_ctx = SessionContext::new();
    let re_fn = df_ctx.state().scalar_functions()["regexp_replace"].clone();

    let dict_len = 512usize;
    let raw_urls: Vec<Option<String>> = (0..dict_len)
        .map(|i| {
            if i % 23 == 0 {
                None
            } else {
                let host = i % 12;
                let suffix = (i * 73) % 1000;
                Some(format!(
                    "https://www.shared-domain-{host:02}.example.com/common/very/long/url/prefix/{suffix:03}/leaf-{i:04}"
                ))
            }
        })
        .collect();
    let raw_refs: Vec<Option<&str>> = raw_urls.iter().map(|s| s.as_deref()).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(raw_refs).into_array();
    let onpair =
        vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair")
            .into_array();

    let n_rows = 2_048usize;
    let row_codes: Vec<u16> = (0..n_rows)
        .map(|r| u16::try_from((r * 17) % dict_len).expect("u16"))
        .collect();
    let code_validity = Validity::from_iter((0..n_rows).map(|r| r % 31 != 0));
    let codes_arr = PrimitiveArray::new(
        vortex::buffer::Buffer::from(row_codes.clone()),
        code_validity,
    )
    .into_array();
    let dict_arr = DictArray::try_new(codes_arr, onpair.clone())
        .expect("dict")
        .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["referer"]),
        vec![dict_arr],
        n_rows,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let mut segs =
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], &mut vx_ctx).expect("peel");

    let in_schema =
        super::dict_eval::single_col_schema(&Field::new("referer", DataType::Utf8, true));
    let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        re_fn,
        vec![
            Arc::new(Column::new("referer", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
        ],
        Arc::new(Field::new("host", DataType::Utf8, true)),
        datafusion::config::ConfigOptions::default().into(),
    ));
    let spec = super::dict_eval::ComputedColSpec::new(
        expr,
        vec![0],
        in_schema,
        Arc::new(Field::new("host", DataType::Utf8, true)),
    )
    .with_group_key(true);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let shared_eval = super::dict_eval::SharedDictEvalRegistry::new(&pool);
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut eval_cache = super::dict_eval::DictEvalCache::default();
    {
        let mut eval_ctx = super::dict_eval::DictEvalCtx {
            cache: &mut eval_cache,
            shared_eval: &shared_eval,
            shared_dicts: Some(&shared_dicts),
            session: &session,
            ctx: &mut vx_ctx,
        };
        super::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
            .expect("materialize host");
    }

    let layout = KeyLayout::GermanStr(StrKeySchema {
        proj_col: 1,
        data_type: DataType::Utf8,
        nullable: true,
    });
    let aggs = vec![
        AggKind::CountStar,
        AggKind::MinBytes {
            proj_col: 0,
            data_type: DataType::Utf8,
        },
        AggKind::MaxBytes {
            proj_col: 0,
            data_type: DataType::Utf8,
        },
    ];
    let scatter_spec = ScatterSpec::build(&aggs);
    let mut state = WorkerState::new(&layout, &aggs, &scatter_spec, None);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = shared_dicts.snapshot();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut bufs = SegmentScratchBufs::default();
    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        state
            .ingest_segment(&segs[0], &aggs, &scatter_spec, &mut scratch, &mut bufs)
            .expect("ingest segment");
        state
            .flush_pending_dict_pre_agg(&aggs, &mut scratch)
            .expect("flush pending dict");
    }
    state.flush_l2();

    assert!(
        !shared_dicts.contains(&onpair).expect("contains"),
        "lazy OnPair MIN/MAX must never register/decompress the full OnPair Referer dictionary"
    );

    // Collect actual flushed groups from WorkerState::GermanStr.
    let frozen = shared_dicts.freeze().expect("freeze");
    let arena_bytes = arena.into_vec();
    let store = StrStore::single(frozen.as_slice(), &arena_bytes);
    let mut actual: BTreeMap<Option<String>, (u64, Option<String>, Option<String>)> =
        BTreeMap::new();
    let WorkerState::GermanStr { state: ks, .. } = state else {
        panic!("expected GermanStr worker state");
    };
    let finished = ks.finish(0, &aggs).expect("finish");
    for part_flushed in finished.flushed {
        for chunk in part_flushed {
            for (gi, hk) in chunk.keys.iter().enumerate() {
                let k_str = store.resolve_resident_bytes(hk.str, |opt| {
                    opt.map(|b| std::str::from_utf8(b).expect("utf8").to_owned())
                });
                let base = gi * aggs.len();
                let cnt = chunk.accs[base].lo;
                let min_gs = super::german_str::GermanStr::from_u64_pair(
                    chunk.accs[base + 1].lo,
                    chunk.accs[base + 1].hi,
                );
                let max_gs = super::german_str::GermanStr::from_u64_pair(
                    chunk.accs[base + 2].lo,
                    chunk.accs[base + 2].hi,
                );
                let min_s = store.resolve_resident_bytes(min_gs, |opt| {
                    opt.map(|b| std::str::from_utf8(b).expect("utf8").to_owned())
                });
                let max_s = store.resolve_resident_bytes(max_gs, |opt| {
                    opt.map(|b| std::str::from_utf8(b).expect("utf8").to_owned())
                });
                actual.insert(k_str, (cnt, min_s, max_s));
            }
        }
    }

    // Compute exact ground-truth reference from raw_urls.
    let mut expected: BTreeMap<Option<String>, (u64, Option<String>, Option<String>)> =
        BTreeMap::new();
    for (r, &code) in row_codes.iter().enumerate() {
        let url = if r % 31 == 0 {
            None
        } else {
            raw_urls[code as usize].as_deref()
        };
        let host = url.map(|u| {
            let after_scheme = u
                .strip_prefix("https://")
                .or_else(|| u.strip_prefix("http://"))
                .expect("scheme");
            let after_www = after_scheme.strip_prefix("www.").unwrap_or(after_scheme);
            after_www.split('/').next().expect("host").to_owned()
        });
        let entry = expected.entry(host).or_insert((0, None, None));
        entry.0 += 1;
        if let Some(u) = url {
            entry.1 = Some(match entry.1.take() {
                Some(prev) => prev.min(u.to_owned()),
                None => u.to_owned(),
            });
            entry.2 = Some(match entry.2.take() {
                Some(prev) => prev.max(u.to_owned()),
                None => u.to_owned(),
            });
        }
    }

    assert_eq!(actual, expected);
}

/// Verifies (1) fused `FlatTagTable` compaction abort fallback when
/// `unique_len > n / 2` (reconstructing `0..row` cleanly and producing an
/// exact full `N`-entry `VarBinViewArray` matching DataFusion) and (2) safe
/// consumption of compacted `VortexColumn::Dict` (where `values.len() == unique_len`)
/// across non-pre-agg consumers (`resolve_str_segment`, `read_str_col_row`,
/// `col_is_valid_row`, `resolve_valid_segment`, `vortex_col_to_arrow_slice`,
/// `FixedPlusStr`, and `COUNT(DISTINCT)`).
#[tokio::test]
async fn fused_compaction_abort_and_non_preagg_compacted_consumers_parity() {
    use arrow::array::Array as _;
    use datafusion::common::ScalarValue;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;

    use super::german_str::{BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena, StrStore};
    use super::vector::{
        DictValuesCache, WorkerScratch, col_is_valid_row, read_str_col_row, resolve_str_segment,
        resolve_valid_segment,
    };

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let df_ctx = SessionContext::new();
    let re_fn = df_ctx.state().scalar_functions()["regexp_replace"].clone();

    // 1. High-cardinality OnPair dict (N = 300, 250 distinct hosts > N/2) ->
    //    must abort fused compaction cleanly and match DataFusion row-for-row.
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
    let abort_refs: Vec<Option<&str>> = abort_urls.iter().map(|s| s.as_deref()).collect();
    let vbv_abort = VarBinViewArray::from_iter_nullable_str(abort_refs.clone()).into_array();
    let onpair_abort =
        vortex_onpair::onpair_compress(&vbv_abort, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair abort");
    let out_field = Field::new("host", DataType::Utf8, true);
    let (res_abort, stats_abort) = super::dict_eval::eval_native_prefix_delim_with_stats(
        &onpair_abort,
        super::dict_eval::PrefixDelimPattern { strip_www: true },
        &out_field,
        true,
        &mut vx_ctx,
    )
    .expect("eval abort")
    .expect("onpair fast path");
    assert!(
        stats_abort.early_stopped_rows > 0 && stats_abort.tail_tokens_skipped > 0,
        "expected prefix-only early stopping during compaction abort path"
    );
    let abort_vals = match res_abort {
        super::dict_eval::CachedEvalResult::Values { values, compacted } => {
            assert!(
                compacted.is_none(),
                "unique_len > N/2 must abort compaction and return compacted = None"
            );
            assert_eq!(values.len(), n_abort);
            values
        }
        super::dict_eval::CachedEvalResult::Constant(_) => panic!("expected Values"),
    };
    let in_schema =
        super::dict_eval::single_col_schema(&Field::new("referer", DataType::Utf8, true));
    let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        Arc::clone(&re_fn),
        vec![
            Arc::new(Column::new("referer", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
        ],
        Arc::new(Field::new("host", DataType::Utf8, true)),
        datafusion::config::ConfigOptions::default().into(),
    ));
    let ref_batch = RecordBatch::try_new(
        Arc::clone(&in_schema),
        vec![Arc::new(arrow::array::StringArray::from(abort_refs)) as ArrayRef],
    )
    .expect("ref batch");
    let expected_arr = expr
        .evaluate(&ref_batch)
        .expect("df eval")
        .into_array(n_abort)
        .expect("into_array");
    let expected_utf8 = expected_arr
        .as_any()
        .downcast_ref::<arrow::array::StringArray>()
        .expect("expected Utf8");
    let actual_arr =
        vortex::arrow::ExecuteArrowExt::execute_arrow(abort_vals, Some(&out_field), &mut vx_ctx)
            .expect("actual arrow");
    let actual_utf8 = actual_arr
        .as_any()
        .downcast_ref::<arrow::array::StringArray>()
        .expect("actual Utf8");
    for i in 0..n_abort {
        assert_eq!(actual_utf8.is_null(i), expected_utf8.is_null(i));
        if !expected_utf8.is_null(i) {
            assert_eq!(actual_utf8.value(i), expected_utf8.value(i));
        }
    }

    // 2. Low-cardinality compacted dict (`values.len() == 8 < raw_dict_len == 512`):
    //    exercise every non-pre-agg VortexColumn::Dict consumer directly!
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
    let comp_refs: Vec<Option<&str>> = comp_urls.iter().map(|s| s.as_deref()).collect();
    let vbv_comp = VarBinViewArray::from_iter_nullable_str(comp_refs).into_array();
    let onpair_comp =
        vortex_onpair::onpair_compress(&vbv_comp, vortex_onpair::Config::default(), &mut vx_ctx)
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
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], &mut vx_ctx).expect("peel");

    let spec = super::dict_eval::ComputedColSpec::new(
        expr,
        vec![0],
        in_schema,
        Arc::new(Field::new("host", DataType::Utf8, true)),
    )
    .with_group_key(true);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let shared_eval = super::dict_eval::SharedDictEvalRegistry::new(&pool);
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut eval_cache = super::dict_eval::DictEvalCache::default();
    {
        let mut eval_ctx = super::dict_eval::DictEvalCtx {
            cache: &mut eval_cache,
            shared_eval: &shared_eval,
            shared_dicts: Some(&shared_dicts),
            session: &session,
            ctx: &mut vx_ctx,
        };
        super::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
            .expect("materialize compacted");
    }
    let comp_col = &segs[0].columns[1];
    match comp_col {
        super::vector::VortexColumn::Dict {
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

    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = shared_dicts.snapshot();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut resolved = Vec::new();
    let mut valid_vec = Vec::new();
    let mut row_strs = Vec::new();
    let mut row_valids = Vec::new();
    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: Some(&shared_eval),
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        resolve_str_segment(comp_col, seg_rows, &mut scratch, &mut resolved)
            .expect("resolve_str_segment");
        resolve_valid_segment(comp_col, seg_rows, &mut scratch, &mut valid_vec)
            .expect("resolve_valid_segment");
        for r in 0..seg_rows {
            row_strs.push(read_str_col_row(comp_col, r, &mut scratch).expect("read_str_col_row"));
            row_valids.push(col_is_valid_row(comp_col, r, &mut scratch).expect("col_is_valid_row"));
        }
    }
    let arrow_slice =
        super::key_layout::vortex_col_to_arrow_slice(comp_col, &DataType::Utf8, &mut vx_ctx)
            .expect("vortex_col_to_arrow_slice");
    let arrow_utf8 = arrow_slice
        .as_any()
        .downcast_ref::<arrow::array::StringArray>()
        .expect("Utf8");

    let frozen = shared_dicts.freeze().expect("freeze");
    let arena_bytes = arena.into_vec();
    let store = StrStore::single(frozen.as_slice(), &arena_bytes);
    for (r, &code) in seg_codes.iter().enumerate() {
        let exp: Option<String> = if r % 11 == 0 || (code as usize).is_multiple_of(19) {
            None
        } else {
            Some(format!("site-{:02}.example.org", (code as usize) % 8))
        };
        let got_seg = store.resolve_resident_bytes(resolved[r].0, |b| {
            b.map(|s| std::str::from_utf8(s).expect("utf8").to_owned())
        });
        let got_row = store.resolve_resident_bytes(row_strs[r].0, |b| {
            b.map(|s| std::str::from_utf8(s).expect("utf8").to_owned())
        });
        let got_arrow = (!arrow_utf8.is_null(r)).then(|| arrow_utf8.value(r).to_owned());
        assert_eq!(got_seg, exp);
        assert_eq!(got_row, exp);
        assert_eq!(got_arrow, exp);
        assert_eq!(valid_vec[r] != 0, exp.is_some());
        assert_eq!(row_valids[r], exp.is_some());
    }

    // 3. End-to-end SQL parity for FixedPlusStr and COUNT(DISTINCT) over a
    //    compacted GROUP BY key expression.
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
        Arc::clone(&schema),
        vec![
            Arc::new(arrow::array::Int32Array::from(grps)),
            Arc::new(arrow::array::StringViewArray::from(refs)),
            Arc::new(arrow::array::Int32Array::from(uids)),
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

/// Verifies `SharedDictEvalRegistry::get_or_build_onpair_view` single-flight
/// concurrent reuse (one unpacked `SharedOnPairView` shared across threads),
/// exact `MemoryReservation` accounting (including nullable `Mask::Values`
/// bytes and deduplicated `source_values`), OOM rollback on a tight pool, and
/// full reservation release on drop.
#[tokio::test]
async fn shared_onpair_view_single_flight_reuse_oom_and_release() {
    use std::sync::Barrier;

    use vortex::array::arrays::VarBinViewArray;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();

    // Build a nullable OnPair dictionary so `Mask::Values` bytes are non-zero.
    let urls: Vec<Option<String>> = (0..512usize)
        .map(|i| {
            if i % 17 == 0 {
                None
            } else {
                Some(format!(
                    "https://www.host-{:02}.example.com/shared/path/segment/{i:04}",
                    i % 16
                ))
            }
        })
        .collect();
    let url_refs: Vec<Option<&str>> = urls.iter().map(|s| s.as_deref()).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(url_refs).into_array();
    let onpair =
        vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair");
    let source_bytes = usize::try_from(onpair.nbytes()).expect("nbytes fits in usize");

    // 1. Concurrent callers share a single unpacked `SharedOnPairView` (`Arc::ptr_eq`)
    //    with exact reservation accounting (`view.allocated_bytes() + source_bytes`).
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let registry = Arc::new(super::dict_eval::SharedDictEvalRegistry::new(&pool));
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
    let views: Vec<Arc<super::german_str::CompressedOnPairDict>> = handles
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

    // 2. Tight-pool OOM rejection must roll back cleanly (0 cached views, 0 reserved bytes).
    let tight_pool: Arc<dyn MemoryPool> =
        Arc::new(GreedyMemoryPool::new(expected_reserved.saturating_sub(1)));
    let tight_reg = super::dict_eval::SharedDictEvalRegistry::new(&tight_pool);
    let err = tight_reg
        .get_or_build_onpair_view(&onpair, &mut vx_ctx)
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

/// Verifies [`crate::storage::DecodedOnPairCache`] shares the exact same
/// `Arc<CompressedOnPairDict>` across both [`SharedBorrowedDictRegistry`] and
/// [`SharedDictEvalRegistry`] (zero duplicate unpacks), and that unified
/// `cmp_rows_lazy` / `decode_row_into` match canonical UTF-8 on nullable `OnPair`.
#[tokio::test]
async fn decoded_onpair_cache_shared_across_borrowed_and_eval_registries() {
    use vortex::array::arrays::VarBinViewArray;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();

    let urls: Vec<Option<String>> = (0..256usize)
        .map(|i| {
            if i % 13 == 0 {
                None
            } else {
                Some(format!(
                    "https://www.site-{:02}.example.com/path/segment/{i:04}",
                    i % 12
                ))
            }
        })
        .collect();
    let vbv =
        VarBinViewArray::from_iter_nullable_str(urls.iter().map(|s| s.as_deref())).into_array();
    let onpair =
        vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair");

    let oracle = crate::resources::OracleResources::for_test();
    let cache = Arc::new(crate::storage::DecodedOnPairCache::new(
        16 * 1024 * 1024,
        Some(oracle.metadata()),
    ));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let borrowed_reg = super::german_str::SharedBorrowedDictRegistry::with_onpair_cache(
        &pool,
        true,
        Some(Arc::clone(&cache)),
    );
    let eval_reg = super::dict_eval::SharedDictEvalRegistry::with_onpair_cache(
        &pool,
        Some(Arc::clone(&cache)),
    );

    let (_, from_borrowed) = borrowed_reg
        .get_or_try_build_compressed(&onpair, &mut vx_ctx)
        .expect("borrowed build")
        .expect("is onpair");
    let from_eval = eval_reg
        .get_or_build_onpair_view(&onpair, &mut vx_ctx)
        .expect("eval build")
        .expect("is onpair");

    assert!(
        Arc::ptr_eq(&from_borrowed, &from_eval),
        "SharedBorrowedDictRegistry and SharedDictEvalRegistry must share one cached Arc<CompressedOnPairDict>"
    );
    assert!(
        from_borrowed.is_cache_charged(),
        "cached dict must carry its shared MetadataReservation"
    );
    let source_bytes = usize::try_from(onpair.nbytes()).expect("nbytes fits in usize");
    assert_eq!(
        eval_reg.reserved_bytes(),
        source_bytes + eval_reg.index_bytes(),
        "SharedDictEvalRegistry must not double-charge a cache-owned CompressedOnPairDict"
    );
    assert_eq!(cache.entry_count(), 1);

    // Verify lazy comparison and single-row decode parity on nullable OnPair.
    let mut scratch = Vec::new();
    for i in 1..40usize {
        if let (Some(a), Some(b)) = (&urls[i], &urls[i + 1]) {
            assert_eq!(
                from_eval.cmp_rows_lazy(i, i + 1),
                a.as_bytes().cmp(b.as_bytes()),
                "cmp_rows_lazy mismatch for rows {i} vs {}",
                i + 1
            );
            scratch.clear();
            from_eval.decode_row_into(i, &mut scratch);
            assert_eq!(scratch.as_slice(), a.as_bytes());
        }
    }
}

/// Returns the shared hot keys after checking every decoded group count.
pub(super) fn mixed_dictionary_counts(
    plan: crate::oracle::hash_partition::PartitionPlan,
) -> Vec<String> {
    use std::collections::HashMap;

    use datafusion::common::hash_utils::LocalByteHasher;
    use vortex::array::arrays::VarBinViewArray;

    use super::agg_state::{AggKind, ScatterSpec};
    use super::german_str::{
        BYTE_HASHER_SEED, CompressedOnPairDict, GermanStr, HashedGermanStr,
        SharedBorrowedDictRegistry, StrArena, StrOutputDecoder, StrStore, hash_opt_bytes,
    };
    use super::ingest::{RedecodeCtx, WorkerKeyState};
    use super::memory::TrackedReservation;

    // --- Part 1: Direct WorkerKeyState<HashedGermanStr> heavy-hitter + redecode proof ---
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, true);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    // Build two distinct OnPair dictionaries sharing 32 hot Zipfian URLs plus
    // 17,000 unique tail URLs (> INGEST_L2_MAX_ENTRIES = 16,384) to force scatter mode.
    let hot_urls: Vec<String> = (0..32usize)
        .map(|i| format!("https://hot-portal-{i:02}.example.com/landing/index.html?src=top"))
        .collect();
    let mut dict1_strs: Vec<String> = hot_urls.clone();
    for i in 0..17_000usize {
        dict1_strs.push(format!(
            "https://tail-a-{:04}.example.org/page/{i:06}/detail",
            i % 100
        ));
    }
    let vbv1 = VarBinViewArray::from_iter_str(dict1_strs.iter().map(String::as_str)).into_array();
    let onpair1 =
        vortex_onpair::onpair_compress(&vbv1, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair1");
    let (slot1, comp1) = reg
        .get_or_try_register_compressed(&onpair1, || {
            CompressedOnPairDict::try_new(&onpair1, &mut vx_ctx).map(|o| o.map(Arc::new))
        })
        .expect("reg1")
        .expect("comp1");

    // Second dictionary uses a distinct vocabulary (triggering mixed mode) while
    // repeating the exact same 32 hot URLs.
    let mut dict2_strs: Vec<String> = hot_urls.clone();
    for i in 0..256usize {
        dict2_strs.push(format!(
            "https://alt-vocab-{i:04}.completely-different-host.net/z/{i:05}"
        ));
    }
    let vbv2 = VarBinViewArray::from_iter_str(dict2_strs.iter().map(String::as_str)).into_array();
    let (slot2, dec2) = reg
        .get_or_register_decoded(&vbv2, || {
            let v = vbv2
                .clone()
                .execute::<VarBinViewArray>(&mut vx_ctx)
                .expect("vbv2");
            Ok(Arc::new(
                crate::storage::CachedDecodedVarBinView::new_uncached_with_bytes(v, 65_536),
            ))
        })
        .expect("reg2");

    let local_dicts = reg.snapshot();
    let mut arena = StrArena::new();
    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let mut state: WorkerKeyState<HashedGermanStr> =
        WorkerKeyState::new_with_plan(&aggs, &scatter_spec, None, plan)
            .expect("worker")
            .with_l2_budget_bytes(3 << 20);
    let mut expected_counts: HashMap<String, u64> = HashMap::new();

    // 1a. Ingest all 17,032 entries from dict1 to overflow L2 into scattered_mode.
    for (i, s) in dict1_strs.iter().enumerate() {
        let tok = comp1.token_bytes_at(i);
        let gs = GermanStr::from_compressed_dict_entry(tok, slot1, u32::try_from(i).expect("u32"));
        let h = hash_opt_bytes(&hasher, Some(tok));
        state.ingest_count_run(
            HashedGermanStr::new(gs, h),
            h,
            1,
            &aggs,
            &local_dicts,
            &arena,
        );
        *expected_counts.entry(s.clone()).or_insert(0) += 1;
    }
    assert!(
        state.is_scattered(),
        "17,032 distinct keys must overflow L2 into scattered_mode"
    );

    // 1b. Repeat the 32 hot compressed URLs 50 times each in scattered_mode.
    for _round in 0..50usize {
        for (i, s) in hot_urls.iter().enumerate() {
            let tok = comp1.token_bytes_at(i);
            let gs =
                GermanStr::from_compressed_dict_entry(tok, slot1, u32::try_from(i).expect("u32"));
            let h = hash_opt_bytes(&hasher, Some(tok));
            state.ingest_count_run(
                HashedGermanStr::new(gs, h),
                h,
                3,
                &aggs,
                &local_dicts,
                &arena,
            );
            *expected_counts.entry(s.clone()).or_insert(0) += 3;
        }
    }
    // Also ingest the decoded hot URLs from dict2 in scattered_mode.
    for _round in 0..20usize {
        for (i, s) in hot_urls.iter().enumerate() {
            let bytes = super::german_str::varbinview_bytes_at(&dec2, i);
            let gs = GermanStr::from_dict_entry(bytes, slot2, u32::try_from(i).expect("u32"));
            let h = hash_opt_bytes(&hasher, Some(bytes));
            state.ingest_count_run(
                HashedGermanStr::new(gs, h),
                h,
                2,
                &aggs,
                &local_dicts,
                &arena,
            );
            *expected_counts.entry(s.clone()).or_insert(0) += 2;
        }
    }

    // 1c. Redecode compressed keys, finish worker, and verify exact total counts.
    let frozen_dicts = reg.freeze().expect("freeze");
    assert!(frozen_dicts.has_mixed_compressed());
    let dict_only_store = StrStore::new(frozen_dicts.as_slice(), &[]);
    let mut decoder = StrOutputDecoder::new();
    let mut tracked = TrackedReservation::new("test_hh_redecode", &pool);
    let mut rctx = RedecodeCtx {
        store: &dict_only_store,
        decoder: &mut decoder,
        arena: &mut arena,
        arena_id: 0,
        hasher: &hasher,
    };
    state
        .redecode_compressed(&mut rctx, &mut tracked, 0)
        .expect("redecode_compressed");
    assert_eq!(
        tracked.reserved(),
        state.allocated_bytes() + arena.allocated_bytes()
    );
    let finished = state.finish(0, &aggs).expect("finish");
    let arenas = vec![arena.into_vec()];
    let final_store = StrStore::new(frozen_dicts.as_slice(), &arenas);

    let mut actual_counts: HashMap<String, u64> = HashMap::new();
    for part in &finished.flushed {
        for fp in part {
            for (i, k) in fp.keys.iter().enumerate() {
                assert!(!k.str.is_compressed_ref(), "flushed key must be redecoded");
                let s = final_store.resolve_resident_bytes(k.str, |opt| {
                    std::str::from_utf8(opt.expect("non-null"))
                        .expect("utf8")
                        .to_owned()
                });
                *actual_counts.entry(s).or_insert(0) += fp.accs[i].lo;
            }
        }
    }
    for part in &finished.scattered {
        for sp in part {
            for (i, k) in sp.keys.iter().enumerate() {
                assert!(
                    !k.str.is_compressed_ref(),
                    "scattered key must be redecoded"
                );
                let s = final_store.resolve_resident_bytes(k.str, |opt| {
                    std::str::from_utf8(opt.expect("non-null"))
                        .expect("utf8")
                        .to_owned()
                });
                *actual_counts.entry(s).or_insert(0) += u64::from(sp.run_lens[i]);
            }
        }
    }
    assert_eq!(actual_counts, expected_counts);

    hot_urls
}
