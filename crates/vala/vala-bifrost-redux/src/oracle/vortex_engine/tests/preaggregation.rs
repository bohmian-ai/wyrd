/// Verifies that `PendingDictPreAgg` admits a `> 262,144`-entry (`300,000`-entry)
/// sorted [`crate::storage::file_cache::FlatDict`] compacted to 100 domains with
/// `COUNT(*)`, `AVG(octet_length)`, and `MIN(Referer)` in direct-compacted mode
/// across multiple segments sharing distinct outer `ArrayRef` wrappers over the
/// same canonical `FlatDict`, proving exact parity, zero row-by-row fallback,
/// and compact memory usage well below raw-dictionary size (`300_000 * 8 B = 2.4 MiB`).
#[test]
fn pending_dict_pre_agg_admits_large_compacted_sorted_flat_dict_with_exact_parity() {
    use std::collections::BTreeMap;

    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use uuid::Uuid;
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::dtype::{DType, Nullability};
    use vortex::mask::Mask;
    use vortex::session::VortexSession;
    use wyrd_spec::DataTenantId;

    use super::agg_state::{AccSlot, AggKind, ScatterSpec};
    use super::dict_eval::CompactedDict;
    use super::german_str::{
        BYTE_HASHER_SEED, GermanStr, SharedBorrowedDictRegistry, StrArena, StrStore,
    };
    use super::ingest::{PendingDictPreAgg, WorkerKeyState};
    use super::vector::{DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch};
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
        varbin_array_from_retained_flat_dict,
    };

    let num_domains = 100usize;
    let per_domain = 3_000usize;
    let raw_dict_len = num_domains * per_domain; // 300,000 > 262,144

    // Build a strictly lexicographically sorted 300,000-entry FlatDict and its
    // 100-domain compacted target (`remap[raw_code] = domain_id`) + octet_length dict.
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
    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::from(offsets),
        bytes,
        is_sorted: true,
        empty_code: None,
        is_binary: false,
    };
    let cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
    let tenant_id = DataTenantId::new(Uuid::now_v7()).expect("valid tenant id");
    let raw_est = flat.retained_bytes();
    let CacheOutcome::Cached(raw_entry) = cache
        .get_or_insert_flat_dict(
            FlatDictKey {
                tenant_id,
                object: ObjectIdentity::from_path("test/q28_300k_raw.vortex", None),
                col_id: 0,
                dict_slice_id: 0,
            },
            raw_est,
            || Ok::<_, ()>(flat.clone()),
        )
        .expect("cache raw flat dict")
    else {
        panic!("expected cached raw flat dict");
    };

    // Build distinct outer ArrayRefs (non-nullable vs nullable) wrapping the
    // exact same canonical FlatDict to verify canonical identity matching.
    let raw_arr_seg1 = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(Arc::clone(&raw_entry)),
        DType::Utf8(Nullability::NonNullable),
    );
    let raw_arr_seg2 = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(Arc::clone(&raw_entry)),
        DType::Utf8(Nullability::Nullable),
    );
    assert!(
        !vortex::array::ArrayRef::ptr_eq(&raw_arr_seg1, &raw_arr_seg2),
        "test setup must use distinct outer ArrayRef wrappers over the same FlatDict"
    );

    // Build 100-domain unique_values FlatDict.
    let mut dom_offsets = Vec::with_capacity(num_domains + 1);
    let mut dom_bytes = Vec::new();
    dom_offsets.push(0u32);
    for d in 0..num_domains {
        let dom = format!("domain-{d:03}.example.com");
        dom_bytes.extend_from_slice(dom.as_bytes());
        dom_offsets.push(u32::try_from(dom_bytes.len()).expect("offset fits in u32"));
    }
    let dom_flat = FlatDict {
        offsets: vortex::buffer::Buffer::from(dom_offsets),
        bytes: dom_bytes,
        is_sorted: true,
        empty_code: None,
        is_binary: false,
    };
    let dom_est = dom_flat.retained_bytes();
    let CacheOutcome::Cached(dom_entry) = cache
        .get_or_insert_flat_dict(
            FlatDictKey {
                tenant_id,
                object: ObjectIdentity::from_path("test/q28_300k_dom.vortex", None),
                col_id: 0,
                dict_slice_id: 0,
            },
            dom_est,
            || Ok::<_, ()>(dom_flat.clone()),
        )
        .expect("cache domain flat dict")
    else {
        panic!("expected cached domain flat dict");
    };
    let unique_values = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(Arc::clone(&dom_entry)),
        DType::Utf8(Nullability::NonNullable),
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

    // Compute exact reference results per domain.
    let mut expected: BTreeMap<String, (u64, f64, String)> = BTreeMap::new();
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

    let make_seg = |codes_vec: Vec<u32>, raw_arr: vortex::array::ArrayRef| {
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
                    compacted: Some(compacted.clone()),
                    offset: 0,
                    len,
                },
                VortexColumn::Dict {
                    codes: shared_codes.clone(),
                    codes_validity: mask.clone(),
                    values: len_dict_values.clone(),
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
    };

    let seg1 = make_seg(seg1_codes, raw_arr_seg1);
    let seg2 = make_seg(seg2_codes, raw_arr_seg2);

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
    let mut actual: BTreeMap<String, (u64, f64, String)> = BTreeMap::new();
    for part in &finished.flushed {
        for fp in part {
            for (i, hk) in fp.keys.iter().enumerate() {
                let mut key_str = String::new();
                store.resolve_resident_bytes(hk.str, |opt| {
                    key_str = std::str::from_utf8(opt.expect("non-null domain"))
                        .expect("utf8")
                        .to_owned();
                });
                let base = i * aggs.len();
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

    assert_eq!(actual.len(), expected.len());
    for (dom, (exp_cnt, exp_sum, exp_min)) in &expected {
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
    drop(shared_dicts);
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 after dropping pre-agg and registry"
    );
}

/// Verifies that a tight [`datafusion::execution::memory_pool::GreedyMemoryPool`]
/// rejects an oversized uncompacted `PendingDictPreAgg` pre-allocation BEFORE
/// allocating, falling back cleanly (`Ok(false)`) with `pool.reserved() == 0`.
#[test]
fn pending_dict_pre_agg_rejects_oversized_alloc_under_tight_pool_with_zero_reserved() {
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use uuid::Uuid;
    use vortex::VortexSessionDefault as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::dtype::{DType, Nullability};
    use vortex::mask::Mask;
    use vortex::session::VortexSession;
    use wyrd_spec::DataTenantId;

    use super::agg_state::{AggKind, ScatterSpec};
    use super::german_str::{BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena};
    use super::ingest::{PendingDictPreAgg, WorkerKeyState};
    use super::vector::{DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch};
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
        varbin_array_from_retained_flat_dict,
    };

    // Build a 300,000-entry uncompacted FlatDict requiring >= 2.4 MiB for `dict_counts`.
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
    let est = flat.retained_bytes();
    let CacheOutcome::Cached(entry) = cache
        .get_or_insert_flat_dict(
            FlatDictKey {
                tenant_id: DataTenantId::new(Uuid::now_v7()).expect("valid tenant id"),
                object: ObjectIdentity::from_path("test/tight_pool_300k.vortex", None),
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
    let values = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(entry),
        DType::Utf8(Nullability::NonNullable),
    );
    let codes = PrimitiveArray::from_iter((0..64u32).map(|i| i * 1_000));
    let seg = DecodedSegment {
        len: 64,
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(codes),
            codes_validity: Mask::new_true(64),
            values,
            compacted: None,
            offset: 0,
            len: 64,
        }],
    };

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

/// Verifies exact `COUNT`, `SUM`, `AVG`, and `MIN` parity across
/// `fallback-compacted -> direct-compacted (multi-segment) -> raw -> direct-compacted`
/// transitions in `PendingDictPreAgg` with overlapping compacted IDs,
/// different length distributions, and NULL keys, proving no stale
/// `active_cids` or `direct_active_flags` survive across mode switches.
#[test]
fn pending_dict_pre_agg_fallback_compacted_to_direct_compacted_exact_parity() {
    use std::collections::BTreeMap;

    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use uuid::Uuid;
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::dtype::{DType, Nullability};
    use vortex::mask::Mask;
    use vortex::session::VortexSession;
    use wyrd_spec::DataTenantId;

    use super::agg_state::{AccSlot, AggKind, ScatterSpec};
    use super::dict_eval::{COMPACT_NULL_ID, CompactedDict};
    use super::german_str::{
        BYTE_HASHER_SEED, GermanStr, SharedBorrowedDictRegistry, StrArena, StrStore,
    };
    use super::ingest::{PendingDictPreAgg, WorkerKeyState};
    use super::vector::{DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch};
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
        varbin_array_from_retained_flat_dict,
    };

    type RefAgg = (u64, i64, f64, u64, String);

    let cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
    let tenant_id = DataTenantId::new(Uuid::now_v7()).expect("valid tenant id");

    let build_flat_arr = |path: &str, entries: &[String], is_sorted: bool| {
        let mut offsets = Vec::with_capacity(entries.len() + 1);
        let mut bytes = Vec::new();
        offsets.push(0u32);
        for s in entries {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("offset fits in u32"));
        }
        let flat = FlatDict {
            offsets: vortex::buffer::Buffer::from(offsets),
            bytes,
            is_sorted,
            empty_code: None,
            is_binary: false,
        };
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
        varbin_array_from_retained_flat_dict(
            RetainedFlatDict::Cached(entry),
            DType::Utf8(Nullability::NonNullable),
        )
    };

    // Helper to record reference aggregates per domain (Option<String> for NULL keys).
    let mut expected: BTreeMap<Option<String>, RefAgg> = BTreeMap::new();
    let mut record_expected = |dom: Option<String>, url: &str, len: i32| {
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
    };

    // Target 1 (fallback-compacted): unsorted FlatDict (`is_sorted = false`) forces
    // `prepare_direct_compacted_sources` to return `None`, exercising `flush_compacted_into`.
    // 6 domains (cids 0..6) + 1 COMPACT_NULL_ID raw entry, short URL lengths (~30..45 B).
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
    // Add one raw entry mapping to COMPACT_NULL_ID.
    let null_url_1 = "https://null-1.example.com/z".to_owned();
    t1_lens.push(i32::try_from(null_url_1.len()).expect("len fits"));
    t1_urls.push(null_url_1);
    t1_remap.push(COMPACT_NULL_ID);

    let t1_raw_arr = build_flat_arr("test/t1_raw.vortex", &t1_urls, false);
    let t1_unique_arr = build_flat_arr("test/t1_dom.vortex", &t1_domains, true);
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
        record_expected(dom, &t1_urls[cu], t1_lens[cu]);
    }

    // Target 2 (direct-compacted, 2 segments): sorted FlatDict (`is_sorted = true`) with
    // overlapping compacted IDs (cids 0..6 matching `dom-00..dom-05`) and much longer URLs
    // (~100..135 B) so any duplicate emission of stale `active_cids` immediately skews AVG.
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

    let t2_raw_arr = build_flat_arr("test/t2_raw.vortex", &t2_urls, true);
    let t2_unique_arr = build_flat_arr("test/t2_dom.vortex", &t2_domains, true);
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
        record_expected(dom, &t2_urls[cu], t2_lens[cu]);
    }

    // Target 3 (raw uncompacted): `compacted = None`, overlapping domain keys `dom-00..dom-03`.
    let t3_domains: Vec<String> = (0..4).map(|d| format!("dom-{d:02}.example.com")).collect();
    let t3_lens: Vec<i32> = vec![19, 23, 29, 31];
    let t3_raw_arr = build_flat_arr("test/t3_raw.vortex", &t3_domains, true);
    let t3_len_arr = PrimitiveArray::from_iter(t3_lens.clone()).into_array();
    let t3_codes: Vec<u32> = (0..20)
        .map(|i| u32::try_from(i % 4).expect("code fits"))
        .collect();
    for &c in &t3_codes {
        let cu = c as usize;
        record_expected(Some(t3_domains[cu].clone()), &t3_domains[cu], t3_lens[cu]);
    }

    // Target 4 (direct-compacted with smaller `unique_len = 3`): verifies shrinking
    // `unique_len` after raw and prior larger compacted targets leaves no stale flags.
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
    let t4_raw_arr = build_flat_arr("test/t4_raw.vortex", &t4_urls, true);
    let t4_unique_arr = build_flat_arr("test/t4_dom.vortex", &t4_domains, true);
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
        record_expected(
            Some(t4_domains[cid as usize].clone()),
            &t4_urls[cu],
            t4_lens[cu],
        );
    }

    let make_seg = |codes_vec: Vec<u32>,
                    raw_arr: vortex::array::ArrayRef,
                    len_arr: vortex::array::ArrayRef,
                    compacted: Option<CompactedDict>| {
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
    };

    let seg_t1 = make_seg(t1_codes, t1_raw_arr, t1_len_arr, Some(t1_compacted));
    let seg_t2_a = make_seg(
        t2_codes_seg1,
        t2_raw_arr.clone(),
        t2_len_arr.clone(),
        Some(t2_compacted.clone()),
    );
    let seg_t2_b = make_seg(t2_codes_seg2, t2_raw_arr, t2_len_arr, Some(t2_compacted));
    let seg_t3 = make_seg(t3_codes, t3_raw_arr, t3_len_arr, None);
    let seg_t4 = make_seg(t4_codes, t4_raw_arr, t4_len_arr, Some(t4_compacted));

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
    let mut actual: BTreeMap<Option<String>, RefAgg> = BTreeMap::new();
    for part in &finished.flushed {
        for fp in part {
            for (i, hk) in fp.keys.iter().enumerate() {
                let mut key_opt = None;
                store.resolve_resident_bytes(hk.str, |opt| {
                    key_opt = opt.map(|b| std::str::from_utf8(b).expect("utf8").to_owned());
                });
                let base = i * aggs.len();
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

    assert_eq!(actual.len(), expected.len());
    for (dom, (exp_cnt, exp_sum, exp_avg_sum, exp_avg_cnt, exp_min)) in &expected {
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

    drop(shared_dicts);
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 after dropping pre-agg and registry"
    );
}

#[test]
fn dict_handle_cross_slot_constant_uniqueness_and_forced_hash_collision() {
    use super::german_str::{
        BYTE_HASHER_SEED, DictHandle, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry,
        StrArena, StrStore,
    };
    use super::key_layout::GroupKey as _;
    use crate::storage::CachedDecodedVarBinView;
    use datafusion::common::hash_utils::LocalByteHasher;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, false);

    // Slot 0: dictionary with duplicate entries ("shared" at code 1 and code 3, "" at code 0).
    let d0_src = VarBinViewArray::from_iter_str([
        "",
        "https://example.com/shared",
        "https://example.com/alpha",
        "https://example.com/shared",
    ])
    .into_array();
    let d0_cached = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str([
            "",
            "https://example.com/shared",
            "https://example.com/alpha",
            "https://example.com/shared",
        ]),
    ));
    let (slot0, d0_reg) = reg.register(&d0_src, &d0_cached).expect("register d0");

    // Slot 1: distinct dictionary containing the same semantic string at code 0 and a different string at code 1.
    let d1_src =
        VarBinViewArray::from_iter_str(["https://example.com/shared", "https://example.com/beta"])
            .into_array();
    let d1_cached = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(["https://example.com/shared", "https://example.com/beta"]),
    ));
    let (slot1, d1_reg) = reg.register(&d1_src, &d1_cached).expect("register d1");

    // Constant entries for "" and "https://example.com/shared".
    let (const_empty, const_empty_hash) = reg.register_constant(b"").expect("const empty");
    let (const_shared, const_shared_hash) = reg
        .register_constant(b"https://example.com/shared")
        .expect("const shared");
    // Re-registering identical constant deduplicates to the exact same handle.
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

    // Build composite records (fixed_class=1 -> 8B fixed, 2 string cols -> 1B mask + 16B handles = 25B).
    let make_rec = |fixed: u64,
                    v0: bool,
                    s0: DictHandle,
                    v1: bool,
                    s1: DictHandle,
                    arena: &mut StrArena|
     -> GermanStr {
        let mut buf = [0u8; 25];
        buf[0..8].copy_from_slice(&fixed.to_le_bytes());
        let mask: u8 = u8::from(v0) | (u8::from(v1) << 1);
        buf[8] = mask;
        buf[9..17].copy_from_slice(&if v0 { s0 } else { DictHandle::ZERO }.to_le_bytes());
        buf[17..25].copy_from_slice(&if v1 { s1 } else { DictHandle::ZERO }.to_le_bytes());
        let p = (fixed ^ u64::from(mask)).to_le_bytes();
        GermanStr::from_composite_bytes_in_arena(&buf, 1, 2, [p[0], p[1], p[2], p[3]], arena)
    };

    // Equal semantic strings across different slots, duplicate codes, and constants.
    let k_slot0_c1 = make_rec(
        42,
        true,
        DictHandle::new(slot0, 1),
        true,
        DictHandle::new(slot0, 0),
        &mut arena,
    );
    let k_slot0_c3 = make_rec(
        42,
        true,
        DictHandle::new(slot0, 3),
        true,
        const_empty,
        &mut arena,
    );
    let k_slot1_const = make_rec(
        42,
        true,
        DictHandle::new(slot1, 0),
        true,
        const_empty,
        &mut arena,
    );
    let k_const_shared = make_rec(42, true, const_shared, true, const_empty, &mut arena);

    // Distinct string ("beta" vs "alpha") for forced hash collision test.
    let k_alpha = make_rec(
        42,
        true,
        DictHandle::new(slot0, 2),
        true,
        const_empty,
        &mut arena,
    );
    let k_beta = make_rec(
        42,
        true,
        DictHandle::new(slot1, 1),
        true,
        const_empty,
        &mut arena,
    );

    // NULL vs "" vs code 0 (all 4 combinations must be distinct).
    let k_null_empty = make_rec(42, false, DictHandle::ZERO, true, const_empty, &mut arena);
    let k_empty_null = make_rec(
        42,
        true,
        DictHandle::new(slot0, 0),
        false,
        DictHandle::ZERO,
        &mut arena,
    );
    let k_null_null = make_rec(
        42,
        false,
        DictHandle::ZERO,
        false,
        DictHandle::ZERO,
        &mut arena,
    );
    let k_empty_empty = make_rec(
        42,
        true,
        DictHandle::new(slot0, 0),
        true,
        const_empty,
        &mut arena,
    );

    let store = StrStore::single(frozen.as_slice(), arena.as_slice());

    // Direct DictHandle equality checks.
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

    // Composite equality across slots, duplicate codes, and constants.
    let mut cmp_scratch = crate::oracle::vortex_engine::german_str::StrComparisonScratch::default();
    assert!(
        store
            .try_eq_with_scratch(
                k_slot0_c1,
                k_slot0_c3,
                &mut cmp_scratch.left,
                &mut cmp_scratch.right
            )
            .expect("eq")
    );
    assert!(
        store
            .try_eq_with_scratch(
                k_slot0_c1,
                k_slot1_const,
                &mut cmp_scratch.left,
                &mut cmp_scratch.right
            )
            .expect("eq")
    );
    assert!(
        store
            .try_eq_with_scratch(
                k_slot0_c1,
                k_const_shared,
                &mut cmp_scratch.left,
                &mut cmp_scratch.right
            )
            .expect("eq")
    );

    // Forced hash collision: identical 64-bit hash on HashedGermanStr must still reject unequal bytes.
    let forced_hash = 0xDEAD_BEEF_CAFE_BABEu64;
    let hk_alpha = HashedGermanStr::new(k_alpha, forced_hash);
    let hk_beta = HashedGermanStr::new(k_beta, forced_hash);
    assert!(
        !hk_alpha
            .try_eq_key(hk_beta, &store, &mut cmp_scratch)
            .expect("eq")
    );
    assert!(
        HashedGermanStr::new(k_slot0_c1, forced_hash)
            .try_eq_key(
                HashedGermanStr::new(k_slot1_const, forced_hash),
                &store,
                &mut cmp_scratch
            )
            .expect("eq")
    );

    // NULL vs "" separation.
    let four = [k_null_empty, k_empty_null, k_null_null, k_empty_empty];
    for i in 0..four.len() {
        assert!(
            store
                .try_eq_with_scratch(
                    four[i],
                    four[i],
                    &mut cmp_scratch.left,
                    &mut cmp_scratch.right
                )
                .expect("eq")
        );
        for j in (i + 1)..four.len() {
            assert!(
                !store
                    .try_eq_with_scratch(
                        four[i],
                        four[j],
                        &mut cmp_scratch.left,
                        &mut cmp_scratch.right
                    )
                    .expect("eq"),
                "pair ({i}, {j}) must differ"
            );
        }
    }

    drop(h0);
    drop(h1);
    drop(frozen);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn dict_handle_uncached_hash_ownership_oom_and_cancellation() {
    use super::german_str::SharedBorrowedDictRegistry;
    use crate::storage::CachedDecodedVarBinView;
    use tokio_util::sync::CancellationToken;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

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

#[tokio::test]
async fn composite_dict_q39_case_null_predicates_offset_ties_and_mixed_encodings() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("trafic_source_id", DataType::Int16, true),
        Field::new("search_engine_id", DataType::Int16, true),
        Field::new("adv_engine_id", DataType::Int16, true),
        Field::new("referer", DataType::Utf8, true),
        Field::new("url", DataType::Utf8, true),
    ]));

    // File 1: low-cardinality dict-friendly strings with NULLs, empty strings, and NULL predicates.
    let batch1 = RecordBatch::try_new(
        Arc::clone(&schema),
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
    .expect("batch1");

    // File 2: high-cardinality mixed-encoding file containing overlapping strings from File 1
    // plus unique strings so Vortex selects different encodings/dictionaries across files.
    let mut ts2 = Vec::new();
    let mut se2 = Vec::new();
    let mut ae2 = Vec::new();
    let mut ref2: Vec<Option<String>> = Vec::new();
    let mut url2: Vec<Option<String>> = Vec::new();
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
    let batch2 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int16Array::from(ts2)),
            Arc::new(Int16Array::from(se2)),
            Arc::new(Int16Array::from(ae2)),
            Arc::new(StringArray::from(ref2)),
            Arc::new(StringArray::from(url2)),
        ],
    )
    .expect("batch2");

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
    let baseline = ctx
        .sql(q39_sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    let fused = fuse_vortex_plans(
        ctx.sql(q39_sql)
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
    assert_eq!(
        batches_to_sorted_lines(&collect(baseline, ctx.task_ctx()).await.unwrap()),
        batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap()),
    );

    // 2. Q39-shaped query sorting purely by aggregate DESC (triggers Top-K pushdown + delayed string decode).
    let q39_topk_sql = "SELECT trafic_source_id, search_engine_id, adv_engine_id, \
                        CASE WHEN (search_engine_id = 0 AND adv_engine_id = 0) THEN referer ELSE '' END AS src, \
                        url AS dst, COUNT(*) AS page_views \
                        FROM t \
                        GROUP BY trafic_source_id, search_engine_id, adv_engine_id, src, dst \
                        ORDER BY page_views DESC \
                        LIMIT 3";
    let baseline_tk = ctx
        .sql(q39_topk_sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    let fused_tk = fuse_vortex_plans(
        ctx.sql(q39_topk_sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let explain_tk = displayable(fused_tk.as_ref()).indent(true).to_string();
    assert!(
        explain_tk.contains("layout=RowBytes(CompositeDict)") && explain_tk.contains("top_k="),
        "expected CompositeDict + top_k pushdown:\n{explain_tk}"
    );
    let base_rows = collect(baseline_tk, ctx.task_ctx()).await.unwrap();
    let fused_rows = collect(fused_tk, ctx.task_ctx()).await.unwrap();
    assert_eq!(
        base_rows.iter().map(RecordBatch::num_rows).sum::<usize>(),
        fused_rows.iter().map(RecordBatch::num_rows).sum::<usize>()
    );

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

#[tokio::test]
async fn shared_length_and_emptiness_eval_q27_parity_and_cache_reuse() {
    use super::dict_eval::{
        ComputedColSpec, DictEvalCache, DictEvalCtx, SharedDictEvalRegistry,
        materialize_computed_cols,
    };
    use super::vector::{DecodedSegment, DictCodes, VortexColumn};
    use arrow::array::{Array as _, BooleanArray};
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    // 1. Unit-level verification that octet_length(url) and url <> '' share one
    //    CachedDictByteLengths entry over an OnPair dictionary with zero leaks.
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
    let specs = vec![
        ComputedColSpec::new(
            octet_expr,
            vec![0],
            Arc::clone(&input_schema),
            Arc::new(Field::new("l", DataType::Int32, true)),
        ),
        ComputedColSpec::new(
            non_empty_expr,
            vec![0],
            Arc::clone(&input_schema),
            Arc::new(Field::new("ne", DataType::Boolean, true)),
        ),
    ];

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

    // 2. End-to-end Q27-shaped SQL parity (DenseU32 + AVG(octet_length(url)) + WHERE url <> '' + HAVING).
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

/// Verifies numeric-key `VortexAggregateExec` folds `AVG(LENGTH(url))` and
/// `SUM(OCTET_LENGTH(url))` with `WHERE url <> ''` directly over multi-file
/// dictionary-encoded UTF-8 columns containing ASCII, multi-byte UTF-8, empty
/// strings, and `NULL`s, asserting `VortexAggregateExec` selection, exact
/// DataFusion SQL parity, `full_string_fallback_rows == 0`, and
/// `pool.reserved() == 0`.
#[tokio::test]
async fn numeric_group_by_dict_length_agg_skips_string_materialization() {
    use datafusion::physical_plan::metrics::MetricValue;

    /// Recursively locates the first [`VortexAggregateExec`] node in `plan`.
    fn find_vortex_agg(plan: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
        if plan.name() == "VortexAggregateExec" {
            return Some(Arc::clone(plan));
        }
        for child in plan.children() {
            if let Some(found) = find_vortex_agg(child) {
                return Some(found);
            }
        }
        None
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));

    // Repeated dictionary-friendly URLs spanning ASCII, 2/3/4-byte UTF-8,
    // empty strings, and NULLs across 3 Vortex files.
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
            let url = url_pool[url_idx % url_pool.len()];
            user_ids.push(uid);
            urls.push(url);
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
        let vortex_agg = find_vortex_agg(&fused_plan)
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
}

/// Verifies `detect_native_kernel` validates concrete built-in DataFusion
/// `CharacterLengthFunc` / `OctetLengthFunc` identity (rejecting same-named
/// custom UDFs) and peels only guaranteed-lossless casts.
#[test]
fn detect_native_kernel_checks_builtin_udf_identity_and_lossless_casts() {
    use datafusion::common::ScalarValue;
    use datafusion::error::Result as DataFusionResult;
    use datafusion::logical_expr::{
        ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
    };
    use datafusion::physical_expr::expressions::{CastExpr, Column};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};

    use super::dict_eval::{NativeKernel, detect_native_kernel, single_col_schema};

    /// Minimal custom scalar UDF stub used to verify that `detect_native_kernel`
    /// declines same-named user UDFs rather than matching by string name.
    #[derive(Debug, PartialEq, Eq, Hash)]
    struct FakeLengthUdf {
        /// Registered SQL function name.
        name: String,
        /// Function signature accepting one arbitrary argument.
        sig: Signature,
    }

    impl ScalarUDFImpl for FakeLengthUdf {
        /// Returns the custom SQL name.
        fn name(&self) -> &str {
            &self.name
        }
        /// Returns the single-argument signature.
        fn signature(&self) -> &Signature {
            &self.sig
        }
        /// Returns `Int32` for any input type.
        fn return_type(&self, _: &[DataType]) -> DataFusionResult<DataType> {
            Ok(DataType::Int32)
        }
        /// Returns a constant `0_i32` scalar.
        fn invoke_with_args(&self, _: ScalarFunctionArgs) -> DataFusionResult<ColumnarValue> {
            Ok(ColumnarValue::Scalar(ScalarValue::Int32(Some(0))))
        }
    }

    let utf8_schema = single_col_schema(&Field::new("url", DataType::Utf8, true));
    let large_schema = single_col_schema(&Field::new("url", DataType::LargeUtf8, true));
    let col0: Arc<dyn PhysicalExpr> = Arc::new(Column::new("url", 0));

    // 1. Custom UDFs named `character_length` or `octet_length` MUST be declined.
    for fake_name in ["character_length", "octet_length"] {
        let fake_udf = Arc::new(ScalarUDF::from(FakeLengthUdf {
            name: fake_name.to_owned(),
            sig: Signature::any(1, Volatility::Immutable),
        }));
        let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            fake_name,
            fake_udf,
            vec![Arc::clone(&col0)],
            Arc::new(Field::new("out", DataType::Int32, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));
        assert_eq!(
            detect_native_kernel(&expr, &utf8_schema),
            None,
            "custom UDF `{fake_name}` must not match native length kernel"
        );
    }

    // 2. Built-in CharacterLengthFunc with lossless Utf8 -> LargeUtf8 and Int32 -> Float64 is accepted.
    let char_udf = datafusion::functions::unicode::character_length();
    let lossless_str: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(Arc::clone(&col0), DataType::LargeUtf8, None));
    let char_call: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "character_length",
        Arc::clone(&char_udf),
        vec![lossless_str],
        Arc::new(Field::new("out", DataType::Int64, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let widened: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(char_call, DataType::Float64, None));
    assert_eq!(
        detect_native_kernel(&widened, &utf8_schema),
        Some(NativeKernel::CharLength)
    );

    // 3. Narrowing LargeUtf8 -> Utf8 MUST be declined.
    let narrowing_str: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(Arc::clone(&col0), DataType::Utf8, None));
    let narrow_call: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "character_length",
        char_udf,
        vec![narrowing_str],
        Arc::new(Field::new("out", DataType::Int32, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    assert_eq!(detect_native_kernel(&narrow_call, &large_schema), None);

    // 4. Built-in OctetLengthFunc with lossless widening is accepted; narrowing Int64 -> Int32 declined.
    let octet_udf = datafusion::functions::string::octet_length();
    let octet_call: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "octet_length",
        octet_udf,
        vec![Arc::clone(&col0)],
        Arc::new(Field::new("out", DataType::Int64, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let narrowed_num: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(octet_call, DataType::Int32, None));
    assert_eq!(detect_native_kernel(&narrowed_num, &large_schema), None);

    // 5. Outer cast peeling on `Int32` `bit_length(Utf8)` MUST be declined so
    //    `i32` wrapping semantics (`len * 8`) are never bypassed.
    let bit_udf = datafusion::functions::string::bit_length();
    let bit_call_i32: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "bit_length",
        Arc::clone(&bit_udf),
        vec![Arc::clone(&col0)],
        Arc::new(Field::new("out", DataType::Int32, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let widened_bit_i32: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(bit_call_i32, DataType::Int64, None));
    assert_eq!(detect_native_kernel(&widened_bit_i32, &utf8_schema), None);

    let bit_call_i64: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "bit_length",
        bit_udf,
        vec![Arc::clone(&col0)],
        Arc::new(Field::new("out", DataType::Int64, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let widened_bit_i64: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(bit_call_i64, DataType::Float64, None));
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
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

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
    use super::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use super::german_str::SharedBorrowedDictRegistry;
    use super::ingest::{SegmentScratchBufs, WorkerKeyState, WorkerState};
    use super::key_layout::{FixedKeySchema, KeyLayout};
    use super::vector::{DecodedSegment, DictValuesCache, VortexColumn, WorkerScratch};
    use crate::oracle::hash_partition::{PARTITION_MAX_BITS, PartitionPlan};
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::array::arrays::PrimitiveArray;
    use vortex::mask::Mask;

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
    let fixed_schema =
        FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false).expect("FixedU64");
    let layout = KeyLayout::FixedU64(fixed_schema);
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("c", DataType::Int64, false),
        Field::new("s", DataType::Int64, true),
    ]));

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

    let key_prim = PrimitiveArray::from_iter(keys_i64.clone());
    let val_prim = PrimitiveArray::from_iter(vals_i64.clone());
    let seg = DecodedSegment {
        len: n,
        columns: vec![
            VortexColumn::Primitive {
                array: key_prim,
                validity: Mask::new_true(n),
                offset: 0,
                len: n,
            },
            VortexColumn::Primitive {
                array: val_prim,
                validity: Mask::new_true(n),
                offset: 0,
                len: n,
            },
        ],
    };

    for bits in [7u8, 9u8, PARTITION_MAX_BITS] {
        let plan = PartitionPlan::with_bits(bits);
        assert_eq!(plan.num_partitions(), 1usize << bits);

        // Force immediate scatter mode (l2_max_entries = 0) so every row flows
        // through runtime-partitioned wide-bank scatter (up to 2,048 parts).
        let mut ws = WorkerState::FixedU64 {
            schema: match &layout {
                KeyLayout::FixedU64(s) => s.clone(),
                _ => unreachable!(),
            },
            state: WorkerKeyState::new_with_plan(&aggs, &scatter_spec, Some(&pool), plan)
                .expect("test directories fit")
                .with_l2_max_entries(0),
        };
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let mut local_dicts = Vec::new();
        let mut arena = super::german_str::StrArena::new();
        let hasher = LocalByteHasher::with_seed(super::german_str::BYTE_HASHER_SEED);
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
            ws.ingest_segment(&seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("wide-fanout ingest");
        }
        drop(bufs);
        let p1_wide = super::memory::IngestReservationPool::default();
        ws.take_scatter_reservations(&p1_wide)
            .expect("scatter slots");
        let frozen_dicts = shared_dicts.freeze().expect("freeze");
        let arenas = vec![arena.into_vec()];
        let store = super::german_str::StrStore::new(frozen_dicts.as_slice(), &arenas);
        let mut data = super::assemble_ingest_partitions(
            vec![ws],
            &layout,
            &aggs,
            &store,
            plan.num_partitions(),
            &pool,
            &p1_wide,
        )
        .expect("assemble");
        let num_out = 4usize;
        let ingest = Arc::new(super::partitions::IngestOutput {
            merge_grant: super::merge::MergeAdmission::acquire(
                &mut data, &aggs, None, &pool, num_out,
            )
            .expect("admit merge"),
            borrowed_dicts: frozen_dicts,
            worker_arenas: arenas,
            partition_plan: plan,
            data,
            total_rows: n as u64,
            ingest_reservations: p1_wide,
        });

        let mut actual: std::collections::HashMap<i64, (i64, i64)> =
            std::collections::HashMap::new();
        for out_part in 0..num_out {
            let batches = super::merge::aggregate_output_partition(super::merge::MergeRunRequest {
                out_part,
                num_out_parts: num_out,
                ingest: &ingest,
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                output_schema: &out_schema,
                memory_pool: &pool,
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
        assert_eq!(actual, expected, "exact parity failed at bits={bits}");
        drop(ingest);
        assert_eq!(pool.reserved(), 0, "residual pool bytes at bits={bits}");
    }
}
