//! Unit tests for [`super::RangeCache`] and [`super::DecodedOnPairCache`].

mod flat_dict_and_adoption;
mod onpair_scenarios;

use super::*;

/// Proves a cached range is served back as written and other ranges or
/// objects miss.
///
/// # Panics
///
/// Panics when a cached range is not returned or a different key hits.
#[test]
fn range_cache_serves_exactly_the_cached_range() {
    let cache = RangeCache::new(
        1 << 20,
        crate::resources::OracleResources::for_test().metadata(),
    );
    let path = Path::from("tenant/spans/a.parquet");
    let returned = cache.put(&path, 4..8, Bytes::from_static(b"abcd"));
    assert_eq!(returned.as_ref(), b"abcd");
    assert_eq!(cache.get(&path, &(4..8)).as_deref(), Some(&b"abcd"[..]));
    assert_eq!(cache.get(&path, &(4..9)), None);
    assert_eq!(
        cache.get(&Path::from("tenant/spans/b.parquet"), &(4..8)),
        None
    );
}

/// Proves unique exact-sized buffers are cached without copying and share
/// the same backing memory with the caller, while shared slices copy into
/// an exact-sized allocation.
///
/// # Panics
///
/// Panics when a unique buffer is copied or a shared slice is not isolated.
#[test]
fn range_cache_zero_copy_for_unique_and_isolates_shared_slices() {
    let cache = RangeCache::new(
        1 << 20,
        crate::resources::OracleResources::for_test().metadata(),
    );
    let path = Path::from("tenant/spans/zero.parquet");
    let owned = Bytes::from(vec![7_u8; 256]);
    let orig_ptr = owned.as_ptr();
    let returned = cache.put(&path, 0..256, owned);
    assert_eq!(
        returned.as_ptr(),
        orig_ptr,
        "unique exact buffer must not copy"
    );
    let fetched = cache.peek(&path, &(0..256)).expect("range is cached");
    assert_eq!(
        fetched.as_ptr(),
        orig_ptr,
        "caller and cache share one buffer"
    );

    let coalesced = Bytes::from(vec![9_u8; 4096]);
    let slice = coalesced.slice(100..200);
    let slice_ptr = slice.as_ptr();
    let cached_slice = cache.put(&path, 100..200, slice);
    assert_ne!(
        cached_slice.as_ptr(),
        slice_ptr,
        "shared coalesced slice must copy to avoid pinning the parent buffer"
    );
    assert_eq!(cached_slice.as_ref(), &coalesced[100..200]);
}

/// Proves a cached Vortex segment is served back as written, starting at
/// its alignment, and keyed apart from ranges and other segments.
///
/// # Panics
///
/// Panics when the segment is not returned aligned or another key hits.
#[test]
fn range_cache_serves_an_aligned_segment_by_its_id() {
    let cache = RangeCache::new(
        1 << 20,
        crate::resources::OracleResources::for_test().metadata(),
    );
    let path = Path::from("tenant/spans/a.vortex");
    cache.put_segment(&path, 3, b"abcd", 64);
    let (hit, alignment) = cache.get_segment(&path, 3).expect("the segment is cached");
    assert_eq!(&hit[..], b"abcd");
    assert_eq!(alignment, 64);
    assert_eq!(hit.as_ptr().align_offset(64), 0);
    assert_eq!(cache.get_segment(&path, 4), None);
    assert_eq!(cache.get(&path, &(3..4)), None);
}

/// Proves uniquely owned aligned Vortex `ByteBuffer`s are admitted
/// zero-copy, oversized segments (> 4 MiB) are rejected without evicting
/// hot segments, and `peek_segment` never inserts or evicts entries.
///
/// # Panics
///
/// Panics when zero-copy admission copies, an oversized segment enters the
/// cache, or `peek_segment` alters cache state.
#[test]
fn range_cache_segment_zero_copy_cap_and_peek() {
    use vortex::buffer::{Alignment, BufferMut};

    let cache = RangeCache::new(
        8 * 1024 * 1024,
        crate::resources::OracleResources::for_test().metadata(),
    );
    let path = Path::from("tenant/spans/seg.vortex");

    // Uniquely owned aligned ByteBuffer is admitted zero-copy.
    let mut owned = BufferMut::<u8>::with_capacity_aligned(256, Alignment::new(64));
    owned.extend_from_slice(&[3_u8; 256]);
    let buffer = owned.freeze();
    let orig_ptr = buffer.as_ptr();
    cache.put_segment_buffer(&path, 1, buffer);
    let (hit, alignment) = cache
        .peek_segment(&path, 1)
        .expect("unique aligned segment is cached");
    assert_eq!(
        hit.as_ptr(),
        orig_ptr,
        "unique aligned ByteBuffer must not copy"
    );
    assert_eq!(alignment, 64);
    assert_eq!(hit.as_ref(), &[3_u8; 256]);

    // Peek on missing segment returns None and does not insert.
    assert!(cache.peek_segment(&path, 99).is_none());
    assert_eq!(cache.entry_count(), 1);

    // Oversized segment (> MAX_CACHED_RANGE_BYTES) is not admitted and does not evict hot segment 1.
    let oversized = ByteBuffer::copy_from(vec![8_u8; MAX_CACHED_RANGE_BYTES + 1]);
    cache.put_segment_buffer(&path, 2, oversized);
    assert!(
        cache.peek_segment(&path, 2).is_none(),
        "segments above MAX_CACHED_RANGE_BYTES must not be admitted"
    );
    assert!(
        cache.peek_segment(&path, 1).is_some(),
        "hot segment must survive rejected oversized write"
    );
}

