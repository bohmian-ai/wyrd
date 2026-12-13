use vortex::array::VortexSessionExecute as _;

use super::*;

/// Checks all dictionary encodings against the same byte-cost decision.
///
/// # Panics
///
/// Panics on incorrect remaps, missed cancellation, or any leaked charge.
#[test]
fn byte_governed_morsel_limit_and_dict_eval_contract() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));

    let session = VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();
    let field = arrow::datatypes::Field::new("host", DataType::Utf8, false);
    let pattern = PrefixDelimPattern { strip_www: false };
    // Plain descriptors fit exactly. Both compaction attempts can start,
    // but the growing hash table cannot fit alongside their scratch buffers.
    let distinct: Vec<_> = (0..100).map(|i| format!("k{i}")).collect();
    let rows: Vec<_> = distinct.iter().map(String::as_str).collect();
    let flat = make_flat_dict_array(&rows, false);
    let retained = crate::storage::file_cache::extract_retained_flat_dict(&flat).expect("flat");
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1_600));
    let mut charge = MemoryConsumer::new("optional").register(&tight);
    let result = eval_native_prefix_delim_flat(retained.flat(), pattern, &field, true, &mut charge)
        .expect("plain descriptors fit after compaction refusal");
    let CachedEvalResult::Values {
        values,
        compacted: None,
    } = result
    else {
        panic!("expected uncompressed fallback");
    };
    let views = values.execute::<VarBinViewArray>(&mut ctx).expect("views");
    for (i, key) in rows.iter().enumerate() {
        assert_eq!(varbinview_bytes_at(&views, i), key.as_bytes());
    }
    assert_eq!(charge.size(), 1_600);
    drop(views);
    drop(charge);
    let charge = MemoryConsumer::new("generic").register(&tight);
    assert!(
        try_compact_str_values(&flat, &mut ctx, &charge)
            .expect("optional")
            .is_none()
    );
    assert_eq!(tight.reserved(), 0);

    // An unrelated live allocation leaves too little for the initial table.
    // The generic path must keep the existing plain values and prior charge.
    charge.try_grow(750).expect("prior allocation");
    let repeated = make_flat_dict_array(&["x"; 100], false);
    assert!(
        try_compact_str_values(&repeated, &mut ctx, &charge)
            .expect("initial refusal")
            .is_none()
    );
    assert_eq!(tight.reserved(), 750);
    drop(charge);
    assert_eq!(tight.reserved(), 0);

    // Compressed inputs also need one short token buffer during plain decoding.
    let input = VarBinViewArray::from_iter_str(rows.iter().copied()).into_array();
    let encoded =
        vortex_onpair::onpair_compress(&input, vortex_onpair::Config::default(), &mut ctx)
            .expect("compress");
    let view = CompressedOnPairDict::try_new(&encoded, &mut ctx)
        .expect("decode")
        .expect("compressed");
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1_608));
    let mut charge = MemoryConsumer::new("compressed").register(&tight);
    let (result, _, _) = eval_native_prefix_delim_inner(&view, pattern, &field, true, &mut charge)
        .expect("plain compressed extraction fits");
    let CachedEvalResult::Values {
        values,
        compacted: None,
    } = result
    else {
        panic!("expected plain extraction");
    };
    let views = values.execute::<VarBinViewArray>(&mut ctx).expect("views");
    for (i, key) in rows.iter().enumerate() {
        assert_eq!(varbinview_bytes_at(&views, i), key.as_bytes());
    }
    assert_eq!(charge.size(), 1_600);
    drop(views);
    drop(charge);
    assert_eq!(tight.reserved(), 0);

    for suffix in ["", ".long.example.org"] {
        let keys: Vec<_> = (0..60_000).map(|i| format!("k{i}{suffix}")).collect();
        let rows: Vec<_> = keys
            .iter()
            .map(String::as_str)
            .cycle()
            .take(100_000)
            .collect();
        let flat = make_flat_dict_array(&rows, false);
        let vbv = VarBinViewArray::from_iter_str(rows.iter().copied()).into_array();
        let encoded =
            vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut ctx)
                .expect("compress");
        let view = CompressedOnPairDict::try_new(&encoded, &mut ctx)
            .expect("decode")
            .expect("compressed");
        let mut res = MemoryConsumer::new("compact").register(&pool);
        let retained = crate::storage::file_cache::extract_retained_flat_dict(&flat).expect("flat");
        let fused = eval_native_prefix_delim_flat(retained.flat(), pattern, &field, true, &mut res)
            .expect("flat extraction");
        let (compressed, _, _) =
            eval_native_prefix_delim_inner(&view, pattern, &field, true, &mut res)
                .expect("compressed extraction");
        let compact = |result| match result {
            CachedEvalResult::Values { compacted, .. } => compacted,
            CachedEvalResult::Constant(_) => panic!("expected dictionary"),
        };
        for result in [
            compact(fused),
            compact(compressed),
            try_compact_str_values(&flat, &mut ctx, &res).expect("flat remap"),
            try_compact_str_values(&vbv, &mut ctx, &res).expect("view remap"),
        ] {
            assert_eq!(result.is_some(), suffix.is_empty());
            if let Some(dict) = result {
                assert_eq!(dict.unique_values.len(), keys.len());
                assert_eq!(dict.remap.len(), rows.len());
                assert_eq!(dict.remap[99_999], 39_999);
            }
        }
        assert!(res.size() > 0);
        drop(res);
        assert_eq!(pool.reserved(), 0);
        let token = CancellationToken::new();
        let registry = SharedDictEvalRegistry::new(&pool).with_cancellation(token.clone());
        let cancelled = registry.get_or_eval(&flat, 0, |charge| {
            let compacted = try_compact_str_values(&flat, &mut ctx, charge)?;
            token.cancel();
            Ok(Some(CachedEvalResult::Values {
                values: compacted
                    .as_ref()
                    .map_or_else(|| flat.clone(), |dict| dict.unique_values.clone()),
                compacted,
            }))
        });
        assert!(cancelled.is_err());
        assert_eq!(pool.reserved(), 0);
    }
}

/// Generic grouping retains just the remap and the unique dictionary.
///
/// # Panics
///
/// Panics if raw values survive or their storage remains charged.
#[test]
fn generic_compaction_replaces_the_raw_dictionary() {
    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
    let registry = SharedDictEvalRegistry::new(&pool);
    let env = DictEvalEnv {
        shared_eval: &registry,
        shared_dicts: None,
        session: &session,
    };
    let field = Arc::new(arrow::datatypes::Field::new("key", DataType::Utf8, false));
    let spec = ComputedColSpec::new(
        Arc::new(Column::new("key", 0)),
        vec![0],
        Arc::new(Schema::new(vec![field.clone()])),
        field,
    )
    .with_group_key(true);
    let values =
        VarBinViewArray::from_iter_str(["x", "y"].into_iter().cycle().take(100)).into_array();
    let mut charge = MemoryConsumer::new("generic").register(&pool);
    let result = try_eval_on_dict_values(
        &values,
        &spec,
        &mut DictEvalCache::default(),
        &env,
        &mut charge,
        &mut ctx,
    )
    .expect("expression")
    .expect("lifted");
    let CachedEvalResult::Values {
        values,
        compacted: Some(dict),
    } = result
    else {
        panic!("expected compact dictionary");
    };
    assert!(VortexArrayRef::ptr_eq(&values, &dict.unique_values));
    assert_eq!(values.len(), 2);
    assert_eq!(dict.remap[99], 1);
    assert_eq!(
        charge.size(),
        100 * size_of::<u32>() + 2 * size_of::<u128>()
    );
}

/// Verifies token-metadata [`extract_prefix_delim_row`] matches canonical
/// regex semantics across multi-token hosts, `www.` stripping/backtracking,
/// empty hosts, missing slashes, non-HTTP schemes, and newlines before or
/// after `'/'`, while still skipping tail tokens on early-stopped rows.
///
/// # Panics
///
/// Panics if any extracted value or early-stop counter diverges from expected.
#[test]
fn token_meta_extract_prefix_delim_row_parity_and_edge_cases() {
    let session = VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();

    let cases: &[(&str, &str, &str)] = &[
        // (input, expected_strip_www, expected_no_strip_www)
        (
            "http://www.example.com/articles/2026/04/long-tail-segment?ref=home",
            "example.com",
            "www.example.com",
        ),
        (
            "https://sub.domain.org/path/to/resource/with/many/tokens?a=1&b=2",
            "sub.domain.org",
            "sub.domain.org",
        ),
        ("http://www./backtrack/tail/tokens", "www.", "www."),
        (
            "http:///empty-host/tail",
            "http:///empty-host/tail",
            "http:///empty-host/tail",
        ),
        (
            "http://no-slash-host.example.com",
            "http://no-slash-host.example.com",
            "http://no-slash-host.example.com",
        ),
        (
            "ftp://www.other-scheme.com/path/tail",
            "ftp://www.other-scheme.com/path/tail",
            "ftp://www.other-scheme.com/path/tail",
        ),
        (
            "http://www.nl-after-slash.com/seg1\nseg2/tail",
            "http://www.nl-after-slash.com/seg1\nseg2/tail",
            "http://www.nl-after-slash.com/seg1\nseg2/tail",
        ),
        (
            "http://host\nwith-nl.com/path/tail/extra",
            "host\nwith-nl.com",
            "host\nwith-nl.com",
        ),
        (
            "http://www.nl-in-tail-token.com/seg1/seg2/seg3/seg4\nend",
            "http://www.nl-in-tail-token.com/seg1/seg2/seg3/seg4\nend",
            "http://www.nl-in-tail-token.com/seg1/seg2/seg3/seg4\nend",
        ),
        ("http://a.io/x/y/z/w", "a.io", "a.io"),
        ("", "", ""),
    ];

    // Repeat corpus enough times so OnPair builds multi-byte tokens covering
    // both State 0 (scheme) and State 1 (host/tail) token boundaries.
    let mut inputs: Vec<String> = Vec::new();
    for &(inp, _, _) in cases {
        inputs.push(inp.to_owned());
    }
    for i in 0..64 {
        inputs.push(format!(
            "https://www.repeated-{:02}.example.org/articles/{i:04}/section/detail?utm=test",
            i % 8
        ));
    }

    let vbv = VarBinViewArray::from_iter_str(inputs.iter().map(String::as_str)).into_array();
    let onpair = vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut ctx)
        .expect("onpair compress");
    let output_field = arrow::datatypes::Field::new("host", DataType::Utf8, false);

    for strip_www in [true, false] {
        let (res, stats) = eval_native_prefix_delim_with_stats(
            &onpair,
            PrefixDelimPattern { strip_www },
            &output_field,
            false,
            &mut ctx,
        )
        .expect("eval succeeds")
        .expect("array is OnPair");

        assert!(
            stats.early_stopped_rows > 0 && stats.tail_tokens_skipped > 0,
            "expected early-stopped rows and skipped tail tokens (strip_www={strip_www})"
        );

        let CachedEvalResult::Values { values, .. } = res else {
            panic!("expected Values result");
        };
        let out_vbv = values
            .execute::<VarBinViewArray>(&mut ctx)
            .expect("execute VarBinViewArray");
        for (row, &(_, exp_strip, exp_no_strip)) in cases.iter().enumerate() {
            let expected = if strip_www { exp_strip } else { exp_no_strip };
            assert_eq!(
                varbinview_bytes_at(&out_vbv, row),
                expected.as_bytes(),
                "mismatch at row {row} (strip_www={strip_www})"
            );
        }
    }
}

