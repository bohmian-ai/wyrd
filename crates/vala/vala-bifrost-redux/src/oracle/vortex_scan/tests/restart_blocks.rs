/// Encodes one non-null dictionary entry into Vortex's front-coded wire
/// representation relative to `prev`.
///
/// # Panics
///
/// Panics if `!is_binary` and `cur` is not valid UTF-8.
fn encode_front_coded_entry(
    cur: &[u8],
    prev: Option<&[u8]>,
    is_block_start: bool,
    is_binary: bool,
) -> Vec<u8> {
    if is_block_start {
        return cur.to_vec();
    }
    let Some(p) = prev else {
        let mut buf = Vec::with_capacity(cur.len() + 1);
        buf.push(0_u8);
        buf.extend_from_slice(cur);
        return buf;
    };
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
    buf
}

/// Encodes raw UTF-8 or binary dictionary values into Vortex's front-coded
/// wire representation (32-entry restart blocks, single-byte `< 127` prefix
/// or `[127][decimal][0x1F]` extended prefix, prefix reset on NULLs).
///
/// # Panics
///
/// Panics if `!is_binary` and any non-null entry is not valid UTF-8.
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
        encoded.push(Some(encode_front_coded_entry(
            cur,
            prev,
            idx % FRONT_CODE_BLOCK_SIZE == 0,
            is_binary,
        )));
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

/// Compresses front-coded dictionary `values` into an `OnPair` array whose
/// `codes`, `codes_offsets`, and `uncompressed_lengths` children are `Pco`
/// compressed.
///
/// # Panics
///
/// Panics if `OnPair` compression, primitive execution, `Pco` compression, or
/// rebuilding the `OnPair` array fails.
fn build_front_coded_onpair_pco_array(
    session: &VortexSession,
    values: &[Option<&[u8]>],
    is_binary: bool,
) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::encodings::pco::Pco;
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

    OnPair::try_new(
        op.dtype().clone(),
        op.dict_bytes_handle().clone(),
        op.dict_offsets().clone(),
        pco_codes,
        pco_offsets,
        pco_lengths,
        op.array_validity().clone(),
    )
    .expect("build OnPair array with PCO children")
    .into_array()
}

/// Persists a real front-coded dictionary encoded with `OnPair` and `Pco`
/// children (`codes`, `codes_offsets`, `uncompressed_lengths`) into a
/// tagged Vortex buffer and scans it back, asserting the persisted encoding
/// tree is `OnPair` with `Pco` children.
///
/// # Panics
///
/// Panics if persistence, scanning, or `OnPair`/`Pco` encoding verification
/// fails.
async fn persist_front_coded_onpair_pco(
    session: &VortexSession,
    values: &[Option<&[u8]>],
    is_binary: bool,
    path_str: &'static str,
    seg_id: u32,
) -> vortex::array::ArrayRef {
    use futures_util::TryStreamExt as _;
    use vortex::encodings::pco::Pco;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

    let onpair_pco = build_front_coded_onpair_pco_array(session, values, is_binary);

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

/// Resolves `codes` against `entry` while measuring Vortex buffer requested
/// bytes, Vortex backing allocation bytes, and process global allocator bytes.
///
/// # Panics
///
/// Panics if any code fails to resolve or its decoded bytes do not match
/// `owned`.
fn measure_cold_restart_resolves(
    build_session: &VortexSession,
    entry: &CachedFrontCodedFingerprintsEntry,
    owned: &[String],
    codes: &[u32],
) -> (u64, u64, usize) {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    use vortex::array::memory::RecyclingBufferAllocator;

    let alloc = RecyclingBufferAllocator::new(0);
    let mut ctx = build_session
        .fork()
        .with_allocator(alloc.as_allocator_ref())
        .create_execution_ctx();
    let mut scratch = Vec::with_capacity(256);
    let ((), proc_alloc) = count_thread_allocation_stats(|| {
        for &code in codes {
            let ok = entry
                .resolve_entry_bytes_into(code, &mut scratch, &mut ctx, &mut |_| Ok(()))
                .expect("resolve cold target block");
            assert!(ok);
            assert_eq!(scratch.as_slice(), owned[code as usize].as_bytes());
        }
    });
    let stats = alloc.stats();
    let proc_bytes = proc_alloc
        .allocated_bytes
        .saturating_add(proc_alloc.reallocated_bytes);
    (stats.requested_bytes, stats.backing_alloc_bytes, proc_bytes)
}

/// Verifies cold restart-block resolution work budget: resolving identical cold
/// blocks in small vs 64x-larger `OnPair`+`Pco` dictionaries decodes at most
/// 32 views per call, scales sub-linearly under both Vortex and process global
/// allocators, and durably charges the restart-block memo in `pool`.
///
/// # Panics
///
/// Panics if view counts, allocation ratios, or durable memo charges fail.
fn verify_cold_restart_block_work_budget(
    build_session: &VortexSession,
    small_entry: &CachedFrontCodedFingerprintsEntry,
    small_owned: &[String],
    large_entry: &CachedFrontCodedFingerprintsEntry,
    large_owned: &[String],
    pool: &RecordingMemoryPool,
) {
    use datafusion::execution::memory_pool::MemoryPool;
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

    let cold_block_codes: [u32; 6] = [0, 33, 239, 527, 992, 1023];
    let (small_req, _, small_proc_bytes) =
        measure_cold_restart_resolves(build_session, small_entry, small_owned, &cold_block_codes);

    let pool_before_large_cold = pool.reserved();
    let (large_req, large_backing, large_proc_bytes) =
        measure_cold_restart_resolves(build_session, large_entry, large_owned, &cold_block_codes);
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
        large_req <= small_req.saturating_mul(4),
        "64x larger OnPair+PCO dictionary Vortex decode bytes must not scale linearly with cardinality (small={small_req}, large={large_req})"
    );
    assert!(
        small_proc_bytes > 0 && large_proc_bytes > 0,
        "process allocator accounting must observe real OnPair+PCO decode work (small={small_proc_bytes}, large={large_proc_bytes})"
    );
    assert!(
        large_proc_bytes <= small_proc_bytes.saturating_mul(4),
        "64x larger OnPair+PCO dictionary process allocator bytes must not scale linearly with cardinality (small={small_proc_bytes}, large={large_proc_bytes})"
    );
    assert!(
        large_backing < (large_owned.len() as u64) * 16,
        "large OnPair+PCO resolve must stay far below a single full-dictionary VarBinView materialization (large_backing={large_backing})"
    );
}

/// Verifies memoized repeat and sibling-in-block resolutions perform zero
/// compressed view decodes and zero allocations, and that late blocks near the
/// middle and end of the dictionary stay within the 32-view budget.
///
/// # Panics
///
/// Panics if memo hits allocate or decode views, or late blocks mismatch or
/// exceed 32 views per call.
fn verify_memoized_and_late_restart_blocks(
    build_session: &VortexSession,
    large_entry: &CachedFrontCodedFingerprintsEntry,
    large_owned: &[String],
) {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    use vortex::array::memory::RecyclingBufferAllocator;
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

    let views_after_cold = large_entry.decoded_compressed_views();
    let repeat_alloc = RecyclingBufferAllocator::new(0);
    let mut repeat_ctx = build_session
        .fork()
        .with_allocator(repeat_alloc.as_allocator_ref())
        .create_execution_ctx();
    let mut scratch = Vec::with_capacity(256);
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

    let mut late_ctx = build_session.create_execution_ctx();
    for &late_code in &[32_768_u32, 32_799_u32, 65_504_u32, 65_535_u32] {
        let ok = large_entry
            .resolve_entry_bytes_into(late_code, &mut scratch, &mut late_ctx, &mut |_| Ok(()))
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
}

/// Persists two overlapping `OnPair`+`Pco` front-coded dictionaries and builds
/// their cached fingerprint entries for cross-dictionary top-K tie tests.
///
/// # Panics
///
/// Panics if persistence or fingerprint decoding fails.
async fn build_multi_dict_tie_entries(
    build_session: &VortexSession,
    fc_cache: &FrontCodedDictCache,
    build_ctx: &mut vortex::array::ExecutionCtx,
) -> (
    Vec<String>,
    Vec<String>,
    Arc<CachedFrontCodedFingerprintsEntry>,
    Arc<CachedFrontCodedFingerprintsEntry>,
) {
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
        build_session,
        &dict_a_refs,
        false,
        "warehouse/fc_restart/tie_dict_a.vortex",
        3,
    )
    .await;
    let dict_b_persisted = persist_front_coded_onpair_pco(
        build_session,
        &dict_b_refs,
        false,
        "warehouse/fc_restart/tie_dict_b.vortex",
        4,
    )
    .await;
    let dict_a_entry = fc_cache
        .decode_front_coded_fingerprints_sync(&dict_a_persisted, build_ctx)
        .expect("build tie dict_a fingerprint entry");
    let dict_b_entry = fc_cache
        .decode_front_coded_fingerprints_sync(&dict_b_persisted, build_ctx)
        .expect("build tie dict_b fingerprint entry");
    (dict_a_owned, dict_b_owned, dict_a_entry, dict_b_entry)
}

/// Computes expected ground-truth `(key, count)` rows and per-dictionary code
/// vectors for the two-dictionary tie fixture.
///
/// # Panics
///
/// Panics if dictionary indices overflow `u32`.
fn build_multi_dict_tie_counts(
    dict_a_owned: &[String],
    dict_b_owned: &[String],
) -> (HashMap<Vec<u8>, u64>, Vec<u32>, Vec<u32>) {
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
    (expected_counts, codes_a, codes_b)
}

/// Sorts `(key, count)` pairs by descending count then ascending/descending key
/// bytes and optionally truncates to `limit`.
fn sort_top_k_pairs(rows: &mut Vec<(Vec<u8>, u64)>, key_desc: bool, limit: Option<usize>) {
    rows.sort_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| {
            if key_desc {
                b.0.cmp(&a.0)
            } else {
                a.0.cmp(&b.0)
            }
        })
    });
    if let Some(n) = limit {
        rows.truncate(n);
    }
}

