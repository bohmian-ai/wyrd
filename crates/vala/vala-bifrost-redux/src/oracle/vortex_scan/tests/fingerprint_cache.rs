/// Builds a deterministic [`FlatDict`] (plus optional validity bitmap when
/// `nullable` is true) for cross-query `Fp128` cache tests.
///
/// # Panics
///
/// Panics if the serialized byte offsets overflow `u32`.
fn build_fp128_test_flat_dict(
    prefix: &str,
    count: usize,
    nullable: bool,
) -> (FlatDict, Option<vortex::buffer::BitBuffer>) {
    let mut offsets = Vec::with_capacity(count + 1);
    let mut bytes = Vec::new();
    let mut valid_bits = Vec::with_capacity(count);
    offsets.push(0u32);
    for i in 0..count {
        if nullable && i.is_multiple_of(17) {
            valid_bits.push(false);
        } else {
            valid_bits.push(true);
            let s = format!("https://example.org/{prefix}/entry-{i:05}");
            bytes.extend_from_slice(s.as_bytes());
        }
        offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
    }
    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::from(offsets),
        bytes,
        is_sorted: !nullable,
        empty_code: None,
        is_binary: false,
    };
    let validity = nullable.then(|| vortex::buffer::BitBuffer::from_iter(valid_bits));
    (flat, validity)
}

/// Admits either a [`FlatDict`] or [`NullableFlatDict`] into `cache` and
/// asserts that admission succeeds on the cached path.
///
/// # Panics
///
/// Panics if cache admission fails or returns [`CacheOutcome::Uncached`].
fn admit_fp128_test_dict(
    cache: &ImmutableFileCache,
    key: FlatDictKey,
    flat: FlatDict,
    validity: Option<vortex::buffer::BitBuffer>,
) -> RetainedFlatDict {
    if validity.is_some() {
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
    }
}

/// Runs 4 concurrent workers over one admitted dictionary and asserts single-flight
/// `Arc<FlatDictFp128Table>` sharing, exact capacity, and spot-checked hashes.
///
/// # Panics
///
/// Panics if concurrent workers diverge, capacities mismatch, or hashes differ.
fn assert_fp128_single_flight_dict(
    q1_reg: &crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry,
    q1_ctx: &mut vortex::array::ExecutionCtx,
    retained: &RetainedFlatDict,
    dict_idx: usize,
    dict_entries: usize,
    expected_fp_bytes: usize,
) -> Arc<crate::storage::file_cache::FlatDictFp128Table> {
    use std::sync::Barrier;

    use vortex::array::dtype::{DType, Nullability};

    let dtype = DType::Utf8(if retained.has_nulls() {
        Nullability::Nullable
    } else {
        Nullability::NonNullable
    });
    let vb_arr = varbin_array_from_retained_flat_dict(retained.clone(), dtype);
    let (slot, decoded) = q1_reg
        .get_or_decode_varbinview(&vb_arr, q1_ctx)
        .expect("q1 register dict");
    let barrier = Barrier::new(4);
    let worker_fps: Vec<Arc<crate::storage::file_cache::FlatDictFp128Table>> =
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(4);
            for _ in 0..4 {
                let bar_ref = &barrier;
                let dec_ref = &decoded;
                handles.push(scope.spawn(move || {
                    bar_ref.wait();
                    q1_reg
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
            "dict {dict_idx}: concurrent workers must share one Arc<FlatDictFp128Table>"
        );
    }
    assert_eq!(worker_fps[0].len(), dict_entries);
    assert_eq!(
        worker_fps[0].capacity(),
        dict_entries,
        "dict {dict_idx}: Fp128 Vec must be exact capacity (zero 2x conversion peak)"
    );
    assert_eq!(
        retained.entry_fp128_bytes(),
        expected_fp_bytes,
        "dict {dict_idx}: cached Fp128 byte charge must match exact Vec footprint"
    );
    for probe in [0usize, 1, 17, 100, dict_entries - 1] {
        let code = u32::try_from(probe).expect("code");
        let raw = retained.flat().get_bytes(code).unwrap_or(&[]);
        assert_eq!(
            worker_fps[0][probe],
            fp128_bytes(raw),
            "dict {dict_idx} code {probe}: fp128 mismatch"
        );
    }
    Arc::clone(&worker_fps[0])
}

/// Verifies Query 2 with a fresh pool and registry reuses every Query 1
/// `Arc<FlatDictFp128Table>` with zero additional builds and drains its pool.
///
/// # Panics
///
/// Panics if Query 2 rebuilds any table, returns a distinct `Arc`, or leaks pool bytes.
fn verify_fp128_query2_warm_reuse(
    cache: &ImmutableFileCache,
    keys: &[FlatDictKey],
    q1_fps: &[Arc<crate::storage::file_cache::FlatDictFp128Table>],
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::dtype::{DType, Nullability};

    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use crate::storage::file_cache::flat_dict_fp128_builds;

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
    assert_eq!(
        flat_dict_fp128_builds() - before_q2_builds,
        0,
        "query 2 over warm ImmutableFileCache must perform 0 Fp128 builds"
    );
    drop(q2_reg);
    assert_eq!(q2_pool.reserved(), 0, "query 2 MemoryPool must drain to 0");
}

/// Verifies `RetainedFlatDict::Uncached` and `UncachedNullable` charge exact
/// `Fp128` bytes to the query `MemoryPool` and drain to zero on drop.
///
/// # Panics
///
/// Panics if pool charging, build count, or drop draining assertions fail.
fn verify_fp128_uncached_pool_charging(dict_entries: usize, expected_fp_bytes: usize) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::dtype::{DType, Nullability};

    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use crate::storage::file_cache::flat_dict_fp128_builds;

    let uncached_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let uncached_reg = SharedBorrowedDictRegistry::new(&uncached_pool, false);
    let mut u_ctx = oracle_vortex_session().create_execution_ctx();
    let (u_flat, _) = build_fp128_test_flat_dict("uncached", dict_entries, false);
    let (u_nflat, u_nval) = build_fp128_test_flat_dict("uncached_null", dict_entries, true);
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
    assert_eq!(u_fps.len(), dict_entries);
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
    assert_eq!(un_fps.len(), dict_entries);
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
}

/// Verifies tight-pool refusal on `RetainedFlatDict::Uncached` returns
/// `ResourcesExhausted` with zero builds and `pool.reserved() == 0`.
///
/// # Panics
///
/// Panics if refusal succeeds, runs any build, or leaks pool bytes.
fn verify_fp128_uncached_tight_refusal(dict_entries: usize, expected_fp_bytes: usize) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    use crate::storage::file_cache::flat_dict_fp128_builds;

    let (t_flat, _) = build_fp128_test_flat_dict("tight", dict_entries, false);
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
}

