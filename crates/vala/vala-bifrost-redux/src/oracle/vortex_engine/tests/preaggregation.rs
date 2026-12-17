/// Builds a [`crate::storage::file_cache::FlatDict`] from `entries` with the
/// requested `is_sorted` flag.
///
/// # Panics
///
/// Panics if the total byte length overflows `u32`.
fn preagg_build_flat_dict_from_strings(
    entries: &[String],
    is_sorted: bool,
) -> crate::storage::file_cache::FlatDict {
    let mut offsets = Vec::with_capacity(entries.len() + 1);
    let mut bytes = Vec::new();
    offsets.push(0u32);
    for s in entries {
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("offset fits in u32"));
    }
    crate::storage::file_cache::FlatDict {
        offsets: vortex::buffer::Buffer::from(offsets),
        bytes,
        is_sorted,
        empty_code: None,
        is_binary: false,
    }
}

/// Inserts `flat` into `cache` under `(tenant_id, path)` and returns the pinned
/// [`crate::storage::file_cache::ChargedEntry`].
///
/// # Panics
///
/// Panics if cache admission fails or returns a non-cached outcome.
fn preagg_cache_flat_dict(
    cache: &crate::storage::file_cache::ImmutableFileCache,
    tenant_id: wyrd_spec::DataTenantId,
    path: &str,
    flat: crate::storage::file_cache::FlatDict,
) -> Arc<crate::storage::file_cache::ChargedEntry<crate::storage::file_cache::FlatDict>> {
    use crate::storage::file_cache::{CacheOutcome, FlatDictKey, ObjectIdentity};

    let est = flat.retained_bytes();
    let CacheOutcome::Cached(entry) = cache
        .get_or_insert_flat_dict(
            FlatDictKey {
                tenant_id,
                object: ObjectIdentity::from_path(path, None),
                col_id: 0,
                dict_slice_id: 0,
            },
            est,
            || Ok::<_, ()>(flat),
        )
        .expect("cache flat dict")
    else {
        panic!("expected cached flat dict");
    };
    entry
}

/// Builds a cached [`crate::storage::file_cache::FlatDict`] from `entries` and
/// wraps it as a non-nullable UTF-8 Vortex array.
///
/// # Panics
///
/// Panics if offset conversion or cache admission fails.
fn preagg_build_cached_flat_arr(
    cache: &crate::storage::file_cache::ImmutableFileCache,
    tenant_id: wyrd_spec::DataTenantId,
    path: &str,
    entries: &[String],
    is_sorted: bool,
) -> vortex::array::ArrayRef {
    use crate::storage::file_cache::{RetainedFlatDict, varbin_array_from_retained_flat_dict};
    use vortex::dtype::{DType, Nullability};

    let flat = preagg_build_flat_dict_from_strings(entries, is_sorted);
    let entry = preagg_cache_flat_dict(cache, tenant_id, path, flat);
    varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(entry),
        DType::Utf8(Nullability::NonNullable),
    )
}

/// Constructs a three-column dictionary [`super::vector::DecodedSegment`]
/// sharing `codes_vec` across key (`raw_arr` + optional `compacted`), length
/// (`len_arr`), and raw-value (`raw_arr`) columns.
fn preagg_make_three_col_dict_seg(
    codes_vec: Vec<u32>,
    raw_arr: vortex::array::ArrayRef,
    len_arr: vortex::array::ArrayRef,
    compacted: Option<super::dict_eval::CompactedDict>,
) -> super::vector::DecodedSegment {
    use super::vector::{DecodedSegment, DictCodes, VortexColumn};
    use vortex::mask::Mask;

    let len = codes_vec.len();
    let prim = PrimitiveArray::from_iter(codes_vec);
    let shared_codes = DictCodes::Primitive(prim);
    let mask = Mask::new_true(len);
    DecodedSegment {
        len,
        columns: vec![
            VortexColumn::Dict {
                codes: shared_codes.clone(),
                codes_validity: mask.clone(),
                values: raw_arr.clone(),
                compacted,
                offset: 0,
                len,
            },
            VortexColumn::Dict {
                codes: shared_codes.clone(),
                codes_validity: mask.clone(),
                values: len_arr,
                compacted: None,
                offset: 0,
                len,
            },
            VortexColumn::Dict {
                codes: shared_codes,
                codes_validity: mask,
                values: raw_arr,
                compacted: None,
                offset: 0,
                len,
            },
        ],
    }
}

/// Builds a strictly lexicographically sorted `num_domains * per_domain`
/// [`crate::storage::file_cache::FlatDict`] alongside its domain remap table
/// and byte-length dictionary.
///
/// # Panics
///
/// Panics if offsets, domain IDs, or string lengths overflow integer bounds.
fn preagg_build_300k_sorted_flat_dict(
    num_domains: usize,
    per_domain: usize,
) -> (crate::storage::file_cache::FlatDict, Vec<u32>, Vec<i32>) {
    let raw_dict_len = num_domains * per_domain;
    let mut offsets = Vec::with_capacity(raw_dict_len + 1);
    let mut bytes = Vec::with_capacity(raw_dict_len * 48);
    let mut remap = Vec::with_capacity(raw_dict_len);
    let mut octet_lens = Vec::with_capacity(raw_dict_len);
    offsets.push(0u32);
    for d in 0..num_domains {
        for p in 0..per_domain {
            // Varying suffix lengths so AVG(octet_length) is non-trivial.
            let extra = (p % 7) + 1;
            let s = format!(
                "https://domain-{d:03}.example.com/p/{p:06}/{}",
                "x".repeat(extra)
            );
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("offset fits in u32"));
            remap.push(u32::try_from(d).expect("domain id fits in u32"));
            octet_lens.push(i32::try_from(s.len()).expect("len fits in i32"));
        }
    }
    let flat = crate::storage::file_cache::FlatDict {
        offsets: vortex::buffer::Buffer::from(offsets),
        bytes,
        is_sorted: true,
        empty_code: None,
        is_binary: false,
    };
    (flat, remap, octet_lens)
}

/// Computes exact `(count, sum_len, min_url)` reference aggregates per domain
/// across `seg1_codes` and `seg2_codes`.
///
/// # Panics
///
/// Panics if any dictionary code is out of bounds or not valid UTF-8.
fn preagg_compute_300k_expected(
    flat: &crate::storage::file_cache::FlatDict,
    octet_lens: &[i32],
    seg1_codes: &[u32],
    seg2_codes: &[u32],
    per_domain: usize,
) -> std::collections::BTreeMap<String, (u64, f64, String)> {
    let mut expected: std::collections::BTreeMap<String, (u64, f64, String)> =
        std::collections::BTreeMap::new();
    for &code in seg1_codes.iter().chain(seg2_codes.iter()) {
        let d = (code as usize) / per_domain;
        let dom = format!("domain-{d:03}.example.com");
        let s = std::str::from_utf8(flat.get_bytes(code).expect("valid code"))
            .expect("utf8")
            .to_owned();
        let l = f64::from(octet_lens[code as usize]);
        expected
            .entry(dom)
            .and_modify(|(cnt, sum, min_s)| {
                *cnt += 1;
                *sum += l;
                if s < *min_s {
                    *min_s = s.clone();
                }
            })
            .or_insert((1, l, s));
    }
    expected
}

/// Builds the 300,000-entry compacted sorted-`FlatDict` two-segment fixture
/// (with distinct outer `ArrayRef` wrappers over one canonical `FlatDict`) and
/// its exact per-domain reference aggregates.
///
/// # Panics
///
/// Panics if setup assertions or cache insertion fail.
fn preagg_build_300k_two_seg_fixture() -> (
    super::vector::DecodedSegment,
    super::vector::DecodedSegment,
    std::collections::BTreeMap<String, (u64, f64, String)>,
) {
    use super::dict_eval::CompactedDict;
    use crate::storage::file_cache::{
        ImmutableFileCache, RetainedFlatDict, varbin_array_from_retained_flat_dict,
    };
    use uuid::Uuid;
    use vortex::dtype::{DType, Nullability};
    use wyrd_spec::DataTenantId;

    let num_domains = 100usize;
    let per_domain = 3_000usize; // 300,000 > 262,144
    let (flat, remap, octet_lens) = preagg_build_300k_sorted_flat_dict(num_domains, per_domain);

    let cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
    let tenant_id = DataTenantId::new(Uuid::now_v7()).expect("valid tenant id");
    let raw_entry =
        preagg_cache_flat_dict(&cache, tenant_id, "test/q28_300k_raw.vortex", flat.clone());

    // Build distinct outer ArrayRefs (non-nullable vs nullable) wrapping the
    // exact same canonical FlatDict to verify canonical identity matching.
    let raw_arr_seg1 = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(Arc::clone(&raw_entry)),
        DType::Utf8(Nullability::NonNullable),
    );
    let raw_arr_seg2 = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(raw_entry),
        DType::Utf8(Nullability::Nullable),
    );
    assert!(
        !vortex::array::ArrayRef::ptr_eq(&raw_arr_seg1, &raw_arr_seg2),
        "test setup must use distinct outer ArrayRef wrappers over the same FlatDict"
    );

    let dom_strings: Vec<String> = (0..num_domains)
        .map(|d| format!("domain-{d:03}.example.com"))
        .collect();
    let unique_values = preagg_build_cached_flat_arr(
        &cache,
        tenant_id,
        "test/q28_300k_dom.vortex",
        &dom_strings,
        true,
    );
    let compacted = CompactedDict {
        remap: Arc::new(remap),
        unique_values,
    };
    let len_dict_values = PrimitiveArray::from_iter(octet_lens.clone()).into_array();

    // Two segments spanning codes across all 100 domains, including codes > 262,144.
    let seg1_codes: Vec<u32> = (0..2_000u32)
        .map(|i| {
            let d = (i as usize) % num_domains;
            let p = ((i as usize) * 37 + 150) % per_domain;
            u32::try_from(d * per_domain + p).expect("code fits")
        })
        .collect();
    let seg2_codes: Vec<u32> = (0..2_000u32)
        .map(|i| {
            let d = (i as usize) % num_domains;
            let p = ((i as usize) * 19 + 5) % per_domain;
            u32::try_from(d * per_domain + p).expect("code fits")
        })
        .collect();

    let expected =
        preagg_compute_300k_expected(&flat, &octet_lens, &seg1_codes, &seg2_codes, per_domain);
    let seg1 = preagg_make_three_col_dict_seg(
        seg1_codes,
        raw_arr_seg1,
        len_dict_values.clone(),
        Some(compacted.clone()),
    );
    let seg2 =
        preagg_make_three_col_dict_seg(seg2_codes, raw_arr_seg2, len_dict_values, Some(compacted));
    (seg1, seg2, expected)
}