/// Helper constructing a `FlatDict`-backed Vortex `VarBin` array from UTF-8 slices.
fn make_flat_dict_array(entries: &[&str], is_sorted: bool) -> VortexArrayRef {
    use crate::storage::file_cache::{
        FlatDict, RetainedFlatDict, UncachedFlatDictReservation,
        varbin_array_from_retained_flat_dict,
    };
    let mut offsets = Vec::with_capacity(entries.len() + 1);
    let mut bytes = Vec::new();
    let mut empty_code = None;
    offsets.push(0u32);
    for (i, s) in entries.iter().enumerate() {
        if s.is_empty() && empty_code.is_none() {
            empty_code = Some(u32::try_from(i).expect("index fits in u32"));
        }
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("bytes fit in u32"));
    }
    let retained = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: vortex::buffer::Buffer::<u32>::from(offsets),
            bytes,
            is_sorted,
            empty_code,
            is_binary: false,
        },
        reservation: None,
    }));
    varbin_array_from_retained_flat_dict(retained, DType::Utf8(Nullability::NonNullable))
}

/// Verifies native URL host extraction (`^https?://(?:www\.)?([^/]+)/.*$`)
/// directly on `FlatDict` (sorted compacted + uncompacted, with and without
/// embedded newlines) and nullable `VarBinViewArray`, matching canonical
/// `REGEXP_REPLACE` semantics across `http://`, `https://`, `https://www.`,
/// `http://www./...` backtracking, non-matching strings, empty strings, and
/// `NULL`s.
///
/// # Panics
///
/// Panics if any extracted host, null mask, or compaction remap diverges
/// from expected `REGEXP_REPLACE` output.
#[test]
fn native_prefix_delim_flat_dict_and_varbinview_parity() {
    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let output_field = arrow::datatypes::Field::new("host", DataType::Utf8, true);

    let edge_cases: &[(&str, &str, &str)] = &[
        ("", "", ""),
        (
            "ftp://www.other-scheme.com/path/tail",
            "ftp://www.other-scheme.com/path/tail",
            "ftp://www.other-scheme.com/path/tail",
        ),
        ("http://a.io/p/1", "a.io", "a.io"),
        ("http://a.io/p/2", "a.io", "a.io"),
        (
            "http://host\nwith-nl.com/path/tail",
            "host\nwith-nl.com",
            "host\nwith-nl.com",
        ),
        (
            "http://no-slash.example.com",
            "http://no-slash.example.com",
            "http://no-slash.example.com",
        ),
        ("http://www./backtrack/path", "www.", "www."),
        (
            "http://www.example.com/a/1",
            "example.com",
            "www.example.com",
        ),
        (
            "http://www.example.com/a/2",
            "example.com",
            "www.example.com",
        ),
        (
            "http://www.nl-tail.com/seg1\nseg2",
            "http://www.nl-tail.com/seg1\nseg2",
            "http://www.nl-tail.com/seg1\nseg2",
        ),
        (
            "http:///empty-host/tail",
            "http:///empty-host/tail",
            "http:///empty-host/tail",
        ),
        (
            "https://sub.domain.org/r/1",
            "sub.domain.org",
            "sub.domain.org",
        ),
        (
            "https://www.alpha.test/page/001",
            "alpha.test",
            "www.alpha.test",
        ),
        (
            "https://www.alpha.test/page/002",
            "alpha.test",
            "www.alpha.test",
        ),
    ];

    // Build sorted entries so both compacted and
    // uncompacted prefix-memoized paths are exercised on FlatDict.
    let mut owned: Vec<(String, String, String)> = edge_cases
        .iter()
        .map(|&(i, s, ns)| (i.to_owned(), s.to_owned(), ns.to_owned()))
        .collect();
    for host_idx in 0..8 {
        for page in 0..40 {
            let url =
                format!("https://www.sorted-{host_idx:02}.example.org/articles/{page:04}/detail");
            owned.push((
                url,
                format!("sorted-{host_idx:02}.example.org"),
                format!("www.sorted-{host_idx:02}.example.org"),
            ));
        }
    }
    owned.sort_by(|a, b| a.0.cmp(&b.0));

    let refs: Vec<&str> = owned.iter().map(|(u, _, _)| u.as_str()).collect();
    let flat_arr = make_flat_dict_array(&refs, true);
    let retained = crate::storage::file_cache::extract_retained_flat_dict(&flat_arr)
        .expect("FlatDict extracts cleanly");

    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
    let mut reservation =
        MemoryConsumer::new("VortexAggregateExec[prefix_delim_flat_test]").register(&pool);

    for strip_www in [true, false] {
        for compact in [false, true] {
            let res = eval_native_prefix_delim_flat(
                retained.flat(),
                PrefixDelimPattern { strip_www },
                &output_field,
                compact,
                &mut reservation,
            )
            .expect("flat prefix delim eval");
            let CachedEvalResult::Values { values, compacted } = res else {
                panic!("expected Values result");
            };
            if compact {
                let comp = compacted.expect("low-cardinality sorted FlatDict must compact");
                let unique_vbv = comp
                    .unique_values
                    .execute::<VarBinViewArray>(&mut ctx)
                    .expect("unique VarBinViewArray");
                for (row, (_, exp_strip, exp_no_strip)) in owned.iter().enumerate() {
                    let expected = if strip_www { exp_strip } else { exp_no_strip };
                    let cid = comp.remap[row];
                    assert_ne!(cid, COMPACT_NULL_ID);
                    assert_eq!(
                        varbinview_bytes_at(&unique_vbv, cid as usize),
                        expected.as_bytes(),
                        "FlatDict compacted mismatch at row {row} (strip_www={strip_www})"
                    );
                }
            } else {
                assert!(compacted.is_none());
                let out_vbv = values
                    .execute::<VarBinViewArray>(&mut ctx)
                    .expect("out VarBinViewArray");
                for (row, (_, exp_strip, exp_no_strip)) in owned.iter().enumerate() {
                    let expected = if strip_www { exp_strip } else { exp_no_strip };
                    assert_eq!(
                        varbinview_bytes_at(&out_vbv, row),
                        expected.as_bytes(),
                        "FlatDict uncompacted mismatch at row {row} (strip_www={strip_www})"
                    );
                }
            }
        }
    }

    // Also test a pure newline-free FlatDict (hits the zero-tail-scan path).
    let no_nl_owned: Vec<(String, String)> = owned
        .iter()
        .filter(|(u, _, _)| !u.contains('\n'))
        .map(|(u, s, _)| (u.clone(), s.clone()))
        .collect();
    let no_nl_refs: Vec<&str> = no_nl_owned.iter().map(|(u, _)| u.as_str()).collect();
    let no_nl_arr = make_flat_dict_array(&no_nl_refs, true);
    let no_nl_ret =
        crate::storage::file_cache::extract_retained_flat_dict(&no_nl_arr).expect("no-nl FlatDict");
    let CachedEvalResult::Values {
        compacted: Some(comp),
        ..
    } = eval_native_prefix_delim_flat(
        no_nl_ret.flat(),
        PrefixDelimPattern { strip_www: true },
        &output_field,
        true,
        &mut reservation,
    )
    .expect("no-nl eval")
    else {
        panic!("expected compacted result for no-nl FlatDict");
    };
    let unique_vbv = comp
        .unique_values
        .execute::<VarBinViewArray>(&mut ctx)
        .expect("unique vbv");
    for (row, (_, expected)) in no_nl_owned.iter().enumerate() {
        assert_eq!(
            varbinview_bytes_at(&unique_vbv, comp.remap[row] as usize),
            expected.as_bytes(),
            "no-nl FlatDict mismatch at row {row}"
        );
    }

    // Test nullable VarBinViewArray (with NULLs interleaved among sorted runs).
    let mut vbv_inputs: Vec<Option<&str>> = Vec::new();
    let mut vbv_expected: Vec<Option<&str>> = Vec::new();
    for (idx, (u, exp_strip, _)) in owned.iter().enumerate() {
        if idx % 19 == 0 {
            vbv_inputs.push(None);
            vbv_expected.push(None);
        }
        vbv_inputs.push(Some(u.as_str()));
        vbv_expected.push(Some(exp_strip.as_str()));
    }
    let vbv_arr = VarBinViewArray::from_iter_nullable_str(vbv_inputs.iter().copied());
    for compact in [false, true] {
        let res = eval_native_prefix_delim_varbinview(
            &vbv_arr,
            PrefixDelimPattern { strip_www: true },
            &output_field,
            compact,
            &mut reservation,
            &mut ctx,
        )
        .expect("VarBinView eval");
        let CachedEvalResult::Values { values, compacted } = res else {
            panic!("expected Values result");
        };
        if compact {
            let comp = compacted.expect("nullable VarBinView must compact");
            let unique_vbv = comp
                .unique_values
                .execute::<VarBinViewArray>(&mut ctx)
                .expect("unique vbv");
            for (row, exp) in vbv_expected.iter().enumerate() {
                let cid = comp.remap[row];
                match exp {
                    None => assert_eq!(cid, COMPACT_NULL_ID, "row {row} must be NULL"),
                    Some(s) => {
                        assert_ne!(cid, COMPACT_NULL_ID, "row {row} must be valid");
                        assert_eq!(
                            varbinview_bytes_at(&unique_vbv, cid as usize),
                            s.as_bytes(),
                            "VarBinView compacted mismatch at row {row}"
                        );
                    }
                }
            }
        } else {
            let out_vbv = values
                .execute::<VarBinViewArray>(&mut ctx)
                .expect("out vbv");
            let mask = out_vbv
                .validity()
                .expect("validity")
                .execute_mask(out_vbv.len(), &mut ctx)
                .expect("mask");
            for (row, exp) in vbv_expected.iter().enumerate() {
                match exp {
                    None => assert!(!mask.value(row), "row {row} must be NULL"),
                    Some(s) => {
                        assert!(mask.value(row), "row {row} must be valid");
                        assert_eq!(
                            varbinview_bytes_at(&out_vbv, row),
                            s.as_bytes(),
                            "VarBinView uncompacted mismatch at row {row}"
                        );
                    }
                }
            }
        }
    }
}