/// Proves the cache holds no more than its byte limit.
///
/// # Panics
///
/// Panics when the cached bytes exceed the limit after eviction runs.
#[test]
fn range_cache_evicts_past_its_byte_limit() {
    let cache = RangeCache::new(
        1_024,
        crate::resources::OracleResources::for_test().metadata(),
    );
    let path = Path::from("tenant/spans/a.parquet");
    for start in 0..8_u64 {
        let _ = cache.put(
            &path,
            start * 512..(start + 1) * 512,
            Bytes::from(vec![0; 512]),
        );
    }
    assert!(cache.total_bytes() <= 1_024);
}

/// An evicted range a scan still holds stays charged until its last
/// reference drops, and a range the root cannot cover is not cached.
///
/// # Panics
///
/// Panics when eviction returns referenced bytes, the last reference
/// keeps them, or an uncovered range is cached.
#[test]
fn range_cache_charges_retained_bytes_until_released() {
    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let cache = RangeCache::new(1 << 20, oracle.metadata());
    let path = Path::from("tenant/spans/a.parquet");
    let _ = cache.put(&path, 0..4_096, Bytes::from(vec![1; 4_096]));
    assert_eq!(used(), idle + 4_096);
    let held = cache.get(&path, &(0..4_096)).expect("the range is cached");
    cache.invalidate_for_test(&path, Span::Range(0..4_096));
    assert_eq!(used(), idle + 4_096, "a held evicted range stays charged");
    drop(held);
    assert_eq!(used(), idle, "the last reference returns the bytes");

    let _ = cache.put(&path, 0..2, Bytes::from(vec![0; 2 << 30]));
    assert!(
        cache.get(&path, &(0..2)).is_none(),
        "an uncovered range is not cached"
    );
    assert_eq!(used(), idle);
}

/// Unique buffers with spare capacity must charge and weigh their full
/// retained backing allocation, refuse caching when the ledger cannot cover
/// it, and hold the charge until the last borrower drops after eviction.
///
/// # Panics
///
/// Panics if pointer identity, ledger accounting, eviction retention, or
/// over-budget refusal fails.
#[test]
fn range_cache_charges_full_backing_capacity_for_unique_spare_capacity_buffer() {
    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let cache = RangeCache::new(1 << 20, oracle.metadata());
    let path = Path::from("tenant/spans/spare.parquet");

    let mut buf = BytesMut::with_capacity(4_096);
    buf.extend_from_slice(&[5_u8; 2_048]);
    let spare_cap = buf.capacity();
    assert!(spare_cap >= 4_096);
    let bytes = buf.freeze();
    let orig_ptr = bytes.as_ptr();

    let held = cache.put(&path, 0..2_048, bytes);
    assert_eq!(held.as_ptr(), orig_ptr, "zero-copy transfer preserved");
    assert_eq!(
        used(),
        idle + spare_cap,
        "ledger must charge full retained backing capacity, not just len"
    );
    assert_eq!(
        cache.total_bytes(),
        spare_cap,
        "cache weight must match retained backing capacity"
    );

    cache.invalidate_for_test(&path, Span::Range(0..2_048));
    assert_eq!(
        used(),
        idle + spare_cap,
        "eviction must not release charge while borrower holds handle"
    );
    drop(held);
    assert_eq!(used(), idle, "final owner drop releases full charge");

    // Insufficient ledger room for spare capacity leaves the read valid and uncached.
    let cap = oracle
        .snapshot()
        .expect("snapshot")
        .plan
        .managed_memory_bytes;
    let fill = oracle
        .metadata()
        .try_reserve_metadata(cap.saturating_sub(idle).saturating_sub(3_000))
        .expect("fill ledger to leave less than 4096 bytes");
    let mut tight_buf = BytesMut::with_capacity(4_096);
    tight_buf.extend_from_slice(&[6_u8; 2_048]);
    let refused = cache.put(&path, 4_096..6_144, tight_buf.freeze());
    assert_eq!(refused.as_ref(), &[6_u8; 2_048]);
    assert!(
        cache.peek(&path, &(4_096..6_144)).is_none(),
        "insufficient room for backing capacity must refuse caching"
    );
    drop(fill);
    assert_eq!(used(), idle);
}

