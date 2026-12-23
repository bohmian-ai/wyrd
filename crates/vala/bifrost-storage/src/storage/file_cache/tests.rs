//! Unit tests for [`super::ImmutableFileCache`].

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use uuid::Uuid;
use wyrd_spec::DataTenantId;

use super::{
    CacheAdmissionError, CacheAdmissionOutcome, CacheOutcome, ChargedEntry, ColumnDict,
    ColumnDictKey, DemandedGranules, FlatDict, FlatDictKey, GranuleStats, ImmutableFileCache,
    ObjectIdentity, PreparedColumnStats, PreparedFileIndex, PreparedIndexKey, StatScalar,
    UnwrappedSegment, UnwrappedSegmentKey, flat_dict::VARBIN_ARRAY_BUILD_COUNT,
};

/// Creates a fresh synthetic tenant identifier for unit tests.
fn tenant() -> DataTenantId {
    DataTenantId::new(Uuid::now_v7()).expect("valid tenant id")
}

/// Verifies tenant isolation for unwrapped segments and prepared file indexes.
///
/// # Panics
///
/// Panics if one tenant's entry is served to the other.
fn assert_segment_and_index_tenant_isolation(
    cache: &ImmutableFileCache,
    tenant_a: DataTenantId,
    tenant_b: DataTenantId,
    obj: ObjectIdentity,
) {
    // 1. Layer-1 unwrapped segment
    let seg_a = cache
        .get_or_insert_unwrapped_segment(
            UnwrappedSegmentKey {
                tenant_id: tenant_a,
                object: obj,
                segment_id: 7,
            },
            64,
            || -> Result<_, ()> {
                Ok(UnwrappedSegment {
                    bytes: vortex::buffer::ByteBuffer::copy_from(b"tenant-a-segment"),
                })
            },
        )
        .expect("admit a");
    assert!(seg_a.is_cached());
    assert!(
        cache
            .get_unwrapped_segment(&UnwrappedSegmentKey {
                tenant_id: tenant_b,
                object: obj,
                segment_id: 7,
            })
            .is_none(),
        "tenant B must never observe tenant A's unwrapped segment"
    );

    // 2. Prepared index
    let idx_a = cache
        .get_or_insert_prepared_index(
            PreparedIndexKey {
                tenant_id: tenant_a,
                object: obj,
            },
            256,
            || -> Result<_, ()> {
                Ok(PreparedFileIndex {
                    row_count: 8_192,
                    granule_rows: 8_192,
                    columns: vec![PreparedColumnStats {
                        col_id: 0,
                        file_stats: GranuleStats {
                            row_range: (0, 8_192),
                            min: Some(StatScalar::I64(1)),
                            max: Some(StatScalar::I64(100)),
                            non_null: Some(8_192),
                            null_count: Some(0),
                            nan_count: Some(0),
                            sum_i128: Some(42_000),
                            sum_overflow: false,
                            dict_code_range: None,
                            exact: true,
                        },
                        granules: DemandedGranules::default(),
                    }],
                })
            },
        )
        .expect("idx a");
    assert!(idx_a.is_cached());
    assert!(
        cache
            .get_prepared_index(&PreparedIndexKey {
                tenant_id: tenant_b,
                object: obj,
            })
            .is_none(),
        "tenant B must never observe tenant A's prepared index"
    );
}

/// Verifies tenant isolation for flat dictionaries.
fn assert_flat_dict_tenant_isolation(
    cache: &ImmutableFileCache,
    tenant_a: DataTenantId,
    tenant_b: DataTenantId,
    obj: ObjectIdentity,
) {
    // 3. FlatDict
    let dict_a = cache
        .get_or_insert_flat_dict(
            FlatDictKey::logical(tenant_a, obj, 3, 0),
            128,
            || -> Result<_, ()> {
                Ok(FlatDict {
                    offsets: vortex::buffer::Buffer::<u32>::from(vec![0, 0, 5]),
                    bytes: b"alpha".to_vec(),
                    is_sorted: true,
                    empty_code: Some(0),
                    is_binary: false,
                })
            },
        )
        .expect("dict a");
    assert!(dict_a.is_cached());
    assert_eq!(dict_a.value().get_bytes(1), Some(b"alpha".as_slice()));
    assert_eq!(dict_a.value().byte_len(1), Some(5));
    assert!(
        cache
            .get_flat_dict(&FlatDictKey::logical(tenant_b, obj, 3, 0))
            .is_none(),
        "tenant B must never observe tenant A's FlatDict"
    );
}

/// Verifies that two tenants with identical object identities, segment ids,
/// and column ids never share or see one another's cached entries in any
/// entry class.
#[test]
fn two_tenant_cache_isolation_across_all_entry_classes() {
    let oracle = crate::resources::OracleResources::for_test();
    let cache = ImmutableFileCache::new(8 << 20, Some(oracle.metadata()));
    let tenant_a = tenant();
    let tenant_b = tenant();
    let obj = ObjectIdentity::from_path("warehouse/hits/part-000.vortex", Some("v1"));

    assert_segment_and_index_tenant_isolation(&cache, tenant_a, tenant_b, obj);
    assert_flat_dict_tenant_isolation(&cache, tenant_a, tenant_b, obj);
    cache.clear();
}

/// Verifies that a rewritten object at the same path never serves the bytes
/// cached for its earlier version: the new version misses, builds once, and
/// the earlier entry stays keyed to its own version.
///
/// # Panics
/// Panics when the new version hits the stale entry, skips its build, or
/// either version reads the other's bytes.
#[test]
fn rewritten_object_version_misses_the_stale_entry() {
    let oracle = crate::resources::OracleResources::for_test();
    let cache = ImmutableFileCache::new(8 << 20, Some(oracle.metadata()));
    let tenant_id = tenant();
    let path = "warehouse/hits/part-000.vortex";
    let key = |version| UnwrappedSegmentKey {
        tenant_id,
        object: ObjectIdentity::from_path(path, Some(version)),
        segment_id: 7,
    };
    let segment = |bytes: &[u8]| UnwrappedSegment {
        bytes: vortex::buffer::ByteBuffer::copy_from(bytes),
    };
    let v1 = cache
        .get_or_insert_unwrapped_segment(key("v1"), 64, || -> Result<_, ()> {
            Ok(segment(b"version-one"))
        })
        .expect("admit v1");
    assert!(v1.is_cached());
    assert!(
        cache.get_unwrapped_segment(&key("v2")).is_none(),
        "a rewritten object must not hit the entry cached for its earlier version"
    );

    let builds = AtomicUsize::new(0);
    let v2 = cache
        .get_or_insert_unwrapped_segment(key("v2"), 64, || -> Result<_, ()> {
            builds.fetch_add(1, Ordering::SeqCst);
            Ok(segment(b"version-two"))
        })
        .expect("admit v2");
    assert!(v2.is_cached());
    assert_eq!(
        builds.load(Ordering::SeqCst),
        1,
        "the new version builds once"
    );
    let read = |version| {
        cache
            .get_unwrapped_segment(&key(version))
            .expect("each version stays cached")
            .value()
            .bytes
            .as_slice()
            .to_vec()
    };
    assert_eq!(read("v1"), b"version-one");
    assert_eq!(read("v2"), b"version-two");
    drop((v1, v2));
    cache.clear();
}