/// Verifies unpooled `ImmutableFileCache` enforces its unified ceiling via CLOCK
/// eviction and refuses secondary `Fp128` builds exceeding its budget.
///
/// # Panics
///
/// Panics if CLOCK eviction, ceiling enforcement, or refusal assertions fail.
fn verify_fp128_unpooled_clock_eviction_and_refusal(
    tenant: DataTenantId,
    obj: ObjectIdentity,
    pool: &Arc<dyn MemoryPool>,
    dict_entries: usize,
    expected_fp_bytes: usize,
) {
    use crate::storage::file_cache::flat_dict_fp128_builds;

    let (f1, _) = build_fp128_test_flat_dict("cap1", dict_entries, false);
    let (f2, _) = build_fp128_test_flat_dict("cap2", dict_entries, false);
    let d1_bytes = f1.retained_bytes();
    let d2_bytes = f2.retained_bytes();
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
    let _e1 = admit_fp128_test_dict(&unpooled_cache, k1, f1, None);
    let e2 = admit_fp128_test_dict(&unpooled_cache, k2, f2, None);
    let _fp2 = e2
        .entry_fp128(pool, None)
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

    let (f3, _) = build_fp128_test_flat_dict("cap3", dict_entries, false);
    let d3_bytes = f3.retained_bytes();
    let too_small_cache =
        ImmutableFileCache::new(d3_bytes + expected_fp_bytes.saturating_sub(1), None);
    let e3 = admit_fp128_test_dict(&too_small_cache, k1, f3, None);
    let before_refused_cap = flat_dict_fp128_builds();
    let cap_err = e3
        .entry_fp128(pool, None)
        .expect_err("secondary Fp128 exceeding cache ceiling must return ResourcesExhausted");
    assert!(matches!(cap_err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(flat_dict_fp128_builds() - before_refused_cap, 0);
    assert_eq!(too_small_cache.flat_dicts_accounted_bytes().0, d3_bytes);
}

/// Verifies pre-clear retained entry A building its secondary `Fp128` never
/// corrupts or charges a replacement entry B admitted under the same key.
///
/// # Panics
///
/// Panics if accounted weight or entry isolation assertions fail.
fn verify_fp128_entry_identity_across_clear(
    tenant: DataTenantId,
    obj: ObjectIdentity,
    pool: &Arc<dyn MemoryPool>,
    dict_entries: usize,
    expected_fp_bytes: usize,
) {
    let k1 = FlatDictKey {
        tenant_id: tenant,
        object: obj,
        col_id: 901,
        dict_slice_id: 0,
    };
    let id_cache = ImmutableFileCache::new(64 << 20, None);
    let (fa, _) = build_fp128_test_flat_dict("entry_a", dict_entries, false);
    let (fb, _) = build_fp128_test_flat_dict("entry_b", dict_entries, false);
    let fb_bytes = fb.retained_bytes();
    let entry_a = admit_fp128_test_dict(&id_cache, k1, fa, None);
    id_cache.clear();
    let entry_b = admit_fp128_test_dict(&id_cache, k1, fb, None);
    assert_eq!(id_cache.flat_dicts_accounted_bytes().0, fb_bytes);
    let fp_a = entry_a
        .entry_fp128(pool, None)
        .expect("retained pre-clear entry A builds Fp128");
    assert_eq!(
        id_cache.flat_dicts_accounted_bytes().0,
        fb_bytes,
        "pre-clear entry A Fp128 build must never charge replacement entry B's weight"
    );
    let fp_b = entry_b
        .entry_fp128(pool, None)
        .expect("replacement entry B builds its own Fp128");
    assert!(!Arc::ptr_eq(&fp_a, &fp_b));
    assert_eq!(
        id_cache.flat_dicts_accounted_bytes().0,
        fb_bytes + expected_fp_bytes,
        "replacement entry B must account only its own base + Fp128 bytes"
    );
}

/// Verifies clean `Fp128` rebuild after `cache.clear()` and tight metadata-pool
/// refusal on `RetainedFlatDict::Cached` with zero builds and zero leaked bytes.
///
/// # Panics
///
/// Panics if rebuild count, refusal error, or metadata release assertions fail.
fn verify_fp128_rebuild_and_tight_metadata_refusal(
    oracle: &crate::resources::OracleResources,
    cache: &ImmutableFileCache,
    keys: &[FlatDictKey],
    pool: &Arc<dyn MemoryPool>,
    idle_oracle: usize,
    dict_entries: usize,
    expected_fp_bytes: usize,
) {
    use crate::storage::file_cache::flat_dict_fp128_builds;

    let oracle_used = || {
        oracle
            .snapshot()
            .expect("oracle snapshot")
            .oracle_memory_used_bytes
    };

    let (re_flat, _) = build_fp128_test_flat_dict("rebuilt", dict_entries, false);
    let re_entry = admit_fp128_test_dict(cache, keys[0], re_flat, None);
    let before_rebuild = flat_dict_fp128_builds();
    let re_fps = re_entry
        .entry_fp128(pool, None)
        .expect("rebuild fp128 after clear");
    assert_eq!(re_fps.len(), dict_entries);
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

    let (tm_flat, _) = build_fp128_test_flat_dict("tight_meta", dict_entries, false);
    let tm_entry = admit_fp128_test_dict(cache, keys[1], tm_flat, None);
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
        .entry_fp128(pool, None)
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
}

/// Runs Query 1 across all admitted dictionaries, verifying exact build count,
/// secondary cache weight, `OracleMetadataResources` charge, and pool drain.
///
/// # Panics
///
/// Panics if build count, cache accounting, metadata charge, or pool drain fails.
fn run_fp128_query1_single_flight(
    oracle: &crate::resources::OracleResources,
    cache: &ImmutableFileCache,
    q1_pool: &Arc<dyn MemoryPool>,
    retained_dicts: &[RetainedFlatDict],
    dict_entries: usize,
    expected_fp_bytes: usize,
) -> (
    Vec<Arc<crate::storage::file_cache::FlatDictFp128Table>>,
    usize,
) {
    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use crate::storage::file_cache::flat_dict_fp128_builds;

    let dict_count = retained_dicts.len();
    let oracle_after_dicts = oracle
        .snapshot()
        .expect("oracle snapshot")
        .oracle_memory_used_bytes;
    let accounted_after_dicts = cache.flat_dicts_accounted_bytes().0;
    let q1_reg = SharedBorrowedDictRegistry::new(q1_pool, false);
    let mut q1_ctx = oracle_vortex_session().create_execution_ctx();
    let before_q1_builds = flat_dict_fp128_builds();
    let q1_fps: Vec<_> = retained_dicts
        .iter()
        .enumerate()
        .map(|(d, retained)| {
            assert_fp128_single_flight_dict(
                &q1_reg,
                &mut q1_ctx,
                retained,
                d,
                dict_entries,
                expected_fp_bytes,
            )
        })
        .collect();
    assert_eq!(
        flat_dict_fp128_builds() - before_q1_builds,
        u64::try_from(dict_count).expect("dict_count"),
        "query 1 must build Fp128 exactly D times across FlatDict + NullableFlatDict"
    );
    assert_eq!(
        cache.flat_dicts_accounted_bytes().0 - accounted_after_dicts,
        dict_count * expected_fp_bytes,
        "lazy Fp128 tables must charge exact secondary weight to ImmutableFileCache"
    );
    let oracle_after_q1_fp = oracle
        .snapshot()
        .expect("oracle snapshot")
        .oracle_memory_used_bytes;
    assert_eq!(
        oracle_after_q1_fp - oracle_after_dicts,
        dict_count * expected_fp_bytes,
        "query 1 cached Fp128 tables must charge exact bytes to OracleMetadataResources"
    );
    drop(q1_reg);
    assert_eq!(
        q1_pool.reserved(),
        0,
        "query 1 MemoryPool must drain to 0 while Fp128 tables stay cached"
    );
    (q1_fps, oracle_after_q1_fp)
}

/// Verifies CLOCK eviction releases evicted entries + `Fp128` reservations and
/// a borrower-held `Arc<FlatDictFp128Table>` keeps its `MetadataReservation`
/// alive across `cache.clear()` until the final borrower drops.
///
/// # Panics
///
/// Panics if eviction, clear accounting, or borrower-pin release fails.
fn verify_fp128_eviction_and_borrower_pin(
    oracle: &crate::resources::OracleResources,
    cache: &ImmutableFileCache,
    pinned_fp: Arc<crate::storage::file_cache::FlatDictFp128Table>,
    oracle_after_q1_fp: usize,
    idle_oracle: usize,
    expected_fp_bytes: usize,
) {
    let oracle_used = || {
        oracle
            .snapshot()
            .expect("oracle snapshot")
            .oracle_memory_used_bytes
    };
    assert!(
        cache.evict_bytes(1) > 0,
        "CLOCK eviction must evict at least one entry"
    );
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
}

/// Part 1 of `cross_query_fp128_cache_and_budget_derived_recycler`: verifies
/// cross-query `Fp128` caching, single-flight sharing, uncached charging,
/// borrower-held reservations across eviction/clear, unpooled ceiling, entry
/// identity across clear, rebuild, and tight metadata refusal.
///
/// # Panics
///
/// Panics if any Part 1 cache accounting or isolation invariant fails.
fn verify_part1_cross_query_fp128_cache() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    const D: usize = 4;
    const DICT_ENTRIES: usize = 4_096;

    let oracle = crate::resources::OracleResources::for_test();
    let idle_oracle = oracle
        .snapshot()
        .expect("oracle snapshot")
        .oracle_memory_used_bytes;
    let cache = Arc::new(ImmutableFileCache::new(64 << 20, Some(oracle.metadata())));
    let tenant = *FIXTURE_TENANT;
    let obj = ObjectIdentity::from_path("warehouse/dictionary_reuse/part-000.vortex", None);
    let expected_fp_bytes = DICT_ENTRIES * size_of::<[u64; 2]>() + size_of::<Vec<[u64; 2]>>();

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
        let (flat, validity) = build_fp128_test_flat_dict(&format!("col{d}"), DICT_ENTRIES, d >= 2);
        retained_dicts.push(admit_fp128_test_dict(&cache, key, flat, validity));
    }
    assert!(
        oracle
            .snapshot()
            .expect("oracle snapshot")
            .oracle_memory_used_bytes
            > idle_oracle,
        "admitted FlatDict entries must charge OracleMetadataResources"
    );

    let q1_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (q1_fps, oracle_after_q1_fp) = run_fp128_query1_single_flight(
        &oracle,
        &cache,
        &q1_pool,
        &retained_dicts,
        DICT_ENTRIES,
        expected_fp_bytes,
    );
    verify_fp128_query2_warm_reuse(&cache, &keys, &q1_fps);
    verify_fp128_uncached_pool_charging(DICT_ENTRIES, expected_fp_bytes);
    verify_fp128_uncached_tight_refusal(DICT_ENTRIES, expected_fp_bytes);

    let pinned_fp = Arc::clone(&q1_fps[0]);
    drop(q1_fps);
    drop(retained_dicts);
    verify_fp128_eviction_and_borrower_pin(
        &oracle,
        &cache,
        pinned_fp,
        oracle_after_q1_fp,
        idle_oracle,
        expected_fp_bytes,
    );
    verify_fp128_unpooled_clock_eviction_and_refusal(
        tenant,
        obj,
        &q1_pool,
        DICT_ENTRIES,
        expected_fp_bytes,
    );
    verify_fp128_entry_identity_across_clear(
        tenant,
        obj,
        &q1_pool,
        DICT_ENTRIES,
        expected_fp_bytes,
    );
    verify_fp128_rebuild_and_tight_metadata_refusal(
        &oracle,
        &cache,
        &keys,
        &q1_pool,
        idle_oracle,
        DICT_ENTRIES,
        expected_fp_bytes,
    );
}