/// Proves `prepare_segment_read` lets `put_segment_buffer` adopt an active
/// scan buffer zero-copy even while the caller holds a clone, and shares one
/// ledger reservation across eviction until the final owner drops.
///
/// # Panics
///
/// Panics if pointer identity, single-charge accounting, or eviction
/// retention fails.
#[test]
fn range_cache_prepare_segment_read_zero_copy_shared_lifetime() {
    use vortex::buffer::{Alignment, BufferMut};

    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let cache = RangeCache::new(1 << 20, oracle.metadata());
    let path = Path::from("tenant/spans/staged.vortex");

    // Exact segment read staged by prepare_segment_read: caller keeps `held`
    // while passing `held.clone()` to put_segment_buffer (the exact
    // SegmentCacheSourceAdapter ownership pattern).
    let mut owned = BufferMut::<u8>::with_capacity_aligned(512, Alignment::new(64));
    let cap = owned.capacity();
    owned.extend_from_slice(&[0xAB_u8; 512]);
    let raw = owned.freeze();
    let orig_ptr = raw.as_ptr();

    let held = cache.prepare_segment_read(raw);
    assert_eq!(
        held.as_ptr(),
        orig_ptr,
        "prepare_segment_read must be zero-copy"
    );
    let staged_charge = used() - idle;
    assert!(
        (512..=cap + 382).contains(&staged_charge),
        "staged read charges post-shrink retained bound ({staged_charge} not in 512..={})",
        cap + 382
    );

    cache.put_segment_buffer(&path, 7, held.clone());
    assert_eq!(
        used(),
        idle + staged_charge,
        "admitting staged segment must share the reservation, never double-charge"
    );
    let (cached, alignment) = cache.peek_segment(&path, 7).expect("segment cached");
    assert_eq!(
        cached.as_ptr(),
        orig_ptr,
        "cached entry must share exact pointer identity with active scan buffer"
    );
    assert_eq!(alignment, 64);

    // Evict from cache while active scan (`held`) and borrower (`cached`) still live.
    cache.invalidate_for_test(&path, Span::Segment(7));
    assert_eq!(
        used(),
        idle + staged_charge,
        "eviction must not release charge while scan still holds buffer"
    );
    drop(cached);
    assert_eq!(
        used(),
        idle + staged_charge,
        "charge must remain until the original scan handle also drops"
    );
    drop(held);
    assert_eq!(used(), idle, "final owner drop returns full charge");
    cache.clear();
    assert_eq!(used(), idle);
}

/// Proves `put_segment_buffer` copies a sub-slice of a coalesced read
/// staged by `prepare_segment_read` into an exact allocation, so a small
/// segment never pins its larger parent read after the scan drops it.
///
/// # Panics
///
/// Panics if the cached sub-slice shares the parent allocation or any
/// charge survives the cache clear.
#[test]
fn range_cache_prepare_segment_read_subslice_isolation() {
    use vortex::buffer::{Alignment, BufferMut};

    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let cache = RangeCache::new(1 << 20, oracle.metadata());
    let path = Path::from("tenant/spans/staged.vortex");
    let mut coalesced = BufferMut::<u8>::with_capacity_aligned(4_096, Alignment::new(64));
    coalesced.extend_from_slice(&[0xCD_u8; 4_096]);
    let staged_parent = cache.prepare_segment_read(coalesced.freeze());
    let subslice = staged_parent.slice(64..192);
    let subslice_ptr = subslice.as_ptr();
    cache.put_segment_buffer(&path, 8, subslice);
    let (cached_sub, _) = cache.peek_segment(&path, 8).expect("subslice cached");
    assert_ne!(
        cached_sub.as_ptr(),
        subslice_ptr,
        "sub-slice of coalesced read must copy instead of pinning parent read"
    );
    drop(staged_parent);
    drop(cached_sub);
    cache.clear();
    assert_eq!(used(), idle);
}

/// Verifies that [`RangeCache::put_segment`] preserves exact byte payloads
/// and requested power-of-two alignments without zero-filling the body.
#[test]
fn insert_aligned_copy_preserves_alignment_and_bytes_without_zero_fill() {
    let oracle = crate::resources::OracleResources::for_test();
    let cache = RangeCache::new(1 << 20, oracle.metadata());
    let path = Path::from("tenant/spans/aligned-copy-test.vortex");

    for (seg_idx, alignment) in [1usize, 8, 16, 64, 256].into_iter().enumerate() {
        let payload: Vec<u8> = (0..1_037)
            .map(|i| u8::try_from((i * 13 + seg_idx) & 0xFF).expect("u8"))
            .collect();
        let seg_id = u32::try_from(seg_idx).expect("u32");
        cache.put_segment(&path, seg_id, &payload, alignment);
        let (cached, cached_align) = cache.peek_segment(&path, seg_id).expect("cached");
        assert_eq!(cached_align, alignment);
        assert_eq!(
            (cached.as_ptr() as usize) % alignment,
            0,
            "cached slice must be {alignment}-byte aligned"
        );
        assert_eq!(cached.as_ref(), payload.as_slice());
    }
}

