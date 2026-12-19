use vortex::array::VortexSessionExecute as _;

use super::*;

/// Verifies tight-pool fallback to plain descriptors on flat, prior-charged,
/// and OnPair-compressed inputs without leaking any memory reservation.
fn assert_tight_pool_compaction_fallback(
    field: &arrow::datatypes::Field,
    pattern: PrefixDelimPattern,
    ctx: &mut ExecutionCtx,
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    // Plain descriptors fit exactly. Both compaction attempts can start,
    // but the growing hash table cannot fit alongside their scratch buffers.
    let distinct: Vec<_> = (0..100).map(|i| format!("k{i}")).collect();
    let rows: Vec<_> = distinct.iter().map(String::as_str).collect();
    let flat = make_flat_dict_array(&rows, false);
    let retained = crate::storage::file_cache::extract_retained_flat_dict(&flat).expect("flat");
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1_600));
    let mut charge = MemoryConsumer::new("optional").register(&tight);
    let result = eval_native_prefix_delim_flat(retained.flat(), pattern, field, true, &mut charge)
        .expect("plain descriptors fit after compaction refusal");
    let CachedEvalResult::Values {
        values,
        compacted: None,
    } = result
    else {
        panic!("expected uncompressed fallback");
    };
    let views = values.execute::<VarBinViewArray>(ctx).expect("views");
    for (i, key) in rows.iter().enumerate() {
        assert_eq!(varbinview_bytes_at(&views, i), key.as_bytes());
    }
    assert_eq!(charge.size(), 1_600);
    drop(views);
    drop(charge);
    let charge = MemoryConsumer::new("generic").register(&tight);
    assert!(
        try_compact_str_values(&flat, ctx, &charge)
            .expect("optional")
            .is_none()
    );
    assert_eq!(tight.reserved(), 0);

    // An unrelated live allocation leaves too little for the initial table.
    // The generic path must keep the existing plain values and prior charge.
    charge.try_grow(750).expect("prior allocation");
    let repeated = make_flat_dict_array(&["x"; 100], false);
    assert!(
        try_compact_str_values(&repeated, ctx, &charge)
            .expect("initial refusal")
            .is_none()
    );
    assert_eq!(tight.reserved(), 750);
    drop(charge);
    assert_eq!(tight.reserved(), 0);

    // Compressed inputs also need one short token buffer during plain decoding.
    let input = VarBinViewArray::from_iter_str(rows.iter().copied()).into_array();
    let encoded = vortex_onpair::onpair_compress(&input, vortex_onpair::Config::default(), ctx)
        .expect("compress");
    let view = CompressedOnPairDict::try_new(&encoded, ctx)
        .expect("decode")
        .expect("compressed");
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1_608));
    let mut charge = MemoryConsumer::new("compressed").register(&tight);
    let (result, _, _) = eval_native_prefix_delim_inner(&view, pattern, field, true, &mut charge)
        .expect("plain compressed extraction fits");
    let CachedEvalResult::Values {
        values,
        compacted: None,
    } = result
    else {
        panic!("expected plain extraction");
    };
    let views = values.execute::<VarBinViewArray>(ctx).expect("views");
    for (i, key) in rows.iter().enumerate() {
        assert_eq!(varbinview_bytes_at(&views, i), key.as_bytes());
    }
    assert_eq!(charge.size(), 1_600);
    drop(views);
    drop(charge);
    assert_eq!(tight.reserved(), 0);
}