/// Extracts `(count, avg_sum, min_str)` per domain key from flushed worker parts
/// for `[CountStar, Avg, MinBytes]` aggregate layouts.
///
/// # Panics
///
/// Panics if any key or minimum string is null or invalid UTF-8, or if the
/// `AVG` count disagrees with `COUNT(*)`.
fn preagg_collect_count_avg_min_flushed(
    finished: &super::ingest::FinishedWorkerParts<super::german_str::HashedGermanStr>,
    store: &StrStore<'_>,
    agg_count: usize,
) -> std::collections::BTreeMap<String, (u64, f64, String)> {
    let mut actual: std::collections::BTreeMap<String, (u64, f64, String)> =
        std::collections::BTreeMap::new();
    for part in &finished.flushed {
        for fp in part {
            for (i, hk) in fp.keys.iter().enumerate() {
                let mut key_str = String::new();
                store.resolve_resident_bytes(hk.str, |opt| {
                    key_str = std::str::from_utf8(opt.expect("non-null domain"))
                        .expect("utf8")
                        .to_owned();
                });
                let base = i * agg_count;
                let cnt = fp.accs[base].lo;
                let avg_slot: AccSlot = fp.accs[base + 1];
                assert_eq!(avg_slot.hi, cnt);
                let avg_sum = f64::from_bits(avg_slot.lo);
                let min_slot = fp.accs[base + 2];
                let min_gs = GermanStr::from_u64_pair(min_slot.lo, min_slot.hi);
                let mut min_str = String::new();
                store.resolve_resident_bytes(min_gs, |opt| {
                    min_str = std::str::from_utf8(opt.expect("non-null min"))
                        .expect("utf8")
                        .to_owned();
                });
                actual.insert(key_str, (cnt, avg_sum, min_str));
            }
        }
    }
    actual
}

/// Asserts exact domain-by-domain `(count, avg_sum, min_str)` parity between
/// `actual` and `expected`.
///
/// # Panics
///
/// Panics if map sizes differ, any domain is missing, or any aggregate differs.
fn preagg_assert_count_avg_min_map(
    actual: &std::collections::BTreeMap<String, (u64, f64, String)>,
    expected: &std::collections::BTreeMap<String, (u64, f64, String)>,
) {
    assert_eq!(actual.len(), expected.len());
    for (dom, (exp_cnt, exp_sum, exp_min)) in expected {
        let (act_cnt, act_sum, act_min) = actual
            .get(dom)
            .unwrap_or_else(|| panic!("missing domain {dom}"));
        assert_eq!(act_cnt, exp_cnt, "COUNT(*) mismatch for {dom}");
        assert!(
            (act_sum - exp_sum).abs() < 1e-9,
            "AVG sum mismatch for {dom}: got {act_sum}, expected {exp_sum}"
        );
        assert_eq!(act_min, exp_min, "MIN(Referer) mismatch for {dom}");
    }
}

/// Verifies that `PendingDictPreAgg` admits a `> 262,144`-entry (`300,000`-entry)
/// sorted [`crate::storage::file_cache::FlatDict`] compacted to 100 domains with
/// `COUNT(*)`, `AVG(octet_length)`, and `MIN(Referer)` in direct-compacted mode
/// across multiple segments sharing distinct outer `ArrayRef` wrappers over the
/// same canonical `FlatDict`, proving exact parity, zero row-by-row fallback,
/// and compact memory usage well below raw-dictionary size (`300_000 * 8 B = 2.4 MiB`).
#[test]
fn pending_dict_pre_agg_admits_large_compacted_sorted_flat_dict_with_exact_parity() {
    use super::ingest::{PendingDictPreAgg, WorkerKeyState};
    use vortex::VortexSessionDefault as _;
    use vortex::session::VortexSession;

    let (seg1, seg2, expected) = preagg_build_300k_two_seg_fixture();
    let aggs = vec![
        AggKind::CountStar,
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Int32,
            input_nullable: false,
        },
        AggKind::MinBytes {
            proj_col: 2,
            data_type: DataType::Utf8View,
        },
    ];
    let scatter_spec = ScatterSpec::build(&aggs);

    // Tight pool (1 MiB) — strictly smaller than a raw 300,000-entry `dict_counts`
    // array (`2.4 MiB`), proving direct-compacted streaming allocates only
    // `compacted_len`-sized arrays (~6 KiB).
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let session = VortexSession::default();
    let mut vx_ctx = session.create_execution_ctx();
    let mut wks = WorkerKeyState::new(&aggs, &scatter_spec);
    let initial_wks_bytes = wks.allocated_bytes();
    let mut pending = PendingDictPreAgg::default();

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
        assert!(
            pending
                .try_ingest_segment(&mut wks, 0, &seg1, &aggs, &mut scratch)
                .expect("ingest seg1"),
            "PendingDictPreAgg must admit 300,000-entry compacted sorted FlatDict seg1 without fallback"
        );
        // Canonical FlatDict identity: seg2 uses a distinct outer ArrayRef wrapper
        // over the same FlatDict, so seg1 must NOT have flushed into `wks` yet.
        assert!(
            pending
                .try_ingest_segment(&mut wks, 0, &seg2, &aggs, &mut scratch)
                .expect("ingest seg2"),
            "PendingDictPreAgg must admit seg2 via canonical FlatDict identity without fallback"
        );
        assert_eq!(
            wks.allocated_bytes(),
            initial_wks_bytes,
            "canonical FlatDict match must accumulate across seg1 and seg2 without mid-slice flush"
        );
        pending
            .flush_into(&mut wks, &aggs, &mut scratch)
            .expect("flush direct-compacted pre-agg");
    }
    drop(pending);
    let finished = wks.finish(0, &aggs).expect("finish");
    let store = StrStore::single(&local_dicts, arena.as_slice());
    let actual = preagg_collect_count_avg_min_flushed(&finished, &store, aggs.len());
    preagg_assert_count_avg_min_map(&actual, &expected);

    drop(shared_dicts);
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 after dropping pre-agg and registry"
    );
}

/// Builds a 64-row segment backed by a 300,000-entry uncompacted cached
/// [`crate::storage::file_cache::FlatDict`] requiring >= 2.4 MiB for `dict_counts`.
///
/// # Panics
///
/// Panics if offset conversion or cache insertion fails.
fn preagg_build_300k_uncompacted_seg() -> super::vector::DecodedSegment {
    use super::vector::{DecodedSegment, DictCodes, VortexColumn};
    use crate::storage::file_cache::{
        FlatDict, ImmutableFileCache, RetainedFlatDict, varbin_array_from_retained_flat_dict,
    };
    use uuid::Uuid;
    use vortex::dtype::{DType, Nullability};
    use vortex::mask::Mask;
    use wyrd_spec::DataTenantId;

    let dict_len = 300_000usize;
    let mut offsets = Vec::with_capacity(dict_len + 1);
    let mut bytes = Vec::with_capacity(dict_len * 16);
    offsets.push(0u32);
    for i in 0..dict_len {
        let s = format!("key-{i:06}");
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("offset fits in u32"));
    }
    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::from(offsets),
        bytes,
        is_sorted: true,
        empty_code: None,
        is_binary: false,
    };
    let cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
    let tenant_id = DataTenantId::new(Uuid::now_v7()).expect("valid tenant id");
    let entry = preagg_cache_flat_dict(&cache, tenant_id, "test/tight_pool_300k.vortex", flat);
    let values = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(entry),
        DType::Utf8(Nullability::NonNullable),
    );
    let codes = PrimitiveArray::from_iter((0..64u32).map(|i| i * 1_000));
    DecodedSegment {
        len: 64,
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(codes),
            codes_validity: Mask::new_true(64),
            values,
            compacted: None,
            offset: 0,
            len: 64,
        }],
    }
}

/// Verifies that a tight [`datafusion::execution::memory_pool::GreedyMemoryPool`]
/// rejects an oversized uncompacted `PendingDictPreAgg` pre-allocation BEFORE
/// allocating, falling back cleanly (`Ok(false)`) with `pool.reserved() == 0`.
#[test]
fn pending_dict_pre_agg_rejects_oversized_alloc_under_tight_pool_with_zero_reserved() {
    use super::ingest::{PendingDictPreAgg, WorkerKeyState};
    use vortex::VortexSessionDefault as _;
    use vortex::session::VortexSession;

    let seg = preagg_build_300k_uncompacted_seg();
    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    // 64 KiB pool: far below the 2.4 MiB needed for 300,000-entry `dict_counts`.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let session = VortexSession::default();
    let mut vx_ctx = session.create_execution_ctx();
    let mut wks = WorkerKeyState::new(&aggs, &scatter_spec);
    let mut pending = PendingDictPreAgg::default();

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
        let admitted = pending
            .try_ingest_segment(&mut wks, 0, &seg, &aggs, &mut scratch)
            .expect("oversized pre-agg must cleanly fall back rather than panicking");
        assert!(
            !admitted,
            "tight 64 KiB pool must reject 2.4 MiB PendingDictPreAgg pre-allocation"
        );
    }

    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must remain 0 after rejecting oversized PendingDictPreAgg pre-allocation"
    );
    drop(pending);
    drop(shared_dicts);
    assert_eq!(pool.reserved(), 0);
}

/// Reference aggregate tuple `(count, sum_i64, avg_sum, avg_cnt, min_url)` for
/// multi-mode `PendingDictPreAgg` transition tests.
type PreaggRefAgg = (u64, i64, f64, u64, String);

/// Records one row's contribution into the `expected` reference aggregate map.
fn preagg_record_ref_agg(
    expected: &mut std::collections::BTreeMap<Option<String>, PreaggRefAgg>,
    dom: Option<String>,
    url: &str,
    len: i32,
) {
    expected
        .entry(dom)
        .and_modify(|(cnt, sum_i64, avg_sum, avg_cnt, min_s)| {
            *cnt += 1;
            *sum_i64 += i64::from(len);
            *avg_sum += f64::from(len);
            *avg_cnt += 1;
            if url < min_s.as_str() {
                min_s.clear();
                min_s.push_str(url);
            }
        })
        .or_insert_with(|| (1, i64::from(len), f64::from(len), 1, url.to_owned()));
}