/// Verifies Wave L1: segments larger than 4 MiB (e.g. 5 MiB `URL` `OnPair`
/// dictionary segments) are cached when `limit / 4` permits, while entries
/// exceeding the per-entry cap (`limit / 4` or `MAX_CACHED_RANGE_BYTES`) are skipped.
#[test]
fn large_dictionary_segment_admitted_up_to_per_entry_cap() {
    let oracle = crate::resources::OracleResources::for_test();
    // 24 MiB cache -> per-entry cap = 6 MiB (> 4 MiB old cap).
    let cache = RangeCache::new(24 * 1024 * 1024, oracle.metadata());
    let path = Path::from("tenant/spans/large-dict.vortex");

    let five_mib = 5 * 1024 * 1024;
    let seven_mib = 7 * 1024 * 1024;
    cache.put_segment_buffer(&path, 1, ByteBuffer::copy_from(vec![0x5A_u8; five_mib]));
    let (hit, _) = cache
        .peek_segment(&path, 1)
        .expect("5 MiB segment must be cached when per-entry cap is 6 MiB");
    assert_eq!(hit.len(), five_mib);

    cache.put_segment_buffer(&path, 2, ByteBuffer::copy_from(vec![0x7B_u8; seven_mib]));
    assert!(
        cache.peek_segment(&path, 2).is_none(),
        "7 MiB segment exceeding per-entry cap (6 MiB) must be skipped"
    );
}

/// Proves that high-frequency hot entries never cause a newly inserted
/// entry to be rejected on admission when the cache is full: strict LRU
/// evicts the oldest entry and admits the new entry immediately.
///
/// # Panics
///
/// Panics if the new entry is rejected, the MRU entry is evicted, or the
/// LRU entry is not evicted.
#[test]
fn range_cache_admits_new_entry_under_lru_despite_high_frequency_hot_keys() {
    let cache = RangeCache::new(
        1_024,
        crate::resources::OracleResources::for_test().metadata(),
    );
    let path = Path::from("tenant/spans/lru-admission.vortex");

    cache.put_segment(&path, 0, &[0xAA_u8; 512], 1);
    cache.put_segment(&path, 1, &[0xBB_u8; 512], 1);

    // Give both resident entries high historical hit counts, finishing on
    // segment 0 so segment 1 is the least-recently-used victim.
    for _ in 0..100 {
        assert!(cache.get_segment(&path, 1).is_some());
        assert!(cache.get_segment(&path, 0).is_some());
    }

    // Inserting a brand-new segment must admit it immediately and evict
    // the LRU victim (segment 1) rather than rejecting admission.
    cache.put_segment(&path, 2, &[0xCC_u8; 512], 1);
    assert!(
        cache.peek_segment(&path, 2).is_some(),
        "newly inserted entry must be admitted despite high-frequency hot keys"
    );
    assert!(
        cache.peek_segment(&path, 0).is_some(),
        "most-recently-used entry must survive LRU eviction"
    );
    assert!(
        cache.peek_segment(&path, 1).is_none(),
        "least-recently-used entry must be evicted synchronously"
    );
    assert!(cache.total_bytes() <= 1_024);

    // Also verify the 32-shard production path (>= 2 MiB) within one shard.
    let sharded = RangeCache::new(
        RANGE_CACHE_SHARDING_THRESHOLD_BYTES,
        crate::resources::OracleResources::for_test().metadata(),
    );
    let shard_path: Arc<str> = Arc::from(path.as_ref());
    let mut same_shard_segs = Vec::new();
    let target_shard = sharded.shard_index(&shard_path, &Span::Segment(0));
    for seg_id in 0..1_024_u32 {
        if sharded.shard_index(&shard_path, &Span::Segment(seg_id)) == target_shard {
            same_shard_segs.push(seg_id);
            if same_shard_segs.len() == 3 {
                break;
            }
        }
    }
    assert_eq!(
        same_shard_segs.len(),
        3,
        "must find 3 segments routing to the same shard"
    );
    let (seg_a, seg_b, seg_c) = (same_shard_segs[0], same_shard_segs[1], same_shard_segs[2]);
    let half_shard = 32 * 1024;
    sharded.put_segment(&path, seg_a, &vec![0x11_u8; half_shard], 1);
    sharded.put_segment(&path, seg_b, &vec![0x22_u8; half_shard], 1);
    for _ in 0..100 {
        assert!(sharded.get_segment(&path, seg_b).is_some());
        assert!(sharded.get_segment(&path, seg_a).is_some());
    }
    sharded.put_segment(&path, seg_c, &vec![0x33_u8; half_shard], 1);
    assert!(
        sharded.peek_segment(&path, seg_c).is_some(),
        "new segment must be admitted into full shard despite 100-hit hot keys"
    );
    assert!(
        sharded.peek_segment(&path, seg_a).is_some(),
        "MRU segment must survive per-shard LRU eviction"
    );
    assert!(
        sharded.peek_segment(&path, seg_b).is_none(),
        "LRU segment must be evicted synchronously from full shard"
    );
    assert_eq!(sharded.total_bytes(), 64 * 1024);
}

/// Sums `used_bytes` across every shard of `cache` under each shard lock.
fn sum_shard_bytes(cache: &RangeCache) -> usize {
    cache
        .shards
        .iter()
        .map(|s| s.lock().expect("shard lock").used_bytes)
        .sum()
}