/// Drains all available metadata budget from `oracle` and verifies `cache`
/// falls back cleanly to [`CacheOutcome::Uncached`] without leaking pool bytes.
fn assert_exhausted_pool_falls_back_uncached(
    oracle: &crate::resources::OracleResources,
    cache: &ImmutableFileCache,
    tenant_id: DataTenantId,
    obj: ObjectIdentity,
    idle: usize,
) {
    let mut drain = Vec::new();
    for step in [1 << 20, 4_096, 256] {
        while let Ok(lease) = oracle.metadata().try_reserve_metadata(step) {
            drain.push(lease);
        }
    }
    let oom_fallback = cache
        .get_or_insert_unwrapped_segment(
            UnwrappedSegmentKey {
                tenant_id,
                object: obj,
                segment_id: 3,
            },
            512,
            || -> Result<_, ()> {
                Ok(UnwrappedSegment {
                    bytes: vortex::buffer::ByteBuffer::copy_from(b"oom-fallback"),
                })
            },
        )
        .expect("oom fallback succeeds");
    assert!(
        matches!(oom_fallback, CacheOutcome::Uncached(_)),
        "exhausted MemoryPool must fall back to Uncached"
    );
    assert!(cache.stats()[0].refusals >= 2);
    drop(drain);
    let used = oracle
        .snapshot()
        .expect("snapshot")
        .oracle_memory_used_bytes;
    assert_eq!(
        used, idle,
        "pool reserved bytes must return to 0 delta after releasing all reservations"
    );
}

/// Verifies reserve-before-allocate OOM refusal falls back cleanly to
/// uncached execution, borrower-held reservations stay charged across
/// eviction, and pool reserved bytes return strictly to idle (`0` delta)
/// once cleared and all borrowers drop.
#[test]
fn oom_refusal_falls_back_uncached_and_returns_pool_reserved_to_zero() {
    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();

    let cache = ImmutableFileCache::new(1_024, Some(oracle.metadata()));
    let t = tenant();
    let obj = ObjectIdentity::from_path("warehouse/oom/part-000.vortex", None);

    // 1. Entry larger than unified budget is refused and falls back uncached
    //    without leaking any pool reservation.
    let oversized = cache
        .get_or_insert_unwrapped_segment(
            UnwrappedSegmentKey {
                tenant_id: t,
                object: obj,
                segment_id: 1,
            },
            4_096,
            || -> Result<_, ()> {
                Ok(UnwrappedSegment {
                    bytes: vortex::buffer::ByteBuffer::copy_from(b"oversized"),
                })
            },
        )
        .expect("uncached fallback succeeds");
    assert!(
        matches!(oversized, CacheOutcome::Uncached(_)),
        "oversized entry must fall back to Uncached"
    );
    assert_eq!(used(), idle, "refused admission must reserve 0 bytes");

    // 2. Admit a 512-byte entry and hold a borrower reference across clear().
    let admitted = cache
        .get_or_insert_unwrapped_segment(
            UnwrappedSegmentKey {
                tenant_id: t,
                object: obj,
                segment_id: 2,
            },
            512,
            || -> Result<_, ()> {
                Ok(UnwrappedSegment {
                    bytes: vortex::buffer::ByteBuffer::copy_from(b"resident"),
                })
            },
        )
        .expect("admitted");
    let borrower = match admitted {
        CacheOutcome::Cached(entry) => entry,
        CacheOutcome::Uncached(_) => panic!("512B entry must be cached"),
    };
    let actual_charge = borrower.retained_bytes();
    assert_eq!(
        actual_charge,
        borrower.value().retained_bytes(),
        "charged bytes must equal exact retained bytes of the built segment"
    );
    assert_eq!(used(), idle + actual_charge);

    // Clearing the cache removes the map's Arc, but the borrower still holds
    // the MetadataReservation so the pool stays charged until drop(borrower).
    cache.clear();
    assert_eq!(
        used(),
        idle + actual_charge,
        "borrower-held reservation must remain charged after eviction"
    );
    drop(borrower);
    assert_eq!(
        used(),
        idle,
        "pool reserved bytes must return to idle (0 delta) after last borrower drops"
    );

    // 3. Exhaust the underlying MemoryPool directly and verify cache refuses
    //    gracefully with Uncached fallback and zero leak.
    assert_exhausted_pool_falls_back_uncached(&oracle, &cache, t, obj, idle);
}

/// Verifies that 8 concurrent threads missing the same key coalesce onto
/// a single leader computation (`build_calls == 1`) and receive the exact
/// same `Arc<ChargedEntry>`, and that a leader error wakes waiters cleanly
/// without deadlocking.
#[test]
fn concurrent_single_flight_coalesces_misses_and_recovers_on_error() {
    let oracle = crate::resources::OracleResources::for_test();
    let cache = Arc::new(ImmutableFileCache::new(8 << 20, Some(oracle.metadata())));
    let t = tenant();
    let obj = ObjectIdentity::from_path("warehouse/sf/part-000.vortex", None);
    let key = UnwrappedSegmentKey {
        tenant_id: t,
        object: obj,
        segment_id: 42,
    };

    let threads = 8_usize;
    let start = Arc::new(Barrier::new(threads));
    let build_calls = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(threads);

    for _ in 0..threads {
        let cache = Arc::clone(&cache);
        let start = Arc::clone(&start);
        let build_calls = Arc::clone(&build_calls);
        handles.push(thread::spawn(move || {
            start.wait();
            cache
                .get_or_insert_unwrapped_segment(key, 256, || -> Result<_, &'static str> {
                    build_calls.fetch_add(1, Ordering::SeqCst);
                    thread::sleep(std::time::Duration::from_millis(25));
                    Ok(UnwrappedSegment {
                        bytes: vortex::buffer::ByteBuffer::copy_from(b"single-flight-ok"),
                    })
                })
                .expect("single-flight succeeds")
        }));
    }

    let mut first_ptr: Option<*const super::ChargedEntry<UnwrappedSegment>> = None;
    for handle in handles {
        let outcome = handle.join().expect("thread joined");
        let entry = match outcome {
            CacheOutcome::Cached(entry) => entry,
            CacheOutcome::Uncached(_) => panic!("single-flight entry must be cached"),
        };
        let ptr = Arc::as_ptr(&entry);
        match first_ptr {
            None => first_ptr = Some(ptr),
            Some(expected) => assert_eq!(ptr, expected, "all waiters must share leader Arc"),
        }
    }
    assert_eq!(
        build_calls.load(Ordering::SeqCst),
        1,
        "single-flight must execute builder exactly once across {threads} concurrent misses"
    );
    let stats = cache.stats()[0];
    assert_eq!(stats.misses, 1);
    assert!(stats.coalesced + stats.hits >= (threads - 1) as u64);

    // Leader failure recovery: erroring leader cleans up in-flight slot so
    // a subsequent call succeeds cleanly.
    let err_key = UnwrappedSegmentKey {
        tenant_id: t,
        object: obj,
        segment_id: 99,
    };
    let failed: Result<CacheOutcome<UnwrappedSegment>, &'static str> =
        cache.get_or_insert_unwrapped_segment(err_key, 128, || Err("transient io failure"));
    assert_eq!(failed.unwrap_err(), "transient io failure");
    let recovered = cache
        .get_or_insert_unwrapped_segment(err_key, 128, || -> Result<_, &'static str> {
            Ok(UnwrappedSegment {
                bytes: vortex::buffer::ByteBuffer::copy_from(b"recovered"),
            })
        })
        .expect("retry after leader error must succeed");
    assert!(recovered.is_cached());
}

