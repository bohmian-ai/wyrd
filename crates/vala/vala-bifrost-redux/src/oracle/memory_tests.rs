//! Unit tests for Oracle memory reservations, region depot, and phase grants.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use arrow::array::{Int64Array, RecordBatch};
use arrow::datatypes::{DataType, Field, Schema};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{
    GreedyMemoryPool, MemoryLimit, MemoryPool, MemoryReservation,
};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use futures_util::StreamExt as _;

use super::{
    MAX_OWNER_REGION_BYTES, MergePhaseGrant, OwnerRegionShare, PooledBytes, PooledVec, REGION_MIN,
    RegionDepot, RetainedBatchStream, RetainedBatches, TrackedReservation,
    UNKNOWN_POOL_FALLBACK_GRANT_BYTES, count_reservation_work, estimate_flat_tag_table_bytes,
};

/// Worker and scatter credits stay distinct from the directory holding them.
#[test]
fn ingest_directory_growth() {
    for (workers, entries) in [(2, 6), (4, 9)] {
        let old = workers * 2;
        let slot = size_of::<TrackedReservation>();
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(workers * slot - 1));
        assert!(matches!(
            super::IngestReservationPool::with_capacity(&tight, workers),
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(tight.reserved(), 0);
        let peak = (old + old * 2) * slot + old + 1;
        for limit in [peak - 1, peak] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
            let mut ingest =
                super::IngestReservationPool::with_capacity(&pool, workers).expect("worker slots");
            for index in 0..entries {
                let mut charge = TrackedReservation::new("payload", &pool);
                charge.sync_exact(1).expect("payload");
                if index < workers {
                    ingest.push_worker(charge);
                    continue;
                }
                let result = ingest.push_reservation(charge);
                if index == old && limit < peak {
                    assert!(matches!(
                        result,
                        Err(DataFusionError::ResourcesExhausted(_))
                    ));
                    assert_eq!(ingest.capacity(), old);
                    assert_eq!(pool.reserved(), old * slot + old);
                    break;
                }
                result.expect("admitted slot");
            }
            let slots = if limit == peak { old * 2 } else { old };
            assert_eq!(ingest.capacity(), slots);
            ingest.shrink_to(1);
            assert_eq!(pool.reserved(), slots * slot + 1);
            ingest.release(usize::MAX);
            assert_eq!(pool.reserved(), slots * slot);
            drop(ingest);
            assert_eq!(pool.reserved(), 0);
        }
    }
}

/// Verifies basic `take`/`put` pointer reuse, global oldest-first LRU eviction
/// under a 24 KiB cap, and oversized-return rejection without evicting parked
/// entries.
///
/// # Panics
///
/// Panics if pointer reuse, parked byte totals, or eviction counts differ.
fn assert_depot_basic_reuse_and_lru_eviction() {
    let depot = RegionDepot::with_max_bytes(24 * 1024);

    // 1. First take allocates (miss), put parks, second take reuses exact pointer.
    let mut first = depot.take(8 * 1024);
    assert_eq!(first.capacity(), 8 * 1024);
    assert_eq!(depot.allocs(), 1);
    assert_eq!(depot.takes(), 0);
    first.extend_from_slice(&[0xAB; 64]);
    let first_ptr = first.as_ptr();
    depot.put(first);
    assert_eq!(depot.parked_bytes(), 8 * 1024);

    let second = depot.take(8 * 1024);
    assert_eq!(second.len(), 0, "reused buffer must have length cleared");
    assert_eq!(
        second.as_ptr(),
        first_ptr,
        "second identical take after put must reuse the exact resident pointer"
    );
    assert_eq!(depot.takes(), 1);
    assert_eq!(depot.allocs(), 1);
    assert_eq!(depot.parked_bytes(), 0);
    depot.put(second);

    // 2. Global oldest-first LRU eviction across size classes under 24 KiB cap.
    // Currently parked: [8 KiB @ t=2].
    // Park 4 KiB (@ t=3) -> total 12 KiB.
    let b4 = Vec::<u8>::with_capacity(REGION_MIN);
    let b4_ptr = b4.as_ptr();
    depot.put(b4);
    assert_eq!(depot.parked_bytes(), 12 * 1024);

    // Park 16 KiB (@ t=4) -> 12 + 16 = 28 KiB > 24 KiB cap:
    // must evict the oldest buffer (8 KiB @ t=2), leaving 4 KiB + 16 KiB = 20 KiB.
    let b16 = depot.take(16 * 1024);
    let b16_ptr = b16.as_ptr();
    depot.put(b16);
    assert!(
        depot.parked_bytes() <= depot.max_bytes(),
        "parked_bytes must never exceed depot cap"
    );
    assert_eq!(depot.parked_bytes(), 20 * 1024);
    assert_eq!(depot.evictions(), 1);

    // Verify the newer 4 KiB and 16 KiB buffers survived while the oldest 8 KiB was evicted.
    let reused_4 = depot.take(REGION_MIN);
    assert_eq!(reused_4.as_ptr(), b4_ptr, "newer 4 KiB buffer must survive");
    let reused_16 = depot.take(16 * 1024);
    assert_eq!(
        reused_16.as_ptr(),
        b16_ptr,
        "newly parked 16 KiB buffer must survive"
    );
    assert_eq!(depot.parked_bytes(), 0);

    // Returning a buffer larger than max_bytes drops it without evicting parked entries,
    // counting the refused park as an eviction.
    depot.put(reused_4);
    let oversized = depot.take(32 * 1024);
    assert_eq!(oversized.capacity(), 32 * 1024);
    let evictions_before = depot.evictions();
    depot.put(oversized);
    assert_eq!(depot.parked_bytes(), REGION_MIN);
    assert_eq!(depot.evictions(), evictions_before + 1);
    depot.put(reused_16);
}

/// Verifies RAII [`PooledBytes`] and [`PooledVec`] charge reservations while
/// live and settle `pool.reserved()` to zero on drop and OOM.
///
/// # Panics
///
/// Panics if reservations do not match capacity, OOM is not rejected, or
/// pointer reuse fails.
fn assert_pooled_raii_reservations_and_oom() {
    let pool_depot = RegionDepot::with_max_bytes(24 * 1024);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024));
    {
        let mut guarded = PooledBytes::try_take(&pool_depot, 8 * 1024, "test_pooled_bytes", &pool)
            .expect("8 KiB lease fits in 16 KiB pool");
        assert_eq!(guarded.reserved_bytes(), 8 * 1024);
        assert_eq!(pool.reserved(), 8 * 1024);
        guarded
            .try_extend_from_slice(&[1, 2, 3, 4])
            .expect("write within capacity succeeds");
        assert_eq!(&*guarded, &[1, 2, 3, 4]);
    }
    assert_eq!(
        pool.reserved(),
        0,
        "dropping PooledBytes must release TrackedReservation to 0"
    );

    // OOM on PooledBytes::try_take must fail with ResourcesExhausted and leave pool at 0.
    let err = PooledBytes::try_take(&pool_depot, 32 * 1024, "test_oom_bytes", &pool)
        .err()
        .expect("32 KiB lease must fail against 16 KiB pool");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(pool.reserved(), 0, "OOM must leave pool.reserved() == 0");

    // Typed PooledVec<u64> charges exact capacity and reuses resident buffer on next lease.
    let vec_ptr = {
        let v = PooledVec::<u64>::try_take(&pool_depot, 512, "test_pooled_vec", &pool)
            .expect("4 KiB u64 vec fits in 16 KiB pool");
        assert_eq!(v.capacity(), 512);
        assert_eq!(v.reserved_bytes(), 4 * 1024);
        assert_eq!(pool.reserved(), 4 * 1024);
        v.as_ptr()
    };
    assert_eq!(
        pool.reserved(),
        0,
        "dropping PooledVec must release TrackedReservation to 0"
    );
    {
        let v2 = PooledVec::<u64>::try_take(&pool_depot, 512, "test_pooled_vec_reuse", &pool)
            .expect("second 4 KiB u64 vec fits");
        assert_eq!(
            v2.as_ptr(),
            vec_ptr,
            "second PooledVec lease must reuse parked resident allocation"
        );
        assert_eq!(pool.reserved(), 4 * 1024);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Verifies floor-class parking for non-power-of-two buffers and simultaneous
/// old + new overlap admission during replacement growth.
///
/// # Panics
///
/// Panics if bounded leases exceed the tight pool or replacement growth
/// misaccounts overlap bytes.
fn assert_depot_floor_class_and_replacement_overlap() {
    let exact_depot = RegionDepot::with_max_bytes(64 * 1024);
    let non_pow2 = Vec::<u8>::with_capacity(6 * 1024);
    exact_depot.put(non_pow2);
    assert_eq!(
        exact_depot.parked_bytes(),
        6 * 1024,
        "non-power-of-two byte buffer >= REGION_MIN parks in its floor class"
    );
    let tight_4k_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(REGION_MIN));
    {
        let leased = PooledBytes::try_take(&exact_depot, REGION_MIN, "exact_4k", &tight_4k_pool)
            .expect("exact 4 KiB lease must fit in 4 KiB pool");
        assert_eq!(leased.capacity(), REGION_MIN);
        assert_eq!(tight_4k_pool.reserved(), REGION_MIN);
    }
    assert_eq!(tight_4k_pool.reserved(), 0);

    let no_overlap_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024));
    {
        let mut pb =
            PooledBytes::try_take(&exact_depot, REGION_MIN, "overlap_oom", &no_overlap_pool)
                .expect("initial 4 KiB fits in 8 KiB pool");
        pb.try_extend_from_slice(&[0x11; REGION_MIN])
            .expect("fill 4 KiB");
        let err = pb
            .try_extend_from_slice(&[0x22])
            .expect_err("4 KiB + 8 KiB overlap (12 KiB) must fail in 8 KiB pool");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(no_overlap_pool.reserved(), REGION_MIN);
    }
    assert_eq!(no_overlap_pool.reserved(), 0);

    let overlap_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(12 * 1024));
    {
        let mut pb = PooledBytes::try_take(&exact_depot, REGION_MIN, "overlap_ok", &overlap_pool)
            .expect("initial 4 KiB fits in 12 KiB pool");
        pb.try_extend_from_slice(&[0x11; REGION_MIN])
            .expect("fill 4 KiB");
        pb.try_extend_from_slice(&[0x22])
            .expect("4 KiB + 8 KiB overlap fits in 12 KiB pool");
        assert_eq!(pb.capacity(), 8 * 1024);
        assert_eq!(
            overlap_pool.reserved(),
            8 * 1024,
            "reservation must reconcile down to new_cap after old buffer is parked"
        );
    }
    assert_eq!(overlap_pool.reserved(), 0);
}

/// Verifies [`RegionDepot`] reuses the exact resident backing allocation
/// across `take`/`put` cycles, enforces oldest-first global LRU eviction
/// across size classes within its byte cap, drops oversized returns without
/// evicting resident buffers, and settles [`TrackedReservation`] to zero on
/// drop and OOM through [`PooledBytes`] and [`PooledVec`].
#[test]
fn region_depot_reuses_resident_buffers_and_respects_budget_eviction() {
    assert_depot_basic_reuse_and_lru_eviction();
    assert_pooled_raii_reservations_and_oom();
    assert_depot_floor_class_and_replacement_overlap();
}

/// Verifies [`estimate_flat_tag_table_bytes`] matches
/// `FlatTagTable::<u32>::with_capacity(n).allocation_size()` across boundary
/// capacities including `0`.
#[test]
fn estimate_flat_tag_table_bytes_matches_flat_tag_table_exactly() {
    for n in [
        0, 1, 11, 12, 13, 15, 16, 24, 25, 48, 49, 96, 97, 192, 193, 1_000, 16_384, 65_536,
    ] {
        let expected = FlatTagTable::<u32>::with_capacity(n).allocation_size();
        assert_eq!(
            estimate_flat_tag_table_bytes(n),
            expected,
            "estimate_flat_tag_table_bytes({n}) must equal FlatTagTable::with_capacity({n}).allocation_size()"
        );
    }
}