/// Encodes `workers` deterministic `chunk_rows`-row PCO, BitPacked, and OnPair
/// Vortex arrays using an isolated session so encoding never pollutes depot stats.
///
/// # Panics
///
/// Panics if encoding any PCO, BitPacked, or OnPair chunk fails.
fn encode_depot_test_chunks(
    workers: usize,
    chunk_rows: usize,
) -> (
    Vec<vortex::array::ArrayRef>,
    Vec<vortex::array::ArrayRef>,
    Vec<vortex::array::ArrayRef>,
) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;

    let mut build_ctx = oracle_vortex_session().create_execution_ctx();
    let mut pco_chunks = Vec::with_capacity(workers);
    let mut bitpacked_chunks = Vec::with_capacity(workers);
    let mut onpair_chunks = Vec::with_capacity(workers);
    for w in 0..workers {
        let base = i64::try_from(w * chunk_rows).expect("base");
        let pco_prim = PrimitiveArray::from_iter(
            (0..chunk_rows).map(|i| base + i64::try_from(i).expect("row fits i64")),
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
            Buffer::from_iter((0..chunk_rows).map(|i| u32::try_from((i + w) & 0x3FF).unwrap())),
            Validity::NonNullable,
        )
        .into_array();
        let bp = vortex::encodings::fastlanes::BitPackedData::encode(&bp_arr, 10, &mut build_ctx)
            .expect("encode BitPacked chunk");
        bitpacked_chunks.push(bp.into_array());

        let strings: Vec<String> = (0..chunk_rows)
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
    (pco_chunks, bitpacked_chunks, onpair_chunks)
}