/// Resolves late top-K ties across `entries` over folded `(count, rep)`
/// candidates and returns sorted `(key_bytes, count)` winners.
fn resolve_engine_top_k_ties(
    build_session: &VortexSession,
    folded_rows: &[(u64, crate::oracle::engine::key::CodeRepresentative)],
    entries: &[&Arc<CachedFrontCodedFingerprintsEntry>],
    limit: usize,
    key_desc: bool,
) -> Vec<(Vec<u8>, u64)> {
    let mut cands = folded_rows.to_vec();
    cands.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
    if cands.len() > limit {
        let cutoff = cands[limit - 1].0;
        let tie_end = cands.partition_point(|c| c.0 >= cutoff);
        cands.truncate(tie_end);
    }
    let mut resolve_ctx = build_session.create_execution_ctx();
    let mut scratch = Vec::new();
    let mut resolved: Vec<(Vec<u8>, u64)> = cands
        .into_iter()
        .map(|(cnt, rep)| {
            let entry = entries[rep.part() as usize];
            let ok = entry
                .resolve_entry_bytes_into(rep.code(), &mut scratch, &mut resolve_ctx, &mut |_| {
                    Ok(())
                })
                .expect("resolve restart block");
            assert!(ok, "missing dictionary code {}", rep.code());
            (scratch.clone(), cnt)
        })
        .collect();
    sort_top_k_pairs(&mut resolved, key_desc, Some(limit));
    resolved
}

/// Folds all 8 partitions of `store` and collects `(count, representative)` pairs.
fn fold_multi_dict_store(
    store: &crate::oracle::engine::block_store::BlockStore,
    desc: &crate::oracle::engine::RecordDesc,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> Vec<(u64, crate::oracle::engine::key::CodeRepresentative)> {
    use crate::oracle::engine::FoldDesc;
    use crate::oracle::engine::key::CodeRepresentative;
    use crate::oracle::engine::owner::{OwnerFold, PartitionInput as _};
    use crate::oracle::engine::region::{
        GroupKeyKind, OwnerPlan, OwnerRegion, RUN_OFF, ResultForm,
    };
    use crate::oracle::memory::TrackedReservation;

    let count_off = desc.slots[0].offset;
    let rep_off = desc.slots[1].offset;
    let mut folded_rows = Vec::new();
    for part in 0..8_u32 {
        let est = store.estimated_records(part);
        if est == 0 {
            continue;
        }
        let owner_plan = OwnerPlan {
            fold: FoldDesc::ordinary(desc.clone()),
            group_key: GroupKeyKind::Bytes,
            groups: est.max(64),
            rows: None,
            pbits: 3,
            result: ResultForm::Runs,
            dense: None,
            owners: 1,
            table_cap_override: None,
            key_cmp: Some(crate::oracle::engine::topk::KeyTieCmp::uniform(
                crate::oracle::engine::topk::KeyWordOrder::Fingerprint128,
                Some(2),
            )),
        };
        let region_bytes = owner_plan.min_bytes().expect("min bytes").max(64 << 10);
        let tbl_res = TrackedReservation::new("fc_restart_topk_tbl", pool);
        let region = OwnerRegion::try_open(tbl_res, region_bytes, &owner_plan).expect("region");
        let mut fold = OwnerFold::try_open(
            owner_plan,
            region,
            tokio_util::sync::CancellationToken::new(),
        )
        .expect("fold");
        fold.fold_partition(part, store).expect("fold partition");
        let owned = fold.finish().expect("finish");
        let words = owned.words();
        let total_bytes = usize::try_from(words[3]).expect("usize");
        if total_bytes > 0 {
            for rec in words[RUN_OFF / 8..(RUN_OFF + total_bytes) / 8].chunks_exact(desc.words) {
                folded_rows.push((rec[count_off], CodeRepresentative::from_word(rec[rep_off])));
            }
        }
    }
    folded_rows
}

/// Exercises `K=10` and `K=1010` (`LIMIT 10 OFFSET 1000`) equal-count lexical
/// ASC/DESC tie resolution across two persisted `OnPair`+`Pco` dictionaries
/// using [`FrontLight`] + `T1` + [`OwnerFold`], asserting bounded per-call
/// restart-block views and full pool settlement.
fn verify_multi_dict_top_k_ties(
    build_session: &VortexSession,
    dict_a_owned: &[String],
    dict_b_owned: &[String],
    dict_a_entry: &Arc<CachedFrontCodedFingerprintsEntry>,
    dict_b_entry: &Arc<CachedFrontCodedFingerprintsEntry>,
) {
    use datafusion::execution::memory_pool::MemoryPool;
    use vortex::encodings::fastlanes::TileValidity;
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

    use crate::oracle::engine::block_store::BlockStore;
    use crate::oracle::engine::front_light::{
        CodeFingerprints, CodeKeyWindow, CodeWindow, DictEntryValidity, FrontCostFacts,
        FrontDecision, FrontLight, FrontPlan,
    };
    use crate::oracle::engine::t1::{MachineFacts, T1, T1Plan};
    use crate::oracle::engine::{RecordDesc, SlotKind};
    use crate::oracle::memory::TrackedReservation;

    let (expected_counts, codes_a, codes_b) =
        build_multi_dict_tie_counts(dict_a_owned, dict_b_owned);
    let desc = RecordDesc::try_new(3, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), true)
        .expect("desc");
    let front_plan = FrontPlan::single_str(
        desc.clone(),
        0,
        Some(1),
        None,
        true,
        4_096,
        FrontCostFacts::reference(),
    )
    .expect("front plan");

    let topk_pool = RecordingMemoryPool::new(64 << 20);
    let topk_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&topk_pool) as Arc<dyn MemoryPool>;
    let col_res = TrackedReservation::new("fc_restart_topk_col", &topk_pool_dyn);
    let mut store = BlockStore::new(8, desc.words, col_res).expect("store");
    let mut t1_buf = vec![0_u64; 16_384];
    let t1_plan = T1Plan {
        machine: MachineFacts::reference(),
        pinned_partition_bits: Some(3),
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut t1_buf, &desc, t1_plan).expect("t1");
    let mut front_buf = vec![0_u64; 4_096];
    let mut fl = FrontLight::try_open(&mut front_buf, front_plan).expect("fl");

    for (part_id, (entry, codes)) in [(dict_a_entry, &codes_a), (dict_b_entry, &codes_b)]
        .into_iter()
        .enumerate()
    {
        let fps: Arc<[[u64; 2]]> = Arc::from(entry.table.fingerprints.to_vec());
        let kw = CodeKeyWindow {
            codes,
            validity: TileValidity::AllValid,
            dict_len: entry.table.len(),
            dict_id: u64::try_from(part_id + 1).expect("u64"),
            dict_validity: DictEntryValidity::AllValid,
            fingerprints: CodeFingerprints::ArcSlice(fps),
        };
        assert_eq!(
            fl.consume(
                CodeWindow {
                    part_id: u32::try_from(part_id).expect("u32"),
                    claim_rows: codes.len() as u64,
                    window_rows: codes.len() as u64,
                    bounds: 0..codes.len(),
                    selection: None,
                    keys: std::slice::from_ref(&kw),
                },
                &mut t1,
                &mut store,
            )
            .expect("consume"),
            FrontDecision::Consumed
        );
    }
    fl.finish(&mut t1, &mut store).expect("finish fl");
    t1.finish(&mut store).expect("finish t1");

    let folded_rows = fold_multi_dict_store(&store, &desc, &topk_pool_dyn);

    let entries = [dict_a_entry, dict_b_entry];
    for (limit, key_desc) in [(10_usize, false), (10, true), (1_010, false), (1_010, true)] {
        dict_a_entry.reset_resolve_block_calls();
        dict_b_entry.reset_resolve_block_calls();
        let actual =
            resolve_engine_top_k_ties(build_session, &folded_rows, &entries, limit, key_desc);
        let mut expected: Vec<(Vec<u8>, u64)> = expected_counts
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        sort_top_k_pairs(&mut expected, key_desc, Some(limit));
        assert_eq!(
            actual, expected,
            "exact top-K winners mismatch for limit={limit} key_desc={key_desc}"
        );
        assert!(dict_a_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE);
        assert!(dict_b_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE);
    }
    drop(store);
    assert_eq!(
        topk_pool.reserved(),
        0,
        "all top-K pool reservations must release cleanly"
    );
}

/// Verifies NULL, empty string, valid UTF-8, and OOB code resolution over a
/// persisted `OnPair`+`Pco` front-coded dictionary and returns the retained
/// entry so the caller controls its drop lifetime.
///
/// # Panics
///
/// Panics if any code resolves incorrectly or decoded views exceed one block.
async fn verify_nullable_utf8_restart_dict(
    build_session: &VortexSession,
    fc_cache: &FrontCodedDictCache,
    build_ctx: &mut vortex::array::ExecutionCtx,
) -> Arc<CachedFrontCodedFingerprintsEntry> {
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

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
        build_session,
        &nullable_utf8_refs,
        false,
        "warehouse/fc_restart/nullable_utf8_onpair_pco.vortex",
        5,
    )
    .await;
    let nullable_utf8_entry = fc_cache
        .decode_front_coded_fingerprints_sync(&nullable_utf8_persisted, build_ctx)
        .expect("build nullable utf8 fingerprint entry");
    let mut scratch = Vec::with_capacity(256);
    for (i, expected) in nullable_utf8_owned.iter().enumerate() {
        let code = u32::try_from(i).expect("idx fits u32");
        let ok = nullable_utf8_entry
            .resolve_entry_bytes_into(code, &mut scratch, build_ctx, &mut |_| Ok(()))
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
            .resolve_entry_bytes_into(999, &mut scratch, build_ctx, &mut |_| Ok(()))
            .expect("OOB code returns Ok(false)")
    );
    assert!(nullable_utf8_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE);
    nullable_utf8_entry
}

/// Verifies NULL, empty binary, and arbitrary byte-sequence resolution over a
/// persisted `OnPair`+`Pco` binary front-coded dictionary and returns the
/// retained entry so the caller controls its drop lifetime.
///
/// # Panics
///
/// Panics if any binary code resolves incorrectly or decoded views exceed one
/// restart block.
async fn verify_nullable_binary_restart_dict(
    build_session: &VortexSession,
    fc_cache: &FrontCodedDictCache,
    build_ctx: &mut vortex::array::ExecutionCtx,
) -> Arc<CachedFrontCodedFingerprintsEntry> {
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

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
        build_session,
        &nullable_bin_refs,
        true,
        "warehouse/fc_restart/nullable_bin_onpair_pco.vortex",
        6,
    )
    .await;
    let nullable_bin_entry = fc_cache
        .decode_front_coded_fingerprints_sync(&nullable_bin_persisted, build_ctx)
        .expect("build nullable binary fingerprint entry");
    let mut scratch = Vec::with_capacity(256);
    for (i, expected) in nullable_bin_owned.iter().enumerate() {
        let code = u32::try_from(i).expect("idx fits u32");
        let ok = nullable_bin_entry
            .resolve_entry_bytes_into(code, &mut scratch, build_ctx, &mut |_| Ok(()))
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
    nullable_bin_entry
}