/// Proves that concurrent distinct keys cannot exceed the unified cache
/// ceiling because `in_flight_bytes + resident_bytes` is reserved
/// atomically before starting each build and decremented via RAII on
/// completion or failure.
#[test]
fn concurrent_distinct_keys_never_exceed_unified_ceiling() {
    let oracle = crate::resources::OracleResources::for_test();
    let budget_cap = 1_024_usize;
    let cache = Arc::new(ImmutableFileCache::new(budget_cap, Some(oracle.metadata())));
    let t = tenant();
    let obj = ObjectIdentity::from_path("warehouse/inflight/part-000.vortex", None);

    let keys: Vec<UnwrappedSegmentKey> = (0_u32..6)
        .map(|seg| UnwrappedSegmentKey {
            tenant_id: t,
            object: obj,
            segment_id: seg,
        })
        .collect();

    // Each key estimates 600 B (> half of 1024 B budget), so at most 1
    // concurrent leader can be admitted into the cache at a time.
    let barrier = Arc::new(Barrier::new(keys.len()));
    let max_observed = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(keys.len());
    for key in keys {
        let cache = Arc::clone(&cache);
        let barrier = Arc::clone(&barrier);
        let max_observed = Arc::clone(&max_observed);
        handles.push(thread::spawn(move || {
            barrier.wait();
            let outcome = cache
                .get_or_insert_unwrapped_segment(key, 600, || -> Result<_, ()> {
                    let (resident, in_flight) = cache.accounted_bytes();
                    max_observed.fetch_max(resident + in_flight, Ordering::SeqCst);
                    thread::sleep(std::time::Duration::from_millis(15));
                    Ok(UnwrappedSegment {
                        bytes: vortex::buffer::ByteBuffer::copy_from(vec![0xAB_u8; 560]),
                    })
                })
                .expect("admission or fallback succeeds");
            outcome.is_cached()
        }));
    }

    let mut cached_count = 0_usize;
    let mut uncached_count = 0_usize;
    for handle in handles {
        if handle.join().expect("worker joined") {
            cached_count += 1;
        } else {
            uncached_count += 1;
        }
    }
    assert!(cached_count >= 1, "at least one leader must be admitted");
    assert!(
        uncached_count >= 1,
        "concurrent distinct keys exceeding budget must fall back uncached"
    );
    assert!(
        max_observed.load(Ordering::SeqCst) <= budget_cap,
        "in_flight + resident ({}) must never exceed unified ceiling ({budget_cap})",
        max_observed.load(Ordering::SeqCst)
    );
    let (resident_after, in_flight_after) = cache.accounted_bytes();
    assert_eq!(in_flight_after, 0, "in_flight_bytes must return to 0");
    assert!(resident_after <= budget_cap);
}

/// Proves that actual retained bytes are reconciled on insert: under-estimated
/// payloads are charged at their true retained size, and payloads whose actual
/// size exceeds the unified ceiling are refused cleanly with zero pool leak.
#[test]
fn actual_retained_bytes_reconciled_on_insert_and_oversized_refused() {
    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let budget_cap = 1_024_usize;
    let cache = ImmutableFileCache::new(budget_cap, Some(oracle.metadata()));
    let t = tenant();
    let obj = ObjectIdentity::from_path("warehouse/reconcile/part-000.vortex", None);

    // 1. Estimate 64 B, actually build 400 B payload -> charged exact retained_bytes().
    let key1 = UnwrappedSegmentKey {
        tenant_id: t,
        object: obj,
        segment_id: 1,
    };
    let outcome = cache
        .get_or_insert_unwrapped_segment(key1, 64, || -> Result<_, ()> {
            Ok(UnwrappedSegment {
                bytes: vortex::buffer::ByteBuffer::copy_from(vec![7_u8; 400]),
            })
        })
        .expect("admitted");
    let entry = match outcome {
        CacheOutcome::Cached(e) => e,
        CacheOutcome::Uncached(_) => panic!("400B segment must fit 1024B budget"),
    };
    let expected_actual = entry.value().retained_bytes();
    assert!(expected_actual >= 400);
    assert_eq!(entry.retained_bytes(), expected_actual);
    assert_eq!(used(), idle + expected_actual);
    let (resident, in_flight) = cache.accounted_bytes();
    assert_eq!(resident, expected_actual);
    assert_eq!(in_flight, 0);

    // 2. Estimate 64 B, actually build 2048 B (> 1024 B budget) -> refused uncached.
    let key2 = UnwrappedSegmentKey {
        tenant_id: t,
        object: obj,
        segment_id: 2,
    };
    let oversized = cache
        .get_or_insert_unwrapped_segment(key2, 64, || -> Result<_, ()> {
            Ok(UnwrappedSegment {
                bytes: vortex::buffer::ByteBuffer::copy_from(vec![9_u8; 2_048]),
            })
        })
        .expect("uncached fallback succeeds");
    assert!(
        matches!(oversized, CacheOutcome::Uncached(_)),
        "actual size exceeding unified budget must be refused uncached"
    );
    assert_eq!(used(), idle + expected_actual);

    cache.clear();
    drop(entry);
    assert_eq!(used(), idle);
}