/// Verifies native SQL `length()` / `character_length()` detection and
/// evaluation across ASCII and multi-byte UTF-8 strings on `FlatDict`
/// (both pure-ASCII and mixed UTF-8), nullable `VarBinViewArray`, and
/// compressed `OnPair`, proving exact character count (not byte count).
///
/// # Panics
///
/// Panics if kernel detection or any computed character length diverges
/// from `str::chars().count()`.
#[test]
fn native_char_length_ascii_and_multibyte_utf8() {
    let session = VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
    let shared_eval = SharedDictEvalRegistry::new(&pool);

    // Verify detect_native_kernel recognizes DataFusion's `character_length`
    // (SQL `length(...)` / `char_length(...)` / `character_length(...)`).
    let df_ctx = datafusion::prelude::SessionContext::new();
    let str_field = Arc::new(arrow::datatypes::Field::new("s", DataType::Utf8, true));
    let input_schema = single_col_schema(&str_field);
    for fn_name in ["character_length", "char_length", "length"] {
        if let Some(udf) = df_ctx.state().scalar_functions().get(fn_name).cloned() {
            let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
                fn_name,
                udf,
                vec![Arc::new(Column::new("s", 0))],
                Arc::new(arrow::datatypes::Field::new("l", DataType::Int32, true)),
                datafusion::config::ConfigOptions::default().into(),
            ));
            assert_eq!(
                detect_native_kernel(&expr, &input_schema),
                Some(NativeKernel::CharLength),
                "expected CharLength kernel for {fn_name}"
            );
        }
    }

    // 1. Pure-ASCII FlatDict fast path.
    let mut reservation = shared_eval.new_eval_scratch_reservation();
    let ascii_inputs = ["", "a", "http://example.com/path", "https://www.wyrd.dev/"];
    let ascii_flat = make_flat_dict_array(&ascii_inputs, true);
    let ascii_out = try_eval_native_char_length(
        &ascii_flat,
        &DataType::Int32,
        &shared_eval,
        &mut reservation,
        &mut ctx,
    )
    .expect("ascii char_length")
    .expect("handled natively");
    let ascii_prim = ascii_out
        .execute::<PrimitiveArray>(&mut ctx)
        .expect("PrimitiveArray");
    let expected_ascii: Vec<i32> = ascii_inputs
        .iter()
        .map(|s| i32::try_from(s.chars().count()).expect("fits i32"))
        .collect();
    assert_eq!(ascii_prim.as_slice::<i32>(), expected_ascii.as_slice());

    // 2. Mixed ASCII + multi-byte UTF-8 (2-byte, 3-byte, 4-byte code points)
    //    across FlatDict, OnPair, and nullable VarBinViewArray.
    let utf8_inputs = [
        "",
        "ascii-only",
        "café",                          // 4 chars, 5 bytes
        "日本語",                        // 3 chars, 9 bytes
        "🚀🎉",                          // 2 chars, 8 bytes
        "https://пример.рф/путь?q=тест", // 29 chars, 45 bytes
    ];
    let expected_utf8: Vec<i32> = utf8_inputs
        .iter()
        .map(|s| i32::try_from(s.chars().count()).expect("fits i32"))
        .collect();
    // Sanity check that our test strings actually have byte_len != char_len.
    assert_ne!(utf8_inputs[2].len(), utf8_inputs[2].chars().count());
    assert_ne!(utf8_inputs[3].len(), utf8_inputs[3].chars().count());
    assert_ne!(utf8_inputs[4].len(), utf8_inputs[4].chars().count());
    assert_ne!(utf8_inputs[5].len(), utf8_inputs[5].chars().count());

    // 2a. FlatDict
    let utf8_flat = make_flat_dict_array(&utf8_inputs, false);
    let flat_out = try_eval_native_char_length(
        &utf8_flat,
        &DataType::Int32,
        &shared_eval,
        &mut reservation,
        &mut ctx,
    )
    .expect("utf8 flat char_length")
    .expect("handled natively");
    let flat_prim = flat_out
        .execute::<PrimitiveArray>(&mut ctx)
        .expect("PrimitiveArray");
    assert_eq!(flat_prim.as_slice::<i32>(), expected_utf8.as_slice());

    // 2b. Compressed OnPair (with repeated strings to force multi-byte token splits)
    let mut onpair_corpus: Vec<&str> = utf8_inputs.to_vec();
    for _ in 0..32 {
        onpair_corpus.extend_from_slice(&utf8_inputs);
    }
    let onpair_src = VarBinViewArray::from_iter_str(onpair_corpus.iter().copied()).into_array();
    let onpair_arr =
        vortex_onpair::onpair_compress(&onpair_src, vortex_onpair::Config::default(), &mut ctx)
            .expect("onpair compress");
    let onpair_out = try_eval_native_char_length(
        &onpair_arr,
        &DataType::Int32,
        &shared_eval,
        &mut reservation,
        &mut ctx,
    )
    .expect("onpair char_length")
    .expect("handled natively");
    let onpair_prim = onpair_out
        .execute::<PrimitiveArray>(&mut ctx)
        .expect("PrimitiveArray");
    assert_eq!(
        &onpair_prim.as_slice::<i32>()[..utf8_inputs.len()],
        expected_utf8.as_slice()
    );

    // 2c. Nullable VarBinViewArray (Int64 output type)
    let nullable_inputs = [
        Some("café"),
        None,
        Some("日本語"),
        Some(""),
        Some("🚀🎉"),
        None,
    ];
    let vbv_arr = VarBinViewArray::from_iter_nullable_str(nullable_inputs).into_array();
    let vbv_out = try_eval_native_char_length(
        &vbv_arr,
        &DataType::Int64,
        &shared_eval,
        &mut reservation,
        &mut ctx,
    )
    .expect("vbv char_length")
    .expect("handled natively");
    let vbv_prim = vbv_out
        .execute::<PrimitiveArray>(&mut ctx)
        .expect("PrimitiveArray");
    let vbv_mask = vbv_prim
        .validity()
        .expect("validity")
        .execute_mask(vbv_prim.len(), &mut ctx)
        .expect("mask");
    let vbv_slice = vbv_prim.as_slice::<i64>();
    for (i, inp) in nullable_inputs.iter().enumerate() {
        match inp {
            None => assert!(!vbv_mask.value(i), "row {i} must be NULL"),
            Some(s) => {
                assert!(vbv_mask.value(i), "row {i} must be valid");
                assert_eq!(
                    vbv_slice[i],
                    i64::try_from(s.chars().count()).expect("fits i64"),
                    "VarBinView char_length mismatch at row {i}"
                );
            }
        }
    }
}

/// Verifies that native host extraction (`PrefixDelimExtract` on `FlatDict`
/// and `VarBinViewArray`) and native `CharLength` pre-reserve scratch and
/// output capacity on the query [`MemoryPool`] before allocating, returning
/// [`DataFusionError::ResourcesExhausted`] cleanly under a tight pool with
/// zero leaked reservation.
///
/// # Panics
///
/// Panics if a tight memory pool fails to reject oversized scratch or
/// leaves residual reserved bytes after rejection.
#[test]
fn tight_memory_pool_returns_resources_exhausted_before_oversized_scratch() {
    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let output_field = arrow::datatypes::Field::new("host", DataType::Utf8, true);

    let urls: Vec<String> = (0..1024)
        .map(|i| {
            format!(
                "https://www.host-{:02}.example.org/articles/{i:04}/detail",
                i % 16
            )
        })
        .collect();
    let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let flat_arr = make_flat_dict_array(&refs, true);
    let retained = crate::storage::file_cache::extract_retained_flat_dict(&flat_arr)
        .expect("FlatDict extracts");
    let vbv_arr = VarBinViewArray::from_iter_str(refs.iter().copied());
    let vbv_vortex = vbv_arr.clone().into_array();

    // Tight 512-byte pool: far smaller than 1024-entry compaction scratch
    // (~25 KiB) or 1024-entry CharLength buffer (~12 KiB).
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(512),
    );
    let tight_registry = SharedDictEvalRegistry::new(&tight_pool);

    // 1. Compacted FlatDict host extraction via `get_or_eval` must fail with
    //    ResourcesExhausted BEFORE allocating scratch/remap/table.
    let err_flat = tight_registry
        .get_or_eval(&flat_arr, 0, |res| {
            eval_native_prefix_delim_flat(
                retained.flat(),
                PrefixDelimPattern { strip_www: true },
                &output_field,
                true,
                res,
            )
            .map(Some)
        })
        .err()
        .expect("tight pool must reject FlatDict host extraction");
    assert!(
        matches!(err_flat, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err_flat:?}"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "pool must have zero leaked bytes after FlatDict host extraction OOM"
    );

    // 2. Uncompacted VarBinView host extraction must also fail with ResourcesExhausted.
    let err_vbv = tight_registry
        .get_or_eval(&vbv_vortex, 0, |res| {
            eval_native_prefix_delim_varbinview(
                &vbv_arr,
                PrefixDelimPattern { strip_www: true },
                &output_field,
                false,
                res,
                &mut ctx,
            )
            .map(Some)
        })
        .err()
        .expect("tight pool must reject VarBinView host extraction");
    assert!(
        matches!(err_vbv, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err_vbv:?}"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "pool must have zero leaked bytes after VarBinView host extraction OOM"
    );

    // 3. Native CharLength on FlatDict and VarBinView must fail with ResourcesExhausted.
    let err_len_flat = tight_registry
        .get_or_eval(&flat_arr, 1, |res| {
            try_eval_native_char_length(&flat_arr, &DataType::Int32, &tight_registry, res, &mut ctx)
                .map(|o| {
                    o.map(|values| CachedEvalResult::Values {
                        values,
                        compacted: None,
                    })
                })
        })
        .err()
        .expect("tight pool must reject FlatDict CharLength");
    assert!(
        matches!(err_len_flat, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err_len_flat:?}"
    );
    assert_eq!(tight_pool.reserved(), 0);

    let err_len_vbv = tight_registry
        .get_or_eval(&vbv_vortex, 1, |res| {
            try_eval_native_char_length(
                &vbv_vortex,
                &DataType::Int32,
                &tight_registry,
                res,
                &mut ctx,
            )
            .map(|o| {
                o.map(|values| CachedEvalResult::Values {
                    values,
                    compacted: None,
                })
            })
        })
        .err()
        .expect("tight pool must reject VarBinView CharLength");
    assert!(
        matches!(err_len_vbv, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err_len_vbv:?}"
    );
    assert_eq!(tight_pool.reserved(), 0);
    assert_eq!(tight_registry.entry_count(), 0);
    assert_eq!(tight_registry.reserved_bytes(), 0);
}

