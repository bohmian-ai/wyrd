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
    MAX_OWNER_REGION_BYTES, PooledBytes, PooledVec, REGION_MIN, RegionDepot, RetainedBatchStream,
    RetainedBatches, TrackedReservation, UNKNOWN_POOL_FALLBACK_GRANT_BYTES, count_reservation_work,
    estimate_flat_tag_table_bytes,
};
use crate::oracle::fused::memory::{MergePhaseGrant, OwnerRegionShare};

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

/// Verifies [`RegionDepot`] reuses the exact resident backing allocation
/// across `take`/`put` cycles, enforces oldest-first global LRU eviction
/// across size classes within its byte cap, drops oversized returns without
/// evicting resident buffers, and settles [`TrackedReservation`] to zero on
/// drop and OOM through [`PooledBytes`] and [`PooledVec`].
#[test]
fn region_depot_reuses_resident_buffers_and_respects_budget_eviction() {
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

    // 3. RAII PooledBytes & PooledVec charge TrackedReservation while live and
    // settle pool.reserved() to 0 on drop and OOM.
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

    // 4. Non-power-of-two buffers >= REGION_MIN park in their floor class, while
    // a tight pool's bounded lease never hands out an oversized buffer.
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

    // 5. Replacement growth pre-admits simultaneous old + new overlap peak
    // (4 KiB + 8 KiB = 12 KiB) and reconciles back down to 8 KiB after parking old.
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

/// Verifies [`RegionDepot`] reuses compatible backing storage across
/// distinct key types (same `(align, size)` and larger-multiple-to-smaller
/// with matching alignment), enforces nearby-class near-fit (`<= 1/8`
/// slack) and covering-region (`<= 4x`) boundaries, respects alignment
/// isolation, evicts oldest entries under pressure, accounts for live
/// overlap on replacement growth, and transfers reservations cleanly
/// (falling back to exact allocation when a tight pool cannot cover a
/// larger parked region).
#[test]
fn region_depot_reuses_compatible_storage_across_key_types() {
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

    // 3. Nearby-class (`c.saturating_sub(1)..=(c + 1)`) near-fit (<= 1/8)
    //    and covering-region (<= 4x within `c + 1`) boundaries, plus
    //    rejection beyond `c + 1`.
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

    // Park a 16 KiB slab (class 2) and ask for 4 KiB (class 0 -> searches 0..=1):
    // class 2 is past c + 1 -> MUST NOT reuse 16 KiB.
    let cap_depot = RegionDepot::with_max_bytes(256 * 1024);
    let b16 = cap_depot.take(16 * 1024);
    let b16_ptr = b16.as_ptr() as usize;
    cap_depot.put(b16);
    let fresh_4k = cap_depot.take(4 * 1024);
    assert_ne!(
        fresh_4k.as_ptr() as usize,
        b16_ptr,
        "4 KiB ask must not search beyond class c + 1"
    );
    assert_eq!(fresh_4k.capacity(), 4 * 1024);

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

    // 5. Fit-before-recharge under PooledVec + replacement live overlap:
    //    - Taking a 4 KiB lease when a 12 KiB covering slab is parked fits
    //      the slab down to 4 KiB before charging a tight 4 KiB pool.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
    {
        let leased = PooledVec::<u8>::try_take(&fit_depot, 4 * 1024, "fit_4k", &tight_pool)
            .expect("fitted covering region must fit inside 4 KiB pool");
        assert_eq!(leased.capacity(), 4 * 1024);
        assert_eq!(leased.reserved_bytes(), 4 * 1024);
        assert_eq!(tight_pool.reserved(), 4 * 1024);
    }
    assert_eq!(tight_pool.reserved(), 0);

    //    - Replacement growth pre-admits `old + next` live overlap (4 + 8 = 12 KiB)
    //      and fails cleanly in an 8 KiB pool while succeeding in a 12 KiB pool.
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

    // 6. Pressure eviction across aligned buckets stays within max_bytes.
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
        let tc = RegionDepot::take_class_of(sz).expect("valid take class");
        let pc = RegionDepot::park_class_of(sz).expect("valid park class");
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

/// Realistic-scale contract covering byte-governed memory reclaim, depot
/// pressure trim, layout-aware engine ingest sizing, dense u32 eligibility,
/// and partition budget packing.
#[test]
fn byte_governed_memory_depot_and_engine_ingest_contract() {
    use crate::oracle::hash_partition::{
        PARTITION_SLICE_BYTES, PartitionPlan, SubSplitFilter, batch_region_bytes,
        pack_partitions_within_budget, t1_open_bytes_with_default,
    };
    use crate::oracle::vortex_engine::agg_state::AggKind;
    use crate::oracle::vortex_engine::german_str::StrArena;
    use crate::oracle::vortex_engine::ingest::{
        DenseU32Table, WorkerKeyState, l2_max_entries_for_budget,
    };
    use crate::oracle::vortex_engine::partitions::ScatterSpec;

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

    // 3. Layout-aware L2 capacity scales past 16,384 under large grants, respects
    //    real pooled worker grant budgeting, and executes constrained-grant
    //    disk-backed spill + production refill with exact group & count recovery.
    assert!(l2_max_entries_for_budget(4, 1, 16, 16 << 20) > 16_384);
    assert!(t1_open_bytes_with_default(512 << 10, 30_000, 32) <= PARTITION_SLICE_BYTES);
    let scatter = ScatterSpec::build(&aggs);
    let arena = StrArena::default();
    let spill_raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    let (spill_depot, spill_pool) = RegionDepot::for_pool(spill_raw);
    let scratch_dir = tempfile::tempdir().expect("scratch dir");
    let scratch_ledger = wyrd_runtime::resources::ByteLedger::new(16 << 20);
    let (spill_factory, _lazy_disk) =
        crate::oracle::spill::charged_spill_factory(scratch_dir.path(), 8 << 20, &scratch_ledger)
            .expect("charged spill factory");
    let disk_manager = Arc::new(
        datafusion::execution::disk_manager::DiskManagerBuilder::default()
            .with_temp_file_factory(spill_factory)
            .build()
            .expect("disk manager"),
    );
    let plan = PartitionPlan::with_bits(3);
    let mut state = WorkerKeyState::<u32>::new_with_plan_and_depot(
        &aggs,
        &scatter,
        Some(&spill_pool),
        Some(Arc::clone(&spill_depot)),
        plan,
    )
    .expect("pooled worker state")
    .with_disk_manager(Arc::clone(&disk_manager));
    let mut expected_counts = std::collections::HashMap::<u32, u64>::new();
    for row in 0..20_000u64 {
        let k = (row % 6_000) as u32;
        let h = u64::from(k).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        state.ingest_count_only_row(k, h, &aggs, &[], &arena);
        *expected_counts.entry(k).or_insert(0) += 1;
        assert!(spill_pool.reserved() <= 64 << 10);
    }
    assert!(
        state.spilled_bytes() > 0 && state.spilled_records() > 0,
        "constrained-grant ingest must spill blocks to disk"
    );
    assert!(
        scratch_ledger.used() > 0,
        "spill must charge the process scratch ledger"
    );
    let mut finished = state.finish(0, &aggs).expect("production finish");
    let spill = finished.spill.take().expect("sealed spill run");

    // 3a. Drive spilled COUNT(*) recovery through real production merge refill
    //     (including bounded group capacity + 8-way recursive subdivision).
    {
        use arrow::array::{ArrayRef, Int64Array, UInt32Array};
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::common::hash_utils::LocalByteHasher;

        use crate::oracle::vortex_engine::agg_state::AggregateOutputMode;
        use crate::oracle::vortex_engine::german_str::{BYTE_HASHER_SEED, StrStore};
        use crate::oracle::vortex_engine::memory::IngestReservationPool;
        use crate::oracle::vortex_engine::merge::{
            MergeContext, execute_merge_partition_at_with_max_groups,
        };
        use crate::oracle::vortex_engine::partitions::PartitionInput;
        use crate::oracle::vortex_engine::top_k::BorrowedSortVal;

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
        for p in 0..plan.num_partitions() {
            let inp = PartitionInput::<u32> {
                flushed: std::mem::take(&mut finished.flushed[p]),
                scattered: std::mem::take(&mut finished.scattered[p]),
                spills: vec![Arc::clone(&spill)],
                null_acc: None,
            };
            let batches = execute_merge_partition_at_with_max_groups(
                (p, plan.radix_shift()),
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
    }
    drop(spill);
    drop(finished);
    spill_depot.trim();
    assert_eq!(spill_pool.reserved(), 0);
    assert_eq!(scratch_ledger.used(), 0);

    // 3b. Drive spilled inline-in-key COUNT(*) + SUM(i64) AND typed scatter
    //     columns (TAG_SCATTER_COLS) through real production merge refill.
    {
        use arrow::array::{ArrayRef, Int64Array, UInt32Array};
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::common::hash_utils::LocalByteHasher;

        use crate::oracle::vortex_engine::agg_state::{
            AggregateOutputMode, NullableVec, TypedScatterCol,
        };
        use crate::oracle::vortex_engine::german_str::{BYTE_HASHER_SEED, StrStore};
        use crate::oracle::vortex_engine::key_layout::{FixedKeySchema, GroupKey, KeyLayout};
        use crate::oracle::vortex_engine::memory::IngestReservationPool;
        use crate::oracle::vortex_engine::merge::{
            MergeContext, execute_merge_partition_at_with_max_groups,
        };
        use crate::oracle::vortex_engine::partitions::{PartitionInput, PartitionScatter};
        use crate::oracle::vortex_engine::top_k::BorrowedSortVal;

        let sum_aggs = [
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 1,
                input_type: DataType::Int64,
                output_type: DataType::Int64,
                input_nullable: false,
            },
        ];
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

        let mut inline_state = WorkerKeyState::<u128>::new_with_plan_and_depot(
            &sum_aggs,
            &inline_scatter,
            Some(&spill_pool),
            Some(Arc::clone(&spill_depot)),
            plan,
        )
        .expect("inline worker")
        .with_disk_manager(Arc::clone(&disk_manager));
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut expected_inline = std::collections::HashMap::<u32, (i64, i64)>::new();
        let mut part_bufs: Vec<Vec<u128>> = vec![Vec::new(); plan.num_partitions()];
        for row in 0..6_000u64 {
            let k = (row % 500) as u32;
            let val = i64::try_from((row % 53) + 1).expect("fits") - 20;
            let pure_k = u128::from(k);
            let h = pure_k.hash_key(&StrStore::single(&[], &[]), &hasher);
            let p = plan.partition_for_hash(h);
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
        let mut inline_fin = inline_state.finish(0, &sum_aggs).expect("inline finish");
        let inline_spill = inline_fin.spill.take().expect("inline spill");
        let merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let mut tracked = TrackedReservation::new("contract_inline_merge", &merge_pool);
        let store = StrStore::single(&[], &[]);
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::UInt32, false),
            Field::new("cnt", DataType::Int64, false),
            Field::new("sum", DataType::Int64, true),
        ]));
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
        for p in 0..plan.num_partitions() {
            let inp = PartitionInput::<u128> {
                flushed: std::mem::take(&mut inline_fin.flushed[p]),
                scattered: std::mem::take(&mut inline_fin.scattered[p]),
                spills: vec![Arc::clone(&inline_spill)],
                null_acc: None,
            };
            let batches = execute_merge_partition_at_with_max_groups(
                (p, plan.radix_shift()),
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
            for batch in &batches {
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
                    actual_inline.insert(ks.value(i), (cs.value(i), ss.value(i)));
                }
            }
        }
        assert_eq!(actual_inline, expected_inline);
        drop(inline_spill);
        drop(inline_fin);

        // Typed scatter columns (TAG_SCATTER_COLS) through real production merge refill.
        let typed_scatter = ScatterSpec::build(&sum_aggs);
        assert!(!typed_scatter.cols.is_empty());
        let mut typed_store = crate::oracle::vortex_engine::ingest::spill::SpillStore::<u32>::new(
            &disk_manager,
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
        let typed_ctx = MergeContext {
            scatter_spec: &typed_scatter,
            ..merge_ctx
        };
        let typed_batches = execute_merge_partition_at_with_max_groups(
            (0, plan.radix_shift()),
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
        for batch in &typed_batches {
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
                actual_typed.insert(ks.value(i), (cs.value(i), ss.value(i)));
            }
        }
        assert_eq!(actual_typed, expected_typed);
        drop(tracked);
        assert_eq!(merge_pool.reserved(), 0);
        spill_depot.trim();
        assert_eq!(spill_pool.reserved(), 0);
        assert_eq!(scratch_ledger.used(), 0);
    }

    // 4. Real CancellationToken mid-spill aborts production ingest/finish,
    //    deletes the spill file, and releases 100% of governed memory & scratch.
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut cancel_state = WorkerKeyState::<u32>::new_with_plan_and_depot(
        &aggs,
        &scatter,
        Some(&spill_pool),
        Some(Arc::clone(&spill_depot)),
        plan,
    )
    .expect("cancel worker state")
    .with_disk_manager(disk_manager)
    .with_cancel(cancel.clone());
    for row in 0..16_000u64 {
        let k = (row % 5_000) as u32;
        let h = u64::from(k).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        cancel_state.ingest_count_only_row(k, h, &aggs, &[], &arena);
        assert!(spill_pool.reserved() <= 64 << 10);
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
    spill_depot.trim();
    assert_eq!(spill_pool.reserved(), 0);
    assert_eq!(scratch_ledger.used(), 0);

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

    // 6. Partition batch packing and sub-split routing stay within budget.
    let two = batch_region_bytes(3200, 16, 0);
    let mut packed = Vec::new();
    pack_partitions_within_budget(&[1600, 1600, 1600, 1600], 16, 0, two, &mut packed);
    assert_eq!(packed.len(), 2);
    let root = SubSplitFilter::root_with_limit(11, 64);
    assert!(root.can_refine());
}
