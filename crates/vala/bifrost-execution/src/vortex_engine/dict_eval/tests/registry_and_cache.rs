//! Shared dictionary-evaluation registry, single-flight caching, builder
//! admission, and predicate bitmap tests.
use super::*;

pub(super) fn run_shared_dict_eval_registry_waiter_wakes_on_cancellation() {
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
    let cancel = CancellationToken::new();
    let registry = Arc::new(SharedDictEvalRegistry::new(&pool).with_cancellation(cancel.clone()));
    let dict_vals = VarBinViewArray::from_iter_str(["alpha", "beta"]).into_array();

    let leader_entered = Arc::new(Barrier::new(2));
    let release_leader = Arc::new(Barrier::new(2));

    let reg_leader = Arc::clone(&registry);
    let vals_leader = dict_vals.clone();
    let entered_leader = Arc::clone(&leader_entered);
    let release_leader_clone = Arc::clone(&release_leader);
    let leader = std::thread::spawn(move || {
        reg_leader.get_or_eval(&vals_leader, 0, |_| {
            entered_leader.wait();
            release_leader_clone.wait();
            Ok(None)
        })
    });

    leader_entered.wait();

    let reg_waiter = Arc::clone(&registry);
    let vals_waiter = dict_vals.clone();
    let started = Instant::now();
    let waiter = std::thread::spawn(move || {
        reg_waiter.get_or_eval(&vals_waiter, 0, |_| {
            panic!("cancelled waiter must not become leader")
        })
    });

    registry.wait_until_waiters(1);
    cancel.cancel();

    let waiter_err = waiter
        .join()
        .expect("waiter thread panicked")
        .err()
        .expect("waiter must fail on cancellation");
    assert!(
        waiter_err.to_string().contains("cancelled"),
        "unexpected waiter error: {waiter_err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "waiter did not wake promptly on cancellation"
    );

    release_leader.wait();
    assert!(
        leader
            .join()
            .expect("leader thread panicked")
            .expect("leader ok")
            .is_none()
    );
}

/// Distinct dictionaries must own their lookup storage as well as their data.
/// The worker can retire its own index while the shared results remain live.
///
/// # Panics
///
/// Panics if an admission misses backing storage, an identity aliases, or a charge leaks.
pub(super) fn run_registry_and_worker_admit_lookup_storage_until_retirement() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let registry = SharedDictEvalRegistry::new(&pool);
    let mut worker = DictEvalCache::default();
    let mut payload = 0;
    let mut sources = Vec::new();
    for i in 0..256 {
        let source = VarBinViewArray::from_iter_str(["key"]).into_array();
        let result = registry
            .get_or_eval(&source, 0, |_| {
                Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                    i,
                )))))
            })
            .expect("admitted dictionary")
            .expect("cached result");
        payload +=
            result.allocated_bytes() + usize::try_from(source.nbytes()).expect("small dictionary");
        worker.insert(&source, 0, result, &registry);
        sources.push(source);
    }
    assert!(registry.reserved_bytes() > payload);
    assert!(pool.reserved() > registry.reserved_bytes());
    for (i, source) in sources.iter().enumerate() {
        assert!(matches!(worker.get(source, 0).map(|r| r.as_ref().as_ref()),
            Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(value)))) if usize::try_from(*value) == Ok(i)));
        assert!(
            matches!(registry.get_if_cached(source, 0).expect("lookup").as_deref().map(ChargedDictResult::as_ref),
            Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(value)))) if usize::try_from(*value) == Ok(i))
        );
    }
    worker.clear();
    assert_eq!(pool.reserved(), registry.reserved_bytes());
    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// A feasible output must bypass a registry unable to retain its source.
/// Refusing rehash must also leave earlier entries findable and fully charged.
///
/// # Panics
///
/// Panics if an optional growth fails the evaluation or damages an existing entry.
pub(super) fn run_byte_governed_morsel_limit_and_dict_eval_contract_registry_refusal() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4096));
    let registry = SharedDictEvalRegistry::new(&pool);
    let mut sources = Vec::new();
    for i in 0..3 {
        let source = VarBinViewArray::from_iter_str(["a"]).into_array();
        assert!(
            registry
                .get_or_eval(&source, 0, |_| {
                    Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                        i,
                    )))))
                })
                .expect("admitted")
                .is_some()
        );
        sources.push(source);
    }
    let held = pool.reserved();
    let large = VarBinViewArray::from_iter_str(std::iter::repeat_n("entry", 1024)).into_array();
    let mut evaluated = false;
    let result = registry
        .get_or_eval(&large, 0, |_| {
            evaluated = true;
            Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                7,
            )))))
        })
        .expect("source retention is optional");
    assert!(evaluated);
    assert!(result.is_none());
    assert_eq!(pool.reserved(), held);
    assert_eq!(registry.entry_count(), sources.len());
    for source in sources {
        assert!(
            registry
                .get_if_cached(&source, 0)
                .expect("lookup")
                .is_some()
        );
    }
    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that a re-entrant same-thread `get_or_eval` on an in-flight key
/// returns an execution error immediately rather than deadlocking, while the
/// outer builder completes and publishes normally.
///
/// # Panics
///
/// Panics if re-entrant claiming succeeds or the outer publication fails.
pub(super) fn run_shared_registry_rejects_same_thread_reentrant_claim_without_deadlock() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let registry = SharedDictEvalRegistry::new(&pool);
    let source = VarBinViewArray::from_iter_str(["alpha", "beta"]).into_array();

    let mut reentrant_rejected = false;
    let outer = registry
        .get_or_eval(&source, 0, |_| {
            let nested = registry.get_or_eval(&source, 0, |_| {
                Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                    99,
                )))))
            });
            reentrant_rejected = matches!(nested, Err(DataFusionError::Execution(_)));
            Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                42,
            )))))
        })
        .expect("outer build succeeds")
        .expect("outer result published");
    assert!(reentrant_rejected);
    assert!(matches!(
        &**outer,
        CachedEvalResult::Constant(ScalarValue::Int32(Some(42)))
    ));
    drop(registry);
    assert!(
        pool.reserved() > 0,
        "returned Arc handle must keep its reservation alive after registry drop"
    );
    drop(outer);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that cancelling a waiter parked on an in-flight evaluation aborts