/// Verifies [`TrackedReservation::sync`] admits positive deltas immediately,
/// rejects over-limit growth with `ResourcesExhausted`, reconciles shrinks
/// immediately at ownership boundaries regardless of magnitude, and settles to
/// zero on drop.
#[test]
fn tracked_reservation_admits_sub_1mib_positive_deltas_immediately() {
    let limit = 1024;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let mut res = TrackedReservation::new("sub_mib_test", &pool);

    // Initial small allocation (< 1 MiB).
    res.sync(256).expect("admit initial 256 B");
    assert_eq!(res.reserved(), 256);
    assert_eq!(pool.reserved(), 256);

    // Second small positive delta (< 1 MiB) MUST be admitted immediately.
    res.sync(256 + 512).expect("admit +512 B immediately");
    assert_eq!(res.reserved(), 768);
    assert_eq!(pool.reserved(), 768);

    // Sub-1-MiB positive delta exceeding pool limit MUST fail immediately.
    let err = res
        .sync(768 + 512)
        .expect_err("sub-1-MiB growth above limit must fail immediately");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(res.reserved(), 768);
    assert_eq!(pool.reserved(), 768);

    // Small shrink (< 1 MiB) reconciles immediately at ownership boundary.
    res.sync(512).expect("small shrink reconciles immediately");
    assert_eq!(res.reserved(), 512);
    assert_eq!(pool.reserved(), 512);

    // Equal target is a zero-work no-op.
    res.sync(512).expect("equal target no-op");
    assert_eq!(res.reserved(), 512);
    assert_eq!(pool.reserved(), 512);

    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies [`RetainedBatchStream`] keeps each yielded batch's
/// [`TrackedReservation`] live across `Some(Ok(batch))`, releases previous
/// batch bytes on the next poll, and settles to `0` on EOF or early drop.
#[tokio::test]
async fn retained_batch_stream_holds_reservation_until_next_poll_eof_or_drop() {
    let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Int64, false)]));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));

    let b1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![1_i64; 128]))],
    )
    .expect("batch 1");
    let b2 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![2_i64; 256]))],
    )
    .expect("batch 2");
    let sz1 = b1.get_array_memory_size();
    let sz2 = b2.get_array_memory_size();

    let mut r1 = TrackedReservation::new("b1", &pool);
    r1.sync_exact(sz1).expect("reserve b1");
    let mut r2 = TrackedReservation::new("b2", &pool);
    r2.sync_exact(sz2).expect("reserve b2");

    let mut stream = RetainedBatchStream::new(Arc::clone(&schema), async move {
        Ok(RetainedBatches::from_parts(vec![b1, b2], vec![r1, r2]))
    });

    // Poll 1: b1 yielded; both b1 and b2 remain reserved.
    let out1 = stream.next().await.expect("batch 1").expect("batch 1 ok");
    assert_eq!(out1.num_rows(), 128);
    assert_eq!(pool.reserved(), sz1 + sz2);

    // Poll 2: b1 released, b2 yielded and still reserved.
    let out2 = stream.next().await.expect("batch 2").expect("batch 2 ok");
    assert_eq!(out2.num_rows(), 256);
    assert_eq!(pool.reserved(), sz2);

    // Poll 3 (EOF): b2 released, pool settled to 0.
    assert!(stream.next().await.is_none());
    assert_eq!(pool.reserved(), 0);

    // Early drop after single-batch yield immediately settles to 0.
    let b3 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![3_i64; 64]))],
    )
    .expect("batch 3");
    let sz3 = b3.get_array_memory_size();
    let mut r3 = TrackedReservation::new("b3", &pool);
    r3.sync_exact(sz3).expect("reserve b3");

    let mut single_stream =
        RetainedBatchStream::from_single(Arc::clone(&schema), async move { Ok((b3, r3)) });
    let out3 = single_stream
        .next()
        .await
        .expect("batch 3")
        .expect("batch 3 ok");
    assert_eq!(out3.num_rows(), 64);
    assert_eq!(pool.reserved(), sz3);
    drop(single_stream);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies same-alignment cross-type and cross-size pointer reuse plus
/// alignment isolation between align-8 and align-16 buckets.
///
/// # Panics
///
/// Panics if compatible storage is not reused or incompatible alignment is
/// shared.
fn assert_depot_cross_type_and_alignment_reuse() {
    let depot = RegionDepot::with_max_bytes(256 * 1024);

    // 1. Cross-type reuse for same (align=8, size=8): u64 -> i64.
    let v_u64 = depot.take_vec::<u64>(1_024); // 8 KiB
    assert_eq!(v_u64.capacity() * size_of::<u64>(), 8 * 1024);
    let u64_ptr = v_u64.as_ptr() as usize;
    let allocs_after_u64 = depot.allocs();
    depot.put_vec(v_u64);

    let v_i64 = depot.take_vec::<i64>(1_024);
    assert_eq!(
        v_i64.as_ptr() as usize,
        u64_ptr,
        "i64 must reuse parked u64 backing pointer with zero allocation"
    );
    assert_eq!(depot.allocs(), allocs_after_u64);
    depot.put_vec(v_i64);

    // 2. Cross-size reuse with matching alignment: [u128; 3] (48 B, align 16)
    //    -> u128 (16 B, align 16), and alignment isolation (align-16 never
    //    handed to align-8 u64).
    let v_wide = depot.take_vec::<[u128; 3]>(1_024); // 48 KiB
    let wide_ptr = v_wide.as_ptr() as usize;
    let wide_bytes = v_wide.capacity() * size_of::<[u128; 3]>();
    assert_eq!(wide_bytes, 48 * 1024);
    depot.put_vec(v_wide);

    // Requesting 48 KiB of u64 (align 8) must NOT steal the align-16 slab.
    let v_align8 = depot.take_vec::<u64>(6 * 1024);
    assert_ne!(
        v_align8.as_ptr() as usize,
        wide_ptr,
        "align-8 request must never reuse align-16 storage"
    );
    drop(v_align8);

    // Requesting 48 KiB of u128 (align 16) MUST reuse the parked [u128; 3] slab.
    let allocs_before_u128 = depot.allocs();
    let v_u128 = depot.take_vec::<u128>(3 * 1024);
    assert_eq!(
        v_u128.as_ptr() as usize,
        wide_ptr,
        "u128 must reuse compatible align-16 [u128; 3] backing pointer"
    );
    assert_eq!(depot.allocs(), allocs_before_u128);
    drop(v_u128);
}

/// Verifies nearby-class covering reuse, `c + 1` search cutoff, and fallback
/// `typed_buckets` recovery for non-carrier element sizes, returning the depot
/// with its parked 12 KiB slab for fit-before-recharge testing.
///
/// # Panics
///
/// Panics if nearby-class boundaries or `typed_buckets` recovery fail.
fn assert_depot_nearby_class_and_typed_fallback() -> RegionDepot {
    let fit_depot = RegionDepot::with_max_bytes(256 * 1024);
    // Park a 12 KiB u8 slab (class 1 = 8 KiB..16 KiB - 1).
    let b12 = fit_depot.take(12 * 1024);
    assert_eq!(b12.capacity(), 12 * 1024);
    let b12_ptr = b12.as_ptr() as usize;
    fit_depot.put(b12);

    // 4 KiB ask (class 0 -> searches 0..=1): 12 KiB is in class 1 and <= 4x -> MUST cover.
    let allocs_before_cover = fit_depot.allocs();
    let cover_4k = fit_depot.take(4 * 1024);
    assert_eq!(
        cover_4k.as_ptr() as usize,
        b12_ptr,
        "4 KiB ask must reuse 12 KiB covering region in class c + 1"
    );
    assert_eq!(fit_depot.allocs(), allocs_before_cover);
    fit_depot.put(cover_4k);

    // Park a 16 KiB byte slab (class 2) and ask for 4 KiB:
    // - byte-region covering-fit (`c - 1..=c + 1`, `<= 4x`) refuses class 2
    //   for `take(4 KiB)` and leaves the 16 KiB slab parked;
    // - typed unbounded checkout (`take_vec`, `max_bytes = usize::MAX`) searches
    //   through the final compatible class while `take_vec_bounded` refuses oversized.
    let cap_depot = RegionDepot::with_max_bytes(256 * 1024);
    let b16 = cap_depot.take(16 * 1024);
    let b16_ptr = b16.as_ptr() as usize;
    cap_depot.put(b16);
    let fresh_4k = cap_depot.take(4 * 1024);
    assert_ne!(
        fresh_4k.as_ptr() as usize,
        b16_ptr,
        "4 KiB byte ask must not steal parked 16 KiB slab in class c + 2"
    );
    assert_eq!(fresh_4k.capacity(), 4 * 1024);
    let reused_16k = cap_depot.take(16 * 1024);
    assert_eq!(reused_16k.as_ptr() as usize, b16_ptr);

    let vec_depot = RegionDepot::with_max_bytes(512 * 1024);
    let v256 = Vec::<u64>::with_capacity(256 * 1024 / size_of::<u64>());
    let v256_ptr = v256.as_ptr() as usize;
    vec_depot.put_vec(v256);
    let bounded_32k = vec_depot.take_vec_bounded::<u64>(4_096, 32 * 1024);
    assert_ne!(bounded_32k.as_ptr() as usize, v256_ptr);
    let unbounded_32k = vec_depot.take_vec::<u64>(4_096);
    assert_eq!(
        unbounded_32k.as_ptr() as usize,
        v256_ptr,
        "unbounded typed checkout must reuse preserved 256 KiB slab beyond 4x"
    );

    // Repeat the 32 KiB -> 256 KiB reuse test for typed `u8`:
    // bounded typed and raw-byte checkouts preserve the 256 KiB slab, while
    // unbounded `take_vec::<u8>` reuses it across classes beyond 4x.
    let u8_256 = Vec::<u8>::with_capacity(256 * 1024);
    let u8_256_ptr = u8_256.as_ptr() as usize;
    vec_depot.put_vec(u8_256);
    let bounded_u8_32k = vec_depot.take_vec_bounded::<u8>(32 * 1024, 32 * 1024);
    assert_ne!(bounded_u8_32k.as_ptr() as usize, u8_256_ptr);
    let raw_u8_32k = vec_depot.take(32 * 1024);
    assert_ne!(
        raw_u8_32k.as_ptr() as usize,
        u8_256_ptr,
        "raw-byte checkout must keep the 4x covering ceiling and leave 256 KiB parked"
    );
    let unbounded_u8_32k = vec_depot.take_vec::<u8>(32 * 1024);
    assert_eq!(
        unbounded_u8_32k.as_ptr() as usize,
        u8_256_ptr,
        "unbounded typed u8 checkout must reuse preserved 256 KiB slab beyond 4x"
    );

    // 4. Fallback `typed_buckets` recovery for unsupported carrier sizes
    //    (e.g. `[u64; 5]`, 40 bytes, align 8): park and recover exact pointer.
    let fb_depot = RegionDepot::with_max_bytes(256 * 1024);
    let fb1 = fb_depot.take_vec::<[u64; 5]>(128); // 5,120 B -> page-rounded 8 KiB
    let fb1_ptr = fb1.as_ptr() as usize;
    let fb_allocs = fb_depot.allocs();
    fb_depot.put_vec(fb1);
    assert!(fb_depot.parked_bytes() >= 5_120);
    let fb2 = fb_depot.take_vec::<[u64; 5]>(128);
    assert_eq!(
        fb2.as_ptr() as usize,
        fb1_ptr,
        "non-carrier type `[u64; 5]` must recover its parked backing from typed_buckets"
    );
    assert_eq!(fb_depot.allocs(), fb_allocs);
    drop(fb2);
    fit_depot
}

/// Verifies fit-before-recharge under a tight 4 KiB pool, live overlap OOM
/// during replacement growth, and LRU eviction across aligned buckets.
///
/// # Panics
///
/// Panics if reservation bounds or pressure eviction limits fail.
fn assert_depot_fit_before_recharge_overlap_and_lru(fit_depot: &RegionDepot) {
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
    {
        let leased = PooledVec::<u8>::try_take(fit_depot, 4 * 1024, "fit_4k", &tight_pool)
            .expect("fitted covering region must fit inside 4 KiB pool");
        assert_eq!(leased.capacity(), 4 * 1024);
        assert_eq!(leased.reserved_bytes(), 4 * 1024);
        assert_eq!(tight_pool.reserved(), 4 * 1024);
    }
    assert_eq!(tight_pool.reserved(), 0);

    let overlap_depot = RegionDepot::with_max_bytes(256 * 1024);
    let no_overlap_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024));
    {
        let mut pb = PooledBytes::try_take(&overlap_depot, REGION_MIN, "ov_oom", &no_overlap_pool)
            .expect("4 KiB initial");
        pb.try_extend_from_slice(&[0x5A; REGION_MIN])
            .expect("fill 4 KiB");
        let err = pb
            .try_extend_from_slice(&[0x5B])
            .expect_err("4 + 8 = 12 KiB live overlap must fail in 8 KiB pool");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(no_overlap_pool.reserved(), REGION_MIN);
    }
    assert_eq!(no_overlap_pool.reserved(), 0);

    let lru_depot = RegionDepot::with_max_bytes(24 * 1024);
    let a = lru_depot.take_vec::<u64>(1_024); // 8 KiB
    lru_depot.put_vec(a);
    let b = lru_depot.take_vec::<u128>(512); // 8 KiB
    lru_depot.put_vec(b);
    let c = lru_depot.take_vec::<[u64; 2]>(1_024); // 16 KiB -> forces eviction of oldest 8 KiB
    lru_depot.put_vec(c);
    assert!(lru_depot.parked_bytes() <= lru_depot.max_bytes());
    assert!(lru_depot.evictions() >= 1);
}