/// Verifies `admit_scratch` refusal occurs before any `OnPair`/`Pco` Vortex
/// decode allocation with clean reservation release, and that an adequate pool
/// shrinks its transient reservation back to `scratch.capacity()` after resolve.
///
/// # Panics
///
/// Panics if refusal allocates decode buffers, materializes views, fails to
/// release, or fails to shrink transient reservations.
fn verify_restart_scratch_refusal_and_shrink(
    build_session: &VortexSession,
    large_entry: &CachedFrontCodedFingerprintsEntry,
) {
    use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool};
    use vortex::array::memory::RecyclingBufferAllocator;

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

    let ok_pool = RecordingMemoryPool::new(1 << 20);
    let ok_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&ok_pool) as Arc<dyn MemoryPool>;
    let ok_res = MemoryConsumer::new("fc_restart_transient_shrink").register(&ok_pool_dyn);
    let mut ok_ctx = build_session.create_execution_ctx();
    let mut ok_scratch = Vec::new();
    let ok = large_entry
        .resolve_entry_bytes_into(
            cold_refusal_code,
            &mut ok_scratch,
            &mut ok_ctx,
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
}

/// Builds a synthetic single-entry [`DecodedRestartBlock`] of `payload_len`
/// bytes for focused [`RestartBlockMemo`] accounting tests.
///
/// # Panics
///
/// Panics if `payload_len` overflows `u32`.
fn make_test_restart_block(payload_len: usize) -> Arc<DecodedRestartBlock> {
    let bytes = vec![b'x'; payload_len].into_boxed_slice();
    let offsets = vec![0_u32, u32::try_from(payload_len).expect("len fits u32")].into_boxed_slice();
    let block_bytes = DecodedRestartBlock::block_bytes_for(payload_len, 1);
    Arc::new(DecodedRestartBlock {
        bytes,
        offsets,
        valid_mask: 1,
        block_bytes,
    })
}

/// Exercises FIFO eviction and concurrent duplicate-commit accounting on `memo`.
///
/// # Panics
///
/// Panics if FIFO eviction order, pending counts, or pool charges mismatch.
fn verify_restart_block_memo_fifo_and_duplicates(
    memo: &std::sync::Mutex<RestartBlockMemo>,
    memo_pool: &RecordingMemoryPool,
    total_inserts: u32,
) {
    use datafusion::execution::memory_pool::MemoryPool;

    for idx in 0..total_inserts {
        let blk = make_test_restart_block(64);
        let guard = PendingRestartBlockGuard::try_reserve(memo, idx, blk.block_bytes)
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

    let dup_idx = total_inserts + 10;
    let blk_first = make_test_restart_block(128);
    let blk_second = make_test_restart_block(128);
    let g1 = PendingRestartBlockGuard::try_reserve(memo, dup_idx, blk_first.block_bytes)
        .expect("reserve first concurrent miss");
    let g2 = PendingRestartBlockGuard::try_reserve(memo, dup_idx, blk_second.block_bytes)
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
}

/// Verifies [`RestartBlockMemo`] FIFO eviction, concurrent duplicate commits,
/// post-reservation abort via [`PendingRestartBlockGuard`], and full drop
/// settlement.
///
/// # Panics
///
/// Panics if any pending count, reservation size, or final settlement check
/// fails.
fn verify_restart_block_memo_accounting() {
    use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool};

    let memo_pool = RecordingMemoryPool::new(8 << 20);
    let memo_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&memo_pool) as Arc<dyn MemoryPool>;
    let memo_res = MemoryConsumer::new("fc_restart_memo_accounting").register(&memo_pool_dyn);
    let memo = std::sync::Mutex::new(RestartBlockMemo::with_reservation(Some(memo_res)));

    let total_inserts = u32::try_from(MAX_MEMOIZED_RESTART_BLOCKS + 4).expect("fits u32");
    verify_restart_block_memo_fifo_and_duplicates(&memo, &memo_pool, total_inserts);

    let abort_idx = total_inserts + 20;
    let abort_bytes = DecodedRestartBlock::block_bytes_for(256, 1);
    let reserved_before_abort = memo_pool.reserved();
    let abort_guard = PendingRestartBlockGuard::try_reserve(&memo, abort_idx, abort_bytes)
        .expect("reserve abortable miss");
    let reserved_with_active = memo_pool.reserved();
    assert!(reserved_with_active >= reserved_before_abort.saturating_add(abort_bytes));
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

/// Builds the small (`1_024`) and large (`65_536`) persisted `OnPair`+`Pco`
/// front-coded URL dictionaries sharing identical leading restart blocks.
///
/// # Panics
///
/// Panics if persistence fails.
async fn build_restart_budget_small_and_large_dicts(
    build_session: &VortexSession,
) -> (
    Vec<String>,
    Vec<String>,
    vortex::array::ArrayRef,
    vortex::array::ArrayRef,
) {
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

    const SMALL_N: usize = 1_024;
    const LARGE_N: usize = 65_536;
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
        build_session,
        &small_refs,
        false,
        "warehouse/fc_restart/small_onpair_pco.vortex",
        1,
    )
    .await;
    let large_persisted = persist_front_coded_onpair_pco(
        build_session,
        &large_refs,
        false,
        "warehouse/fc_restart/large_onpair_pco.vortex",
        2,
    )
    .await;
    (small_owned, large_owned, small_persisted, large_persisted)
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
    use datafusion::execution::memory_pool::MemoryPool;

    let build_session = oracle_vortex_session();
    let (small_owned, large_owned, small_persisted, large_persisted) =
        build_restart_budget_small_and_large_dicts(&build_session).await;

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

    verify_cold_restart_block_work_budget(
        &build_session,
        &small_entry,
        &small_owned,
        &large_entry,
        &large_owned,
        &pool,
    );
    verify_memoized_and_late_restart_blocks(&build_session, &large_entry, &large_owned);

    let (dict_a_owned, dict_b_owned, dict_a_entry, dict_b_entry) =
        build_multi_dict_tie_entries(&build_session, &fc_cache, &mut build_ctx).await;
    verify_multi_dict_top_k_ties(
        &build_session,
        &dict_a_owned,
        &dict_b_owned,
        &dict_a_entry,
        &dict_b_entry,
    );

    let nullable_utf8_entry =
        verify_nullable_utf8_restart_dict(&build_session, &fc_cache, &mut build_ctx).await;
    let nullable_bin_entry =
        verify_nullable_binary_restart_dict(&build_session, &fc_cache, &mut build_ctx).await;
    verify_restart_scratch_refusal_and_shrink(&build_session, &large_entry);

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

    verify_restart_block_memo_accounting();
}

/// Verifies `StrStore::output_len` reads cached front-coded lengths with zero
/// restart-block resolutions and rejects invalid coordinates.
fn assert_store_output_lens_without_resolution(
    store: &crate::oracle::vortex_engine::german_str::StrStore<'_>,
    warm_entry: &CachedFrontCodedFingerprintsEntry,
    dict_slot: u32,
    winner_codes: &[usize],
    winner_keys: &[crate::oracle::vortex_engine::german_str::GermanStr],
    owned: &[Option<String>],
) {
    use crate::oracle::vortex_engine::german_str::GermanStr;

    let mut scratch = store.resolution_scratch();
    for (&code, &key) in winner_codes.iter().zip(winner_keys.iter()) {
        assert_eq!(
            store.output_len(key, &mut scratch).expect("output_len"),
            owned[code].as_ref().map_or(0, String::len)
        );
    }
    let oob_code = u32::try_from(owned.len() + 5).expect("fits u32");
    for bad in [
        GermanStr::from_fp128_dict_entry(dict_slot + 9, 1, 2),
        GermanStr::from_fp128_dict_entry(dict_slot, oob_code, 2),
    ] {
        assert!(matches!(
            store.output_len(bad, &mut scratch),
            Err(DataFusionError::Execution(_))
        ));
    }
    assert_eq!(warm_entry.resolve_block_calls(), 0);
    assert_eq!(warm_entry.decoded_compressed_views(), 0);
}

/// Builds FP128 [`GermanStr`] winner keys for `winner_codes` from `warm_entry`.
///
/// # Panics
///
/// Panics if any winner code overflows `u32`.
fn build_fp128_winner_keys(
    warm_entry: &CachedFrontCodedFingerprintsEntry,
    dict_slot: u32,
    winner_codes: &[usize],
) -> Vec<crate::oracle::vortex_engine::german_str::GermanStr> {
    use crate::oracle::vortex_engine::german_str::GermanStr;

    winner_codes
        .iter()
        .map(|&code| {
            let code_u32 = u32::try_from(code).expect("code fits u32");
            warm_entry
                .table
                .fp128(code_u32)
                .map_or(GermanStr::NULL, |fp| {
                    GermanStr::from_fp128_dict_entry(dict_slot, code_u32, fp[1])
                })
        })
        .collect()
}

/// Asserts that the first column of `emitted[0]` matches `owned` at each code
/// in `winner_codes`, preserving `None` vs `Some("")`.
///
/// # Panics
///
/// Panics if the column is not a `StringArray` or any emitted value mismatches.
fn assert_emitted_winner_strings(
    emitted: &[RecordBatch],
    winner_codes: &[usize],
    owned: &[Option<String>],
) {
    let out_col = emitted[0]
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("StringArray");
    for (row_idx, &code) in winner_codes.iter().enumerate() {
        let actual = (!out_col.is_null(row_idx)).then(|| out_col.value(row_idx));
        assert_eq!(actual, owned[code].as_deref());
    }
}