/// only the cancelled waiter, leaves the builder able to finish, and allows
/// subsequent single-flight publications to serve waiting peers cleanly.
///
/// # Panics
///
/// Panics if waiter cancellation fails or a published entry is not observed.
pub(super) fn run_shared_registry_waiter_cancellation_and_subsequent_publish() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let registry = Arc::new(SharedDictEvalRegistry::new(&pool));
    let source_a = VarBinViewArray::from_iter_str(["one", "two"]).into_array();
    let source_b = VarBinViewArray::from_iter_str(["three", "four"]).into_array();
    let cancel = CancellationToken::new();
    let release_builder = AtomicBool::new(false);
    let builder_entered = AtomicBool::new(false);

    std::thread::scope(|s| {
        let builder = s.spawn(|| {
            registry.get_or_eval_with_cancel(&source_a, 0, None, |_| {
                builder_entered.store(true, Ordering::Release);
                while !release_builder.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                Ok(None)
            })
        });
        while !builder_entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        let waiter = s.spawn(|| {
            registry.get_or_eval_with_cancel(&source_a, 0, Some(&cancel), |_| {
                Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                    7,
                )))))
            })
        });
        registry.wait_until_waiters(1);
        cancel.cancel();
        let waiter_res = waiter.join().expect("waiter join");
        assert!(matches!(waiter_res, Err(DataFusionError::Execution(_))));
        release_builder.store(true, Ordering::Release);
        assert!(builder.join().expect("builder join").expect("ok").is_none());
    });

    // A subsequent key publishes cleanly to a waiting peer.
    let b2_entered = AtomicBool::new(false);
    let b2_release = AtomicBool::new(false);
    std::thread::scope(|s| {
        let builder = s.spawn(|| {
            registry.get_or_eval(&source_b, 1, |_| {
                b2_entered.store(true, Ordering::Release);
                while !b2_release.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                    123,
                )))))
            })
        });
        while !b2_entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        let waiter = s.spawn(|| {
            registry.get_or_eval(&source_b, 1, |_| {
                Ok(Some(CachedEvalResult::Constant(ScalarValue::Int32(Some(
                    999,
                )))))
            })
        });
        registry.wait_until_waiters(1);
        b2_release.store(true, Ordering::Release);
        let published = builder.join().expect("builder").expect("ok").expect("some");
        let observed = waiter.join().expect("waiter").expect("ok").expect("some");
        assert!(Arc::ptr_eq(&published, &observed));
    });

    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that `CacheMap` stores a single entry inline with zero table
/// overhead, promotes to a query-admitted hash table on a second distinct key,
/// refuses over-budget promotion, and releases all charges on `clear`.
///
/// # Panics
///
/// Panics if inline storage charges buckets, promotion fails under ample budget,
/// or clearing leaks reserved bytes.
pub(super) fn run_cache_map_inline_single_entry_and_budget_reset() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4096));
    let res = MemoryConsumer::new("cache_map_test").register(&pool);
    let mut map: CacheMap<usize, Vec<i64>> = CacheMap::default();

    map.try_reserve_slot(&res).expect("inline slot fits");
    assert_eq!(map.bytes(), 0);
    map.insert(0, vec![1, 2, 3]);
    assert_eq!(map.len(), 1);
    assert_eq!(map.get(&0).map(Vec::as_slice), Some(&[1, 2, 3][..]));

    // Second distinct key promotes to HashMap and charges backing buckets.
    map.try_reserve_slot(&res).expect("promotion fits");
    assert!(map.bytes() > 0);
    map.insert(1, vec![4, 5]);
    assert_eq!(map.len(), 2);
    assert_eq!(map.get(&0).map(Vec::as_slice), Some(&[1, 2, 3][..]));
    assert_eq!(map.get(&1).map(Vec::as_slice), Some(&[4, 5][..]));

    map.clear(&res);
    assert_eq!(map.len(), 0);
    assert_eq!(map.bytes(), 0);
    assert_eq!(res.size(), 0);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies P1-04: `AdmittedVarBinViewBuilder` in `dict_eval/compact.rs` admits
/// Vortex's real 4,096-byte initial payload block BEFORE allocating it. A
/// single 13-byte extracted out-of-line value is refused under a 2 KiB pool
/// with zero leaked reservation and succeeds under an 8 KiB pool.
///
/// # Panics
///
/// Panics if a 2 KiB pool admits the 4 KiB builder backing buffer or an 8 KiB
/// pool fails to extract the 13-byte host.
pub(super) fn run_prefix_delim_builder_admits_4kib_backing_buffer_before_allocation() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    // Host `"abcdefghijklm"` is 13 bytes (> 12-byte inline threshold), triggering
    // Vortex's default 4,096-byte initial VarBinViewBuilder payload block.
    let vbv = VarBinViewArray::from_iter_str(["https://abcdefghijklm/path"]);
    let field = arrow::datatypes::Field::new("host", DataType::Utf8View, false);
    let pattern = PrefixDelimPattern { strip_www: true };
    let mut ctx = VortexSession::empty().create_execution_ctx();

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2_048));
    let mut tight_res = MemoryConsumer::new("prefix_delim_2k").register(&tight_pool);
    let err = eval_native_prefix_delim_varbinview(
        &vbv,
        pattern,
        &field,
        false,
        &mut tight_res,
        &mut ctx,
    )
    .err()
    .expect("2 KiB pool must refuse 4,096-byte VarBinViewBuilder payload block before allocation");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(tight_res);
    assert_eq!(tight_pool.reserved(), 0);

    let ample_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8_192));
    let mut ample_res = MemoryConsumer::new("prefix_delim_8k").register(&ample_pool);
    let result =
        eval_native_prefix_delim_varbinview(&vbv, pattern, &field, false, &mut ample_res, &mut ctx)
            .expect("8 KiB pool must admit 4,096-byte VarBinViewBuilder payload block");
    assert!(
        ample_pool.reserved() >= 4_096,
        "reservation must account for the 4,096-byte backing block, got {}",
        ample_pool.reserved()
    );
    let CachedEvalResult::Values { values, .. } = result else {
        panic!("expected Values");
    };
    let out_vbv = values.execute::<VarBinViewArray>(&mut ctx).expect("vbv");
    assert_eq!(varbinview_bytes_at(&out_vbv, 0), b"abcdefghijklm");
    drop(ample_res);
    assert_eq!(ample_pool.reserved(), 0);
}