/// Builds Target 1 (unsorted fallback-compacted segment with 6 domains and a
/// `COMPACT_NULL_ID` raw entry) and records its rows into `expected`.
///
/// # Panics
///
/// Panics if integer conversions or cache insertion fail.
fn preagg_build_mode_switch_t1(
    cache: &crate::storage::file_cache::ImmutableFileCache,
    tenant_id: wyrd_spec::DataTenantId,
    expected: &mut std::collections::BTreeMap<Option<String>, PreaggRefAgg>,
) -> super::vector::DecodedSegment {
    use super::dict_eval::{COMPACT_NULL_ID, CompactedDict};

    let t1_domains: Vec<String> = (0..6).map(|d| format!("dom-{d:02}.example.com")).collect();
    let mut t1_urls = Vec::new();
    let mut t1_remap = Vec::new();
    let mut t1_lens = Vec::new();
    // Intentionally unsorted order across domains.
    for d in (0..6).rev() {
        for p in 0..4 {
            let s = format!(
                "https://dom-{d:02}.example.com/s/{p}/{}",
                "a".repeat(p * 3 + 1)
            );
            t1_lens.push(i32::try_from(s.len()).expect("len fits"));
            t1_urls.push(s);
            t1_remap.push(u32::try_from(d).expect("cid fits"));
        }
    }
    let null_url_1 = "https://null-1.example.com/z".to_owned();
    t1_lens.push(i32::try_from(null_url_1.len()).expect("len fits"));
    t1_urls.push(null_url_1);
    t1_remap.push(COMPACT_NULL_ID);

    let t1_raw_arr =
        preagg_build_cached_flat_arr(cache, tenant_id, "test/t1_raw.vortex", &t1_urls, false);
    let t1_unique_arr =
        preagg_build_cached_flat_arr(cache, tenant_id, "test/t1_dom.vortex", &t1_domains, true);
    let t1_compacted = CompactedDict {
        remap: Arc::new(t1_remap.clone()),
        unique_values: t1_unique_arr,
    };
    let t1_len_arr = PrimitiveArray::from_iter(t1_lens.clone()).into_array();
    let t1_codes: Vec<u32> = (0..t1_urls.len() * 3)
        .map(|i| u32::try_from(i % t1_urls.len()).expect("code fits"))
        .collect();
    for &c in &t1_codes {
        let cu = c as usize;
        let cid = t1_remap[cu];
        let dom = (cid != COMPACT_NULL_ID).then(|| t1_domains[cid as usize].clone());
        preagg_record_ref_agg(expected, dom, &t1_urls[cu], t1_lens[cu]);
    }
    preagg_make_three_col_dict_seg(t1_codes, t1_raw_arr, t1_len_arr, Some(t1_compacted))
}

/// Builds Target 2 (two sorted direct-compacted segments with overlapping
/// domain IDs `0..6` and much longer URLs) and records its rows into `expected`.
///
/// # Panics
///
/// Panics if integer conversions or cache insertion fail.
fn preagg_build_mode_switch_t2(
    cache: &crate::storage::file_cache::ImmutableFileCache,
    tenant_id: wyrd_spec::DataTenantId,
    expected: &mut std::collections::BTreeMap<Option<String>, PreaggRefAgg>,
) -> (super::vector::DecodedSegment, super::vector::DecodedSegment) {
    use super::dict_eval::{COMPACT_NULL_ID, CompactedDict};

    let t2_domains: Vec<String> = (0..6).map(|d| format!("dom-{d:02}.example.com")).collect();
    let mut t2_urls = Vec::new();
    let mut t2_remap = Vec::new();
    let mut t2_lens = Vec::new();
    for d in 0..6 {
        for p in 0..5 {
            let s = format!(
                "https://dom-{d:02}.example.com/long/{p:02}/{}",
                "x".repeat(65 + d * 4 + p * 3)
            );
            t2_lens.push(i32::try_from(s.len()).expect("len fits"));
            t2_urls.push(s);
            t2_remap.push(u32::try_from(d).expect("cid fits"));
        }
    }
    let null_url_2 = format!("https://z-null-2.example.com/{}", "n".repeat(80));
    t2_lens.push(i32::try_from(null_url_2.len()).expect("len fits"));
    t2_urls.push(null_url_2);
    t2_remap.push(COMPACT_NULL_ID);

    let t2_raw_arr =
        preagg_build_cached_flat_arr(cache, tenant_id, "test/t2_raw.vortex", &t2_urls, true);
    let t2_unique_arr =
        preagg_build_cached_flat_arr(cache, tenant_id, "test/t2_dom.vortex", &t2_domains, true);
    let t2_compacted = CompactedDict {
        remap: Arc::new(t2_remap.clone()),
        unique_values: t2_unique_arr,
    };
    let t2_len_arr = PrimitiveArray::from_iter(t2_lens.clone()).into_array();
    let t2_codes_seg1: Vec<u32> = (0..60)
        .map(|i| u32::try_from((i * 7) % t2_urls.len()).expect("code fits"))
        .collect();
    let t2_codes_seg2: Vec<u32> = (0..45)
        .map(|i| u32::try_from((i * 11 + 3) % t2_urls.len()).expect("code fits"))
        .collect();
    for &c in t2_codes_seg1.iter().chain(t2_codes_seg2.iter()) {
        let cu = c as usize;
        let cid = t2_remap[cu];
        let dom = (cid != COMPACT_NULL_ID).then(|| t2_domains[cid as usize].clone());
        preagg_record_ref_agg(expected, dom, &t2_urls[cu], t2_lens[cu]);
    }
    let seg_a = preagg_make_three_col_dict_seg(
        t2_codes_seg1,
        t2_raw_arr.clone(),
        t2_len_arr.clone(),
        Some(t2_compacted.clone()),
    );
    let seg_b =
        preagg_make_three_col_dict_seg(t2_codes_seg2, t2_raw_arr, t2_len_arr, Some(t2_compacted));
    (seg_a, seg_b)
}

/// Builds Target 3 (raw uncompacted) and Target 4 (shrunk direct-compacted
/// `unique_len = 3`) segments and records their rows into `expected`.
///
/// # Panics
///
/// Panics if integer conversions or cache insertion fail.
fn preagg_build_mode_switch_t3_and_t4(
    cache: &crate::storage::file_cache::ImmutableFileCache,
    tenant_id: wyrd_spec::DataTenantId,
    expected: &mut std::collections::BTreeMap<Option<String>, PreaggRefAgg>,
) -> (super::vector::DecodedSegment, super::vector::DecodedSegment) {
    use super::dict_eval::CompactedDict;

    // Target 3 (raw uncompacted): `compacted = None`, overlapping domain keys `dom-00..dom-03`.
    let t3_domains: Vec<String> = (0..4).map(|d| format!("dom-{d:02}.example.com")).collect();
    let t3_lens: Vec<i32> = vec![19, 23, 29, 31];
    let t3_raw_arr =
        preagg_build_cached_flat_arr(cache, tenant_id, "test/t3_raw.vortex", &t3_domains, true);
    let t3_len_arr = PrimitiveArray::from_iter(t3_lens.clone()).into_array();
    let t3_codes: Vec<u32> = (0..20)
        .map(|i| u32::try_from(i % 4).expect("code fits"))
        .collect();
    for &c in &t3_codes {
        let cu = c as usize;
        preagg_record_ref_agg(
            expected,
            Some(t3_domains[cu].clone()),
            &t3_domains[cu],
            t3_lens[cu],
        );
    }
    let seg_t3 = preagg_make_three_col_dict_seg(t3_codes, t3_raw_arr, t3_len_arr, None);

    // Target 4 (direct-compacted with smaller `unique_len = 3`).
    let t4_domains: Vec<String> = (0..3).map(|d| format!("dom-{d:02}.example.com")).collect();
    let mut t4_urls = Vec::new();
    let mut t4_remap = Vec::new();
    let mut t4_lens = Vec::new();
    for d in 0..3 {
        for p in 0..3 {
            let s = format!(
                "https://dom-{d:02}.example.com/t4/{p}/{}",
                "q".repeat(15 + p * 5)
            );
            t4_lens.push(i32::try_from(s.len()).expect("len fits"));
            t4_urls.push(s);
            t4_remap.push(u32::try_from(d).expect("cid fits"));
        }
    }
    let t4_raw_arr =
        preagg_build_cached_flat_arr(cache, tenant_id, "test/t4_raw.vortex", &t4_urls, true);
    let t4_unique_arr =
        preagg_build_cached_flat_arr(cache, tenant_id, "test/t4_dom.vortex", &t4_domains, true);
    let t4_compacted = CompactedDict {
        remap: Arc::new(t4_remap.clone()),
        unique_values: t4_unique_arr,
    };
    let t4_len_arr = PrimitiveArray::from_iter(t4_lens.clone()).into_array();
    let t4_codes: Vec<u32> = (0..27)
        .map(|i| u32::try_from((i * 5) % t4_urls.len()).expect("code fits"))
        .collect();
    for &c in &t4_codes {
        let cu = c as usize;
        let cid = t4_remap[cu];
        preagg_record_ref_agg(
            expected,
            Some(t4_domains[cid as usize].clone()),
            &t4_urls[cu],
            t4_lens[cu],
        );
    }
    let seg_t4 =
        preagg_make_three_col_dict_seg(t4_codes, t4_raw_arr, t4_len_arr, Some(t4_compacted));
    (seg_t3, seg_t4)
}

/// Extracts `(count, sum_i64, avg_sum, avg_cnt, min_url)` per nullable domain
/// key from flushed worker parts for `[CountStar, Sum, Avg, MinBytes]`.
///
/// # Panics
///
/// Panics if any UTF-8 decode fails or if a flushed key appears more than once.
fn preagg_collect_ref_agg_flushed(
    finished: &super::ingest::FinishedWorkerParts<super::german_str::HashedGermanStr>,
    store: &StrStore<'_>,
    agg_count: usize,
) -> std::collections::BTreeMap<Option<String>, PreaggRefAgg> {
    let mut actual: std::collections::BTreeMap<Option<String>, PreaggRefAgg> =
        std::collections::BTreeMap::new();
    for part in &finished.flushed {
        for fp in part {
            for (i, hk) in fp.keys.iter().enumerate() {
                let mut key_opt = None;
                store.resolve_resident_bytes(hk.str, |opt| {
                    key_opt = opt.map(|b| std::str::from_utf8(b).expect("utf8").to_owned());
                });
                let base = i * agg_count;
                let cnt = fp.accs[base].lo;
                let sum_i64 = fp.accs[base + 1].lo.cast_signed();
                let avg_slot: AccSlot = fp.accs[base + 2];
                let avg_sum = f64::from_bits(avg_slot.lo);
                let avg_cnt = avg_slot.hi;
                let min_slot = fp.accs[base + 3];
                let min_gs = GermanStr::from_u64_pair(min_slot.lo, min_slot.hi);
                let mut min_str = String::new();
                store.resolve_resident_bytes(min_gs, |opt| {
                    min_str = std::str::from_utf8(opt.expect("non-null min"))
                        .expect("utf8")
                        .to_owned();
                });
                let prev =
                    actual.insert(key_opt.clone(), (cnt, sum_i64, avg_sum, avg_cnt, min_str));
                assert!(prev.is_none(), "duplicate flushed key {key_opt:?}");
            }
        }
    }
    actual
}

