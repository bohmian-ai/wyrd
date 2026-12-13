/// Encodes raw UTF-8 or binary dictionary values into Vortex's front-coded
/// wire representation (32-entry restart blocks, single-byte `< 127` prefix
/// or `[127][decimal][0x1F]` extended prefix, prefix reset on NULLs).
fn encode_front_coded_test_bytes(
    values: &[Option<&[u8]>],
    is_binary: bool,
) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

    let mut encoded: Vec<Option<Vec<u8>>> = Vec::with_capacity(values.len());
    let mut prev: Option<&[u8]> = None;
    for (idx, val) in values.iter().enumerate() {
        let Some(cur) = val else {
            encoded.push(None);
            prev = None;
            continue;
        };
        if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            encoded.push(Some(cur.to_vec()));
        } else if let Some(p) = prev {
            let mut shared = p.iter().zip(cur.iter()).take_while(|(a, b)| a == b).count();
            if !is_binary {
                let cur_str = std::str::from_utf8(cur).expect("valid utf8 test entry");
                while shared > 0 && !cur_str.is_char_boundary(shared) {
                    shared -= 1;
                }
            }
            let mut buf = Vec::new();
            if shared < 127 {
                buf.push(u8::try_from(shared).expect("shared fits u8"));
            } else {
                buf.push(127_u8);
                buf.extend_from_slice(shared.to_string().as_bytes());
                buf.push(0x1F_u8);
            }
            buf.extend_from_slice(&cur[shared..]);
            encoded.push(Some(buf));
        } else {
            let mut buf = Vec::with_capacity(cur.len() + 1);
            buf.push(0_u8);
            buf.extend_from_slice(cur);
            encoded.push(Some(buf));
        }
        prev = Some(cur);
    }

    let all_some = values.iter().all(Option::is_some);
    if is_binary {
        if all_some {
            VarBinViewArray::from_iter_bin(encoded.iter().map(|b| b.as_deref().expect("some")))
                .into_array()
        } else {
            VarBinViewArray::from_iter_nullable_bin(encoded.iter().map(Option::as_deref))
                .into_array()
        }
    } else if all_some {
        VarBinViewArray::from_iter_str(
            encoded
                .iter()
                .map(|b| std::str::from_utf8(b.as_deref().expect("some")).expect("encoded utf8")),
        )
        .into_array()
    } else {
        VarBinViewArray::from_iter_nullable_str(encoded.iter().map(|opt| {
            opt.as_deref()
                .map(|b| std::str::from_utf8(b).expect("encoded utf8"))
        }))
        .into_array()
    }
}