/// Verifies zero-copy `octet_length` / `bit_length` fast paths on `FlatDict`,
/// nullable Vortex `VarBinView`, compressed `OnPair`, and sliced Arrow
/// `StringViewArray` / `BinaryViewArray` / `StringArray` covering ASCII,
/// multi-byte UTF-8, empty strings, and `NULL`s with exact byte lengths and
/// `VortexColumn::Primitive` output (never `ArrowFallback`).
///
/// # Panics
///
/// Panics if any length, nullability, output column variant, or memory
/// reservation diverges from expected.
#[test]
fn flat_dict_varbinview_and_arrow_octet_length_fast_paths() {
    let session = VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());

    // 1. FlatDict (non-null): ASCII, multi-byte UTF-8, empty string, long URL.
    let flat_inputs = [
        "",
        "a",
        "https://example.com/path?x=1&y=2",
        "caf\u{00e9}",               // 5 bytes, 4 chars
        "\u{1f680}\u{4e2d}\u{6587}", // 4 + 3 + 3 = 10 bytes, 3 chars
        "https://www.wyrd.dev/very/long/url/exceeding/twelve/inline/bytes/1234567890",
    ];
    let flat_arr = make_flat_dict_array(&flat_inputs, false);
    assert!(
        crate::storage::file_cache::extract_retained_flat_dict(&flat_arr).is_some(),
        "FlatDict test array must preserve zero-copy RetainedFlatDict"
    );
    let mut res_flat = MemoryConsumer::new("flat_octet_len").register(&pool);
    let flat_out = try_eval_native_byte_length(
        &flat_arr,
        NativeKernel::ByteLength,
        &DataType::Int32,
        &mut res_flat,
        &mut ctx,
    )
    .expect("FlatDict octet_length eval")
    .expect("FlatDict octet_length must return Some");
    let flat_prim = flat_out
        .execute::<PrimitiveArray>(&mut ctx)
        .expect("FlatDict output primitive");
    let expected_flat: Vec<i32> = flat_inputs
        .iter()
        .map(|s| i32::try_from(s.len()).expect("len fits i32"))
        .collect();
    assert_eq!(flat_prim.as_slice::<i32>(), expected_flat.as_slice());
    drop(res_flat);

    // 2. Nullable Vortex VarBinViewArray (`octet_length` -> Int32, `bit_length` -> Int64).
    let nullable_inputs: &[Option<&str>] = &[
        Some(""),
        None,
        Some("hello"),
        Some("caf\u{00e9}"),
        None,
        Some("\u{1f680}\u{4e2d}\u{6587}"),
        Some("https://example.org/over-twelve-bytes-view-payload"),
    ];
    let vbv_arr =
        VarBinViewArray::from_iter_nullable_str(nullable_inputs.iter().copied()).into_array();
    let mut res_vbv = MemoryConsumer::new("vbv_octet_len").register(&pool);
    let vbv_out = try_eval_native_byte_length(
        &vbv_arr,
        NativeKernel::ByteLength,
        &DataType::Int32,
        &mut res_vbv,
        &mut ctx,
    )
    .expect("VarBinView octet_length eval")
    .expect("VarBinView octet_length must return Some");
    let vbv_prim = vbv_out
        .execute::<PrimitiveArray>(&mut ctx)
        .expect("VarBinView output primitive");
    let vbv_mask = vbv_prim
        .validity()
        .expect("validity")
        .execute_mask(nullable_inputs.len(), &mut ctx)
        .expect("mask");
    for (i, exp) in nullable_inputs.iter().enumerate() {
        match exp {
            None => assert!(!vbv_mask.value(i), "row {i} must be null"),
            Some(s) => {
                assert!(vbv_mask.value(i), "row {i} must be valid");
                assert_eq!(
                    vbv_prim.as_slice::<i32>()[i],
                    i32::try_from(s.len()).expect("fits i32"),
                    "VarBinView octet_length mismatch at row {i}"
                );
            }
        }
    }
    drop(res_vbv);

    let mut res_bits = MemoryConsumer::new("vbv_bit_len").register(&pool);
    let bits_out = try_eval_native_byte_length(
        &vbv_arr,
        NativeKernel::BitLength,
        &DataType::Int64,
        &mut res_bits,
        &mut ctx,
    )
    .expect("VarBinView bit_length eval")
    .expect("VarBinView bit_length must return Some");
    let bits_prim = bits_out
        .execute::<PrimitiveArray>(&mut ctx)
        .expect("bit_length output primitive");
    for (i, exp) in nullable_inputs.iter().enumerate() {
        if let Some(s) = exp {
            assert_eq!(
                bits_prim.as_slice::<i64>()[i],
                i64::try_from(s.len() * 8).expect("fits i64"),
                "VarBinView bit_length mismatch at row {i}"
            );
        }
    }
    drop(res_bits);

    // 3. Non-Dict sliced ArrowFallback (StringViewArray, BinaryViewArray, StringArray)
    //    must produce `VortexColumn::Primitive` directly with zero string copies.
    let arrow_sv: ArrayRef = Arc::new(StringViewArray::from(nullable_inputs.to_vec()));
    let arrow_bv: ArrayRef = Arc::new(BinaryViewArray::from(
        nullable_inputs
            .iter()
            .map(|o| o.map(str::as_bytes))
            .collect::<Vec<_>>(),
    ));
    let arrow_utf8: ArrayRef = Arc::new(StringArray::from(nullable_inputs.to_vec()));
    let slice_off = 1usize;
    let slice_len = nullable_inputs.len() - 2;
    for (label, arr) in [
        ("StringViewArray", arrow_sv),
        ("BinaryViewArray", arrow_bv),
        ("StringArray", arrow_utf8),
    ] {
        let col = VortexColumn::ArrowFallback {
            array: arr,
            offset: slice_off,
            len: slice_len,
        };
        let (out_col, out_res) = try_eval_native_length_on_col(
            &col,
            NativeKernel::ByteLength,
            &DataType::Int32,
            &pool,
            &mut ctx,
        )
        .expect("arrow length eval")
        .expect("arrow length must take native Primitive fast path");
        assert_eq!(
            out_res.size(),
            slice_len * size_of::<i32>() + slice_len.div_ceil(8),
            "{label}: reservation must retain output + validity bytes while live"
        );
        assert_eq!(pool.reserved(), out_res.size());
        let VortexColumn::Primitive {
            array: prim,
            validity,
            offset,
            len,
        } = out_col
        else {
            panic!("{label}: expected VortexColumn::Primitive, got non-Primitive");
        };
        assert_eq!(offset, 0);
        assert_eq!(len, slice_len);
        for i in 0..slice_len {
            match nullable_inputs[slice_off + i] {
                None => assert!(!validity.value(i), "{label} row {i} must be null"),
                Some(s) => {
                    assert!(validity.value(i), "{label} row {i} must be valid");
                    assert_eq!(
                        prim.as_slice::<i32>()[i],
                        i32::try_from(s.len()).expect("fits i32"),
                        "{label} octet_length mismatch at row {i}"
                    );
                }
            }
        }
        drop(out_res);
        assert_eq!(pool.reserved(), 0);
    }

    // 4. Non-Dict compressed VortexColumn::OnPair must evaluate via native
    //    byte_length into VortexColumn::Primitive without decompressing strings,
    //    shrinking off temporary scratch and retaining only output bytes while live.
    let mut onpair_rows: Vec<String> = flat_inputs.iter().map(|&s| s.to_owned()).collect();
    for i in 0..32 {
        onpair_rows.push(format!(
            "https://www.example-{:02}.org/path/{i}/item",
            i % 4
        ));
    }
    let onpair_vbv =
        VarBinViewArray::from_iter_str(onpair_rows.iter().map(String::as_str)).into_array();
    let onpair_arr =
        vortex_onpair::onpair_compress(&onpair_vbv, vortex_onpair::Config::default(), &mut ctx)
            .expect("onpair compress");
    let onpair_col = VortexColumn::OnPair {
        array: onpair_arr,
        offset: 2,
        len: 10,
    };
    let (onpair_out, onpair_res) = try_eval_native_length_on_col(
        &onpair_col,
        NativeKernel::ByteLength,
        &DataType::Int32,
        &pool,
        &mut ctx,
    )
    .expect("onpair byte_length")
    .expect("onpair byte_length must return Some");
    assert_eq!(
        onpair_res.size(),
        10 * size_of::<i32>(),
        "OnPair reservation must shrink scratch and retain only output bytes"
    );
    assert_eq!(pool.reserved(), onpair_res.size());
    let VortexColumn::Primitive {
        array: prim,
        validity,
        offset,
        len,
    } = onpair_out
    else {
        panic!("OnPair: expected VortexColumn::Primitive");
    };
    assert_eq!(offset, 0);
    assert_eq!(len, 10);
    assert!(validity.all_true());
    for i in 0..10 {
        assert_eq!(
            prim.as_slice::<i32>()[i],
            i32::try_from(onpair_rows[2 + i].len()).expect("fits i32"),
            "OnPair octet_length mismatch at row {i}"
        );
    }
    drop(onpair_res);

    // 5. Tight MemoryPool admission: non-Dict ArrowFallback and OnPair must
    //    fail with ResourcesExhausted before allocating and release cleanly.
    let tight_pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(8));
    let tight_arrow_col = VortexColumn::ArrowFallback {
        array: Arc::new(StringViewArray::from(nullable_inputs.to_vec())),
        offset: 0,
        len: nullable_inputs.len(),
    };
    let err_arrow = try_eval_native_length_on_col(
        &tight_arrow_col,
        NativeKernel::ByteLength,
        &DataType::Int32,
        &tight_pool,
        &mut ctx,
    )
    .err()
    .expect("tight pool must reject ArrowFallback length");
    assert!(matches!(err_arrow, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_pool.reserved(), 0);

    let err_onpair = try_eval_native_length_on_col(
        &onpair_col,
        NativeKernel::ByteLength,
        &DataType::Int32,
        &tight_pool,
        &mut ctx,
    )
    .err()
    .expect("tight pool must reject OnPair length");
    assert!(matches!(err_onpair, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_pool.reserved(), 0);

    assert_eq!(pool.reserved(), 0);
}

#[test]
fn shared_dict_eval_registry_waiter_wakes_on_cancellation() {
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
    let cancel = CancellationToken::new();
    let registry = Arc::new(SharedDictEvalRegistry::new(&pool).with_cancellation(cancel.clone()));
    let dict_vals = VarBinViewArray::from_iter_str(["alpha", "beta"]).into_array();

    let leader_entered = Arc::new(Barrier::new(2));
    let release_leader = Arc::new(Barrier::new(2));

    let reg_leader = Arc::clone(&registry);
    let vals_leader = dict_vals.clone();
    let entered_leader = Arc::clone(&leader_entered);
    let release_leader_clone = Arc::clone(&release_leader);
    let leader = std::thread::spawn(move || {
        reg_leader.get_or_eval(&vals_leader, 0, |_| {
            entered_leader.wait();
            release_leader_clone.wait();
            Ok(None)
        })
    });

    leader_entered.wait();

    let reg_waiter = Arc::clone(&registry);
    let vals_waiter = dict_vals.clone();
    let started = Instant::now();
    let waiter = std::thread::spawn(move || {
        reg_waiter.get_or_eval(&vals_waiter, 0, |_| {
            panic!("cancelled waiter must not become leader")
        })
    });

    registry.wait_until_waiters(1);
    cancel.cancel();

    let waiter_err = waiter
        .join()
        .expect("waiter thread panicked")
        .err()
        .expect("waiter must fail on cancellation");
    assert!(
        waiter_err.to_string().contains("cancelled"),
        "unexpected waiter error: {waiter_err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "waiter did not wake promptly on cancellation"
    );

    release_leader.wait();
    assert!(
        leader
            .join()
            .expect("leader thread panicked")
            .expect("leader ok")
            .is_none()
    );
}

/// Distinct dictionaries must own their lookup storage as well as their data.
/// The worker can retire its own index while the shared results remain live.
///
/// # Panics
///
/// Panics if an admission misses backing storage, an identity aliases, or a charge leaks.
#[test]
fn registry_and_worker_admit_lookup_storage_until_retirement() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let registry = SharedDictEvalRegistry::new(&pool);
    let mut worker = DictEvalCache::default();
    let mut payload = 0;
    let mut sources = Vec::new();
    for i in 0..256 {
        let source = VarBinViewArray::from_iter_str(["key"]).into_array();
        let result = registry
            .get_or_eval(&source, 0, |_| {
                Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                    i,
                )))))
            })
            .expect("admitted dictionary")
            .expect("cached result");
        payload +=
            result.allocated_bytes() + usize::try_from(source.nbytes()).expect("small dictionary");
        worker.insert(&source, 0, result, &registry);
        sources.push(source);
    }
    assert!(registry.reserved_bytes() > payload);
    assert!(pool.reserved() > registry.reserved_bytes());
    for (i, source) in sources.iter().enumerate() {
        assert!(matches!(worker.get(source, 0).map(|r| r.as_ref().as_ref()),
            Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(value)))) if usize::try_from(*value) == Ok(i)));
        assert!(
            matches!(registry.get_if_cached(source, 0).expect("lookup").as_deref().map(ChargedDictResult::as_ref),
            Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(value)))) if usize::try_from(*value) == Ok(i))
        );
    }
    worker.clear();
    assert_eq!(pool.reserved(), registry.reserved_bytes());
    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// A feasible output must bypass a registry unable to retain its source.