/// Asserts exact `COUNT`, `SUM`, `AVG`, and `MIN` parity between `actual` and
/// `expected` for every group (including `None`).
///
/// # Panics
///
/// Panics if any group is missing or any aggregate disagrees.
fn preagg_assert_ref_agg_parity(
    actual: &std::collections::BTreeMap<Option<String>, PreaggRefAgg>,
    expected: &std::collections::BTreeMap<Option<String>, PreaggRefAgg>,
) {
    assert_eq!(actual.len(), expected.len());
    for (dom, (exp_cnt, exp_sum, exp_avg_sum, exp_avg_cnt, exp_min)) in expected {
        let (act_cnt, act_sum, act_avg_sum, act_avg_cnt, act_min) = actual
            .get(dom)
            .unwrap_or_else(|| panic!("missing group {dom:?}"));
        assert_eq!(act_cnt, exp_cnt, "COUNT(*) mismatch for {dom:?}");
        assert_eq!(act_sum, exp_sum, "SUM mismatch for {dom:?}");
        assert_eq!(act_avg_cnt, exp_avg_cnt, "AVG count mismatch for {dom:?}");
        assert!(
            (act_avg_sum - exp_avg_sum).abs() < 1e-9,
            "AVG sum mismatch for {dom:?}: got {act_avg_sum}, expected {exp_avg_sum}"
        );
        let act_avg = act_avg_sum / (*act_avg_cnt as f64);
        let exp_avg = exp_avg_sum / (*exp_avg_cnt as f64);
        assert!(
            (act_avg - exp_avg).abs() < 1e-12,
            "AVG mismatch for {dom:?}: got {act_avg}, expected {exp_avg}"
        );
        assert_eq!(act_min, exp_min, "MIN mismatch for {dom:?}");
    }
}

/// Verifies exact `COUNT`, `SUM`, `AVG`, and `MIN` parity across
/// `fallback-compacted -> direct-compacted (multi-segment) -> raw -> direct-compacted`
/// transitions in `PendingDictPreAgg` with overlapping compacted IDs,
/// different length distributions, and NULL keys, proving no stale
/// `active_cids` or `direct_active_flags` survive across mode switches.
#[test]
fn pending_dict_pre_agg_fallback_compacted_to_direct_compacted_exact_parity() {
    use super::ingest::{PendingDictPreAgg, WorkerKeyState};
    use crate::storage::file_cache::ImmutableFileCache;
    use uuid::Uuid;
    use vortex::VortexSessionDefault as _;
    use vortex::session::VortexSession;
    use wyrd_spec::DataTenantId;

    let cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
    let tenant_id = DataTenantId::new(Uuid::now_v7()).expect("valid tenant id");
    let mut expected: std::collections::BTreeMap<Option<String>, PreaggRefAgg> =
        std::collections::BTreeMap::new();

    let seg_t1 = preagg_build_mode_switch_t1(&cache, tenant_id, &mut expected);
    let (seg_t2_a, seg_t2_b) = preagg_build_mode_switch_t2(&cache, tenant_id, &mut expected);
    let (seg_t3, seg_t4) = preagg_build_mode_switch_t3_and_t4(&cache, tenant_id, &mut expected);

    let aggs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int32,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Int32,
            input_nullable: false,
        },
        AggKind::MinBytes {
            proj_col: 2,
            data_type: DataType::Utf8View,
        },
    ];
    let scatter_spec = ScatterSpec::build(&aggs);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let session = VortexSession::default();
    let mut vx_ctx = session.create_execution_ctx();
    let mut wks = WorkerKeyState::new(&aggs, &scatter_spec);
    let mut pending = PendingDictPreAgg::default();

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
        for (label, seg) in [
            ("t1 fallback-compacted", &seg_t1),
            ("t2a direct-compacted", &seg_t2_a),
            ("t2b direct-compacted same-target", &seg_t2_b),
            ("t3 raw uncompacted", &seg_t3),
            ("t4 direct-compacted smaller", &seg_t4),
        ] {
            assert!(
                pending
                    .try_ingest_segment(&mut wks, 0, seg, &aggs, &mut scratch)
                    .unwrap_or_else(|e| panic!("ingest {label} failed: {e}")),
                "{label} must be admitted by PendingDictPreAgg"
            );
        }
        pending
            .flush_into(&mut wks, &aggs, &mut scratch)
            .expect("final flush");
    }
    drop(pending);
    let finished = wks.finish(0, &aggs).expect("finish");

    let store = StrStore::single(&local_dicts, arena.as_slice());
    let actual = preagg_collect_ref_agg_flushed(&finished, &store, aggs.len());
    preagg_assert_ref_agg_parity(&actual, &expected);

    drop(shared_dicts);
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 after dropping pre-agg and registry"
    );
}

/// Registers an uncached `VarBinViewArray` string dictionary in `reg` and
/// returns its assigned slot and decoded wrapper.
///
/// # Panics
///
/// Panics if dictionary registration fails.
fn preagg_register_varbin_dict(
    reg: &SharedBorrowedDictRegistry,
    entries: &[&str],
) -> (u32, Arc<crate::storage::CachedDecodedVarBinView>) {
    use crate::storage::CachedDecodedVarBinView;

    let src = VarBinViewArray::from_iter_str(entries.iter().copied()).into_array();
    let cached = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(entries.iter().copied()),
    ));
    reg.register(&src, &cached).expect("register dict")
}

/// Builds a 25-byte composite [`GermanStr`] record (`fixed_class = 1`, 2 string
/// handles) in `arena` from `fixed` and two optional [`super::german_str::DictHandle`]s.
fn preagg_make_composite_rec(
    fixed: u64,
    s0: Option<super::german_str::DictHandle>,
    s1: Option<super::german_str::DictHandle>,
    arena: &mut StrArena,
) -> GermanStr {
    use super::german_str::DictHandle;

    let mut buf = [0u8; 25];
    buf[0..8].copy_from_slice(&fixed.to_le_bytes());
    let mask: u8 = u8::from(s0.is_some()) | (u8::from(s1.is_some()) << 1);
    buf[8] = mask;
    buf[9..17].copy_from_slice(&s0.unwrap_or(DictHandle::ZERO).to_le_bytes());
    buf[17..25].copy_from_slice(&s1.unwrap_or(DictHandle::ZERO).to_le_bytes());
    let p = (fixed ^ u64::from(mask)).to_le_bytes();
    GermanStr::from_composite_bytes_in_arena(&buf, 1, 2, [p[0], p[1], p[2], p[3]], arena)
}

/// Verifies direct [`super::german_str::DictHandle`] cross-slot, duplicate-code,
/// constant, and uniqueness-fast-path equality checks on `store`.
///
/// # Panics
///
/// Panics if any handle equality assertion fails.
fn preagg_assert_dict_handle_equalities(
    store: &StrStore<'_>,
    slot0: u32,
    slot1: u32,
    const_empty: super::german_str::DictHandle,
    const_shared: super::german_str::DictHandle,
) {
    use super::german_str::DictHandle;

    assert!(store.eq_dict_handles(DictHandle::new(slot0, 1), DictHandle::new(slot0, 3)));
    assert!(store.eq_dict_handles(DictHandle::new(slot0, 1), DictHandle::new(slot1, 0)));
    assert!(store.eq_dict_handles(DictHandle::new(slot0, 1), const_shared));
    assert!(store.eq_dict_handles(DictHandle::new(slot0, 0), const_empty));
    assert!(!store.eq_dict_handles(DictHandle::new(slot0, 2), DictHandle::new(slot1, 1)));
    // Same-slot uniqueness fast-path only when proven unique.
    assert!(store.eq_dict_handles_unique(
        DictHandle::new(slot0, 1),
        DictHandle::new(slot0, 3),
        false
    ));
    assert!(!store.eq_dict_handles_unique(
        DictHandle::new(slot1, 0),
        DictHandle::new(slot1, 1),
        true
    ));
}

/// Verifies composite [`GermanStr`] equality across slots/constants, forced
/// 64-bit hash collision rejection on [`super::german_str::HashedGermanStr`],
/// and pairwise distinction of all four `(NULL, "")` combinations.
///
/// # Panics
///
/// Panics if any composite equality or collision assertion fails.
fn preagg_assert_composite_collision_and_null_empty(
    store: &StrStore<'_>,
    equal_group: &[GermanStr; 4],
    alpha: GermanStr,
    beta: GermanStr,
    null_empty_four: &[GermanStr; 4],
) {
    use super::german_str::{HashedGermanStr, StrComparisonScratch};
    use super::key_layout::GroupKey as _;

    let mut cmp_scratch = StrComparisonScratch::default();
    for other in &equal_group[1..] {
        assert!(
            store
                .try_eq_with_scratch(
                    equal_group[0],
                    *other,
                    &mut cmp_scratch.left,
                    &mut cmp_scratch.right
                )
                .expect("eq")
        );
    }

    // Forced hash collision: identical 64-bit hash on HashedGermanStr must still reject unequal bytes.
    let forced_hash = 0xDEAD_BEEF_CAFE_BABEu64;
    let hk_alpha = HashedGermanStr::new(alpha, forced_hash);
    let hk_beta = HashedGermanStr::new(beta, forced_hash);
    assert!(
        !hk_alpha
            .try_eq_key(hk_beta, store, &mut cmp_scratch)
            .expect("eq")
    );
    assert!(
        HashedGermanStr::new(equal_group[0], forced_hash)
            .try_eq_key(
                HashedGermanStr::new(equal_group[2], forced_hash),
                store,
                &mut cmp_scratch
            )
            .expect("eq")
    );

    // NULL vs "" separation.
    for i in 0..null_empty_four.len() {
        assert!(
            store
                .try_eq_with_scratch(
                    null_empty_four[i],
                    null_empty_four[i],
                    &mut cmp_scratch.left,
                    &mut cmp_scratch.right
                )
                .expect("eq")
        );
        for j in (i + 1)..null_empty_four.len() {
            assert!(
                !store
                    .try_eq_with_scratch(
                        null_empty_four[i],
                        null_empty_four[j],
                        &mut cmp_scratch.left,
                        &mut cmp_scratch.right
                    )
                    .expect("eq"),
                "pair ({i}, {j}) must differ"
            );
        }
    }
}

/// Builds the four semantically equal composite keys, the `(alpha, beta)`
/// collision pair, and the four `(NULL, "")` combination records in `arena`.
fn preagg_build_composite_test_records(
    slot0: u32,
    slot1: u32,
    const_empty: super::german_str::DictHandle,
    const_shared: super::german_str::DictHandle,
    arena: &mut StrArena,
) -> ([GermanStr; 4], GermanStr, GermanStr, [GermanStr; 4]) {
    use super::german_str::DictHandle;

    let equal_group = [
        preagg_make_composite_rec(
            42,
            Some(DictHandle::new(slot0, 1)),
            Some(DictHandle::new(slot0, 0)),
            arena,
        ),
        preagg_make_composite_rec(
            42,
            Some(DictHandle::new(slot0, 3)),
            Some(const_empty),
            arena,
        ),
        preagg_make_composite_rec(
            42,
            Some(DictHandle::new(slot1, 0)),
            Some(const_empty),
            arena,
        ),
        preagg_make_composite_rec(42, Some(const_shared), Some(const_empty), arena),
    ];
    let k_alpha = preagg_make_composite_rec(
        42,
        Some(DictHandle::new(slot0, 2)),
        Some(const_empty),
        arena,
    );
    let k_beta = preagg_make_composite_rec(
        42,
        Some(DictHandle::new(slot1, 1)),
        Some(const_empty),
        arena,
    );
    let null_empty_four = [
        preagg_make_composite_rec(42, None, Some(const_empty), arena),
        preagg_make_composite_rec(42, Some(DictHandle::new(slot0, 0)), None, arena),
        preagg_make_composite_rec(42, None, None, arena),
        preagg_make_composite_rec(
            42,
            Some(DictHandle::new(slot0, 0)),
            Some(const_empty),
            arena,
        ),
    ];
    (equal_group, k_alpha, k_beta, null_empty_four)
}