/// Verifies [`RegionDepot`] reuses compatible backing storage across
/// distinct key types (same `(align, size)` and larger-multiple-to-smaller
/// with matching alignment), enforces bounded checkout refusal alongside
/// unbounded cross-class reuse, respects alignment
/// isolation, evicts oldest entries under pressure, accounts for live
/// overlap on replacement growth, and transfers reservations cleanly
/// (falling back to exact allocation when a tight pool cannot cover a
/// larger parked region).
#[test]
fn region_depot_reuses_compatible_storage_across_key_types() {
    assert_depot_cross_type_and_alignment_reuse();
    let fit_depot = assert_depot_nearby_class_and_typed_fallback();
    assert_depot_fit_before_recharge_overlap_and_lru(&fit_depot);
}

/// Reported [`MemoryLimit`] mode for [`CustomLimitPool`].
#[derive(Clone, Copy, Debug)]
enum CustomLimitKind {
    /// Reports [`MemoryLimit::Unknown`].
    Unknown,
    /// Reports [`MemoryLimit::Infinite`].
    Infinite,
}

/// Test-only [`MemoryPool`] reporting a caller-chosen [`MemoryLimit`]
/// (`Unknown` or `Infinite`) while tracking exact reserved bytes and
/// optionally enforcing a hidden byte ceiling.
#[derive(Debug)]
struct CustomLimitPool {
    /// Reported [`MemoryLimit`] kind returned by [`MemoryPool::memory_limit`].
    reported_limit: CustomLimitKind,
    /// Optional internal byte cap enforced by `try_grow`.
    hidden_cap: Option<usize>,
    /// Bytes currently reserved across all consumers.
    reserved: AtomicUsize,
}

impl CustomLimitPool {
    /// Creates a test pool reporting `reported_limit` with an optional
    /// internal `hidden_cap`.
    fn shared(reported_limit: CustomLimitKind, hidden_cap: Option<usize>) -> Arc<dyn MemoryPool> {
        Arc::new(Self {
            reported_limit,
            hidden_cap,
            reserved: AtomicUsize::new(0),
        })
    }
}

impl std::fmt::Display for CustomLimitPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "CustomLimitPool(limit={:?}, reserved={})",
            self.reported_limit,
            self.reserved.load(AtomicOrdering::Relaxed)
        )
    }
}

impl MemoryPool for CustomLimitPool {
    fn name(&self) -> &'static str {
        "CustomLimitPool"
    }

    fn grow(&self, _reservation: &MemoryReservation, additional: usize) {
        self.reserved.fetch_add(additional, AtomicOrdering::AcqRel);
    }

    fn shrink(&self, _reservation: &MemoryReservation, shrink: usize) {
        self.reserved.fetch_sub(shrink, AtomicOrdering::AcqRel);
    }

    fn try_grow(
        &self,
        _reservation: &MemoryReservation,
        additional: usize,
    ) -> DataFusionResult<()> {
        let mut current = self.reserved.load(AtomicOrdering::Acquire);
        loop {
            let next = current.saturating_add(additional);
            if let Some(cap) = self.hidden_cap
                && next > cap
            {
                return Err(DataFusionError::ResourcesExhausted(format!(
                    "custom pool hidden cap {cap} exceeded by {next}"
                )));
            }
            match self.reserved.compare_exchange_weak(
                current,
                next,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(observed) => current = observed,
            }
        }
    }

    fn reserved(&self) -> usize {
        self.reserved.load(AtomicOrdering::Acquire)
    }

    fn memory_limit(&self) -> MemoryLimit {
        match self.reported_limit {
            CustomLimitKind::Unknown => MemoryLimit::Unknown,
            CustomLimitKind::Infinite => MemoryLimit::Infinite,
        }
    }
}

/// Verifies [`MergePhaseGrant`] admits once for a finite pool, divides
/// cleanly across active outer and nested inner owners via
/// [`OwnerRegionShare::sub_share`] without re-sampling `pool.reserved()`,
/// and enforces 8-byte alignment.
#[test]
fn merge_phase_grant_divides_once_across_outer_and_inner_owners() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(100_005));
    let (grant_res, counts) =
        count_reservation_work(|| MergePhaseGrant::acquire(&pool, "merge_outer_inner", 4, 0, None));
    let grant = grant_res.expect("finite pool grant must succeed");
    assert_eq!(
        counts.pool_growth_calls, 1,
        "phase grant must admit working set with a single pool reservation call"
    );
    assert_eq!(grant.active_owners(), 4);

    // 100_005 / 4 = 25_001 -> REGION_MIN (4096)-aligned = 24_576; 24_576 * 4 = 98_304.
    let outer: OwnerRegionShare = grant.owner_share();
    assert_eq!(outer.owner_count(), 4);
    assert_eq!(outer.bytes(), 24_576);
    assert_eq!(outer.bytes() & (REGION_MIN - 1), 0);
    assert_eq!(grant.admitted_bytes(), 98_304);
    assert_eq!(grant.reserved_bytes(), 98_304);
    assert_eq!(pool.reserved(), 98_304);

    // Nested inner parallelism divides the existing share cleanly without
    // re-sampling the pool (zero reservation work, invariant holds).
    let (inner, inner_counts) = count_reservation_work(|| outer.sub_share(3));
    assert_eq!(inner_counts.pool_growth_calls, 0);
    assert_eq!(inner_counts.reservation_attempts, 0);
    assert_eq!(inner.owner_count(), 12);
    // 24_576 / 3 = 8_192 -> 8-byte aligned = 8_192.
    assert_eq!(inner.bytes(), 8_192);
    assert_eq!(inner.bytes() & 7, 0);
    assert!(inner.bytes() * inner.owner_count() <= grant.admitted_bytes());

    // Zero inner_owners clamps safely to 1.
    assert_eq!(outer.sub_share(0), outer);

    drop(grant);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies retained bytes (source backing, routing descriptors,
/// destination reservations, outstanding output ownership) are deducted
/// before reserving the merge-phase working set so the pool is never
/// oversubscribed.
#[test]
fn merge_phase_grant_deducts_retained_bytes_to_prevent_oversubscription() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));
    // Simulate 16 KiB already reserved by an ingest/source owner.
    let mut existing = TrackedReservation::new("ingest_retained", &pool);
    existing.sync_exact(16 * 1024).expect("reserve 16 KiB");

    // Reserve another 24 KiB for retained routing + output descriptors.
    let retained = 24 * 1024;
    let grant = MergePhaseGrant::acquire(&pool, "merge_retained", 2, retained, None)
        .expect("grant with retained deduction must succeed");
    assert_eq!(grant.retained_bytes(), retained);

    // Remaining headroom: 64 KiB - 16 KiB - 24 KiB = 24 KiB -> 12 KiB per owner.
    assert_eq!(grant.admitted_bytes(), 24 * 1024);
    assert_eq!(grant.owner_share().bytes(), 12 * 1024);
    assert_eq!(grant.owner_share().owner_count(), 2);
    assert_eq!(pool.reserved(), 16 * 1024 + 24 * 1024);

    // The 24 KiB headroom left for retained structures is actually available.
    let mut dest = TrackedReservation::new("dest_output", &pool);
    dest.sync_exact(retained)
        .expect("deducted retained headroom must remain available in pool");
    assert_eq!(pool.reserved(), 64 * 1024);

    drop(dest);
    drop(grant);
    assert_eq!(pool.reserved(), 16 * 1024);

    // When retained_bytes exceeds remaining headroom, admitted bytes is 0.
    let zero_grant = MergePhaseGrant::acquire(&pool, "merge_retained_exceeds", 2, 60 * 1024, None)
        .expect("oversubscribed retained deduction must yield 0, not error");
    assert_eq!(zero_grant.admitted_bytes(), 0);
    assert_eq!(zero_grant.owner_share().bytes(), 0);
    assert_eq!(zero_grant.reserved_bytes(), 0);
    assert_eq!(pool.reserved(), 16 * 1024);

    drop(zero_grant);

    // Explicit `Some(requested)` probe MUST deduct `retained_bytes` BEFORE
    // admitting: 64 KiB pool - 16 KiB reserved - 24 KiB retained = 24 KiB max.
    let capped_req =
        MergePhaseGrant::acquire(&pool, "merge_retained_req", 2, retained, Some(40 * 1024))
            .expect("explicit request with retained deduction must succeed");
    assert!(
        capped_req.admitted_bytes() <= 24 * 1024,
        "explicit request must never starve retained_bytes: got {}",
        capped_req.admitted_bytes()
    );
    let mut dest2 = TrackedReservation::new("dest_output_req", &pool);
    dest2
        .sync_exact(retained)
        .expect("retained headroom must remain available after explicit-request grant");
    assert!(pool.reserved() <= 64 * 1024);
    drop(dest2);
    drop(capped_req);

    drop(existing);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies an exhausted finite pool yields `0` admitted bytes with no
/// artificial upward floor and refuses in-grant charges cleanly.
#[test]
fn merge_phase_grant_exhausted_finite_pool_yields_zero_admitted_bytes() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024));
    let mut holder = TrackedReservation::new("exhaust_pool", &pool);
    holder.sync_exact(32 * 1024).expect("fill pool");

    let grant = MergePhaseGrant::acquire(&pool, "merge_exhausted", 4, 0, Some(16 * 1024))
        .expect("exhausted pool must yield 0-byte grant");
    assert_eq!(grant.admitted_bytes(), 0);
    assert_eq!(grant.owner_share().bytes(), 0);
    assert_eq!(grant.owner_share().owner_count(), 4);
    assert_eq!(grant.reserved_bytes(), 0);
    assert_eq!(pool.reserved(), 32 * 1024);

    // Zero-byte charge succeeds; any non-zero charge fails cleanly.
    grant
        .try_charge_within_grant(0)
        .expect("zero-byte charge succeeds");
    let err = grant
        .try_charge_within_grant(8)
        .expect_err("non-zero charge on 0-byte grant must fail");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(grant.charged_bytes(), 0);
    assert_eq!(pool.reserved(), 32 * 1024);

    drop(grant);
    drop(holder);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies [`MemoryLimit::Unknown`] never grants multi-GiB headroom,
/// honors explicit `requested_working_bytes`, backs off cleanly against a
/// hidden cap when `requested_working_bytes` is `None`, and settles to 0.
#[test]
fn merge_phase_grant_unknown_limit_bounds_conservatively_without_multi_gib_grant() {
    // 1. Unknown limit with no hidden cap and no explicit request:
    //    bounded by UNKNOWN_POOL_FALLBACK_GRANT_BYTES (64 MiB), never ~4 GiB.
    let unknown_pool = CustomLimitPool::shared(CustomLimitKind::Unknown, None);
    let grant = MergePhaseGrant::acquire(&unknown_pool, "merge_unknown_default", 4, 0, None)
        .expect("unknown pool default fallback must succeed");
    assert_eq!(grant.admitted_bytes(), UNKNOWN_POOL_FALLBACK_GRANT_BYTES);
    assert!(
        grant.owner_share().bytes() < MAX_OWNER_REGION_BYTES / 16,
        "unknown pool must never pretend ~4 GiB is free"
    );
    assert_eq!(
        grant.owner_share().bytes(),
        (UNKNOWN_POOL_FALLBACK_GRANT_BYTES / 4) & !7
    );
    assert_eq!(unknown_pool.reserved(), grant.admitted_bytes());
    drop(grant);
    assert_eq!(unknown_pool.reserved(), 0);

    // 2. Unknown limit with explicit requested_working_bytes honors request.
    let bounded_grant = MergePhaseGrant::acquire(
        &unknown_pool,
        "merge_unknown_requested",
        2,
        0,
        Some(512 * 1024),
    )
    .expect("unknown pool with explicit request must succeed");
    assert_eq!(bounded_grant.admitted_bytes(), 512 * 1024);
    assert_eq!(bounded_grant.owner_share().bytes(), 256 * 1024);
    assert_eq!(unknown_pool.reserved(), 512 * 1024);
    drop(bounded_grant);
    assert_eq!(unknown_pool.reserved(), 0);

    // 3. Unknown limit with a hidden 1 MiB ceiling:
    //    - None request backs off cleanly into <= 1 MiB.
    //    - Explicit 2 MiB request fails cleanly with ResourcesExhausted.
    let capped_unknown = CustomLimitPool::shared(CustomLimitKind::Unknown, Some(1024 * 1024));
    let backoff_grant =
        MergePhaseGrant::acquire(&capped_unknown, "merge_unknown_backoff", 4, 0, None)
            .expect("unknown pool with hidden cap must back off cleanly");
    assert!(backoff_grant.admitted_bytes() > 0);
    assert!(backoff_grant.admitted_bytes() <= 1024 * 1024);
    assert_eq!(capped_unknown.reserved(), backoff_grant.admitted_bytes());
    drop(backoff_grant);
    assert_eq!(capped_unknown.reserved(), 0);

    let capped_req_grant = MergePhaseGrant::acquire(
        &capped_unknown,
        "merge_unknown_over_cap",
        2,
        0,
        Some(2 * 1024 * 1024),
    )
    .expect("explicit request above hidden unknown cap must back off into available headroom");
    assert!(capped_req_grant.admitted_bytes() > 0);
    assert!(capped_req_grant.admitted_bytes() <= 1024 * 1024);
    assert_eq!(capped_unknown.reserved(), capped_req_grant.admitted_bytes());
    drop(capped_req_grant);
    assert_eq!(capped_unknown.reserved(), 0);
}