/// Persists a real front-coded dictionary encoded with `OnPair` and `Pco`
/// children (`codes`, `codes_offsets`, `uncompressed_lengths`) into a
/// tagged Vortex buffer and scans it back, asserting the persisted encoding
/// tree is `OnPair` with `Pco` children.
async fn persist_front_coded_onpair_pco(
    session: &VortexSession,
    values: &[Option<&[u8]>],
    is_binary: bool,
    path_str: &'static str,
    seg_id: u32,
) -> vortex::array::ArrayRef {
    use futures_util::TryStreamExt as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::encodings::pco::Pco;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex_onpair::{OnPair, OnPairArrayExt as _, OnPairArraySlotsExt as _};

    let mut build_ctx = session.create_execution_ctx();
    let fc_arr = encode_front_coded_test_bytes(values, is_binary);
    let onpair_raw =
        vortex_onpair::onpair_compress(&fc_arr, vortex_onpair::DEFAULT_CONFIG, &mut build_ctx)
            .expect("compress front-coded dictionary with OnPair");
    let op = onpair_raw
        .as_opt::<OnPair>()
        .expect("compressed array must be OnPair");

    let codes_prim = op
        .codes()
        .clone()
        .execute::<PrimitiveArray>(&mut build_ctx)
        .expect("materialize OnPair codes");
    let offsets_prim = op
        .codes_offsets()
        .clone()
        .execute::<PrimitiveArray>(&mut build_ctx)
        .expect("materialize OnPair codes_offsets");
    let lengths_prim = op
        .uncompressed_lengths()
        .clone()
        .execute::<PrimitiveArray>(&mut build_ctx)
        .expect("materialize OnPair uncompressed_lengths");

    let pco_codes = Pco::from_primitive(codes_prim.as_view(), 3, 256, &mut build_ctx)
        .expect("compress OnPair codes with PCO")
        .into_array();
    let pco_offsets = Pco::from_primitive(offsets_prim.as_view(), 3, 256, &mut build_ctx)
        .expect("compress OnPair codes_offsets with PCO")
        .into_array();
    let pco_lengths = Pco::from_primitive(lengths_prim.as_view(), 3, 256, &mut build_ctx)
        .expect("compress OnPair uncompressed_lengths with PCO")
        .into_array();

    let onpair_pco = OnPair::try_new(
        op.dtype().clone(),
        op.dict_bytes_handle().clone(),
        op.dict_offsets().clone(),
        pco_codes,
        pco_offsets,
        pco_lengths,
        op.array_validity().clone(),
    )
    .expect("build OnPair array with PCO children")
    .into_array();

    let mut buf = Vec::new();
    session
        .write_options()
        .with_strategy(Arc::new(FlatLayoutStrategy::default()))
        .write(&mut buf, onpair_pco.to_array_stream())
        .await
        .expect("persist OnPair+PCO front-coded dictionary");
    let tagged = SegmentExternalOwner::tag_buffer(
        ByteBuffer::from(buf),
        SegmentIdentity {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path(path_str, None),
            segment_id: seg_id,
        },
        *blake3::hash(path_str.as_bytes()).as_bytes(),
    );
    let opened = session
        .open_options()
        .open_buffer(tagged)
        .expect("open persisted OnPair+PCO dictionary");
    let mut stream = opened
        .scan()
        .expect("scan persisted OnPair+PCO dictionary")
        .into_array_stream()
        .expect("stream persisted OnPair+PCO dictionary");
    let persisted = stream
        .try_next()
        .await
        .expect("read persisted OnPair+PCO chunk")
        .expect("persisted OnPair+PCO chunk present");

    let persisted_op = persisted
        .as_opt::<OnPair>()
        .expect("persisted front-coded dictionary must remain OnPair");
    assert!(
        persisted_op.codes().is::<Pco>(),
        "persisted OnPair codes child must be PCO"
    );
    assert!(
        persisted_op.codes_offsets().is::<Pco>(),
        "persisted OnPair codes_offsets child must be PCO"
    );
    assert!(
        persisted_op.uncompressed_lengths().is::<Pco>(),
        "persisted OnPair uncompressed_lengths child must be PCO"
    );
    persisted
}