/// Verifies cross-slot `DictHandle` equality, constant deduplication, forced
/// 64-bit hash collision rejection, and `NULL` vs empty-string composite key
/// separation with zero leaked memory reservations.
#[test]
fn dict_handle_cross_slot_constant_uniqueness_and_forced_hash_collision() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, false);

    // Slot 0: dictionary with duplicate entries ("shared" at code 1 and code 3, "" at code 0).
    let (slot0, d0_reg) = preagg_register_varbin_dict(
        &reg,
        &[
            "",
            "https://example.com/shared",
            "https://example.com/alpha",
            "https://example.com/shared",
        ],
    );
    // Slot 1: distinct dictionary containing the same semantic string at code 0 and a different string at code 1.
    let (slot1, d1_reg) = preagg_register_varbin_dict(
        &reg,
        &["https://example.com/shared", "https://example.com/beta"],
    );

    // Constant entries for "" and "https://example.com/shared".
    let (const_empty, const_empty_hash) = reg.register_constant(b"").expect("const empty");
    let (const_shared, const_shared_hash) = reg
        .register_constant(b"https://example.com/shared")
        .expect("const shared");
    let (const_shared_dup, _) = reg
        .register_constant(b"https://example.com/shared")
        .expect("const shared dup");
    assert_eq!(const_shared, const_shared_dup);

    let h0 = reg
        .entry_hashes_for_decoded(slot0, &d0_reg)
        .expect("hashes slot0");
    let h1 = reg
        .entry_hashes_for_decoded(slot1, &d1_reg)
        .expect("hashes slot1");
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    assert_eq!(h0.as_slice()[0], const_empty_hash);
    assert_eq!(h0.as_slice()[1], h0.as_slice()[3]);
    assert_eq!(h0.as_slice()[1], h1.as_slice()[0]);
    assert_eq!(h0.as_slice()[1], const_shared_hash);
    assert_eq!(
        const_shared_hash,
        hasher.hash_bytes(b"https://example.com/shared")
    );

    let frozen = reg.freeze().expect("freeze");
    let mut arena = StrArena::new();
    let (equal_group, k_alpha, k_beta, null_empty_four) =
        preagg_build_composite_test_records(slot0, slot1, const_empty, const_shared, &mut arena);

    let store = StrStore::single(frozen.as_slice(), arena.as_slice());
    preagg_assert_dict_handle_equalities(&store, slot0, slot1, const_empty, const_shared);
    preagg_assert_composite_collision_and_null_empty(
        &store,
        &equal_group,
        k_alpha,
        k_beta,
        &null_empty_four,
    );

    drop(h0);
    drop(h1);
    drop(frozen);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn dict_handle_uncached_hash_ownership_oom_and_cancellation() {
    use crate::storage::CachedDecodedVarBinView;
    use tokio_util::sync::CancellationToken;

    // 1. Uncached dictionary charges both dict and hash buffer until SharedBorrowedDicts drops.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, false);
    let rows: Vec<String> = (0..256)
        .map(|i| format!("https://uncached.example.org/entry/{i:04}/payload"))
        .collect();
    let src = VarBinViewArray::from_iter_str(rows.iter().map(String::as_str)).into_array();
    let cached = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(rows.iter().map(String::as_str)),
    ));
    let (slot, registered) = reg.register(&src, &cached).expect("register uncached");
    let reserved_after_dict = pool.reserved();
    assert!(reserved_after_dict > 0, "uncached dict must be charged");

    let hashes = reg
        .entry_hashes_for_decoded(slot, &registered)
        .expect("compute uncached hashes");
    let reserved_after_hashes = pool.reserved();
    assert!(
        reserved_after_hashes >= reserved_after_dict + 256 * size_of::<u64>(),
        "uncached hash buffer must be charged on MemoryPool"
    );

    let frozen = reg.freeze().expect("freeze");
    assert_eq!(
        pool.reserved(),
        reserved_after_hashes,
        "hash buffer and dict must remain charged after freeze until last consumer drops"
    );
    drop(hashes);
    assert_eq!(pool.reserved(), reserved_after_hashes);
    drop(frozen);
    assert_eq!(pool.reserved(), 0, "all reservations must release on drop");

    // 2. Tight-pool OOM on register_constant releases all memory.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16));
    let tiny_reg = SharedBorrowedDictRegistry::new(&tiny_pool, false);
    let err = tiny_reg
        .register_constant(b"this constant exceeds 16 bytes easily")
        .expect_err("tight pool must reject constant registration");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(tiny_reg);
    assert_eq!(tiny_pool.reserved(), 0);

    // 3. Cancelled token aborts entry_hashes_for_decoded cleanly with zero leaked reservations.
    let cancel = CancellationToken::new();
    let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let cancel_reg =
        SharedBorrowedDictRegistry::new(&cancel_pool, false).with_cancellation(cancel.clone());
    let (c_slot, c_reg) = cancel_reg
        .register(&src, &cached)
        .expect("register before cancel");
    cancel.cancel();
    let cancel_err = cancel_reg.entry_hashes_for_decoded(c_slot, &c_reg);
    assert!(
        cancel_err.is_err(),
        "cancelled token must abort hash computation"
    );
    drop(cancel_reg);
    assert_eq!(cancel_pool.reserved(), 0);
}

/// Builds File 1 for the Q39 composite-dict test: low-cardinality dict-friendly
/// strings with `NULL`s, empty strings, and `NULL` `CASE` predicates.
///
/// # Panics
///
/// Panics if [`RecordBatch`] construction fails.
fn preagg_build_q39_batch1(schema: &SchemaRef) -> RecordBatch {
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int16Array::from(vec![
                Some(1),
                Some(1),
                Some(1),
                Some(1),
                Some(2),
                Some(2),
                Some(2),
                Some(3),
                Some(3),
                None,
                None,
                Some(1),
            ])),
            Arc::new(Int16Array::from(vec![
                Some(0),
                Some(0),
                None, // NULL predicate -> must take ELSE ''
                Some(5),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
            ])),
            Arc::new(Int16Array::from(vec![
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                None, // NULL predicate -> must take ELSE ''
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
            ])),
            Arc::new(StringArray::from(vec![
                Some("https://ref.example.com/a/very/long/path"),
                Some(""),
                Some("https://ignored-because-null-pred.example.com/x"),
                Some("https://ignored-because-false-pred.example.com/y"),
                None,
                Some("https://ignored-because-null-adv.example.com/z"),
                Some("https://ref.example.com/a/very/long/path"),
                Some("https://ref.example.com/b/tie"),
                Some("https://ref.example.com/c/tie"),
                Some(""),
                None,
                Some("https://ref.example.com/a/very/long/path"),
            ])),
            Arc::new(StringArray::from(vec![
                Some("https://dst.example.com/page/one/long"),
                Some("https://dst.example.com/page/one/long"),
                Some("https://dst.example.com/page/one/long"),
                Some("https://dst.example.com/page/one/long"),
                Some(""),
                Some(""),
                None,
                Some("https://dst.example.com/tie/1"),
                Some("https://dst.example.com/tie/2"),
                Some(""),
                None,
                Some("https://dst.example.com/page/one/long"),
            ])),
        ],
    )
    .expect("batch1")
}

/// Builds File 2 for the Q39 composite-dict test: higher-cardinality strings
/// mixing overlapping strings from File 1 with unique strings.
///
/// # Panics
///
/// Panics if [`RecordBatch`] construction fails.
fn preagg_build_q39_batch2(schema: &SchemaRef) -> RecordBatch {
    let mut ts2 = Vec::with_capacity(48);
    let mut se2 = Vec::with_capacity(48);
    let mut ae2 = Vec::with_capacity(48);
    let mut ref2: Vec<Option<String>> = Vec::with_capacity(48);
    let mut url2: Vec<Option<String>> = Vec::with_capacity(48);
    for i in 0..48i16 {
        ts2.push(Some(if i % 4 == 0 { 1 } else { i % 7 }));
        se2.push(Some(i16::from(i % 3 != 0)));
        ae2.push(Some(0));
        if i % 4 == 0 {
            ref2.push(Some("https://ref.example.com/a/very/long/path".to_owned()));
            url2.push(Some("https://dst.example.com/page/one/long".to_owned()));
        } else {
            ref2.push(Some(format!(
                "https://unique-ref-{i:03}.example.net/segment/{i}"
            )));
            url2.push(Some(format!(
                "https://unique-dst-{i:03}.example.net/target/{i}"
            )));
        }
    }
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int16Array::from(ts2)),
            Arc::new(Int16Array::from(se2)),
            Arc::new(Int16Array::from(ae2)),
            Arc::new(StringArray::from(ref2)),
            Arc::new(StringArray::from(url2)),
        ],
    )
    .expect("batch2")
}