/// Refusing rehash must also leave earlier entries findable and fully charged.
///
/// # Panics
///
/// Panics if an optional growth fails the evaluation or damages an existing entry.
#[test]
fn byte_governed_morsel_limit_and_dict_eval_contract_registry_refusal() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4096));
    let registry = SharedDictEvalRegistry::new(&pool);
    let mut sources = Vec::new();
    for i in 0..3 {
        let source = VarBinViewArray::from_iter_str(["a"]).into_array();
        assert!(
            registry
                .get_or_eval(&source, 0, |_| {
                    Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                        i,
                    )))))
                })
                .expect("admitted")
                .is_some()
        );
        sources.push(source);
    }
    let held = pool.reserved();
    let large = VarBinViewArray::from_iter_str(std::iter::repeat_n("entry", 1024)).into_array();
    let mut evaluated = false;
    let result = registry
        .get_or_eval(&large, 0, |_| {
            evaluated = true;
            Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                7,
            )))))
        })
        .expect("source retention is optional");
    assert!(evaluated);
    assert!(result.is_none());
    assert_eq!(pool.reserved(), held);
    assert_eq!(registry.entry_count(), sources.len());
    for source in sources {
        assert!(
            registry
                .get_if_cached(&source, 0)
                .expect("lookup")
                .is_some()
        );
    }
    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that a re-entrant same-thread `get_or_eval` on an in-flight key
/// returns an execution error immediately rather than deadlocking, while the
/// outer builder completes and publishes normally.
///
/// # Panics
///
/// Panics if re-entrant claiming succeeds or the outer publication fails.
#[test]
fn shared_registry_rejects_same_thread_reentrant_claim_without_deadlock() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let registry = SharedDictEvalRegistry::new(&pool);
    let source = VarBinViewArray::from_iter_str(["alpha", "beta"]).into_array();

    let mut reentrant_rejected = false;
    let outer = registry
        .get_or_eval(&source, 0, |_| {
            let nested = registry.get_or_eval(&source, 0, |_| {
                Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                    99,
                )))))
            });
            reentrant_rejected = matches!(nested, Err(DataFusionError::Execution(_)));
            Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                42,
            )))))
        })
        .expect("outer build succeeds")
        .expect("outer result published");
    assert!(reentrant_rejected);
    assert!(matches!(
        &**outer,
        CachedEvalResult::Constant(ScalarValue::Int32(Some(42)))
    ));
    drop(registry);
    assert!(
        pool.reserved() > 0,
        "returned Arc handle must keep its reservation alive after registry drop"
    );
    drop(outer);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that cancelling a waiter parked on an in-flight evaluation aborts
/// only the cancelled waiter, leaves the builder able to finish, and allows
/// subsequent single-flight publications to serve waiting peers cleanly.
///
/// # Panics
///
/// Panics if waiter cancellation fails or a published entry is not observed.
#[test]
fn shared_registry_waiter_cancellation_and_subsequent_publish() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let registry = Arc::new(SharedDictEvalRegistry::new(&pool));
    let source_a = VarBinViewArray::from_iter_str(["one", "two"]).into_array();
    let source_b = VarBinViewArray::from_iter_str(["three", "four"]).into_array();
    let cancel = CancellationToken::new();
    let release_builder = AtomicBool::new(false);
    let builder_entered = AtomicBool::new(false);

    std::thread::scope(|s| {
        let builder = s.spawn(|| {
            registry.get_or_eval_with_cancel(&source_a, 0, None, |_| {
                builder_entered.store(true, Ordering::Release);
                while !release_builder.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                Ok(None)
            })
        });
        while !builder_entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        let waiter = s.spawn(|| {
            registry.get_or_eval_with_cancel(&source_a, 0, Some(&cancel), |_| {
                Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                    7,
                )))))
            })
        });
        registry.wait_until_waiters(1);
        cancel.cancel();
        let waiter_res = waiter.join().expect("waiter join");
        assert!(matches!(waiter_res, Err(DataFusionError::Execution(_))));
        release_builder.store(true, Ordering::Release);
        assert!(builder.join().expect("builder join").expect("ok").is_none());
    });

    // A subsequent key publishes cleanly to a waiting peer.
    let b2_entered = AtomicBool::new(false);
    let b2_release = AtomicBool::new(false);
    std::thread::scope(|s| {
        let builder = s.spawn(|| {
            registry.get_or_eval(&source_b, 1, |_| {
                b2_entered.store(true, Ordering::Release);
                while !b2_release.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                    123,
                )))))
            })
        });
        while !b2_entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        let waiter = s.spawn(|| {
            registry.get_or_eval(&source_b, 1, |_| {
                Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                    999,
                )))))
            })
        });
        registry.wait_until_waiters(1);
        b2_release.store(true, Ordering::Release);
        let published = builder.join().expect("builder").expect("ok").expect("some");
        let observed = waiter.join().expect("waiter").expect("ok").expect("some");
        assert!(Arc::ptr_eq(&published, &observed));
    });

    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that `CacheMap` stores a single entry inline with zero table
/// overhead, promotes to a query-admitted hash table on a second distinct key,
/// refuses over-budget promotion, and releases all charges on `clear`.
///
/// # Panics
///
/// Panics if inline storage charges buckets, promotion fails under ample budget,
/// or clearing leaks reserved bytes.
#[test]
fn cache_map_inline_single_entry_and_budget_reset() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4096));
    let res = MemoryConsumer::new("cache_map_test").register(&pool);
    let mut map: CacheMap<usize, Vec<i64>> = CacheMap::default();

    map.try_reserve_slot(&res).expect("inline slot fits");
    assert_eq!(map.bytes(), 0);
    map.insert(0, vec![1, 2, 3]);
    assert_eq!(map.len(), 1);
    assert_eq!(map.get(&0).map(Vec::as_slice), Some(&[1, 2, 3][..]));

    // Second distinct key promotes to HashMap and charges backing buckets.
    map.try_reserve_slot(&res).expect("promotion fits");
    assert!(map.bytes() > 0);
    map.insert(1, vec![4, 5]);
    assert_eq!(map.len(), 2);
    assert_eq!(map.get(&0).map(Vec::as_slice), Some(&[1, 2, 3][..]));
    assert_eq!(map.get(&1).map(Vec::as_slice), Some(&[4, 5][..]));

    map.clear(&res);
    assert_eq!(map.len(), 0);
    assert_eq!(map.bytes(), 0);
    assert_eq!(res.size(), 0);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies P1-04: `AdmittedVarBinViewBuilder` in `dict_eval/compact.rs` admits
/// Vortex's real 4,096-byte initial payload block BEFORE allocating it. A
/// single 13-byte extracted out-of-line value is refused under a 2 KiB pool
/// with zero leaked reservation and succeeds under an 8 KiB pool.
///
/// # Panics
///
/// Panics if a 2 KiB pool admits the 4 KiB builder backing buffer or an 8 KiB
/// pool fails to extract the 13-byte host.
#[test]
fn prefix_delim_builder_admits_4kib_backing_buffer_before_allocation() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    // Host `"abcdefghijklm"` is 13 bytes (> 12-byte inline threshold), triggering
    // Vortex's default 4,096-byte initial VarBinViewBuilder payload block.
    let vbv = VarBinViewArray::from_iter_str(["https://abcdefghijklm/path"]);
    let field = arrow::datatypes::Field::new("host", DataType::Utf8View, false);
    let pattern = PrefixDelimPattern { strip_www: true };
    let mut ctx = VortexSession::empty().create_execution_ctx();

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2_048));
    let mut tight_res = MemoryConsumer::new("prefix_delim_2k").register(&tight_pool);
    let err = eval_native_prefix_delim_varbinview(
        &vbv,
        pattern,
        &field,
        false,
        &mut tight_res,
        &mut ctx,
    )
    .err()
    .expect("2 KiB pool must refuse 4,096-byte VarBinViewBuilder payload block before allocation");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(tight_res);
    assert_eq!(tight_pool.reserved(), 0);

    let ample_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8_192));
    let mut ample_res = MemoryConsumer::new("prefix_delim_8k").register(&ample_pool);
    let result =
        eval_native_prefix_delim_varbinview(&vbv, pattern, &field, false, &mut ample_res, &mut ctx)
            .expect("8 KiB pool must admit 4,096-byte VarBinViewBuilder payload block");
    assert!(
        ample_pool.reserved() >= 4_096,
        "reservation must account for the 4,096-byte backing block, got {}",
        ample_pool.reserved()
    );
    let CachedEvalResult::Values { values, .. } = result else {
        panic!("expected Values");
    };
    let out_vbv = values.execute::<VarBinViewArray>(&mut ctx).expect("vbv");
    assert_eq!(varbinview_bytes_at(&out_vbv, 0), b"abcdefghijklm");
    drop(ample_res);
    assert_eq!(ample_pool.reserved(), 0);
}

/// Verifies P1-05 (tight-budget fallback): for 10,000 non-null `VarBinView`
/// dictionary entries with a 60,000-byte budget, optional cached byte-length
/// construction (~80,000 B peak) is refused and degrades cleanly to the direct
/// uncached 40,000-byte Int32 output path without failing the query.
///
/// # Panics
///
/// Panics if the feasible direct evaluation fails or leaves residual bytes.
#[test]
fn optional_byte_length_cache_refusal_falls_back_to_direct_path() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let n = 10_000_usize;
    let vals: Vec<String> = (0..n).map(|i| format!("v{i}")).collect();
    let source = VarBinViewArray::from_iter_str(vals.iter().map(String::as_str)).into_array();

    // 60,000 B budget: 40,000 B direct Int32 output fits, while 80,000 B cached
    // Vec<u32> -> Arc<[u32]> table does not.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(60_000));
    let registry = SharedDictEvalRegistry::new(&pool);
    let mut cache = DictEvalCache::default();
    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let input_field = Arc::new(arrow::datatypes::Field::new("s", DataType::Utf8View, false));
    let output_field = Arc::new(arrow::datatypes::Field::new("len", DataType::Int32, false));
    let spec = ComputedColSpec {
        expr: Arc::new(Column::new("s", 0)),
        input_proj_cols: vec![0],
        input_schema: single_col_schema(input_field.as_ref()),
        output_field,
        is_group_key: false,
        maps_null_to_non_null: false,
        native_kernel: Some(NativeKernel::ByteLength),
    };
    let env = DictEvalEnv {
        shared_eval: &registry,
        shared_dicts: None,
        session: &session,
    };
    let mut eval_res = registry.new_eval_scratch_reservation();
    let result = try_eval_on_dict_values(&source, &spec, &mut cache, &env, &mut eval_res, &mut ctx)
        .expect("optional cache refusal must fall back cleanly to direct 40 KB path")
        .expect("direct Int32 output must be produced");
    assert_eq!(
        registry.byte_length_cache_count(),
        0,
        "optional byte-length cache must have been skipped under 60 KB budget"
    );
    let CachedEvalResult::Values { values, .. } = result else {
        panic!("expected Values");
    };
    let prim = values.execute::<PrimitiveArray>(&mut ctx).expect("prim");
    let slice = prim.as_slice::<i32>();
    assert_eq!(slice.len(), n);
    assert_eq!(slice[0], 2); // "v0"
    assert_eq!(slice[9999], 5); // "v9999"
    drop(eval_res);
    drop(cache);
    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies P1-05 (single-flight coordination): concurrent threads requesting
