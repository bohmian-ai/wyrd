/// Checks cross-query dictionary and decode buffer ownership.
///
/// - **Part 1 (Cross-query `Fp128` cache):** 2 consecutive queries sharing
///   one [`ImmutableFileCache`] across `D` `FlatDict` + `NullableFlatDict`
///   entries perform `D` builds on query 1 and `0` builds on query 2,
///   `RetainedFlatDict::Uncached` / `UncachedNullable` charge the query
///   `MemoryPool`, CLOCK eviction + `ImmutableFileCache::clear()` release
///   100% of reservations (`reserved == 0`) and rebuild cleanly (`1` build),
///   and tight-pool refusal returns `ResourcesExhausted` with `0` leaked
///   bytes.
/// - **Part 2 (Shared, pool-governed cross-query `DecodeBufferDepot`):**
///   budget derivation scales strictly proportionally with configured
///   `managed_memory_bytes`, `ORACLE_VORTEX_SESSION` keeps `0` global
///   retained bytes, 16 parallel workers decoding 16 × 65,536-row
///   PCO/BitPacked/OnPair chunks across consecutive forked sessions achieve
///   `backing_alloc_calls == 0` after warmup with
///   `retained_bytes <= derived_budget`, parked buffers are continuously
///   governed mid-scan and post-guard-drop, dropping all external resource
///   handles without calling `trim()`/`clear()` breaks any cycle and frees
///   100% of backing allocations, and both Oracle warehouse and Scribe-only
///   staged followers reuse warm buffers across queries and auto-trim under
///   memory pressure before OOM.
#[tokio::test]
async fn cross_query_fp128_cache_and_budget_derived_recycler() {
    use std::sync::Barrier;

    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::dtype::{DType, Nullability};
    use vortex::array::validity::Validity;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::buffer::{BitBuffer, Buffer};
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::session::SessionExt as _;

    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use crate::storage::file_cache::{FlatDictFp128Table, flat_dict_fp128_builds};

    const D: usize = 4;
    const DICT_ENTRIES: usize = 4_096;
    const WORKERS: usize = 16;
    const CHUNK_ROWS: usize = 65_536;

    // =====================================================================
    // Part 1: Cross-Query Fp128 Cache on FlatDict & NullableFlatDict
    // =====================================================================
    let oracle = crate::resources::OracleResources::for_test();
    let oracle_used = || {
        oracle
            .snapshot()
            .expect("oracle snapshot")
            .oracle_memory_used_bytes
    };
    let idle_oracle = oracle_used();
    let cache = Arc::new(ImmutableFileCache::new(64 << 20, Some(oracle.metadata())));
    let tenant = *FIXTURE_TENANT;
    let obj = ObjectIdentity::from_path("warehouse/dictionary_reuse/part-000.vortex", None);

    let build_flat =
        |prefix: &str, count: usize, nullable: bool| -> (FlatDict, Option<BitBuffer>) {
            let mut offsets = Vec::with_capacity(count + 1);
            let mut bytes = Vec::new();
            let mut valid_bits = Vec::with_capacity(count);
            offsets.push(0u32);
            for i in 0..count {
                if nullable && i % 17 == 0 {
                    valid_bits.push(false);
                } else {
                    valid_bits.push(true);
                    let s = format!("https://example.org/{prefix}/entry-{i:05}");
                    bytes.extend_from_slice(s.as_bytes());
                }
                offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
            }
            let flat = FlatDict {
                offsets: Buffer::from(offsets),
                bytes,
                is_sorted: !nullable,
                empty_code: None,
                is_binary: false,
            };
            let validity = nullable.then(|| BitBuffer::from_iter(valid_bits));
            (flat, validity)
        };

    let expected_fp_bytes = DICT_ENTRIES * size_of::<[u64; 2]>() + size_of::<Vec<[u64; 2]>>();

    // Admit 2 all-valid FlatDicts + 2 NullableFlatDicts into ImmutableFileCache.
    let mut keys = Vec::with_capacity(D);
    let mut retained_dicts = Vec::with_capacity(D);
    for d in 0..D {
        let key = FlatDictKey {
            tenant_id: tenant,
            object: obj,
            col_id: u32::try_from(100 + d).expect("col_id"),
            dict_slice_id: 0,
        };
        keys.push(key);
        let nullable = d >= 2;
        let (flat, validity) = build_flat(&format!("col{d}"), DICT_ENTRIES, nullable);
        let retained = if nullable {
            let nfd = NullableFlatDict { flat, validity };
            let est = nfd.retained_bytes();
            match cache
                .get_or_insert_nullable_flat_dict_cancellable(key, est, None, || Ok::<_, ()>(nfd))
                .expect("admit nullable flat dict")
            {
                CacheOutcome::Cached(entry) => RetainedFlatDict::CachedNullable(entry),
                CacheOutcome::Uncached(_) => panic!("expected CachedNullable"),
            }
        } else {
            let est = flat.retained_bytes();
            match cache
                .get_or_insert_flat_dict(key, est, || Ok::<_, ()>(flat))
                .expect("admit flat dict")
            {
                CacheOutcome::Cached(entry) => RetainedFlatDict::Cached(entry),
                CacheOutcome::Uncached(_) => panic!("expected Cached"),
            }
        };
        retained_dicts.push(retained);
    }

    let oracle_after_dicts = oracle_used();
    let accounted_after_dicts = cache.flat_dicts_accounted_bytes().0;
    assert!(
        oracle_after_dicts > idle_oracle,
        "admitted FlatDict entries must charge OracleMetadataResources"
    );

    // Query 1: 4 concurrent workers per dict share single-flight Fp128 build -> D builds total.
    let q1_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let q1_reg = SharedBorrowedDictRegistry::new(&q1_pool, false);
    let mut q1_ctx = oracle_vortex_session().create_execution_ctx();
    let before_q1_builds = flat_dict_fp128_builds();
    let mut q1_fps: Vec<Arc<FlatDictFp128Table>> = Vec::with_capacity(D);
    for (d, retained) in retained_dicts.iter().enumerate() {
        let dtype = DType::Utf8(if retained.has_nulls() {
            Nullability::Nullable
        } else {
            Nullability::NonNullable
        });
        let vb_arr = varbin_array_from_retained_flat_dict(retained.clone(), dtype);
        let (slot, decoded) = q1_reg
            .get_or_decode_varbinview(&vb_arr, &mut q1_ctx)
            .expect("q1 register dict");
        let barrier = Barrier::new(4);
        let worker_fps: Vec<Arc<FlatDictFp128Table>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(4);
            for _ in 0..4 {
                let reg_ref = &q1_reg;
                let dec_ref = &decoded;
                let bar_ref = &barrier;
                handles.push(scope.spawn(move || {
                    bar_ref.wait();
                    reg_ref
                        .entry_fp128_for_decoded(slot, dec_ref)
                        .expect("q1 single-flight entry_fp128_for_decoded")
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().expect("q1 worker join"))
                .collect()
        });
        for other in &worker_fps[1..] {
            assert!(
                Arc::ptr_eq(&worker_fps[0], other),
                "dict {d}: concurrent workers must share one Arc<FlatDictFp128Table>"
            );
        }
        assert_eq!(worker_fps[0].len(), DICT_ENTRIES);
        assert_eq!(
            worker_fps[0].capacity(),
            DICT_ENTRIES,
            "dict {d}: Fp128 Vec must be exact capacity (zero 2x conversion peak)"
        );
        assert_eq!(
            retained.entry_fp128_bytes(),
            expected_fp_bytes,
            "dict {d}: cached Fp128 byte charge must match exact Vec footprint"
        );
        // Spot-check fingerprint accuracy against canonical fp128_bytes.
        for probe in [0usize, 1, 17, 100, DICT_ENTRIES - 1] {
            let code = u32::try_from(probe).expect("code");
            let raw = retained.flat().get_bytes(code).unwrap_or(&[]);
            assert_eq!(
                worker_fps[0][probe],
                fp128_bytes(raw),
                "dict {d} code {probe}: fp128 mismatch"
            );
        }
        q1_fps.push(Arc::clone(&worker_fps[0]));
    }
    let query1_fp128_builds = flat_dict_fp128_builds() - before_q1_builds;
    assert_eq!(
        query1_fp128_builds,
        u64::try_from(D).expect("D"),
        "query 1 must build Fp128 exactly D times across FlatDict + NullableFlatDict"
    );
    assert_eq!(
        cache.flat_dicts_accounted_bytes().0 - accounted_after_dicts,
        D * expected_fp_bytes,
        "lazy Fp128 tables must charge exact secondary weight to ImmutableFileCache"
    );
    let oracle_after_q1_fp = oracle_used();
    assert_eq!(
        oracle_after_q1_fp - oracle_after_dicts,
        D * expected_fp_bytes,
        "query 1 cached Fp128 tables must charge exact bytes to OracleMetadataResources"
    );
    drop(q1_reg);
    assert_eq!(
        q1_pool.reserved(),
        0,
        "query 1 MemoryPool must drain to 0 while Fp128 tables stay cached"
    );

    // Query 2: fresh pool & registry over the SAME ImmutableFileCache -> 0 Fp128 builds!
    let q2_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let q2_reg = SharedBorrowedDictRegistry::new(&q2_pool, false);
    let mut q2_ctx = oracle_vortex_session().create_execution_ctx();
    let before_q2_builds = flat_dict_fp128_builds();
    for (d, key) in keys.iter().enumerate() {
        let retained = if d >= 2 {
            match cache
                .get_or_insert_nullable_flat_dict_cancellable(*key, 0, None, || {
                    Err::<NullableFlatDict, ()>(())
                })
                .expect("warm nullable dict hit")
            {
                CacheOutcome::Cached(entry) => RetainedFlatDict::CachedNullable(entry),
                CacheOutcome::Uncached(_) => panic!("expected warm CachedNullable hit"),
            }
        } else {
            RetainedFlatDict::Cached(cache.get_flat_dict(key).expect("warm flat dict hit"))
        };
        let dtype = DType::Utf8(if retained.has_nulls() {
            Nullability::Nullable
        } else {
            Nullability::NonNullable
        });
        let vb_arr = varbin_array_from_retained_flat_dict(retained, dtype);
        let (slot, decoded) = q2_reg
            .get_or_decode_varbinview(&vb_arr, &mut q2_ctx)
            .expect("q2 register dict");
        let fps = q2_reg
            .entry_fp128_for_decoded(slot, &decoded)
            .expect("q2 warm fp128 hit");
        assert!(
            Arc::ptr_eq(&q1_fps[d], &fps),
            "dict {d}: query 2 must reuse the exact Arc<Vec<[u64; 2]>> from query 1"
        );
    }
    let query2_fp128_builds = flat_dict_fp128_builds() - before_q2_builds;
    assert_eq!(
        query2_fp128_builds, 0,
        "query 2 over warm ImmutableFileCache must perform 0 Fp128 builds"
    );
    drop(q2_reg);
    assert_eq!(q2_pool.reserved(), 0, "query 2 MemoryPool must drain to 0");

    // Uncached RetainedFlatDict (both all-valid and nullable): charged to query MemoryPool.
    let uncached_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let uncached_reg = SharedBorrowedDictRegistry::new(&uncached_pool, false);
    let mut u_ctx = oracle_vortex_session().create_execution_ctx();
    let (u_flat, _) = build_flat("uncached", DICT_ENTRIES, false);
    let (u_nflat, u_nval) = build_flat("uncached_null", DICT_ENTRIES, true);
    let u_retained = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: u_flat,
        reservation: None,
    }));
    let u_nretained =
        RetainedFlatDict::UncachedNullable(Arc::new(UncachedNullableFlatDictReservation {
            dict: NullableFlatDict {
                flat: u_nflat,
                validity: u_nval,
            },
            reservation: None,
        }));
    let before_uncached = flat_dict_fp128_builds();
    let u_arr =
        varbin_array_from_retained_flat_dict(u_retained, DType::Utf8(Nullability::NonNullable));
    let (u_slot, u_dec) = uncached_reg
        .get_or_decode_varbinview(&u_arr, &mut u_ctx)
        .expect("register uncached dict");
    let u_before_res = uncached_pool.reserved();
    let u_fps = uncached_reg
        .entry_fp128_for_decoded(u_slot, &u_dec)
        .expect("uncached fp128");
    assert_eq!(u_fps.len(), DICT_ENTRIES);
    assert_eq!(
        uncached_pool.reserved() - u_before_res,
        expected_fp_bytes,
        "RetainedFlatDict::Uncached must charge exact Fp128 bytes to query MemoryPool"
    );
    let un_arr =
        varbin_array_from_retained_flat_dict(u_nretained, DType::Utf8(Nullability::Nullable));
    let (un_slot, un_dec) = uncached_reg
        .get_or_decode_varbinview(&un_arr, &mut u_ctx)
        .expect("register uncached nullable dict");
    let un_before_res = uncached_pool.reserved();
    let un_fps = uncached_reg
        .entry_fp128_for_decoded(un_slot, &un_dec)
        .expect("uncached nullable fp128");
    assert_eq!(un_fps.len(), DICT_ENTRIES);
    assert_eq!(
        uncached_pool.reserved() - un_before_res,
        expected_fp_bytes,
        "RetainedFlatDict::UncachedNullable must charge exact Fp128 bytes to query MemoryPool"
    );
    assert_eq!(flat_dict_fp128_builds() - before_uncached, 2);
    drop(u_fps);
    drop(un_fps);
    drop(u_dec);
    drop(un_dec);
    drop(uncached_reg);
    assert_eq!(
        uncached_pool.reserved(),
        0,
        "dropping uncached registry must drain query MemoryPool to 0"
    );

    // Tight-pool refusal on RetainedFlatDict::Uncached -> ResourcesExhausted, 0 builds, reserved == 0.
    let (t_flat, _) = build_flat("tight", DICT_ENTRIES, false);
    let t_retained = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: t_flat,
        reservation: None,
    }));
    let tight_pool: Arc<dyn MemoryPool> =
        Arc::new(GreedyMemoryPool::new(expected_fp_bytes.saturating_sub(1)));
    let before_tight = flat_dict_fp128_builds();
    let err = t_retained
        .entry_fp128(&tight_pool, None)
        .expect_err("tight query pool must refuse uncached Fp128");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert_eq!(
        flat_dict_fp128_builds() - before_tight,
        0,
        "refused Fp128 must perform 0 builds"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "refused Fp128 must leave pool.reserved() == 0"
    );

    // Borrower-held reservation invariant: holding `pinned_fp` across `cache.clear()`
    // keeps its `MetadataReservation` alive until the final `Arc<FlatDictFp128Table>` drops.
    let pinned_fp = Arc::clone(&q1_fps[0]);
    drop(q1_fps);
    drop(retained_dicts);
    let evicted = cache.evict_bytes(1);
    assert!(evicted > 0, "CLOCK eviction must evict at least one entry");
    assert!(
        oracle_used() < oracle_after_q1_fp,
        "CLOCK eviction must release evicted entry + Fp128 MetadataReservation"
    );
    cache.clear();
    assert_eq!(
        cache.flat_dicts_accounted_bytes().0,
        0,
        "ImmutableFileCache::clear() must zero accounted resident bytes"
    );
    assert_eq!(
        oracle_used(),
        idle_oracle + expected_fp_bytes,
        "Arc<FlatDictFp128Table> must retain its MetadataReservation while any borrower holds it"
    );
    drop(pinned_fp);
    assert_eq!(
        oracle_used(),
        idle_oracle,
        "dropping final Arc<FlatDictFp128Table> must release 100% of reservations"
    );

    // Unpooled tight-budget CLOCK eviction + refusal for secondary Fp128 growth:
    // verifies ImmutableFileCache enforces its unified ceiling even when `resources = None`.
    {
        let (f1, _) = build_flat("cap1", DICT_ENTRIES, false);
        let (f2, _) = build_flat("cap2", DICT_ENTRIES, false);
        let d1_bytes = f1.retained_bytes();
        let d2_bytes = f2.retained_bytes();
        // Ceiling fits both dicts together, or 1 dict + its Fp128, but NOT both dicts + Fp128.
        let tight_cache_budget = (d1_bytes + d2_bytes).max(d2_bytes + expected_fp_bytes);
        let unpooled_cache = ImmutableFileCache::new(tight_cache_budget, None);
        let k1 = FlatDictKey {
            tenant_id: tenant,
            object: obj,
            col_id: 901,
            dict_slice_id: 0,
        };
        let k2 = FlatDictKey {
            tenant_id: tenant,
            object: obj,
            col_id: 902,
            dict_slice_id: 0,
        };
        let _e1 = match unpooled_cache
            .get_or_insert_flat_dict(k1, d1_bytes, || Ok::<_, ()>(f1))
            .expect("admit e1")
        {
            CacheOutcome::Cached(e) => e,
            CacheOutcome::Uncached(_) => panic!("expected e1 cached"),
        };
        let e2 = match unpooled_cache
            .get_or_insert_flat_dict(k2, d2_bytes, || Ok::<_, ()>(f2))
            .expect("admit e2")
        {
            CacheOutcome::Cached(e) => RetainedFlatDict::Cached(e),
            CacheOutcome::Uncached(_) => panic!("expected e2 cached"),
        };
        let _fp2 = e2
            .entry_fp128(&q1_pool, None)
            .expect("secondary Fp128 must trigger CLOCK eviction of e1 to fit");
        assert!(
            unpooled_cache.flat_dicts_accounted_bytes().0 <= tight_cache_budget,
            "resident bytes after secondary Fp128 must stay <= cache budget"
        );
        assert!(
            unpooled_cache.get_flat_dict(&k1).is_none(),
            "cold entry e1 must be CLOCK-evicted when e2 builds secondary Fp128"
        );
        assert!(
            unpooled_cache.get_flat_dict(&k2).is_some(),
            "target entry e2 must stay resident after building its own Fp128"
        );

        // Ceiling smaller than `d2_bytes + expected_fp_bytes` refuses secondary Fp128.
        let (f3, _) = build_flat("cap3", DICT_ENTRIES, false);
        let d3_bytes = f3.retained_bytes();
        let too_small_cache =
            ImmutableFileCache::new(d3_bytes + expected_fp_bytes.saturating_sub(1), None);
        let e3 = match too_small_cache
            .get_or_insert_flat_dict(k1, d3_bytes, || Ok::<_, ()>(f3))
            .expect("admit e3")
        {
            CacheOutcome::Cached(e) => RetainedFlatDict::Cached(e),
            CacheOutcome::Uncached(_) => panic!("expected e3 cached"),
        };
        let before_refused_cap = flat_dict_fp128_builds();
        let cap_err = e3
            .entry_fp128(&q1_pool, None)
            .expect_err("secondary Fp128 exceeding cache ceiling must return ResourcesExhausted");
        assert!(matches!(cap_err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(flat_dict_fp128_builds() - before_refused_cap, 0);
        assert_eq!(too_small_cache.flat_dicts_accounted_bytes().0, d3_bytes);

        // Entry-identity isolation across `clear()`: retain entry A -> `clear()` ->
        // admit replacement entry B under the exact same key -> build A's Fp128 ->
        // B's accounted weight and B's own Fp128 build must be completely unaffected.
        let id_cache = ImmutableFileCache::new(64 << 20, None);
        let (fa, _) = build_flat("entry_a", DICT_ENTRIES, false);
        let (fb, _) = build_flat("entry_b", DICT_ENTRIES, false);
        let fa_bytes = fa.retained_bytes();
        let fb_bytes = fb.retained_bytes();
        let entry_a = match id_cache
            .get_or_insert_flat_dict(k1, fa_bytes, || Ok::<_, ()>(fa))
            .expect("admit entry A")
        {
            CacheOutcome::Cached(e) => RetainedFlatDict::Cached(e),
            CacheOutcome::Uncached(_) => panic!("expected entry A cached"),
        };
        id_cache.clear();
        let entry_b = match id_cache
            .get_or_insert_flat_dict(k1, fb_bytes, || Ok::<_, ()>(fb))
            .expect("admit replacement entry B")
        {
            CacheOutcome::Cached(e) => RetainedFlatDict::Cached(e),
            CacheOutcome::Uncached(_) => panic!("expected entry B cached"),
        };
        assert_eq!(id_cache.flat_dicts_accounted_bytes().0, fb_bytes);
        let fp_a = entry_a
            .entry_fp128(&q1_pool, None)
            .expect("retained pre-clear entry A builds Fp128");
        assert_eq!(
            id_cache.flat_dicts_accounted_bytes().0,
            fb_bytes,
            "pre-clear entry A Fp128 build must never charge replacement entry B's weight"
        );
        let fp_b = entry_b
            .entry_fp128(&q1_pool, None)
            .expect("replacement entry B builds its own Fp128");
        assert!(!Arc::ptr_eq(&fp_a, &fp_b));
        assert_eq!(
            id_cache.flat_dicts_accounted_bytes().0,
            fb_bytes + expected_fp_bytes,
            "replacement entry B must account only its own base + Fp128 bytes"
        );
    }

    // Rebuild cleanly after clear -> builds == 1.
    let (re_flat, _) = build_flat("rebuilt", DICT_ENTRIES, false);
    let re_est = re_flat.retained_bytes();
    let re_entry = match cache
        .get_or_insert_flat_dict(keys[0], re_est, || Ok::<_, ()>(re_flat))
        .expect("re-admit flat dict")
    {
        CacheOutcome::Cached(entry) => RetainedFlatDict::Cached(entry),
        CacheOutcome::Uncached(_) => panic!("expected Cached"),
    };
    let before_rebuild = flat_dict_fp128_builds();
    let re_fps = re_entry
        .entry_fp128(&q1_pool, None)
        .expect("rebuild fp128 after clear");
    assert_eq!(re_fps.len(), DICT_ENTRIES);
    assert_eq!(
        flat_dict_fp128_builds() - before_rebuild,
        1,
        "re-admitted FlatDict after clear must rebuild Fp128 exactly once"
    );
    drop(re_fps);
    drop(re_entry);
    cache.clear();
    assert_eq!(
        oracle_used(),
        idle_oracle,
        "clear after rebuild must return Oracle metadata reservations to 0"
    );

    // Tight metadata pool refusal on RetainedFlatDict::Cached -> ResourcesExhausted, 0 builds, reserved == 0.
    let (tm_flat, _) = build_flat("tight_meta", DICT_ENTRIES, false);
    let tm_est = tm_flat.retained_bytes();
    let tm_entry = match cache
        .get_or_insert_flat_dict(keys[1], tm_est, || Ok::<_, ()>(tm_flat))
        .expect("admit tight_meta flat dict")
    {
        CacheOutcome::Cached(entry) => RetainedFlatDict::Cached(entry),
        CacheOutcome::Uncached(_) => panic!("expected Cached"),
    };
    let snap = oracle.snapshot().expect("snapshot");
    let remaining = snap
        .plan
        .managed_memory_bytes
        .saturating_sub(snap.oracle_memory_used_bytes);
    let hold_bytes = remaining.saturating_sub(expected_fp_bytes.saturating_sub(1));
    let filler = oracle
        .metadata()
        .try_reserve_metadata(hold_bytes)
        .expect("pin metadata headroom");
    let before_tm = flat_dict_fp128_builds();
    let tm_err = tm_entry
        .entry_fp128(&q1_pool, None)
        .expect_err("tight metadata pool must refuse cached Fp128");
    assert!(
        matches!(tm_err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted on tight metadata pool, got {tm_err:?}"
    );
    assert_eq!(
        flat_dict_fp128_builds() - before_tm,
        0,
        "refused cached Fp128 must perform 0 builds"
    );
    drop(filler);
    drop(tm_entry);
    cache.clear();
    assert_eq!(
        oracle_used(),
        idle_oracle,
        "post-refusal clear must return Oracle metadata reservations to 0"
    );

    // =====================================================================
    // Part 2: Shared, Pool-Governed Cross-Query DecodeBufferDepot
    // =====================================================================
    // 2a. Budget derivation scales strictly proportionally (zero hardcoded cap).
    assert_eq!(crate::resources::derive_decode_depot_budget(0), 0);
    let b_256m = crate::resources::derive_decode_depot_budget(256 << 20);
    let b_1g = crate::resources::derive_decode_depot_budget(1 << 30);
    let b_4g = crate::resources::derive_decode_depot_budget(4 << 30);
    let b_16g = crate::resources::derive_decode_depot_budget(16 << 30);
    assert!(b_256m > 0);
    assert_eq!(b_1g, b_256m * 4, "1 GiB budget must be 4x 256 MiB budget");
    assert_eq!(b_4g, b_1g * 4, "4 GiB budget must be 4x 1 GiB budget");
    assert_eq!(b_16g, b_4g * 4, "16 GiB budget must be 4x 4 GiB budget");

    // 2b. ORACLE_VORTEX_SESSION keeps zero global recycler state.
    assert!(
        oracle_vortex_session()
            .get_opt::<VortexDecodeDepotSession>()
            .is_none(),
        "ORACLE_VORTEX_SESSION must remain free of any global decode depot"
    );

    // 2c. 16 parallel workers decoding 16 x 65,536-row PCO / BitPacked / OnPair chunks
    //     against a shared, budget-derived DecodeBufferDepot.
    let bench_oracle = crate::resources::BifrostRuntimeResources::composed_for_test(
        4 << 30,
        1 << 30,
        [crate::resources::BifrostRole::Oracle],
    )
    .oracle()
    .expect("4 GiB oracle resources");
    let depot = bench_oracle.metadata().decode_depot();
    let derived_budget = crate::resources::derive_decode_depot_budget(4 << 30);
    assert_eq!(depot.max_retained_bytes(), derived_budget);
    let query_session = attach_decode_buffer_depot(oracle_vortex_session().fork(), depot.clone());

    // Encode 16 PCO, 16 BitPacked, and 16 OnPair chunks using a separate build session
    // so encoding allocations never pollute the depot counters.
    let mut build_ctx = oracle_vortex_session().create_execution_ctx();
    let mut pco_chunks = Vec::with_capacity(WORKERS);
    let mut bitpacked_chunks = Vec::with_capacity(WORKERS);
    let mut onpair_chunks = Vec::with_capacity(WORKERS);
    for w in 0..WORKERS {
        let base = i64::try_from(w * CHUNK_ROWS).expect("base");
        let pco_prim = PrimitiveArray::from_iter(
            (0..CHUNK_ROWS).map(|i| base + i64::try_from(i).expect("row fits i64")),
        );
        let pco = vortex::encodings::pco::Pco::from_primitive(
            pco_prim.as_view(),
            3,
            4096,
            &mut build_ctx,
        )
        .expect("encode PCO chunk");
        pco_chunks.push(pco.into_array());

        let bp_arr = PrimitiveArray::new(
            Buffer::from_iter((0..CHUNK_ROWS).map(|i| u32::try_from((i + w) & 0x3FF).unwrap())),
            Validity::NonNullable,
        )
        .into_array();
        let bp = vortex::encodings::fastlanes::BitPackedData::encode(&bp_arr, 10, &mut build_ctx)
            .expect("encode BitPacked chunk");
        bitpacked_chunks.push(bp.into_array());

        let strings: Vec<String> = (0..CHUNK_ROWS)
            .map(|i| {
                format!(
                    "https://example.org/worker-{w:02}/bucket-{:02}/row-{:04}",
                    i % 16,
                    i % 256
                )
            })
            .collect();
        let vbv = VarBinViewArray::from_iter_str(strings.iter().map(String::as_str));
        let op = vortex_onpair::onpair_compress(
            &vbv.into_array(),
            vortex_onpair::DEFAULT_CONFIG,
            &mut build_ctx,
        )
        .expect("encode OnPair chunk");
        onpair_chunks.push(op.into_array());
    }

    // Deterministic warmup pass across all 16 parallel workers: every worker holds its
    // decoded PCO + BitPacked + OnPair working set across `hold_barrier` before releasing
    // into the depot, so all 16 concurrent buffer sets are guaranteed populated regardless
    // of OS thread scheduling.
    let warmup_start = Barrier::new(WORKERS);
    let warmup_hold = Barrier::new(WORKERS);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(WORKERS);
        for w in 0..WORKERS {
            let sess = query_session.clone();
            let pco = pco_chunks[w].clone();
            let bp = bitpacked_chunks[w].clone();
            let op = onpair_chunks[w].clone();
            let start = &warmup_start;
            let hold = &warmup_hold;
            handles.push(scope.spawn(move || {
                let mut ctx = sess.create_execution_ctx();
                start.wait();
                let d_pco = pco
                    .execute::<PrimitiveArray>(&mut ctx)
                    .expect("warmup PCO decode");
                assert_eq!(d_pco.len(), CHUNK_ROWS);
                let d_bp = bp
                    .execute::<PrimitiveArray>(&mut ctx)
                    .expect("warmup BitPacked decode");
                assert_eq!(d_bp.len(), CHUNK_ROWS);
                let d_op = op
                    .execute::<VarBinViewArray>(&mut ctx)
                    .expect("warmup OnPair decode");
                assert_eq!(d_op.len(), CHUNK_ROWS);
                hold.wait();
                drop(d_op);
                drop(d_bp);
                drop(d_pco);
            }));
        }
        for h in handles {
            h.join().expect("warmup worker join");
        }
    });
    let warmup_stats = depot.stats();
    assert!(
        warmup_stats.retained_bytes > 0 && warmup_stats.retained_bytes <= derived_budget,
        "warmup retained_bytes ({}) must be in (0..={derived_budget}]",
        warmup_stats.retained_bytes
    );

    // Dropping query 1's session keeps parked buffers warm under the
    // active depot's governed reservation.
    drop(query_session);
    assert_eq!(
        depot.reserved_bytes(),
        derived_budget,
        "active depot must reserve its full configured budget in ResourceState and process ledger"
    );
    assert_eq!(
        bench_oracle.metadata().process_memory_used_bytes(),
        u64::try_from(derived_budget).expect("u64"),
        "active depot reservation must be charged to the process memory ledger"
    );

    // Steady-state pass on a BRAND-NEW forked query 2 session sharing the same depot:
    // 16 parallel workers decode 16 x 65,536-row chunks with ZERO backing allocations!
    let query2_session = attach_decode_buffer_depot(oracle_vortex_session().fork(), depot.clone());
    depot.reset_stats();
    let steady_barrier = Barrier::new(WORKERS);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(WORKERS);
        for w in 0..WORKERS {
            let sess = query2_session.clone();
            let pco = pco_chunks[w].clone();
            let bp = bitpacked_chunks[w].clone();
            let op = onpair_chunks[w].clone();
            let bar = &steady_barrier;
            handles.push(scope.spawn(move || {
                let mut ctx = sess.create_execution_ctx();
                bar.wait();
                let d_pco = pco
                    .execute::<PrimitiveArray>(&mut ctx)
                    .expect("steady PCO decode");
                assert_eq!(d_pco.len(), CHUNK_ROWS);
                drop(d_pco);
                let d_bp = bp
                    .execute::<PrimitiveArray>(&mut ctx)
                    .expect("steady BitPacked decode");
                assert_eq!(d_bp.len(), CHUNK_ROWS);
                drop(d_bp);
                let d_op = op
                    .execute::<VarBinViewArray>(&mut ctx)
                    .expect("steady OnPair decode");
                assert_eq!(d_op.len(), CHUNK_ROWS);
                drop(d_op);
            }));
        }
        for h in handles {
            h.join().expect("steady worker join");
        }
    });
    let steady = depot.stats();
    assert_eq!(
        steady.backing_alloc_calls, 0,
        "16-worker parallel 65K-row PCO/BitPacked/OnPair decode on query 2 must achieve 0 backing allocations after warmup (got {steady:?})"
    );
    assert!(
        steady.pool_hits > 0,
        "steady-state decode must hit the shared decode depot"
    );
    assert!(
        steady.retained_bytes <= derived_budget,
        "retained_bytes ({}) must never exceed derived_budget ({derived_budget})",
        steady.retained_bytes
    );
    drop(query2_session);

    // Trim suspends parking, frees 100% of parked buffers, and releases
    // the governed reservation from both ResourceState and process ledger.
    depot.trim();
    assert_eq!(depot.stats().retained_bytes, 0);
    assert_eq!(depot.reserved_bytes(), 0);
    assert_eq!(
        bench_oracle.metadata().process_memory_used_bytes(),
        0,
        "trim must return process memory ledger charge to 0"
    );
    assert_eq!(
        bench_oracle
            .snapshot()
            .expect("bench snapshot")
            .oracle_memory_used_bytes,
        0
    );

    // Fresh un-reset lifecycle: verify suspended start (0 process ledger),
    // activation charge in ResourceState + process ledger, hold-buffer ->
    // exhaust shared cap (pressure trim) -> drop held buffer (0 parking!),
    // and owner drop WITHOUT trim()/clear() (zero Arc cycle).
    let lifecycle_oracle = crate::resources::OracleResources::for_test();
    let lifecycle_meta = lifecycle_oracle.metadata();
    let lifecycle_depot = lifecycle_meta.decode_depot();
    let lifecycle_cap = lifecycle_depot.max_retained_bytes();
    assert_eq!(
        lifecycle_depot.reserved_bytes(),
        0,
        "newly initialized depot must start suspended with 0 reserved bytes"
    );
    assert_eq!(
        lifecycle_meta.process_memory_used_bytes(),
        0,
        "suspended depot must hold 0 bytes in the process memory ledger"
    );
    let lifecycle_session =
        attach_decode_buffer_depot(oracle_vortex_session().fork(), lifecycle_depot.clone());
    assert_eq!(
        lifecycle_depot.reserved_bytes(),
        lifecycle_cap,
        "scan attach must activate depot and reserve its configured capacity"
    );
    assert_eq!(
        lifecycle_meta.process_memory_used_bytes(),
        u64::try_from(lifecycle_cap).expect("u64"),
        "activated depot must charge its capacity to the process memory ledger"
    );
    assert_eq!(
        lifecycle_oracle
            .snapshot()
            .expect("activated snapshot")
            .governed_memory_used_bytes,
        lifecycle_cap,
        "activated depot capacity must appear in governor snapshot"
    );

    // Hold an in-flight decode buffer while exhausting the shared Bifrost cap:
    // pressure trim must suspend the depot (`set_max_retained_bytes(0)`) and
    // release its reservation from both ResourceState and process ledger, and
    // dropping the held buffer afterward must free directly to Global with
    // retained_bytes == 0!
    let held_across_pressure = {
        let mut ctx = lifecycle_session.create_execution_ctx();
        let d_pco = pco_chunks[0]
            .clone()
            .execute::<PrimitiveArray>(&mut ctx)
            .expect("lifecycle PCO decode");
        drop(d_pco);
        assert!(
            lifecycle_depot.stats().retained_bytes > 0,
            "active depot must park freed decode buffers"
        );
        onpair_chunks[0]
            .clone()
            .execute::<VarBinViewArray>(&mut ctx)
            .expect("lifecycle OnPair decode")
    };
    drop(lifecycle_session);
    let snap_pre_pressure = lifecycle_oracle
        .snapshot()
        .expect("snapshot before pressure");
    let free_room = snap_pre_pressure
        .plan
        .managed_memory_bytes
        .saturating_sub(snap_pre_pressure.governed_memory_used_bytes);
    let room_filler = lifecycle_meta
        .try_reserve_metadata(free_room)
        .expect("fill remaining managed room");
    assert_eq!(
        lifecycle_depot.reserved_bytes(),
        lifecycle_cap,
        "filling free room must not suspend depot prematurely"
    );
    // Requesting `lifecycle_cap` now requires pressure-trimming the depot!
    let cap_stealer = lifecycle_meta
        .try_reserve_metadata(lifecycle_cap)
        .expect("pressure trim must reclaim depot capacity before OOM");
    assert_eq!(
        lifecycle_depot.reserved_bytes(),
        0,
        "pressure trim must release depot reservation to 0"
    );
    assert_eq!(
        lifecycle_depot.stats().retained_bytes,
        0,
        "pressure trim must immediately clear parked buffers"
    );
    // Now drop the in-flight buffer held across the pressure trim: because
    // `set_max_retained_bytes(0)` suspended parking, it must NOT park!
    drop(held_across_pressure);
    let post_held_drop = lifecycle_depot.stats();
    assert_eq!(
        post_held_drop.retained_bytes, 0,
        "in-flight buffer dropped after pressure trim must not park past shared cap (got {post_held_drop:?})"
    );
    assert_eq!(
        lifecycle_depot.reserved_bytes(),
        0,
        "depot reservation must remain 0 after post-trim in-flight drop"
    );
    assert_eq!(
        post_held_drop.backing_dealloc_calls, post_held_drop.backing_alloc_calls,
        "every backing allocation must be freed when in-flight buffer drops after pressure trim"
    );
    drop(cap_stealer);
    drop(room_filler);
    assert_eq!(
        lifecycle_meta.process_memory_used_bytes(),
        0,
        "releasing all reservations must return process memory ledger to 0"
    );

    // Re-activate, warm up, and drop ALL external resource handles WITHOUT
    // calling trim() or clear(): proves zero Arc cycle between governor and depot.
    let owner_drop_session =
        attach_decode_buffer_depot(oracle_vortex_session().fork(), lifecycle_depot.clone());
    {
        let mut ctx = owner_drop_session.create_execution_ctx();
        let d_pco = pco_chunks[0]
            .clone()
            .execute::<PrimitiveArray>(&mut ctx)
            .expect("owner-drop PCO decode");
        drop(d_pco);
    }
    drop(owner_drop_session);
    assert!(lifecycle_depot.stats().retained_bytes > 0);
    drop(lifecycle_meta);
    drop(lifecycle_oracle);
    let owner_drop_stats = lifecycle_depot.stats();
    assert_eq!(
        owner_drop_stats.retained_bytes, 0,
        "dropping all external resource handles without trim() must release 100% of parked buffers (zero Arc cycle)"
    );
    assert_eq!(
        lifecycle_depot.reserved_bytes(),
        0,
        "dropping all external resource handles must leave reserved_bytes == 0"
    );
    assert!(owner_drop_stats.backing_alloc_calls > 0);
    assert_eq!(
        owner_drop_stats.backing_dealloc_calls, owner_drop_stats.backing_alloc_calls,
        "dropping all external resource handles without trim() must deallocate every backing allocation"
    );

    // Simulated mid-scan cancellation across 16 workers: parked buffers return to depot,
    // and trim() releases 100% of them with zero leaks.
    let cancel_oracle = crate::resources::OracleResources::for_test();
    let cancel_depot = cancel_oracle.metadata().decode_depot();
    let cancel_session =
        attach_decode_buffer_depot(oracle_vortex_session().fork(), cancel_depot.clone());
    let cancel_token = CancellationToken::new();
    let cancel_barrier = Barrier::new(WORKERS);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(WORKERS);
        for w in 0..WORKERS {
            let sess = cancel_session.clone();
            let pco = pco_chunks[w].clone();
            let op = onpair_chunks[w].clone();
            let tok = cancel_token.clone();
            let bar = &cancel_barrier;
            handles.push(scope.spawn(move || {
                let mut ctx = sess.create_execution_ctx();
                bar.wait();
                let d_pco = pco
                    .execute::<PrimitiveArray>(&mut ctx)
                    .expect("cancel PCO decode");
                drop(d_pco);
                if w == 0 {
                    tok.cancel();
                }
                if tok.is_cancelled() {
                    return;
                }
                let d_op = op
                    .execute::<VarBinViewArray>(&mut ctx)
                    .expect("cancel OnPair decode");
                drop(d_op);
            }));
        }
        for h in handles {
            h.join().expect("cancel worker join");
        }
    });
    assert!(cancel_token.is_cancelled());
    drop(cancel_session);
    assert!(cancel_depot.stats().retained_bytes > 0);
    assert_eq!(
        cancel_depot.reserved_bytes(),
        cancel_depot.max_retained_bytes()
    );
    cancel_depot.trim();
    let cancel_after = cancel_depot.stats();
    assert_eq!(
        cancel_after.retained_bytes, 0,
        "trim after mid-scan cancellation must release 100% of retained buffers"
    );
    assert_eq!(cancel_depot.reserved_bytes(), 0);
    assert_eq!(
        cancel_after.backing_dealloc_calls, cancel_after.backing_alloc_calls,
        "trim after mid-scan cancellation must deallocate every backing allocation"
    );

    // =====================================================================
    // Part 3: Production Entry Points (Hot + Staged + Distributed),
    //         Cross-Query Warm Reuse, Pressure-Triggered Auto-Trim, &
    //         Real Mid-Stream Production Scan Cancellation
    // =====================================================================
    let dir = tempfile::tempdir().expect("dictionary_reuse tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let storage = warehouse.storage();
    let warehouse_depot = storage
        .metadata_resources()
        .expect("warehouse metadata resources")
        .decode_depot();
    let prod_schema = Arc::new(arrow::datatypes::Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
        Field::new("val", DataType::Int64, false),
    ]));

    // 3a. Verify tenant_reads() attaches the shared DecodeBufferDepot on:
    //     - HotObjects::Warehouse (hot file scan)
    //     - bind_warehouse_source (distributed stage follower)
    //     - HotObjects::Staged (Scribe staged scan)
    let warehouse_managed = storage
        .metadata_resources()
        .expect("warehouse metadata resources")
        .snapshot()
        .expect("warehouse snapshot")
        .plan
        .managed_memory_bytes;
    let expected_warehouse_budget = crate::resources::derive_decode_depot_budget(warehouse_managed);
    let hot_source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        tenant,
        &prod_schema,
        true,
        Some(1),
    );
    let hot_vx = hot_source
        .downcast_ref::<VortexSource>()
        .expect("hot VortexSource");
    let hot_depot_session = hot_vx
        .vortex_session()
        .get_opt::<VortexDecodeDepotSession>()
        .expect("HotObjects::Warehouse must attach shared DecodeBufferDepot");
    assert_eq!(
        hot_depot_session.depot.max_retained_bytes(),
        expected_warehouse_budget,
        "warehouse depot cap must match derived managed_memory_bytes budget"
    );
    drop(hot_depot_session);

    let dist_source = bind_warehouse_source(hot_vx, &warehouse, tenant);
    let dist_vx = dist_source
        .downcast_ref::<VortexSource>()
        .expect("distributed VortexSource");
    let dist_depot_session = dist_vx
        .vortex_session()
        .get_opt::<VortexDecodeDepotSession>()
        .expect("bind_warehouse_source must attach shared DecodeBufferDepot");
    assert_eq!(
        dist_depot_session.depot.max_retained_bytes(),
        expected_warehouse_budget
    );
    drop(dist_depot_session);

    let staged_runtime = crate::resources::BifrostRuntimeResources::composed_for_test(
        512 << 20,
        512 << 20,
        [crate::resources::BifrostRole::Scribe],
    );
    let staged_depot = staged_runtime
        .scribe()
        .expect("staged scribe resources")
        .decode_depot();
    let staged_source = vortex_source_with_options(
        &HotObjects::Staged {
            lease: None,
            decode_depot: Some(staged_depot.clone()),
        },
        tenant,
        &prod_schema,
        false,
        Some(1),
    );
    let staged_vx = staged_source
        .downcast_ref::<VortexSource>()
        .expect("staged VortexSource");
    let staged_depot_session = staged_vx
        .vortex_session()
        .get_opt::<VortexDecodeDepotSession>()
        .expect("HotObjects::Staged must attach shared DecodeBufferDepot");
    assert_eq!(
        staged_depot_session.depot.max_retained_bytes(),
        crate::resources::derive_decode_depot_budget(512 << 20),
        "staged depot cap must match derived managed_memory_bytes budget"
    );
    drop(staged_depot_session);
    drop(staged_source);
    drop(dist_source);
    drop(hot_source);
    assert!(
        oracle_vortex_session()
            .get_opt::<VortexDecodeDepotSession>()
            .is_none(),
        "tenant_reads must never mutate ORACLE_VORTEX_SESSION"
    );

    // 3b. Real consecutive composite GROUP BY queries through production SQL +
    //     tenant_reads() + ImmutableFileCache -> query 2 performs 0 Fp128 builds.
    let prod_rows = 8_192usize;
    let k_arr = Arc::new(arrow::array::Int64Array::from_iter_values(
        (0..prod_rows).map(|i| i64::try_from(i % 64).expect("i64")),
    ));
    let url_arr = Arc::new(arrow::array::StringArray::from_iter_values(
        (0..prod_rows).map(|i| {
            format!(
                "https://prod.example.org/region-{:02}/path-{:03}",
                i % 8,
                i % 128
            )
        }),
    ));
    let val_arr = Arc::new(arrow::array::Int64Array::from_iter_values(
        (0..prod_rows).map(|i| i64::try_from(i).expect("i64")),
    ));
    let batch =
        arrow::array::RecordBatch::try_new(Arc::clone(&prod_schema), vec![k_arr, url_arr, val_arr])
            .expect("prod batch");
    let prod_vx_session = oracle_vortex_session();
    let prod_storage_schema = crate::vortex::storage_schema(&prod_schema);
    let vx_arr = prod_vx_session
        .arrow()
        .from_arrow_record_batch(batch, &prod_storage_schema)
        .expect("arrow to vortex");
    let vx_dtype = vx_arr.dtype().clone();
    let prod_strategy = vortex::file::WriteStrategyBuilder::from_session(&prod_vx_session)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(4_096)
        .with_flat_strategy(Arc::new(
            vortex::layout::layouts::flat::writer::FlatLayoutStrategy::default()
                .with_zstd_wrap(true),
        ))
        .with_dict_options(vortex::layout::layouts::dict::writer::DictLayoutOptions {
            constraints: vortex::layout::layouts::dict::writer::DictLayoutConstraints {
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
            vortex::compressor::BtrBlocksCompressorBuilder::from_session(&prod_vx_session)
                .with_compact()
                .exclude_zstd(),
        )
        .build();
    let mut sink = Vec::new();
    let mut writer = prod_vx_session
        .write_options()
        .include_nested_statistics()
        .with_strategy(prod_strategy)
        .writer(&mut sink, vx_dtype);
    writer.push(vx_arr).await.expect("push prod batch");
    let seal = crate::vortex::VortexSeal::new(
        &prod_schema,
        "dictionary-reuse-prod".to_owned(),
        tenant,
        None,
    );
    let _ = writer
        .finish_with_metadata(seal.segments().expect("seal segments"))
        .await
        .expect("finish prod vortex");
    let file_bytes = Bytes::from(sink);
    let path_str = "warehouse/dictionary_reuse/prod_group.vortex".to_owned();
    storage
        .objects()
        .put(&Path::from(path_str.as_str()), file_bytes.clone().into())
        .await
        .expect("put prod vortex file");

    let sql = "SELECT k, url, COUNT(*) AS c, SUM(val) AS s FROM t GROUP BY k, url ORDER BY c DESC, k, url LIMIT 10";
    let prod_file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable_file_cache");
    let before_prod_q1_flat = flat_dict_fp128_builds();
    let before_prod_q1_fp = prod_file_cache
        .dict_hot_path_stats()
        .fingerprint_only_builds;
    let prod_q1_pool = RecordingMemoryPool::new(64 << 20);
    let prod_q1 = run_front_coded_test_sql(
        Arc::clone(&warehouse),
        Arc::clone(&prod_schema),
        path_str.clone(),
        file_bytes.len(),
        sql.to_owned(),
        Arc::clone(&prod_q1_pool),
    )
    .await;
    let prod_q1_flat_builds = flat_dict_fp128_builds() - before_prod_q1_flat;
    let prod_q1_fp_builds = prod_file_cache
        .dict_hot_path_stats()
        .fingerprint_only_builds
        - before_prod_q1_fp;
    assert_eq!(prod_q1_pool.reserved(), 0);

    let before_prod_q2_flat = flat_dict_fp128_builds();
    let before_prod_q2_fp = prod_file_cache
        .dict_hot_path_stats()
        .fingerprint_only_builds;
    let prod_q2_pool = RecordingMemoryPool::new(64 << 20);
    let prod_q2 = run_front_coded_test_sql(
        Arc::clone(&warehouse),
        Arc::clone(&prod_schema),
        path_str.clone(),
        file_bytes.len(),
        sql.to_owned(),
        Arc::clone(&prod_q2_pool),
    )
    .await;
    let prod_q2_flat_builds = flat_dict_fp128_builds() - before_prod_q2_flat;
    let prod_q2_fp_builds = prod_file_cache
        .dict_hot_path_stats()
        .fingerprint_only_builds
        - before_prod_q2_fp;
    assert_eq!(prod_q2_pool.reserved(), 0);
    assert_eq!(
        arrow::util::pretty::pretty_format_batches(&prod_q1)
            .expect("fmt q1")
            .to_string(),
        arrow::util::pretty::pretty_format_batches(&prod_q2)
            .expect("fmt q2")
            .to_string(),
        "consecutive production SQL queries must return identical results"
    );
    assert_eq!(
        prod_q1_flat_builds, 0,
        "front-coded composite GROUP BY must not expand FlatDict for Fp128 (got {prod_q1_flat_builds})"
    );
    assert!(
        prod_q1_fp_builds >= 1,
        "cold production composite GROUP BY must build compact Fp128 at least once (got {prod_q1_fp_builds})"
    );
    assert_eq!(
        prod_q2_flat_builds + prod_q2_fp_builds,
        0,
        "warm production composite GROUP BY over shared ImmutableFileCache must perform 0 Fp128 builds"
    );

    // Write a multi-chunk 131,072-row (2 x 65,536) Vortex file for parts 3c/3d/3e.
    let multi_total_rows = 2 * VORTEX_EXECUTION_BATCH_ROWS;
    let multi_k = Arc::new(arrow::array::Int64Array::from_iter_values(
        (0..multi_total_rows).map(|i| i64::try_from(i % 64).expect("i64")),
    ));
    let multi_url = Arc::new(arrow::array::StringArray::from_iter_values(
        (0..multi_total_rows).map(|i| {
            format!(
                "https://cancel.example.org/region-{:02}/path-{:03}",
                i % 8,
                i % 128
            )
        }),
    ));
    let multi_val = Arc::new(arrow::array::Int64Array::from_iter_values(
        (0..multi_total_rows).map(|i| i64::try_from(i).expect("i64")),
    ));
    let multi_batch = arrow::array::RecordBatch::try_new(
        Arc::clone(&prod_schema),
        vec![multi_k, multi_url, multi_val],
    )
    .expect("multi batch");
    let multi_vx_arr = prod_vx_session
        .arrow()
        .from_arrow_record_batch(multi_batch, &prod_storage_schema)
        .expect("multi arrow to vortex");
    let multi_vx_dtype = multi_vx_arr.dtype().clone();
    let mut multi_sink = Vec::new();
    let mut multi_writer = prod_vx_session
        .write_options()
        .include_nested_statistics()
        .writer(&mut multi_sink, multi_vx_dtype);
    multi_writer
        .push(multi_vx_arr)
        .await
        .expect("push multi batch");
    let multi_seal = crate::vortex::VortexSeal::new(
        &prod_schema,
        "dictionary-reuse-multi".to_owned(),
        tenant,
        None,
    );
    let _ = multi_writer
        .finish_with_metadata(multi_seal.segments().expect("multi seal segments"))
        .await
        .expect("finish multi vortex");
    let multi_file_bytes = Bytes::from(multi_sink);
    let multi_path = "warehouse/dictionary_reuse/prod_multi.vortex".to_owned();
    storage
        .objects()
        .put(
            &Path::from(multi_path.as_str()),
            multi_file_bytes.clone().into(),
        )
        .await
        .expect("put multi vortex file");

    // 3c. Cross-query warm buffer reuse through real tenant_reads() scans:
    //     Scan 1 warms the shared DecodeBufferDepot; Scan 2 (brand-new VortexSource
    //     + DataSourceExec) achieves 0 backing allocations and >0 pool hits!
    warehouse_depot.trim();
    warehouse_depot.reset_stats();
    let run_full_scan = || {
        let source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&warehouse)),
            tenant,
            &prod_schema,
            true,
            Some(1),
        );
        let config = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
            datafusion::execution::object_store::ObjectStoreUrl::local_filesystem(),
            source,
        )
        .with_file(PartitionedFile::new(
            multi_path.clone(),
            u64::try_from(multi_file_bytes.len()).expect("len"),
        ))
        .build();
        DataSourceExec::from_data_source(config)
    };
    let q1_exec: Arc<dyn ExecutionPlan> = run_full_scan();
    let q1_batches = datafusion::physical_plan::collect(
        Arc::clone(&q1_exec),
        datafusion::prelude::SessionContext::new().task_ctx(),
    )
    .await
    .expect("full scan 1");
    assert_eq!(
        q1_batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
        multi_total_rows
    );
    drop(q1_batches);
    drop(q1_exec);
    let q1_stats = warehouse_depot.stats();
    assert!(
        q1_stats.backing_alloc_calls > 0 && q1_stats.retained_bytes > 0,
        "cold scan 1 must populate shared DecodeBufferDepot (got {q1_stats:?})"
    );
    assert_eq!(
        warehouse_depot.reserved_bytes(),
        warehouse_depot.max_retained_bytes(),
        "active warehouse depot must reserve its full configured capacity"
    );

    warehouse_depot.reset_stats();
    let q2_exec: Arc<dyn ExecutionPlan> = run_full_scan();
    let q2_batches = datafusion::physical_plan::collect(
        Arc::clone(&q2_exec),
        datafusion::prelude::SessionContext::new().task_ctx(),
    )
    .await
    .expect("full scan 2");
    assert_eq!(
        q2_batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
        multi_total_rows
    );
    drop(q2_batches);
    drop(q2_exec);
    let q2_stats = warehouse_depot.stats();
    assert_eq!(
        q2_stats.backing_alloc_calls, 0,
        "warm scan 2 over shared DecodeBufferDepot must perform 0 backing allocations (got {q2_stats:?})"
    );
    assert!(
        q2_stats.pool_hits > 0,
        "warm scan 2 must reuse parked decode buffers from DecodeBufferDepot (got {q2_stats:?})"
    );
    assert_eq!(
        warehouse_depot.reserved_bytes(),
        warehouse_depot.max_retained_bytes(),
        "scan 2 drop must keep depot capacity reservation active"
    );

    // 3d. Automatic pressure-triggered trim BEFORE OOM: with warm decode
    //     buffers parked in warehouse_depot, exhaust remaining Oracle
    //     headroom so the next try_reserve_metadata only fits if the
    //     resource governor auto-trims the depot!
    let warehouse_meta = storage
        .metadata_resources()
        .expect("warehouse metadata resources");
    let parked_before_pressure = warehouse_depot.reserved_bytes();
    assert!(parked_before_pressure > 0);
    let snap_before = warehouse_meta
        .snapshot()
        .expect("warehouse snapshot before pressure");
    let managed_cap = snap_before.plan.managed_memory_bytes;
    let headroom = managed_cap.saturating_sub(snap_before.governed_memory_used_bytes);
    let squeeze_filler = if headroom > 0 {
        Some(
            warehouse_meta
                .try_reserve_metadata(headroom)
                .expect("reserve remaining governed headroom"),
        )
    } else {
        None
    };
    assert_eq!(
        warehouse_depot.reserved_bytes(),
        parked_before_pressure,
        "filling free headroom must not trim the decode depot prematurely"
    );
    // Requesting `parked_before_pressure` now exceeds oracle_cap unless the
    // governor trims the parked decode depot before returning OOM.
    let pressure_res = warehouse_meta
        .try_reserve_metadata(parked_before_pressure)
        .expect("pressure-triggered auto-trim must reclaim parked depot buffers before OOM");
    assert_eq!(
        warehouse_depot.stats().retained_bytes,
        0,
        "auto-trim under memory pressure must release parked decode buffers"
    );
    assert_eq!(
        warehouse_depot.reserved_bytes(),
        0,
        "auto-trim under memory pressure must release depot MetadataReservation"
    );
    drop(pressure_res);
    drop(squeeze_filler);

    // 3e. Real unfinished mid-stream production scan cancellation: open a
    //     real DataSourceExec stream through tenant_reads(), pull 1 batch so
    //     unread rows remain in the file, assert nonzero depot allocations
    //     while the stream is live, drop the unfinished stream mid-scan so
    //     in-flight buffers return to the depot, then trim and verify 100%
    //     of backing allocations are freed.
    warehouse_depot.trim();
    warehouse_depot.reset_stats();
    let scan_source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        tenant,
        &prod_schema,
        true,
        Some(1),
    );
    let scan_config = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
        datafusion::execution::object_store::ObjectStoreUrl::local_filesystem(),
        Arc::clone(&scan_source),
    )
    .with_file(PartitionedFile::new(
        multi_path,
        u64::try_from(multi_file_bytes.len()).expect("len"),
    ))
    .build();
    let scan_exec: Arc<dyn ExecutionPlan> = DataSourceExec::from_data_source(scan_config);
    let task_ctx = datafusion::prelude::SessionContext::new().task_ctx();
    let mut stream = scan_exec.execute(0, task_ctx).expect("execute scan stream");
    let first_batch = stream
        .next()
        .await
        .expect("stream yields at least one batch")
        .expect("first batch ok");
    assert!(
        first_batch.num_rows() > 0 && first_batch.num_rows() < multi_total_rows,
        "mid-stream cancel must stop with unread rows remaining (got {} of {multi_total_rows})",
        first_batch.num_rows()
    );
    let live_stats = warehouse_depot.stats();
    assert!(
        live_stats.backing_alloc_calls > 0,
        "live production VortexSource stream must allocate decode buffers through the shared depot (got {live_stats:?})"
    );
    drop(first_batch);
    drop(stream);
    drop(scan_exec);
    drop(scan_source);
    let post_cancel_stats = warehouse_depot.stats();
    assert!(
        post_cancel_stats.retained_bytes > 0,
        "dropping unfinished scan must return in-flight decode buffers to the shared depot (stats={post_cancel_stats:?})"
    );
    assert_eq!(
        warehouse_depot.reserved_bytes(),
        warehouse_depot.max_retained_bytes(),
        "dropping unfinished scan must keep active depot capacity reservation governed"
    );
    warehouse_depot.trim();
    let prod_cancel_trimmed = warehouse_depot.stats();
    assert_eq!(
        prod_cancel_trimmed.retained_bytes, 0,
        "trimming shared depot after cancelled scan must release 100% of retained buffers (stats={prod_cancel_trimmed:?})"
    );
    assert_eq!(warehouse_depot.reserved_bytes(), 0);
    assert!(prod_cancel_trimmed.backing_alloc_calls > 0);
    assert_eq!(
        prod_cancel_trimmed.backing_dealloc_calls, prod_cancel_trimmed.backing_alloc_calls,
        "trimming shared depot after cancelled scan must deallocate every backing allocation"
    );

    // 3f. Scribe-only staged follower cross-query warm reuse: on a
    //     Scribe-only resource root (`oracle_enabled == false`), consecutive
    //     `HotObjects::Staged` scans must govern parked decode buffers under
    //     the shared cap and achieve 0 backing allocations on Query 2!
    let staged_file_path = dir.path().join("staged_scribe_only.vortex");
    std::fs::write(&staged_file_path, &multi_file_bytes).expect("write staged vortex file");
    let scribe_only_runtime = crate::resources::BifrostRuntimeResources::composed_for_test(
        512 << 20,
        512 << 20,
        [crate::resources::BifrostRole::Scribe],
    );
    let scribe_only_depot = scribe_only_runtime
        .scribe()
        .expect("scribe-only role")
        .decode_depot();
    let run_staged_scan = || -> Arc<dyn ExecutionPlan> {
        let source = vortex_source_with_options(
            &HotObjects::Staged {
                lease: None,
                decode_depot: Some(scribe_only_depot.clone()),
            },
            tenant,
            &prod_schema,
            false,
            Some(1),
        );
        let config = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
            datafusion::execution::object_store::ObjectStoreUrl::local_filesystem(),
            source,
        )
        .with_file(PartitionedFile::new(
            staged_file_path.to_string_lossy().into_owned(),
            u64::try_from(multi_file_bytes.len()).expect("len"),
        ))
        .build();
        DataSourceExec::from_data_source(config)
    };
    let staged_q1_exec = run_staged_scan();
    let staged_q1_batches = datafusion::physical_plan::collect(
        Arc::clone(&staged_q1_exec),
        datafusion::prelude::SessionContext::new().task_ctx(),
    )
    .await
    .expect("scribe-only staged scan 1");
    assert_eq!(
        staged_q1_batches
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>(),
        multi_total_rows
    );
    drop(staged_q1_batches);
    drop(staged_q1_exec);
    let staged_q1_stats = scribe_only_depot.stats();
    assert!(
        staged_q1_stats.backing_alloc_calls > 0 && staged_q1_stats.retained_bytes > 0,
        "Scribe-only staged scan 1 must populate shared depot without Oracle-role rejection (got {staged_q1_stats:?})"
    );
    assert_eq!(
        scribe_only_depot.reserved_bytes(),
        scribe_only_depot.max_retained_bytes(),
        "Scribe-only staged scan 1 must govern depot capacity on shared ledger"
    );

    scribe_only_depot.reset_stats();
    let staged_q2_exec = run_staged_scan();
    let staged_q2_batches = datafusion::physical_plan::collect(
        Arc::clone(&staged_q2_exec),
        datafusion::prelude::SessionContext::new().task_ctx(),
    )
    .await
    .expect("scribe-only staged scan 2");
    assert_eq!(
        staged_q2_batches
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>(),
        multi_total_rows
    );
    drop(staged_q2_batches);
    drop(staged_q2_exec);
    let staged_q2_stats = scribe_only_depot.stats();
    assert_eq!(
        staged_q2_stats.backing_alloc_calls, 0,
        "Scribe-only staged scan 2 must reuse warm depot buffers with 0 backing allocations (got {staged_q2_stats:?})"
    );
    assert!(
        staged_q2_stats.pool_hits > 0,
        "Scribe-only staged scan 2 must hit warm depot buffers (got {staged_q2_stats:?})"
    );
    drop(scribe_only_runtime);
    assert_eq!(
        scribe_only_depot.stats().retained_bytes,
        0,
        "dropping Scribe-only runtime without trim() must release all parked buffers"
    );
}