/// Verifies [`MemoryLimit::Infinite`] caps per-owner share at
/// [`MAX_OWNER_REGION_BYTES`] (or `requested_working_bytes`), tracks actual
/// usage on the phase reservation without fabricating multi-GiB upfront
/// reservations, and releases 100% on `release_grant` / drop.
#[test]
fn merge_phase_grant_infinite_limit_caps_share_and_tracks_actual_usage() {
    let inf_pool = CustomLimitPool::shared(CustomLimitKind::Infinite, None);
    let mut grant = MergePhaseGrant::acquire(&inf_pool, "merge_infinite", 2, 0, None)
        .expect("infinite pool grant must succeed");
    assert_eq!(grant.owner_share().bytes(), MAX_OWNER_REGION_BYTES);
    assert_eq!(grant.owner_share().owner_count(), 2);
    assert_eq!(
        inf_pool.reserved(),
        0,
        "infinite pool must not fabricate multi-GiB upfront reservation"
    );

    grant
        .try_charge_within_grant(128 * 1024)
        .expect("track actual usage on infinite grant");
    assert_eq!(grant.charged_bytes(), 128 * 1024);
    assert_eq!(grant.reserved_bytes(), 128 * 1024);
    assert_eq!(inf_pool.reserved(), 128 * 1024);

    grant.release_within_grant(64 * 1024);
    assert_eq!(grant.charged_bytes(), 64 * 1024);
    assert_eq!(inf_pool.reserved(), 64 * 1024);

    grant.release_grant();
    assert_eq!(grant.charged_bytes(), 0);
    assert_eq!(grant.reserved_bytes(), 0);
    assert_eq!(grant.admitted_bytes(), 0);
    assert_eq!(inf_pool.reserved(), 0);

    // Requested working bytes caps the infinite share.
    let req_grant = MergePhaseGrant::acquire(&inf_pool, "merge_infinite_req", 4, 0, Some(4096))
        .expect("infinite pool with requested cap must succeed");
    assert_eq!(req_grant.owner_share().bytes(), 1024);
    assert_eq!(req_grant.admitted_bytes(), 4096);
    req_grant
        .try_charge_within_grant(4096)
        .expect("charge up to requested cap");
    assert_eq!(inf_pool.reserved(), 4096);
    let over = req_grant
        .try_charge_within_grant(8)
        .expect_err("charge past infinite grant cap must fail");
    assert!(matches!(over, DataFusionError::ResourcesExhausted(_)));
    drop(req_grant);
    assert_eq!(inf_pool.reserved(), 0);
}