/// Verifies `layout=RowBytes(CompositeDict)` (and optional `top_k=` pushdown)
/// on `sql`, asserting exact sorted-line parity when `expect_top_k` is `false`
/// or matching total row counts when `expect_top_k` is `true`.
///
/// # Panics
///
/// Panics if planning, explain assertions, execution, or output parity fail.
async fn preagg_assert_q39_explain_and_parity(ctx: &SessionContext, sql: &str, expect_top_k: bool) {
    let baseline = ctx
        .sql(sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    let fused = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let explain = displayable(fused.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("layout=RowBytes(CompositeDict)"),
        "expected CompositeDict layout in EXPLAIN:\n{explain}"
    );
    let base_rows = collect(baseline, ctx.task_ctx()).await.unwrap();
    let fused_rows = collect(fused, ctx.task_ctx()).await.unwrap();
    if expect_top_k {
        assert!(
            explain.contains("top_k="),
            "expected CompositeDict + top_k pushdown:\n{explain}"
        );
        assert_eq!(
            base_rows.iter().map(RecordBatch::num_rows).sum::<usize>(),
            fused_rows.iter().map(RecordBatch::num_rows).sum::<usize>()
        );
    } else {
        assert_eq!(
            batches_to_sorted_lines(&base_rows),
            batches_to_sorted_lines(&fused_rows),
        );
    }
}

#[tokio::test]
async fn composite_dict_q39_case_null_predicates_offset_ties_and_mixed_encodings() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("trafic_source_id", DataType::Int16, true),
        Field::new("search_engine_id", DataType::Int16, true),
        Field::new("adv_engine_id", DataType::Int16, true),
        Field::new("referer", DataType::Utf8, true),
        Field::new("url", DataType::Utf8, true),
    ]));
    let batch1 = preagg_build_q39_batch1(&schema);
    let batch2 = preagg_build_q39_batch2(&schema);
    let ctx = setup_vortex_table(&[batch1, batch2], 2, None).await;

    // 1. Q39-shaped query with CASE WHEN (... AND ...) THEN referer ELSE '' END,
    //    multi-string + fixed composite keys, ORDER BY aggregate DESC + tie-breakers, LIMIT + OFFSET.
    let q39_sql = "SELECT trafic_source_id, search_engine_id, adv_engine_id, \
                   CASE WHEN (search_engine_id = 0 AND adv_engine_id = 0) THEN referer ELSE '' END AS src, \
                   url AS dst, COUNT(*) AS page_views \
                   FROM t \
                   GROUP BY trafic_source_id, search_engine_id, adv_engine_id, src, dst \
                   ORDER BY page_views DESC, trafic_source_id, src, dst \
                   LIMIT 5 OFFSET 2";
    preagg_assert_q39_explain_and_parity(&ctx, q39_sql, false).await;

    // 2. Q39-shaped query sorting purely by aggregate DESC (triggers Top-K pushdown + delayed string decode).
    let q39_topk_sql = "SELECT trafic_source_id, search_engine_id, adv_engine_id, \
                        CASE WHEN (search_engine_id = 0 AND adv_engine_id = 0) THEN referer ELSE '' END AS src, \
                        url AS dst, COUNT(*) AS page_views \
                        FROM t \
                        GROUP BY trafic_source_id, search_engine_id, adv_engine_id, src, dst \
                        ORDER BY page_views DESC \
                        LIMIT 3";
    preagg_assert_q39_explain_and_parity(&ctx, q39_topk_sql, true).await;

    // 3. Full unfiltered GROUP BY parity including CASE ... ELSE NULL and NULL vs "" separation.
    assert_sql_parity(
        &ctx,
        "SELECT trafic_source_id, \
         CASE WHEN (search_engine_id = 0 AND adv_engine_id = 0) THEN referer ELSE '' END AS src, \
         url AS dst, COUNT(*) AS c \
         FROM t \
         GROUP BY trafic_source_id, src, dst",
        "layout=RowBytes(CompositeDict)",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT trafic_source_id, \
         CASE WHEN (search_engine_id = 0 AND adv_engine_id = 0) THEN referer ELSE NULL END AS src, \
         url AS dst, COUNT(*) AS c \
         FROM t \
         GROUP BY trafic_source_id, src, dst",
        "layout=RowBytes(CompositeDict)",
    )
    .await;
}

#[tokio::test]
async fn composite_dict_tight_pool_oom_releases_all_memory() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k1", DataType::Int32, false),
        Field::new("s1", DataType::Utf8, true),
        Field::new("s2", DataType::Utf8, true),
    ]));
    let n = 2048i32;
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from_iter_values(0..n)),
            Arc::new(StringArray::from_iter_values((0..n).map(|i| {
                format!("https://s1.example.com/item/{i:05}/extra-payload-bytes")
            }))),
            Arc::new(StringArray::from_iter_values((0..n).map(|i| {
                format!("https://s2.example.com/dest/{i:05}/extra-payload-bytes")
            }))),
        ],
    )
    .expect("batch");

    let ctx = setup_vortex_table(&[batch], 2, Some(8 * 1024)).await;
    let pool = Arc::clone(&ctx.runtime_env().memory_pool);
    let sql = "SELECT k1, s1, s2, COUNT(*) FROM t GROUP BY k1, s1, s2";
    let plan = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let res = collect(plan, ctx.task_ctx()).await;
    assert!(
        matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
        "tight 8 KiB pool must fail cleanly with ResourcesExhausted, got: {res:?}"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "tight-pool OOM must release all memory reservations"
    );
}

/// Builds `octet_length(url)` and `url <> ''` [`super::dict_eval::ComputedColSpec`]
/// entries over `input_schema` to test shared byte-length cache reuse.
fn preagg_build_length_and_nonempty_specs(
    input_schema: &SchemaRef,
) -> Vec<super::dict_eval::ComputedColSpec> {
    use super::dict_eval::ComputedColSpec;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;

    let df_ctx = SessionContext::new();
    let octet_fn = df_ctx.state().scalar_functions()["octet_length"].clone();
    let octet_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "octet_length",
        octet_fn,
        vec![Arc::new(Column::new("url", 0))],
        Arc::new(Field::new("l", DataType::Int32, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let non_empty_expr: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("url", 0)),
        Operator::NotEq,
        Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))),
    ));
    vec![
        ComputedColSpec::new(
            octet_expr,
            vec![0],
            Arc::clone(input_schema),
            Arc::new(Field::new("l", DataType::Int32, true)),
        ),
        ComputedColSpec::new(
            non_empty_expr,
            vec![0],
            Arc::clone(input_schema),
            Arc::new(Field::new("ne", DataType::Boolean, true)),
        ),
    ]
}

/// Verifies unit-level cache sharing between `octet_length(url)` and `url <> ''`
/// over an `OnPair` dictionary with zero leaked memory reservations.
///
/// # Panics
///
/// Panics if OnPair compression, materialization, cache-count assertions, or
/// pool drainage fail.
fn preagg_assert_shared_length_and_emptiness_cache_reuse() {
    use super::dict_eval::{
        DictEvalCache, DictEvalCtx, SharedDictEvalRegistry, materialize_computed_cols,
    };
    use super::vector::{DecodedSegment, DictCodes, VortexColumn};
    use arrow::array::Array as _;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let dict_vals = VarBinViewArray::from_iter_nullable_str([
        Some(""),
        Some("https://alpha.example.com/long/path/001"),
        None,
        Some("https://beta.example.com/long/path/002"),
    ])
    .into_array();
    let onpair_vals =
        vortex_onpair::onpair_compress(&dict_vals, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair compress");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let shared_eval = SharedDictEvalRegistry::new(&pool);
    let mut cache = DictEvalCache::default();
    let input_schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let specs = preagg_build_length_and_nonempty_specs(&input_schema);

    let codes = PrimitiveArray::new(
        Buffer::from(vec![0u32, 1, 2, 3, 0, 1]),
        Validity::NonNullable,
    );
    let mut seg = DecodedSegment {
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(codes),
            codes_validity: Mask::new_true(6),
            values: onpair_vals,
            compacted: None,
            offset: 0,
            len: 6,
        }],
        len: 6,
    };
    let mut eval_ctx = DictEvalCtx {
        cache: &mut cache,
        shared_eval: &shared_eval,
        shared_dicts: None,
        session: &session,
        ctx: &mut vx_ctx,
    };
    materialize_computed_cols(&mut seg, &specs, &mut eval_ctx).expect("materialize");

    assert_eq!(
        shared_eval.byte_length_cache_count(),
        1,
        "octet_length and <> '' must share one native byte-length cache entry"
    );
    let VortexColumn::ArrowFallback { array, .. } = &seg.columns[2] else {
        panic!("expected Boolean ArrowFallback for IsNonEmpty");
    };
    let bools = array
        .as_any()
        .downcast_ref::<BooleanArray>()
        .expect("BooleanArray");
    assert_eq!(
        (0..6)
            .map(|i| (!bools.is_null(i)).then(|| bools.value(i)))
            .collect::<Vec<_>>(),
        vec![
            Some(false),
            Some(true),
            None,
            Some(true),
            Some(false),
            Some(true),
        ]
    );
    drop(seg);
    cache.clear();
    drop(shared_eval);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies end-to-end Q27-shaped SQL parity (`DenseU32` + `AVG(octet_length(url))`
/// + `WHERE url <> ''` + `HAVING`).
///
/// # Panics
///
/// Panics if batch setup or SQL parity fails.
async fn preagg_assert_q27_sql_parity() {
    let q27_schema = Arc::new(Schema::new(vec![
        Field::new("counter_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&q27_schema),
        vec![
            Arc::new(Int32Array::from(vec![
                10, 10, 10, 10, 20, 20, 20, 30, 30, 10, 20, 30,
            ])),
            Arc::new(StringArray::from(vec![
                Some("https://a.example.com/1"),
                Some(""),
                Some("https://a.example.com/22"),
                None,
                Some("https://b.example.com/longer/path"),
                Some("https://b.example.com/short"),
                Some(""),
                Some("https://c.example.com/x"),
                Some(""),
                Some("https://a.example.com/333"),
                Some("https://b.example.com/mid/path"),
                None,
            ])),
        ],
    )
    .expect("q27 batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;
    assert_sql_parity(
        &ctx,
        "SELECT counter_id, AVG(octet_length(url)) AS l, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY counter_id \
         HAVING COUNT(*) >= 2 \
         ORDER BY l DESC \
         LIMIT 10",
        "layout=FixedU32",
    )
    .await;
}

#[tokio::test]
async fn shared_length_and_emptiness_eval_q27_parity_and_cache_reuse() {
    preagg_assert_shared_length_and_emptiness_cache_reuse();
    preagg_assert_q27_sql_parity().await;
}

/// Recursively locates the first [`VortexAggregateExec`] node in `plan`.
fn preagg_find_vortex_agg(plan: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    if plan.name() == "VortexAggregateExec" {
        return Some(Arc::clone(plan));
    }
    for child in plan.children() {
        if let Some(found) = preagg_find_vortex_agg(child) {
            return Some(found);
        }
    }
    None
}

/// Builds three 256-row batches pairing dense and wide `user_id` keys with
/// dictionary-friendly ASCII, multi-byte UTF-8, empty, and `NULL` URLs.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn preagg_build_numeric_dict_length_batches() -> Vec<RecordBatch> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));
    let url_pool: [Option<&str>; 8] = [
        Some("https://example.org/ascii/path"),
        Some("https://example.org/café/über"),
        Some("https://example.org/日本語/パス"),
        Some("https://example.org/rocket/🚀/launch"),
        Some(""),
        None,
        Some("https://short.io/a"),
        Some("https://example.org/longer/ascii/segment/index.html"),
    ];

    let mut batches = Vec::with_capacity(3);
    for file_idx in 0..3_i32 {
        let mut user_ids = Vec::with_capacity(256);
        let mut urls = Vec::with_capacity(256);
        for row in 0..256_i32 {
            // Mix dense user_ids (1..=8) and wide user_ids to exercise numeric-key paths.
            let uid = match row % 6 {
                0 => 100 + file_idx,
                1 => 200,
                2 => 300,
                3 => 400 + (row % 3),
                4 => 500,
                _ => 1_000_000 + (row % 4),
            };
            let url_idx = usize::try_from(row + file_idx * 3).expect("non-negative index");
            user_ids.push(uid);
            urls.push(url_pool[url_idx % url_pool.len()]);
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(user_ids)),
                Arc::new(StringArray::from(urls)),
            ],
        )
        .expect("q27-shaped batch");
        batches.push(batch);
    }
    batches
}

/// Runs `sql` against both DataFusion baseline and fused `VortexAggregateExec`,
/// asserting `layout=FixedU32`, exact SQL parity, zero full-string fallback
/// rows, and `pool.reserved() == 0`.
///
/// # Panics
///
/// Panics if planning, execution, parity, metrics, or pool-drainage checks fail.
async fn preagg_assert_numeric_dict_length_query(ctx: &SessionContext, sql: &str) {
    use datafusion::physical_plan::metrics::MetricValue;

    let base_plan = ctx
        .sql(sql)
        .await
        .expect("parse base sql")
        .create_physical_plan()
        .await
        .expect("create base plan");
    let fused_plan = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .expect("parse fused sql")
            .create_physical_plan()
            .await
            .expect("create fused plan"),
    );
    let explain = displayable(fused_plan.as_ref()).indent(true).to_string();
    let vortex_agg = preagg_find_vortex_agg(&fused_plan)
        .unwrap_or_else(|| panic!("expected VortexAggregateExec for `{sql}`:\n{explain}"));
    assert!(
        explain.contains("layout=FixedU32"),
        "expected FixedU32 layout for `{sql}`:\n{explain}"
    );

    let baseline = collect(base_plan, ctx.task_ctx())
        .await
        .expect("baseline exec");
    let fused = collect(Arc::clone(&fused_plan), ctx.task_ctx())
        .await
        .expect("fused exec");
    assert_eq!(
        batches_to_sorted_lines(&baseline),
        batches_to_sorted_lines(&fused),
        "SQL parity mismatch for `{sql}`\nplan:\n{explain}"
    );

    let metrics = vortex_agg
        .metrics()
        .expect("VortexAggregateExec must emit metrics");
    let fallback_rows: usize = metrics
        .iter()
        .filter_map(|m| match m.value() {
            MetricValue::Count { name, count }
                if name == crate::oracle::profile::FULL_STRING_FALLBACK_ROWS_METRIC =>
            {
                Some(count.value())
            }
            _ => None,
        })
        .sum();
    assert_eq!(
        fallback_rows, 0,
        "full_string_fallback_rows must be 0 for `{sql}`"
    );
    drop(vortex_agg);
    drop(fused_plan);
    drop(fused);
    drop(baseline);
    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "memory pool must drain to 0 after `{sql}`"
    );
}