/// Verifies P1-05 (tight-budget fallback): for 10,000 non-null `VarBinView`
/// dictionary entries with a 60,000-byte budget, optional cached byte-length
/// construction (~80,000 B peak) is refused and degrades cleanly to the direct
/// uncached 40,000-byte Int32 output path without failing the query.
///
/// # Panics
///
/// Panics if the feasible direct evaluation fails or leaves residual bytes.
pub(super) fn run_optional_byte_length_cache_refusal_falls_back_to_direct_path() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let n = 10_000_usize;
    let vals: Vec<String> = (0..n).map(|i| format!("v{i}")).collect();
    let source = VarBinViewArray::from_iter_str(vals.iter().map(String::as_str)).into_array();

    // 60,000 B budget: 40,000 B direct Int32 output fits, while 80,000 B cached
    // Vec<u32> -> Arc<[u32]> table does not.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(60_000));
    let registry = SharedDictEvalRegistry::new(&pool);
    let mut cache = DictEvalCache::default();
    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let input_field = Arc::new(arrow::datatypes::Field::new("s", DataType::Utf8View, false));
    let output_field = Arc::new(arrow::datatypes::Field::new("len", DataType::Int32, false));
    let spec = ComputedColSpec {
        expr: Arc::new(Column::new("s", 0)),
        input_proj_cols: vec![0],
        input_schema: single_col_schema(input_field.as_ref()),
        output_field,
        is_group_key: false,
        maps_null_to_non_null: false,
        native_kernel: Some(NativeKernel::ByteLength),
    };
    let env = DictEvalEnv {
        shared_eval: &registry,
        shared_dicts: None,
        session: &session,
    };
    let mut eval_res = registry.new_eval_scratch_reservation();
    let result = try_eval_on_dict_values(&source, &spec, &mut cache, &env, &mut eval_res, &mut ctx)
        .expect("optional cache refusal must fall back cleanly to direct 40 KB path")
        .expect("direct Int32 output must be produced");
    assert_eq!(
        registry.byte_length_cache_count(),
        0,
        "optional byte-length cache must have been skipped under 60 KB budget"
    );
    let CachedEvalResult::Values { values, .. } = result else {
        panic!("expected Values");
    };
    let prim = values.execute::<PrimitiveArray>(&mut ctx).expect("prim");
    let slice = prim.as_slice::<i32>();
    assert_eq!(slice.len(), n);
    assert_eq!(slice[0], 2); // "v0"
    assert_eq!(slice[9999], 5); // "v9999"
    drop(eval_res);
    drop(cache);
    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies P1-05 (single-flight coordination): concurrent threads requesting
/// native byte-length and char-length tables for the same dictionary deduplicate
/// into a single leader build and share the identical `Arc` result.
///
/// # Panics
///
/// Panics if more than one leader build runs or handles do not share the same
/// allocation.
pub(super) fn run_concurrent_native_length_builds_deduplicate_via_single_flight() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let builds = Arc::new(AtomicUsize::new(0));
    let builds_hook = Arc::clone(&builds);
    let registry = Arc::new(
        SharedDictEvalRegistry::new(&pool).with_on_length_build(Arc::new(move || {
            builds_hook.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(25));
        })),
    );
    let source = VarBinViewArray::from_iter_str(["alpha", "beta", "gamma"]).into_array();
    let barrier = Arc::new(Barrier::new(2));

    let (a, b) = std::thread::scope(|s| {
        let r1 = Arc::clone(&registry);
        let s1 = source.clone();
        let b1 = Arc::clone(&barrier);
        let t1 = s.spawn(move || {
            let mut ctx = VortexSession::empty().create_execution_ctx();
            b1.wait();
            r1.get_or_compute_byte_lengths(&s1, &mut ctx)
                .expect("byte lengths")
                .expect("some")
        });
        let r2 = Arc::clone(&registry);
        let s2 = source.clone();
        let b2 = Arc::clone(&barrier);
        let t2 = s.spawn(move || {
            let mut ctx = VortexSession::empty().create_execution_ctx();
            b2.wait();
            r2.get_or_compute_byte_lengths(&s2, &mut ctx)
                .expect("byte lengths")
                .expect("some")
        });
        (t1.join().expect("t1"), t2.join().expect("t2"))
    });
    assert_eq!(
        builds.load(Ordering::SeqCst),
        1,
        "single-flight must deduplicate concurrent byte-length builds"
    );
    assert!(Arc::ptr_eq(&a, &b));

    // Also verify char-length single-flight deduplication on the same dictionary.
    builds.store(0, Ordering::SeqCst);
    let (ca, cb) = std::thread::scope(|s| {
        let r1 = Arc::clone(&registry);
        let s1 = source.clone();
        let b1 = Arc::clone(&barrier);
        let t1 = s.spawn(move || {
            let mut ctx = VortexSession::empty().create_execution_ctx();
            b1.wait();
            r1.get_or_compute_char_lengths(&s1, &mut ctx)
                .expect("char lengths")
                .expect("some")
        });
        let r2 = Arc::clone(&registry);
        let s2 = source.clone();
        let b2 = Arc::clone(&barrier);
        let t2 = s.spawn(move || {
            let mut ctx = VortexSession::empty().create_execution_ctx();
            b2.wait();
            r2.get_or_compute_char_lengths(&s2, &mut ctx)
                .expect("char lengths")
                .expect("some")
        });
        (t1.join().expect("t1"), t2.join().expect("t2"))
    });
    assert_eq!(
        builds.load(Ordering::SeqCst),
        1,
        "single-flight must deduplicate concurrent char-length builds"
    );
    assert!(Arc::ptr_eq(&ca, &cb));

    drop((a, b, ca, cb));
    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies P1-06: returning a cloned `Arc<ChargedDictResult>` for an