/// Physical work budget gate for compressed (`OnPair` + `Pco`) front-coded
/// restart-block resolution:
/// - Persists real `OnPair`+`Pco` front-coded dictionaries (asserting the
///   actual encoding tree) at small (1,024) and large (65,536) cardinality
///   with identical target blocks.
/// - Asserts `<= 32` decoded OnPair views per call and bounded Vortex
///   decode allocator bytes independent of dictionary cardinality (fails if
///   full-array `raw_encoded.execute()` is restored).
/// - Exercises `K=10` and `K=1010` (`LIMIT 10 OFFSET 1000`) equal-count
///   lexical ASC/DESC ties across multiple persisted dictionaries through
///   the production `CompactHashBucketTable::resolve_exact_top_k_with_ctx`.
/// - Covers NULL, empty string, and binary values plus `admit_scratch`
///   refusal before decode allocation with clean reservation release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compressed_restart_resolution_physical_work_budget() {
    use std::collections::HashMap;

    use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool};
    use vortex::array::memory::RecyclingBufferAllocator;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

    use crate::oracle::fused::dictionary::countwalk::{
        CompactFingerprintCollector, CompactHashBucketTable, DictGroupAggKind, DictTopKSpec,
        DictValuesSlice,
    };
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    use crate::oracle::memory::TrackedReservation;

    const SMALL_N: usize = 1_024;
    const LARGE_N: usize = 65_536;

    let build_session = oracle_vortex_session();
    let make_url = |i: usize| -> String {
        format!(
            "https://news.example.org/section-{:03}/block-{:04}/article-{:05}?utm=fc_restart",
            i / 512,
            i / FRONT_CODE_BLOCK_SIZE,
            i,
        )
    };
    let small_owned: Vec<String> = (0..SMALL_N).map(make_url).collect();
    let large_owned: Vec<String> = (0..LARGE_N).map(make_url).collect();
    let small_refs: Vec<Option<&[u8]>> = small_owned.iter().map(|s| Some(s.as_bytes())).collect();
    let large_refs: Vec<Option<&[u8]>> = large_owned.iter().map(|s| Some(s.as_bytes())).collect();

    let small_persisted = persist_front_coded_onpair_pco(
        &build_session,
        &small_refs,
        false,
        "warehouse/fc_restart/small_onpair_pco.vortex",
        1,
    )
    .await;
    let large_persisted = persist_front_coded_onpair_pco(
        &build_session,
        &large_refs,
        false,
        "warehouse/fc_restart/large_onpair_pco.vortex",
        2,
    )
    .await;

    let file_cache = Arc::new(ImmutableFileCache::new(64 << 20, None));
    let pool = RecordingMemoryPool::new(128 << 20);
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as Arc<dyn MemoryPool>;
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&pool_dyn)));
    let fc_cache = FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        attempt,
        Arc::new(RwLock::new(HashMap::new())),
    );

    let mut build_ctx = build_session.create_execution_ctx();
    let small_entry = fc_cache
        .decode_front_coded_fingerprints_sync(&small_persisted, &mut build_ctx)
        .expect("build small compressed fingerprint entry");
    let large_entry = fc_cache
        .decode_front_coded_fingerprints_sync(&large_persisted, &mut build_ctx)
        .expect("build large compressed fingerprint entry");

    // 1. Physical work budget: resolving identical cold restart blocks in
    //    small vs 64x-larger OnPair+PCO dictionaries must decode <= 32
    //    views per call and NOT scale linearly with dictionary cardinality
    //    under BOTH Vortex buffer allocation AND process global allocator
    //    accounting (which captures PCO Vec EOF padding and scratch).
    let cold_block_codes: [u32; 6] = [0, 33, 239, 527, 992, 1023];

    let small_alloc = RecyclingBufferAllocator::new(0);
    let mut small_ctx = build_session
        .fork()
        .with_allocator(small_alloc.as_allocator_ref())
        .create_execution_ctx();
    let mut scratch = Vec::with_capacity(256);
    let ((), small_proc_alloc) = count_thread_allocation_stats(|| {
        for &code in &cold_block_codes {
            let ok = small_entry
                .resolve_entry_bytes_into(code, &mut scratch, &mut small_ctx, &mut |_| Ok(()))
                .expect("resolve small cold target block");
            assert!(ok);
            assert_eq!(scratch.as_slice(), small_owned[code as usize].as_bytes());
        }
    });
    let small_stats = small_alloc.stats();

    let pool_before_large_cold = pool.reserved();
    let large_alloc = RecyclingBufferAllocator::new(0);
    let mut large_ctx = build_session
        .fork()
        .with_allocator(large_alloc.as_allocator_ref())
        .create_execution_ctx();
    scratch.clear();
    let ((), large_proc_alloc) = count_thread_allocation_stats(|| {
        for &code in &cold_block_codes {
            let ok = large_entry
                .resolve_entry_bytes_into(code, &mut scratch, &mut large_ctx, &mut |_| Ok(()))
                .expect("resolve large cold target block");
            assert!(ok);
            assert_eq!(scratch.as_slice(), large_owned[code as usize].as_bytes());
        }
    });
    let large_stats = large_alloc.stats();
    let large_memo_charged = large_entry.memo_charged_bytes();
    assert!(
        large_memo_charged > 0,
        "cold compressed block resolves must populate the durable restart-block memo"
    );
    assert_eq!(
        pool.reserved(),
        pool_before_large_cold.saturating_add(large_memo_charged),
        "retained memoized restart blocks must remain durably charged in the memory pool"
    );

    assert_eq!(small_entry.resolve_block_calls(), cold_block_codes.len());
    assert_eq!(large_entry.resolve_block_calls(), cold_block_codes.len());
    assert!(
        small_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE,
        "small OnPair+PCO resolve must materialize <= {FRONT_CODE_BLOCK_SIZE} views per call, got {}",
        small_entry.max_decoded_compressed_views_per_call()
    );
    assert!(
        large_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE,
        "large OnPair+PCO resolve must materialize <= {FRONT_CODE_BLOCK_SIZE} views per call, got {}",
        large_entry.max_decoded_compressed_views_per_call()
    );
    assert!(
        large_stats.requested_bytes <= small_stats.requested_bytes.saturating_mul(4),
        "64x larger OnPair+PCO dictionary Vortex decode bytes must not scale linearly with cardinality (small={small_stats:?}, large={large_stats:?})"
    );
    let small_proc_bytes = small_proc_alloc
        .allocated_bytes
        .saturating_add(small_proc_alloc.reallocated_bytes);
    let large_proc_bytes = large_proc_alloc
        .allocated_bytes
        .saturating_add(large_proc_alloc.reallocated_bytes);
    assert!(
        small_proc_bytes > 0 && large_proc_bytes > 0,
        "process allocator accounting must observe real OnPair+PCO decode work (small={small_proc_alloc:?}, large={large_proc_alloc:?})"
    );
    assert!(
        large_proc_bytes <= small_proc_bytes.saturating_mul(4),
        "64x larger OnPair+PCO dictionary process allocator bytes must not scale linearly with cardinality (small={small_proc_alloc:?}, large={large_proc_alloc:?})"
    );
    assert!(
        large_stats.backing_alloc_bytes < (LARGE_N as u64) * 16,
        "large OnPair+PCO resolve must stay far below a single full-dictionary VarBinView materialization (large={large_stats:?})"
    );

    // 1b. Bounded restart-block memoization: repeating the same codes AND
    //     resolving sibling codes inside already-decoded 32-entry restart
    //     blocks must perform 0 additional OnPair+PCO decodes, 0 Vortex
    //     buffer allocations, and 0 process heap allocations.
    let views_after_cold = large_entry.decoded_compressed_views();
    let repeat_alloc = RecyclingBufferAllocator::new(0);
    let mut repeat_ctx = build_session
        .fork()
        .with_allocator(repeat_alloc.as_allocator_ref())
        .create_execution_ctx();
    let repeat_and_sibling_codes: [u32; 12] = [0, 1, 15, 31, 32, 33, 47, 63, 224, 239, 255, 1023];
    let ((), repeat_proc_alloc) = count_thread_allocation_stats(|| {
        for &code in &repeat_and_sibling_codes {
            let ok = large_entry
                .resolve_entry_bytes_into(code, &mut scratch, &mut repeat_ctx, &mut |_| Ok(()))
                .expect("resolve memoized repeat/sibling code");
            assert!(ok);
            assert_eq!(scratch.as_slice(), large_owned[code as usize].as_bytes());
        }
    });
    assert_eq!(
        large_entry.decoded_compressed_views(),
        views_after_cold,
        "memoized repeat and sibling-in-block resolutions must decode 0 additional compressed views"
    );
    let repeat_vortex_stats = repeat_alloc.stats();
    assert_eq!(
        repeat_vortex_stats.backing_alloc_calls, 0,
        "memoized repeat and sibling resolutions must issue 0 Vortex decode allocations (got {repeat_vortex_stats:?})"
    );
    assert_eq!(
        repeat_proc_alloc.total_calls(),
        0,
        "memoized repeat and sibling resolutions with reusable scratch must perform 0 process heap allocations (got {repeat_proc_alloc:?})"
    );

    // Also verify late blocks near the middle and end of the 65,536-entry dictionary.
    for &late_code in &[32_768_u32, 32_799_u32, 65_504_u32, 65_535_u32] {
        let ok = large_entry
            .resolve_entry_bytes_into(late_code, &mut scratch, &mut large_ctx, &mut |_| Ok(()))
            .expect("resolve late large block");
        assert!(ok);
        assert_eq!(
            scratch.as_slice(),
            large_owned[late_code as usize].as_bytes()
        );
    }
    assert!(
        large_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE,
        "late large OnPair+PCO blocks must materialize <= {FRONT_CODE_BLOCK_SIZE} views per call"
    );

    // 2. K=10 and K=1010 (LIMIT 10 OFFSET 1000) equal-count lexical ASC/DESC
    //    tie resolution across multiple persisted OnPair+PCO dictionaries.
    let dict_a_owned: Vec<String> = (0..700)
        .map(|i| format!("https://tie.example.org/shared-a/key-{i:04}"))
        .collect();
    let dict_b_owned: Vec<String> = (0..700)
        .map(|i| {
            if i < 100 {
                // Overlap first 100 keys with dict_a to exercise cross-dict aggregation.
                dict_a_owned[i].clone()
            } else {
                format!("https://tie.example.org/shared-b/key-{i:04}")
            }
        })
        .collect();
    let dict_a_refs: Vec<Option<&[u8]>> = dict_a_owned.iter().map(|s| Some(s.as_bytes())).collect();
    let dict_b_refs: Vec<Option<&[u8]>> = dict_b_owned.iter().map(|s| Some(s.as_bytes())).collect();
    let dict_a_persisted = persist_front_coded_onpair_pco(
        &build_session,
        &dict_a_refs,
        false,
        "warehouse/fc_restart/tie_dict_a.vortex",
        3,
    )
    .await;
    let dict_b_persisted = persist_front_coded_onpair_pco(
        &build_session,
        &dict_b_refs,
        false,
        "warehouse/fc_restart/tie_dict_b.vortex",
        4,
    )
    .await;
    let dict_a_entry = fc_cache
        .decode_front_coded_fingerprints_sync(&dict_a_persisted, &mut build_ctx)
        .expect("build tie dict_a fingerprint entry");
    let dict_b_entry = fc_cache
        .decode_front_coded_fingerprints_sync(&dict_b_persisted, &mut build_ctx)
        .expect("build tie dict_b fingerprint entry");

    let mut expected_counts: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut codes_a = Vec::new();
    for (i, s) in dict_a_owned.iter().enumerate() {
        let reps: usize = if i < 5 { 5 } else { 2 };
        for _ in 0..reps {
            codes_a.push(u32::try_from(i).expect("code fits u32"));
        }
        *expected_counts.entry(s.as_bytes().to_vec()).or_insert(0) += reps as u64;
    }
    let mut codes_b = Vec::new();
    for (i, s) in dict_b_owned.iter().enumerate() {
        let reps: usize = if i < 100 { 1 } else { 2 };
        for _ in 0..reps {
            codes_b.push(u32::try_from(i).expect("code fits u32"));
        }
        *expected_counts.entry(s.as_bytes().to_vec()).or_insert(0) += reps as u64;
    }

    let aggs = vec![DictGroupAggKind::CountStar];
    let mut counter_a = SliceCodeCounter::default();
    counter_a.prepare_for_dict(dict_a_owned.len());
    counter_a
        .consume_tile(PrimitiveTile {
            values: &codes_a,
            validity: TileValidity::AllValid,
        })
        .expect("count dict_a codes");
    let mut counter_b = SliceCodeCounter::default();
    counter_b.prepare_for_dict(dict_b_owned.len());
    counter_b
        .consume_tile(PrimitiveTile {
            values: &codes_b,
            validity: TileValidity::AllValid,
        })
        .expect("count dict_b codes");

    let topk_pool = RecordingMemoryPool::new(64 << 20);
    let topk_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&topk_pool) as Arc<dyn MemoryPool>;
    let mut collector = CompactFingerprintCollector::new(&aggs, 1);
    let mut col_res = TrackedReservation::new("fc_restart_topk_col", &topk_pool_dyn);
    collector
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&dict_a_entry)),
            &counter_a,
            None,
            Some((&mut col_res, 0)),
        )
        .expect("collect dict_a");
    collector
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&dict_b_entry)),
            &counter_b,
            None,
            Some((&mut col_res, 0)),
        )
        .expect("collect dict_b");
    let (reg, parts, _, _) = collector.into_parts();
    let regs = vec![reg];
    let chunks = vec![(0_u32, parts.into_iter().next().expect("part 0"))];
    let mut tbl = CompactHashBucketTable::new();
    let mut tbl_res = TrackedReservation::new("fc_restart_topk_tbl", &topk_pool_dyn);
    tbl.ingest_partition(&chunks, &mut tbl_res, 0, None)
        .expect("ingest multi-dict partition");

    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("cnt", DataType::Int64, false),
    ]));
    for (limit, key_desc) in [
        (10_usize, false),
        (10_usize, true),
        (1_010, false),
        (1_010, true),
    ] {
        dict_a_entry.reset_resolve_block_calls();
        dict_b_entry.reset_resolve_block_calls();
        let mut resolve_ctx = build_session.create_execution_ctx();
        let top_k_spec = DictTopKSpec {
            limit,
            count_agg_idx: 0,
            key_tie_break: Some((key_desc, false)),
        };
        let (cands, cands_res) = tbl
            .extract_top_k_candidates_with_ctx(
                crate::oracle::fused::dictionary::countwalk::CompactCandidateExtractCtx {
                    part_chunks: &chunks,
                    workers: &regs,
                    spec: top_k_spec,
                    global_floor: None,
                    cancel: None,
                    pool: &topk_pool_dyn,
                    exec_ctx: Some(&mut resolve_ctx),
                    render_metrics: None,
                },
            )
            .expect("extract exact top-k candidates");
        let mut out_res = TrackedReservation::new("fc_restart_topk_out", &topk_pool_dyn);
        let batch =
            crate::oracle::fused::dictionary::countwalk::reduce_and_emit_compact_top_k_candidates(
                cands,
                cands_res,
                crate::oracle::fused::dictionary::countwalk::CompactLateReduceCtx {
                    workers: &regs,
                    opts: &crate::oracle::fused::dictionary::countwalk::CompactEmitOpts {
                        total_null_count: 0,
                        has_null_group: false,
                        aggs: &aggs,
                        top_k: top_k_spec,
                        output_schema: &out_schema,
                        key_output_type: &DataType::Utf8,
                    },
                    exec_ctx: Some(&mut resolve_ctx),
                    cancel: None,
                    pool: &topk_pool_dyn,
                    render_metrics: None,
                },
                &mut out_res,
            )
            .expect("reduce exact top-k ties");

        let mut expected: Vec<(Vec<u8>, u64)> = expected_counts
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        expected.sort_by(|a, b| {
            b.1.cmp(&a.1).then_with(|| {
                if key_desc {
                    b.0.cmp(&a.0)
                } else {
                    a.0.cmp(&b.0)
                }
            })
        });
        expected.truncate(limit);

        let key_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        let cnt_col = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let mut actual: Vec<(Vec<u8>, u64)> = (0..batch.num_rows())
            .map(|i| {
                (
                    key_col.value(i).as_bytes().to_vec(),
                    u64::try_from(cnt_col.value(i)).expect("non-negative count"),
                )
            })
            .collect();
        actual.sort_by(|a, b| {
            b.1.cmp(&a.1).then_with(|| {
                if key_desc {
                    b.0.cmp(&a.0)
                } else {
                    a.0.cmp(&b.0)
                }
            })
        });
        assert_eq!(
            actual, expected,
            "exact top-K winners mismatch for limit={limit} key_desc={key_desc}"
        );
        assert!(
            dict_a_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE,
            "dict_a top-K resolution must decode <= {FRONT_CODE_BLOCK_SIZE} views per call"
        );
        assert!(
            dict_b_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE,
            "dict_b top-K resolution must decode <= {FRONT_CODE_BLOCK_SIZE} views per call"
        );
        drop(batch);
        drop(out_res);
    }
    drop(tbl);
    drop(tbl_res);
    drop(chunks);
    drop(regs);
    drop(col_res);
    assert_eq!(
        topk_pool.reserved(),
        0,
        "all top-K pool reservations must release cleanly"
    );

    // 3. NULL, empty string, and binary values in persisted OnPair+PCO
    //    front-coded dictionaries.
    let mut nullable_utf8_owned: Vec<Option<String>> = Vec::with_capacity(96);
    for i in 0..96 {
        let entry = match i {
            0 | 10 | 64 => None,
            1 | 32 | 65 => Some(String::new()),
            _ => Some(format!(
                "https://nullable.example.org/p-{:02}/row-{i:03}",
                i / 16
            )),
        };
        nullable_utf8_owned.push(entry);
    }
    let nullable_utf8_refs: Vec<Option<&[u8]>> = nullable_utf8_owned
        .iter()
        .map(|opt| opt.as_deref().map(str::as_bytes))
        .collect();
    let nullable_utf8_persisted = persist_front_coded_onpair_pco(
        &build_session,
        &nullable_utf8_refs,
        false,
        "warehouse/fc_restart/nullable_utf8_onpair_pco.vortex",
        5,
    )
    .await;
    let nullable_utf8_entry = fc_cache
        .decode_front_coded_fingerprints_sync(&nullable_utf8_persisted, &mut build_ctx)
        .expect("build nullable utf8 fingerprint entry");
    for (i, expected) in nullable_utf8_owned.iter().enumerate() {
        let code = u32::try_from(i).expect("idx fits u32");
        let ok = nullable_utf8_entry
            .resolve_entry_bytes_into(code, &mut scratch, &mut build_ctx, &mut |_| Ok(()))
            .expect("resolve nullable utf8 entry");
        match expected {
            None => assert!(!ok, "NULL code {i} must resolve to Ok(false)"),
            Some(s) => {
                assert!(ok, "valid code {i} must resolve to Ok(true)");
                assert_eq!(scratch.as_slice(), s.as_bytes());
            }
        }
    }
    assert!(
        !nullable_utf8_entry
            .resolve_entry_bytes_into(999, &mut scratch, &mut build_ctx, &mut |_| Ok(()))
            .expect("OOB code returns Ok(false)")
    );
    assert!(nullable_utf8_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE);

    let mut nullable_bin_owned: Vec<Option<Vec<u8>>> = Vec::with_capacity(96);
    for i in 0..96_u8 {
        let entry = match i {
            0 | 17 => None,
            1 | 32 => Some(Vec::new()),
            _ => Some(vec![0x00, 0xFF, 0xFE, 0x80, i / 8, i, 0x7F, 0x81]),
        };
        nullable_bin_owned.push(entry);
    }
    let nullable_bin_refs: Vec<Option<&[u8]>> =
        nullable_bin_owned.iter().map(Option::as_deref).collect();
    let nullable_bin_persisted = persist_front_coded_onpair_pco(
        &build_session,
        &nullable_bin_refs,
        true,
        "warehouse/fc_restart/nullable_bin_onpair_pco.vortex",
        6,
    )
    .await;
    let nullable_bin_entry = fc_cache
        .decode_front_coded_fingerprints_sync(&nullable_bin_persisted, &mut build_ctx)
        .expect("build nullable binary fingerprint entry");
    for (i, expected) in nullable_bin_owned.iter().enumerate() {
        let code = u32::try_from(i).expect("idx fits u32");
        let ok = nullable_bin_entry
            .resolve_entry_bytes_into(code, &mut scratch, &mut build_ctx, &mut |_| Ok(()))
            .expect("resolve nullable binary entry");
        match expected {
            None => assert!(!ok, "NULL binary code {i} must resolve to Ok(false)"),
            Some(bytes) => {
                assert!(ok, "valid binary code {i} must resolve to Ok(true)");
                assert_eq!(scratch.as_slice(), bytes.as_slice());
            }
        }
    }
    assert!(nullable_bin_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE);

    // 4. `admit_scratch` refusal BEFORE compressed decode allocation with
    //    clean reservation release (use a cold unmemoized block).
    let cold_refusal_code: u32 = 10_015;
    let tight_pool = RecordingMemoryPool::new(64);
    let tight_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&tight_pool) as Arc<dyn MemoryPool>;
    let tight_res =
        MemoryConsumer::new("fc_restart_refusal_before_decode").register(&tight_pool_dyn);
    let refusal_alloc = RecyclingBufferAllocator::new(0);
    let mut refusal_ctx = build_session
        .fork()
        .with_allocator(refusal_alloc.as_allocator_ref())
        .create_execution_ctx();
    let views_before = large_entry.decoded_compressed_views();
    let mut tight_scratch = Vec::new();
    let err = large_entry
        .resolve_entry_bytes_into(
            cold_refusal_code,
            &mut tight_scratch,
            &mut refusal_ctx,
            &mut |needed| {
                tight_res
                    .try_resize(needed)
                    .map_err(|e| vortex::error::vortex_err!("{e}"))
            },
        )
        .expect_err("tight pool must refuse before compressed decode allocation");
    assert!(
        err.to_string().contains("Resources") || err.to_string().contains("Failed to allocate"),
        "unexpected refusal error: {err}"
    );
    let refusal_stats = refusal_alloc.stats();
    assert_eq!(
        refusal_stats.backing_alloc_calls, 0,
        "refusal must occur BEFORE any OnPair/PCO Vortex buffer allocation (got {refusal_stats:?})"
    );
    assert_eq!(
        refusal_stats.requested_bytes, 0,
        "refusal must occur BEFORE requesting any decode bytes (got {refusal_stats:?})"
    );
    assert_eq!(
        large_entry.decoded_compressed_views(),
        views_before,
        "refusal must not materialize compressed views"
    );
    drop(tight_res);
    assert_eq!(
        tight_pool.reserved(),
        0,
        "tight pool reservation must release cleanly on refusal"
    );

    // Confirm transient decode reservation shrinks back to `scratch.capacity()`
    // after a successful compressed resolve and releases to 0 on drop.
    let ok_pool = RecordingMemoryPool::new(1 << 20);
    let ok_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&ok_pool) as Arc<dyn MemoryPool>;
    let ok_res = MemoryConsumer::new("fc_restart_transient_shrink").register(&ok_pool_dyn);
    let mut ok_scratch = Vec::new();
    let ok = large_entry
        .resolve_entry_bytes_into(
            cold_refusal_code,
            &mut ok_scratch,
            &mut large_ctx,
            &mut |needed| {
                ok_res
                    .try_resize(needed)
                    .map_err(|e| vortex::error::vortex_err!("{e}"))
            },
        )
        .expect("resolve with adequate pool");
    assert!(ok);
    assert_eq!(
        ok_res.size(),
        ok_scratch.capacity(),
        "transient compressed view reservation must shrink back to scratch capacity after resolve"
    );
    drop(ok_res);
    assert_eq!(ok_pool.reserved(), 0);

    // Verify all retained fingerprint table + durable restart-block memo
    // reservations release to 0 on drop.
    assert!(
        pool.reserved() > 0,
        "retained entries and restart-block memos must hold positive pool charge before drop"
    );
    drop(nullable_bin_entry);
    drop(nullable_utf8_entry);
    drop(dict_b_entry);
    drop(dict_a_entry);
    drop(large_entry);
    drop(small_entry);
    drop(fc_cache);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping all fingerprint entries and memos must release 100% of pool reservations"
    );

    // 5. Focused RestartBlockMemo accounting: FIFO eviction keeps
    //    collection capacity charged while shrinking only evicted block
    //    bytes, concurrent duplicate insertion releases duplicate block
    //    bytes, and post-reservation abort via PendingRestartBlockGuard
    //    releases pending_slots/pending_bytes cleanly.
    let memo_pool = RecordingMemoryPool::new(8 << 20);
    let memo_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&memo_pool) as Arc<dyn MemoryPool>;
    let memo_res = MemoryConsumer::new("fc_restart_memo_accounting").register(&memo_pool_dyn);
    let memo = std::sync::Mutex::new(RestartBlockMemo::with_reservation(Some(memo_res)));
    let make_block = |payload_len: usize| -> Arc<DecodedRestartBlock> {
        let bytes = vec![b'x'; payload_len].into_boxed_slice();
        let offsets =
            vec![0_u32, u32::try_from(payload_len).expect("len fits u32")].into_boxed_slice();
        let block_bytes = DecodedRestartBlock::block_bytes_for(payload_len, 1);
        Arc::new(DecodedRestartBlock {
            bytes,
            offsets,
            valid_mask: 1,
            block_bytes,
        })
    };

    // Fill to MAX_MEMOIZED_RESTART_BLOCKS + 4 to force 4 FIFO evictions.
    let total_inserts = u32::try_from(MAX_MEMOIZED_RESTART_BLOCKS + 4).expect("fits u32");
    for idx in 0..total_inserts {
        let blk = make_block(64);
        let guard = PendingRestartBlockGuard::try_reserve(&memo, idx, blk.block_bytes)
            .expect("reserve memo slot");
        guard.commit(idx, blk);
    }
    {
        let m = memo.lock().expect("memo lock");
        assert_eq!(m.blocks.len(), MAX_MEMOIZED_RESTART_BLOCKS);
        assert_eq!(m.pending_slots, 0);
        assert_eq!(m.pending_bytes, 0);
        assert!(m.get(0).is_none() && m.get(3).is_none());
        assert!(m.get(4).is_some() && m.get(total_inserts - 1).is_some());
        assert!(m.collection_bytes() > 0);
        assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
    }

    // Simulate two concurrent misses racing on the same new block_idx:
    // second commit is a duplicate and must release its duplicate block_bytes.
    let dup_idx = total_inserts + 10;
    let blk_first = make_block(128);
    let blk_second = make_block(128);
    let g1 = PendingRestartBlockGuard::try_reserve(&memo, dup_idx, blk_first.block_bytes)
        .expect("reserve first concurrent miss");
    let g2 = PendingRestartBlockGuard::try_reserve(&memo, dup_idx, blk_second.block_bytes)
        .expect("reserve second concurrent miss");
    {
        let m = memo.lock().expect("memo lock");
        assert_eq!(m.pending_slots, 2);
        assert_eq!(m.pending_bytes, blk_first.block_bytes * 2);
        assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
    }
    g1.commit(dup_idx, blk_first);
    let reserved_after_first = memo_pool.reserved();
    g2.commit(dup_idx, Arc::clone(&blk_second));
    assert_eq!(
        memo_pool.reserved(),
        reserved_after_first.saturating_sub(blk_second.block_bytes),
        "duplicate concurrent commit must release duplicate block_bytes while keeping collection capacity charged"
    );
    {
        let m = memo.lock().expect("memo lock");
        assert_eq!(m.pending_slots, 0);
        assert_eq!(m.pending_bytes, 0);
        assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
    }

    // Post-reservation abort: dropping PendingRestartBlockGuard without
    // commit must decrement pending_slots/pending_bytes and shrink pool.
    let abort_idx = total_inserts + 20;
    let abort_bytes = DecodedRestartBlock::block_bytes_for(256, 1);
    let reserved_before_abort = memo_pool.reserved();
    let abort_guard = PendingRestartBlockGuard::try_reserve(&memo, abort_idx, abort_bytes)
        .expect("reserve abortable miss");
    let reserved_with_active = memo_pool.reserved();
    assert!(reserved_with_active >= reserved_before_abort.saturating_add(abort_bytes));
    // Failing a second concurrent `try_reserve` (over byte cap) must NOT
    // drop a bogus guard or disturb the first active guard's pending state.
    assert!(
        PendingRestartBlockGuard::try_reserve(
            &memo,
            abort_idx + 1,
            MAX_MEMOIZED_RESTART_BLOCK_BYTES + 1,
        )
        .is_none()
    );
    {
        let m = memo.lock().expect("memo lock");
        assert_eq!(m.pending_slots, 1);
        assert_eq!(m.pending_bytes, abort_bytes);
        assert_eq!(memo_pool.reserved(), reserved_with_active);
    }
    drop(abort_guard);
    {
        let m = memo.lock().expect("memo lock");
        assert_eq!(m.pending_slots, 0);
        assert_eq!(m.pending_bytes, 0);
        assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
    }
    drop(memo);
    assert_eq!(
        memo_pool.reserved(),
        0,
        "dropping RestartBlockMemo must release 100% of block + collection capacity reservations"
    );
}