/// Verifies numeric-key `VortexAggregateExec` folds `AVG(LENGTH(url))` and
/// `SUM(OCTET_LENGTH(url))` with `WHERE url <> ''` directly over multi-file
/// dictionary-encoded UTF-8 columns containing ASCII, multi-byte UTF-8, empty
/// strings, and `NULL`s, asserting `VortexAggregateExec` selection, exact
/// DataFusion SQL parity, `full_string_fallback_rows == 0`, and
/// `pool.reserved() == 0`.
#[tokio::test]
async fn numeric_group_by_dict_length_agg_skips_string_materialization() {
    let batches = preagg_build_numeric_dict_length_batches();
    let ctx = setup_vortex_table(&batches, 2, Some(64 * 1024 * 1024)).await;
    let queries = [
        "SELECT user_id, AVG(LENGTH(url)) AS avg_len, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY user_id \
         HAVING COUNT(*) >= 2 \
         ORDER BY avg_len DESC, user_id ASC \
         LIMIT 10",
        "SELECT user_id, SUM(OCTET_LENGTH(url)) AS sum_bytes, AVG(CHARACTER_LENGTH(url)) AS avg_chars, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY user_id \
         HAVING COUNT(*) >= 2 \
         ORDER BY sum_bytes DESC, user_id ASC \
         LIMIT 10",
        "SELECT user_id, AVG(LENGTH(CAST(url AS VARCHAR))) AS avg_len, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY user_id \
         ORDER BY avg_len DESC, user_id ASC \
         LIMIT 10",
    ];
    for sql in queries {
        preagg_assert_numeric_dict_length_query(&ctx, sql).await;
    }
}

/// Minimal custom scalar UDF stub used to verify that `detect_native_kernel`
/// declines same-named user UDFs rather than matching by string name.
#[derive(Debug, PartialEq, Eq, Hash)]
struct PreaggFakeLengthUdf {
    /// Registered SQL function name.
    name: String,
    /// Function signature accepting one arbitrary argument.
    sig: datafusion::logical_expr::Signature,
}

impl datafusion::logical_expr::ScalarUDFImpl for PreaggFakeLengthUdf {
    /// Returns the custom SQL name.
    fn name(&self) -> &str {
        &self.name
    }

    /// Returns the single-argument signature.
    fn signature(&self) -> &datafusion::logical_expr::Signature {
        &self.sig
    }

    /// Returns `Int32` for any input type.
    fn return_type(&self, _: &[DataType]) -> datafusion::error::Result<DataType> {
        Ok(DataType::Int32)
    }

    /// Returns a constant `0_i32` scalar.
    fn invoke_with_args(
        &self,
        _: datafusion::logical_expr::ScalarFunctionArgs,
    ) -> datafusion::error::Result<datafusion::logical_expr::ColumnarValue> {
        Ok(datafusion::logical_expr::ColumnarValue::Scalar(
            datafusion::common::ScalarValue::Int32(Some(0)),
        ))
    }
}