/// Proves that both synchronous and async single-flight waiters wake and
/// return [`super::CacheAdmissionError::Cancelled`] promptly when their
/// [`tokio_util::sync::CancellationToken`] fires while a slow leader is
/// still blocked.
#[tokio::test]
async fn cancelled_waiter_wakes_promptly_sync_and_async() {
    use tokio_util::sync::CancellationToken;

    let cache = Arc::new(ImmutableFileCache::new(4 << 20, None));
    let t = tenant();
    let obj = ObjectIdentity::from_path("warehouse/cancel/part-000.vortex", None);
    let key = UnwrappedSegmentKey {
        tenant_id: t,
        object: obj,
        segment_id: 77,
    };

    let leader_entered = Arc::new(tokio::sync::Notify::new());
    let release_leader = Arc::new(tokio::sync::Notify::new());
    let leader_cache = Arc::clone(&cache);
    let entered_clone = Arc::clone(&leader_entered);
    let release_clone = Arc::clone(&release_leader);
    let leader_task = tokio::spawn(async move {
        leader_cache
            .try_get_or_insert_unwrapped_segment_async(key, 128, None, || async move {
                entered_clone.notify_one();
                release_clone.notified().await;
                Ok::<_, ()>(UnwrappedSegment {
                    bytes: vortex::buffer::ByteBuffer::copy_from(b"slow-leader"),
                })
            })
            .await
    });

    leader_entered.notified().await;

    // 1. Async waiter cancels promptly while leader is still blocked.
    let async_cancel = CancellationToken::new();
    let cancel_trigger = async_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        cancel_trigger.cancel();
    });
    let started = std::time::Instant::now();
    let async_res = cache
        .try_get_or_insert_unwrapped_segment_async(key, 128, Some(&async_cancel), || async {
            Ok::<_, ()>(UnwrappedSegment {
                bytes: vortex::buffer::ByteBuffer::copy_from(b"should-not-run"),
            })
        })
        .await;
    assert_eq!(
        async_res.unwrap_err(),
        super::CacheAdmissionError::Cancelled
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "async waiter must wake promptly on cancellation"
    );

    // 2. Sync waiter cancels promptly while leader is still blocked.
    let sync_cancel = CancellationToken::new();
    let sync_trigger = sync_cancel.clone();
    let sync_cache = Arc::clone(&cache);
    let sync_handle = thread::spawn(move || {
        let sync_started = std::time::Instant::now();
        let res = sync_cache.try_get_or_insert_unwrapped_segment_cancellable(
            key,
            128,
            &sync_cancel,
            || -> Result<_, ()> {
                Ok(UnwrappedSegment {
                    bytes: vortex::buffer::ByteBuffer::copy_from(b"should-not-run"),
                })
            },
        );
        (res, sync_started.elapsed())
    });
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    sync_trigger.cancel();
    let (sync_res, sync_elapsed) = sync_handle.join().expect("sync waiter thread joined");
    assert_eq!(sync_res.unwrap_err(), super::CacheAdmissionError::Cancelled);
    assert!(
        sync_elapsed < std::time::Duration::from_secs(1),
        "sync waiter must wake promptly on cancellation"
    );

    release_leader.notify_one();
    let leader_res = leader_task
        .await
        .expect("leader joined")
        .expect("leader ok");
    assert!(matches!(leader_res, CacheAdmissionOutcome::Cached(_)));
}

/// Concurrent callers of one metadata read, or of one field's statistics, run
/// it once even when the cache declines to keep the result.
///
/// # Panics
///
/// Panics if a follower repeats the read or the build.
#[tokio::test]
async fn followers_share_a_result_the_cache_declines_to_keep() {
    use super::{FieldMetadataKey, MetadataKind, PreparedColumnKey, TestFlightPause};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vortex::buffer::ByteBuffer;

    let cache = ImmutableFileCache::new(4 << 20, None);
    let tenant_id = tenant();
    let object = ObjectIdentity::from_path("warehouse/declined/part-000.vortex", None);

    let hook = TestFlightPause::new();
    cache.set_prepared_index_pause(Some(Arc::clone(&hook)));
    let key = FieldMetadataKey {
        tenant_id,
        object,
        field: 3,
        kind: MetadataKind::Bloom,
        segment: 7,
    };
    let reads = AtomicUsize::new(0);
    // Nothing is ever resident: the byte cache declined the segment.
    let read = || {
        cache.read_field_metadata(
            key,
            64,
            || None,
            || async {
                reads.fetch_add(1, Ordering::SeqCst);
                hook.wait_for_waiters(2).await;
                Ok::<_, ()>(ByteBuffer::copy_from(b"oversized"))
            },
        )
    };
    let (a, b, c) = tokio::join!(read(), read(), read());
    for shared in [a, b, c] {
        assert_eq!(
            shared.expect("read").expect("admitted").as_slice(),
            b"oversized"
        );
    }
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    let hook = TestFlightPause::new();
    hook.release();
    cache.set_prepared_index_pause(Some(Arc::clone(&hook)));
    cache.set_prepared_indexes_cap_for_test(Some(1_024));
    let key = PreparedColumnKey {
        tenant_id,
        object,
        field: 3,
    };
    let builds = AtomicUsize::new(0);
    let build = || {
        cache.try_get_or_insert_prepared_column_async(key, 64, None, || async {
            builds.fetch_add(1, Ordering::SeqCst);
            hook.wait_for_waiters(2).await;
            Ok::<_, ()>(oversized_granules())
        })
    };
    let (a, b, c) = tokio::join!(build(), build(), build());
    assert!(matches!(a, Ok(CacheAdmissionOutcome::Uncached(_))));
    assert!(matches!(b, Ok(CacheAdmissionOutcome::Refused)));
    assert!(matches!(c, Ok(CacheAdmissionOutcome::Refused)));
    assert_eq!(builds.load(Ordering::SeqCst), 1);
}

/// Granule statistics retaining more than one kibibyte.
fn oversized_granules() -> super::PreparedColumnGranules {
    super::PreparedColumnGranules(vec![GranuleStats {
        row_range: (0, 8_192),
        min: Some(StatScalar::Bytes(vec![0; 2_048])),
        max: None,
        non_null: None,
        null_count: None,
        nan_count: None,
        sum_i128: None,
        sum_overflow: false,
        dict_code_range: None,
        exact: false,
    }])
}

/// Verifies `varbin_array_from_retained_flat_dict` pairs non-nullable and
/// nullable `DType::Utf8` targets with matching validity (`NonNullable` vs
/// `AllValid`) instead of panicking on `utf8?`.
#[test]
fn varbin_array_from_retained_flat_dict_matches_dtype_nullability() {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::dtype::{DType, Nullability};

    let retained =
        super::RetainedFlatDict::Uncached(Arc::new(super::UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: vortex::buffer::Buffer::<u32>::from(vec![0, 5, 9]),
                bytes: b"alphabeta".to_vec(),
                is_sorted: true,
                empty_code: None,
                is_binary: false,
            },
            reservation: None,
        }));
    let mut ctx = vortex::session::VortexSession::empty().create_execution_ctx();
    for nullability in [Nullability::NonNullable, Nullability::Nullable] {
        let dtype = DType::Utf8(nullability);
        let arr = super::varbin_array_from_retained_flat_dict(retained.clone(), dtype.clone());
        assert_eq!(arr.dtype(), &dtype);
        let vbv = arr
            .execute::<VarBinViewArray>(&mut ctx)
            .expect("execute VarBinViewArray");
        assert_eq!(vbv.len(), 2);
        assert_eq!(vbv.bytes_at(0).as_slice(), b"alpha");
        assert_eq!(vbv.bytes_at(1).as_slice(), b"beta");
    }
}