/// Verifies peak reserved bytes stay within the admitted phase grant with
/// zero double-charging across concurrent owners, and settle to `0` on
/// explicit `release_grant`, normal drop, error return, and async
/// cancellation.
#[tokio::test]
async fn merge_phase_grant_no_double_charge_and_settles_on_drop_error_and_cancel() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));

    // 1. No double-charging: concurrent charges within admitted grant make
    //    zero additional pool calls and keep pool.reserved() == admitted.
    {
        let mut grant =
            MergePhaseGrant::acquire(&pool, "merge_no_double_charge", 4, 0, Some(32 * 1024))
                .expect("admit 32 KiB");
        assert_eq!(pool.reserved(), 32 * 1024);

        let ((), counts) = count_reservation_work(|| {
            for _ in 0..4 {
                grant
                    .try_charge_within_grant(8 * 1024)
                    .expect("each owner charges its 8 KiB share");
            }
        });
        assert_eq!(
            counts.pool_growth_calls, 0,
            "in-grant charges must not double-charge the MemoryPool"
        );
        assert_eq!(grant.charged_bytes(), 32 * 1024);
        assert_eq!(pool.reserved(), 32 * 1024);

        let over = grant
            .try_charge_within_grant(8)
            .expect_err("exceeding phase grant must fail cleanly");
        assert!(matches!(over, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(pool.reserved(), 32 * 1024);

        grant.release_within_grant(16 * 1024);
        assert_eq!(grant.charged_bytes(), 16 * 1024);
        assert_eq!(pool.reserved(), 32 * 1024);

        grant.release_grant();
        assert_eq!(pool.reserved(), 0);
    }
    assert_eq!(pool.reserved(), 0);

    // 2. Error propagation settles reserved bytes to 0.
    let err_run = || -> DataFusionResult<()> {
        let grant = MergePhaseGrant::acquire(&pool, "merge_error_path", 2, 0, Some(16 * 1024))?;
        assert_eq!(pool.reserved(), 16 * 1024);
        grant.try_charge_within_grant(16 * 1024)?;
        // Exceeding the grant returns Err via `?`, dropping `grant`.
        grant.try_charge_within_grant(8)?;
        Ok(())
    };
    assert!(matches!(
        err_run(),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(
        pool.reserved(),
        0,
        "error return must settle phase grant reservation to 0"
    );

    // 3. Async cancellation drops the phase grant and settles to 0.
    let pool_cancel = Arc::clone(&pool);
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let grant =
            MergePhaseGrant::acquire(&pool_cancel, "merge_cancel_path", 2, 0, Some(24 * 1024))
                .expect("admit 24 KiB");
        grant
            .try_charge_within_grant(12 * 1024)
            .expect("charge 12 KiB");
        let _ = tx.send(());
        std::future::pending::<()>().await;
        drop(grant);
    });
    rx.await.expect("task acquired grant");
    assert_eq!(pool.reserved(), 24 * 1024);
    handle.abort();
    let _ = handle.await;
    assert_eq!(
        pool.reserved(),
        0,
        "cancelled task must release 100% of phase grant bytes"
    );
}

#[test]
fn reservation_over_capacity_returns_error_without_mutation() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut small = TrackedReservation::new("small", &pool);
    small.sync(1 << 20).expect("1 MiB fits");
    let before = pool.reserved();
    let mut big = TrackedReservation::new("big", &pool);
    assert!(matches!(
        big.sync(8 << 20),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(pool.reserved(), before);
    drop(big);
    drop(small);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn unbounded_pool_admits_and_settles_to_zero() {
    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
    let mut res = TrackedReservation::new("unbounded", &pool);
    res.sync(2 << 20).expect("unbounded admits");
    assert!(pool.reserved() >= 2 << 20);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn pooled_vec_unwind_releases_charge_to_zero() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _pv = PooledVec::<u8>::try_take(&depot, 1 << 20, "unwind", &pool).expect("take");
        panic!("simulated unwind");
    }))
    .is_err();
    assert!(unwound);
    depot.trim();
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn region_depot_drops_over_half_pool_budget_and_parks_under() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    let mut res_a = TrackedReservation::new("a", &pool);
    let mut res_b = TrackedReservation::new("b", &pool);
    res_a.sync(6 << 20).expect("a");
    let a = depot.take(6 << 20);
    res_b.sync(6 << 20).expect("b");
    let b = depot.take(6 << 20);
    res_a.sync(0).expect("release a");
    depot.put(a);
    assert_eq!(
        depot.entries(),
        0,
        "over half-pool must drop instead of park"
    );
    res_b.sync(0).expect("release b");
    depot.put(b);
    assert_eq!(depot.entries(), 1, "under half-pool must park");
    depot.trim();
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn region_depot_parks_beside_unspent_reservation_headroom() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    let grant = MergePhaseGrant::acquire(&pool, "beside", 1, 0, Some(40 << 20)).expect("grant");
    grant.try_charge_within_grant(8 << 20).expect("charge");
    let r = depot.take(4 << 20);
    let again = depot.take(4 << 20);
    grant.release_within_grant(4 << 20);
    depot.put(again);
    assert_eq!(depot.entries(), 0, "without beside, over C/2 drops");
    grant.release_within_grant(4 << 20);
    depot.parking_beside(grant.unspent_bytes(), || depot.put(r));
    assert_eq!(depot.entries(), 1, "beside unspent headroom parks");
    drop(grant);
    depot.trim();
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn region_depot_mid_statement_return_reuses_without_alloc() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    let grant = MergePhaseGrant::acquire(&pool, "mid", 1, 0, Some(40 << 20)).expect("grant");
    grant.try_charge_within_grant(4 << 20).expect("charge");
    let r = depot.take(4 << 20);
    grant.release_within_grant(4 << 20);
    depot.parking_beside(grant.unspent_bytes(), || depot.put(r));
    assert_eq!(depot.entries(), 1);
    let before_takes = depot.takes();
    let r2 = depot.take(4 << 20);
    assert_eq!(depot.takes(), before_takes + 1);
    drop(r2);
    drop(grant);
    depot.trim();
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn governor_pressure_trims_depot_for_admission() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    let r = depot.take(8 << 20);
    depot.put(r);
    assert_eq!(depot.entries(), 1);
    let mut hog = TrackedReservation::new("hog", &pool);
    hog.sync(44 << 20).expect("hog");
    let grant = MergePhaseGrant::acquire(&pool, "admit", 1, 0, Some(16 << 20)).expect("admit");
    assert_eq!(grant.reserved_bytes(), 16 << 20);
    assert_eq!(depot.entries(), 0);
    drop(grant);
    drop(hog);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn allocation_pressure_trims_depot_before_oom_refusal() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    let r = depot.take(6 << 20);
    depot.put(r);
    assert_eq!(depot.entries(), 1);
    let mut big = TrackedReservation::new("big", &pool);
    big.sync(12 << 20)
        .expect("trim must free parked bytes before OOM");
    assert_eq!(depot.entries(), 0);
    drop(big);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn region_depot_page_rounded_checkout_and_reuse() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    let share = (9 << 20) + 1;
    let r = depot.take(share);
    assert!(r.capacity() >= share && r.capacity() <= share + REGION_MIN);
    depot.put(r);
    let before = depot.takes();
    let again = depot.take(9 << 20);
    assert_eq!(depot.takes(), before + 1);
    assert!(again.capacity() >= 9 << 20);
    depot.put_fitted(again, RegionDepot::region_bytes(9 << 20));
    let wide = depot.take(12 << 20);
    assert!(wide.capacity() >= 12 << 20);
    drop(wide);
    depot.trim();
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn region_classes_span_40_minus_min_shift_without_1gib_cap() {
    assert_eq!(super::REGION_CLASSES, 28);
    for sz in [
        (1usize << 30) - 1,
        1usize << 30,
        (1usize << 30) + 1,
        2usize << 30,
        4usize << 30,
        1usize << 39,
        (1usize << 39) + 4096,
    ] {
        let tc = RegionDepot::take_class_of(sz);
        let pc = RegionDepot::park_class_of(sz);
        assert!(tc < super::REGION_CLASSES);
        assert!(pc < super::REGION_CLASSES);
        assert!(RegionDepot::region_bytes(sz) >= sz);
    }
}

#[test]
fn region_depot_drops_evicted_buffers_outside_lock() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(12 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    for _ in 0..4 {
        let r = Vec::with_capacity(RegionDepot::region_bytes(1 << 20));
        depot.put(r);
    }
    assert!(depot.parked_bytes() <= 2 << 20);
    assert!(depot.evictions() >= 2);
    depot.trim();
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn region_depot_concurrent_take_put_trim_never_wraps() {
    use std::sync::atomic::AtomicBool;
    const WRAPPED: usize = 1 << 62;
    let depot = RegionDepot::with_max_bytes(16 << 20);
    let stop = AtomicBool::new(false);
    let wrapped = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(4);
        for t in 0..4usize {
            let depot = &depot;
            let wrapped = &wrapped;
            workers.push(scope.spawn(move || {
                for i in 0..250usize {
                    let buf = depot.take(REGION_MIN * (1 + (i + t) % 4));
                    if depot.parked_bytes() > WRAPPED {
                        wrapped.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    depot.put(buf);
                }
            }));
        }
        let depot_c = &depot;
        let stop_c = &stop;
        let clearer = scope.spawn(move || {
            let mut n = 0usize;
            while !stop_c.load(AtomicOrdering::Relaxed) && n < 40 {
                depot_c.clear();
                n += 1;
                std::thread::yield_now();
            }
        });
        for w in workers {
            w.join().expect("worker");
        }
        stop.store(true, AtomicOrdering::Relaxed);
        clearer.join().expect("clearer");
    });
    assert_eq!(wrapped.load(AtomicOrdering::Relaxed), 0);
    assert_eq!(depot.entries() == 0, depot.parked_bytes() == 0);
    depot.trim();
    assert_eq!(depot.entries(), 0);
    assert_eq!(depot.parked_bytes(), 0);
}

#[test]
fn independent_grants_enforce_separate_budgets() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let a = MergePhaseGrant::acquire(&pool, "a", 1, 0, Some(8 << 20)).expect("a");
    let b = MergePhaseGrant::acquire(&pool, "b", 1, 0, Some(4 << 20)).expect("b");
    let a_before = a.charged_bytes();
    assert!(b.try_charge_within_grant(16 << 20).is_err());
    assert_eq!(a.charged_bytes(), a_before);
    drop(b);
    assert_eq!(pool.reserved(), a.reserved_bytes());
    drop(a);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies governed depot trimming under merge-grant pressure and dense `u32`
/// table eligibility, ingestion, and sparse outlier rejection.
///
/// # Panics
///
/// Panics if pressure trim, sub-1 MiB shrink, or dense `u32` checks fail.
fn assert_governed_depot_pressure_trim_and_dense_u32() {
    use crate::oracle::vortex_engine::agg_state::AggKind;
    use crate::oracle::vortex_engine::ingest::DenseU32Table;

    // 1. Governed depot shrinks under admission and allocation pressure and settles to 0.
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    let parked = depot.take(8 << 20);
    depot.put(parked);
    assert_eq!(depot.entries(), 1);
    let mut active = TrackedReservation::new("active", &pool);
    active.sync(44 << 20).expect("active reservation");
    let grant = MergePhaseGrant::acquire(&pool, "merge", 2, 0, Some(16 << 20))
        .expect("pressure trim admits merge grant");
    assert_eq!(
        depot.entries(),
        0,
        "depot must trim under admission pressure"
    );
    assert_eq!(grant.reserved_bytes(), 16 << 20);
    // Immediate sub-1 MiB shrink reconciliation.
    active.sync((44 << 20) - 4096).expect("sub-1MiB shrink");
    assert_eq!(pool.reserved(), (44 << 20) - 4096 + (16 << 20));
    drop(grant);
    drop(active);
    depot.trim();
    assert_eq!(pool.reserved(), 0);

    // 2. Dense u32 eligibility rejects sparse wide spans, accepts dense grant-fitting
    //    spans, ingests rows directly, and rejects sparse outlying growth.
    let aggs = [AggKind::CountStar];
    let sparse = [0u32, 10_000_000];
    assert!(DenseU32Table::try_init_with_grant(&sparse, &aggs, 2 << 20).is_none());
    let dense: Vec<u32> = (0..4_096u32).collect();
    let mut dense_tbl =
        DenseU32Table::try_init_with_grant(&dense, &aggs, 2 << 20).expect("dense init");
    assert_eq!(dense_tbl.ingest_count_star(&dense), dense.len());
    assert_eq!(dense_tbl.count_star_total(), dense.len() as u64);
    let outlier = [1_000_000u32];
    assert_eq!(
        dense_tbl.ingest_count_star(&outlier),
        0,
        "sparse outlying key must trigger hash fallback rather than allocating sparse table"
    );
}

/// Inserts `(count, sum)` pairs from `batches` with schema `(UInt32, Int64,
/// Int64)` into `out`.
///
/// # Panics
///
/// Panics if the batch columns do not match `(UInt32, Int64, Int64)`.
fn collect_u32_count_sum_batches(
    batches: &[RecordBatch],
    out: &mut std::collections::HashMap<u32, (i64, i64)>,
) {
    use arrow::array::UInt32Array;

    for batch in batches {
        let ks = batch
            .column(0)
            .as_any()
            .downcast_ref::<UInt32Array>()
            .expect("k");
        let cs = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        let ss = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum");
        for i in 0..batch.num_rows() {
            out.insert(ks.value(i), (cs.value(i), ss.value(i)));
        }
    }
}

/// Shared constrained-grant spill harness owning the scratch directory,
/// byte ledger, disk manager, region depot, and memory pool.
struct SpillContractEnv {
    /// Scratch directory kept alive for spill files.
    _scratch_dir: tempfile::TempDir,
    /// Lazy disk guard returned by `charged_spill_factory`.
    _lazy_disk: crate::oracle::spill::LazySpillDisk,
    /// Process scratch byte ledger verifying spill cleanup.
    scratch_ledger: wyrd_runtime::resources::ByteLedger,
    /// Configured `DiskManager` backed by the charged spill factory.
    disk_manager: Arc<datafusion::execution::disk_manager::DiskManager>,
    /// Governed depot bound to `spill_pool`.
    spill_depot: Arc<RegionDepot>,
    /// Constrained 64 KiB memory pool forcing active disk spill.
    spill_pool: Arc<dyn MemoryPool>,
    /// Shared 8-partition plan (`bits = 3`).
    plan: crate::oracle::hash_partition::PartitionPlan,
}

/// Finished inline-key worker parts, sealed spill run, and expected per-key
/// `(count, sum)` totals.
type InlineKeySpillFixture = (
    crate::oracle::vortex_engine::ingest::FinishedWorkerParts<u128>,
    Arc<crate::oracle::vortex_engine::ingest::spill::SealedSpillRun<u128>>,
    std::collections::HashMap<u32, (i64, i64)>,
);

/// Sealed typed-scatter spill run and expected per-key `(count, sum)` totals.
type TypedScatterSpillFixture = (
    Arc<crate::oracle::vortex_engine::ingest::spill::SealedSpillRun<u32>>,
    std::collections::HashMap<u32, (i64, i64)>,
);

impl SpillContractEnv {
    /// Constructs a 64 KiB constrained-grant spill test environment.
    ///
    /// # Panics
    ///
    /// Panics if the tempdir, spill factory, or disk manager cannot be built.
    fn new() -> Self {
        let spill_raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
        let (spill_depot, spill_pool) = RegionDepot::for_pool(spill_raw);
        let scratch_dir = tempfile::tempdir().expect("scratch dir");
        let scratch_ledger = wyrd_runtime::resources::ByteLedger::new(16 << 20);
        let (spill_factory, lazy_disk) = crate::oracle::spill::charged_spill_factory(
            scratch_dir.path(),
            8 << 20,
            &scratch_ledger,
        )
        .expect("charged spill factory");
        let disk_manager = Arc::new(
            datafusion::execution::disk_manager::DiskManagerBuilder::default()
                .with_temp_file_factory(spill_factory)
                .build()
                .expect("disk manager"),
        );
        Self {
            _scratch_dir: scratch_dir,
            _lazy_disk: lazy_disk,
            scratch_ledger,
            disk_manager,
            spill_depot,
            spill_pool,
            plan: crate::oracle::hash_partition::PartitionPlan::with_bits(3),
        }
    }

    /// Drives constrained-grant `COUNT(*)` ingest into disk spill and returns
    /// the finished worker parts, sealed spill run, and expected counts.
    ///
    /// # Panics
    ///
    /// Panics if ingest exceeds the 64 KiB pool, fails to spill, or fails to
    /// finish.
    fn ingest_count_star_spill(
        &self,
        aggs: &[crate::oracle::vortex_engine::agg_state::AggKind],
        scatter: &crate::oracle::vortex_engine::partitions::ScatterSpec,
    ) -> (
        crate::oracle::vortex_engine::ingest::FinishedWorkerParts<u32>,
        Arc<crate::oracle::vortex_engine::ingest::spill::SealedSpillRun<u32>>,
        std::collections::HashMap<u32, u64>,
    ) {
        use crate::oracle::vortex_engine::german_str::StrArena;
        use crate::oracle::vortex_engine::ingest::WorkerKeyState;

        let arena = StrArena::default();
        let mut state = WorkerKeyState::<u32>::new_with_plan_and_depot(
            aggs,
            scatter,
            Some(&self.spill_pool),
            Some(Arc::clone(&self.spill_depot)),
            self.plan,
        )
        .expect("pooled worker state")
        .with_disk_manager(Arc::clone(&self.disk_manager));
        let mut expected_counts = std::collections::HashMap::<u32, u64>::new();
        for row in 0..20_000u64 {
            let k = (row % 6_000) as u32;
            let h = u64::from(k).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            state.ingest_count_only_row(k, h, aggs, &[], &arena);
            *expected_counts.entry(k).or_insert(0) += 1;
            assert!(self.spill_pool.reserved() <= 64 << 10);
        }
        assert!(
            state.spilled_bytes() > 0 && state.spilled_records() > 0,
            "constrained-grant ingest must spill blocks to disk"
        );
        assert!(
            self.scratch_ledger.used() > 0,
            "spill must charge the process scratch ledger"
        );
        let mut finished = state.finish(0, aggs).expect("production finish");
        let spill = finished.spill.take().expect("sealed spill run");
        (finished, spill, expected_counts)
    }

    /// Drives spilled `COUNT(*)` recovery through production merge refill with
    /// bounded group capacity and verifies exact per-key counts and full
    /// resource settlement.
    ///
    /// # Panics
    ///
    /// Panics if recovered counts differ or pool/scratch bytes remain non-zero.
    fn assert_spilled_count_star_recovery(&self) {
        use arrow::array::{ArrayRef, UInt32Array};
        use datafusion::common::hash_utils::LocalByteHasher;

        use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode};
        use crate::oracle::vortex_engine::german_str::{BYTE_HASHER_SEED, StrStore};
        use crate::oracle::vortex_engine::memory::IngestReservationPool;
        use crate::oracle::vortex_engine::merge::{
            MergeContext, execute_merge_partition_at_with_max_groups,
        };
        use crate::oracle::vortex_engine::partitions::{PartitionInput, ScatterSpec};
        use crate::oracle::vortex_engine::top_k::BorrowedSortVal;

        let aggs = [AggKind::CountStar];
        let scatter = ScatterSpec::build(&aggs);
        let (mut finished, spill, expected_counts) = self.ingest_count_star_spill(&aggs, &scatter);

        let merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let mut tracked = TrackedReservation::new("contract_count_merge", &merge_pool);
        let store = StrStore::single(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::UInt32, false),
            Field::new("cnt", DataType::Int64, false),
        ]));
        let ingest_res = IngestReservationPool::default();
        let merge_ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            output_schema: &output_schema,
            store: &store,
            hasher: &hasher,
            ingest_res: &ingest_res,
        };
        let mut recovered = std::collections::HashMap::<u32, u64>::new();
        for p in 0..self.plan.num_partitions() {
            let inp = PartitionInput::<u32> {
                flushed: std::mem::take(&mut finished.flushed[p]),
                scattered: std::mem::take(&mut finished.scattered[p]),
                spills: vec![Arc::clone(&spill)],
                null_acc: None,
            };
            let batches = execute_merge_partition_at_with_max_groups(
                (p, self.plan.radix_shift()),
                inp,
                &merge_ctx,
                &mut tracked,
                256,
                &|k_opt, _| BorrowedSortVal::U64(Some(u64::from(k_opt.expect("non-null")))),
                &|ks| {
                    let vals: Vec<u32> = ks.iter().map(|k| k.expect("non-null")).collect();
                    Ok(vec![Arc::new(UInt32Array::from(vals)) as ArrayRef])
                },
            )
            .expect("production merge refill for COUNT(*)");
            for batch in &batches {
                let keys = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .expect("u32 key");
                let cnts = batch
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("count");
                for i in 0..batch.num_rows() {
                    let c = u64::try_from(cnts.value(i)).expect("non-negative");
                    *recovered.entry(keys.value(i)).or_insert(0) += c;
                }
            }
        }
        assert_eq!(
            recovered, expected_counts,
            "production merge spill/refill must recover exact per-key counts"
        );
        drop(tracked);
        assert_eq!(merge_pool.reserved(), 0);
        drop(spill);
        drop(finished);
        self.spill_depot.trim();
        assert_eq!(self.spill_pool.reserved(), 0);
        assert_eq!(self.scratch_ledger.used(), 0);
    }

    /// Drives inline-in-key `COUNT(*) + SUM(i64)` scatter bursts into spill and
    /// returns the finished parts, sealed spill run, and expected per-key
    /// `(count, sum)` pairs.
    ///
    /// # Panics
    ///
    /// Panics if worker initialization, spilling, or finish fails.
    fn ingest_inline_key_spill(
        &self,
        sum_aggs: &[crate::oracle::vortex_engine::agg_state::AggKind],
        inline_scatter: &crate::oracle::vortex_engine::partitions::ScatterSpec,
        sum_shift: u32,
        hasher: &datafusion::common::hash_utils::LocalByteHasher,
    ) -> InlineKeySpillFixture {
        use crate::oracle::vortex_engine::german_str::StrStore;
        use crate::oracle::vortex_engine::ingest::WorkerKeyState;
        use crate::oracle::vortex_engine::key_layout::GroupKey;

        let mut inline_state = WorkerKeyState::<u128>::new_with_plan_and_depot(
            sum_aggs,
            inline_scatter,
            Some(&self.spill_pool),
            Some(Arc::clone(&self.spill_depot)),
            self.plan,
        )
        .expect("inline worker")
        .with_disk_manager(Arc::clone(&self.disk_manager));
        let mut expected_inline = std::collections::HashMap::<u32, (i64, i64)>::new();
        let mut part_bufs: Vec<Vec<u128>> = vec![Vec::new(); self.plan.num_partitions()];
        let empty_store = StrStore::single(&[], &[]);
        for row in 0..6_000u64 {
            let k = (row % 500) as u32;
            let val = i64::try_from((row % 53) + 1).expect("fits") - 20;
            let pure_k = u128::from(k);
            let h = pure_k.hash_key(&empty_store, hasher);
            let p = self.plan.partition_for_hash(h);
            part_bufs[p].push(pure_k | (u128::from(val.cast_unsigned()) << sum_shift));
            let entry = expected_inline.entry(k).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += val;
            if part_bufs[p].len() >= 16 {
                inline_state.push_scatter_keys_burst(p, &part_bufs[p]);
                part_bufs[p].clear();
            }
        }
        for (p, buf) in part_bufs.iter_mut().enumerate() {
            if !buf.is_empty() {
                inline_state.push_scatter_keys_burst(p, buf);
                buf.clear();
            }
        }
        assert!(inline_state.spilled_bytes() > 0);
        let mut inline_fin = inline_state.finish(0, sum_aggs).expect("inline finish");
        let inline_spill = inline_fin.spill.take().expect("inline spill");
        (inline_fin, inline_spill, expected_inline)
    }
}