/// array-backed cached evaluation keeps its memory reservation alive even after
/// `SharedDictEvalRegistry` is dropped, settling to zero only when the final
/// consumer drops the handle.
///
/// # Panics
///
/// Panics if reserved bytes drop to zero while an alias is still held or fail
/// to settle after the alias drops.
pub(super) fn run_returned_cached_array_alias_retains_reservation_after_registry_drop() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let registry = SharedDictEvalRegistry::new(&pool);
    let source = VarBinViewArray::from_iter_str(["alpha", "beta", "gamma"]).into_array();
    let payload = VarBinViewArray::from_iter_str(["ALPHA", "BETA", "GAMMA"]).into_array();
    let payload_bytes = usize::try_from(payload.nbytes()).expect("nbytes");

    let handle = registry
        .get_or_eval(&source, 0, |_| {
            Ok(Some(CachedEvalResult::Values {
                values: payload.clone(),
                compacted: None,
            }))
        })
        .expect("publish succeeds")
        .expect("cached result");
    let alias = Arc::clone(&handle);

    // Dropping the registry releases source/index bytes, but the live aliases
    // must keep the result's reservation active.
    drop(registry);
    assert!(
        pool.reserved() >= payload_bytes,
        "live Arc alias must keep at least {payload_bytes} B reserved after registry drop, got {}",
        pool.reserved()
    );
    drop(handle);
    assert!(
        pool.reserved() >= payload_bytes,
        "remaining alias must still keep reservation alive"
    );
    drop(alias);
    assert_eq!(pool.reserved(), 0);
}

/// Appends one payload of each length in `payload_lens` into a fresh
/// [`compact::AdmittedVarBinViewBuilder`] under `budget` and asserts that
/// `try_finish` succeeds when `expect_ok` is true or returns
/// [`DataFusionError::ResourcesExhausted`] otherwise, with zero leaked bytes.
fn assert_varbinview_final_flush_case(
    budget: usize,
    payload_lens: &[usize],
    expect_ok: bool,
    label: &str,
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::dtype::{DType, Nullability};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(budget));
    let res = MemoryConsumer::new(label).register(&pool);
    let mut builder = compact::AdmittedVarBinViewBuilder::try_new(
        DType::Utf8(Nullability::NonNullable),
        payload_lens.len(),
        &res,
    )
    .expect("descriptors fit");
    for &block_len in payload_lens {
        let payload = vec![b'x'; block_len];
        builder
            .try_append_value(&payload, &res)
            .expect("block fits");
    }
    if expect_ok {
        let arr = builder
            .try_finish(&res)
            .unwrap_or_else(|e| panic!("{label}: final flush should succeed, got {e:?}"));
        assert_eq!(arr.len(), payload_lens.len());
        drop(arr);
    } else {
        let err = builder
            .try_finish(&res)
            .expect_err("final flush must refuse when completed Vec growth is unbudgeted");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "{label}: expected ResourcesExhausted, got {err:?}"
        );
    }
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that `AdmittedVarBinViewBuilder::try_finish` pre-admits Vortex's
/// final flush of the active payload block into `completed: Vec<ByteBuffer>`
/// (both initial 0->4 allocation and 4->8 capacity doubling) before calling
/// into Vortex.
///
/// # Panics
///
/// Panics if the final flush escapes admission or fails when capacity is ample.
pub(super) fn run_varbinview_builder_admits_final_flush_completed_vec_growth() {
    let completed_entry = size_of::<vortex::buffer::ByteBuffer>();
    let four_cap_bytes = 4 * completed_entry;
    let eight_cap_bytes = 8 * completed_entry;

    // Single 13-byte out-of-line value: 16 B view descriptor + 4096 B active
    // payload block = 4112 B before `try_finish`, which must admit `4 * sizeof(ByteBuffer)`.
    let tight_budget = 16 + 4096;
    assert_varbinview_final_flush_case(tight_budget, &[13], false, "varbinview_final_flush_tight");
    assert_varbinview_final_flush_case(
        tight_budget + four_cap_bytes,
        &[13],
        true,
        "varbinview_final_flush_exact",
    );

    // 4->8 capacity doubling boundary on final flush: 4 completed blocks + 1 active block.
    // Block sizes: 4 KiB, 8 KiB, 16 KiB, 32 KiB (completed = 4, cap = 4), then 64 KiB active.
    let five_blocks_bytes = 5 * 16 + 4096 + 8192 + 16384 + 32768 + 65536;
    let five_lens = [4096usize, 8192, 16384, 32768, 13];
    assert_varbinview_final_flush_case(
        five_blocks_bytes + four_cap_bytes,
        &five_lens,
        false,
        "varbinview_final_flush_double",
    );
    assert_varbinview_final_flush_case(
        five_blocks_bytes + four_cap_bytes + eight_cap_bytes,
        &five_lens,
        true,
        "varbinview_final_flush_double_ok",
    );
}