/// Verifies `varbin_array_from_retained_flat_dict` shares both payload bytes
/// and `Buffer<u32>` offsets zero-copy, and `extract_retained_flat_dict`
/// accepts only unsliced, all-valid `VarBin`/`VarBinView` arrays matching
/// `flat.len()`.
#[test]
fn extract_retained_flat_dict_enforces_unsliced_all_valid_and_zero_copy() {
    use vortex::array::IntoArray as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
    use vortex::array::arrays::{Primitive, VarBin, VarBinArray, VarBinViewArray};
    use vortex::array::dtype::{DType, Nullability};
    use vortex::array::validity::Validity;

    let retained =
        super::RetainedFlatDict::Uncached(Arc::new(super::UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: vortex::buffer::Buffer::<u32>::from(vec![0, 15, 31]),
                bytes: b"long-alpha-val!long-beta-value!".to_vec(),
                is_sorted: true,
                empty_code: None,
                is_binary: false,
            },
            reservation: None,
        }));
    let flat_bytes_ptr = retained.flat().bytes.as_ptr();
    let flat_offsets_ptr = retained.flat().offsets.as_ptr();

    let arr = super::varbin_array_from_retained_flat_dict(
        retained.clone(),
        DType::Utf8(Nullability::NonNullable),
    );
    let vb = arr.as_opt::<VarBin>().expect("VarBin array");
    assert_eq!(
        vb.bytes().as_ptr(),
        flat_bytes_ptr,
        "VarBin bytes must share FlatDict::bytes zero-copy"
    );
    let offsets_prim = vb
        .offsets()
        .as_opt::<Primitive>()
        .expect("Primitive offsets");
    assert_eq!(
        offsets_prim.as_slice::<u32>().as_ptr(),
        flat_offsets_ptr,
        "VarBin offsets must share FlatDict::offsets Buffer<u32> zero-copy"
    );
    assert!(
        super::extract_retained_flat_dict(&arr).is_some(),
        "unsliced all-valid VarBin must extract RetainedFlatDict"
    );

    let sliced_vb = arr.slice(0..1).expect("slice VarBin");
    assert!(
        super::extract_retained_flat_dict(&sliced_vb).is_none(),
        "sliced VarBin sharing FlatDictBytesOwner must not return full FlatDict"
    );

    let mut ctx = vortex::session::VortexSession::empty().create_execution_ctx();
    let vbv = arr
        .clone()
        .execute::<VarBinViewArray>(&mut ctx)
        .expect("execute VarBinViewArray")
        .into_array();
    assert!(
        super::extract_retained_flat_dict(&vbv).is_some(),
        "unsliced all-valid VarBinView sharing FlatDictBytesOwner must extract"
    );
    let sliced_vbv = vbv.slice(0..1).expect("slice VarBinView");
    assert!(
        super::extract_retained_flat_dict(&sliced_vbv).is_none(),
        "sliced VarBinView must not return full FlatDict"
    );

    let masked_vb = VarBinArray::new(
        vb.offsets().clone(),
        vb.bytes().clone(),
        DType::Utf8(Nullability::Nullable),
        Validity::from_iter([true, false]),
        &mut ctx,
    )
    .into_array();
    assert!(
        super::extract_retained_flat_dict(&masked_vb).is_none(),
        "masked VarBin with NULLs must not extract all-valid FlatDict"
    );
}

/// Exercises zero-copy `VarBinArray` view caching, pointer identity, and
/// cycle-free reservation release for one `(is_binary, non_null_dt, null_dt)`
/// schema case.
fn assert_flat_dict_varbin_view_case(
    oracle: &crate::resources::OracleResources,
    cache: &ImmutableFileCache,
    key: FlatDictKey,
    is_binary: bool,
    non_null_dt: &vortex::array::dtype::DType,
    null_dt: &vortex::array::dtype::DType,
    idle: usize,
) {
    use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
    use vortex::array::arrays::{Primitive, VarBin};

    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let CacheOutcome::Cached(entry) = cache
        .get_or_insert_flat_dict(key, 256, || -> Result<_, ()> {
            Ok(FlatDict {
                offsets: vortex::buffer::Buffer::<u32>::from(vec![0, 5, 11]),
                bytes: b"hello_world".to_vec(),
                is_sorted: true,
                empty_code: None,
                is_binary,
            })
        })
        .expect("admit flat dict")
    else {
        panic!("flat dict must be cached");
    };
    let expected_bytes_ptr = entry.value().bytes.as_ptr();
    let expected_offsets_ptr = entry.value().offsets.as_ptr();

    let before_first = VARBIN_ARRAY_BUILD_COUNT.load(Ordering::Relaxed);
    let nn1 = super::varbin_array_from_retained_flat_dict(
        super::RetainedFlatDict::Cached(Arc::clone(&entry)),
        non_null_dt.clone(),
    );
    let nu1 = super::varbin_array_from_retained_flat_dict(
        super::RetainedFlatDict::Cached(Arc::clone(&entry)),
        null_dt.clone(),
    );
    let after_first = VARBIN_ARRAY_BUILD_COUNT.load(Ordering::Relaxed);
    assert!(
        after_first >= before_first + 2,
        "cold non-nullable and nullable views must validate once each"
    );

    let nn2 = super::varbin_array_from_retained_flat_dict(
        super::RetainedFlatDict::Cached(Arc::clone(&entry)),
        non_null_dt.clone(),
    );
    let nu2 = super::varbin_array_from_retained_flat_dict(
        super::RetainedFlatDict::Cached(Arc::clone(&entry)),
        null_dt.clone(),
    );
    assert_eq!(
        VARBIN_ARRAY_BUILD_COUNT.load(Ordering::Relaxed),
        after_first,
        "warm hits must reuse cached validated VarBinArray without re-validating"
    );

    for (arr, expected_dt) in [
        (&nn1, non_null_dt),
        (&nn2, non_null_dt),
        (&nu1, null_dt),
        (&nu2, null_dt),
    ] {
        assert_eq!(arr.dtype(), expected_dt);
        let vb = arr.as_opt::<VarBin>().expect("VarBin array");
        assert_eq!(vb.bytes().as_ptr(), expected_bytes_ptr);
        let offsets = vb
            .offsets()
            .as_opt::<Primitive>()
            .expect("Primitive offsets");
        assert_eq!(offsets.as_slice::<u32>().as_ptr(), expected_offsets_ptr);
        assert!(super::extract_retained_flat_dict(arr).is_some());
    }

    let charge = entry.retained_bytes();
    cache.clear();
    drop((entry, nn1, nu1, nu2));
    assert!(
        used() >= idle + charge,
        "cached VarBinArray view must keep borrower-held reservation alive after eviction"
    );
    drop(nn2);
    assert_eq!(
        used(),
        idle,
        "dropping final cached VarBinArray view must release pool reservation with zero cycle"
    );
}

/// Proves that `varbin_array_from_retained_flat_dict` returns identical
/// zero-copy buffer pointers across nullable and non-nullable `Utf8` and
/// `Binary` warm hits without re-validating UTF-8 or monotonic offsets, and
/// holds the `MetadataReservation` cleanly without any `Arc` reference cycle.
#[test]
fn flat_dict_varbin_views_reuse_buffers_without_revalidation_or_cycles() {
    use vortex::array::dtype::{DType, Nullability};

    let oracle = crate::resources::OracleResources::for_test();
    let idle = oracle
        .snapshot()
        .expect("snapshot")
        .oracle_memory_used_bytes;
    let cache = ImmutableFileCache::new(4 << 20, Some(oracle.metadata()));
    let t = tenant();
    let obj = ObjectIdentity::from_path("warehouse/flat-views/part-000.vortex", None);

    for (col_id, is_binary, non_null_dt, null_dt) in [
        (
            1_u32,
            false,
            DType::Utf8(Nullability::NonNullable),
            DType::Utf8(Nullability::Nullable),
        ),
        (
            2_u32,
            true,
            DType::Binary(Nullability::NonNullable),
            DType::Binary(Nullability::Nullable),
        ),
    ] {
        let key = FlatDictKey::logical(t, obj, col_id, 0);
        assert_flat_dict_varbin_view_case(
            &oracle,
            &cache,
            key,
            is_binary,
            &non_null_dt,
            &null_dt,
            idle,
        );
    }
}