/// Inserts 12 oversized segments across distinct shards to verify cross-shard
/// eviction bounds global bytes and borrower-held charges survive clear.
fn assert_cross_shard_eviction_and_borrower_retention(
    cache: &RangeCache,
    oracle: &crate::resources::OracleResources,
    path: &Path,
    limit: usize,
    idle: usize,
) {
    use std::collections::HashSet;

    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let path_arc: Arc<str> = Arc::from(path.as_ref());
    let mut distinct_shard_segs = Vec::new();
    let mut seen_shards = HashSet::new();
    for seg_id in 0..1_024_u32 {
        let shard = cache.shard_index(&path_arc, &Span::Segment(seg_id));
        if seen_shards.insert(shard) {
            distinct_shard_segs.push(seg_id);
            if distinct_shard_segs.len() == 12 {
                break;
            }
        }
    }
    assert_eq!(
        distinct_shard_segs.len(),
        12,
        "must find 12 segments routing to distinct shards"
    );

    let oversized_len = 512 * 1024;
    for (i, &seg_id) in distinct_shard_segs.iter().enumerate() {
        let fill = u8::try_from(i + 1).expect("u8");
        cache.put_segment(path, seg_id, &vec![fill; oversized_len], 1);
        assert!(cache.peek_segment(path, seg_id).is_some());
        assert!(cache.total_bytes() <= limit);
        assert_eq!(sum_shard_bytes(cache), cache.total_bytes());
        assert_eq!(used(), idle + cache.total_bytes());
    }
    assert!(cache.entry_count() < distinct_shard_segs.len());
    assert_eq!(cache.total_bytes(), limit);

    let last_seg = *distinct_shard_segs.last().expect("non-empty");
    let held = cache
        .get_segment(path, last_seg)
        .expect("last inserted segment must be resident");
    cache.clear();
    assert_eq!(cache.total_bytes(), 0);
    assert_eq!(cache.entry_count(), 0);
    assert_eq!(sum_shard_bytes(cache), 0);
    assert_eq!(
        used(),
        idle + oversized_len,
        "held borrower must keep its reservation charged after clear"
    );
    drop(held);
    assert_eq!(
        used(),
        idle,
        "Oracle metadata ledger must return to idle once borrower drops"
    );
}