/// Runs a parallel worker pass over PCO, BitPacked, and OnPair chunks; when
/// `hold_working_set` is true, workers hold all three decoded arrays across a
/// second barrier before dropping so every worker's buffer set parks in the depot.
///
/// # Panics
///
/// Panics if any worker decode fails, row count mismatches, or thread join panics.
fn run_parallel_depot_decode_pass(
    session: &VortexSession,
    pco_chunks: &[vortex::array::ArrayRef],
    bitpacked_chunks: &[vortex::array::ArrayRef],
    onpair_chunks: &[vortex::array::ArrayRef],
    chunk_rows: usize,
    hold_working_set: bool,
) {
    use std::sync::Barrier;

    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};

    let workers = pco_chunks.len();
    let start_barrier = Barrier::new(workers);
    let hold_barrier = Barrier::new(workers);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let sess = session.clone();
            let pco = pco_chunks[w].clone();
            let bp = bitpacked_chunks[w].clone();
            let op = onpair_chunks[w].clone();
            let start = &start_barrier;
            let hold = &hold_barrier;
            handles.push(scope.spawn(move || {
                let mut ctx = sess.create_execution_ctx();
                start.wait();
                let d_pco = pco
                    .execute::<PrimitiveArray>(&mut ctx)
                    .expect("parallel PCO decode");
                assert_eq!(d_pco.len(), chunk_rows);
                if !hold_working_set {
                    drop(d_pco);
                    let d_bp = bp
                        .execute::<PrimitiveArray>(&mut ctx)
                        .expect("parallel BitPacked decode");
                    assert_eq!(d_bp.len(), chunk_rows);
                    drop(d_bp);
                    let d_op = op
                        .execute::<VarBinViewArray>(&mut ctx)
                        .expect("parallel OnPair decode");
                    assert_eq!(d_op.len(), chunk_rows);
                    drop(d_op);
                    return;
                }
                let d_bp = bp
                    .execute::<PrimitiveArray>(&mut ctx)
                    .expect("warmup BitPacked decode");
                assert_eq!(d_bp.len(), chunk_rows);
                let d_op = op
                    .execute::<VarBinViewArray>(&mut ctx)
                    .expect("warmup OnPair decode");
                assert_eq!(d_op.len(), chunk_rows);
                hold.wait();
                drop(d_op);
                drop(d_bp);
                drop(d_pco);
            }));
        }
        for h in handles {
            h.join().expect("depot worker join");
        }
    });
}

/// Verifies `derive_decode_depot_budget` scales strictly proportionally and
/// `ORACLE_VORTEX_SESSION` remains free of any global decode depot.
///
/// # Panics
///
/// Panics if budget proportionality or global session isolation fails.
fn verify_depot_budget_scaling_and_clean_global_session() {
    assert_eq!(crate::resources::derive_decode_depot_budget(0), 0);
    let b_256m = crate::resources::derive_decode_depot_budget(256 << 20);
    let b_1g = crate::resources::derive_decode_depot_budget(1 << 30);
    let b_4g = crate::resources::derive_decode_depot_budget(4 << 30);
    let b_16g = crate::resources::derive_decode_depot_budget(16 << 30);
    assert!(b_256m > 0);
    assert_eq!(b_1g, b_256m * 4, "1 GiB budget must be 4x 256 MiB budget");
    assert_eq!(b_4g, b_1g * 4, "4 GiB budget must be 4x 1 GiB budget");
    assert_eq!(b_16g, b_4g * 4, "16 GiB budget must be 4x 4 GiB budget");
    assert!(
        oracle_vortex_session()
            .get_opt::<VortexDecodeDepotSession>()
            .is_none(),
        "ORACLE_VORTEX_SESSION must remain free of any global decode depot"
    );
}