/// Verifies oversized prepared indexes are refused before invoking `build` and
/// that `evict_bytes` reclaims resident memory cleanly.
async fn assert_oversized_refusal_and_evict_bytes(
    cache: &ImmutableFileCache,
    tenant_id: DataTenantId,
    budget: usize,
    idx_built: &Arc<AtomicUsize>,
) {
    let oversized_key = PreparedIndexKey {
        tenant_id,
        object: ObjectIdentity::from_path("warehouse/hits/oversized.vortex", None),
    };
    let idx_built_refused = Arc::clone(idx_built);
    let refused = cache
        .try_get_or_insert_prepared_index_async(oversized_key, budget + 1, None, || async move {
            idx_built_refused.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ()>(PreparedFileIndex {
                row_count: 1,
                granule_rows: 8_192,
                columns: Vec::new(),
            })
        })
        .await
        .expect("refusal must return Ok(Refused)");
    assert!(
        matches!(refused, CacheAdmissionOutcome::Refused),
        "entry exceeding unified budget must be refused"
    );
    assert_eq!(
        idx_built.load(Ordering::SeqCst),
        1,
        "refused prepared index must never invoke build"
    );
    assert!(cache.stats()[1].refusals >= 1);

    let (resident_before, _) = cache.accounted_bytes();
    assert!(resident_before > 400 << 10);
    let freed = cache.evict_bytes(200 << 10);
    assert!(freed >= 200 << 10);
    let (resident_after, _) = cache.accounted_bytes();
    assert_eq!(resident_after, resident_before - freed);
}

/// Proves that segments, `68 MiB`-class dictionaries, and `30 MiB`-class
/// prepared indexes share one unified budget seamlessly with zero per-shard
/// wall, that oversized entries are refused without invoking `build`, and
/// that `evict_bytes` reclaims resident memory cleanly.
#[tokio::test]
async fn unified_budget_shares_large_dicts_indexes_and_segments_without_shard_wall() {
    let budget = 128 << 20; // 128 MiB unified budget (no 1/32 = 4 MiB shard wall!)
    let cache = ImmutableFileCache::new(budget, None);
    assert_eq!(cache.limit_bytes(), budget);
    let t = tenant();
    let obj = ObjectIdentity::from_path("warehouse/hits/unified-000.vortex", None);

    // 1. Admit 68 MiB-class FlatDict (> 128 MiB / 32 = 4 MiB, > 22% static split = 28 MiB).
    let dict_key = FlatDictKey::logical(t, obj, 10, 0);
    let dict_outcome = cache
        .try_get_or_insert_flat_dict_cancellable(dict_key, 68 << 20, None, || {
            Ok::<_, ()>(FlatDict {
                offsets: vortex::buffer::Buffer::<u32>::from(vec![0, 4]),
                bytes: b"dict".to_vec(),
                is_sorted: true,
                empty_code: None,
                is_binary: false,
            })
        })
        .expect("68 MiB-class dict must not error");
    assert!(
        matches!(dict_outcome, CacheAdmissionOutcome::Cached(_)),
        "68 MiB-class dict must admit into 128 MiB unified cache without shard wall or static split"
    );

    // 2. Admit 30 MiB-class PreparedFileIndex (> 8% static split = 10 MiB).
    let idx_key = PreparedIndexKey {
        tenant_id: t,
        object: obj,
    };
    let idx_built = Arc::new(AtomicUsize::new(0));
    let idx_built_fit = Arc::clone(&idx_built);
    let idx_outcome = cache
        .try_get_or_insert_prepared_index_async(idx_key, 30 << 20, None, || async move {
            idx_built_fit.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ()>(PreparedFileIndex {
                row_count: 14_285_714,
                granule_rows: 8_192,
                columns: Vec::new(),
            })
        })
        .await
        .expect("30 MiB-class index must not error");
    assert!(
        matches!(idx_outcome, CacheAdmissionOutcome::Cached(_)),
        "30 MiB-class prepared index must admit into 128 MiB unified cache"
    );
    assert_eq!(idx_built.load(Ordering::SeqCst), 1);

    // 3. Admit 100 KiB UnwrappedSegments alongside both.
    for seg_id in 0_u32..4 {
        let seg_key = UnwrappedSegmentKey {
            tenant_id: t,
            object: obj,
            segment_id: seg_id,
        };
        let seg_outcome = cache
            .get_or_insert_unwrapped_segment(seg_key, 100 << 10, || -> Result<_, ()> {
                Ok(UnwrappedSegment {
                    bytes: vortex::buffer::ByteBuffer::copy_from(vec![0x5A_u8; 100 << 10]),
                })
            })
            .expect("100 KiB segment");
        assert!(seg_outcome.is_cached());
    }
    assert!(cache.get_flat_dict(&dict_key).is_some());
    assert!(cache.get_prepared_index(&idx_key).is_some());

    assert_oversized_refusal_and_evict_bytes(&cache, t, budget, &idx_built).await;
}

/// Verifies [`ChargedEntry<FlatDict>::entry_hashes`] lazily computes exact
/// canonical 64-bit hashes once, shares the same slice across clones and
/// zero-copy `VarBinArray` leaf views, and reports its retained byte size.
#[test]
fn flat_dict_entry_hashes_cached_and_shared_across_views() {
    use vortex::array::dtype::{DType, Nullability};

    use super::{
        RetainedFlatDict, extract_retained_flat_dict, varbin_array_from_retained_flat_dict,
    };

    let cache = ImmutableFileCache::new(1 << 20, None);
    let key = FlatDictKey::logical(
        tenant(),
        ObjectIdentity::from_path("warehouse/hits/hash_cache.vortex", None),
        11,
        0,
    );
    let entries = ["", "https://example.com/a", "https://example.com/b"];
    let mut offsets = vec![0_u32];
    let mut bytes = Vec::new();
    for s in &entries {
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
    }
    let outcome = cache
        .get_or_insert_flat_dict_cancellable(key, 512, None, || {
            Ok::<_, ()>(FlatDict {
                offsets: vortex::buffer::Buffer::from(offsets),
                bytes,
                is_sorted: true,
                empty_code: Some(0),
                is_binary: false,
            })
        })
        .expect("insert flat dict");
    let CacheOutcome::Cached(entry) = outcome else {
        panic!("expected cached FlatDict");
    };
    assert_eq!(
        entry.entry_hashes_bytes(),
        0,
        "entry_hashes must remain uninitialized until first access"
    );

    let hashes = entry.entry_hashes();
    assert_eq!(hashes.len(), entries.len());
    assert_eq!(
        entry.entry_hashes_bytes(),
        entries.len() * size_of::<u64>(),
        "entry_hashes_bytes must account for initialized hash slice"
    );
    let hasher = datafusion::common::hash_utils::LocalByteHasher::with_seed(
        crate::storage::dictionary::hash::BYTE_HASHER_SEED,
    );
    for (idx, s) in entries.iter().enumerate() {
        assert_eq!(hashes[idx], hasher.hash_bytes(s.as_bytes()));
    }

    // Zero-copy VarBinArray leaf views extracted via `extract_retained_flat_dict`
    // must share the exact same `entry_hashes` slice pointer without recomputing.
    let retained = RetainedFlatDict::Cached(Arc::clone(&entry));
    let vb = varbin_array_from_retained_flat_dict(retained, DType::Utf8(Nullability::NonNullable));
    let extracted = extract_retained_flat_dict(&vb).expect("extract retained flat dict");
    let extracted_hashes = extracted
        .entry_hashes()
        .expect("cached extracted view must expose entry_hashes");
    assert_eq!(
        hashes.as_ptr(),
        extracted_hashes.as_ptr(),
        "cached leaf view must share exact entry_hashes allocation"
    );
}