/// Runs concurrent multi-threaded inserts and reads across all 32 shards and
/// asserts exact per-shard, global, and ledger byte invariants.
fn assert_multi_shard_concurrent_inserts_and_reads(
    cache: &Arc<RangeCache>,
    oracle: &crate::resources::OracleResources,
    path: &Path,
    limit: usize,
    idle: usize,
) {
    use std::sync::Barrier;

    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let n_threads = 8usize;
    let barrier = Arc::new(Barrier::new(n_threads));
    let mut handles = Vec::with_capacity(n_threads);
    for tid in 0..n_threads {
        let cache = Arc::clone(cache);
        let bar = Arc::clone(&barrier);
        let worker_path = path.clone();
        handles.push(std::thread::spawn(move || {
            bar.wait();
            for iter in 0..24_u32 {
                let seg_id = u32::try_from(tid * 16).expect("u32") + iter;
                let fill = u8::try_from((seg_id % 251) + 1).expect("u8");
                let size = if seg_id.is_multiple_of(3) {
                    256 * 1024
                } else {
                    64 * 1024
                };
                cache.put_segment(&worker_path, seg_id, &vec![fill; size], 1);
                if let Some((bytes, align)) = cache.get_segment(&worker_path, seg_id) {
                    assert_eq!(align, 1);
                    assert_eq!(bytes.len(), size);
                    assert_eq!(bytes[0], fill);
                    assert_eq!(bytes[bytes.len() - 1], fill);
                }
                let peer_seg = iter;
                let peer_fill = u8::try_from((peer_seg % 251) + 1).expect("u8");
                let peer_size = if peer_seg.is_multiple_of(3) {
                    256 * 1024
                } else {
                    64 * 1024
                };
                if let Some((bytes, align)) = cache.peek_segment(&worker_path, peer_seg) {
                    assert_eq!(align, 1);
                    assert_eq!(bytes.len(), peer_size);
                    assert_eq!(bytes[0], peer_fill);
                    assert_eq!(bytes[bytes.len() - 1], peer_fill);
                }
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread panicked");
    }

    assert!(cache.total_bytes() <= limit);
    assert_eq!(sum_shard_bytes(cache), cache.total_bytes());
    assert_eq!(used(), idle + cache.total_bytes());

    cache.clear();
    assert_eq!(cache.total_bytes(), 0);
    assert_eq!(cache.entry_count(), 0);
    assert_eq!(sum_shard_bytes(cache), 0);
    assert_eq!(
        used(),
        idle,
        "Oracle metadata ledger must return to idle after clear"
    );
}

/// Proves that a 32-shard [`RangeCache`] (`4 MiB` ceiling, `128 KiB`
/// per-shard ceiling) enforces its global byte ceiling via cross-shard
/// eviction when entries exceed `shard_limit`, maintains exact per-shard
/// and global byte accounting under concurrent multi-threaded inserts and
/// reads, and returns `OracleMetadataResources` to idle after borrowers
/// drop and `clear()` runs.
///
/// # Panics
///
/// Panics if cross-shard eviction fails to bound global bytes, per-shard
/// byte sums diverge from `total_bytes`, payloads corrupt under
/// concurrency, or metadata ledger charges leak after clear and drop.
#[test]
fn range_cache_multi_shard_cross_shard_eviction_concurrency_and_ledger_accounting() {
    let oracle = crate::resources::OracleResources::for_test();
    let idle = oracle
        .snapshot()
        .expect("snapshot")
        .oracle_memory_used_bytes;
    let limit = 4 * 1024 * 1024;
    let cache = Arc::new(RangeCache::new(limit, oracle.metadata()));
    let path = Path::from("tenant/spans/multi-shard.vortex");

    assert_cross_shard_eviction_and_borrower_retention(&cache, &oracle, &path, limit, idle);
    assert_multi_shard_concurrent_inserts_and_reads(&cache, &oracle, &path, limit, idle);
}

#[test]
fn decoded_onpair_cache_hit_lru_eviction_concurrency_and_nullable_parity() {
    onpair_scenarios::decoded_onpair_cache_hit_lru_eviction_concurrency_and_nullable_parity();
}

#[test]
fn decoded_onpair_cache_distinguishes_bitpacked_patch_offsets() {
    onpair_scenarios::decoded_onpair_cache_distinguishes_bitpacked_patch_offsets();
}

#[test]
fn decoded_onpair_cache_content_hit_across_allocations_and_skips_uncompressed_lengths() {
    onpair_scenarios::decoded_onpair_cache_content_hit_across_allocations_and_skips_uncompressed_lengths();
}

#[test]
fn decoded_onpair_cache_distinguishes_bitpacked_u16_vs_u32_identical_bytes() {
    onpair_scenarios::decoded_onpair_cache_distinguishes_bitpacked_u16_vs_u32_identical_bytes();
}

#[test]
fn range_cache_preserves_storage_origin_across_slices_staging_and_coalesced_copies() {
    onpair_scenarios::range_cache_preserves_storage_origin_across_slices_staging_and_coalesced_copies();
}

#[test]
fn decoded_onpair_cache_storage_origin_keying_and_content_fallback() {
    onpair_scenarios::decoded_onpair_cache_storage_origin_keying_and_content_fallback();
}

#[test]
fn decoded_onpair_cache_varbinview_hit_miss_accounting_and_lru_eviction() {
    onpair_scenarios::decoded_onpair_cache_varbinview_hit_miss_accounting_and_lru_eviction();
}

#[test]
fn decoded_onpair_cache_repr_origin_dtype_lengths_and_tenant_isolation() {
    onpair_scenarios::decoded_onpair_cache_repr_origin_dtype_lengths_and_tenant_isolation();
}

#[test]
fn measure_varbinview_retained_bytes_accounts_for_spare_capacity_slices_and_shared_buffers() {
    onpair_scenarios::measure_varbinview_retained_bytes_accounts_for_spare_capacity_slices_and_shared_buffers();
}

#[test]
fn stable_segment_identity_caches_decoded_dict_and_populates_flat_dict() {
    onpair_scenarios::stable_segment_identity_caches_decoded_dict_and_populates_flat_dict();
}

#[test]
fn flat_dict_schema_matrix_invariants_and_zero_copy() {
    flat_dict_and_adoption::flat_dict_schema_matrix_invariants_and_zero_copy();
}

#[test]
fn segment_cache_adoption_copy_budget() {
    flat_dict_and_adoption::segment_cache_adoption_copy_budget();
}

#[test]
fn g4_range_cache_aligned_adoption_and_copy_budget() {
    flat_dict_and_adoption::g4_range_cache_aligned_adoption_and_copy_budget();
}

/// Builds a sealed Vortex payload whose data segments are >= 256 bytes for
/// zero-copy local cold-read tests.
fn sealed_vortex_fixture_bytes() -> Vec<u8> {
    use arrow::array::Int64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let values: Vec<i64> = (0..4_096_i64)
        .map(|i| i.wrapping_mul(2_654_435_761) ^ (i << 13))
        .collect();
    let batch = RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(values))])
        .expect("fixture batch");
    crate::vortex::tests::write_sealed(&batch, &[], wyrd_spec::DataTenantId::new_v7())
}

/// Verifies (a) a real cold Vortex scan over `LocalFileSystem` (`LimitStore`)
/// via `StaleMarkingReads` + `ObjectStoreReadAt` + `CachedSegments` disables
/// coalescing and admits segments zero-copy (`aligned_copy_count() == 0`) with
/// exact ledger return on clear, and (b) a uniquely owned large-prefix `Bytes`
/// suffix slice cannot adopt with an uncharged prefix.
#[tokio::test]
async fn local_cold_vortex_read_admits_zero_copy_and_large_prefix_bytes_never_pins_prefix() {
    use futures_util::TryStreamExt as _;
    use object_store::ObjectStoreExt as _;
    use object_store::{limit::LimitStore, local::LocalFileSystem};
    use vortex::file::OpenOptionsSessionExt as _;
    use vortex::io::VortexReadAt as _;
    use vortex::io::session::RuntimeSessionExt as _;

    let oracle = crate::resources::OracleResources::for_test();
    let used = || oracle.snapshot().expect("snap").oracle_memory_used_bytes;
    let idle = used();
    let cache = Arc::new(RangeCache::new(4 << 20, oracle.metadata()));
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(LimitStore::new(
        LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
        32,
    ));
    let path = Path::from("tenant/local_cold_zero_copy.vortex");
    let raw = sealed_vortex_fixture_bytes();
    let size = u64::try_from(raw.len()).expect("len fits u64");
    store
        .put(&path, Bytes::from(raw).into())
        .await
        .expect("put");

    let session = crate::vortex::bifrost_process_session();
    let opened = session
        .open_options()
        .include_metadata()
        .with_file_size(size)
        .open_object_store(&store, path.clone())
        .await
        .expect("open footer");
    let reads = Arc::new(crate::oracle::vortex_scan::StaleMarkingReads::for_store(
        Arc::clone(&store),
        &path,
        session.handle(),
        Some(Arc::clone(&cache)),
        true,
        None,
    ));
    assert!(reads.coalesce_config().is_none());
    let mut opts = session
        .open_options()
        .with_file_size(size)
        .with_footer(opened.footer().clone())
        .with_segment_cache(crate::oracle::vortex_scan::cached_segments_for_test(
            Arc::clone(&cache),
            &path,
        ));
    if let Some(meta) = opened.loaded_metadata() {
        opts = opts.with_metadata(meta.clone());
    }
    let batches: Vec<_> = opts
        .open_read(reads)
        .await
        .expect("open")
        .scan()
        .expect("scan")
        .into_array_stream()
        .expect("stream")
        .try_collect()
        .await
        .expect("collect");
    drop(batches);
    assert!(cache.total_bytes() > 0);
    assert_eq!(cache.aligned_copy_count(), 0);
    cache.clear();
    assert_eq!(used(), idle);
}

/// Returns the `range` slice of a native `len`-byte buffer of `fill`,
/// allocated with capacity `len.next_multiple_of(1_024)` at `alignment`,
/// after its parent handle drops, so the slice uniquely owns the allocation.
fn owned_slice(
    fill: u8,
    len: usize,
    range: std::ops::Range<usize>,
    alignment: vortex::buffer::Alignment,
) -> ByteBuffer {
    let mut buffer = vortex::buffer::ByteBufferMut::with_capacity_aligned(
        len.next_multiple_of(1_024),
        alignment,
    );
    buffer.push_n(fill, len);
    buffer.freeze().slice_with_alignment(range, alignment)
}

/// Verifies uniquely owned end-of-allocation suffixes (`capacity() <= 2 * len`)
/// never pin an uncharged prefix for either `Bytes` or native Vortex
/// `ByteBuffer` backings (including through `prepare_segment_read`).
#[test]
fn end_of_allocation_suffix_never_pins_uncharged_prefix() {
    let oracle = crate::resources::OracleResources::for_test();
    let used = || oracle.snapshot().expect("snap").oracle_memory_used_bytes;
    let idle = used();
    let cache = RangeCache::new(4 << 20, oracle.metadata());
    let key: Arc<str> = Arc::from("tenant/suffix_accounting.vortex");

    let big = Bytes::from(vec![0xAB_u8; 64 * 1024]);
    let off = (62 * 1024) + big[62 * 1024..].as_ptr().align_offset(64);
    let end = (off + 2 * 1024).min(big.len());
    let suffix = big.slice(off..end);
    let suffix_ptr = suffix.as_ptr();
    drop(big);
    let suffix_buf = ByteBuffer::from_bytes_aligned(suffix, vortex::buffer::Alignment::new(64));
    cache.put_segment_buffer_arc(&key, 999, suffix_buf);
    assert_eq!(cache.aligned_copy_count(), 1);
    let (hit, _, _) = cache.get_segment_arc(&key, 999).expect("bytes suffix");
    assert_ne!(hit.as_ptr(), suffix_ptr);
    assert!(cache.total_bytes() < 4 * 1024);
    drop(hit);

    let align_64 = vortex::buffer::Alignment::new(64);
    let native_suffix = owned_slice(0xCD, 64 * 1024, 62 * 1024..64 * 1024, align_64);
    let native_ptr = native_suffix.as_ptr();
    cache.put_segment_buffer_arc(&key, 1000, native_suffix);
    let (hit2, _, _) = cache.get_segment_arc(&key, 1000).expect("native suffix");
    assert_ne!(hit2.as_ptr(), native_ptr);
    assert!(cache.total_bytes() < 8 * 1024);
    drop(hit2);

    let staged_suffix = owned_slice(0xEF, 64 * 1024, 62 * 1024..64 * 1024, align_64);
    let staged_ptr = staged_suffix.as_ptr();
    let prepared = cache.prepare_segment_read(staged_suffix);
    assert_ne!(prepared.as_ptr(), staged_ptr);
    drop(prepared);

    // Small-prefix + trailing-slack moving-shrink bound (offset <= max_offset
    // plus <= (align - 1) realignment shift at align 256): charge covers >= 2,751
    // bytes on both native adoption paths.
    let align_256 = vortex::buffer::Alignment::new(256);
    let small_put_slice = owned_slice(0x42, 2_304, 256..2_304, align_256);
    let before_put = used();
    cache.put_segment_buffer_arc(&key, 1001, small_put_slice);
    assert_eq!(cache.aligned_copy_count(), 1);
    assert!(used() - before_put >= 2_751);

    let small_stage_slice = owned_slice(0x43, 2_304, 256..2_304, align_256);
    let before_stage = used();
    let prepared_small = cache.prepare_segment_read(small_stage_slice);
    assert!(used() - before_stage >= 2_751);
    drop(prepared_small);

    cache.clear();
    assert_eq!(used(), idle);
}

/// Proves exact segment reads with bounded slack keep their allocation on
/// both adoption paths, are charged their full retained capacity plus the
/// hidden-prefix bound, and settle to `0 B` when the cache retires.
///
/// # Panics
///
/// Panics if a bounded read is reallocated or copied, its charge differs
/// from the retained bound, or any charge survives retirement.
#[test]
fn bounded_slack_reads_keep_allocation_and_charge_retained_capacity() {
    use vortex::buffer::{Alignment, BufferMut};

    let oracle = crate::resources::OracleResources::for_test();
    let used = || oracle.snapshot().expect("snap").oracle_memory_used_bytes;
    let idle = used();
    let cache = RangeCache::new(4 << 20, oracle.metadata());
    let path: Arc<str> = Arc::from("tenant/spans/bounded.vortex");
    // Vortex's hidden-prefix bound at 64-byte alignment: 256 + 2 * 63.
    let prefix_bound = 382;

    // Reserve 256 spare bytes past the payload, as object-store reads do.
    let mut staged = BufferMut::<u8>::with_capacity_aligned(4_096 + 256, Alignment::new(64));
    staged.extend_from_slice(&[0x5A_u8; 4_096]);
    let staged_cap = staged.capacity();
    let staged = staged.freeze();
    let staged_ptr = staged.as_ptr();
    let held = cache.prepare_segment_read(staged);
    assert_eq!(held.as_ptr(), staged_ptr, "staging must not reallocate");
    assert_eq!(used() - idle, staged_cap + prefix_bound);
    cache.put_segment_buffer_arc(&path, 1, held.clone());

    let mut unique = BufferMut::<u8>::with_capacity_aligned(8_192, Alignment::new(64));
    unique.extend_from_slice(&[0xA5_u8; 8_192]);
    let unique_cap = unique.capacity();
    let unique = unique.freeze();
    let unique_ptr = unique.as_ptr();
    cache.put_segment_buffer_arc(&path, 2, unique);
    let (hit, _, _) = cache.get_segment_arc(&path, 2).expect("adopted");
    assert_eq!(hit.as_ptr(), unique_ptr, "adoption must not reallocate");
    assert!(hit.iter().all(|byte| *byte == 0xA5));
    assert_eq!(cache.aligned_copy_count(), 0);
    let expected = staged_cap + unique_cap + 2 * prefix_bound;
    assert_eq!(cache.total_bytes(), expected);
    assert_eq!(used() - idle, expected, "one charge per retained backing");

    cache.retire();
    assert_eq!(cache.total_bytes(), 0);
    drop((held, hit));
    assert_eq!(used(), idle, "retirement settles to 0 B");
}

/// Proves backings whose slack exceeds the retention policy are compacted
/// on both adoption paths, are charged only their compacted capacity, and
/// settle to `0 B` when the cache drops.
///
/// # Panics
///
/// Panics if excess slack is retained or charged, the payload changes, or
/// any charge survives the cache drop.
#[test]
fn excess_slack_backings_compact_and_release_charge() {
    use vortex::buffer::{Alignment, BufferMut};

    let oracle = crate::resources::OracleResources::for_test();
    let used = || oracle.snapshot().expect("snap").oracle_memory_used_bytes;
    let idle = used();
    let cache = RangeCache::new(4 << 20, oracle.metadata());
    let path: Arc<str> = Arc::from("tenant/spans/excess.vortex");
    let len = 160 * 1024;
    // Compacted capacity keeps <= 256 alignment/default padding bytes (whether
    // shrunk in place or copied via `copy_from_aligned`), plus the 382-byte
    // hidden-prefix bound at 64-byte alignment.
    let compacted_bound = len + 256 + 382;
    let excess = || {
        let mut buf = BufferMut::<u8>::with_capacity_aligned(256 * 1024, Alignment::new(64));
        buf.extend_from_slice(&vec![0x3C_u8; len]);
        assert!(!RangeCache::retains_slack(len, buf.capacity() - len));
        buf.freeze()
    };

    let held = cache.prepare_segment_read(excess());
    let staged_charge = used() - idle;
    assert!(
        staged_charge >= len && staged_charge <= compacted_bound,
        "staged {staged_charge}"
    );
    assert_eq!(held.as_slice(), vec![0x3C_u8; len].as_slice());

    cache.put_segment_buffer_arc(&path, 1, excess());
    let cached = cache.total_bytes();
    assert!(
        cached >= len && cached <= compacted_bound,
        "cached {cached}"
    );
    let (hit, _, _) = cache
        .get_segment_arc(&path, 1)
        .expect("compacted entry admitted");
    assert_eq!(&hit[..], vec![0x3C_u8; len].as_slice());
    drop(hit);
    assert_eq!(
        cache.aligned_copy_count(),
        0,
        "compaction is not a cache copy"
    );
    assert_eq!(used() - idle, staged_charge + cached);

    drop(cache);
    drop(held);
    assert_eq!(used(), idle, "cache drop settles to 0 B");
}