/// Validates `StrStore::output_len`, invalid-coordinate rejection, and
/// `emit_admitted` winner sizing over `warm_entry`, asserting zero restart-block
/// resolutions and zero compressed view materializations before winner emission.
///
/// # Panics
///
/// Panics if registration, length sizing, winner emission, or output strings
/// fail verification.
fn verify_winner_sizing_and_emission(
    persisted: &vortex::array::ArrayRef,
    warm_entry: &Arc<CachedFrontCodedFingerprintsEntry>,
    owned: &[Option<String>],
    build_session: &VortexSession,
    pool_dyn: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use crate::oracle::vortex_engine::agg_state::{AggregateOutputMode, ScatterSpec};
    use crate::oracle::vortex_engine::german_str::{
        BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena, StrStore,
    };
    use crate::oracle::vortex_engine::key_layout::decode_german_str_array;
    use crate::oracle::vortex_engine::memory::IngestReservationPool;
    use crate::oracle::vortex_engine::merge::MergeContext;
    use crate::oracle::vortex_engine::output::emit_admitted;
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::MemoryConsumer;

    let reg = SharedBorrowedDictRegistry::new(pool_dyn, false);
    let dict_slot = reg
        .register_front_coded_fingerprints(persisted, Arc::clone(warm_entry), build_session)
        .expect("register fp128 dict");
    let frozen_dicts = reg.freeze().expect("freeze dicts");
    let arena = StrArena::new();
    let store = StrStore::single(frozen_dicts.as_slice(), arena.as_slice());

    let winner_codes = [0_usize, 1, 15, 33, 64, 129, 319, 511];
    let winner_keys = build_fp128_winner_keys(warm_entry, dict_slot, &winner_codes);
    assert_store_output_lens_without_resolution(
        &store,
        warm_entry,
        dict_slot,
        &winner_codes,
        &winner_keys,
        owned,
    );

    let out_schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let merge_ctx = MergeContext {
        aggs: &[],
        scatter_spec: &ScatterSpec::build(&[]),
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store: &store,
        hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        output_schema: &out_schema,
        ingest_res: &IngestReservationPool::default(),
    };
    let out_res = MemoryConsumer::new("g4_winner_emit").register(pool_dyn);
    let emitted = emit_admitted(
        Some(&out_res),
        &merge_ctx,
        winner_keys.len(),
        winner_keys.iter().copied(),
        &[],
        || {
            assert_eq!(warm_entry.resolve_block_calls(), 0);
            assert_eq!(warm_entry.decoded_compressed_views(), 0);
            let col = decode_german_str_array(&DataType::Utf8, &winner_keys, &store)?;
            Ok(vec![RecordBatch::try_new(
                Arc::clone(&out_schema),
                vec![col],
            )?])
        },
    )
    .expect("emit_admitted winners");
    assert_emitted_winner_strings(&emitted, &winner_codes, owned);
}

/// Builds the persisted nullable/empty/payload `OnPair`+`Pco` dictionary used
/// by `g4_front_coded_winner_sizing_without_expansion`.
///
/// # Panics
///
/// Panics if persistence fails.
async fn build_g4_winner_sizing_fixture(
    build_session: &VortexSession,
    cardinality: usize,
) -> (Vec<Option<String>>, vortex::array::ArrayRef) {
    let owned: Vec<Option<String>> = (0..cardinality)
        .map(|i| match i {
            0 | 33 => None,
            1 | 64 => Some(String::new()),
            _ => Some(format!(
                "https://winners.example.test/prefix/block-{:02}/entry-{i:04}-payload",
                i / 32
            )),
        })
        .collect();
    let refs: Vec<Option<&[u8]>> = owned
        .iter()
        .map(|s| s.as_deref().map(str::as_bytes))
        .collect();
    let persisted = persist_front_coded_onpair_pco(
        build_session,
        &refs,
        false,
        "warehouse/g4_winner_sizing/dict.vortex",
        77,
    )
    .await;
    (owned, persisted)
}

/// Verifies front-coded winner sizing via `CachedFrontCodedFingerprintsEntry::byte_len`,
/// `StrStore::output_len`, and `emit_admitted`:
/// - NULL entries stay distinct from valid zero-length `""` strings,
/// - length-only sizing over surviving FP128 winners performs zero payload
///   resolutions, zero restart-block decodes, and zero `FlatDict` expansions,
/// - invalid coordinates reject through `DataFusionError::Execution`,
/// - `byte_lengths` shares one `Arc<[u32]>` across warm cross-query reuse, and
/// - query-pool and metadata-ledger reservations settle cleanly to zero.
///
/// # Panics
///
/// Panics if byte lengths, zero-expansion counters, invalid-coordinate rejection,
/// winner emission, or reservation settlement fail.
#[tokio::test]
async fn g4_front_coded_winner_sizing_without_expansion() {
    use datafusion::execution::memory_pool::MemoryPool;

    const CARDINALITY: usize = 512;
    let build_session = oracle_vortex_session();
    let (owned, persisted) = build_g4_winner_sizing_fixture(&build_session, CARDINALITY).await;

    let oracle = crate::resources::OracleResources::for_test();
    let metadata = oracle.metadata();
    let ledger_baseline = metadata.process_memory_used_bytes();
    let file_cache = Arc::new(ImmutableFileCache::new(64 << 20, Some(metadata.clone())));
    let mut dict_map = HashMap::new();
    dict_map.insert(
        (
            ObjectIdentity::from_path("warehouse/g4_winner_sizing/dict.vortex", None),
            77_u32,
        ),
        (901_u32, 0_u32),
    );
    let shared_dict_map = Arc::new(RwLock::new(dict_map));

    let pool = RecordingMemoryPool::new(64 << 20);
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as Arc<dyn MemoryPool>;
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&pool_dyn)));
    let fc_cache = FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        Arc::clone(&attempt),
        Arc::clone(&shared_dict_map),
    )
    .with_metadata_resources(Some(metadata.clone()));

    let mut exec_ctx = build_session.create_execution_ctx();
    let cold_entry = fc_cache
        .decode_front_coded_fingerprints_sync(&persisted, &mut exec_ctx)
        .expect("cold fingerprint build");
    assert_eq!(cold_entry.byte_len(0), None);
    assert_eq!(cold_entry.byte_len(1), Some(0));
    for (idx, expected) in owned.iter().enumerate() {
        assert_eq!(cold_entry.byte_len(idx), expected.as_ref().map(String::len));
    }
    assert_eq!(cold_entry.byte_len(CARDINALITY), None);

    let warm_fc = FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        VortexAttemptContext::new(),
        Arc::clone(&shared_dict_map),
    )
    .with_metadata_resources(Some(metadata.clone()));
    let warm_entry = warm_fc
        .decode_front_coded_fingerprints_sync(&persisted, &mut exec_ctx)
        .expect("warm fingerprint hit");
    assert!(Arc::ptr_eq(
        cold_entry.byte_lengths(),
        warm_entry.byte_lengths()
    ));

    verify_winner_sizing_and_emission(&persisted, &warm_entry, &owned, &build_session, &pool_dyn);
    let hot_stats = file_cache.dict_hot_path_stats();
    assert_eq!(hot_stats.flat_dict_builds, 0);
    assert_eq!(hot_stats.direct_decode_payload_bytes, 0);

    drop(warm_entry);
    drop(cold_entry);
    drop(warm_fc);
    drop(fc_cache);
    file_cache.front_coded_fingerprints().clear();
    assert_eq!(pool.reserved(), 0);
    assert_eq!(metadata.process_memory_used_bytes(), ledger_baseline);

    verify_shared_lengths_resident_eviction_lifetime(
        &persisted,
        &owned,
        &file_cache,
        &shared_dict_map,
        &metadata,
        ledger_baseline,
        &mut exec_ctx,
    );
    verify_shared_lengths_resident_len_then_fp(
        &persisted,
        &owned,
        &file_cache,
        &shared_dict_map,
        &metadata,
        ledger_baseline,
        &mut exec_ctx,
    );
    verify_shared_lengths_refused_fp_then_len(&persisted, &owned, &shared_dict_map, &mut exec_ctx);
    verify_shared_lengths_refused_len_then_fp(&persisted, &owned, &shared_dict_map, &mut exec_ctx);
    verify_shared_lengths_tight_budget_handoff_no_double_charge(
        &persisted,
        &owned,
        &shared_dict_map,
        &mut exec_ctx,
    );
}

/// Asserts that `lengths` matches every expected byte length in `owned` (`0`
/// for NULLs, exact UTF-8 byte length for valid entries).
///
/// # Panics
///
/// Panics if length count or any entry's byte length mismatches `owned`.
fn assert_byte_lengths_match_owned(lengths: &[u32], owned: &[Option<String>]) {
    assert_eq!(lengths.len(), owned.len());
    for (idx, expected) in owned.iter().enumerate() {
        let want = expected.as_ref().map_or(0_usize, String::len);
        assert_eq!(lengths[idx] as usize, want, "byte length mismatch at {idx}");
    }
}

/// Shared segment-to-dictionary-key lookup map used across test sessions.
type SharedDictKeyMap = Arc<RwLock<HashMap<(ObjectIdentity, u32), (u32, u32)>>>;

/// Constructs a governed [`FrontCodedDictCache`] bound to a fresh 64 MiB
/// [`RecordingMemoryPool`] and `metadata`.
fn make_governed_fc_cache(
    file_cache: &Arc<ImmutableFileCache>,
    shared_dict_map: &SharedDictKeyMap,
    metadata: &OracleMetadataResources,
) -> (Arc<RecordingMemoryPool>, FrontCodedDictCache) {
    use datafusion::execution::memory_pool::MemoryPool;

    let pool = RecordingMemoryPool::new(64 << 20);
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&pool) as Arc<dyn MemoryPool>));
    let cache =
        FrontCodedDictCache::new(Arc::clone(file_cache), attempt, Arc::clone(shared_dict_map))
            .with_metadata_resources(Some(metadata.clone()));
    (pool, cache)
}