/// Fills a two-value [`ColumnDict`] of three rows with a NULL middle row.
fn sample_column_dict() -> ColumnDict {
    ColumnDict {
        flat: FlatDict {
            offsets: vortex::buffer::Buffer::from(vec![0_u32, 0, 5]),
            bytes: b"value".to_vec(),
            is_sorted: true,
            empty_code: Some(0),
            is_binary: false,
        },
        codes: vortex::buffer::Buffer::from(vec![1_u32, 0, 0]),
        validity: Some([true, false, true].into_iter().collect()),
    }
}

/// Builds or joins the table under `key`, claiming `bytes` for it and
/// counting completed prepares in `prepared`.
///
/// # Errors
///
/// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires first.
async fn open_column_dict(
    cache: &ImmutableFileCache,
    key: ColumnDictKey,
    bytes: usize,
    cancel: &tokio_util::sync::CancellationToken,
    prepared: &AtomicUsize,
) -> Result<CacheAdmissionOutcome<ColumnDict>, CacheAdmissionError<()>> {
    cache
        .try_get_or_build_column_dict_async(key, Some(cancel), || async {
            prepared.fetch_add(1, Ordering::SeqCst);
            Ok((bytes, || Ok(sample_column_dict())))
        })
        .await
}

/// Unwraps the resident entry of a build that must have been admitted.
///
/// # Panics
///
/// Panics when the build failed or was not admitted.
fn resident(
    outcome: Result<CacheAdmissionOutcome<ColumnDict>, CacheAdmissionError<()>>,
) -> Arc<ChargedEntry<ColumnDict>> {
    match outcome {
        Ok(CacheAdmissionOutcome::Cached(entry)) => entry,
        other => panic!("the table must be admitted: {other:?}"),
    }
}

/// One leader builds a whole-column table while concurrent openers wait and
/// share its entry, a cancelled waiter leaves at once, other tenants, objects
/// and columns miss it, and its exact bytes plus one fingerprint per value are
/// charged until the last borrower drops.
///
/// # Panics
///
/// Panics when a table is built twice, aliased, or mischarged.
#[tokio::test]
async fn column_dict_builds_once_for_concurrent_openers() {
    use super::TestFlightPause;
    use super::entries::RetainedBytes as _;
    use tokio_util::sync::CancellationToken;

    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let cache = Arc::new(ImmutableFileCache::new(1 << 20, Some(oracle.metadata())));
    let bytes = sample_column_dict().retained_bytes();
    let key = ColumnDictKey {
        tenant_id: tenant(),
        object: ObjectIdentity::from_path("warehouse/column/part-000.vortex", None),
        column: 3,
    };
    let (live, prepared) = (CancellationToken::new(), Arc::new(AtomicUsize::new(0)));
    let first = resident(open_column_dict(&cache, key, bytes, &live, &prepared).await);
    assert_eq!(first.value(), &sample_column_dict());
    assert_eq!(first.retained_bytes(), bytes, "the reservation is exact");
    assert_eq!(used(), idle + bytes);
    let table = first.entry_fp128(None).expect("fingerprints");
    assert_eq!(table.len(), 2, "one fingerprint per distinct value");
    assert_eq!(used(), idle + bytes + table.charged_bytes());
    for other in [
        ColumnDictKey {
            tenant_id: tenant(),
            ..key
        },
        ColumnDictKey { column: 4, ..key },
        ColumnDictKey {
            object: ObjectIdentity::from_path("warehouse/column/part-001.vortex", None),
            ..key
        },
    ] {
        assert!(
            cache.get_column_dict(&other).is_none(),
            "{other:?} aliases {key:?}"
        );
    }
    drop((first, table));
    cache.clear();
    assert_eq!(
        used(),
        idle,
        "clearing releases the table and its fingerprints"
    );

    prepared.store(0, Ordering::SeqCst);
    let pause = TestFlightPause::new();
    cache.set_flat_dict_pause(Some(Arc::clone(&pause)));
    let open = |cancel: CancellationToken| {
        let (cache, prepared) = (Arc::clone(&cache), Arc::clone(&prepared));
        tokio::spawn(async move { open_column_dict(&cache, key, bytes, &cancel, &prepared).await })
    };
    let leader = open(live.clone());
    pause.wait_leader_entered().await;
    let cancelled = CancellationToken::new();
    let waiters = [open(live.clone()), open(live.clone())];
    let leaving = open(cancelled.clone());
    pause.wait_for_waiters(3).await;
    cancelled.cancel();
    assert_eq!(
        leaving
            .await
            .expect("join")
            .expect_err("a cancelled waiter leaves"),
        CacheAdmissionError::Cancelled
    );
    pause.release();
    let led = resident(leader.await.expect("join"));
    for waiter in waiters {
        assert!(Arc::ptr_eq(&led, &resident(waiter.await.expect("join"))));
    }
    assert_eq!(
        prepared.load(Ordering::SeqCst),
        1,
        "waiters reuse the one build"
    );
}