/// Verifies that successful optional byte-length caching cannot exhaust memory
/// needed for the required `4 * N` Int32 output: for 10,000 inline strings
/// under a 220,000 B budget, optional cache retention is evicted on output
/// admission pressure and evaluation succeeds via the direct Int32 path.
///
/// # Panics
///
/// Panics if evaluation fails under the 220,000 B budget or leaks reserved bytes.
pub(super) fn run_optional_byte_length_cache_evicts_and_falls_back_under_output_pressure() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let n = 10_000_usize;
    let vals: Vec<String> = (0..n).map(|i| format!("v{i}")).collect();
    let source = VarBinViewArray::from_iter_str(vals.iter().map(String::as_str)).into_array();

    // 220,000 B budget: 160,000 B source retention + 40,000 B cached lengths fit
    // (~200,000 B), leaving insufficient headroom for the 40,000 B Int32 output.
    // Evicting the optional cache allows the direct 40,000 B Int32 path to succeed.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(220_000));
    let registry = SharedDictEvalRegistry::new(&pool);
    let mut cache = DictEvalCache::default();
    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let input_field = Arc::new(arrow::datatypes::Field::new("s", DataType::Utf8View, false));
    let output_field = Arc::new(arrow::datatypes::Field::new("len", DataType::Int32, false));
    let spec = ComputedColSpec {
        expr: Arc::new(Column::new("s", 0)),
        input_proj_cols: vec![0],
        input_schema: single_col_schema(input_field.as_ref()),
        output_field,
        is_group_key: false,
        maps_null_to_non_null: false,
        native_kernel: Some(NativeKernel::ByteLength),
    };
    let env = DictEvalEnv {
        shared_eval: &registry,
        shared_dicts: None,
        session: &session,
    };
    let mut eval_res = registry.new_eval_scratch_reservation();
    let result = try_eval_on_dict_values(&source, &spec, &mut cache, &env, &mut eval_res, &mut ctx)
        .expect("evicting optional length cache must let direct Int32 output succeed")
        .expect("direct Int32 output must be produced");
    assert_eq!(
        registry.byte_length_cache_count(),
        0,
        "optional byte-length cache must be evicted after output admission pressure"
    );
    let CachedEvalResult::Values { values, .. } = result else {
        panic!("expected Values");
    };
    let prim = values.execute::<PrimitiveArray>(&mut ctx).expect("prim");
    let slice = prim.as_slice::<i32>();
    assert_eq!(slice.len(), n);
    assert_eq!(slice[0], 2);
    assert_eq!(slice[9999], 5);
    drop(eval_res);
    drop(cache);
    drop(registry);
    assert_eq!(pool.reserved(), 0);
}

/// Test-only `PhysicalExpr` wrapper counting total rows passed to `evaluate`.
#[derive(Debug)]
struct CountingExpr(
    Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    Arc<std::sync::atomic::AtomicUsize>,
);

impl PartialEq for CountingExpr {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq(&other.0)
    }
}

impl Eq for CountingExpr {}

impl std::hash::Hash for CountingExpr {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl std::fmt::Display for CountingExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl datafusion::physical_expr::PhysicalExpr for CountingExpr {
    fn fmt_sql(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt_sql(f)
    }
    fn data_type(&self, s: &arrow::datatypes::Schema) -> DataFusionResult<DataType> {
        self.0.data_type(s)
    }
    fn nullable(&self, s: &arrow::datatypes::Schema) -> DataFusionResult<bool> {
        self.0.nullable(s)
    }
    fn evaluate(&self, b: &RecordBatch) -> DataFusionResult<ColumnarValue> {
        self.1
            .fetch_add(b.num_rows(), std::sync::atomic::Ordering::Relaxed);
        self.0.evaluate(b)
    }
    fn children(&self) -> Vec<&Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
        vec![&self.0]
    }
    fn with_new_children(
        self: Arc<Self>,
        c: Vec<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    ) -> DataFusionResult<Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
        Ok(Arc::new(Self(Arc::clone(&c[0]), Arc::clone(&self.1))))
    }
}

/// Verifies cached constant scalar expansion refuses under a tight 4 KiB pool
/// before calling `ScalarValue::to_array_of_size(len)`.
fn assert_tight_constant_expansion_admission(session: &VortexSession, ctx: &mut ExecutionCtx) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::physical_expr::expressions::Literal;
    use vortex::mask::Mask;

    let const_text = "x".repeat(64);
    let n_rows = 1_000_usize;
    let values = VarBinViewArray::from_iter_str(["a", "b"]).into_array();
    let codes = PrimitiveArray::from_iter((0..n_rows).map(|i| u32::try_from(i % 2).unwrap()));
    let const_spec = ComputedColSpec {
        expr: Arc::new(Literal::new(ScalarValue::Utf8(Some(const_text)))),
        input_proj_cols: vec![0],
        input_schema: single_col_schema(&arrow::datatypes::Field::new(
            "s",
            DataType::Utf8View,
            false,
        )),
        output_field: Arc::new(arrow::datatypes::Field::new("c", DataType::Utf8, false)),
        is_group_key: false,
        maps_null_to_non_null: false,
        native_kernel: None,
    };

    let tight_const_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4_096));
    let tight_const_reg = SharedDictEvalRegistry::new(&tight_const_pool);
    let mut tight_const_cache = DictEvalCache::default();
    let mut tight_seg = DecodedSegment {
        len: n_rows,
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(codes),
            codes_validity: Mask::new_true(n_rows),
            values,
            compacted: None,
            offset: 0,
            len: n_rows,
        }],
    };
    let mut tight_ctx = DictEvalCtx {
        cache: &mut tight_const_cache,
        shared_eval: &tight_const_reg,
        shared_dicts: None,
        session,
        ctx,
    };
    let err = materialize_computed_cols(
        &mut tight_seg,
        std::slice::from_ref(&const_spec),
        &mut tight_ctx,
    )
    .expect_err("constant expansion must refuse when expanded array exceeds pool");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    drop(tight_seg);
    drop(tight_const_cache);
    drop(tight_const_reg);
    assert_eq!(tight_const_pool.reserved(), 0);
}