/// Verifies byte-cost compaction parity across flat, compressed, and generic
/// paths and cancellation cleanup for one `suffix` cardinality regime.
fn assert_compaction_byte_cost_decision(
    pool: &Arc<dyn MemoryPool>,
    field: &arrow::datatypes::Field,
    pattern: PrefixDelimPattern,
    suffix: &str,
    ctx: &mut ExecutionCtx,
) {
    let keys: Vec<_> = (0..60_000).map(|i| format!("k{i}{suffix}")).collect();
    let rows: Vec<_> = keys
        .iter()
        .map(String::as_str)
        .cycle()
        .take(100_000)
        .collect();
    let flat = make_flat_dict_array(&rows, false);
    let vbv = VarBinViewArray::from_iter_str(rows.iter().copied()).into_array();
    let encoded = vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), ctx)
        .expect("compress");
    let view = CompressedOnPairDict::try_new(&encoded, ctx)
        .expect("decode")
        .expect("compressed");
    let mut res = MemoryConsumer::new("compact").register(pool);
    let retained = crate::storage::file_cache::extract_retained_flat_dict(&flat).expect("flat");
    let fused = eval_native_prefix_delim_flat(retained.flat(), pattern, field, true, &mut res)
        .expect("flat extraction");
    let (compressed, _, _) = eval_native_prefix_delim_inner(&view, pattern, field, true, &mut res)
        .expect("compressed extraction");
    let compact = |result| match result {
        CachedEvalResult::Values { compacted, .. } => compacted,
        CachedEvalResult::Constant(_) => panic!("expected dictionary"),
    };
    for result in [
        compact(fused),
        compact(compressed),
        try_compact_str_values(&flat, ctx, &res).expect("flat remap"),
        try_compact_str_values(&vbv, ctx, &res).expect("view remap"),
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
    let registry = SharedDictEvalRegistry::new(pool).with_cancellation(token.clone());
    let cancelled = registry.get_or_eval(&flat, 0, |charge| {
        let compacted = try_compact_str_values(&flat, ctx, charge)?;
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

    assert_tight_pool_compaction_fallback(&field, pattern, &mut ctx);
    for suffix in ["", ".long.example.org"] {
        assert_compaction_byte_cost_decision(&pool, &field, pattern, suffix, &mut ctx);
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
/// `(input, expected_strip_www, expected_no_strip_www)` cases for OnPair
/// prefix-delimited extraction parity tests.
const PREFIX_DELIM_ONPAIR_CASES: &[(&str, &str, &str)] = &[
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

#[test]
fn token_meta_extract_prefix_delim_row_parity_and_edge_cases() {
    let session = VortexSession::empty();
    vortex_onpair::initialize(&session);
    let mut ctx = session.create_execution_ctx();

    // Repeat corpus enough times so OnPair builds multi-byte tokens covering
    // both State 0 (scheme) and State 1 (host/tail) token boundaries.
    let mut inputs: Vec<String> = PREFIX_DELIM_ONPAIR_CASES
        .iter()
        .map(|&(inp, _, _)| inp.to_owned())
        .collect();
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
        for (row, &(_, exp_strip, exp_no_strip)) in PREFIX_DELIM_ONPAIR_CASES.iter().enumerate() {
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

/// Edge-case `(input, expected_strip_www, expected_no_strip_www)` rows for
/// `FlatDict` and `VarBinViewArray` URL-host extraction parity tests.
const PREFIX_DELIM_FLAT_EDGE_CASES: &[(&str, &str, &str)] = &[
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

/// Verifies compacted and uncompacted `FlatDict` host extraction across
/// `strip_www` settings and the pure newline-free fast path.
fn assert_flat_dict_prefix_delim_parity(
    owned: &[(String, String, String)],
    output_field: &arrow::datatypes::Field,
    reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) {
    let refs: Vec<&str> = owned.iter().map(|(u, _, _)| u.as_str()).collect();
    let flat_arr = make_flat_dict_array(&refs, true);
    let retained = crate::storage::file_cache::extract_retained_flat_dict(&flat_arr)
        .expect("FlatDict extracts cleanly");

    for strip_www in [true, false] {
        for compact in [false, true] {
            let res = eval_native_prefix_delim_flat(
                retained.flat(),
                PrefixDelimPattern { strip_www },
                output_field,
                compact,
                reservation,
            )
            .expect("flat prefix delim eval");
            let CachedEvalResult::Values { values, compacted } = res else {
                panic!("expected Values result");
            };
            if compact {
                let comp = compacted.expect("low-cardinality sorted FlatDict must compact");
                let unique_vbv = comp
                    .unique_values
                    .execute::<VarBinViewArray>(ctx)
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
                    .execute::<VarBinViewArray>(ctx)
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

    // Pure newline-free FlatDict exercises the zero-tail-scan path.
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
        output_field,
        true,
        reservation,
    )
    .expect("no-nl eval")
    else {
        panic!("expected compacted result for no-nl FlatDict");
    };
    let unique_vbv = comp
        .unique_values
        .execute::<VarBinViewArray>(ctx)
        .expect("unique vbv");
    for (row, (_, expected)) in no_nl_owned.iter().enumerate() {
        assert_eq!(
            varbinview_bytes_at(&unique_vbv, comp.remap[row] as usize),
            expected.as_bytes(),
            "no-nl FlatDict mismatch at row {row}"
        );
    }
}

/// Verifies nullable `VarBinViewArray` host extraction with interleaved nulls
/// across both compacted and uncompacted evaluation paths.
fn assert_nullable_varbinview_prefix_delim_parity(
    owned: &[(String, String, String)],
    output_field: &arrow::datatypes::Field,
    reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) {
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
            output_field,
            compact,
            reservation,
            ctx,
        )
        .expect("VarBinView eval");
        let CachedEvalResult::Values { values, compacted } = res else {
            panic!("expected Values result");
        };
        if compact {
            let comp = compacted.expect("nullable VarBinView must compact");
            let unique_vbv = comp
                .unique_values
                .execute::<VarBinViewArray>(ctx)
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
            let out_vbv = values.execute::<VarBinViewArray>(ctx).expect("out vbv");
            let mask = out_vbv
                .validity()
                .expect("validity")
                .execute_mask(out_vbv.len(), ctx)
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

    // Build sorted entries so both compacted and uncompacted prefix-memoized
    // paths are exercised on FlatDict.
    let mut owned: Vec<(String, String, String)> = PREFIX_DELIM_FLAT_EDGE_CASES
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

    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
    let mut reservation =
        MemoryConsumer::new("VortexAggregateExec[prefix_delim_flat_test]").register(&pool);

    assert_flat_dict_prefix_delim_parity(&owned, &output_field, &mut reservation, &mut ctx);
    assert_nullable_varbinview_prefix_delim_parity(
        &owned,
        &output_field,
        &mut reservation,
        &mut ctx,
    );
}

/// Verifies `detect_native_kernel` recognizes SQL `character_length` / `char_length` / `length`.
fn assert_char_length_kernel_detection() {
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
}

/// Verifies multi-byte UTF-8 character lengths on `FlatDict` and compressed `OnPair`.
fn assert_multibyte_char_lengths_across_encodings(
    shared_eval: &SharedDictEvalRegistry,
    reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) {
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

    let utf8_flat = make_flat_dict_array(&utf8_inputs, false);
    let flat_out =
        try_eval_native_char_length(&utf8_flat, &DataType::Int32, shared_eval, reservation, ctx)
            .expect("utf8 flat char_length")
            .expect("handled natively");
    let flat_prim = flat_out
        .execute::<PrimitiveArray>(ctx)
        .expect("PrimitiveArray");
    assert_eq!(flat_prim.as_slice::<i32>(), expected_utf8.as_slice());

    let mut onpair_corpus: Vec<&str> = utf8_inputs.to_vec();
    for _ in 0..32 {
        onpair_corpus.extend_from_slice(&utf8_inputs);
    }
    let onpair_src = VarBinViewArray::from_iter_str(onpair_corpus.iter().copied()).into_array();
    let onpair_arr =
        vortex_onpair::onpair_compress(&onpair_src, vortex_onpair::Config::default(), ctx)
            .expect("onpair compress");
    let onpair_out =
        try_eval_native_char_length(&onpair_arr, &DataType::Int32, shared_eval, reservation, ctx)
            .expect("onpair char_length")
            .expect("handled natively");
    let onpair_prim = onpair_out
        .execute::<PrimitiveArray>(ctx)
        .expect("PrimitiveArray");
    assert_eq!(
        &onpair_prim.as_slice::<i32>()[..utf8_inputs.len()],
        expected_utf8.as_slice()
    );
}

/// Verifies nullable `VarBinViewArray` `Int64` UTF-8 character lengths.
fn assert_nullable_vbv_char_lengths(
    shared_eval: &SharedDictEvalRegistry,
    reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) {
    let nullable_inputs = [
        Some("café"),
        None,
        Some("日本語"),
        Some(""),
        Some("🚀🎉"),
        None,
    ];
    let vbv_arr = VarBinViewArray::from_iter_nullable_str(nullable_inputs).into_array();
    let vbv_out =
        try_eval_native_char_length(&vbv_arr, &DataType::Int64, shared_eval, reservation, ctx)
            .expect("vbv char_length")
            .expect("handled natively");
    let vbv_prim = vbv_out
        .execute::<PrimitiveArray>(ctx)
        .expect("PrimitiveArray");
    let vbv_mask = vbv_prim
        .validity()
        .expect("validity")
        .execute_mask(vbv_prim.len(), ctx)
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

    assert_char_length_kernel_detection();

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

    assert_multibyte_char_lengths_across_encodings(&shared_eval, &mut reservation, &mut ctx);
    assert_nullable_vbv_char_lengths(&shared_eval, &mut reservation, &mut ctx);
}

/// Asserts native `CharLength` fails with `ResourcesExhausted` under a tight
/// pool and leaves zero reserved bytes.
fn assert_tight_pool_rejects_char_length(
    tight_registry: &SharedDictEvalRegistry,
    tight_pool: &Arc<dyn MemoryPool>,
    values: &VortexArrayRef,
    label: &str,
    ctx: &mut ExecutionCtx,
) {
    let err = tight_registry
        .get_or_eval(values, 1, |res| {
            try_eval_native_char_length(values, &DataType::Int32, tight_registry, res, ctx).map(
                |o| {
                    o.map(|values| CachedEvalResult::Values {
                        values,
                        compacted: None,
                    })
                },
            )
        })
        .err()
        .unwrap_or_else(|| panic!("tight pool must reject {label} CharLength"));
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted for {label}, got {err:?}"
    );
    assert_eq!(tight_pool.reserved(), 0);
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
    assert!(matches!(err_flat, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_pool.reserved(), 0);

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
    assert!(matches!(err_vbv, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_pool.reserved(), 0);

    assert_tight_pool_rejects_char_length(
        &tight_registry,
        &tight_pool,
        &flat_arr,
        "FlatDict",
        &mut ctx,
    );
    assert_tight_pool_rejects_char_length(
        &tight_registry,
        &tight_pool,
        &vbv_vortex,
        "VarBinView",
        &mut ctx,
    );
    assert_eq!(tight_registry.entry_count(), 0);
    assert_eq!(tight_registry.reserved_bytes(), 0);
}

/// Verifies nullable Vortex `VarBinViewArray` native `octet_length` and `bit_length`.
fn assert_varbinview_octet_and_bit_length(
    nullable_inputs: &[Option<&str>],
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) {
    let vbv_arr =
        VarBinViewArray::from_iter_nullable_str(nullable_inputs.iter().copied()).into_array();
    let mut res_vbv = MemoryConsumer::new("vbv_octet_len").register(pool);
    let vbv_out = try_eval_native_byte_length(
        &vbv_arr,
        NativeKernel::ByteLength,
        &DataType::Int32,
        &mut res_vbv,
        ctx,
    )
    .expect("VarBinView octet_length eval")
    .expect("VarBinView octet_length must return Some");
    let vbv_prim = vbv_out
        .execute::<PrimitiveArray>(ctx)
        .expect("VarBinView output primitive");
    let vbv_mask = vbv_prim
        .validity()
        .expect("validity")
        .execute_mask(nullable_inputs.len(), ctx)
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

    let mut res_bits = MemoryConsumer::new("vbv_bit_len").register(pool);
    let bits_out = try_eval_native_byte_length(
        &vbv_arr,
        NativeKernel::BitLength,
        &DataType::Int64,
        &mut res_bits,
        ctx,
    )
    .expect("VarBinView bit_length eval")
    .expect("VarBinView bit_length must return Some");
    let bits_prim = bits_out
        .execute::<PrimitiveArray>(ctx)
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
}

/// Verifies sliced Arrow `ArrowFallback` string/binary arrays take the native
/// `VortexColumn::Primitive` `octet_length` fast path.
fn assert_arrow_fallback_octet_length(
    nullable_inputs: &[Option<&str>],
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) {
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
            pool,
            ctx,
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
        assert_eq!((offset, len), (0, slice_len));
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
}

/// Verifies non-dict `VortexColumn::OnPair` native `byte_length` and tight-pool
/// admission rejection across both `ArrowFallback` and `OnPair`.
fn assert_onpair_and_tight_pool_octet_length(
    flat_inputs: &[&str],
    nullable_inputs: &[Option<&str>],
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) {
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
        vortex_onpair::onpair_compress(&onpair_vbv, vortex_onpair::Config::default(), ctx)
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
        pool,
        ctx,
    )
    .expect("onpair byte_length")
    .expect("onpair byte_length must return Some");
    assert_eq!(onpair_res.size(), 10 * size_of::<i32>());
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
    assert_eq!((offset, len), (0, 10));
    assert!(validity.all_true());
    for i in 0..10 {
        assert_eq!(
            prim.as_slice::<i32>()[i],
            i32::try_from(onpair_rows[2 + i].len()).expect("fits i32"),
            "OnPair octet_length mismatch at row {i}"
        );
    }
    drop(onpair_res);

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
        ctx,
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
        ctx,
    )
    .err()
    .expect("tight pool must reject OnPair length");
    assert!(matches!(err_onpair, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_pool.reserved(), 0);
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

    let nullable_inputs: &[Option<&str>] = &[
        Some(""),
        None,
        Some("hello"),
        Some("caf\u{00e9}"),
        None,
        Some("\u{1f680}\u{4e2d}\u{6587}"),
        Some("https://example.org/over-twelve-bytes-view-payload"),
    ];
    assert_varbinview_octet_and_bit_length(nullable_inputs, &pool, &mut ctx);
    assert_arrow_fallback_octet_length(nullable_inputs, &pool, &mut ctx);
    assert_onpair_and_tight_pool_octet_length(&flat_inputs, nullable_inputs, &pool, &mut ctx);
    assert_eq!(pool.reserved(), 0);
}

mod registry_and_cache;

/// Verifies shared dictionary evaluation registry waiter wakes on cancellation.
#[test]
fn shared_dict_eval_registry_waiter_wakes_on_cancellation() {
    registry_and_cache::run_shared_dict_eval_registry_waiter_wakes_on_cancellation();
}

/// Verifies registry and worker admit lookup storage until retirement.
#[test]
fn registry_and_worker_admit_lookup_storage_until_retirement() {
    registry_and_cache::run_registry_and_worker_admit_lookup_storage_until_retirement();
}

/// Verifies byte-governed morsel limit and dict-eval registry refusal.
#[test]
fn byte_governed_morsel_limit_and_dict_eval_contract_registry_refusal() {
    registry_and_cache::run_byte_governed_morsel_limit_and_dict_eval_contract_registry_refusal();
}

/// Verifies shared registry rejects same-thread reentrant claim without deadlock.
#[test]
fn shared_registry_rejects_same_thread_reentrant_claim_without_deadlock() {
    registry_and_cache::run_shared_registry_rejects_same_thread_reentrant_claim_without_deadlock();
}

/// Verifies shared registry waiter cancellation and subsequent publish.
#[test]
fn shared_registry_waiter_cancellation_and_subsequent_publish() {
    registry_and_cache::run_shared_registry_waiter_cancellation_and_subsequent_publish();
}

/// Verifies cache map inline single entry and budget reset.
#[test]
fn cache_map_inline_single_entry_and_budget_reset() {
    registry_and_cache::run_cache_map_inline_single_entry_and_budget_reset();
}

/// Verifies prefix-delim builder admits 4 KiB backing buffer before allocation.
#[test]
fn prefix_delim_builder_admits_4kib_backing_buffer_before_allocation() {
    registry_and_cache::run_prefix_delim_builder_admits_4kib_backing_buffer_before_allocation();
}

/// Verifies optional byte-length cache refusal falls back to direct path.
#[test]
fn optional_byte_length_cache_refusal_falls_back_to_direct_path() {
    registry_and_cache::run_optional_byte_length_cache_refusal_falls_back_to_direct_path();
}

/// Verifies concurrent native length builds deduplicate via single-flight.
#[test]
fn concurrent_native_length_builds_deduplicate_via_single_flight() {
    registry_and_cache::run_concurrent_native_length_builds_deduplicate_via_single_flight();
}

/// Verifies returned cached array alias retains reservation after registry drop.
#[test]
fn returned_cached_array_alias_retains_reservation_after_registry_drop() {
    registry_and_cache::run_returned_cached_array_alias_retains_reservation_after_registry_drop();
}

/// Verifies VarBinView builder admits final-flush completed vector growth.
#[test]
fn varbinview_builder_admits_final_flush_completed_vec_growth() {
    registry_and_cache::run_varbinview_builder_admits_final_flush_completed_vec_growth();
}

/// Verifies optional byte-length cache evicts and falls back under output pressure.
#[test]
fn optional_byte_length_cache_evicts_and_falls_back_under_output_pressure() {
    registry_and_cache::run_optional_byte_length_cache_evicts_and_falls_back_under_output_pressure(
    );
}

/// Verifies constant expansion, expanding expressions, and returned-column lifetime admission.
#[test]
fn constant_expansion_expanding_expr_and_returned_column_lifetime_admission() {
    registry_and_cache::run_constant_expansion_expanding_expr_and_returned_column_lifetime_admission(
    );
}

/// Verifies dictionary predicate bitmap gathers masks and skips null codes.
#[test]
fn dict_predicate_bitmap_gathers_masks_and_skips_null_codes() {
    registry_and_cache::run_dict_predicate_bitmap_gathers_masks_and_skips_null_codes();
}

/// Verifies dict hash table and derived string evaluation deduplicate and govern memory.
#[test]
fn dict_hash_table_and_derived_str_eval_deduplicate_and_govern_memory() {
    registry_and_cache::run_dict_hash_table_and_derived_str_eval_deduplicate_and_govern_memory();
}

/// Verifies sparse and out-of-order prefix-delim codes never cross-contaminate.
#[test]
fn sparse_and_out_of_order_prefix_delim_codes_never_cross_contaminate() {
    registry_and_cache::run_sparse_and_out_of_order_prefix_delim_codes_never_cross_contaminate();
}

/// Verifies `FrontCodedFingerprintsOwner` shares real byte lengths and
/// emptiness metadata instead of reading dummy `"x"` views.
#[test]
fn front_coded_fingerprints_shares_lengths_and_emptiness() {
    use arrow::array::Int32Array;
    use arrow::datatypes::Field;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::dtype::{DType, Nullability};

    use crate::oracle::vortex_scan::{
        VortexAttemptContext, oracle_vortex_session,
        varbinview_from_front_coded_fingerprints_emptiness_for_test,
    };
    use crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry;
    use crate::storage::file_cache::DictFingerprintTable;

    let mut ctx = oracle_vortex_session().create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&pool)));
    let raw = VarBinViewArray::from_iter_bin([
        b"".as_slice(),
        [&[0_u8][..], "https://wyrd.io/café".as_bytes()]
            .concat()
            .as_slice(),
        [&[0_u8][..], b"abc"].concat().as_slice(),
    ])
    .into_array();
    let table = DictFingerprintTable {
        fingerprints: vec![[1, 1], [2, 2], [3, 3]].into_boxed_slice(),
        validity: None,
    };
    let entry = Arc::new(CachedFrontCodedFingerprintsEntry::new_for_test(table, raw));
    let wrapped = varbinview_from_front_coded_fingerprints_emptiness_for_test(
        &entry,
        DType::Utf8(Nullability::NonNullable),
        &attempt,
    )
    .expect("wrapped");
    let mut res = MemoryConsumer::new("fc_len_test").register(&pool);
    let len_arr = try_eval_native_byte_length(
        &wrapped,
        NativeKernel::ByteLength,
        &DataType::Int32,
        &mut res,
        &mut ctx,
    )
    .expect("eval")
    .expect("byte_lengths");
    let field = Field::new("len", DataType::Int32, false);
    let arrow_lens = len_arr
        .execute_arrow(Some(&field), &mut ctx)
        .expect("arrow");
    let i32s = arrow_lens
        .as_any()
        .downcast_ref::<Int32Array>()
        .expect("i32");
    assert_eq!(i32s.values(), &[0, 21, 3]);
    let shared_eval = SharedDictEvalRegistry::new(&pool);
    let shared_lens = shared_eval
        .get_or_compute_byte_lengths(&wrapped, &mut ctx)
        .expect("shared")
        .expect("some");
    assert!(Arc::ptr_eq(
        &shared_lens.lengths,
        entry.byte_lengths.as_arc()
    ));
    let codes = DictCodes::Primitive(PrimitiveArray::from_iter([0_u32, 1, 2, 0]));
    let (emp_col, emp_res) = emptiness::try_eval_native_emptiness_dict(
        (&codes, &Mask::new_true(4), &wrapped, 0, 4),
        NativeKernel::IsNonEmpty,
        &shared_eval,
        &mut ctx,
    )
    .expect("emp")
    .expect("some emp");
    let VortexColumn::ArrowFallback { array: emp_rb, .. } = emp_col else {
        panic!("expected ArrowFallback boolean column");
    };
    let bools = emp_rb
        .as_any()
        .downcast_ref::<arrow::array::BooleanArray>()
        .expect("bool arr");
    assert_eq!(
        (0..4).map(|i| bools.value(i)).collect::<Vec<_>>(),
        vec![false, true, true, false]
    );
    drop((
        emp_rb,
        emp_res,
        shared_lens,
        shared_eval,
        arrow_lens,
        res,
        wrapped,
        entry,
    ));
    assert_eq!(pool.reserved(), 0);
}

/// Opens a [`DictValueLane`] over `values` and gathers `anc.len()` rows of
/// `codes` with ancestor validity `anc`, returning the entry type, raw bits,
/// and row validity.
///
/// # Errors
///
/// Returns the gather error, e.g. a code past the dictionary.
///
/// # Panics
///
/// Panics if the lane does not open.
fn gather_dict_values(
    codes: VortexArrayRef,
    values: VortexArrayRef,
    anc: &[bool],
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<(PType, Vec<u64>, Vec<bool>)> {
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(1 << 20),
    );
    let mut window = TrackedReservation::new("dict_values", &pool);
    let lane = DictValueLane::try_open(codes, &[], &values, &mut window, ctx)
        .expect("open")
        .expect("primitive dictionary lane");
    let mut storage = PreparedLaneStorage::new(None);
    let (mut bits, mut valid) = (vec![0_u64; anc.len()], vec![true; anc.len()]);
    lane.gather_tile(0..anc.len(), anc, &mut storage, (&mut bits, &mut valid))?;
    Ok((lane.ptype(), bits, valid))
}

/// Dictionary value lanes must gather signed, unsigned, and float entries as
/// raw run-end bits, valid only where code, entry, and ancestor are valid,
/// decline non-primitive entries or float codes, and refuse a code past the
/// dictionary.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn dict_value_lane_gathers_entry_bits_and_conjoined_validity() {
    let session = crate::oracle::vortex_scan::oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let codes = || {
        PrimitiveArray::from_option_iter([Some(0_u8), Some(2), None, Some(1), Some(2)]).into_array()
    };
    let anc = [true, true, true, true, false];
    let signed = PrimitiveArray::from_option_iter([Some(-7_i32), None, Some(i32::MIN)]);
    let (ptype, bits, valid) =
        gather_dict_values(codes(), signed.into_array(), &anc, &mut ctx).expect("signed");
    assert_eq!(ptype, PType::I32);
    assert_eq!(valid, [true, true, false, false, false]);
    let sign_ext = |v: i32| i64::from(v).cast_unsigned();
    assert_eq!(bits[..2], [sign_ext(-7), sign_ext(i32::MIN)]);
    let unsigned = PrimitiveArray::from_iter([1_u64, 0, u64::MAX]).into_array();
    let (ptype, bits, valid) =
        gather_dict_values(codes(), unsigned, &anc, &mut ctx).expect("unsigned");
    assert_eq!(ptype, PType::U64);
    assert_eq!(valid, [true, true, false, true, false]);
    assert_eq!([bits[0], bits[1], bits[3]], [1, u64::MAX, 0]);
    let floats = PrimitiveArray::from_iter([1.5_f32, -0.0, f32::INFINITY]).into_array();
    let (ptype, bits, _) = gather_dict_values(codes(), floats, &anc, &mut ctx).expect("f32");
    assert_eq!(ptype, PType::F32);
    let f32_bits = |v: f32| u64::from(v.to_bits());
    assert_eq!(
        [bits[0], bits[1], bits[3]],
        [1.5, f32::INFINITY, -0.0].map(f32_bits)
    );
    let short = PrimitiveArray::from_iter([10_i64, 20]).into_array();
    let err = gather_dict_values(codes(), short, &anc, &mut ctx).expect_err("code 2 of 2");
    assert!(
        err.to_string()
            .contains("dictionary code 2 exceeds 2 entries")
    );
    let strings = VarBinViewArray::from_iter_str(["a", "b", "c"]).into_array();
    let float_codes = PrimitiveArray::from_iter([0.0_f64]).into_array();
    let ints = PrimitiveArray::from_iter([1_i64]).into_array();
    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(0));
    let mut window = TrackedReservation::new("declined", &pool);
    assert!(
        DictValueLane::try_open(codes(), &[], &strings, &mut window, &mut ctx)
            .expect("strings")
            .is_none()
    );
    assert!(
        DictValueLane::try_open(float_codes, &[], &ints, &mut window, &mut ctx)
            .expect("float codes")
            .is_none()
    );
}

/// A dictionary value lane over 65,536 non-canonical `i64` entries charges
/// their decoded values and validity to the span window before decoding
/// them: a pool one byte short refuses with nothing reserved, and an exact
/// pool holds the charge while the lane gathers and settles to zero once the
/// lane and window drop.
///
/// # Panics
///
/// Panics if an admitted open or gather fails, or if a refusal, gathered
/// entry, or pool balance differs from the expectation.
#[test]
fn dict_value_lane_admits_decoded_entries_before_decoding() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let mut ctx = crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let entries = 65_536_usize;
    let values = vortex::array::arrays::ConstantArray::new(7_i64, entries).into_array();
    let codes = || PrimitiveArray::from_iter([0_u16, 65_535]).into_array();
    let charge = entries * size_of::<i64>() + entries.div_ceil(8);
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge - 1));
    let mut window = TrackedReservation::new("tight", &tight);
    let refused = DictValueLane::try_open(codes(), &[], &values, &mut window, &mut ctx);
    assert!(matches!(
        refused,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(tight.reserved(), 0);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge));
    let mut window = TrackedReservation::new("exact", &pool);
    let lane = DictValueLane::try_open(codes(), &[], &values, &mut window, &mut ctx)
        .expect("open")
        .expect("primitive dictionary lane");
    assert_eq!(pool.reserved(), charge);
    let mut storage = PreparedLaneStorage::new_unpooled();
    let (mut bits, mut valid) = ([0_u64; 2], [false; 2]);
    lane.gather_tile(0..2, &[true; 2], &mut storage, (&mut bits, &mut valid))
        .expect("gather");
    assert_eq!((bits, valid), ([7, 7], [true, true]));
    drop((lane, window));
    assert_eq!(pool.reserved(), 0);
}

/// On an async-waiter registry, synchronous lookups run through
/// `run_awaiting_flights` on one Tokio thread await a leader parked on
/// another thread instead of blocking: an unrelated timer still fires, a
/// cancelled waiter returns while the leader stays parked, and a concurrent
/// miss reuses the leader's published entry without building.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "current_thread")]
async fn async_waiters_await_parked_leader_and_cancel_without_blocking() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let registry = Arc::new(SharedDictEvalRegistry::new(&pool).with_async_waiters());
    let source = VarBinViewArray::from_iter_str(["one", "two"]).into_array();
    let (entered, release) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let leader = {
        let (registry, source) = (Arc::clone(&registry), source.clone());
        let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
        std::thread::spawn(move || {
            registry.get_or_eval(&source, 0, |_| {
                entered.store(true, Ordering::Release);
                // Bounded so a blocking regression fails instead of hanging.
                let deadline = Instant::now() + Duration::from_secs(10);
                while !release.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::yield_now();
                }
                Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                    7,
                )))))
            })
        })
    };
    while !entered.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    let builds = AtomicUsize::new(0);
    let lookup = |cancel: CancellationToken| {
        let (registry, source, builds) = (&registry, &source, &builds);
        async move {
            let build = |_: &mut MemoryReservation| {
                builds.fetch_add(1, Ordering::Relaxed);
                Ok(None)
            };
            let op = || registry.get_or_eval_with_cancel(source, 0, Some(&cancel), build);
            registry.run_awaiting_flights(&cancel, op).await
        }
    };
    let waiter_cancel = CancellationToken::new();
    let (hit, (cancelled, parked)) = tokio::join!(lookup(CancellationToken::new()), async {
        let (cancelled, ()) = tokio::join!(lookup(waiter_cancel.clone()), async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert!(
                !release.load(Ordering::Acquire),
                "timer fires while leader parks"
            );
            waiter_cancel.cancel();
        });
        let parked = !release.load(Ordering::Acquire);
        release.store(true, Ordering::Release);
        (cancelled, parked)
    });
    assert!(
        parked,
        "the cancelled waiter returned while the leader was parked"
    );
    assert!(matches!(cancelled, Err(DataFusionError::Execution(_))));
    let published = leader.join().expect("leader thread").expect("leader");
    let published = published.expect("entry");
    assert!(Arc::ptr_eq(
        &published,
        &hit.expect("miss").expect("shared entry")
    ));
    assert_eq!(builds.load(Ordering::Relaxed), 0, "waiters never build");
    drop((published, registry));
    assert_eq!(pool.reserved(), 0);
}