/// A leader that fails, is refused its bytes, or is dropped mid-build leaves
/// no entry and no charge, and the waiter behind it builds the table instead.
///
/// # Panics
///
/// Panics when a waiter inherits its leader's failure or a charge remains.
#[tokio::test]
async fn column_dict_build_passes_to_a_waiter_when_its_leader_stops() {
    use super::TestFlightPause;
    use super::entries::RetainedBytes as _;
    use tokio_util::sync::CancellationToken;

    /// How the leader of one round stops.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Stop {
        /// Its preparation returns an error.
        Fails,
        /// The cache refuses the bytes it asks for.
        Refused,
        /// Its future is dropped before the table exists.
        Dropped,
    }

    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let cache = Arc::new(ImmutableFileCache::new(1 << 20, Some(oracle.metadata())));
    let bytes = sample_column_dict().retained_bytes();
    let live = CancellationToken::new();
    for (column, stop) in (0_u32..).zip([Stop::Fails, Stop::Refused, Stop::Dropped]) {
        let key = ColumnDictKey {
            tenant_id: tenant(),
            object: ObjectIdentity::from_path("warehouse/column/stops.vortex", None),
            column,
        };
        let probe = open_column_dict(&cache, key, 2 << 20, &live, &AtomicUsize::new(0)).await;
        assert!(
            matches!(probe, Ok(CacheAdmissionOutcome::Refused)),
            "{stop:?}: {probe:?}"
        );
        assert_eq!(
            (used(), cache.accounted_bytes()),
            (idle, (0, 0)),
            "{stop:?}"
        );
        let built =
            resident(open_column_dict(&cache, key, bytes, &live, &AtomicUsize::new(0)).await);
        drop(built);
        cache.clear();

        let pause = TestFlightPause::new();
        cache.set_flat_dict_pause(Some(Arc::clone(&pause)));
        let leader = {
            let (cache, live) = (Arc::clone(&cache), live.clone());
            tokio::spawn(async move {
                cache
                    .try_get_or_build_column_dict_async(key, Some(&live), || async {
                        match stop {
                            Stop::Fails => Err(()),
                            Stop::Refused => Ok((2 << 20, || Ok(sample_column_dict()))),
                            Stop::Dropped => std::future::pending().await,
                        }
                    })
                    .await
            })
        };
        pause.wait_leader_entered().await;
        let prepared = Arc::new(AtomicUsize::new(0));
        let waiter = {
            let (cache, live) = (Arc::clone(&cache), live.clone());
            let prepared = Arc::clone(&prepared);
            tokio::spawn(
                async move { open_column_dict(&cache, key, bytes, &live, &prepared).await },
            )
        };
        pause.wait_for_waiters(1).await;
        pause.release();
        if stop == Stop::Dropped {
            leader.abort();
        }
        let entry = resident(waiter.await.expect("join"));
        assert_eq!(
            prepared.load(Ordering::SeqCst),
            1,
            "{stop:?}: the waiter builds"
        );
        match leader.await {
            Ok(outcome) => match stop {
                Stop::Fails => assert_eq!(outcome.err(), Some(CacheAdmissionError::Build(()))),
                _ => assert!(
                    matches!(outcome, Ok(CacheAdmissionOutcome::Refused)),
                    "{stop:?}"
                ),
            },
            Err(join) => assert!(join.is_cancelled() && stop == Stop::Dropped),
        }
        assert_eq!(
            used(),
            idle + bytes,
            "{stop:?}: only the waiter's table is charged"
        );
        drop(entry);
        cache.clear();
        assert_eq!(
            (used(), cache.accounted_bytes()),
            (idle, (0, 0)),
            "{stop:?}"
        );
    }
}

/// Verifies [`ImmutableFileCache::remove_unwrapped_segment`] removes only the
/// targeted tenant/object/segment entry, preserves live borrowers' Oracle
/// metadata reservations until drop, and returns the live Oracle metadata pool
/// charge to exact baseline once every borrower drops.
#[test]
fn remove_unwrapped_segment_drops_entry_and_releases_reservation() {
    use vortex::buffer::ByteBuffer;

    let oracle = crate::resources::OracleResources::for_test();
    let oracle_used = || {
        oracle
            .snapshot()
            .expect("oracle snapshot")
            .oracle_memory_used_bytes
    };
    let baseline_used = oracle_used();
    let cache = ImmutableFileCache::new(8 << 20, Some(oracle.metadata()));
    let tenant = DataTenantId::new_v7();
    let obj = ObjectIdentity::from_path("s3://bucket/dict_evict.vortex", None);
    let key_a = UnwrappedSegmentKey {
        tenant_id: tenant,
        object: obj,
        segment_id: 1,
    };
    let key_b = UnwrappedSegmentKey {
        tenant_id: tenant,
        object: obj,
        segment_id: 2,
    };
    let payload_len = 64 << 10;
    let outcome_a = cache
        .get_or_insert_unwrapped_segment(key_a, payload_len, || -> Result<_, ()> {
            Ok(UnwrappedSegment {
                bytes: ByteBuffer::from(vec![1_u8; payload_len]),
            })
        })
        .expect("admit a");
    let borrowed_a = match outcome_a {
        CacheOutcome::Cached(entry) => entry,
        CacheOutcome::Uncached(_) => panic!("expected cached entry a"),
    };
    let outcome_b = cache
        .get_or_insert_unwrapped_segment(key_b, payload_len, || -> Result<_, ()> {
            Ok(UnwrappedSegment {
                bytes: ByteBuffer::from(vec![2_u8; payload_len]),
            })
        })
        .expect("admit b");
    let borrowed_b = match outcome_b {
        CacheOutcome::Cached(entry) => entry,
        CacheOutcome::Uncached(_) => panic!("expected cached entry b"),
    };

    let entry_bytes = borrowed_a.retained_bytes();
    assert_eq!(borrowed_b.retained_bytes(), entry_bytes);
    assert_eq!(
        cache.unwrapped_segments_accounted_bytes().0,
        entry_bytes * 2
    );
    assert_eq!(
        oracle_used(),
        baseline_used + entry_bytes * 2,
        "Oracle metadata pool must charge both resident entries"
    );

    // Removing `a` drops cache residency for `a`, but the live borrower keeps
    // its Oracle metadata reservation active until `borrowed_a` drops.
    assert!(cache.remove_unwrapped_segment(&key_a));
    assert!(!cache.remove_unwrapped_segment(&key_a));
    assert!(!cache.contains_unwrapped_segment(&key_a));
    assert!(cache.contains_unwrapped_segment(&key_b));
    assert_eq!(cache.unwrapped_segments_accounted_bytes().0, entry_bytes);
    assert_eq!(
        oracle_used(),
        baseline_used + entry_bytes * 2,
        "live borrower of evicted entry must keep its Oracle reservation"
    );
    assert_eq!(borrowed_a.value().bytes.len(), payload_len);

    // Dropping `borrowed_a` releases `a`'s Oracle metadata reservation.
    drop(borrowed_a);
    assert_eq!(
        oracle_used(),
        baseline_used + entry_bytes,
        "dropping evicted borrower must release its Oracle reservation"
    );

    // Removing `b` drops cache residency while `borrowed_b` keeps its Oracle
    // reservation alive until explicitly dropped.
    assert!(cache.remove_unwrapped_segment(&key_b));
    assert_eq!(cache.unwrapped_segments_accounted_bytes(), (0, 0));
    assert_eq!(cache.accounted_bytes(), (0, 0));
    assert_eq!(
        oracle_used(),
        baseline_used + entry_bytes,
        "live borrower `b` must retain its Oracle reservation after removal"
    );
    drop(borrowed_b);
    assert_eq!(
        oracle_used(),
        baseline_used,
        "Oracle metadata pool must return to exact baseline after all borrowers drop"
    );
}