/// Verifies Fingerprints -> Lengths sharing with resident admission while BOTH
/// borrowers (`cold_fp` and `cached_lens`) are simultaneously live: query pool
/// releases the transferred length charge immediately (zero double reservation
/// across query + resident ledgers), resident eviction retains exact charges
/// while borrowers remain live, and both ledgers settle to zero on final drop.
///
/// # Panics
///
/// Panics if pointer sharing, simultaneous dual-ledger charges, retained
/// charges after eviction, byte lengths, or final zero settlement fail.
fn verify_shared_lengths_resident_eviction_lifetime(
    persisted: &vortex::array::ArrayRef,
    owned: &[Option<String>],
    file_cache: &Arc<ImmutableFileCache>,
    shared_dict_map: &SharedDictKeyMap,
    metadata: &OracleMetadataResources,
    ledger_baseline: u64,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use datafusion::execution::memory_pool::MemoryPool;
    use vortex::array::dtype::{DType, Nullability};

    let expected_len_bytes = owned.len() * std::mem::size_of::<u32>();
    let (fp_pool, fp_cache) = make_governed_fc_cache(file_cache, shared_dict_map, metadata);
    let cold_fp = fp_cache
        .decode_front_coded_fingerprints_sync(persisted, exec_ctx)
        .expect("cold fp build for resident eviction");
    let key = fp_cache
        .resolve_key_mapped(extract_segment_identity_from_array(persisted).expect("seg id"))
        .0;
    let resident_bytes_after_admit = file_cache.front_coded_fingerprints().resident_bytes();
    assert!(resident_bytes_after_admit > expected_len_bytes);
    assert_eq!(fp_pool.reserved(), 0, "transfer off query pool while live");
    assert_eq!(
        metadata
            .process_memory_used_bytes()
            .saturating_sub(ledger_baseline),
        u64::try_from(resident_bytes_after_admit).expect("fits u64"),
    );

    let (len_pool, len_cache) = make_governed_fc_cache(file_cache, shared_dict_map, metadata);
    let len_arr = len_cache
        .decode_front_coded_lengths_sync(
            key,
            FrontCodedLengthDemand::ByteLengthsAndEmptiness,
            persisted.clone(),
            DType::Utf8(Nullability::Nullable),
            exec_ctx,
        )
        .expect("lengths sharing resident ChargedByteLengths");
    let cached_lens = extract_front_coded_lengths(&len_arr).expect("extract lengths");
    assert!(Arc::ptr_eq(
        cold_fp.charged_byte_lengths(),
        cached_lens.charged_byte_lengths()
    ));
    assert_eq!(fp_pool.reserved(), 0);
    let max_entry_len = owned
        .iter()
        .filter_map(|s| s.as_ref().map(String::len))
        .max()
        .unwrap_or(0);
    let expected_len_only_bytes = std::mem::size_of::<CachedFrontCodedLengths>()
        + owned.len() * std::mem::size_of::<vortex::array::arrays::varbinview::BinaryView>()
        + owned.len().div_ceil(8)
        + max_entry_len.max(1);
    assert_eq!(
        len_pool.reserved(),
        expected_len_only_bytes,
        "length borrower sharing resident ChargedByteLengths must charge only views/mask/backing without n*4 byte lengths"
    );
    assert_eq!(
        metadata
            .process_memory_used_bytes()
            .saturating_sub(ledger_baseline),
        u64::try_from(resident_bytes_after_admit).expect("fits u64"),
    );
    assert_byte_lengths_match_owned(cached_lens.byte_lengths(), owned);

    // Evict resident cache while BOTH borrowers remain live, then drop `cold_fp`.
    file_cache.front_coded_fingerprints().clear();
    assert_eq!(file_cache.front_coded_fingerprints().resident_bytes(), 0);
    drop(cold_fp);
    assert_eq!(fp_pool.reserved(), 0);
    assert_eq!(
        metadata
            .process_memory_used_bytes()
            .saturating_sub(ledger_baseline),
        u64::try_from(expected_len_bytes).expect("fits u64"),
    );
    assert_byte_lengths_match_owned(cached_lens.byte_lengths(), owned);

    drop(cached_lens);
    drop(len_arr);
    drop(len_cache);
    drop(fp_cache);
    assert_eq!(len_pool.reserved(), 0);
    assert_eq!(metadata.process_memory_used_bytes(), ledger_baseline);
}

/// Verifies Lengths -> Fingerprints sharing when resident admission succeeds
/// while the length producer is STILL LIVE: transferring the shared
/// [`ChargedByteLengths`] owner atomically releases `n * 4` bytes from the
/// producing query pool and moves ownership onto `OracleMetadataResources`
/// with zero double reservation across simultaneous borrowers.
///
/// # Panics
///
/// Panics if shared pointer identity, dual-ledger transfer, post-eviction
/// retention, or zero final settlement fail.
fn verify_shared_lengths_resident_len_then_fp(
    persisted: &vortex::array::ArrayRef,
    owned: &[Option<String>],
    file_cache: &Arc<ImmutableFileCache>,
    shared_dict_map: &SharedDictKeyMap,
    metadata: &OracleMetadataResources,
    ledger_baseline: u64,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use datafusion::execution::memory_pool::MemoryPool;
    use vortex::array::dtype::{DType, Nullability};

    let expected_len_bytes = owned.len() * std::mem::size_of::<u32>();
    let pool = RecordingMemoryPool::new(64 << 20);
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&pool) as Arc<dyn MemoryPool>));
    let fc = FrontCodedDictCache::new(Arc::clone(file_cache), attempt, Arc::clone(shared_dict_map))
        .with_metadata_resources(Some(metadata.clone()));
    let key = fc
        .resolve_key_mapped(extract_segment_identity_from_array(persisted).expect("seg id"))
        .0;

    // 1. Build lengths first: query pool owns `len_only_overhead + n * 4`, resident ledger is 0.
    let len_arr = fc
        .decode_front_coded_lengths_sync(
            key,
            FrontCodedLengthDemand::ByteLengthsAndEmptiness,
            persisted.clone(),
            DType::Utf8(Nullability::Nullable),
            exec_ctx,
        )
        .expect("lengths first build");
    let len = extract_front_coded_lengths(&len_arr).expect("extract lengths");
    let pool_before_fp = pool.reserved();
    assert!(pool_before_fp >= expected_len_bytes);
    let len_only_overhead = pool_before_fp - expected_len_bytes;
    assert_eq!(metadata.process_memory_used_bytes(), ledger_baseline);

    // 2. While `len` is STILL LIVE, build fingerprints with resident admission:
    //    shared `ChargedByteLengths` transfers charge from query pool -> resident ledger.
    let fp = fc
        .decode_front_coded_fingerprints_sync(persisted, exec_ctx)
        .expect("fp build sharing live lengths");
    assert!(Arc::ptr_eq(
        len.charged_byte_lengths(),
        fp.charged_byte_lengths()
    ));
    let resident_bytes = file_cache.front_coded_fingerprints().resident_bytes();
    assert_eq!(
        pool.reserved(),
        len_only_overhead,
        "transferring shared ChargedByteLengths to resident must immediately release n*4 from query pool"
    );
    assert_eq!(
        metadata
            .process_memory_used_bytes()
            .saturating_sub(ledger_baseline),
        u64::try_from(resident_bytes).expect("fits u64"),
        "resident metadata ledger must hold admitted entry + transferred byte_lengths exactly once"
    );

    // 3. Evict resident cache and drop `fp` while `len` remains live -> ledger holds exact n*4.
    file_cache.front_coded_fingerprints().clear();
    drop(fp);
    assert_eq!(pool.reserved(), len_only_overhead);
    assert_eq!(
        metadata
            .process_memory_used_bytes()
            .saturating_sub(ledger_baseline),
        u64::try_from(expected_len_bytes).expect("fits u64")
    );
    assert_byte_lengths_match_owned(len.byte_lengths(), owned);

    drop(len);
    drop(len_arr);
    drop(fc);
    assert_eq!(pool.reserved(), 0);
    assert_eq!(metadata.process_memory_used_bytes(), ledger_baseline);
}

/// Builds an [`OracleMetadataResources`] instance whose full metadata headroom
/// is held by the returned guard so cross-query resident admission refuses.
///
/// # Panics
///
/// Panics if snapshotting or exhausting metadata headroom fails.
fn make_exhausted_metadata_resources() -> (OracleMetadataResources, MetadataReservation) {
    let oracle = crate::resources::OracleResources::for_test();
    let tight_meta = oracle.metadata();
    let snap = tight_meta.snapshot().expect("tight metadata snapshot");
    let headroom = snap
        .plan
        .managed_memory_bytes
        .saturating_sub(snap.governed_memory_used_bytes);
    let exhaust = tight_meta
        .try_reserve_metadata(headroom)
        .expect("exhaust metadata headroom so resident admission refuses");
    (tight_meta, exhaust)
}

/// Verifies Fingerprints -> Lengths sharing when resident metadata admission
/// is refused and the fingerprint producer drops while the length consumer
/// remains live.
///
/// # Panics
///
/// Panics if resident admission succeeds, pointer sharing fails, producer drop
/// releases the shared byte-length charge prematurely, or final settlement is
/// non-zero.
fn verify_shared_lengths_refused_fp_then_len(
    persisted: &vortex::array::ArrayRef,
    owned: &[Option<String>],
    shared_dict_map: &SharedDictKeyMap,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use datafusion::execution::memory_pool::MemoryPool;
    use vortex::array::dtype::{DType, Nullability};

    let expected_len_bytes = owned.len() * std::mem::size_of::<u32>();
    let (tight_meta, _exhaust_meta) = make_exhausted_metadata_resources();
    let file_cache = Arc::new(ImmutableFileCache::new(64 << 20, Some(tight_meta.clone())));
    let pool = RecordingMemoryPool::new(64 << 20);
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&pool) as Arc<dyn MemoryPool>));
    let fc = FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        attempt,
        Arc::clone(shared_dict_map),
    )
    .with_metadata_resources(Some(tight_meta));
    let key = fc
        .resolve_key_mapped(extract_segment_identity_from_array(persisted).expect("seg id"))
        .0;

    let fp = fc
        .decode_front_coded_fingerprints_sync(persisted, exec_ctx)
        .expect("order A fp build");
    assert_eq!(file_cache.front_coded_fingerprints().resident_bytes(), 0);
    let pool_after_fp = pool.reserved();
    let len_arr = fc
        .decode_front_coded_lengths_sync(
            key,
            FrontCodedLengthDemand::ByteLengthsAndEmptiness,
            persisted.clone(),
            DType::Utf8(Nullability::Nullable),
            exec_ctx,
        )
        .expect("order A lengths build");
    let len = extract_front_coded_lengths(&len_arr).expect("extract order A lengths");
    assert!(Arc::ptr_eq(
        fp.charged_byte_lengths(),
        len.charged_byte_lengths()
    ));
    let len_only_delta = pool.reserved().saturating_sub(pool_after_fp);
    drop(fp);
    assert_eq!(
        pool.reserved(),
        len_only_delta.saturating_add(expected_len_bytes),
        "dropping fingerprint producer must retain shared byte_lengths charge while lengths consumer is live"
    );
    assert_byte_lengths_match_owned(len.byte_lengths(), owned);
    drop(len);
    drop(len_arr);
    drop(fc);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies Lengths -> Fingerprints sharing when resident metadata admission