/// Returns the `[COUNT(*), SUM(Int64)]` aggregate descriptor pair used by
/// inline-key and typed-scatter spill recovery tests.
fn count_sum_aggs() -> [crate::oracle::vortex_engine::agg_state::AggKind; 2] {
    use crate::oracle::vortex_engine::agg_state::AggKind;

    [
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        },
    ]
}

/// Returns the `(k: UInt32, cnt: Int64, sum: Int64?)` output schema for
/// `COUNT(*) + SUM(i64)` spill-merge tests.
fn count_sum_output_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("k", DataType::UInt32, false),
        Field::new("cnt", DataType::Int64, false),
        Field::new("sum", DataType::Int64, true),
    ]))
}

impl SpillContractEnv {
    /// Writes a 512-row typed `I64` scatter spill run and returns the sealed
    /// run together with expected per-key `(count, sum)` totals.
    ///
    /// # Panics
    ///
    /// Panics if the spill store cannot be created, written, or sealed.
    fn write_typed_scatter_spill(&self) -> TypedScatterSpillFixture {
        use crate::oracle::vortex_engine::agg_state::{NullableVec, TypedScatterCol};
        use crate::oracle::vortex_engine::partitions::PartitionScatter;

        let mut typed_store = crate::oracle::vortex_engine::ingest::spill::SpillStore::<u32>::new(
            &self.disk_manager,
            1,
            None,
        )
        .expect("typed spill store");
        let mut expected_typed = std::collections::HashMap::<u32, (i64, i64)>::new();
        let mut tk = Vec::new();
        let mut tv = Vec::new();
        for row in 0..512u64 {
            let k = (row % 64) as u32;
            let v = i64::try_from((row % 31) + 1).expect("fits") - 10;
            tk.push(k);
            tv.push(v);
            let e = expected_typed.entry(k).or_insert((0, 0));
            e.0 += 1;
            e.1 += v;
        }
        typed_store
            .write_scatter(
                0,
                &PartitionScatter {
                    keys: tk,
                    run_lens: Vec::new(),
                    cols: vec![TypedScatterCol::I64(NullableVec::from_parts(tv, None))],
                    depot: None,
                },
                None,
                None,
            )
            .expect("write typed scatter");
        let typed_sealed = Arc::new(
            typed_store
                .finish_writing(0, None, None)
                .expect("seal typed"),
        );
        (typed_sealed, expected_typed)
    }

    /// Drives spilled inline-in-key `COUNT(*) + SUM(i64)` through production
    /// merge refill and verifies exact recovery.
    ///
    /// # Panics
    ///
    /// Panics if inline payload activation, merge recovery, or cleanup fails.
    fn assert_inline_key_spill_recovery(&self) {
        use arrow::array::{ArrayRef, UInt32Array};
        use datafusion::common::hash_utils::LocalByteHasher;

        use crate::oracle::vortex_engine::agg_state::AggregateOutputMode;
        use crate::oracle::vortex_engine::german_str::{BYTE_HASHER_SEED, StrStore};
        use crate::oracle::vortex_engine::key_layout::{FixedKeySchema, KeyLayout};
        use crate::oracle::vortex_engine::memory::IngestReservationPool;
        use crate::oracle::vortex_engine::merge::{
            MergeContext, execute_merge_partition_at_with_max_groups,
        };
        use crate::oracle::vortex_engine::partitions::{PartitionInput, ScatterSpec};
        use crate::oracle::vortex_engine::top_k::BorrowedSortVal;

        let sum_aggs = count_sum_aggs();
        let key_cols = [(0usize, Arc::new(Field::new("k", DataType::UInt32, false)))];
        let mut layout = KeyLayout::FixedU64(
            FixedKeySchema::try_new(&[(0, DataType::UInt32, false)], 64, false).expect("schema"),
        );
        let inline_scatter =
            ScatterSpec::build_with_inline(&sum_aggs, &[None, None], &key_cols, &mut layout);
        let sum_shift = inline_scatter
            .inline_payload
            .as_ref()
            .expect("inline payload active")
            .cols[0]
            .fixed_col
            .bit_offset;
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let (mut inline_fin, inline_spill, expected_inline) =
            self.ingest_inline_key_spill(&sum_aggs, &inline_scatter, u32::from(sum_shift), &hasher);

        let merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let mut tracked = TrackedReservation::new("contract_inline_merge", &merge_pool);
        let store = StrStore::single(&[], &[]);
        let out_schema = count_sum_output_schema();
        let ingest_res = IngestReservationPool::default();
        let merge_ctx = MergeContext {
            aggs: &sum_aggs,
            scatter_spec: &inline_scatter,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            output_schema: &out_schema,
            store: &store,
            hasher: &hasher,
            ingest_res: &ingest_res,
        };
        let mut actual_inline = std::collections::HashMap::<u32, (i64, i64)>::new();
        for p in 0..self.plan.num_partitions() {
            let inp = PartitionInput::<u128> {
                flushed: std::mem::take(&mut inline_fin.flushed[p]),
                scattered: std::mem::take(&mut inline_fin.scattered[p]),
                spills: vec![Arc::clone(&inline_spill)],
                null_acc: None,
            };
            let batches = execute_merge_partition_at_with_max_groups(
                (p, self.plan.radix_shift()),
                inp,
                &merge_ctx,
                &mut tracked,
                64,
                &|k_opt, _| {
                    BorrowedSortVal::U64(Some(u64::from(
                        u32::try_from(k_opt.expect("non-null") & 0xffff_ffff).expect("u32"),
                    )))
                },
                &|ks| {
                    let vals: Vec<u32> = ks
                        .iter()
                        .map(|k| u32::try_from(k.expect("non-null") & 0xffff_ffff).expect("u32"))
                        .collect();
                    Ok(vec![Arc::new(UInt32Array::from(vals)) as ArrayRef])
                },
            )
            .expect("inline merge");
            collect_u32_count_sum_batches(&batches, &mut actual_inline);
        }
        assert_eq!(actual_inline, expected_inline);
        drop(inline_spill);
        drop(inline_fin);
        drop(tracked);
        assert_eq!(merge_pool.reserved(), 0);
        self.spill_depot.trim();
        assert_eq!(self.spill_pool.reserved(), 0);
        assert_eq!(self.scratch_ledger.used(), 0);
    }