/// native byte-length and char-length tables for the same dictionary deduplicate
/// into a single leader build and share the identical `Arc` result.
///
/// # Panics
///
/// Panics if more than one leader build runs or handles do not share the same
/// allocation.
#[test]
fn concurrent_native_length_builds_deduplicate_via_single_flight() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let builds = Arc::new(AtomicUsize::new(0));
    let builds_hook = Arc::clone(&builds);
    let registry = Arc::new(
        SharedDictEvalRegistry::new(&pool).with_on_length_build(Arc::new(move || {
            builds_hook.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(25));
        })),
    );
    let source = VarBinViewArray::from_iter_str(["alpha", "beta", "gamma"]).into_array();
    let barrier = Arc::new(Barrier::new(2));

    let (a, b) = std::thread::scope(|s| {
        let r1 = Arc::clone(&registry);
        let s1 = source.clone();
        let b1 = Arc::clone(&barrier);
        let t1 = s.spawn(move || {
            let mut ctx = VortexSession::empty().create_execution_ctx();
            b1.wait();
            r1.get_or_compute_byte_lengths(&s1, &mut ctx)
                .expect("byte lengths")
                .expect("some")
        });
        let r2 = Arc::clone(&registry);
        let s2 = source.clone();
        let b2 = Arc::clone(&barrier);
        let t2 = s.spawn(move || {
            let mut ctx = VortexSession::empty().create_execution_ctx();
            b2.wait();
            r2.get_or_compute_byte_lengths(&s2, &mut ctx)
                .expect("byte lengths")
                .expect("some")
        });
        (t1.join().expect("t1"), t2.join().expect("t2"))
    });
    assert_eq!(
        builds.load(Ordering::SeqCst),
        1,
        "single-flight must deduplicate concurrent byte-length builds"
    );
    assert!(Arc::ptr_eq(&a, &b));

    // Also verify char-length single-flight deduplication on the same dictionary.
    builds.store(0, Ordering::SeqCst);
    let (ca, cb) = std::thread::scope(|s| {
        let r1 = Arc::clone(&registry);
        let s1 = source.clone();
        let b1 = Arc::clone(&barrier);
        let t1 = s.spawn(move || {
            let mut ctx = VortexSession::empty().create_execution_ctx();
            b1.wait();
            r1.get_or_compute_char_lengths(&s1, &mut ctx)
                .expect("char lengths")
                .expect("some")
        });
        let r2 = Arc::clone(&registry);
        let s2 = source.clone();
        let b2 = Arc::clone(&barrier);
        let t2 = s.spawn(move || {
            let mut ctx = VortexSession::empty().create_execution_ctx();
            b2.wait();
            r2.get_or_compute_char_lengths(&s2, &mut ctx)
                .expect("char lengths")
                .expect("some")
        });
        (t1.join().expect("t1"), t2.join().expect("t2"))
    });
    assert_eq!(
        builds.load(Ordering::SeqCst),
        1,
        "single-flight must deduplicate concurrent char-length builds"
    );
    assert!(Arc::ptr_eq(&ca, &cb));

    drop((a, b, ca, cb));
    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies P1-06: returning a cloned `Arc<ChargedDictResult>` for an
/// array-backed cached evaluation keeps its memory reservation alive even after
/// `SharedDictEvalRegistry` is dropped, settling to zero only when the final
/// consumer drops the handle.
///
/// # Panics
///
/// Panics if reserved bytes drop to zero while an alias is still held or fail
/// to settle after the alias drops.
#[test]
fn returned_cached_array_alias_retains_reservation_after_registry_drop() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let registry = SharedDictEvalRegistry::new(&pool);
    let source = VarBinViewArray::from_iter_str(["alpha", "beta", "gamma"]).into_array();
    let payload = VarBinViewArray::from_iter_str(["ALPHA", "BETA", "GAMMA"]).into_array();
    let payload_bytes = usize::try_from(payload.nbytes()).expect("nbytes");

    let handle = registry
        .get_or_eval(&source, 0, |_| {
            Ok(Some(CachedEvalResult::Values {
                values: payload.clone(),
                compacted: None,
            }))
        })
        .expect("publish succeeds")
        .expect("cached result");
    let alias = Arc::clone(&handle);

    // Dropping the registry releases source/index bytes, but the live aliases
    // must keep the result's reservation active.
    drop(registry);
    assert!(
        pool.reserved() >= payload_bytes,
        "live Arc alias must keep at least {payload_bytes} B reserved after registry drop, got {}",
        pool.reserved()
    );
    drop(handle);
    assert!(
        pool.reserved() >= payload_bytes,
        "remaining alias must still keep reservation alive"
    );
    drop(alias);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that `AdmittedVarBinViewBuilder::try_finish` pre-admits Vortex's
/// final flush of the active payload block into `completed: Vec<ByteBuffer>`
/// (both initial 0->4 allocation and 4->8 capacity doubling) before calling
/// into Vortex.
///
/// # Panics
///
/// Panics if the final flush escapes admission or fails when capacity is ample.
#[test]
fn varbinview_builder_admits_final_flush_completed_vec_growth() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::dtype::{DType, Nullability};

    let completed_entry = size_of::<vortex::buffer::ByteBuffer>();
    let initial_completed_bytes = 4 * completed_entry;

    // Single 13-byte out-of-line value: 16 B view descriptor + 4096 B active
    // payload block = 4112 B before `try_finish`, which must admit `4 * sizeof(ByteBuffer)`.
    let tight_budget = 16 + 4096;
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_budget));
    let tight_res = MemoryConsumer::new("varbinview_final_flush_tight").register(&tight_pool);
    let mut builder = compact::AdmittedVarBinViewBuilder::try_new(
        DType::Utf8(Nullability::NonNullable),
        1,
        &tight_res,
    )
    .expect("descriptor fits");
    builder
        .try_append_value(b"thirteenbytes", &tight_res)
        .expect("4 KiB active block fits");
    let err = builder
        .try_finish(&tight_res)
        .expect_err("final flush must refuse when completed Vec<ByteBuffer> cannot be admitted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    drop(tight_res);
    assert_eq!(tight_pool.reserved(), 0);

    let exact_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
        tight_budget + initial_completed_bytes,
    ));
    let exact_res = MemoryConsumer::new("varbinview_final_flush_exact").register(&exact_pool);
    let mut builder = compact::AdmittedVarBinViewBuilder::try_new(
        DType::Utf8(Nullability::NonNullable),
        1,
        &exact_res,
    )
    .expect("descriptor fits");
    builder
        .try_append_value(b"thirteenbytes", &exact_res)
        .expect("4 KiB active block fits");
    let arr = builder
        .try_finish(&exact_res)
        .expect("final flush succeeds when completed Vec<ByteBuffer> is budgeted");
    assert_eq!(arr.len(), 1);
    drop(arr);
    drop(exact_res);
    assert_eq!(exact_pool.reserved(), 0);

    // 4->8 capacity doubling boundary on final flush: 4 completed blocks + 1 active block.
    // Block sizes: 4 KiB, 8 KiB, 16 KiB, 32 KiB (completed = 4, cap = 4), then 64 KiB active.
    let five_blocks_bytes = 5 * 16 + 4096 + 8192 + 16384 + 32768 + 65536;
    let four_cap_bytes = 4 * completed_entry;
    let eight_cap_bytes = 8 * completed_entry;
    let doubling_tight_pool: Arc<dyn MemoryPool> =
        Arc::new(GreedyMemoryPool::new(five_blocks_bytes + four_cap_bytes));
    let doubling_res =
        MemoryConsumer::new("varbinview_final_flush_double").register(&doubling_tight_pool);
    let mut builder = compact::AdmittedVarBinViewBuilder::try_new(
        DType::Utf8(Nullability::NonNullable),
        5,
        &doubling_res,
    )
    .expect("descriptors fit");
    for block_len in [4096usize, 8192, 16384, 32768, 13] {
        let payload = vec![b'x'; block_len];
        builder
            .try_append_value(&payload, &doubling_res)
            .expect("block fits");
    }
    let err = builder
        .try_finish(&doubling_res)
        .expect_err("final flush must refuse 4->8 completed Vec doubling when unbudgeted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    drop(doubling_res);
    assert_eq!(doubling_tight_pool.reserved(), 0);

    let doubling_ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
        five_blocks_bytes + four_cap_bytes + eight_cap_bytes,
    ));
    let doubling_ok_res =
        MemoryConsumer::new("varbinview_final_flush_double_ok").register(&doubling_ok_pool);
    let mut builder = compact::AdmittedVarBinViewBuilder::try_new(
        DType::Utf8(Nullability::NonNullable),
        5,
        &doubling_ok_res,
    )
    .expect("descriptors fit");
    for block_len in [4096usize, 8192, 16384, 32768, 13] {
        let payload = vec![b'x'; block_len];
        builder
            .try_append_value(&payload, &doubling_ok_res)
            .expect("block fits");
    }
    let arr = builder
        .try_finish(&doubling_ok_res)
        .expect("final flush succeeds when 4->8 doubling peak is budgeted");
    assert_eq!(arr.len(), 5);
    drop(arr);
    drop(doubling_ok_res);
    assert_eq!(doubling_ok_pool.reserved(), 0);
}