/// Constructs a single-argument [`datafusion::physical_expr::ScalarFunctionExpr`]
/// returning a nullable `ret_type` field.
fn preagg_scalar_call(
    name: &str,
    udf: Arc<datafusion::logical_expr::ScalarUDF>,
    arg: Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    ret_type: DataType,
) -> Arc<dyn datafusion::physical_expr::PhysicalExpr> {
    Arc::new(datafusion::physical_expr::ScalarFunctionExpr::new(
        name,
        udf,
        vec![arg],
        Arc::new(Field::new("out", ret_type, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ))
}

/// Wraps `expr` in an unchecked [`datafusion::physical_expr::expressions::CastExpr`]
/// targeting `target`.
fn preagg_cast_expr(
    expr: Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    target: DataType,
) -> Arc<dyn datafusion::physical_expr::PhysicalExpr> {
    Arc::new(datafusion::physical_expr::expressions::CastExpr::new(
        expr, target, None,
    ))
}

/// Verifies `detect_native_kernel` validates concrete built-in DataFusion
/// `CharacterLengthFunc` / `OctetLengthFunc` identity (rejecting same-named
/// custom UDFs) and peels only guaranteed-lossless casts.
#[test]
fn detect_native_kernel_checks_builtin_udf_identity_and_lossless_casts() {
    use super::dict_eval::{NativeKernel, detect_native_kernel, single_col_schema};
    use datafusion::logical_expr::{ScalarUDF, Signature, Volatility};
    use datafusion::physical_expr::PhysicalExpr;
    use datafusion::physical_expr::expressions::Column;

    let utf8_schema = single_col_schema(&Field::new("url", DataType::Utf8, true));
    let large_schema = single_col_schema(&Field::new("url", DataType::LargeUtf8, true));
    let col0: Arc<dyn PhysicalExpr> = Arc::new(Column::new("url", 0));

    // 1. Custom UDFs named `character_length` or `octet_length` MUST be declined.
    for fake_name in ["character_length", "octet_length"] {
        let fake_udf = Arc::new(ScalarUDF::from(PreaggFakeLengthUdf {
            name: fake_name.to_owned(),
            sig: Signature::any(1, Volatility::Immutable),
        }));
        let expr = preagg_scalar_call(fake_name, fake_udf, Arc::clone(&col0), DataType::Int32);
        assert_eq!(
            detect_native_kernel(&expr, &utf8_schema),
            None,
            "custom UDF `{fake_name}` must not match native length kernel"
        );
    }

    // 2. Built-in CharacterLengthFunc with lossless Utf8 -> LargeUtf8 and Int32 -> Float64 is accepted.
    let char_udf = datafusion::functions::unicode::character_length();
    let lossless_str = preagg_cast_expr(Arc::clone(&col0), DataType::LargeUtf8);
    let char_call = preagg_scalar_call(
        "character_length",
        Arc::clone(&char_udf),
        lossless_str,
        DataType::Int64,
    );
    let widened = preagg_cast_expr(char_call, DataType::Float64);
    assert_eq!(
        detect_native_kernel(&widened, &utf8_schema),
        Some(NativeKernel::CharLength)
    );

    // 3. Narrowing LargeUtf8 -> Utf8 MUST be declined.
    let narrowing_str = preagg_cast_expr(Arc::clone(&col0), DataType::Utf8);
    let narrow_call =
        preagg_scalar_call("character_length", char_udf, narrowing_str, DataType::Int32);
    assert_eq!(detect_native_kernel(&narrow_call, &large_schema), None);

    // 4. Built-in OctetLengthFunc with lossless widening is accepted; narrowing Int64 -> Int32 declined.
    let octet_udf = datafusion::functions::string::octet_length();
    let octet_call = preagg_scalar_call(
        "octet_length",
        octet_udf,
        Arc::clone(&col0),
        DataType::Int64,
    );
    let narrowed_num = preagg_cast_expr(octet_call, DataType::Int32);
    assert_eq!(detect_native_kernel(&narrowed_num, &large_schema), None);

    // 5. Outer cast peeling on `Int32` `bit_length(Utf8)` MUST be declined so
    //    `i32` wrapping semantics (`len * 8`) are never bypassed.
    let bit_udf = datafusion::functions::string::bit_length();
    let bit_call_i32 = preagg_scalar_call(
        "bit_length",
        Arc::clone(&bit_udf),
        Arc::clone(&col0),
        DataType::Int32,
    );
    let widened_bit_i32 = preagg_cast_expr(bit_call_i32, DataType::Int64);
    assert_eq!(detect_native_kernel(&widened_bit_i32, &utf8_schema), None);

    let bit_call_i64 = preagg_scalar_call("bit_length", bit_udf, col0, DataType::Int64);
    let widened_bit_i64 = preagg_cast_expr(bit_call_i64, DataType::Float64);
    assert_eq!(
        detect_native_kernel(&widened_bit_i64, &large_schema),
        Some(NativeKernel::BitLength)
    );
}

/// Verifies `PartitionScatter<(u128, HashedGermanStr)>` recycles large
/// (`>= 4 KiB`) key buffers through its pool-backed [`RegionDepot`] on drop/checkout.
#[test]
fn composite_scatter_buffers_recycle_through_region_depot() {
    use super::german_str::HashedGermanStr;
    use super::partitions::PartitionScatter;
    use crate::oracle::hash_partition::PartitionPlan;
    use crate::oracle::memory::RegionDepot;

    let raw_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let (depot, _pool) = RegionDepot::for_pool(raw_pool);
    let spec = ScatterSpec::build(&[]);
    let template = PartitionScatter::<(u128, HashedGermanStr)>::new(&spec);
    let block_cap =
        PartitionPlan::default_plan().block_records(
            PartitionScatter::<(u128, HashedGermanStr)>::row_width_bytes(&template, false),
        );

    let first = PartitionScatter::with_capacity_like_in(
        &template,
        block_cap,
        false,
        Some(Arc::clone(&depot)),
    );
    assert!(first.keys.capacity() >= block_cap);
    drop(first);

    let takes_before = depot.takes();
    let second = PartitionScatter::with_capacity_like_in(
        &template,
        block_cap,
        false,
        Some(Arc::clone(&depot)),
    );
    assert!(
        depot.takes() > takes_before,
        "expected second composite PartitionScatter checkout to hit pool-backed RegionDepot"
    );
    drop(second);
}

/// Number of merge output partitions used by the wide runtime-fanout test.
const PREAGG_FANOUT_NUM_OUT: usize = 4;

/// Builds a 4,096-row two-column `Int64` [`super::vector::DecodedSegment`] and
/// its exact per-key `(count, sum)` reference map for wide-fanout tests.
///
/// # Panics
///
/// Panics if integer conversions fail.
fn preagg_build_fanout_segment_and_expected() -> (
    super::vector::DecodedSegment,
    std::collections::HashMap<i64, (i64, i64)>,
) {
    use super::vector::{DecodedSegment, VortexColumn};
    use vortex::mask::Mask;

    let n = 4_096usize;
    let keys_i64: Vec<i64> = (0..n)
        .map(|i| i64::try_from(i % 1_024).expect("fits"))
        .collect();
    let vals_i64: Vec<i64> = (0..n)
        .map(|i| i64::try_from((i % 97) + 1).expect("fits"))
        .collect();
    let mut expected: std::collections::HashMap<i64, (i64, i64)> = std::collections::HashMap::new();
    for (&k, &v) in keys_i64.iter().zip(vals_i64.iter()) {
        let entry = expected.entry(k).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += v;
    }

    let seg = DecodedSegment {
        len: n,
        columns: vec![
            VortexColumn::Primitive {
                array: PrimitiveArray::from_iter(keys_i64),
                validity: Mask::new_true(n),
                offset: 0,
                len: n,
            },
            VortexColumn::Primitive {
                array: PrimitiveArray::from_iter(vals_i64),
                validity: Mask::new_true(n),
                offset: 0,
                len: n,
            },
        ],
    };
    (seg, expected)
}

/// Ingests `seg` into an immediate-scatter `FixedU64` worker configured with
/// `plan` and assembles its merge-admitted [`super::partitions::IngestOutput`].
///
/// # Panics
///
/// Panics if worker setup, ingestion, assembly, or merge admission fails.
fn preagg_ingest_fanout_partition(
    plan: crate::oracle::hash_partition::PartitionPlan,
    seg: &super::vector::DecodedSegment,
    aggs: &[AggKind],
    scatter_spec: &ScatterSpec,
    pool: &Arc<dyn MemoryPool>,
) -> Arc<super::partitions::IngestOutput> {
    use super::ingest::WorkerKeyState;
    use super::key_layout::FixedKeySchema;

    let fixed_schema =
        FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false).expect("FixedU64");
    let layout = KeyLayout::FixedU64(fixed_schema.clone());
    // Force immediate scatter mode (l2_max_entries = 0) so every row flows
    // through runtime-partitioned wide-bank scatter (up to 2,048 parts).
    let mut ws = WorkerState::FixedU64 {
        schema: fixed_schema,
        state: WorkerKeyState::new_with_plan(aggs, scatter_spec, Some(pool), plan)
            .expect("test directories fit")
            .with_l2_max_entries(0),
    };
    let shared_dicts = SharedBorrowedDictRegistry::new(pool, false);
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut dict_cache = DictValuesCache::default();
    let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    let mut bufs = SegmentScratchBufs::default();
    {
        let mut scratch = WorkerScratch {
            shared_dicts: &shared_dicts,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            dict_cache: &mut dict_cache,
            shared_eval: None,
            ctx: &mut ctx,
        };
        ws.ingest_segment(seg, aggs, scatter_spec, &mut scratch, &mut bufs)
            .expect("wide-fanout ingest");
    }
    drop(bufs);
    let p1_wide = super::memory::IngestReservationPool::default();
    ws.take_scatter_reservations(&p1_wide)
        .expect("scatter slots");
    let frozen_dicts = shared_dicts.freeze().expect("freeze");
    let arenas = vec![arena.into_vec()];
    let store = StrStore::new(frozen_dicts.as_slice(), &arenas);
    let mut data = super::assemble_ingest_partitions(
        vec![ws],
        &layout,
        aggs,
        &store,
        plan.num_partitions(),
        pool,
        &p1_wide,
    )
    .expect("assemble");
    Arc::new(super::partitions::IngestOutput {
        merge_grant: super::merge::MergeAdmission::acquire(
            &mut data,
            aggs,
            None,
            pool,
            PREAGG_FANOUT_NUM_OUT,
        )
        .expect("admit merge"),
        borrowed_dicts: frozen_dicts,
        worker_arenas: arenas,
        partition_plan: plan,
        data,
        total_rows: u64::try_from(seg.len).expect("fits"),
        ingest_reservations: p1_wide,
    })
}

/// Runs `aggregate_output_partition` across all output partitions of `ingest`
/// and collects `(count, sum)` per key, asserting no duplicate keys appear.
///
/// # Panics
///
/// Panics if merge execution fails, output column types mismatch, or any key
/// appears more than once.
fn preagg_collect_fanout_merge_actual(
    ingest: &super::partitions::IngestOutput,
    aggs: &[AggKind],
    scatter_spec: &ScatterSpec,
    out_schema: &SchemaRef,
    pool: &Arc<dyn MemoryPool>,
    bits: u8,
) -> std::collections::HashMap<i64, (i64, i64)> {
    use super::agg_state::AggregateOutputMode;

    let mut actual: std::collections::HashMap<i64, (i64, i64)> = std::collections::HashMap::new();
    for out_part in 0..PREAGG_FANOUT_NUM_OUT {
        let batches = super::merge::aggregate_output_partition(super::merge::MergeRunRequest {
            out_part,
            num_out_parts: PREAGG_FANOUT_NUM_OUT,
            ingest,
            aggs,
            scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            output_schema: out_schema,
            memory_pool: pool,
        })
        .expect("wide-fanout merge");
        for rb in batches {
            let ks = rb
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("k");
            let cs = rb
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c");
            let ss = rb
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("s");
            for r in 0..rb.num_rows() {
                let prev = actual.insert(ks.value(r), (cs.value(r), ss.value(r)));
                assert!(prev.is_none(), "duplicate key at bits={bits}");
            }
        }
    }
    actual
}

/// Verifies runtime partition fanout above `64` (including `128`, `512`, and
/// the `2,048`-partition format ceiling) through `WorkerKeyState` SWWC scatter,
/// wide-bank payload column scatter, `assemble_ingest_partitions`, and
/// `aggregate_output_partition` with exact row/sum conservation and zero
/// residual memory reservations.
///
/// # Panics
///
/// Panics if setup fails or the result or memory contract is violated.
#[test]
fn runtime_partition_fanout_up_to_2048_conserves_counts_and_sums() {
    use crate::oracle::hash_partition::{PARTITION_MAX_BITS, PartitionPlan};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let aggs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        },
    ];
    let scatter_spec = ScatterSpec::build(&aggs);
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("c", DataType::Int64, false),
        Field::new("s", DataType::Int64, true),
    ]));
    let (seg, expected) = preagg_build_fanout_segment_and_expected();

    for bits in [7u8, 9u8, PARTITION_MAX_BITS] {
        let plan = PartitionPlan::with_bits(bits);
        assert_eq!(plan.num_partitions(), 1usize << bits);

        let ingest = preagg_ingest_fanout_partition(plan, &seg, &aggs, &scatter_spec, &pool);
        let actual = preagg_collect_fanout_merge_actual(
            &ingest,
            &aggs,
            &scatter_spec,
            &out_schema,
            &pool,
            bits,
        );
        assert_eq!(actual, expected, "exact parity failed at bits={bits}");
        drop(ingest);
        assert_eq!(pool.reserved(), 0, "residual pool bytes at bits={bits}");
    }
}

/// Typed dictionary-length tile aggregation checks addressed by module path.
mod preaggregation {
    use super::*;

    /// `AVG(LENGTH(url))`/`COUNT(*)` plus nullable numeric
    /// `SUM`/`COUNT`, grouped by run keys spanning tile and batch boundaries
    /// and by alternating keys, must match DataFusion exactly with empty,
    /// NULL, and multibyte URLs and no full-string fallback.
    #[tokio::test]
    async fn dict_length_avg_and_count_match_across_run_and_alternating_keys() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("run_key", DataType::Int32, false),
            Field::new("alt_key", DataType::Int32, false),
            Field::new("v", DataType::Int64, true),
            Field::new("url", DataType::Utf8, true),
        ]));
        let urls = [
            Some("https://example.org/ascii"),
            Some("https://example.org/日本語"),
            Some(""),
            None,
            Some("https://example.org/🚀"),
        ];
        let batches: Vec<RecordBatch> = (0..3_i32)
            .map(|b| {
                let rows = (b * 1500)..(b * 1500 + 1500);
                let url_at = |r: i32| urls[usize::try_from(r % 5).expect("index")];
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(Int32Array::from_iter_values(rows.clone().map(|r| r / 1300 * 1_000_003))),
                        Arc::new(Int32Array::from_iter_values(rows.clone().map(|r| r % 2 * 1_000_003))),
                        Arc::new(Int64Array::from_iter(
                            rows.clone().map(|r| (r % 7 != 0).then_some(i64::from(r) - 2000)),
                        )),
                        Arc::new(StringArray::from_iter(rows.map(url_at))),
                    ],
                )
                .expect("batch")
            })
            .collect();
        let ctx = setup_vortex_table(&batches, 2, Some(64 * 1024 * 1024)).await;
        for key in ["run_key", "alt_key"] {
            crate::oracle::vortex_engine::engine_exec::reset_typed_avg_tile_rows_for_test();
            let sql = format!(
                "SELECT {key}, AVG(LENGTH(url)) AS avg_len, COUNT(*) AS c, SUM(v) AS s, COUNT(v) AS cv \
                 FROM t GROUP BY {key} ORDER BY {key}"
            );
            preagg_assert_numeric_dict_length_query(&ctx, &sql).await;
            assert!(
                crate::oracle::vortex_engine::engine_exec::typed_avg_tile_rows_for_test() >= 4_500,
                "production execution must dispatch typed AvgF64 tile folding for {key}"
            );
        }
    }
}