/// is refused and the length producer drops while the fingerprint consumer
/// remains live.
///
/// # Panics
///
/// Panics if resident admission succeeds, pointer sharing fails, producer drop
/// releases the shared byte-length charge prematurely, or final settlement is
/// non-zero.
fn verify_shared_lengths_refused_len_then_fp(
    persisted: &vortex::array::ArrayRef,
    owned: &[Option<String>],
    shared_dict_map: &SharedDictKeyMap,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use datafusion::execution::memory_pool::MemoryPool;
    use vortex::array::dtype::{DType, Nullability};

    let expected_len_bytes = owned.len() * std::mem::size_of::<u32>();
    let (tight_meta, _exhaust_meta) = make_exhausted_metadata_resources();
    let file_cache = Arc::new(ImmutableFileCache::new(64 << 20, Some(tight_meta.clone())));
    let pool = RecordingMemoryPool::new(64 << 20);
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(Arc::clone(&pool) as Arc<dyn MemoryPool>));
    let fc = FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        attempt,
        Arc::clone(shared_dict_map),
    )
    .with_metadata_resources(Some(tight_meta));
    let key = fc
        .resolve_key_mapped(extract_segment_identity_from_array(persisted).expect("seg id"))
        .0;

    let len_arr = fc
        .decode_front_coded_lengths_sync(
            key,
            FrontCodedLengthDemand::ByteLengthsAndEmptiness,
            persisted.clone(),
            DType::Utf8(Nullability::Nullable),
            exec_ctx,
        )
        .expect("order B lengths build");
    let len = extract_front_coded_lengths(&len_arr).expect("extract order B lengths");
    let pool_after_len = pool.reserved();
    let fp = fc
        .decode_front_coded_fingerprints_sync(persisted, exec_ctx)
        .expect("order B fp build");
    assert_eq!(file_cache.front_coded_fingerprints().resident_bytes(), 0);
    assert!(Arc::ptr_eq(
        len.charged_byte_lengths(),
        fp.charged_byte_lengths()
    ));
    let fp_only_delta = pool.reserved().saturating_sub(pool_after_len);
    drop(len);
    drop(len_arr);
    assert_eq!(
        pool.reserved(),
        fp_only_delta.saturating_add(expected_len_bytes),
        "dropping lengths producer must retain shared byte_lengths charge while fingerprint consumer is live"
    );
    for (idx, expected) in owned.iter().enumerate() {
        assert_eq!(fp.byte_len(idx), expected.as_ref().map(String::len));
    }
    drop(fp);
    drop(fc);
    assert_eq!(pool.reserved(), 0);
}

/// Measures the exact resident metadata footprint (`entry_only + map_growth`,
/// excluding `byte_lengths_bytes`) for admitting `persisted` into an empty
/// [`FrontCodedFingerprintsStore`].
fn measure_resident_entry_and_map_bytes(
    persisted: &vortex::array::ArrayRef,
    expected_len_bytes: usize,
    shared_dict_map: &SharedDictKeyMap,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> usize {
    let oracle = crate::resources::OracleResources::for_test();
    let metadata = oracle.metadata();
    let file_cache = Arc::new(ImmutableFileCache::new(64 << 20, Some(metadata.clone())));
    let (_pool, fc) = make_governed_fc_cache(&file_cache, shared_dict_map, &metadata);
    let fp = fc
        .decode_front_coded_fingerprints_sync(persisted, exec_ctx)
        .expect("baseline resident admit");
    let total_resident = file_cache.front_coded_fingerprints().resident_bytes();
    drop(fp);
    drop(fc);
    file_cache.front_coded_fingerprints().clear();
    assert!(total_resident > expected_len_bytes);
    total_resident - expected_len_bytes
}

/// Builds a live `(len_arr, len, fp)` pair sharing one `Query`-owned
/// [`ChargedByteLengths`] on `oracle`'s real [`GovernedMemoryView`] query pool
/// (the same [`BifrostResourceGovernor`] backing `oracle.metadata()`).
fn build_same_governor_query_lengths_and_fp(
    oracle: &crate::resources::OracleResources,
    persisted: &vortex::array::ArrayRef,
    shared_dict_map: &SharedDictKeyMap,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> (
    crate::resources::OracleQueryResources,
    Arc<ImmutableFileCache>,
    FrontCodedDictCache,
    FlatDictKey,
    vortex::array::ArrayRef,
    Arc<CachedFrontCodedLengths>,
    Arc<CachedFrontCodedFingerprintsEntry>,
) {
    use vortex::array::dtype::{DType, Nullability};

    let metadata = oracle.metadata();
    let query = oracle
        .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
            wyrd_spec::vala::api::QueryClass::Interactive,
            1,
        ))
        .expect("acquire interactive query");
    let query_pool = Arc::clone(query.execution().memory_pool());
    let file_cache = Arc::new(ImmutableFileCache::new(64 << 20, Some(metadata)));
    let attempt = VortexAttemptContext::new();
    attempt.bind(None, Some(query_pool));
    let fc = FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        attempt,
        Arc::clone(shared_dict_map),
    );
    let key = fc
        .resolve_key_mapped(extract_segment_identity_from_array(persisted).expect("seg id"))
        .0;
    let len_arr = fc
        .decode_front_coded_lengths_sync(
            key,
            FrontCodedLengthDemand::ByteLengthsAndEmptiness,
            persisted.clone(),
            DType::Utf8(Nullability::Nullable),
            exec_ctx,
        )
        .expect("query lengths build");
    let len = extract_front_coded_lengths(&len_arr).expect("extract lengths");
    let fp = fc
        .decode_front_coded_fingerprints_sync(persisted, exec_ctx)
        .expect("query fp build");
    assert!(Arc::ptr_eq(
        len.charged_byte_lengths(),
        fp.charged_byte_lengths()
    ));
    assert!(!fp.charged_byte_lengths().is_resident());
    (query, file_cache, fc, key, len_arr, len, fp)
}

/// Verifies the tight-budget success path where remaining headroom equals
/// `entry_and_map_bytes` (`0` extra bytes for a second `byte_lengths_bytes`
/// copy), proving atomic in-place handoff succeeds with zero peak spike.
fn verify_tight_handoff_succeeds_without_double_charge(
    persisted: &vortex::array::ArrayRef,
    owned: &[Option<String>],
    shared_dict_map: &SharedDictKeyMap,
    expected_len_bytes: usize,
    entry_and_map_bytes: usize,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    let oracle = crate::resources::OracleResources::for_test();
    let metadata = oracle.metadata();
    let (query, file_cache, fc, key, len_arr, len, fp) =
        build_same_governor_query_lengths_and_fp(&oracle, persisted, shared_dict_map, exec_ctx);
    let query_pool = Arc::clone(query.execution().memory_pool());
    let snap = metadata.snapshot().expect("tight handoff snapshot");
    let free = snap
        .plan
        .managed_memory_bytes
        .saturating_sub(snap.governed_memory_used_bytes);
    let exhaust = metadata
        .try_reserve_metadata(free.saturating_sub(entry_and_map_bytes))
        .expect("pin headroom to exact entry_and_map_bytes");
    let used_before = metadata.process_memory_used_bytes();
    let query_before = query_pool.reserved();

    let resident = file_cache
        .front_coded_fingerprints()
        .insert_governed(key, &fp, &metadata, 0)
        .expect("in-place handoff must succeed with 0 extra byte_lengths headroom");
    let expected_after = used_before
        .checked_add(u64::try_from(entry_and_map_bytes).expect("fits u64"))
        .expect("u64 add");
    assert!(fp.charged_byte_lengths().is_resident());
    assert_eq!(
        query_pool.reserved(),
        query_before - expected_len_bytes,
        "query pool must immediately release transferred byte_lengths"
    );
    assert_eq!(metadata.process_memory_used_bytes(), expected_after);
    assert_eq!(
        metadata.process_memory_peak_bytes(),
        expected_after,
        "process memory peak must show zero transient 2x byte_lengths spike"
    );
    assert_byte_lengths_match_owned(len.byte_lengths(), owned);

    drop(resident);
    file_cache.front_coded_fingerprints().clear();
    drop(fp);
    drop(len);
    drop(len_arr);
    drop(fc);
    drop(exhaust);
    assert_eq!(query_pool.reserved(), 0);
    assert_eq!(metadata.process_memory_used_bytes(), 0);
}

/// Verifies that resident admission refusal under headroom 1 byte below
/// `entry_and_map_bytes` leaves query ownership on [`ChargedByteLengths`]
/// completely intact until the last query borrower drops.
fn verify_tight_handoff_refusal_preserves_query_ownership(
    persisted: &vortex::array::ArrayRef,
    owned: &[Option<String>],
    shared_dict_map: &SharedDictKeyMap,
    expected_len_bytes: usize,
    entry_and_map_bytes: usize,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    let oracle = crate::resources::OracleResources::for_test();
    let metadata = oracle.metadata();
    let (query, file_cache, fc, key, len_arr, len, fp) =
        build_same_governor_query_lengths_and_fp(&oracle, persisted, shared_dict_map, exec_ctx);
    let query_pool = Arc::clone(query.execution().memory_pool());
    let snap = metadata.snapshot().expect("tight refusal snapshot");
    let free = snap
        .plan
        .managed_memory_bytes
        .saturating_sub(snap.governed_memory_used_bytes);
    let exhaust = metadata
        .try_reserve_metadata(free.saturating_sub(entry_and_map_bytes - 1))
        .expect("pin headroom 1 byte short of admission");
    let used_before = metadata.process_memory_used_bytes();
    let query_before = query_pool.reserved();

    assert!(
        file_cache
            .front_coded_fingerprints()
            .insert_governed(key, &fp, &metadata, 0)
            .is_none(),
        "admission must refuse when entry_and_map_bytes cannot fit"
    );
    assert!(!fp.charged_byte_lengths().is_resident());
    assert_eq!(query_pool.reserved(), query_before);
    assert_eq!(metadata.process_memory_used_bytes(), used_before);
    assert_eq!(file_cache.front_coded_fingerprints().resident_bytes(), 0);

    drop(fp);
    assert!(
        query_pool.reserved() >= expected_len_bytes,
        "refusal must preserve query ownership of byte_lengths while live length borrower remains"
    );
    assert_byte_lengths_match_owned(len.byte_lengths(), owned);
    drop(len);
    drop(len_arr);
    drop(fc);
    drop(exhaust);
    assert_eq!(query_pool.reserved(), 0);
    assert_eq!(metadata.process_memory_used_bytes(), 0);
}