/// Verifies that successful optional byte-length caching cannot exhaust memory
/// needed for the required `4 * N` Int32 output: for 10,000 inline strings
/// under a 220,000 B budget, optional cache retention is evicted on output
/// admission pressure and evaluation succeeds via the direct Int32 path.
///
/// # Panics
///
/// Panics if evaluation fails under the 220,000 B budget or leaks reserved bytes.
#[test]
fn optional_byte_length_cache_evicts_and_falls_back_under_output_pressure() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let n = 10_000_usize;
    let vals: Vec<String> = (0..n).map(|i| format!("v{i}")).collect();
    let source = VarBinViewArray::from_iter_str(vals.iter().map(String::as_str)).into_array();

    // 220,000 B budget: 160,000 B source retention + 40,000 B cached lengths fit
    // (~200,000 B), leaving insufficient headroom for the 40,000 B Int32 output.
    // Evicting the optional cache allows the direct 40,000 B Int32 path to succeed.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(220_000));
    let registry = SharedDictEvalRegistry::new(&pool);
    let mut cache = DictEvalCache::default();
    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let input_field = Arc::new(arrow::datatypes::Field::new("s", DataType::Utf8View, false));
    let output_field = Arc::new(arrow::datatypes::Field::new("len", DataType::Int32, false));
    let spec = ComputedColSpec {
        expr: Arc::new(Column::new("s", 0)),
        input_proj_cols: vec![0],
        input_schema: single_col_schema(input_field.as_ref()),
        output_field,
        is_group_key: false,
        maps_null_to_non_null: false,
        native_kernel: Some(NativeKernel::ByteLength),
    };
    let env = DictEvalEnv {
        shared_eval: &registry,
        shared_dicts: None,
        session: &session,
    };
    let mut eval_res = registry.new_eval_scratch_reservation();
    let result = try_eval_on_dict_values(&source, &spec, &mut cache, &env, &mut eval_res, &mut ctx)
        .expect("evicting optional length cache must let direct Int32 output succeed")
        .expect("direct Int32 output must be produced");
    assert_eq!(
        registry.byte_length_cache_count(),
        0,
        "optional byte-length cache must be evicted after output admission pressure"
    );
    let CachedEvalResult::Values { values, .. } = result else {
        panic!("expected Values");
    };
    let prim = values.execute::<PrimitiveArray>(&mut ctx).expect("prim");
    let slice = prim.as_slice::<i32>();
    assert_eq!(slice.len(), n);
    assert_eq!(slice[0], 2);
    assert_eq!(slice[9999], 5);
    drop(eval_res);
    drop(cache);
    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies continuous allocation coverage for generic dictionary evaluation:
/// 1. Cached constant expansion pre-admits `scalar.to_array_of_size(len)` before
///    allocating instead of relying on a fixed 64-byte scalar charge.
/// 2. Expanding variable-width generic expressions admit their projected output
///    size before evaluating the full dictionary.
/// 3. Returned dictionary columns remain bound to `Arc<ChargedDictResult>` so
///    memory stays charged after registry and worker cache drop until the
///    returned column itself is released.
///
/// # Panics
///
/// Panics if any admission check fails or reserved bytes leak after release.
#[test]
fn constant_expansion_expanding_expr_and_returned_column_lifetime_admission() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::physical_expr::ScalarFunctionExpr;
    use datafusion::physical_expr::expressions::Literal;
    use vortex::mask::Mask;

    #[derive(Debug)]
    struct CountingExpr(
        Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        Arc<std::sync::atomic::AtomicUsize>,
    );
    impl PartialEq for CountingExpr {
        fn eq(&self, other: &Self) -> bool {
            self.0.eq(&other.0)
        }
    }
    impl Eq for CountingExpr {}
    impl std::hash::Hash for CountingExpr {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            self.0.hash(state);
        }
    }
    impl std::fmt::Display for CountingExpr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.0.fmt(f)
        }
    }
    impl datafusion::physical_expr::PhysicalExpr for CountingExpr {
        fn fmt_sql(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.0.fmt_sql(f)
        }
        fn data_type(&self, s: &arrow::datatypes::Schema) -> DataFusionResult<DataType> {
            self.0.data_type(s)
        }
        fn nullable(&self, s: &arrow::datatypes::Schema) -> DataFusionResult<bool> {
            self.0.nullable(s)
        }
        fn evaluate(&self, b: &RecordBatch) -> DataFusionResult<ColumnarValue> {
            self.1
                .fetch_add(b.num_rows(), std::sync::atomic::Ordering::Relaxed);
            self.0.evaluate(b)
        }
        fn children(&self) -> Vec<&Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
            vec![&self.0]
        }
        fn with_new_children(
            self: Arc<Self>,
            c: Vec<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
        ) -> DataFusionResult<Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
            Ok(Arc::new(Self(Arc::clone(&c[0]), Arc::clone(&self.1))))
        }
    }

    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();

    // 1. Constant scalar expansion admission before `to_array_of_size(len)`.
    let const_text = "x".repeat(64);
    let n_rows = 1_000_usize;
    let values = VarBinViewArray::from_iter_str(["a", "b"]).into_array();
    let codes = PrimitiveArray::from_iter((0..n_rows).map(|i| u32::try_from(i % 2).unwrap()));
    let const_spec = ComputedColSpec {
        expr: Arc::new(Literal::new(ScalarValue::Utf8(Some(const_text.clone())))),
        input_proj_cols: vec![0],
        input_schema: single_col_schema(&arrow::datatypes::Field::new(
            "s",
            DataType::Utf8View,
            false,
        )),
        output_field: Arc::new(arrow::datatypes::Field::new("c", DataType::Utf8, false)),
        is_group_key: false,
        maps_null_to_non_null: false,
        native_kernel: None,
    };

    // Tight pool (4 KiB): fits the 64 B cached scalar, refuses 68 KB expanded output.
    let tight_const_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4_096));
    let tight_const_reg = SharedDictEvalRegistry::new(&tight_const_pool);
    let mut tight_const_cache = DictEvalCache::default();
    let mut tight_seg = DecodedSegment {
        len: n_rows,
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(codes.clone()),
            codes_validity: Mask::new_true(n_rows),
            values: values.clone(),
            compacted: None,
            offset: 0,
            len: n_rows,
        }],
    };
    let mut tight_ctx = DictEvalCtx {
        cache: &mut tight_const_cache,
        shared_eval: &tight_const_reg,
        shared_dicts: None,
        session: &session,
        ctx: &mut ctx,
    };
    let err = materialize_computed_cols(
        &mut tight_seg,
        std::slice::from_ref(&const_spec),
        &mut tight_ctx,
    )
    .expect_err("constant expansion must refuse when expanded array exceeds pool");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    drop(tight_seg);
    drop(tight_const_cache);
    drop(tight_const_reg);
    assert_eq!(tight_const_pool.reserved(), 0);

    // 2. Bounded chunked admission for conditional expanding variable-width expression:
    //    `CASE WHEN s = 'k000' THEN 'x' ELSE concat(s, <128B>) END` returns 1B on entry 0
    //    and 132B on entries 1..1000 (~136 KiB total). Bounded chunks must refuse BEFORE
    //    evaluating or allocating the full dictionary output.
    let n_dict = 1_000_usize;
    let short_vals: Vec<String> = (0..n_dict).map(|i| format!("k{i:03}")).collect();
    let short_source =
        VarBinViewArray::from_iter_str(short_vals.iter().map(String::as_str)).into_array();
    let concat_udf = datafusion::functions::string::concat();
    let input_field = Arc::new(arrow::datatypes::Field::new("s", DataType::Utf8, false));
    let output_field = Arc::new(arrow::datatypes::Field::new("out", DataType::Utf8, false));
    let mk_concat = |args: Vec<Arc<dyn PhysicalExpr>>| -> Arc<dyn PhysicalExpr> {
        Arc::new(ScalarFunctionExpr::new(
            "concat",
            Arc::clone(&concat_udf),
            args,
            Arc::clone(&output_field),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ))
    };
    let mk_pad_concat = |pad: String| {
        mk_concat(vec![
            Arc::new(Column::new("s", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(pad)))),
        ])
    };
    let is_first: Arc<dyn PhysicalExpr> =
        Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
            Arc::new(Column::new("s", 0)),
            datafusion::logical_expr::Operator::Eq,
            Arc::new(Literal::new(ScalarValue::Utf8(Some("k000".to_owned())))),
        ));
    let case_expr: Arc<dyn PhysicalExpr> = Arc::new(
        datafusion::physical_expr::expressions::CaseExpr::try_new(
            None,
            vec![(
                is_first,
                Arc::new(Literal::new(ScalarValue::Utf8(Some("x".to_owned())))) as _,
            )],
            Some(mk_pad_concat("S".repeat(128))),
        )
        .expect("build conditional expanding expr"),
    );
    let evaluated_rows = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let expand_spec = ComputedColSpec {
        expr: Arc::new(CountingExpr(case_expr, Arc::clone(&evaluated_rows))),
        input_proj_cols: vec![0],
        input_schema: single_col_schema(input_field.as_ref()),
        output_field: Arc::clone(&output_field),
        is_group_key: false,
        maps_null_to_non_null: false,
        native_kernel: None,
    };

    // Budget (48 KiB) fits decoded input (~8 KiB) + early chunks, refusing before full output.
    let tight_expand_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(48 * 1024));
    let tight_expand_reg = SharedDictEvalRegistry::new(&tight_expand_pool);
    let mut tight_expand_cache = DictEvalCache::default();
    let tight_env = DictEvalEnv {
        shared_eval: &tight_expand_reg,
        shared_dicts: None,
        session: &session,
    };
    let mut expand_res = tight_expand_reg.new_eval_scratch_reservation();
    let res = try_eval_on_dict_values(
        &short_source,
        &expand_spec,
        &mut tight_expand_cache,
        &tight_env,
        &mut expand_res,
        &mut ctx,
    );
    assert!(matches!(res, Err(DataFusionError::ResourcesExhausted(_))));
    let rows_evaled = evaluated_rows.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        rows_evaled > 0 && rows_evaled < n_dict / 2,
        "chunked admission must halt before full eval, evaluated {rows_evaled}/{n_dict}"
    );
    // Single-entry literal concat (1 MiB) and 16x repeated-column concat (64 KiB -> 1 MiB,
    // zero literal bytes) must both be refused BEFORE `expr.evaluate()` (`evaluated_rows == 0`).
    for (pool_cap, src, expr) in [
        (
            48 * 1024,
            VarBinViewArray::from_iter_str(["a"]).into_array(),
            mk_pad_concat("Z".repeat(1 << 20)),
        ),
        (
            256 * 1024,
            VarBinViewArray::from_iter_str(["A".repeat(64 * 1024)]).into_array(),
            mk_concat(vec![Arc::new(Column::new("s", 0)) as _; 16]),
        ),
    ] {
        evaluated_rows.store(0, std::sync::atomic::Ordering::Relaxed);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_cap));
        let (reg, mut cache) = (SharedDictEvalRegistry::new(&pool), DictEvalCache::default());
        let env = DictEvalEnv {
            shared_eval: &reg,
            shared_dicts: None,
            session: &session,
        };
        let mut res_guard = reg.new_eval_scratch_reservation();
        let spec = ComputedColSpec {
            expr: Arc::new(CountingExpr(expr, Arc::clone(&evaluated_rows))),
            ..expand_spec.clone()
        };
        let out = try_eval_on_dict_values(&src, &spec, &mut cache, &env, &mut res_guard, &mut ctx);
        assert!(matches!(out, Err(DataFusionError::ResourcesExhausted(_))));
        assert_eq!(evaluated_rows.load(std::sync::atomic::Ordering::Relaxed), 0);
        drop((res_guard, cache, reg));
        assert_eq!(pool.reserved(), 0);
    }
    drop((expand_res, tight_expand_cache, tight_expand_reg));
    assert_eq!(tight_expand_pool.reserved(), 0);

    // 3. Returned dictionary column keeps `Arc<ChargedDictResult>` charged until final drop.
    let ample_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let ample_reg = SharedDictEvalRegistry::new(&ample_pool);
    let mut ample_cache = DictEvalCache::default();
    let dict_codes = PrimitiveArray::from_iter((0..n_dict).map(|i| u32::try_from(i).unwrap()));
    let mut seg = DecodedSegment {
        len: n_dict,
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(dict_codes),
            codes_validity: Mask::new_true(n_dict),
            values: short_source,
            compacted: None,
            offset: 0,
            len: n_dict,
        }],
    };
    let mut ample_ctx = DictEvalCtx {
        cache: &mut ample_cache,
        shared_eval: &ample_reg,
        shared_dicts: None,
        session: &session,
        ctx: &mut ctx,
    };
    materialize_computed_cols(&mut seg, &[expand_spec], &mut ample_ctx)
        .expect("ample budget succeeds for expanding dict expression");
    assert_eq!(seg.columns.len(), 2);

    // Drop BOTH registry and worker cache while holding the returned segment.
    drop(ample_cache);
    drop(ample_reg);
    assert!(
        ample_pool.reserved() > 100_000,
        "returned VortexColumn::Dict must keep charged result alive after registry/cache drop, got {}",
        ample_pool.reserved()
    );
    drop(seg);
    assert_eq!(ample_pool.reserved(), 0);
}