/// Verifies 16-worker warmup + zero-allocation steady-state cross-query reuse
/// against a shared budget-derived `DecodeBufferDepot`, and `trim()` release.
///
/// # Panics
///
/// Panics if allocation counts, capacity accounting, or trim assertions fail.
fn verify_depot_budget_and_parallel_reuse(
    pco_chunks: &[vortex::array::ArrayRef],
    bitpacked_chunks: &[vortex::array::ArrayRef],
    onpair_chunks: &[vortex::array::ArrayRef],
    chunk_rows: usize,
) {
    verify_depot_budget_scaling_and_clean_global_session();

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
    run_parallel_depot_decode_pass(
        &query_session,
        pco_chunks,
        bitpacked_chunks,
        onpair_chunks,
        chunk_rows,
        true,
    );
    let warmup_stats = depot.stats();
    assert!(
        warmup_stats.retained_bytes > 0 && warmup_stats.retained_bytes <= derived_budget,
        "warmup retained_bytes ({}) must be in (0..={derived_budget}]",
        warmup_stats.retained_bytes
    );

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

    let query2_session = attach_decode_buffer_depot(oracle_vortex_session().fork(), depot.clone());
    depot.reset_stats();
    run_parallel_depot_decode_pass(
        &query2_session,
        pco_chunks,
        bitpacked_chunks,
        onpair_chunks,
        chunk_rows,
        false,
    );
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
}

/// Initializes a fresh [`crate::resources::OracleResources`] and verifies its
/// depot starts suspended with zero process-ledger bytes and activates on scan
/// attach, returning the active handles and session.
///
/// # Panics
///
/// Panics if suspended start or scan-attach activation invariants fail.
fn init_and_activate_lifecycle_depot() -> (
    crate::resources::OracleResources,
    OracleMetadataResources,
    DecodeBufferDepot,
    VortexSession,
) {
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
    (
        lifecycle_oracle,
        lifecycle_meta,
        lifecycle_depot,
        lifecycle_session,
    )
}

/// Verifies a fresh depot suspends parking on pressure trim while an in-flight
/// buffer is held (so dropping the held buffer frees directly to Global), and
/// returns the handles for owner-drop cycle verification.
///
/// # Panics
///
/// Panics if suspended start, activation, or pressure-trim invariants fail.
fn verify_depot_activation_and_pressure_trim(
    pco_chunk: &vortex::array::ArrayRef,
    onpair_chunk: &vortex::array::ArrayRef,
) -> (
    crate::resources::OracleResources,
    OracleMetadataResources,
    DecodeBufferDepot,
) {
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};

    let (lifecycle_oracle, lifecycle_meta, lifecycle_depot, lifecycle_session) =
        init_and_activate_lifecycle_depot();
    let lifecycle_cap = lifecycle_depot.max_retained_bytes();

    let held_across_pressure = {
        let mut ctx = lifecycle_session.create_execution_ctx();
        let d_pco = pco_chunk
            .clone()
            .execute::<PrimitiveArray>(&mut ctx)
            .expect("lifecycle PCO decode");
        drop(d_pco);
        assert!(
            lifecycle_depot.stats().retained_bytes > 0,
            "active depot must park freed decode buffers"
        );
        onpair_chunk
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
    (lifecycle_oracle, lifecycle_meta, lifecycle_depot)
}

/// Re-activates `lifecycle_depot`, warms it, and drops all external resource
/// handles without calling `trim()` or `clear()`, proving zero `Arc` cycle.
///
/// # Panics
///
/// Panics if parked buffers or backing allocations survive owner drop.
fn verify_depot_owner_drop_without_trim(
    lifecycle_oracle: crate::resources::OracleResources,
    lifecycle_meta: OracleMetadataResources,
    lifecycle_depot: DecodeBufferDepot,
    pco_chunk: &vortex::array::ArrayRef,
) {
    use vortex::array::arrays::PrimitiveArray;

    let owner_drop_session =
        attach_decode_buffer_depot(oracle_vortex_session().fork(), lifecycle_depot.clone());
    {
        let mut ctx = owner_drop_session.create_execution_ctx();
        let d_pco = pco_chunk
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
}

/// Verifies simulated mid-scan cancellation across parallel workers returns
/// parked buffers to the depot and `trim()` frees 100% of backing allocations.
///
/// # Panics
///
/// Panics if cancellation workers fail or `trim()` leaks any backing allocation.
fn verify_depot_mid_scan_cancellation(
    pco_chunks: &[vortex::array::ArrayRef],
    onpair_chunks: &[vortex::array::ArrayRef],
) {
    use std::sync::Barrier;

    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};

    let workers = pco_chunks.len();
    let cancel_oracle = crate::resources::OracleResources::for_test();
    let cancel_depot = cancel_oracle.metadata().decode_depot();
    let cancel_session =
        attach_decode_buffer_depot(oracle_vortex_session().fork(), cancel_depot.clone());
    let cancel_token = CancellationToken::new();
    let cancel_barrier = Barrier::new(workers);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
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
}

/// Part 2 of `cross_query_fp128_cache_and_budget_derived_recycler`: verifies
/// budget scaling, 16-worker parallel depot recycling, pressure trim, owner drop
/// without `trim()`, and mid-scan cancellation.
///
/// # Panics
///
/// Panics if any Part 2 decode-depot invariant fails.
fn verify_part2_decode_buffer_depot() {
    const WORKERS: usize = 16;
    const CHUNK_ROWS: usize = 65_536;

    let (pco_chunks, bitpacked_chunks, onpair_chunks) =
        encode_depot_test_chunks(WORKERS, CHUNK_ROWS);
    verify_depot_budget_and_parallel_reuse(
        &pco_chunks,
        &bitpacked_chunks,
        &onpair_chunks,
        CHUNK_ROWS,
    );
    let (lifecycle_oracle, lifecycle_meta, lifecycle_depot) =
        verify_depot_activation_and_pressure_trim(&pco_chunks[0], &onpair_chunks[0]);
    verify_depot_owner_drop_without_trim(
        lifecycle_oracle,
        lifecycle_meta,
        lifecycle_depot,
        &pco_chunks[0],
    );
    verify_depot_mid_scan_cancellation(&pco_chunks, &onpair_chunks);
}