/// Builds a conditional expanding `CASE WHEN s = 'k000' THEN 'x' ELSE concat(s, <128B>) END`
/// [`ComputedColSpec`] wrapped in [`CountingExpr`], alongside the concat `ScalarUDF`.
fn build_conditional_expanding_spec(
    evaluated_rows: &Arc<std::sync::atomic::AtomicUsize>,
) -> (
    ComputedColSpec,
    Arc<datafusion::logical_expr::ScalarUDF>,
    FieldRef,
) {
    use datafusion::physical_expr::ScalarFunctionExpr;
    use datafusion::physical_expr::expressions::Literal;

    let concat_udf = datafusion::functions::string::concat();
    let input_field = Arc::new(arrow::datatypes::Field::new("s", DataType::Utf8, false));
    let output_field = Arc::new(arrow::datatypes::Field::new("out", DataType::Utf8, false));
    let pad_concat: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "concat",
        Arc::clone(&concat_udf),
        vec![
            Arc::new(Column::new("s", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some("S".repeat(128))))),
        ],
        Arc::clone(&output_field),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let is_first: Arc<dyn PhysicalExpr> =
        Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
            Arc::new(Column::new("s", 0)),
            datafusion::logical_expr::Operator::Eq,
            Arc::new(Literal::new(ScalarValue::Utf8(Some("k000".to_owned())))),
        ));
    let case_expr: Arc<dyn PhysicalExpr> = Arc::new(
        datafusion::physical_expr::expressions::CaseExpr::try_new(
            None,
            vec![(
                is_first,
                Arc::new(Literal::new(ScalarValue::Utf8(Some("x".to_owned())))) as _,
            )],
            Some(pad_concat),
        )
        .expect("build conditional expanding expr"),
    );
    let expand_spec = ComputedColSpec {
        expr: Arc::new(CountingExpr(case_expr, Arc::clone(evaluated_rows))),
        input_proj_cols: vec![0],
        input_schema: single_col_schema(input_field.as_ref()),
        output_field: Arc::clone(&output_field),
        is_group_key: false,
        maps_null_to_non_null: false,
        native_kernel: None,
    };
    (expand_spec, concat_udf, output_field)
}

/// Verifies single-entry literal and repeated-column expanding `concat`
/// expressions are refused before `expr.evaluate()` (`evaluated_rows == 0`).
fn assert_single_entry_expanding_refusal(
    session: &VortexSession,
    expand_spec: &ComputedColSpec,
    concat_udf: &Arc<datafusion::logical_expr::ScalarUDF>,
    output_field: &FieldRef,
    evaluated_rows: &Arc<std::sync::atomic::AtomicUsize>,
    ctx: &mut ExecutionCtx,
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::physical_expr::ScalarFunctionExpr;
    use datafusion::physical_expr::expressions::Literal;

    let mk_concat = |args: Vec<Arc<dyn PhysicalExpr>>| -> Arc<dyn PhysicalExpr> {
        Arc::new(ScalarFunctionExpr::new(
            "concat",
            Arc::clone(concat_udf),
            args,
            Arc::clone(output_field),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ))
    };
    for (pool_cap, src, expr) in [
        (
            48 * 1024,
            VarBinViewArray::from_iter_str(["a"]).into_array(),
            mk_concat(vec![
                Arc::new(Column::new("s", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some("Z".repeat(1 << 20))))),
            ]),
        ),
        (
            256 * 1024,
            VarBinViewArray::from_iter_str(["A".repeat(64 * 1024)]).into_array(),
            mk_concat(vec![Arc::new(Column::new("s", 0)) as _; 16]),
        ),
    ] {
        evaluated_rows.store(0, std::sync::atomic::Ordering::Relaxed);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_cap));
        let (reg, mut cache) = (SharedDictEvalRegistry::new(&pool), DictEvalCache::default());
        let env = DictEvalEnv {
            shared_eval: &reg,
            shared_dicts: None,
            session,
        };
        let mut res_guard = reg.new_eval_scratch_reservation();
        let spec = ComputedColSpec {
            expr: Arc::new(CountingExpr(expr, Arc::clone(evaluated_rows))),
            ..expand_spec.clone()
        };
        let out = try_eval_on_dict_values(&src, &spec, &mut cache, &env, &mut res_guard, ctx);
        assert!(matches!(out, Err(DataFusionError::ResourcesExhausted(_))));
        assert_eq!(evaluated_rows.load(std::sync::atomic::Ordering::Relaxed), 0);
        drop((res_guard, cache, reg));
        assert_eq!(pool.reserved(), 0);
    }
}

/// Verifies a returned `VortexColumn::Dict` keeps its `Arc<ChargedDictResult>`
/// charged after both registry and worker cache drop until the segment drops.
fn assert_returned_dict_column_keeps_charge_alive(
    session: &VortexSession,
    short_source: VortexArrayRef,
    n_dict: usize,
    expand_spec: ComputedColSpec,
    ctx: &mut ExecutionCtx,
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::mask::Mask;

    let ample_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let ample_reg = SharedDictEvalRegistry::new(&ample_pool);
    let mut ample_cache = DictEvalCache::default();
    let dict_codes = PrimitiveArray::from_iter((0..n_dict).map(|i| u32::try_from(i).unwrap()));
    let mut seg = DecodedSegment {
        len: n_dict,
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(dict_codes),
            codes_validity: Mask::new_true(n_dict),
            values: short_source,
            compacted: None,
            offset: 0,
            len: n_dict,
        }],
    };
    let mut ample_ctx = DictEvalCtx {
        cache: &mut ample_cache,
        shared_eval: &ample_reg,
        shared_dicts: None,
        session,
        ctx,
    };
    materialize_computed_cols(&mut seg, &[expand_spec], &mut ample_ctx)
        .expect("ample budget succeeds for expanding dict expression");
    assert_eq!(seg.columns.len(), 2);

    drop(ample_cache);
    drop(ample_reg);
    assert!(
        ample_pool.reserved() > 100_000,
        "returned VortexColumn::Dict must keep charged result alive after registry/cache drop, got {}",
        ample_pool.reserved()
    );
    drop(seg);
    assert_eq!(ample_pool.reserved(), 0);
}