    /// Drives typed scatter columns (`TAG_SCATTER_COLS`) through spill and
    /// production merge refill and verifies exact recovery and cleanup.
    ///
    /// # Panics
    ///
    /// Panics if typed scatter spill write, merge refill, or cleanup fails.
    fn assert_typed_scatter_spill_recovery(&self) {
        use arrow::array::{ArrayRef, UInt32Array};
        use datafusion::common::hash_utils::LocalByteHasher;

        use crate::oracle::vortex_engine::agg_state::AggregateOutputMode;
        use crate::oracle::vortex_engine::german_str::{BYTE_HASHER_SEED, StrStore};
        use crate::oracle::vortex_engine::memory::IngestReservationPool;
        use crate::oracle::vortex_engine::merge::{
            MergeContext, execute_merge_partition_at_with_max_groups,
        };
        use crate::oracle::vortex_engine::partitions::{PartitionInput, ScatterSpec};
        use crate::oracle::vortex_engine::top_k::BorrowedSortVal;

        let sum_aggs = count_sum_aggs();
        let typed_scatter = ScatterSpec::build(&sum_aggs);
        assert!(!typed_scatter.cols.is_empty());
        let (typed_sealed, expected_typed) = self.write_typed_scatter_spill();

        let merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let mut tracked = TrackedReservation::new("contract_typed_merge", &merge_pool);
        let store = StrStore::single(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let out_schema = count_sum_output_schema();
        let ingest_res = IngestReservationPool::default();
        let typed_ctx = MergeContext {
            aggs: &sum_aggs,
            scatter_spec: &typed_scatter,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            output_schema: &out_schema,
            store: &store,
            hasher: &hasher,
            ingest_res: &ingest_res,
        };
        let typed_batches = execute_merge_partition_at_with_max_groups(
            (0, self.plan.radix_shift()),
            PartitionInput {
                spills: vec![typed_sealed],
                ..Default::default()
            },
            &typed_ctx,
            &mut tracked,
            32,
            &|k_opt, _| BorrowedSortVal::U64(Some(u64::from(k_opt.expect("non-null")))),
            &|ks| {
                let vals: Vec<u32> = ks.iter().map(|k| k.expect("non-null")).collect();
                Ok(vec![Arc::new(UInt32Array::from(vals)) as ArrayRef])
            },
        )
        .expect("typed scatter merge");
        let mut actual_typed = std::collections::HashMap::<u32, (i64, i64)>::new();
        collect_u32_count_sum_batches(&typed_batches, &mut actual_typed);
        assert_eq!(actual_typed, expected_typed);
        drop(tracked);
        assert_eq!(merge_pool.reserved(), 0);
        self.spill_depot.trim();
        assert_eq!(self.spill_pool.reserved(), 0);
        assert_eq!(self.scratch_ledger.used(), 0);
    }

    /// Verifies that cancelling a `CancellationToken` mid-spill aborts ingest,
    /// deletes spill files, and returns pool and scratch bytes to zero.
    ///
    /// # Panics
    ///
    /// Panics if ingest does not spill before cancel, cancellation error is
    /// not propagated, or memory/scratch leaks remain.
    fn assert_cancel_mid_spill_cleanup(&self) {
        use crate::oracle::vortex_engine::agg_state::AggKind;
        use crate::oracle::vortex_engine::german_str::StrArena;
        use crate::oracle::vortex_engine::ingest::WorkerKeyState;
        use crate::oracle::vortex_engine::partitions::ScatterSpec;

        let aggs = [AggKind::CountStar];
        let scatter = ScatterSpec::build(&aggs);
        let arena = StrArena::default();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut cancel_state = WorkerKeyState::<u32>::new_with_plan_and_depot(
            &aggs,
            &scatter,
            Some(&self.spill_pool),
            Some(Arc::clone(&self.spill_depot)),
            self.plan,
        )
        .expect("cancel worker state")
        .with_disk_manager(Arc::clone(&self.disk_manager))
        .with_cancel(cancel.clone());
        for row in 0..16_000u64 {
            let k = (row % 5_000) as u32;
            let h = u64::from(k).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            cancel_state.ingest_count_only_row(k, h, &aggs, &[], &arena);
            assert!(self.spill_pool.reserved() <= 64 << 10);
        }
        assert!(
            cancel_state.spilled_bytes() > 0,
            "cancellation test must reach active disk spill before cancel"
        );
        cancel.cancel();
        for row in 16_000..17_000u64 {
            let k = (row % 5_000) as u32;
            let h = u64::from(k).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            cancel_state.ingest_count_only_row(k, h, &aggs, &[], &arena);
        }
        let cancel_err = cancel_state
            .finish(0, &aggs)
            .err()
            .expect("cancelled spill must propagate error");
        assert!(
            matches!(
                cancel_err,
                datafusion::error::DataFusionError::Execution(ref msg) if msg.contains("cancelled")
            ),
            "expected cancellation error, got {cancel_err}"
        );
        self.spill_depot.trim();
        assert_eq!(self.spill_pool.reserved(), 0);
        assert_eq!(self.scratch_ledger.used(), 0);
    }
}

/// Verifies continuous checkout ownership, merge layout fit with stepped OOM
/// floor refusal, and partition batch packing with sub-split routing.
///
/// # Panics
///
/// Panics if checkout reservations, leader region shares, OOM floor refusal,
/// or partition packing deviate from budget bounds.
fn assert_continuous_checkout_and_merge_layout_fit() {
    use crate::oracle::hash_partition::{
        SubSplitFilter, batch_region_bytes, pack_partitions_within_budget,
    };

    // 5. Continuous checkout ownership: checking out a parked buffer admits
    //    its actual backing capacity BEFORE releasing the depot reservation.
    let checkout_raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    let (checkout_depot, checkout_pool) = RegionDepot::for_pool(checkout_raw);
    checkout_depot.put_vec(Vec::<u64>::with_capacity(2048)); // 16 KiB parked
    assert_eq!(checkout_depot.parked_bytes(), 16 << 10);
    let checked = PooledVec::<u64>::try_take(
        &checkout_depot,
        1024, // asks for 8 KiB, hits 16 KiB covering buffer
        "continuous_checkout",
        &checkout_pool,
    )
    .expect("checkout hits parked buffer");
    assert!(checked.reserved_bytes() >= checked.capacity() * size_of::<u64>());
    drop(checked);
    checkout_depot.trim();
    assert_eq!(checkout_pool.reserved(), 0);

    // 6. Merge layout fit (real page-aligned leader region acquisition) and
    //    stepped OOM refusal.
    let fit_raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
    let (fit_depot, fit_pool) = RegionDepot::for_pool(fit_raw);
    let leader_grant = Arc::new(
        MergePhaseGrant::acquire(&fit_pool, "leader_fit", 3, 0, Some(100 << 20)).expect("grant"),
    );
    let share = leader_grant.owner_share();
    assert!(
        RegionDepot::region_bytes(share.bytes()).saturating_mul(3) <= leader_grant.reserved_bytes()
    );
    let mut leader_regions = Vec::new();
    for _ in 0..3 {
        let mut reg_res = TrackedReservation::within_grant(Arc::clone(&leader_grant));
        let buf = fit_depot
            .try_take_admitting(share.bytes(), &mut reg_res)
            .expect("leader region fits within grant share");
        assert!(buf.capacity() >= share.bytes());
        leader_regions.push((buf, reg_res));
    }
    drop(leader_regions);
    drop(leader_grant);
    let mut hog = TrackedReservation::new("hog", &fit_pool);
    hog.sync(220 << 20).expect("hog");
    assert!(
        MergePhaseGrant::acquire_with_floor(
            &fit_pool,
            "floor_oom",
            1,
            0,
            Some(128 << 20),
            64 << 20,
        )
        .is_err()
    );
    assert_eq!(fit_pool.reserved(), 220 << 20);
    drop(hog);
    fit_depot.trim();
    assert_eq!(fit_pool.reserved(), 0);

    // Partition batch packing and sub-split routing stay within budget.
    let two = batch_region_bytes(3200, 16, 0);
    let mut packed = Vec::new();
    pack_partitions_within_budget(&[1600, 1600, 1600, 1600], 16, 0, two, &mut packed);
    assert_eq!(packed.len(), 2);
    let root = SubSplitFilter::root_with_limit(11, 64);
    assert!(root.can_refine());
}

/// Realistic-scale contract covering byte-governed memory reclaim, depot
/// pressure trim, layout-aware engine ingest sizing, dense u32 eligibility,
/// and partition budget packing.
#[test]
fn byte_governed_memory_depot_and_engine_ingest_contract() {
    use crate::oracle::hash_partition::{PARTITION_SLICE_BYTES, t1_open_bytes_with_default};
    use crate::oracle::vortex_engine::ingest::l2_max_entries_for_budget;

    assert_governed_depot_pressure_trim_and_dense_u32();
    assert!(l2_max_entries_for_budget(4, 1, 16, 16 << 20) > 16_384);
    assert!(t1_open_bytes_with_default(512 << 10, 30_000, 32) <= PARTITION_SLICE_BYTES);

    let env = SpillContractEnv::new();
    env.assert_spilled_count_star_recovery();
    env.assert_inline_key_spill_recovery();
    env.assert_typed_scatter_spill_recovery();
    env.assert_cancel_mid_spill_cleanup();
    assert_continuous_checkout_and_merge_layout_fit();
}

/// Runs `count` bounded `Vec<T>` checkouts of exact `(elems, max_bytes)` and
/// asserts zero fresh allocations and `1` lookup probe per checkout.
///
/// # Panics
///
/// Panics if any checkout allocates, returns a smaller capacity, or examines
/// more than one parked entry.
fn assert_exact_vec_checkouts_are_o1<T: Send + 'static>(
    depot: &RegionDepot,
    elems: usize,
    max_bytes: usize,
    count: usize,
) -> Vec<Vec<T>> {
    let allocs_before = depot.allocs();
    let probes_before = depot.lookup_probes();
    let mut taken = Vec::with_capacity(count);
    for _ in 0..count {
        let v = depot.take_vec_bounded::<T>(elems, max_bytes);
        assert_eq!(v.capacity(), elems);
        taken.push(v);
    }
    assert_eq!(depot.allocs(), allocs_before);
    assert_eq!(depot.lookup_probes() - probes_before, count as u64);
    taken
}

/// Verifies repeated exact-capacity checkouts stay `O(1)` (1 entry examined
/// per checkout) across large inventories of equal-size blocks mixed with
/// incompatible alignment/size classes for aligned, byte, and typed fallback
/// pools.
#[test]
fn region_depot_large_inventory_exact_checkout_is_bounded() {
    let depot = RegionDepot::with_max_bytes(512 << 20);
    depot.put_vecs((0..2_400).map(|_| Vec::<u64>::with_capacity(1_024)));
    depot.put_vecs((0..400).map(|_| Vec::<u64>::with_capacity(2_048)));
    depot.put_vecs((0..400).map(|_| Vec::<u64>::with_capacity(4_096)));
    depot.put_vecs((0..400).map(|_| Vec::<[u64; 2]>::with_capacity(1_024)));
    depot.put_vecs((0..300).map(|_| Vec::<[u64; 3]>::with_capacity(1_024)));
    depot.put_vecs((0..300).map(|_| Vec::<u128>::with_capacity(1_024)));
    depot.put_vecs((0..2_400).map(|_| Vec::<u8>::with_capacity(8_192)));
    depot.put_vecs((0..400).map(|_| Vec::<u8>::with_capacity(16_384)));
    depot.put_vecs((0..500).map(|_| Vec::<[u64; 5]>::with_capacity(512)));
    assert_eq!(depot.entries(), 7_500);

    // 1. Exact-size u64 (8/16/32 KiB), [u64; 2] (skipping 2,400+ incompatible u64),
    //    and typed fallback [u64; 5] each examine 1 entry per checkout.
    let u64_8k = assert_exact_vec_checkouts_are_o1::<u64>(&depot, 1_024, 8_192, 500);
    let u64_16k = assert_exact_vec_checkouts_are_o1::<u64>(&depot, 2_048, 16_384, 200);
    let u64_32k = assert_exact_vec_checkouts_are_o1::<u64>(&depot, 4_096, 32_768, 200);
    let u64x2 = assert_exact_vec_checkouts_are_o1::<[u64; 2]>(&depot, 1_024, 16_384, 200);
    let typed = assert_exact_vec_checkouts_are_o1::<[u64; 5]>(&depot, 512, 20_480, 200);

    // 2. Exact-size byte bounded checkouts examine 1 entry each.
    let allocs_before = depot.allocs();
    let probes_before = depot.lookup_probes();
    let mut bytes_taken = Vec::with_capacity(500);
    for _ in 0..500 {
        let b = depot.take_bounded(8_192, 8_192);
        assert_eq!(b.capacity(), 8_192);
        bytes_taken.push(b);
    }
    assert_eq!(depot.bypasses(), 0);
    assert_eq!(depot.allocs(), allocs_before);
    assert_eq!(depot.lookup_probes() - probes_before, 500);

    drop((u64_8k, u64_16k, u64_32k, u64x2, typed, bytes_taken));
    let expected_parked = depot.parked_bytes();
    assert_eq!(depot.trim_to(0), expected_parked);
    assert_eq!(depot.parked_bytes(), 0);
    assert_eq!(depot.entries(), 0);
}

/// Verifies smallest `(capacity, elem_size)` rank selection across compatible
/// aligned carriers and oversize preservation under `RawCovering` vs `MaxBytes`.
///
/// # Panics
///
/// Panics if carrier selection order or oversize filtering deviates.
fn assert_depot_smallest_fit_and_oversize_policy() {
    let depot = RegionDepot::with_max_bytes(4 << 20);
    let b16_u64 = Vec::<u64>::with_capacity(2_048); // 16 KiB, elem 8
    let b12_u64x3 = Vec::<[u64; 3]>::with_capacity(512); // 12 KiB, elem 24
    let b12_u64x2 = Vec::<[u64; 2]>::with_capacity(768); // 12 KiB, elem 16
    let (ptr_16, ptr_12x3, ptr_12x2) = (
        b16_u64.as_ptr() as usize,
        b12_u64x3.as_ptr() as usize,
        b12_u64x2.as_ptr() as usize,
    );
    depot.put_vec(b16_u64);
    depot.put_vec(b12_u64x3);
    depot.put_vec(b12_u64x2);

    // Rank ordering for u64 in [8 KiB, 32 KiB]: (12 KiB, 16) < (12 KiB, 24) < (16 KiB, 8).
    let first = depot.take_vec_bounded::<u64>(1_024, 32_768);
    assert_eq!(first.as_ptr() as usize, ptr_12x2);
    let second = depot.take_vec_bounded::<u64>(1_024, 32_768);
    assert_eq!(second.as_ptr() as usize, ptr_12x3);
    let third = depot.take_vec_bounded::<u64>(1_024, 32_768);
    assert_eq!(third.as_ptr() as usize, ptr_16);
    assert_eq!(depot.entries(), 0);
    drop((first, second, third));

    // Byte oversize filtering: RawCovering refuses class c+2 (16 KiB for 4 KiB ask),
    // while MaxBytes preserves oversized 20 KiB for larger future asks.
    let b16 = Vec::<u8>::with_capacity(16_384);
    let b20 = Vec::<u8>::with_capacity(20_480);
    let (ptr_b16, ptr_b20) = (b16.as_ptr() as usize, b20.as_ptr() as usize);
    depot.put(b16);
    depot.put(b20);
    assert!(depot.take_parked(4_096).is_none());
    assert_eq!(depot.entries(), 2);

    let hit16 = depot.take_bounded(4_096, 16_384);
    assert_eq!(hit16.as_ptr() as usize, ptr_b16);
    assert_eq!(depot.parked_bytes(), 20_480);

    let miss16 = depot.take_bounded(8_192, 16_384);
    assert_ne!(miss16.as_ptr() as usize, ptr_b20);
    assert_eq!(depot.parked_bytes(), 20_480);

    let hit20 = depot.take_bounded(8_192, 20_480);
    assert_eq!(hit20.as_ptr() as usize, ptr_b20);
    assert_eq!(depot.parked_bytes(), 0);
    drop((hit16, miss16, hit20));
}