/// Verifies that promoting [`ChargedByteLengths`] from a real query
/// [`GovernedMemoryView`] to resident [`OracleMetadataResources`] on the same
/// governor performs an atomic in-place handoff requiring `0` additional
/// `byte_lengths` headroom (strictly `< 2 * byte_lengths_bytes`, zero transient
/// double-charge spike on `process_memory_peak_bytes`), and that refusal under
/// insufficient headroom leaves query ownership completely intact.
///
/// # Panics
///
/// Panics if tight-budget handoff fails, if `process_memory_peak_bytes` shows
/// any transient double-charge, if refusal mutates query ownership, or if
/// ledgers fail to settle to zero.
fn verify_shared_lengths_tight_budget_handoff_no_double_charge(
    persisted: &vortex::array::ArrayRef,
    owned: &[Option<String>],
    shared_dict_map: &SharedDictKeyMap,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    let expected_len_bytes = owned.len() * std::mem::size_of::<u32>();
    let entry_and_map_bytes = measure_resident_entry_and_map_bytes(
        persisted,
        expected_len_bytes,
        shared_dict_map,
        exec_ctx,
    );
    verify_tight_handoff_succeeds_without_double_charge(
        persisted,
        owned,
        shared_dict_map,
        expected_len_bytes,
        entry_and_map_bytes,
        exec_ctx,
    );
    verify_tight_handoff_refusal_preserves_query_ownership(
        persisted,
        owned,
        shared_dict_map,
        expected_len_bytes,
        entry_and_map_bytes,
        exec_ctx,
    );
}

/// Builds a 256-entry `OnPair`+`Pco` front-coded dictionary (8 restart blocks,
/// with larger 512-byte payloads in block 7) and a matching fingerprint table
/// bound to `pool` with governed `RestartBlockMemo`.
fn make_governed_onpair_pco_entry(
    persisted: &vortex::array::ArrayRef,
    owned: &[String],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> CachedFrontCodedFingerprintsEntry {
    use datafusion::execution::memory_pool::MemoryConsumer;

    let fps: Vec<[u64; 2]> = owned.iter().map(|s| fp128_bytes(s.as_bytes())).collect();
    let entry = CachedFrontCodedFingerprintsEntry::new_for_test(
        crate::storage::file_cache::DictFingerprintTable {
            fingerprints: fps.into_boxed_slice(),
            validity: None,
        },
        persisted.clone(),
    )
    .with_pool_for_test(Arc::clone(pool));
    let memo_res =
        MemoryConsumer::new("bifrost-vortex-front-coded-restart-memo-test").register(pool);
    *entry.block_memo.lock().expect("memo lock") =
        RestartBlockMemo::with_reservation(Some(memo_res));
    entry
}

/// Persists a 256-entry `OnPair`+`Pco` front-coded dictionary whose first 7
/// blocks hold ~72-byte strings and whose 8th block holds ~512-byte strings.
async fn build_optional_retention_onpair_fixture(
    session: &VortexSession,
    path: &'static str,
    seg_id: u32,
    tag: &str,
) -> (Vec<String>, vortex::array::ArrayRef) {
    let owned: Vec<String> = (0..256_usize)
        .map(|i| {
            if i >= 224 {
                format!(
                    "https://evict.example.test/{tag}/wide-{i:04}-{}",
                    "x".repeat(480)
                )
            } else {
                format!(
                    "https://ret.example.test/{tag}/blk-{:02}/item-{i:04}-payload",
                    i / 32
                )
            }
        })
        .collect();
    let refs: Vec<Option<&[u8]>> = owned.iter().map(|s| Some(s.as_bytes())).collect();
    let persisted = persist_front_coded_onpair_pco(session, &refs, false, path, seg_id).await;
    (owned, persisted)
}

/// Pins all but `leave_free` bytes of `pool` (capacity `pool_cap`) in a single
/// external [`MemoryReservation`].
fn pin_pool_headroom(
    pool: &Arc<RecordingMemoryPool>,
    pool_cap: usize,
    leave_free: usize,
) -> datafusion::execution::memory_pool::MemoryReservation {
    use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool};

    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(pool) as Arc<dyn MemoryPool>;
    let pin = MemoryConsumer::new("test-headroom-pin").register(&pool_dyn);
    let free = pool_cap.saturating_sub(pool.reserved());
    let to_pin = free.saturating_sub(leave_free);
    pin.try_grow(to_pin).expect("pin pool headroom");
    pin
}

/// Resolves `code` from `entry` via `scratch` and asserts it matches `owned[code]`.
fn assert_resolve_eq(
    entry: &CachedFrontCodedFingerprintsEntry,
    owned: &[String],
    code: u32,
    scratch: &mut FrontCodedResolveScratch,
) {
    entry
        .with_resolved_entry_bytes(code, scratch, |opt| {
            assert_eq!(opt, Some(owned[code as usize].as_bytes()));
        })
        .unwrap_or_else(|e| panic!("resolve code {code} failed: {e}"));
}

/// Asserts `scratch` holds zero `PcoScratchPool` and zero parked recycler buffers.
fn assert_no_pco_pool(scratch: &FrontCodedResolveScratch) {
    assert!(!scratch.has_pco_scratch_pool());
    assert_eq!(scratch.optional_reserved_bytes(), 0);
    assert_eq!(scratch.recycler_bytes().0, 0);
}

/// Verifies optional + mandatory refusal leave zero PCO scratch pool or parked buffers.
fn verify_pco_scratch_pool_refusal(persisted: &vortex::array::ArrayRef, owned: &[String]) {
    use datafusion::execution::memory_pool::MemoryPool;

    let tight_ok = RecordingMemoryPool::new(1_024);
    let tight_ok_dyn: Arc<dyn MemoryPool> = Arc::clone(&tight_ok) as Arc<dyn MemoryPool>;
    let tight_entry = make_governed_onpair_pco_entry(persisted, owned, &tight_ok_dyn);
    let mut tight_scratch = tight_entry.resolution_scratch();
    for &code in &[10_u32, 42_u32] {
        assert_resolve_eq(&tight_entry, owned, code, &mut tight_scratch);
        assert_no_pco_pool(&tight_scratch);
    }
    drop((tight_scratch, tight_entry));
    assert_eq!(tight_ok.reserved(), 0);

    let tiny_pool = RecordingMemoryPool::new(256);
    let tiny_dyn: Arc<dyn MemoryPool> = Arc::clone(&tiny_pool) as Arc<dyn MemoryPool>;
    let tiny_entry = make_governed_onpair_pco_entry(persisted, owned, &tiny_dyn);
    let mut tiny_scratch = tiny_entry.resolution_scratch();
    let err = tiny_entry
        .with_resolved_entry_bytes(10, &mut tiny_scratch, |_| ())
        .expect_err("256-byte pool must refuse 512-byte transient view decode");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_no_pco_pool(&tiny_scratch);
    assert_eq!(tiny_pool.reserved(), 0);
    drop((tiny_scratch, tiny_entry));
    assert_eq!(tiny_pool.reserved(), 0);
}

/// Verifies warm `PcoScratchPool` + recycler eviction releases both completely.
fn verify_pco_scratch_pool_eviction(
    persisted: &vortex::array::ArrayRef,
    owned: &[String],
    expected_opt: usize,
) {
    use datafusion::execution::memory_pool::MemoryPool;

    let evict_cap = expected_opt + 16 * 1024;
    let evict_pool = RecordingMemoryPool::new(evict_cap);
    let evict_dyn: Arc<dyn MemoryPool> = Arc::clone(&evict_pool) as Arc<dyn MemoryPool>;
    let evict_entry = make_governed_onpair_pco_entry(persisted, owned, &evict_dyn);
    let mut evict_scratch = evict_entry.resolution_scratch();
    for &code in &[10_u32, 42_u32] {
        assert_resolve_eq(&evict_entry, owned, code, &mut evict_scratch);
    }
    assert!(evict_scratch.has_pco_scratch_pool());
    assert!(evict_scratch.recycler_bytes().0 > 0);
    let pin = pin_pool_headroom(&evict_pool, evict_cap, 200);
    assert_resolve_eq(&evict_entry, owned, 224, &mut evict_scratch);
    assert_no_pco_pool(&evict_scratch);
    drop((pin, evict_scratch, evict_entry));
    assert_eq!(evict_pool.reserved(), 0);
}

/// Verifies `PcoScratchPool` retention is explicitly charged under the query
/// memory pool when admitted, never pre-attached before consumer completion,
/// and completely detached/released on both admission refusal and eviction so
/// zero uncharged live memory survives.
#[tokio::test]
async fn front_coded_pco_scratch_pool_charged_and_released_on_refusal_and_eviction() {
    use datafusion::execution::memory_pool::MemoryPool;

    let session = oracle_vortex_session();
    let (owned, persisted) = build_optional_retention_onpair_fixture(
        &session,
        "warehouse/fc_restart/pco_pool_accounting.vortex",
        81,
        "pco-acct",
    )
    .await;

    let gen_pool = RecordingMemoryPool::new(64 << 20);
    let gen_dyn: Arc<dyn MemoryPool> = Arc::clone(&gen_pool) as Arc<dyn MemoryPool>;
    let entry = make_governed_onpair_pco_entry(&persisted, &owned, &gen_dyn);
    let mut scratch = entry.resolution_scratch();
    assert_no_pco_pool(&scratch);

    let mut reserved_during_consumer = 0_usize;
    entry
        .with_resolved_entry_bytes(10, &mut scratch, |opt| {
            assert_eq!(opt, Some(owned[10].as_bytes()));
            reserved_during_consumer = gen_pool.reserved();
        })
        .expect("cold resolve on generous pool");
    assert!(reserved_during_consumer < PCO_SCRATCH_POOL_RETAINED_BYTES);
    let (_, delta_req) = scratch.recycler_bytes();
    assert!(delta_req > 0);
    let expected_opt = delta_req.next_power_of_two() + PCO_SCRATCH_POOL_RETAINED_BYTES;
    assert!(scratch.has_pco_scratch_pool());
    assert_eq!(scratch.optional_reserved_bytes(), expected_opt);
    assert!(gen_pool.reserved() >= expected_opt + scratch.allocated_bytes());

    assert_resolve_eq(&entry, &owned, 42, &mut scratch);
    let (parked_warm, _) = scratch.recycler_bytes();
    assert!(parked_warm > 0);
    assert!(scratch.optional_reserved_bytes() >= parked_warm + PCO_SCRATCH_POOL_RETAINED_BYTES);
    drop((scratch, entry));
    assert_eq!(gen_pool.reserved(), 0);

    verify_pco_scratch_pool_refusal(&persisted, &owned);
    verify_pco_scratch_pool_eviction(&persisted, &owned, expected_opt);
}