/// Asserts that `source` is a [`VortexSource`] carrying a
/// [`VortexDecodeDepotSession`] whose capacity matches `expected_budget`.
///
/// # Panics
///
/// Panics if `source` is not a `VortexSource`, lacks a depot, or mismatches capacity.
fn assert_vortex_source_depot_cap<'a>(
    source: &'a Arc<dyn FileSource>,
    expected_budget: usize,
    label: &str,
) -> &'a VortexSource {
    let vx = source.downcast_ref::<VortexSource>().expect(label);
    let depot_session = vx
        .vortex_session()
        .get_opt::<VortexDecodeDepotSession>()
        .expect(label);
    assert_eq!(
        depot_session.depot.max_retained_bytes(),
        expected_budget,
        "{label}: depot cap must match derived managed_memory_bytes budget"
    );
    vx
}

/// Verifies `tenant_reads()` attaches the shared `DecodeBufferDepot` across
/// `HotObjects::Warehouse`, `bind_warehouse_source`, and `HotObjects::Staged`
/// without mutating `ORACLE_VORTEX_SESSION`.
///
/// # Panics
///
/// Panics if any entry point omits the depot, mismatches capacity, or mutates
/// the global session.
fn verify_tenant_reads_attaches_shared_depot(
    warehouse: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    prod_schema: &Arc<Schema>,
) {
    let warehouse_managed = warehouse
        .storage()
        .metadata_resources()
        .expect("warehouse metadata resources")
        .snapshot()
        .expect("warehouse snapshot")
        .plan
        .managed_memory_bytes;
    let expected_warehouse_budget = crate::resources::derive_decode_depot_budget(warehouse_managed);
    let hot_source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(warehouse)),
        tenant,
        prod_schema,
        true,
        Some(1),
    );
    let hot_vx = assert_vortex_source_depot_cap(
        &hot_source,
        expected_warehouse_budget,
        "HotObjects::Warehouse",
    );

    let dist_source = bind_warehouse_source(hot_vx, warehouse, tenant);
    let _ = assert_vortex_source_depot_cap(
        &dist_source,
        expected_warehouse_budget,
        "bind_warehouse_source",
    );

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
            decode_depot: Some(staged_depot),
        },
        tenant,
        prod_schema,
        false,
        Some(1),
    );
    let _ = assert_vortex_source_depot_cap(
        &staged_source,
        crate::resources::derive_decode_depot_budget(512 << 20),
        "HotObjects::Staged",
    );
    drop(staged_source);
    drop(dist_source);
    drop(hot_source);
    assert!(
        oracle_vortex_session()
            .get_opt::<VortexDecodeDepotSession>()
            .is_none(),
        "tenant_reads must never mutate ORACLE_VORTEX_SESSION"
    );
}

/// Writes the 8,192-row front-coded dictionary Vortex file used to test
/// production composite `GROUP BY` `Fp128` reuse and uploads it to `warehouse`.
///
/// # Panics
///
/// Panics if batch construction, Vortex serialization, or object put fails.
async fn write_prod_group_vortex_file(
    warehouse: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    prod_schema: &Arc<Schema>,
) -> (String, usize) {
    let prod_rows = 8_192usize;
    let k_arr = Arc::new(Int64Array::from_iter_values(
        (0..prod_rows).map(|i| i64::try_from(i % 64).expect("i64")),
    ));
    let url_arr = Arc::new(StringArray::from_iter_values((0..prod_rows).map(|i| {
        format!(
            "https://prod.example.org/region-{:02}/path-{:03}",
            i % 8,
            i % 128
        )
    })));
    let val_arr = Arc::new(Int64Array::from_iter_values(
        (0..prod_rows).map(|i| i64::try_from(i).expect("i64")),
    ));
    let batch = RecordBatch::try_new(Arc::clone(prod_schema), vec![k_arr, url_arr, val_arr])
        .expect("prod batch");
    let prod_vx_session = oracle_vortex_session();
    let prod_storage_schema = crate::vortex::storage_schema(prod_schema);
    let vx_arr = prod_vx_session
        .arrow()
        .from_arrow_record_batch(batch, &prod_storage_schema)
        .expect("arrow to vortex");
    let vx_dtype = vx_arr.dtype().clone();
    let prod_strategy = WriteStrategyBuilder::from_session(&prod_vx_session)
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
            BtrBlocksCompressorBuilder::from_session(&prod_vx_session)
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
        prod_schema,
        "dictionary-reuse-prod".to_owned(),
        tenant,
        None,
    );
    let _ = writer
        .finish_with_metadata(seal.segments().expect("seal segments"))
        .await
        .expect("finish prod vortex");
    let file_bytes = Bytes::from(sink);
    let file_len = file_bytes.len();
    let path_str = "warehouse/dictionary_reuse/prod_group.vortex".to_owned();
    warehouse
        .storage()
        .objects()
        .put(&Path::from(path_str.as_str()), file_bytes.into())
        .await
        .expect("put prod vortex file");
    (path_str, file_len)
}