/// Verifies continuous allocation coverage for generic dictionary evaluation:
/// 1. Cached constant expansion pre-admits `scalar.to_array_of_size(len)` before
///    allocating instead of relying on a fixed 64-byte scalar charge.
/// 2. Expanding variable-width generic expressions admit their projected output
///    size before evaluating the full dictionary.
/// 3. Returned dictionary columns remain bound to `Arc<ChargedDictResult>` so
///    memory stays charged after registry and worker cache drop until the
///    returned column itself is released.
///
/// # Panics
///
/// Panics if any admission check fails or reserved bytes leak after release.
pub(super) fn run_constant_expansion_expanding_expr_and_returned_column_lifetime_admission() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    assert_tight_constant_expansion_admission(&session, &mut ctx);

    let n_dict = 1_000_usize;
    let short_vals: Vec<String> = (0..n_dict).map(|i| format!("k{i:03}")).collect();
    let short_source =
        VarBinViewArray::from_iter_str(short_vals.iter().map(String::as_str)).into_array();
    let evaluated_rows = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (expand_spec, concat_udf, output_field) = build_conditional_expanding_spec(&evaluated_rows);

    // Budget (48 KiB) fits decoded input (~8 KiB) + early chunks, refusing before full output.
    let tight_expand_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(48 * 1024));
    let tight_expand_reg = SharedDictEvalRegistry::new(&tight_expand_pool);
    let mut tight_expand_cache = DictEvalCache::default();
    let tight_env = DictEvalEnv {
        shared_eval: &tight_expand_reg,
        shared_dicts: None,
        session: &session,
    };
    let mut expand_res = tight_expand_reg.new_eval_scratch_reservation();
    let res = try_eval_on_dict_values(
        &short_source,
        &expand_spec,
        &mut tight_expand_cache,
        &tight_env,
        &mut expand_res,
        &mut ctx,
    );
    assert!(matches!(res, Err(DataFusionError::ResourcesExhausted(_))));
    let rows_evaled = evaluated_rows.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        rows_evaled > 0 && rows_evaled < n_dict / 2,
        "chunked admission must halt before full eval, evaluated {rows_evaled}/{n_dict}"
    );
    assert_single_entry_expanding_refusal(
        &session,
        &expand_spec,
        &concat_udf,
        &output_field,
        &evaluated_rows,
        &mut ctx,
    );
    drop((expand_res, tight_expand_cache, tight_expand_reg));
    assert_eq!(tight_expand_pool.reserved(), 0);

    assert_returned_dict_column_keeps_charge_alive(
        &session,
        short_source,
        n_dict,
        expand_spec,
        &mut ctx,
    );
}

const SAMPLE_WORDS: &[&str] = &[
    "",
    "a",
    "ab",
    "abc",
    "abcd",
    "b",
    "bc",
    "hello",
    "HELLO",
    "world",
    "héllo",
    "日本語",
];

/// Verifies `DictPredicateBitmap` evaluates per-code boolean predicates once per
/// non-null dictionary entry, gathers and AND-masks bitmaps with validity, and
/// never invokes the predicate on null dictionary codes.
///
/// # Panics
///
/// Panics if predicate results, mask gathering, or null-code skipping mismatch.
pub(super) fn run_dict_predicate_bitmap_gathers_masks_and_skips_null_codes() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4096));
    let res = MemoryConsumer::new("dict_predicate_bitmap_test").register(&pool);

    let values = VarBinViewArray::from_iter_str(SAMPLE_WORDS.iter().copied()).into_array();
    let bitmap = length::DictPredicateBitmap::try_build(&values, |b| b.len() > 3, &res, &mut ctx)
        .expect("build predicate bitmap");
    assert_eq!((bitmap.ncodes(), bitmap.evaluated_codes()), (12, 12));
    for (code, word) in SAMPLE_WORDS.iter().enumerate() {
        assert_eq!(bitmap.test(code), word.len() > 3, "mismatch at code {code}");
    }

    let codes_u16: [u16; 130] = std::array::from_fn(|row| u16::try_from((row * 7) % 12).unwrap());
    let codes_u32: [u32; 130] = std::array::from_fn(|row| u32::try_from((row * 7) % 12).unwrap());
    let codes_u64: [u64; 130] = std::array::from_fn(|row| u64::try_from((row * 7) % 12).unwrap());
    let mut valid = [u64::MAX; 3];
    valid[0] &= !0b110;
    let mut expected_out = [0u64; 3];
    for row in 0..130 {
        let (w, b) = (row / 64, row % 64);
        if ((valid[w] >> b) & 1) != 0 && SAMPLE_WORDS[(row * 7) % 12].len() > 3 {
            expected_out[w] |= 1u64 << b;
        }
    }
    let (mut out_u16, mut out_u32, mut out_u64) = ([0u64; 3], [0u64; 3], [0u64; 3]);
    bitmap.gather_mask(&codes_u16, &valid, &mut out_u16);
    bitmap.gather_mask(&codes_u32, &valid, &mut out_u32);
    bitmap.gather_mask(&codes_u64, &valid, &mut out_u64);
    assert_eq!(
        (out_u16, out_u32, out_u64),
        (expected_out, expected_out, expected_out)
    );

    let init_and = [
        (1u64 << 0) | (1u64 << 3) | (1u64 << 4),
        1u64 << 1,
        1u64 << 0,
    ];
    let expected_and = std::array::from_fn(|i| init_and[i] & expected_out[i]);
    let (mut and_u16, mut and_u32, mut and_u64) = (init_and, init_and, init_and);
    bitmap.and_mask(&codes_u16, &mut and_u16);
    bitmap.and_mask(&codes_u32, &mut and_u32);
    bitmap.and_mask(&codes_u64, &mut and_u64);
    assert_eq!(
        (and_u16, and_u32, and_u64),
        (expected_and, expected_and, expected_and)
    );
    drop(bitmap);

    // Null code 2 ("ab") must never be passed to the predicate closure.
    let nullable: [Option<&str>; 12] =
        std::array::from_fn(|i| if i == 2 { None } else { Some(SAMPLE_WORDS[i]) });
    let null_values = VarBinViewArray::from_iter_nullable_str(nullable).into_array();
    let mut saw_null_entry = false;
    let null_bitmap = length::DictPredicateBitmap::try_build(
        &null_values,
        |b| {
            if b == b"ab" {
                saw_null_entry = true;
            }
            true
        },
        &res,
        &mut ctx,
    )
    .expect("build nullable predicate bitmap");
    assert!(
        !saw_null_entry,
        "null dictionary code must never be evaluated"
    );
    assert!(!null_bitmap.test(2));
    assert_eq!(null_bitmap.evaluated_codes(), 11);
    drop(null_bitmap);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies `DictHashTable::try_build_derived` and `try_eval_derived_str_values`