/// Verifies that warm optional retention on an active enclosing scratch, an
/// idle sibling scratch, a nested cross-entry scratch, or an idle cross-entry
/// scratch is reclaimed before any mandatory decode fails with OOM, settling
/// cleanly to zero on drop.
fn verify_warm_optional_reclaim_across_nested_and_sibling_scratches(
    persisted_a: &vortex::array::ArrayRef,
    owned_a: &[String],
    persisted_b: &vortex::array::ArrayRef,
    owned_b: &[String],
    optional_reserve: usize,
) {
    use datafusion::execution::memory_pool::MemoryPool;

    let pool_cap = optional_reserve.saturating_mul(2).saturating_add(64 * 1024);
    let pool = RecordingMemoryPool::new(pool_cap);
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as Arc<dyn MemoryPool>;
    let entry_a = make_governed_onpair_pco_entry(persisted_a, owned_a, &pool_dyn);
    let entry_b = make_governed_onpair_pco_entry(persisted_b, owned_b, &pool_dyn);
    let mut scratch_a = entry_a.resolution_scratch();
    let mut scratch_b = entry_a.resolution_scratch();

    // A. Warm `scratch_a` nested with cold `scratch_b` on same entry.
    assert_resolve_eq(&entry_a, owned_a, 10, &mut scratch_a);
    assert!(scratch_a.has_pco_scratch_pool());
    assert!(scratch_a.optional_reserved_bytes() >= optional_reserve);
    let pin = pin_pool_headroom(&pool, pool_cap, 128);
    let nested_ok = entry_a
        .with_resolved_entry_bytes(10, &mut scratch_a, |opt_a| {
            assert_eq!(opt_a, Some(owned_a[10].as_bytes()));
            entry_a.with_resolved_entry_bytes(74, &mut scratch_b, |opt_b| {
                assert_eq!(opt_b, Some(owned_a[74].as_bytes()));
                opt_a != opt_b
            })
        })
        .expect("outer warm resolve")
        .expect("nested cold resolve must reclaim outer scratch optional credit");
    assert!(nested_ok);
    assert!(!scratch_a.has_pco_scratch_pool());
    assert_eq!(scratch_a.optional_reserved_bytes(), 0);
    assert_eq!(scratch_a.recycler_bytes().0, 0);
    drop(pin);

    // B. Idle warm sibling `scratch_b` reclaimed by fresh `scratch_c` (countwalk pattern).
    assert_resolve_eq(&entry_a, owned_a, 100, &mut scratch_b);
    assert!(scratch_b.has_pco_scratch_pool());
    let pin_b = pin_pool_headroom(&pool, pool_cap, 128);
    let mut scratch_c = entry_a.resolution_scratch();
    assert_resolve_eq(&entry_a, owned_a, 135, &mut scratch_c);
    assert_eq!(scratch_b.optional_reserved_bytes(), 0);
    assert_eq!(scratch_b.recycler_bytes().0, 0);
    drop((pin_b, scratch_c));
    assert_resolve_eq(&entry_a, owned_a, 100, &mut scratch_b);

    // C. Cross-entry nested warm `scratch_a` (entry_a) -> cold `scratch_d` (entry_b).
    assert_resolve_eq(&entry_a, owned_a, 165, &mut scratch_a);
    assert!(scratch_a.has_pco_scratch_pool());
    let pin_c = pin_pool_headroom(&pool, pool_cap, 128);
    let mut scratch_d = entry_b.resolution_scratch();
    let cross_ok = entry_a
        .with_resolved_entry_bytes(165, &mut scratch_a, |opt_a| {
            assert_eq!(opt_a, Some(owned_a[165].as_bytes()));
            entry_b.with_resolved_entry_bytes(74, &mut scratch_d, |opt_b| {
                assert_eq!(opt_b, Some(owned_b[74].as_bytes()));
                opt_a != opt_b
            })
        })
        .expect("outer cross-entry resolve")
        .expect("nested cross-entry cold resolve must reclaim enclosing frame optional credit");
    assert!(cross_ok);
    assert!(!scratch_a.has_pco_scratch_pool());
    assert_eq!(scratch_a.optional_reserved_bytes(), 0);
    drop((pin_c, scratch_b, scratch_a, entry_a));

    // D. Idle cross-entry warm `scratch_d` (entry_b) -> cold `scratch_e` (fresh entry_a).
    let entry_a_cold = make_governed_onpair_pco_entry(persisted_a, owned_a, &pool_dyn);
    assert_eq!(entry_a_cold.memo_charged_bytes(), 0);
    assert_resolve_eq(&entry_b, owned_b, 135, &mut scratch_d);
    assert_resolve_eq(&entry_b, owned_b, 165, &mut scratch_d);
    assert!(scratch_d.has_pco_scratch_pool());
    assert!(scratch_d.optional_reserved_bytes() >= optional_reserve);
    assert!(scratch_d.recycler_bytes().0 > 0);
    let pin_d = pin_pool_headroom(&pool, pool_cap, 128);
    let mut scratch_e = entry_a_cold.resolution_scratch();
    assert_resolve_eq(&entry_a_cold, owned_a, 195, &mut scratch_e);
    assert_eq!(scratch_d.optional_reserved_bytes(), 0);
    assert_eq!(scratch_d.recycler_bytes().0, 0);
    drop((pin_d, scratch_e, scratch_d, entry_b, entry_a_cold));
    assert_eq!(pool.reserved(), 0);
}

/// Measures the warm optional reserve requirement on `persisted` and verifies
/// simultaneous cold resolutions succeed under a tight grant excluding it.
fn verify_simultaneous_cold_resolve_under_tight_grant(
    persisted: &vortex::array::ArrayRef,
    owned: &[String],
) -> usize {
    use datafusion::execution::memory_pool::MemoryPool;
    use vortex::array::arrays::varbinview::BinaryView;
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

    let probe_pool = RecordingMemoryPool::new(64 << 20);
    let probe_dyn: Arc<dyn MemoryPool> = Arc::clone(&probe_pool) as Arc<dyn MemoryPool>;
    let probe_entry = make_governed_onpair_pco_entry(persisted, owned, &probe_dyn);
    let mut probe_scratch = probe_entry.resolution_scratch();
    probe_entry
        .with_resolved_entry_bytes(10, &mut probe_scratch, |_| ())
        .expect("probe resolve");
    let optional_reserve = probe_scratch.optional_reserved_bytes();
    drop((probe_scratch, probe_entry));
    assert_eq!(probe_pool.reserved(), 0);

    let peak_a = FRONT_CODE_BLOCK_SIZE * std::mem::size_of::<BinaryView>() + owned[10].len();
    let peak_b = FRONT_CODE_BLOCK_SIZE * std::mem::size_of::<BinaryView>() + owned[74].len();
    let tight_grant = peak_a + peak_b + 128;
    assert!(
        tight_grant < optional_reserve,
        "tight grant ({tight_grant}) must strictly exclude optional reserve ({optional_reserve})"
    );
    let tight_pool = RecordingMemoryPool::new(tight_grant);
    let tight_dyn: Arc<dyn MemoryPool> = Arc::clone(&tight_pool) as Arc<dyn MemoryPool>;
    let entry = make_governed_onpair_pco_entry(persisted, owned, &tight_dyn);
    let (mut scratch_a, mut scratch_b) = (entry.resolution_scratch(), entry.resolution_scratch());
    let both_distinct = entry
        .with_resolved_entry_bytes(10, &mut scratch_a, |opt_a| {
            let bytes_a = opt_a.expect("code 10 valid");
            assert_eq!(bytes_a, owned[10].as_bytes());
            entry.with_resolved_entry_bytes(74, &mut scratch_b, |opt_b| {
                let bytes_b = opt_b.expect("code 74 valid");
                assert_eq!(bytes_b, owned[74].as_bytes());
                bytes_a != bytes_b
            })
        })
        .expect("outer simultaneous cold resolve must succeed")
        .expect("inner simultaneous cold resolve must succeed without false OOM");
    assert!(both_distinct);
    assert_no_pco_pool(&scratch_a);
    assert_no_pco_pool(&scratch_b);
    drop((scratch_a, scratch_b, entry));
    assert_eq!(tight_pool.reserved(), 0);
    optional_reserve
}

/// Verifies TWO simultaneous cold front-coded resolutions succeed cleanly
/// under a tight grant that fits both mandatory decode peaks while excluding
/// optional recycler/PCO reserves, and that warm optional retention is
/// reclaimable across nested, idle-sibling, and cross-entry mandatory decodes.
#[tokio::test]
async fn front_coded_simultaneous_cold_resolutions_reclaim_optional_retention() {
    let session = oracle_vortex_session();
    let (owned_a, persisted_a) = build_optional_retention_onpair_fixture(
        &session,
        "warehouse/fc_restart/simultaneous_cold_a.vortex",
        82,
        "sim-a",
    )
    .await;
    let (owned_b, persisted_b) = build_optional_retention_onpair_fixture(
        &session,
        "warehouse/fc_restart/simultaneous_cold_b.vortex",
        83,
        "sim-b",
    )
    .await;
    let optional_reserve =
        verify_simultaneous_cold_resolve_under_tight_grant(&persisted_a, &owned_a);
    verify_warm_optional_reclaim_across_nested_and_sibling_scratches(
        &persisted_a,
        &owned_a,
        &persisted_b,
        &owned_b,
        optional_reserve,
    );
}