/// Verifies two consecutive production composite `GROUP BY` queries build compact
/// `Fp128` tables once on the cold query and perform zero builds on the warm query.
///
/// # Panics
///
/// Panics if query outputs differ, pools leak, or build counters mismatch.
async fn verify_prod_composite_group_by_fp128_reuse(
    warehouse: &Arc<BifrostIcebergStorage>,
    prod_schema: &Arc<Schema>,
    path_str: &str,
    file_len: usize,
) {
    use crate::storage::file_cache::flat_dict_fp128_builds;

    let sql = "SELECT k, url, COUNT(*) AS c, SUM(val) AS s FROM t GROUP BY k, url ORDER BY c DESC, k, url LIMIT 10";
    let prod_file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable_file_cache");

    let before_q1_flat = flat_dict_fp128_builds();
    let before_q1_fp = prod_file_cache
        .dict_hot_path_stats()
        .fingerprint_only_builds;
    let prod_q1_pool = RecordingMemoryPool::new(64 << 20);
    let prod_q1 = run_front_coded_test_sql(
        Arc::clone(warehouse),
        Arc::clone(prod_schema),
        path_str.to_owned(),
        file_len,
        sql.to_owned(),
        Arc::clone(&prod_q1_pool),
    )
    .await;
    let prod_q1_flat_builds = flat_dict_fp128_builds() - before_q1_flat;
    let prod_q1_fp_builds = prod_file_cache
        .dict_hot_path_stats()
        .fingerprint_only_builds
        - before_q1_fp;
    assert_eq!(prod_q1_pool.reserved(), 0);

    let before_q2_flat = flat_dict_fp128_builds();
    let before_q2_fp = prod_file_cache
        .dict_hot_path_stats()
        .fingerprint_only_builds;
    let prod_q2_pool = RecordingMemoryPool::new(64 << 20);
    let prod_q2 = run_front_coded_test_sql(
        Arc::clone(warehouse),
        Arc::clone(prod_schema),
        path_str.to_owned(),
        file_len,
        sql.to_owned(),
        Arc::clone(&prod_q2_pool),
    )
    .await;
    let prod_q2_flat_builds = flat_dict_fp128_builds() - before_q2_flat;
    let prod_q2_fp_builds = prod_file_cache
        .dict_hot_path_stats()
        .fingerprint_only_builds
        - before_q2_fp;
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
}

/// Writes a multi-chunk sealed Vortex file of `total_rows` rows and uploads it
/// to `warehouse`, returning `(object_path, file_bytes)`.
///
/// # Panics
///
/// Panics if batch construction, serialization, or warehouse upload fails.
async fn write_prod_multi_chunk_vortex_file(
    warehouse: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    prod_schema: &Arc<Schema>,
    total_rows: usize,
) -> (String, Bytes) {
    let multi_k = Arc::new(Int64Array::from_iter_values(
        (0..total_rows).map(|i| i64::try_from(i % 64).expect("i64")),
    ));
    let multi_url = Arc::new(StringArray::from_iter_values((0..total_rows).map(|i| {
        format!(
            "https://cancel.example.org/region-{:02}/path-{:03}",
            i % 8,
            i % 128
        )
    })));
    let multi_val = Arc::new(Int64Array::from_iter_values(
        (0..total_rows).map(|i| i64::try_from(i).expect("i64")),
    ));
    let multi_batch =
        RecordBatch::try_new(Arc::clone(prod_schema), vec![multi_k, multi_url, multi_val])
            .expect("multi batch");
    let prod_vx_session = oracle_vortex_session();
    let prod_storage_schema = crate::vortex::storage_schema(prod_schema);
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
        prod_schema,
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
    warehouse
        .storage()
        .objects()
        .put(
            &Path::from(multi_path.as_str()),
            multi_file_bytes.clone().into(),
        )
        .await
        .expect("put multi vortex file");
    (multi_path, multi_file_bytes)
}

/// Builds a full-file `DataSourceExec` over a warehouse Vortex object.
///
/// # Panics
///
/// Panics if `file_len` does not fit in `u64`.
fn build_warehouse_full_scan(
    warehouse: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    prod_schema: &Arc<Schema>,
    path: &str,
    file_len: usize,
) -> Arc<dyn ExecutionPlan> {
    let source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(warehouse)),
        tenant,
        prod_schema,
        true,
        Some(1),
    );
    let config = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
        datafusion::execution::object_store::ObjectStoreUrl::local_filesystem(),
        source,
    )
    .with_file(PartitionedFile::new(
        path.to_owned(),
        u64::try_from(file_len).expect("len"),
    ))
    .build();
    DataSourceExec::from_data_source(config)
}