/// Verifies governed reservation handoff, global oldest-first LRU eviction
/// across byte/aligned/typed bins, and zero-leak settlement on `trim_to(0)`
/// and `clear()`.
///
/// # Panics
///
/// Panics if reservation handoff, eviction order, or byte accounting fails.
fn assert_depot_governed_lru_handoff_and_clear() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);

    // Park oldest-to-newest across byte, aligned, typed, and larger aligned bins.
    depot.put(Vec::<u8>::with_capacity(8_192)); // #1 oldest
    depot.put_vec(Vec::<u64>::with_capacity(1_024)); // #2 (8 KiB)
    depot.put_vec(Vec::<[u64; 5]>::with_capacity(205)); // #3 (8,200 B)
    depot.put_vec(Vec::<u64>::with_capacity(2_048)); // #4 newest (16 KiB)
    let total = 8_192 + 8_192 + 8_200 + 16_384;
    assert_eq!(depot.parked_bytes(), total);
    assert_eq!(pool.reserved(), total);

    // Evict one entry -> must evict #1 (byte 8 KiB) first.
    let freed1 = depot.trim_to(total - 1);
    assert_eq!(freed1, 8_192);
    assert!(depot.take_parked(8_192).is_none());
    assert_eq!(depot.entries(), 3);

    // Continuous handoff: admitting checked-out 8 KiB u64 transfers charge with zero leak.
    let mut res = TrackedReservation::new("handoff_u64", &pool);
    let leased = depot
        .try_take_vec_admitting::<u64>(1_024, &mut res)
        .expect("admit parked u64");
    assert_eq!(leased.capacity(), 1_024);
    assert_eq!(res.reserved(), 8_192);
    assert_eq!(pool.reserved(), 8_192 + 8_200 + 16_384);
    drop((leased, res));

    // Trim remaining to 0 and verify full settlement.
    assert_eq!(depot.trim_to(0), 8_200 + 16_384);
    assert_eq!(depot.parked_bytes(), 0);
    assert_eq!(depot.entries(), 0);
    assert_eq!(pool.reserved(), 0);

    // Re-populate all three families and verify clear() releases without trim/evict counts.
    depot.put(Vec::<u8>::with_capacity(8_192));
    depot.put_vec(Vec::<u64>::with_capacity(1_024));
    depot.put_vec(Vec::<[u64; 5]>::with_capacity(205));
    let trims_before = depot.trims();
    let evictions_before = depot.evictions();
    depot.clear();
    assert_eq!(depot.trims(), trims_before);
    assert_eq!(depot.evictions(), evictions_before);
    assert_eq!(depot.parked_bytes(), 0);
    assert_eq!(depot.entries(), 0);
    assert_eq!(pool.reserved(), 0);
}

/// A retired depot frees what it held and refuses every later return, so a
/// borrower outliving shutdown frees its buffer instead of re-parking it
/// under the depot's charge.
///
/// # Panics
///
/// Panics if retirement leaves a parked byte or a governed charge.
#[test]
fn retired_depot_frees_late_returns_instead_of_parking() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    depot.put(Vec::<u8>::with_capacity(8_192));
    let late = depot.take_vec::<u64>(1_024);
    depot.retire();
    assert_eq!((depot.parked_bytes(), pool.reserved()), (0, 0));
    depot.put_vec(late);
    depot.put(Vec::<u8>::with_capacity(8_192));
    depot.put_initialized_u64_vec(vec![0_u64; 1_024]);
    assert_eq!((depot.parked_bytes(), depot.entries()), (0, 0));
    assert_eq!(pool.reserved(), 0);
    depot.retire();
    assert_eq!(pool.reserved(), 0);
}

/// Verifies smallest-fit carrier selection, oversize filtering, governed
/// reservation handoff, global LRU eviction across all bin families, and
/// `trim_to(0)` / `clear()` settlement.
#[test]
fn region_depot_smallest_fit_oversize_alignment_and_handoff_invariants() {
    assert_depot_smallest_fit_and_oversize_policy();
    assert_depot_governed_lru_handoff_and_clear();
}

/// Empty `Vec<u64>` checkouts reuse buffers parked with an initialized
/// length (cleared, same allocation), moving the charge from the depot to the
/// caller's reservation without a gap and settling to zero.
#[test]
fn empty_u64_checkout_reuses_parked_initialized_buffer_with_exact_charge() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    let parked = vec![9_u64; 8_192];
    let (ptr, cap_bytes) = (parked.as_ptr(), parked.capacity() * size_of::<u64>());
    depot.put_initialized_u64_vec(parked);
    assert_eq!(
        pool.reserved(),
        cap_bytes,
        "parked buffer stays charged to the depot"
    );
    let mut res = TrackedReservation::new("u64_empty_checkout", &pool);
    let vec = depot
        .try_take_vec_admitting::<u64>(8_192, &mut res)
        .expect("checkout");
    assert_eq!(vec.as_ptr(), ptr, "initialized buffer reused");
    assert!(vec.is_empty());
    assert_eq!(res.reserved(), vec.capacity() * size_of::<u64>());
    assert_eq!(
        pool.reserved(),
        res.reserved(),
        "depot charge released after admission"
    );
    drop((vec, res));
    depot.trim();
    assert_eq!(pool.reserved(), 0);
}

/// Eight overlapping page-aligned 36 KiB `T1` leases planned against a
/// half-grant of eight such leases stay within it after a warm 68 KiB buffer
/// is parked in an isolated depot: the warm buffer is never reused for the
/// smaller lease (which would charge 68 + 7 x 36 KiB, past the half-grant),
/// stays parked through the bounded checkouts, and is still retrievable
/// afterwards; every charge is released.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn warm_depot_t1_leases_stay_within_half_grant() {
    use super::PooledInitializedU64;
    let region = Arc::new(RegionDepot::with_max_bytes(4 << 20));
    let (lease_bytes, workers) = (9 * REGION_MIN, 8_usize);
    let half_grant = workers * lease_bytes;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 * half_grant));
    let warm_words = (2 * lease_bytes - REGION_MIN) / 8;
    let warm = vec![7_u64; warm_words];
    let warm_ptr = warm.as_ptr();
    region.put_initialized_u64_vec(warm);
    let leases: Vec<_> = (0..workers)
        .map(|w| {
            PooledInitializedU64::try_take(
                Arc::clone(&region),
                lease_bytes / 8,
                format!("t1[{w}]"),
                &pool,
            )
        })
        .collect::<DataFusionResult<_>>()
        .expect("every planned lease is admitted");
    assert!(
        pool.reserved() <= half_grant,
        "{} > {half_grant}",
        pool.reserved()
    );
    for lease in &leases {
        assert!(lease.buf.len() >= lease_bytes / 8);
        assert!(lease.buf.capacity() * 8 <= lease_bytes);
        assert_ne!(lease.buf.as_ptr(), warm_ptr, "warm 68 KiB buffer reused");
    }
    assert_eq!(region.entries(), 1, "warm buffer stays parked");
    drop(leases);
    assert_eq!(pool.reserved(), 0);
    let back = region
        .try_take_initialized_u64_bounded(warm_words, warm_words * 8)
        .expect("warm buffer retrievable");
    assert_eq!(back.as_ptr(), warm_ptr);
    assert!(
        back.iter().all(|&w| w == 7),
        "parked warm buffer kept dirty"
    );
}

/// Production `T1` and [`SlabDepot`] parking lands in the governed Oracle
/// root's one depot, including through a [`RegionDepot::for_pool`] handle,
/// and the parked bytes stay charged on the root after every query
/// reservation settles to zero.
///
/// [`SlabDepot`]: crate::oracle::engine::block_store::SlabDepot
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn governed_root_keeps_parked_t1_and_slabs_charged_after_queries_settle() {
    use crate::oracle::engine::block_store::SlabDepot;
    let (root, pool) = crate::resources::GovernedMemoryRoot::view_for_test(64 << 20);
    let depot = root.region_depot();
    let (_, wrapped) = RegionDepot::for_pool(Arc::clone(&pool));
    assert!(Arc::ptr_eq(&RegionDepot::governing(&pool), depot));
    assert!(Arc::ptr_eq(&RegionDepot::governing(&wrapped), depot));
    let t1 =
        super::PooledInitializedU64::try_take(RegionDepot::governing(&pool), 64 << 10, "t1", &pool)
            .expect("t1 lease");
    let t1_bytes = t1.buf.capacity() * 8;
    drop(t1);
    assert_eq!(pool.reserved(), 0);
    assert_eq!(depot.parked_bytes(), t1_bytes);
    assert_eq!(
        root.reserved(),
        t1_bytes,
        "parked T1 stays charged on the root"
    );
    let slabs = SlabDepot::new(&pool);
    let (scratch, res) = slabs
        .checkout_scratch(128 << 10, "scratch", &pool)
        .expect("scratch");
    let scratch_bytes = scratch.capacity() * 8;
    slabs.checkin(scratch, res);
    drop(slabs);
    assert_eq!(pool.reserved(), 0);
    assert_eq!(depot.parked_bytes(), t1_bytes + scratch_bytes);
    assert_eq!(root.reserved(), depot.parked_bytes());
    assert_eq!(depot.trim(), t1_bytes + scratch_bytes);
    assert_eq!(root.reserved(), 0);
}

/// Another reservation on the same root trims parked buffers, oldest first
/// and only as far as its growth needs, before the root refuses it; a final
/// refusal holds nothing, and dropping the root frees the depot.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn governed_root_reclaims_parked_buffers_before_refusing_and_drops_to_zero() {
    const MIB: usize = 1 << 20;
    let (root, pool) = crate::resources::GovernedMemoryRoot::view_for_test(64 * MIB);
    let depot = Arc::clone(root.region_depot());
    for _ in 0..4 {
        depot.put_initialized_u64_vec(vec![0_u64; 2 * MIB / 8]);
    }
    assert_eq!((depot.parked_bytes(), root.reserved()), (8 * MIB, 8 * MIB));
    let mut occupant = TrackedReservation::new("occupant", &pool);
    occupant.sync_exact(56 * MIB).expect("fits beside parked");
    assert_eq!(depot.parked_bytes(), 8 * MIB, "no reclaim while it fits");
    occupant
        .sync_exact(59 * MIB)
        .expect("reclaims parked bytes");
    assert_eq!(depot.parked_bytes(), 4 * MIB, "trims only the deficit");
    assert_eq!(root.reserved(), 63 * MIB);
    occupant.sync_exact(64 * MIB).expect("reclaims the rest");
    assert_eq!((depot.parked_bytes(), root.reserved()), (0, 64 * MIB));
    assert!(matches!(
        occupant.sync_exact(64 * MIB + 1),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(root.reserved(), 64 * MIB, "a refusal holds nothing");
    drop(occupant);
    assert_eq!(root.reserved(), 0);
    depot.put_initialized_u64_vec(vec![0_u64; 2 * MIB / 8]);
    assert_eq!(root.reserved(), 2 * MIB);
    let weak = Arc::downgrade(&depot);
    drop((depot, pool, root));
    assert!(
        weak.upgrade().is_none(),
        "dropping the root frees parked buffers"
    );
}

/// A return the governed half-pool budget refuses counts one pressure
/// rejection and no eviction, while a retired depot's refusal stays an
/// eviction.
#[test]
fn pressure_rejections_are_counted_apart_from_evictions() {
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    let (depot, pool) = RegionDepot::for_pool(raw);
    let mut held = TrackedReservation::new("held", &pool);
    held.sync_exact(32 << 10).expect("half the pool");
    depot.put(Vec::<u8>::with_capacity(8 << 10));
    assert_eq!((depot.pressure_rejections(), depot.evictions()), (1, 0));
    drop(held);
    depot.retire();
    depot.put(Vec::<u8>::with_capacity(8 << 10));
    assert_eq!((depot.pressure_rejections(), depot.evictions()), (1, 1));
    assert_eq!((depot.entries(), pool.reserved()), (0, 0));
}

/// Pass 1 `u64` checkout admits exact fits after the depot charge, then refuses.
#[test]
fn initialized_u64_checkout_admits_exact_fit_and_refuses_overflow() {
    let (depot, pool) = RegionDepot::for_pool(Arc::new(GreedyMemoryPool::new(8 << 20)));
    depot.put_initialized_u64_vec(vec![0_u64; 1 << 17]);
    let mut res: [_; 4] = std::array::from_fn(|_| TrackedReservation::new("pass1", &pool));
    assert!(res[0].sync_exact((7 << 20) - 4_104).is_ok());
    let mut take = |words, i: usize| depot.try_take_initialized_u64_vec(words, &mut res[i]);
    assert!(take(1 << 17, 1).is_ok() && depot.allocs() == 0);
    assert!(take(513, 2).expect("unrounded fallback").capacity() >= 513);
    assert!(take(513, 3).is_err() && pool.reserved() == 8 << 20);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Undersized-buffer elements batched after a parked buffer drop unlocked.
#[test]
fn put_vecs_drops_undersized_elements_outside_the_lock() {
    /// Asserts the depot lock is free, then re-enters the depot.
    struct Reenter(Arc<RegionDepot>);
    impl Drop for Reenter {
        fn drop(&mut self) {
            assert!(self.0.state.try_lock().is_ok(), "dropped under the lock");
            self.0.put(Vec::with_capacity(REGION_MIN));
        }
    }
    let (depot, _pool) = RegionDepot::for_pool(Arc::new(GreedyMemoryPool::new(64 << 20)));
    let undersized = vec![Reenter(Arc::clone(&depot))];
    depot.put_vecs([Vec::with_capacity(REGION_MIN), undersized]);
    assert_eq!(depot.entries(), 2);
}