const SAMPLE_WORDS: &[&str] = &[
    "",
    "a",
    "ab",
    "abc",
    "abcd",
    "b",
    "bc",
    "hello",
    "HELLO",
    "world",
    "héllo",
    "日本語",
];

/// Verifies `DictPredicateBitmap` evaluates per-code boolean predicates once per
/// non-null dictionary entry, gathers and AND-masks bitmaps with validity, and
/// never invokes the predicate on null dictionary codes.
///
/// # Panics
///
/// Panics if predicate results, mask gathering, or null-code skipping mismatch.
#[test]
fn dict_predicate_bitmap_gathers_masks_and_skips_null_codes() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4096));
    let res = MemoryConsumer::new("dict_predicate_bitmap_test").register(&pool);

    let values = VarBinViewArray::from_iter_str(SAMPLE_WORDS.iter().copied()).into_array();
    let bitmap = length::DictPredicateBitmap::try_build(&values, |b| b.len() > 3, &res, &mut ctx)
        .expect("build predicate bitmap");
    assert_eq!((bitmap.ncodes(), bitmap.evaluated_codes()), (12, 12));
    for (code, word) in SAMPLE_WORDS.iter().enumerate() {
        assert_eq!(bitmap.test(code), word.len() > 3, "mismatch at code {code}");
    }

    let codes_u16: [u16; 130] = std::array::from_fn(|row| u16::try_from((row * 7) % 12).unwrap());
    let codes_u32: [u32; 130] = std::array::from_fn(|row| u32::try_from((row * 7) % 12).unwrap());
    let codes_u64: [u64; 130] = std::array::from_fn(|row| u64::try_from((row * 7) % 12).unwrap());
    let mut valid = [u64::MAX; 3];
    valid[0] &= !0b110;
    let mut expected_out = [0u64; 3];
    for row in 0..130 {
        let (w, b) = (row / 64, row % 64);
        if ((valid[w] >> b) & 1) != 0 && SAMPLE_WORDS[(row * 7) % 12].len() > 3 {
            expected_out[w] |= 1u64 << b;
        }
    }
    let (mut out_u16, mut out_u32, mut out_u64) = ([0u64; 3], [0u64; 3], [0u64; 3]);
    bitmap.gather_mask(&codes_u16, &valid, &mut out_u16);
    bitmap.gather_mask(&codes_u32, &valid, &mut out_u32);
    bitmap.gather_mask(&codes_u64, &valid, &mut out_u64);
    assert_eq!(
        (out_u16, out_u32, out_u64),
        (expected_out, expected_out, expected_out)
    );

    let init_and = [
        (1u64 << 0) | (1u64 << 3) | (1u64 << 4),
        1u64 << 1,
        1u64 << 0,
    ];
    let expected_and = std::array::from_fn(|i| init_and[i] & expected_out[i]);
    let (mut and_u16, mut and_u32, mut and_u64) = (init_and, init_and, init_and);
    bitmap.and_mask(&codes_u16, &mut and_u16);
    bitmap.and_mask(&codes_u32, &mut and_u32);
    bitmap.and_mask(&codes_u64, &mut and_u64);
    assert_eq!(
        (and_u16, and_u32, and_u64),
        (expected_and, expected_and, expected_and)
    );
    drop(bitmap);

    // Null code 2 ("ab") must never be passed to the predicate closure.
    let nullable: [Option<&str>; 12] =
        std::array::from_fn(|i| if i == 2 { None } else { Some(SAMPLE_WORDS[i]) });
    let null_values = VarBinViewArray::from_iter_nullable_str(nullable).into_array();
    let mut saw_null_entry = false;
    let null_bitmap = length::DictPredicateBitmap::try_build(
        &null_values,
        |b| {
            if b == b"ab" {
                saw_null_entry = true;
            }
            true
        },
        &res,
        &mut ctx,
    )
    .expect("build nullable predicate bitmap");
    assert!(
        !saw_null_entry,
        "null dictionary code must never be evaluated"
    );
    assert!(!null_bitmap.test(2));
    assert_eq!(null_bitmap.evaluated_codes(), 11);
    drop(null_bitmap);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies `DictHashTable::try_build_derived` and `try_eval_derived_str_values`
/// govern allocations, hash derived views deterministically, and compute exact
/// linear distinct counts even when compaction is declined.
///
/// # Panics
///
/// Panics if derived hashes, views, distinct counts, or pool settlement mismatch.
#[test]
fn dict_hash_table_and_derived_str_eval_deduplicate_and_govern_memory() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8192));
    let res = MemoryConsumer::new("dict_hash_and_derived_test").register(&pool);
    let vbv = VarBinViewArray::from_iter_str(SAMPLE_WORDS.iter().copied());

    let lower_tbl = length::DictHashTable::try_build_derived(
        &vbv,
        |src, out| out.extend(src.iter().map(u8::to_ascii_lowercase)),
        &res,
        &mut ctx,
    )
    .expect("build lower hash table");
    assert_eq!(lower_tbl.evaluated_codes(), 12);
    assert_eq!(lower_tbl.hashes()[7], lower_tbl.hashes()[8]); // "hello" == "HELLO"
    assert_ne!(lower_tbl.hashes()[1], lower_tbl.hashes()[5]); // "a" != "b"
    let mut gathered = [0u64; 2];
    lower_tbl.gather(&[1, 5], &mut gathered);
    assert_eq!(gathered, [lower_tbl.hashes()[1], lower_tbl.hashes()[5]]);
    drop(lower_tbl);

    let eval = compact::try_eval_derived_str_values(
        &vbv,
        |b, out| {
            if b.len() % 2 == 0 {
                for &byte in b {
                    out.push(byte.to_ascii_uppercase())?;
                }
            } else if !b.is_empty() {
                out.push(b[0])?;
            }
            Ok(())
        },
        &res,
        &mut ctx,
    )
    .expect("eval derived strings");
    assert_eq!(eval.evaluated_codes, 12);
    assert_eq!(eval.distinct_count, 11);
    let out_vbv = if let Some(ref c) = eval.compacted {
        c.unique_values
            .clone()
            .execute::<VarBinViewArray>(&mut ctx)
            .expect("execute compacted unique values")
    } else {
        eval.values
            .clone()
            .execute::<VarBinViewArray>(&mut ctx)
            .expect("execute derived values")
    };
    let view_at = |code: usize| -> Vec<u8> {
        let idx = eval
            .compacted
            .as_ref()
            .map_or(code, |c| c.remap[code] as usize);
        out_vbv.bytes_at(idx).as_slice().to_vec()
    };
    assert_eq!(view_at(4), b"ABCD");
    assert_eq!(view_at(3), b"a");
    assert_eq!(view_at(0), b"");
    for (code, word) in SAMPLE_WORDS.iter().enumerate() {
        let mut expected = Vec::new();
        let b = word.as_bytes();
        if b.len() % 2 == 0 {
            expected.extend(b.iter().map(u8::to_ascii_uppercase));
        } else if !b.is_empty() {
            expected.push(b[0]);
        }
        assert_eq!(view_at(code), expected, "derived view mismatch at {code}");
    }
    let mut gathered_i64 = [-1i64; 4];
    length::gather_i64_with_validity(
        &[0, 1, 2, 3, 4, 5, 6, 5, 5, 5, 6, 9],
        &[3, 0, 11, 7],
        0b1011,
        &mut gathered_i64,
    );
    assert_eq!(gathered_i64, [3, 0, -1, 5]);
    drop(out_vbv);
    drop(eval);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies `eval_native_prefix_delim_varbinview_codes` handles both sparse
/// subsets and out-of-order code access without cross-contaminating prefix
/// memoization across an intervening unmatched URL.
///
/// # Panics
///
/// Panics if unvisited codes are not `COMPACT_NULL_ID`, out-of-order hosts
/// cross-contaminate, or memory leaks.
#[test]
fn sparse_and_out_of_order_prefix_delim_codes_never_cross_contaminate() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let urls = [
        Some("https://example.com/1"),
        Some("https://www.example.com/2"),
        None,
        Some("https://shop.example.org/item"),
        Some("https://a.example/x"),
        Some("ftp://b/y"),
        Some("https://a.example/z"),
    ];
    let vbv = VarBinViewArray::from_iter_nullable_str(urls);
    let pat = PrefixDelimPattern { strip_www: true };
    let field = arrow::datatypes::Field::new("host", DataType::Utf8View, true);
    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut res = MemoryConsumer::new("sparse_ooo_prefix_delim").register(&pool);

    // Sparse out-of-order subset: visit [6, 5, 4, 2, 0] only; codes 1 and 3 unvisited.
    let visit = [6u32, 5, 4, 2, 0];
    let (result, evaluated) = compact::eval_native_prefix_delim_varbinview_codes(
        &vbv, &visit, pat, &field, &mut res, &mut ctx,
    )
    .expect("sparse out-of-order eval succeeds");
    assert_eq!(evaluated, 4, "null code 2 must not be counted as evaluated");
    let CachedEvalResult::Values {
        compacted: Some(compacted),
        ..
    } = result
    else {
        panic!("expected compacted result");
    };
    let uvbv = compacted
        .unique_values
        .clone()
        .execute::<VarBinViewArray>(&mut ctx)
        .expect("unique values");
    assert_eq!(compacted.remap[1], COMPACT_NULL_ID);
    assert_eq!(compacted.remap[2], COMPACT_NULL_ID);
    assert_eq!(compacted.remap[3], COMPACT_NULL_ID);
    assert_eq!(compacted.remap[4], compacted.remap[6]);
    assert_ne!(compacted.remap[4], compacted.remap[5]);
    assert_eq!(
        uvbv.bytes_at(compacted.remap[4] as usize).as_slice(),
        b"a.example"
    );
    assert_eq!(
        uvbv.bytes_at(compacted.remap[5] as usize).as_slice(),
        b"ftp://b/y"
    );
    assert_eq!(
        uvbv.bytes_at(compacted.remap[0] as usize).as_slice(),
        b"example.com"
    );
    drop(uvbv);
    drop(compacted);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}