/// Verifies consecutive full `tenant_reads()` scans warm the shared warehouse
/// `DecodeBufferDepot` on scan 1 and achieve zero backing allocations on scan 2.
///
/// # Panics
///
/// Panics if scan row counts, depot stats, or reservation assertions fail.
async fn verify_prod_cross_query_depot_reuse(
    warehouse: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    prod_schema: &Arc<Schema>,
    multi_path: &str,
    file_len: usize,
    total_rows: usize,
) {
    let warehouse_depot = warehouse
        .storage()
        .metadata_resources()
        .expect("warehouse metadata resources")
        .decode_depot();
    warehouse_depot.trim();
    warehouse_depot.reset_stats();

    let q1_exec = build_warehouse_full_scan(warehouse, tenant, prod_schema, multi_path, file_len);
    let q1_batches = datafusion::physical_plan::collect(
        Arc::clone(&q1_exec),
        datafusion::prelude::SessionContext::new().task_ctx(),
    )
    .await
    .expect("full scan 1");
    assert_eq!(
        q1_batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
        total_rows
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
    let q2_exec = build_warehouse_full_scan(warehouse, tenant, prod_schema, multi_path, file_len);
    let q2_batches = datafusion::physical_plan::collect(
        Arc::clone(&q2_exec),
        datafusion::prelude::SessionContext::new().task_ctx(),
    )
    .await
    .expect("full scan 2");
    assert_eq!(
        q2_batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
        total_rows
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
}

/// Verifies the resource governor auto-trims warm parked buffers in the
/// warehouse `DecodeBufferDepot` under memory pressure before returning OOM.
///
/// # Panics
///
/// Panics if premature trim occurs or pressure-triggered auto-trim fails.
fn verify_prod_pressure_triggered_auto_trim(warehouse: &Arc<BifrostIcebergStorage>) {
    let warehouse_meta = warehouse
        .storage()
        .metadata_resources()
        .expect("warehouse metadata resources");
    let warehouse_depot = warehouse_meta.decode_depot();
    let parked_before_pressure = warehouse_depot.reserved_bytes();
    assert!(parked_before_pressure > 0);
    let snap_before = warehouse_meta
        .snapshot()
        .expect("warehouse snapshot before pressure");
    let managed_cap = snap_before.plan.managed_memory_bytes;
    let headroom = managed_cap.saturating_sub(snap_before.governed_memory_used_bytes);
    let squeeze_filler = (headroom > 0).then(|| {
        warehouse_meta
            .try_reserve_metadata(headroom)
            .expect("reserve remaining governed headroom")
    });
    assert_eq!(
        warehouse_depot.reserved_bytes(),
        parked_before_pressure,
        "filling free headroom must not trim the decode depot prematurely"
    );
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
}

/// Verifies dropping an unfinished production `DataSourceExec` stream mid-scan
/// returns in-flight buffers to the warehouse depot and `trim()` frees 100% of
/// backing allocations.
///
/// # Panics
///
/// Panics if stream execution fails, unread rows are absent, or trim leaks.
async fn verify_prod_mid_stream_cancellation(
    warehouse: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    prod_schema: &Arc<Schema>,
    multi_path: &str,
    file_len: usize,
    total_rows: usize,
) {
    let warehouse_depot = warehouse
        .storage()
        .metadata_resources()
        .expect("warehouse metadata resources")
        .decode_depot();
    warehouse_depot.trim();
    warehouse_depot.reset_stats();
    let scan_exec = build_warehouse_full_scan(warehouse, tenant, prod_schema, multi_path, file_len);
    let task_ctx = datafusion::prelude::SessionContext::new().task_ctx();
    let mut stream = scan_exec.execute(0, task_ctx).expect("execute scan stream");
    let first_batch = stream
        .next()
        .await
        .expect("stream yields at least one batch")
        .expect("first batch ok");
    assert!(
        first_batch.num_rows() > 0 && first_batch.num_rows() < total_rows,
        "mid-stream cancel must stop with unread rows remaining (got {} of {total_rows})",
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
}

/// Builds a full-file `DataSourceExec` over a local staged Vortex file bound to
/// `decode_depot`.
///
/// # Panics
///
/// Panics if `file_len` does not fit in `u64`.
fn build_staged_full_scan(
    decode_depot: &DecodeBufferDepot,
    tenant: DataTenantId,
    prod_schema: &Arc<Schema>,
    staged_file_path: &std::path::Path,
    file_len: usize,
) -> Arc<dyn ExecutionPlan> {
    let source = vortex_source_with_options(
        &HotObjects::Staged {
            lease: None,
            decode_depot: Some(decode_depot.clone()),
        },
        tenant,
        prod_schema,
        false,
        Some(1),
    );
    let config = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
        datafusion::execution::object_store::ObjectStoreUrl::local_filesystem(),
        source,
    )
    .with_file(PartitionedFile::new(
        staged_file_path.to_string_lossy().into_owned(),
        u64::try_from(file_len).expect("len"),
    ))
    .build();
    DataSourceExec::from_data_source(config)
}

/// Verifies a Scribe-only staged follower (`oracle_enabled == false`) reuses
/// warm depot buffers across consecutive `HotObjects::Staged` scans with zero
/// backing allocations on scan 2 and releases all parked buffers on runtime drop.
///
/// # Panics
///
/// Panics if file write, staged scans, depot stats, or drop cleanup fail.
async fn verify_scribe_only_staged_follower_reuse(
    dir_path: &std::path::Path,
    tenant: DataTenantId,
    prod_schema: &Arc<Schema>,
    multi_file_bytes: &Bytes,
    total_rows: usize,
) {
    let staged_file_path = dir_path.join("staged_scribe_only.vortex");
    std::fs::write(&staged_file_path, multi_file_bytes).expect("write staged vortex file");
    let scribe_only_runtime = crate::resources::BifrostRuntimeResources::composed_for_test(
        512 << 20,
        512 << 20,
        [crate::resources::BifrostRole::Scribe],
    );
    let scribe_only_depot = scribe_only_runtime
        .scribe()
        .expect("scribe-only role")
        .decode_depot();
    let staged_q1_exec = build_staged_full_scan(
        &scribe_only_depot,
        tenant,
        prod_schema,
        &staged_file_path,
        multi_file_bytes.len(),
    );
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
        total_rows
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
    let staged_q2_exec = build_staged_full_scan(
        &scribe_only_depot,
        tenant,
        prod_schema,
        &staged_file_path,
        multi_file_bytes.len(),
    );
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
        total_rows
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

/// Part 3 of `cross_query_fp128_cache_and_budget_derived_recycler`: verifies
/// production entry points, composite `GROUP BY` `Fp128` reuse, cross-query
/// warehouse depot reuse, pressure-triggered auto-trim, mid-stream production
/// cancellation, and Scribe-only staged follower reuse.
///
/// # Panics
///
/// Panics if any Part 3 production scan or depot invariant fails.
async fn verify_part3_production_depot_and_fp128() {
    let tenant = *FIXTURE_TENANT;
    let dir = tempfile::tempdir().expect("dictionary_reuse tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let prod_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
        Field::new("val", DataType::Int64, false),
    ]));

    verify_tenant_reads_attaches_shared_depot(&warehouse, tenant, &prod_schema);

    let (path_str, file_len) = write_prod_group_vortex_file(&warehouse, tenant, &prod_schema).await;
    verify_prod_composite_group_by_fp128_reuse(&warehouse, &prod_schema, &path_str, file_len).await;

    let multi_total_rows = 2 * VORTEX_EXECUTION_BATCH_ROWS;
    let (multi_path, multi_file_bytes) =
        write_prod_multi_chunk_vortex_file(&warehouse, tenant, &prod_schema, multi_total_rows)
            .await;

    verify_prod_cross_query_depot_reuse(
        &warehouse,
        tenant,
        &prod_schema,
        &multi_path,
        multi_file_bytes.len(),
        multi_total_rows,
    )
    .await;
    verify_prod_pressure_triggered_auto_trim(&warehouse);
    verify_prod_mid_stream_cancellation(
        &warehouse,
        tenant,
        &prod_schema,
        &multi_path,
        multi_file_bytes.len(),
        multi_total_rows,
    )
    .await;
    verify_scribe_only_staged_follower_reuse(
        dir.path(),
        tenant,
        &prod_schema,
        &multi_file_bytes,
        multi_total_rows,
    )
    .await;
}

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
    verify_part1_cross_query_fp128_cache();
    verify_part2_decode_buffer_depot();
    verify_part3_production_depot_and_fp128().await;
}