/// govern allocations, hash derived views deterministically, and compute exact
/// linear distinct counts even when compaction is declined.
///
/// # Panics
///
/// Panics if derived hashes, views, distinct counts, or pool settlement mismatch.
pub(super) fn run_dict_hash_table_and_derived_str_eval_deduplicate_and_govern_memory() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8192));
    let res = MemoryConsumer::new("dict_hash_and_derived_test").register(&pool);
    let vbv = VarBinViewArray::from_iter_str(SAMPLE_WORDS.iter().copied());

    let lower_tbl = length::DictHashTable::try_build_derived(
        &vbv,
        |src, out| out.extend(src.iter().map(u8::to_ascii_lowercase)),
        &res,
        &mut ctx,
    )
    .expect("build lower hash table");
    assert_eq!(lower_tbl.evaluated_codes(), 12);
    assert_eq!(lower_tbl.hashes()[7], lower_tbl.hashes()[8]); // "hello" == "HELLO"
    assert_ne!(lower_tbl.hashes()[1], lower_tbl.hashes()[5]); // "a" != "b"
    let mut gathered = [0u64; 2];
    lower_tbl.gather(&[1, 5], &mut gathered);
    assert_eq!(gathered, [lower_tbl.hashes()[1], lower_tbl.hashes()[5]]);
    drop(lower_tbl);

    let eval = compact::try_eval_derived_str_values(
        &vbv,
        |b, out| {
            if b.len() % 2 == 0 {
                for &byte in b {
                    out.push(byte.to_ascii_uppercase())?;
                }
            } else if !b.is_empty() {
                out.push(b[0])?;
            }
            Ok(())
        },
        &res,
        &mut ctx,
    )
    .expect("eval derived strings");
    assert_eq!(eval.evaluated_codes, 12);
    assert_eq!(eval.distinct_count, 11);
    let out_vbv = if let Some(ref c) = eval.compacted {
        c.unique_values
            .clone()
            .execute::<VarBinViewArray>(&mut ctx)
            .expect("execute compacted unique values")
    } else {
        eval.values
            .clone()
            .execute::<VarBinViewArray>(&mut ctx)
            .expect("execute derived values")
    };
    let view_at = |code: usize| -> Vec<u8> {
        let idx = eval
            .compacted
            .as_ref()
            .map_or(code, |c| c.remap[code] as usize);
        out_vbv.bytes_at(idx).as_slice().to_vec()
    };
    assert_eq!(view_at(4), b"ABCD");
    assert_eq!(view_at(3), b"a");
    assert_eq!(view_at(0), b"");
    for (code, word) in SAMPLE_WORDS.iter().enumerate() {
        let mut expected = Vec::new();
        let b = word.as_bytes();
        if b.len() % 2 == 0 {
            expected.extend(b.iter().map(u8::to_ascii_uppercase));
        } else if !b.is_empty() {
            expected.push(b[0]);
        }
        assert_eq!(view_at(code), expected, "derived view mismatch at {code}");
    }
    let mut gathered_i64 = [-1i64; 4];
    length::gather_i64_with_validity(
        &[0, 1, 2, 3, 4, 5, 6, 5, 5, 5, 6, 9],
        &[3, 0, 11, 7],
        0b1011,
        &mut gathered_i64,
    );
    assert_eq!(gathered_i64, [3, 0, -1, 5]);
    drop(out_vbv);
    drop(eval);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies `eval_native_prefix_delim_varbinview_codes` handles both sparse
/// subsets and out-of-order code access without cross-contaminating prefix
/// memoization across an intervening unmatched URL.
///
/// # Panics
///
/// Panics if unvisited codes are not `COMPACT_NULL_ID`, out-of-order hosts
/// cross-contaminate, or memory leaks.
pub(super) fn run_sparse_and_out_of_order_prefix_delim_codes_never_cross_contaminate() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    let urls = [
        Some("https://example.com/1"),
        Some("https://www.example.com/2"),
        None,
        Some("https://shop.example.org/item"),
        Some("https://a.example/x"),
        Some("ftp://b/y"),
        Some("https://a.example/z"),
    ];
    let vbv = VarBinViewArray::from_iter_nullable_str(urls);
    let pat = PrefixDelimPattern { strip_www: true };
    let field = arrow::datatypes::Field::new("host", DataType::Utf8View, true);
    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut res = MemoryConsumer::new("sparse_ooo_prefix_delim").register(&pool);

    // Sparse out-of-order subset: visit [6, 5, 4, 2, 0] only; codes 1 and 3 unvisited.
    let visit = [6u32, 5, 4, 2, 0];
    let (result, evaluated) = compact::eval_native_prefix_delim_varbinview_codes(
        &vbv, &visit, pat, &field, &mut res, &mut ctx,
    )
    .expect("sparse out-of-order eval succeeds");
    assert_eq!(evaluated, 4, "null code 2 must not be counted as evaluated");
    let CachedEvalResult::Values {
        compacted: Some(compacted),
        ..
    } = result
    else {
        panic!("expected compacted result");
    };
    let uvbv = compacted
        .unique_values
        .clone()
        .execute::<VarBinViewArray>(&mut ctx)
        .expect("unique values");
    assert_eq!(compacted.remap[1], COMPACT_NULL_ID);
    assert_eq!(compacted.remap[2], COMPACT_NULL_ID);
    assert_eq!(compacted.remap[3], COMPACT_NULL_ID);
    assert_eq!(compacted.remap[4], compacted.remap[6]);
    assert_ne!(compacted.remap[4], compacted.remap[5]);
    assert_eq!(
        uvbv.bytes_at(compacted.remap[4] as usize).as_slice(),
        b"a.example"
    );
    assert_eq!(
        uvbv.bytes_at(compacted.remap[5] as usize).as_slice(),
        b"ftp://b/y"
    );
    assert_eq!(
        uvbv.bytes_at(compacted.remap[0] as usize).as_slice(),
        b"example.com"
    );
    drop(uvbv);
    drop(compacted);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}
