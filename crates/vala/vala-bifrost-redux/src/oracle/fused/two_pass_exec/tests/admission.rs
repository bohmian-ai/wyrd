/// Non-cheatable proof that `DictRegistry` charges decoded
/// non-`FlatDict` `VarBinViewArray` payload bytes on registration,
/// deduplicates identical slices without double-charging, rejects
/// registration on tight OOM before allocation, and settles to 0 on drop.
#[test]
fn indexed_dict_registry_charges_non_flat_varbinview_payload_bytes() {
    let strings: Vec<Option<String>> = (0..256_usize)
        .map(|i| {
            if i == 0 {
                None
            } else {
                Some(format!(
                    "non_flat_dict_payload_entry_{i:04}_padding_bytes_0123456789"
                ))
            }
        })
        .collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(strings);
    let session = vortex::session::VortexSession::empty();
    let mut ctx = ExecutionCtx::new(session);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("validity mask");
    let slice = DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    };
    let payload = slice.owned_heap_bytes();
    assert!(
        payload > 16 * 1024,
        "VarBinView non-FlatDict slice must report substantial payload bytes (got {payload})"
    );

    let group_cols = vec![(0, DataType::Int64), (1, DataType::Utf8)];
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let mut shards = Pass2WorkerShards::try_new(&group_cols, 1, &pool).expect("shards");
    let slot1 = shards
        .register_worker_dict(slice.clone())
        .expect("register varbinview");
    let reserved_after_first = pool.reserved();
    assert!(
        reserved_after_first >= payload,
        "worker dict reservation ({reserved_after_first}) must charge VarBinView payload ({payload})"
    );
    // Re-registering identical slice deduplicates without double-charging.
    let slot2 = shards
        .register_worker_dict(slice.clone())
        .expect("dedup register");
    assert_eq!(slot1, slot2);
    assert_eq!(pool.reserved(), reserved_after_first);
    drop(shards);
    assert_eq!(pool.reserved(), 0);

    // Tight OOM pool smaller than `payload` must reject registration cleanly
    // and settle to 0.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(payload / 2));
    let mut tight_shards =
        Pass2WorkerShards::try_new(&group_cols, 1, &tight_pool).expect("tight shards");
    let err = tight_shards
        .register_worker_dict(slice)
        .expect_err("tight pool must reject non-FlatDict VarBinView payload");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err}"
    );
    drop(tight_shards);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Builds a synthetic `FileScanConfig` containing `file_count` 16 KiB Vortex files.
///
/// # Panics
///
/// Panics if the synthetic object-store URL fails to parse.
fn build_many_file_scan_config(file_count: usize) -> FileScanConfig {
    let schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
    let vx_source = Arc::new(VortexSource::new(
        Arc::clone(&schema).into(),
        vortex::session::VortexSession::empty(),
    ));
    let many_files: Vec<PartitionedFile> = (0..file_count)
        .map(|i| PartitionedFile::new(format!("tenant/sched_oom_{i:03}.vortex"), 16 * 1024))
        .collect();
    FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://sched-oom/").expect("url"),
        vx_source as Arc<dyn FileSource>,
    )
    .with_file_group(FileGroup::new(many_files))
    .build()
}

/// Verifies an adequate pool retains the scheduler reservation during execution and settles to 0.
///
/// # Panics
///
/// Panics if worker execution fails, reservation is not held live, or pool fails to settle.
async fn assert_scheduler_adequate_pool(fsc: &FileScanConfig) {
    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let observed_live_reserved = Arc::new(AtomicUsize::new(0));
    let (_parts, results) = collect_parallel_morsel_workers::<(), _, _, _>(
        fsc,
        4,
        &ok_pool,
        None,
        owner_partition_count,
        |_worker_idx, _num_parts, _seed, _sched, _cancel| {
            let pool_c = Arc::clone(&ok_pool);
            let obs = Arc::clone(&observed_live_reserved);
            async move {
                obs.fetch_max(pool_c.reserved(), AtomicOrdering::AcqRel);
                Ok(())
            }
        },
    )
    .await
    .expect("adequate pool must admit MorselScheduler and complete workers");
    assert!(!results.is_empty());
    assert!(
        observed_live_reserved.load(AtomicOrdering::Acquire) > 2 * 1024,
        "scheduler reservation must remain held while workers execute"
    );
    assert_eq!(
        ok_pool.reserved(),
        0,
        "scheduler reservation must settle to 0 after worker completion"
    );
}

/// Verifies that [`collect_parallel_morsel_workers`] pre-admits
/// [`MorselScheduler`] scheduling vectors plus seed storage via
/// [`MorselScheduler::try_new_reserved`], refuses a tight pool cleanly
/// BEFORE starting any worker with `0` settlement, retains the scheduler
/// reservation while workers execute, and settles to `0` after completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn morsel_scheduler_pre_admission_rejects_tight_pool_before_worker_startup() {
    let fsc = build_many_file_scan_config(128);

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 * 1024));
    let started_workers = Arc::new(AtomicUsize::new(0));
    let err = collect_parallel_morsel_workers::<(), _, _, _>(
        &fsc,
        8,
        &tight_pool,
        None,
        owner_partition_count,
        |_worker_idx, _num_parts, _seed, _sched, _cancel| {
            let started = Arc::clone(&started_workers);
            async move {
                started.fetch_add(1, AtomicOrdering::AcqRel);
                Ok(())
            }
        },
    )
    .await
    .expect_err("tight 2 KiB pool must reject 128-file MorselScheduler pre-admission");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted from scheduler pre-admission, got {err:?}"
    );
    assert_eq!(
        started_workers.load(AtomicOrdering::Acquire),
        0,
        "scheduler OOM must refuse before spawning any worker"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "scheduler pre-admission OOM must settle pool to 0"
    );

    assert_scheduler_adequate_pool(&fsc).await;
}

/// Zero-allocation [`MemoryPool`] wrapper recording exact `try_grow`
/// success/failure parameters so pre-admission proofs verify the exact
/// requested byte count, existing reservation size, and live pool state
/// without instrumenting production code.
struct PreAdmissionAuditPool {
    /// Underlying greedy memory pool enforcing the tight cap.
    inner: GreedyMemoryPool,
    /// Number of successful `grow`/`try_grow` calls observed.
    grow_calls: AtomicUsize,
    /// Peak live reserved bytes observed across all successful grows.
    peak_reserved: AtomicUsize,
    /// Total number of failed `try_grow` attempts.
    failed_try_grows: AtomicUsize,
    /// Existing reservation size on the first failed `try_grow`.
    first_failed_existing: AtomicUsize,
    /// Additional bytes requested on the first failed `try_grow`.
    first_failed_additional: AtomicUsize,
    /// Total pool reserved bytes at the moment of the first failed `try_grow`.
    first_failed_pool_reserved: AtomicUsize,
}

impl PreAdmissionAuditPool {
    /// Creates a new audit pool backed by a [`GreedyMemoryPool`] of `cap` bytes.
    fn new(cap: usize) -> Self {
        Self {
            inner: GreedyMemoryPool::new(cap),
            grow_calls: AtomicUsize::new(0),
            peak_reserved: AtomicUsize::new(0),
            failed_try_grows: AtomicUsize::new(0),
            first_failed_existing: AtomicUsize::new(usize::MAX),
            first_failed_additional: AtomicUsize::new(0),
            first_failed_pool_reserved: AtomicUsize::new(0),
        }
    }
}

impl std::fmt::Debug for PreAdmissionAuditPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreAdmissionAuditPool")
            .field("reserved", &self.inner.reserved())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for PreAdmissionAuditPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PreAdmissionAuditPool(inner={})", self.inner)
    }
}

impl MemoryPool for PreAdmissionAuditPool {
    fn name(&self) -> &'static str {
        "PreAdmissionAuditPool"
    }

    fn grow(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) {
        self.inner.grow(reservation, additional);
        self.grow_calls.fetch_add(1, AtomicOrdering::SeqCst);
        self.peak_reserved
            .fetch_max(self.inner.reserved(), AtomicOrdering::SeqCst);
    }

    fn shrink(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        shrink: usize,
    ) {
        self.inner.shrink(reservation, shrink);
    }

    fn try_grow(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) -> DataFusionResult<()> {
        match self.inner.try_grow(reservation, additional) {
            Ok(()) => {
                self.grow_calls.fetch_add(1, AtomicOrdering::SeqCst);
                self.peak_reserved
                    .fetch_max(self.inner.reserved(), AtomicOrdering::SeqCst);
                Ok(())
            }
            Err(err) => {
                if self.failed_try_grows.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                    self.first_failed_existing
                        .store(reservation.size(), AtomicOrdering::SeqCst);
                    self.first_failed_additional
                        .store(additional, AtomicOrdering::SeqCst);
                    self.first_failed_pool_reserved
                        .store(self.inner.reserved(), AtomicOrdering::SeqCst);
                }
                Err(err)
            }
        }
    }

    fn reserved(&self) -> usize {
        self.inner.reserved()
    }

    fn register(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.register(consumer);
    }

    fn unregister(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.unregister(consumer);
    }
}

/// Builds a [`Pass1BytesOwnerOut`] holding one 600 KiB repeated key filled with `fill`.
///
/// # Panics
///
/// Panics if the owner's initial memory reservation fails.
fn make_600kib_bytes_owner(fill: u8, pool: &Arc<dyn MemoryPool>) -> Pass1BytesOwnerOut {
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let payload = vec![fill; 600 * 1024];
    let mut arena = StringArena::with_capacity(payload.len());
    let key = HashedStringKey::from_bytes(&payload, &mut arena, &hasher);
    let repeated = vec![key];
    let mut reservation = FusedReservation::new("test_pass1_owner", pool);
    let owner_bytes = repeated
        .capacity()
        .saturating_mul(size_of::<HashedStringKey>())
        .saturating_add(arena.allocated_bytes());
    reservation
        .sync_exact(owner_bytes)
        .expect("owner initial reservation");
    Pass1BytesOwnerOut {
        repeated,
        singletons: Vec::new(),
        arena,
        has_null: false,
        eliminated_rows: 0,
        reservation,
    }
}

/// Measures the baseline thread allocation count of a pure pre-admission refusal.
///
/// # Panics
///
/// Panics if the baseline owner reservation fails or the probe unexpectedly succeeds.
fn measure_bytes_pre_admission_refusal_baseline(
    tight_cap: usize,
    owners_reserved: usize,
    expected_combined_est_bytes: usize,
) -> usize {
    let baseline_pool: Arc<dyn MemoryPool> = Arc::new(PreAdmissionAuditPool::new(tight_cap));
    let mut baseline_owners_res = FusedReservation::new("baseline_owners", &baseline_pool);
    baseline_owners_res
        .sync_exact(owners_reserved)
        .expect("baseline owner reservation");
    let (baseline_res, baseline_refusal_allocs) =
        crate::oracle::fused::test_support::count_thread_allocations(|| {
            let mut res = FusedReservation::new("FusedTwoPassTopK::pass1_admit", &baseline_pool);
            res.sync_exact(expected_combined_est_bytes)
        });
    drop(baseline_owners_res);
    assert!(
        matches!(baseline_res, Err(DataFusionError::ResourcesExhausted(_))),
        "baseline pre-admission probe must refuse"
    );
    baseline_refusal_allocs
}

/// Asserts that `audit` recorded exactly one slab-accurate pre-admission refusal before allocation.
///
/// # Panics
///
/// Panics if failed grow counts, requested bytes, live reservation, or peak tracking mismatch.
fn assert_audit_pool_refused_before_alloc(
    audit: &PreAdmissionAuditPool,
    expected_est: usize,
    owners_reserved: usize,
    grows_before: usize,
    peak_before: usize,
) {
    assert_eq!(
        audit.failed_try_grows.load(AtomicOrdering::SeqCst),
        1,
        "expected exactly one failed try_grow during combine_pass1_bytes_owners"
    );
    assert_eq!(
        audit.first_failed_existing.load(AtomicOrdering::SeqCst),
        0,
        "refused try_grow must originate from combine_pass1_bytes_owners pre-admission \
         (0 bytes already reserved), not downstream FlatBytesAdmitSet::try_from_owned_keys"
    );
    assert_eq!(
        audit.first_failed_additional.load(AtomicOrdering::SeqCst),
        expected_est,
        "refused try_grow must request exact slab-accurate combined bytes, not raw payload"
    );
    assert_eq!(
        audit
            .first_failed_pool_reserved
            .load(AtomicOrdering::SeqCst),
        owners_reserved,
        "owners must still be live when pre-admission refuses (before drop(owners) / admit-set handoff)"
    );
    assert_eq!(
        audit.grow_calls.load(AtomicOrdering::SeqCst),
        grows_before,
        "refused combine_pass1_bytes_owners must not succeed on any intermediate pool growth"
    );
    assert_eq!(
        audit.peak_reserved.load(AtomicOrdering::SeqCst),
        peak_before,
        "refused combine_pass1_bytes_owners must not raise peak reserved above initial owners"
    );
}

/// Verifies `combine_pass1_bytes_owners` refuses under `tight_cap` with zero extra allocations
/// and returns the pure refusal allocation baseline for the generous-pool check.
///
/// # Panics
///
/// Panics if refusal fails to trigger, allocates beyond baseline, or leaves memory reserved.
fn assert_tight_bytes_combine_refusal(
    tight_cap: usize,
    expected_est: usize,
    admission_spec: &TwoPassAdmissionSpec,
) -> usize {
    let tight_audit = Arc::new(PreAdmissionAuditPool::new(tight_cap));
    let tight_pool: Arc<dyn MemoryPool> = tight_audit.clone();
    let tight_owners = vec![
        make_600kib_bytes_owner(b'a', &tight_pool),
        make_600kib_bytes_owner(b'b', &tight_pool),
    ];
    let owners_reserved = tight_pool.reserved();
    let baseline_refusal_allocs =
        measure_bytes_pre_admission_refusal_baseline(tight_cap, owners_reserved, expected_est);

    let grows_before = tight_audit.grow_calls.load(AtomicOrdering::SeqCst);
    let peak_before = tight_audit.peak_reserved.load(AtomicOrdering::SeqCst);
    let (combine_res, refused_allocs) =
        crate::oracle::fused::test_support::count_thread_allocations(|| {
            combine_pass1_bytes_owners(tight_owners, admission_spec, &tight_pool, None)
        });
    let Err(err) = combine_res else {
        panic!("tight pool below 2 MiB slab requirement must reject before allocation");
    };
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted from slab-accurate pre-admission, got {err:?}"
    );
    assert_eq!(
        refused_allocs, baseline_refusal_allocs,
        "refused combine_pass1_bytes_owners must perform zero arena/key allocations \
         beyond the reservation refusal baseline (got {refused_allocs}, baseline {baseline_refusal_allocs})"
    );
    assert_audit_pool_refused_before_alloc(
        &tight_audit,
        expected_est,
        owners_reserved,
        grows_before,
        peak_before,
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "failed combine_pass1_bytes_owners must settle pool to 0"
    );
    baseline_refusal_allocs
}

/// Verifies `combine_pass1_bytes_owners` succeeds on a generous pool, accounts for both
/// 1 MiB slabs, observes real allocations above `baseline_refusal_allocs`, and settles to 0.
///
/// # Panics
///
/// Panics if combination fails, allocation count or reserved bytes are low, or memory leaks.
fn assert_generous_bytes_combine_success(
    admission_spec: &TwoPassAdmissionSpec,
    baseline_refusal_allocs: usize,
) {
    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let ok_owners = vec![
        make_600kib_bytes_owner(b'a', &ok_pool),
        make_600kib_bytes_owner(b'b', &ok_pool),
    ];
    let (ok_res, ok_allocs) = crate::oracle::fused::test_support::count_thread_allocations(|| {
        combine_pass1_bytes_owners(ok_owners, admission_spec, &ok_pool, None)
    });
    let Ok(admit_set) = ok_res else {
        panic!("generous pool must combine 2 x 600 KiB owners");
    };
    assert!(
        ok_allocs > baseline_refusal_allocs,
        "generous combine_pass1_bytes_owners must observe real arena/key allocations \
         above refusal baseline (got {ok_allocs}, baseline {baseline_refusal_allocs})"
    );
    assert_eq!(admit_set.admitted_key_count(), 2);
    assert!(
        ok_pool.reserved() >= 2 * STRING_ARENA_SLAB_BYTES,
        "admitted set reservation ({}) must account for both 1 MiB slabs (>= {})",
        ok_pool.reserved(),
        2 * STRING_ARENA_SLAB_BYTES
    );
    drop(admit_set);
    assert_eq!(
        ok_pool.reserved(),
        0,
        "dropping FlatBytesAdmitSet must settle pool to 0"
    );
}

/// Verifies that [`combine_pass1_bytes_owners`] pre-admits slab-accurate
/// arena bytes via [`StringArena::estimate_fresh_slab_bytes`] BEFORE
/// allocating `combined_arena` and reconciles against
/// `combined_arena.allocated_bytes()`: two `600 KiB` keys from separate
/// owners require two `1 MiB` slabs (`2 MiB`) rather than raw `1200 KiB`,
/// so a tight pool between `owners + 1200 KiB` and `owners + 2 MiB` refuses
/// cleanly with [`DataFusionError::ResourcesExhausted`] and settles to `0`.
#[test]
fn combine_pass1_bytes_owners_pre_admits_slab_accurate_arena_bytes_for_two_600kib_keys() {
    let admission_spec =
        default_two_pass_admission_spec(2, 5, 0, SecondaryScalarOrder::Asc { nulls_first: false });

    let raw_combined_payload = 2 * 600 * 1024;
    let per_owner_approx = 600 * 1024 + size_of::<Vec<u8>>() + size_of::<HashedStringKey>();
    let tight_cap = (2 * per_owner_approx) + raw_combined_payload + (256 * 1024);
    assert!(
        tight_cap < (2 * per_owner_approx) + (2 * STRING_ARENA_SLAB_BYTES),
        "tight pool cap ({tight_cap}) must sit below owners + 2 MiB slab requirement"
    );
    let expected_combined_est_bytes = (2 * size_of::<HashedStringKey>()).saturating_add(
        StringArena::estimate_fresh_slab_bytes(raw_combined_payload, 2, 600 * 1024, 0, 0),
    );
    assert!(
        expected_combined_est_bytes >= 2 * STRING_ARENA_SLAB_BYTES,
        "slab-accurate estimate ({expected_combined_est_bytes}) must cover at least two 1 MiB slabs"
    );

    let baseline_refusal_allocs =
        assert_tight_bytes_combine_refusal(tight_cap, expected_combined_est_bytes, &admission_spec);
    assert_generous_bytes_combine_success(&admission_spec, baseline_refusal_allocs);
}

/// Fixed-limit [`MemoryPool`] whose `try_grow` refusal returns an empty
/// `ResourcesExhausted` error with zero heap allocations, isolating caller
/// allocations under `count_thread_allocations`.
#[derive(Debug)]
struct ZeroAllocLimitPool {
    limit: usize,
    reserved: AtomicUsize,
}

impl ZeroAllocLimitPool {
    /// Creates a new zero-allocation limit pool capped at `limit` bytes.
    fn new(limit: usize) -> Self {
        Self {
            limit,
            reserved: AtomicUsize::new(0),
        }
    }
}

impl std::fmt::Display for ZeroAllocLimitPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ZeroAllocLimitPool(limit={})", self.limit)
    }
}

impl MemoryPool for ZeroAllocLimitPool {
    fn name(&self) -> &'static str {
        "ZeroAllocLimitPool"
    }

    fn grow(
        &self,
        _reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) {
        self.reserved.fetch_add(additional, AtomicOrdering::SeqCst);
    }

    fn shrink(
        &self,
        _reservation: &datafusion::execution::memory_pool::MemoryReservation,
        shrink: usize,
    ) {
        self.reserved.fetch_sub(shrink, AtomicOrdering::SeqCst);
    }

    fn try_grow(
        &self,
        _reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) -> DataFusionResult<()> {
        let mut cur = self.reserved.load(AtomicOrdering::SeqCst);
        loop {
            let Some(next) = cur.checked_add(additional) else {
                return Err(DataFusionError::ResourcesExhausted(String::new()));
            };
            if next > self.limit {
                return Err(DataFusionError::ResourcesExhausted(String::new()));
            }
            match self.reserved.compare_exchange_weak(
                cur,
                next,
                AtomicOrdering::SeqCst,
                AtomicOrdering::SeqCst,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => cur = actual,
            }
        }
    }

    fn reserved(&self) -> usize {
        self.reserved.load(AtomicOrdering::SeqCst)
    }
}

/// Measures the zero-allocation refusal baseline under a `tight_limit` [`ZeroAllocLimitPool`].
///
/// # Panics
///
/// Panics if the baseline refusal succeeds, performs heap allocations, or leaks memory.
fn measure_composite_refusal_baseline(tight_limit: usize) -> usize {
    let baseline_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(tight_limit));
    let mut baseline_res = FusedReservation::new("FusedTwoPassTopK::pass2", &baseline_pool);
    let (baseline_out, baseline_refusal_allocs) =
        crate::oracle::fused::test_support::count_thread_allocations(|| {
            baseline_res.sync(2 * STRING_ARENA_SLAB_BYTES)
        });
    assert!(matches!(
        baseline_out,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(baseline_refusal_allocs, 0);
    drop(baseline_res);
    assert_eq!(baseline_pool.reserved(), 0);
    baseline_refusal_allocs
}

/// Verifies direct composite insertion of two 600 KiB fields refuses before allocation.
///
/// # Panics
///
/// Panics if insertion succeeds, allocates beyond `baseline_allocs`, or leaves memory reserved.
fn assert_tight_composite_insert_refuses(
    cols: &[(usize, DataType)],
    vals: &[BorrowedKeyVal<'_>],
    tight_limit: usize,
    baseline_allocs: usize,
) {
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(tight_limit));
    let mut table = CompositeGroupTable::try_new(cols, &tight_pool).expect("new table");
    let hash = hash_composite_probe(vals, &table.hasher);
    let (insert_out, refused_allocs) =
        crate::oracle::fused::test_support::count_thread_allocations(|| {
            table.add_group_with_hash(vals, None, hash, 1)
        });
    assert!(
        matches!(insert_out, Err(DataFusionError::ResourcesExhausted(_))),
        "1.5 MiB pool must refuse composite insert of two 600 KiB fields, got {insert_out:?}"
    );
    assert_eq!(
        refused_allocs, baseline_allocs,
        "refused composite insert must perform zero arena/table allocations beyond \
         refusal baseline (got {refused_allocs}, baseline {baseline_allocs})"
    );
    assert_eq!(table.len(), 0);
    assert_eq!(table.allocated_bytes(), 0);
    drop(table);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Inserts two 600 KiB fields into a generous-pool source table and verifies two 1 MiB slabs.
///
/// # Panics
///
/// Panics if insertion fails, performs zero allocations, or under-charges slab bytes.
fn build_generous_composite_src_table(
    cols: &[(usize, DataType)],
    vals: &[BorrowedKeyVal<'_>],
    baseline_allocs: usize,
) -> (Arc<dyn MemoryPool>, CompositeGroupTable) {
    let src_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(8 * 1024 * 1024));
    let mut src_table = CompositeGroupTable::try_new(cols, &src_pool).expect("src table");
    let hash = hash_composite_probe(vals, &src_table.hasher);
    let (ok_insert, ok_insert_allocs) =
        crate::oracle::fused::test_support::count_thread_allocations(|| {
            src_table.add_group_with_hash(vals, None, hash, 7)
        });
    ok_insert.expect("generous pool must admit composite insert");
    assert!(
        ok_insert_allocs > baseline_allocs,
        "generous composite insert must perform real arena/table allocations \
         (got {ok_insert_allocs}, baseline {baseline_allocs})"
    );
    assert_eq!(src_table.len(), 1);
    assert!(
        src_pool.reserved() >= 2 * STRING_ARENA_SLAB_BYTES,
        "source composite table reservation ({}) must cover two 1 MiB slabs",
        src_pool.reserved()
    );
    (src_pool, src_table)
}

/// Verifies merging `src_table` into a 1.5 MiB destination refuses before allocation.
///
/// # Panics
///
/// Panics if merge succeeds, allocates beyond `baseline_allocs`, or leaves memory reserved.
fn assert_tight_composite_merge_refuses(
    cols: &[(usize, DataType)],
    src_table: &CompositeGroupTable,
    tight_limit: usize,
    baseline_allocs: usize,
) {
    let tight_dst_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(tight_limit));
    let mut dst_table = CompositeGroupTable::try_new(cols, &tight_dst_pool).expect("dst table");
    let (merge_out, refused_merge_allocs) =
        crate::oracle::fused::test_support::count_thread_allocations(|| {
            dst_table.merge_filtered_bounded(src_table, 0, 0, usize::MAX, None)
        });
    assert!(
        matches!(merge_out, Err(DataFusionError::ResourcesExhausted(_))),
        "1.5 MiB pool must refuse composite merge of two 600 KiB fields, got {merge_out:?}"
    );
    assert_eq!(
        refused_merge_allocs, baseline_allocs,
        "refused composite merge must perform zero arena/table allocations beyond \
         refusal baseline (got {refused_merge_allocs}, baseline {baseline_allocs})"
    );
    assert_eq!(dst_table.len(), 0);
    assert_eq!(dst_table.allocated_bytes(), 0);
    drop(dst_table);
    assert_eq!(tight_dst_pool.reserved(), 0);
}

/// Verifies merging `src_table` into a generous destination succeeds, accounts for slabs, and settles.
///
/// # Panics
///
/// Panics if merge fails, under-charges slab bytes, or leaks memory on drop.
fn assert_generous_composite_merge_succeeds(
    cols: &[(usize, DataType)],
    src_table: &CompositeGroupTable,
    baseline_allocs: usize,
) {
    let ok_dst_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(8 * 1024 * 1024));
    let mut dst_table = CompositeGroupTable::try_new(cols, &ok_dst_pool).expect("ok dst table");
    let (ok_merge, ok_merge_allocs) =
        crate::oracle::fused::test_support::count_thread_allocations(|| {
            dst_table.merge_filtered_bounded(src_table, 0, 0, usize::MAX, None)
        });
    assert!(ok_merge.expect("generous composite merge must succeed"));
    assert!(
        ok_merge_allocs > baseline_allocs,
        "generous composite merge must perform real arena/table allocations \
         (got {ok_merge_allocs}, baseline {baseline_allocs})"
    );
    assert_eq!(dst_table.len(), 1);
    assert!(ok_dst_pool.reserved() >= 2 * STRING_ARENA_SLAB_BYTES);
    drop(dst_table);
    assert_eq!(ok_dst_pool.reserved(), 0);
}

/// Verifies that [`CompositeGroupTable`] insertion (`add_group_with_hash`)
/// and merge (`merge_filtered_bounded`) preserve individual string field
/// lengths during pre-admission so two `600 KiB` string fields estimate two
/// `1 MiB` slabs (`>= 2 MiB`) rather than a single `1.2 MiB` allocation,
/// refusing under a `1.5 MiB` pool BEFORE allocating arena slabs or table
/// storage and settling the pool to `0`.
#[test]
fn composite_two_600kib_fields_refuse_before_allocation_under_1_5_mib_pool() {
    let field_a = vec![b'a'; 600 * 1024];
    let field_b = vec![b'b'; 600 * 1024];
    let vals = [
        BorrowedKeyVal::Bytes(&field_a),
        BorrowedKeyVal::Bytes(&field_b),
    ];
    let cols = [(0_usize, DataType::Utf8), (1_usize, DataType::Utf8)];
    let tight_limit = 1_536 * 1024; // 1.5 MiB: above 1.2 MiB sum, below 2 MiB slabs.

    let baseline_allocs = measure_composite_refusal_baseline(tight_limit);
    assert_tight_composite_insert_refuses(&cols, &vals, tight_limit, baseline_allocs);
    let (src_pool, src_table) = build_generous_composite_src_table(&cols, &vals, baseline_allocs);
    assert_tight_composite_merge_refuses(&cols, &src_table, tight_limit, baseline_allocs);
    assert_generous_composite_merge_succeeds(&cols, &src_table, baseline_allocs);
    drop(src_table);
    assert_eq!(src_pool.reserved(), 0);
}

/// Row tuple for the Q32 scalar-rider parity fixture.
type Q32HitsRow = (
    Option<i64>,
    Option<i32>,
    Option<i16>,
    Option<i16>,
    Option<f64>,
);

/// Returns the 6-column schema used by the Q32 scalar-rider parity fixture.
fn q32_hits_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("watch_id", DataType::Int64, true),
        Field::new("client_ip", DataType::Int32, true),
        Field::new("is_refresh", DataType::Int16, true),
        Field::new("resolution_width", DataType::Int16, true),
        Field::new("score", DataType::Float64, true),
    ]))
}

/// Writes one Q32 scalar-rider Vortex file into `fixture`.
///
/// # Panics
///
/// Panics if batch construction or Vortex file writing fails.
async fn write_q32_hits_file(
    fixture: &ParityFixture,
    tenant: DataTenantId,
    rel_path: &str,
    base_ts: i64,
    rows: &[Q32HitsRow],
) -> (String, usize) {
    let n = rows.len();
    let batch = RecordBatch::try_new(
        q32_hits_schema(),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from(
                    (0..n)
                        .map(|i| base_ts + i64::try_from(i).expect("row index"))
                        .collect::<Vec<_>>(),
                )
                .with_timezone("UTC"),
            ),
            Arc::new(Int64Array::from(
                rows.iter().map(|r| r.0).collect::<Vec<_>>(),
            )),
            Arc::new(Int32Array::from(
                rows.iter().map(|r| r.1).collect::<Vec<_>>(),
            )),
            Arc::new(Int16Array::from(
                rows.iter().map(|r| r.2).collect::<Vec<_>>(),
            )),
            Arc::new(Int16Array::from(
                rows.iter().map(|r| r.3).collect::<Vec<_>>(),
            )),
            Arc::new(Float64Array::from(
                rows.iter().map(|r| r.4).collect::<Vec<_>>(),
            )),
        ],
    )
    .expect("hits batch");
    fixture.write_vortex_batch(tenant, rel_path, &batch).await
}

/// Builds the two Q32 fixture row sets covering ties, NULLs, all-NULL riders, and singletons.
fn build_q32_hits_rows_pair() -> (Vec<Q32HitsRow>, Vec<Q32HitsRow>) {
    let mut rows_f1 = vec![
        (Some(10), Some(100), Some(1), Some(1920), Some(1.5)),
        (Some(10), Some(100), None, Some(1280), Some(-2.0)),
        (Some(20), Some(200), None, None, None),
        (Some(20), Some(200), None, None, None),
        (Some(30), Some(300), Some(0), Some(800), Some(10.0)),
        (Some(30), Some(300), Some(1), None, Some(20.0)),
        (None, Some(400), Some(1), Some(1024), Some(3.25)),
        (None, Some(400), Some(0), Some(2048), None),
        (Some(10), Some(101), Some(1), Some(640), Some(0.5)),
    ];
    for s in 1_000_i64..1_060 {
        rows_f1.push((
            Some(s),
            Some((s % 17) as i32),
            Some((s % 2) as i16),
            Some(1000 + (s % 50) as i16),
            Some(s as f64 * 0.1),
        ));
    }

    let mut rows_f2 = vec![
        (Some(10), Some(100), Some(1), Some(1600), Some(4.5)),
        (Some(10), Some(100), Some(0), None, Some(2.0)),
        (Some(20), Some(200), None, None, None),
        (Some(30), Some(300), Some(1), Some(1200), Some(5.0)),
        (Some(10), Some(101), Some(0), Some(800), Some(-1.5)),
        (Some(40), None, Some(1), Some(1440), Some(7.0)),
        (Some(40), None, Some(1), Some(1440), Some(9.0)),
    ];
    for s in 2_000_i64..2_060 {
        rows_f2.push((
            Some(s),
            Some((s % 19) as i32),
            Some((s % 2) as i16),
            Some(900 + (s % 40) as i16),
            Some(s as f64 * 0.2),
        ));
    }
    (rows_f1, rows_f2)
}

/// Runs one Q32 query against both baseline DataFusion and `FusedTwoPassTopKExec`
/// and verifies exact parity, 1-column Pass 1, and zero memory settlement.
///
/// # Panics
///
/// Panics if fusion declines, output differs, Pass 1 projects >1 column, or memory leaks.
async fn assert_q32_query_parity(ctx: &SessionContext, label: &str, sql: &str) {
    let baseline = plan_sql(ctx, sql).await;
    let fused = fuse_vortex_plans(Arc::clone(&baseline));
    let display = format!("{}", displayable(fused.as_ref()).indent(true));
    assert!(
        display.contains("FusedTwoPassTopKExec"),
        "{label} must fuse into FusedTwoPassTopKExec, got:\n{display}"
    );

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let task_ctx = make_pool_task_ctx(ctx, "q32_parity", &pool);
    let expected_batches = collect(baseline, Arc::clone(&task_ctx))
        .await
        .expect("baseline collect");
    let actual_batches = collect(Arc::clone(&fused), Arc::clone(&task_ctx))
        .await
        .expect("fused collect");
    assert_batches_pretty_eq(
        &actual_batches,
        &expected_batches,
        &format!("{label} exact row-by-row parity mismatch"),
    );

    let pass1_cols = plan_metric_sum(fused.as_ref(), TWO_PASS_PASS1_PROJECTED_COLS_METRIC);
    assert_eq!(
        pass1_cols, 1,
        "{label} must project exactly 1 column in Pass 1 (got {pass1_cols})"
    );
    drop(expected_batches);
    drop(actual_batches);
    drop(fused);
    assert_eq!(
        pool.reserved(),
        0,
        "{label} must settle pool.reserved() == 0 after drop"
    );
}

/// Verifies `CompositeGroupTable` pre-admits rider accumulator bytes and settles to 0 on OOM.
///
/// # Panics
///
/// Panics if tight pool fails to return `ResourcesExhausted` or leaves reserved bytes.
fn assert_q32_rider_table_oom_settlement() {
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
    let group_cols = [(0_usize, DataType::Int64), (1_usize, DataType::Int32)];
    let rider_kinds: Arc<[RiderKind]> = Arc::from([
        RiderKind::Sum {
            input_type: DataType::Int16,
            output_type: DataType::Int64,
        },
        RiderKind::Avg {
            input_type: DataType::Int16,
        },
    ]);
    let mut table = CompositeGroupTable::try_new_with_riders(&group_cols, rider_kinds, &tight_pool)
        .expect("new table with riders");
    let vals = [BorrowedKeyVal::Int64(1), BorrowedKeyVal::Int64(2)];
    let h = hash_composite_probe(&vals, &table.hasher);
    let res = table.add_group_with_hash(&vals, None, h, 1);
    assert!(
        matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
        "tiny 128B pool must refuse CompositeGroupTable rider growth, got {res:?}"
    );
    drop(table);
    assert_eq!(tight_pool.reserved(), 0);
}

/// End-to-end Vortex parity and resource-accounting test for Q32-shaped
/// two-pass grouped Top-K with ordinary scalar rider aggregates (`COUNT`,
/// `SUM`, `AVG`, `MIN`, `MAX`), verifying:
/// - `FusedTwoPassTopKExec` admission and `pass1_projected_columns == 1`
///   (rider columns are NEVER projected in Pass 1).
/// - Exact row-by-row parity against ordinary DataFusion execution with
///   ties, NULL rider values, all-NULL rider groups, `OFFSET`, arbitrary
///   `COUNT(*)` aggregate position, and outer projection omitting `COUNT(*)`.
/// - Zero memory leaks (`pool.reserved() == 0`) on completion and on
///   `CompositeGroupTable` rider OOM refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q32_scalar_riders_two_pass_exact_parity_and_resource_accounting() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let (rows_f1, rows_f2) = build_q32_hits_rows_pair();
    let f1 = write_q32_hits_file(
        &fixture,
        tenant,
        "tenant/q32_f1.vortex",
        1_700_000_000_000_000,
        &rows_f1,
    )
    .await;
    let f2 = write_q32_hits_file(
        &fixture,
        tenant,
        "tenant/q32_f2.vortex",
        1_700_000_001_000_000,
        &rows_f2,
    )
    .await;

    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
    MultiFileTable {
        schema: q32_hits_schema(),
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files: vec![f1, f2],
        max_partitions: Some(4),
    }
    .register(&ctx, "hits");

    let queries = [
        (
            "Q32 exact shape",
            "SELECT watch_id, client_ip, COUNT(*) AS c, SUM(is_refresh), AVG(resolution_width) \
             FROM hits GROUP BY watch_id, client_ip ORDER BY c DESC, watch_id ASC LIMIT 10",
        ),
        (
            "Q32 OFFSET + all 5 rider kinds + COUNT(*) last",
            "SELECT watch_id, client_ip, SUM(is_refresh) AS s_ref, COUNT(is_refresh) AS c_ref, \
                    AVG(resolution_width) AS avg_w, MIN(score) AS min_s, MAX(score) AS max_s, \
                    COUNT(*) AS c \
             FROM hits GROUP BY watch_id, client_ip ORDER BY c DESC, watch_id ASC LIMIT 5 OFFSET 2",
        ),
        (
            "Q32 COUNT(*) omitted from SELECT",
            "SELECT watch_id, client_ip, SUM(is_refresh), AVG(resolution_width) \
             FROM hits GROUP BY watch_id, client_ip ORDER BY COUNT(*) DESC, watch_id ASC LIMIT 6",
        ),
    ];

    for (label, sql) in queries {
        assert_q32_query_parity(&ctx, label, sql).await;
    }
    assert_q32_rider_table_oom_settlement();
}

/// Verifies L2-cache-sized Pass-1 primitive partition count scaling and boundary rounding.
///
/// # Panics
///
/// Panics if any partition-count boundary expectation fails.
fn assert_pass1_l2_partition_counts() {
    assert_eq!(pass1_prim_partition_count(16, Some(100_000_000)), 2048);
    assert_eq!(pass1_prim_partition_count(1, Some(100_000_000)), 2048);
    assert_eq!(pass1_prim_partition_count(1, Some(65_536)), 1);
    assert_eq!(pass1_prim_partition_count(1, Some(65_537)), 2);
    assert_eq!(pass1_prim_partition_count(16, Some(100_000)), 16);
    assert_eq!(pass1_prim_partition_count(1, Some(100)), 1);
    assert_eq!(pass1_prim_partition_count(16, None), 16);
}

/// Verifies [`ReusableU64DupSet`] handles sentinel keys (`0`, `u64::MAX`, `i64::MIN`, `i64::MAX`)
/// and resets cleanly across partitions.
///
/// # Panics
///
/// Panics if duplicate emission, singleton accounting, or reset behavior mismatches.
fn assert_reusable_u64_dup_set_sentinels() {
    let mut set = ReusableU64DupSet::new(64);
    let sentinels = [
        0_u64,
        u64::MAX,
        i64::MIN.cast_unsigned(),
        i64::MAX.cast_unsigned(),
        42_u64,
    ];
    set.reset_for_partition(16);
    let mut emitted = Vec::new();
    for &k in &sentinels {
        assert!(!set.insert_with_hash(k, &mix_u64));
    }
    // Second sight of 0 and u64::MAX emits each strictly once; third sight does not.
    for &k in &[0_u64, u64::MAX, 0_u64, u64::MAX] {
        if set.insert_with_hash(k, &mix_u64) {
            emitted.push(k);
        }
    }
    assert_eq!(emitted, vec![0_u64, u64::MAX]);
    assert_eq!(set.eliminated_singletons(), 3);

    // Reset for next partition: previously seen keys must start fresh.
    set.reset_for_partition(8);
    assert!(!set.insert_with_hash(0_u64, &mix_u64));
    assert!(!set.insert_with_hash(u64::MAX, &mix_u64));
    assert_eq!(set.eliminated_singletons(), 2);
}

/// Verifies [`Pass1TopKFloor`] deduplicates repeats and pre-admits exact Vec capacity.
///
/// # Panics
///
/// Panics if floor ordering, reservation sync, or zero settlement fails.
fn assert_pass1_topk_floor_dedup_and_reservation() {
    let floor_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let mut floor_res = FusedReservation::new("test_floor", &floor_pool);
    let mut asc_floor = Pass1TopKFloor::new(3, SecondaryScalarOrder::Asc { nulls_first: false });
    for &v in &[10_i64, -5, -5, -5, 0, 2, -100, 50] {
        if asc_floor.should_consider(v) {
            asc_floor
                .try_insert(v, &mut floor_res, 0)
                .expect("asc floor insert");
        }
    }
    assert_eq!(floor_res.reserved(), asc_floor.allocated_bytes());
    let asc_keys: Vec<i64> = asc_floor.into_iter().collect();
    assert_eq!(asc_keys, vec![-100, -5, 0]);
    drop(floor_res);

    let mut desc_res = FusedReservation::new("test_desc_floor", &floor_pool);
    let mut desc_floor = Pass1TopKFloor::new(3, SecondaryScalarOrder::Desc { nulls_first: false });
    for &v in &[10_i64, 50, 50, 50, 0, 2, 100, -5] {
        if desc_floor.should_consider(v) {
            desc_floor
                .try_insert(v, &mut desc_res, 0)
                .expect("desc floor insert");
        }
    }
    assert_eq!(desc_res.reserved(), desc_floor.allocated_bytes());
    let desc_keys: Vec<i64> = desc_floor.into_iter().collect();
    assert_eq!(desc_keys, vec![100, 50, 10]);
    drop(desc_res);
    assert_eq!(floor_pool.reserved(), 0);
}

/// Verifies L2-cache-sized Pass-1 primitive partition sizing, sentinel
/// handling (`0`, `u64::MAX`, `i64::MIN`, `i64::MAX`) in
/// [`ReusableU64DupSet`], and distinct top-`K` singleton floor behavior.
#[test]
fn pass1_bare_l2_partition_sizing_sentinels_and_floor() {
    assert_pass1_l2_partition_counts();
    assert_reusable_u64_dup_set_sentinels();
    assert_pass1_topk_floor_dedup_and_reservation();
}

/// Returns the 5-column schema for the high-cardinality 1:1 regression fixture.
fn high_card_hits_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("watch_id", DataType::Int64, false),
        Field::new("client_ip", DataType::Int32, false),
        Field::new("is_refresh", DataType::Int16, false),
        Field::new("resolution_width", DataType::Int16, false),
    ]))
}

/// Builds 100,000 rows containing 5 cross-file repeated keys, 5 boundary singletons
/// (`i64::MIN`, `-100`, `0`, `1`, `i64::MAX`), and 99,985 unique keys.
///
/// # Panics
///
/// Panics if row-count invariants fail.
fn build_high_card_1to1_columns(total_rows: usize) -> (Vec<i64>, Vec<i32>, Vec<i16>, Vec<i16>) {
    let mut watch_ids = Vec::with_capacity(total_rows);
    let mut client_ips = Vec::with_capacity(total_rows);
    let mut is_refresh = Vec::with_capacity(total_rows);
    let mut res_width = Vec::with_capacity(total_rows);

    let repeated_keys: [i64; 5] = [500_001, 500_002, 500_003, 500_004, 500_005];
    for (i, &k) in repeated_keys.iter().enumerate() {
        watch_ids.push(k);
        client_ips.push(100 + i32::try_from(i).expect("fits"));
        is_refresh.push(1);
        res_width.push(1920);
    }
    let boundary_singletons: [i64; 5] = [i64::MIN, -100, 0, 1, i64::MAX];
    for (i, &k) in boundary_singletons.iter().enumerate() {
        watch_ids.push(k);
        client_ips.push(200 + i32::try_from(i).expect("fits"));
        is_refresh.push(0);
        res_width.push(1280);
    }
    let mut next_unique = 10_i64;
    while watch_ids.len() < total_rows - repeated_keys.len() {
        if !repeated_keys.contains(&next_unique) {
            watch_ids.push(next_unique);
            client_ips.push((next_unique % 10_000) as i32);
            is_refresh.push((next_unique & 1) as i16);
            res_width.push(1024 + (next_unique % 512) as i16);
        }
        next_unique += 1;
    }
    for (i, &k) in repeated_keys.iter().enumerate() {
        watch_ids.push(k);
        client_ips.push(100 + i32::try_from(i).expect("fits"));
        is_refresh.push(2);
        res_width.push(1080);
    }
    assert_eq!(watch_ids.len(), total_rows);
    (watch_ids, client_ips, is_refresh, res_width)
}

/// Persists the 100,000-row high-cardinality 1:1 dataset across 4 equal Vortex files.
///
/// # Panics
///
/// Panics if batch creation or Vortex file writing fails.
async fn write_high_card_1to1_files(
    fixture: &ParityFixture,
    tenant: DataTenantId,
    schema: &SchemaRef,
) -> Vec<(String, usize)> {
    let total_rows = 100_000usize;
    let (watch_ids, client_ips, is_refresh, res_width) = build_high_card_1to1_columns(total_rows);
    let mut files = Vec::with_capacity(4);
    let chunk_size = total_rows / 4;
    for f_idx in 0..4 {
        let start = f_idx * chunk_size;
        let end = start + chunk_size;
        let base_ts =
            1_700_000_000_000_000_i64 + i64::try_from(f_idx).expect("fits") * 1_000_000_000;
        let rb = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from(
                        (0..chunk_size)
                            .map(|i| base_ts + i64::try_from(i).expect("fits"))
                            .collect::<Vec<_>>(),
                    )
                    .with_timezone("UTC"),
                ),
                Arc::new(Int64Array::from(watch_ids[start..end].to_vec())),
                Arc::new(Int32Array::from(client_ips[start..end].to_vec())),
                Arc::new(Int16Array::from(is_refresh[start..end].to_vec())),
                Arc::new(Int16Array::from(res_width[start..end].to_vec())),
            ],
        )
        .expect("batch");
        let file = fixture
            .write_vortex_batch(
                tenant,
                &format!("tenant/high_card_1to1_f{f_idx}.vortex"),
                &rb,
            )
            .await;
        files.push(file);
    }
    files
}

/// Runs the high-cardinality 1:1 query on baseline vs fused plans and verifies exact parity,
/// Pass-1 elimination metrics, bounded `< 4 MiB` peak memory, and 0 settlement.
///
/// # Panics
///
/// Panics if fusion declines, output differs, peak memory exceeds 4 MiB, or memory leaks.
async fn assert_high_card_1to1_parity_and_peak_memory(ctx: &SessionContext) {
    let sql = "SELECT watch_id, client_ip, COUNT(*) AS c, SUM(is_refresh) AS s_ref, \
               AVG(resolution_width) AS avg_w \
               FROM hits GROUP BY watch_id, client_ip \
               ORDER BY c DESC, watch_id ASC LIMIT 10";
    let baseline = plan_sql(ctx, sql).await;
    let fused = fuse_vortex_plans(Arc::clone(&baseline));
    let display = format!("{}", displayable(fused.as_ref()).indent(true));
    assert!(
        display.contains("FusedTwoPassTopKExec"),
        "high-cardinality 1:1 query must fuse into FusedTwoPassTopKExec, got:\n{display}"
    );

    let baseline_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let baseline_ctx = make_pool_task_ctx(ctx, "high_card_baseline", &baseline_pool);
    let expected_batches = collect(baseline, baseline_ctx)
        .await
        .expect("baseline collect");

    let audit_pool = Arc::new(PreAdmissionAuditPool::new(64 * 1024 * 1024));
    let fused_pool: Arc<dyn MemoryPool> = audit_pool.clone();
    let fused_ctx = make_pool_task_ctx(ctx, "high_card_fused", &fused_pool);
    let actual_batches = collect(Arc::clone(&fused), fused_ctx)
        .await
        .expect("fused collect");
    assert_batches_pretty_eq(
        &actual_batches,
        &expected_batches,
        "high-cardinality 1:1 fused output must match DataFusion SQL baseline exactly",
    );

    let admitted = plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC);
    let eliminated = plan_metric_sum(fused.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC);
    assert!(
        admitted <= 15,
        "bare Pass 1 must admit only the 5 repeated keys + top-10 floor (got {admitted})"
    );
    assert!(
        eliminated >= 99_980,
        "bare Pass 1 must eliminate nearly all 99,990 unique singletons (got {eliminated})"
    );
    let peak_reserved = audit_pool.peak_reserved.load(AtomicOrdering::SeqCst);
    assert!(
        peak_reserved < 4 * 1024 * 1024,
        "bare Pass 1 peak_reserved ({peak_reserved} B) exceeded bounded 4 MiB ceiling"
    );

    drop(expected_batches);
    drop(actual_batches);
    drop(fused);
    assert_eq!(
        fused_pool.reserved(),
        0,
        "fused pool.reserved() must settle to 0 after drop"
    );
}

/// High-cardinality 1:1 regression test: 100,000 rows where 99,990
/// `watch_id` keys are unique and 5 keys repeat 2x (total 100,000 rows).
///
/// Proves:
/// 1. Planner selects [`FusedTwoPassTopKExec`] with strict 1-column Pass 1.
/// 2. Exact row-by-row parity with ordinary DataFusion SQL (returning the
///    5 repeated keys with count=2 PLUS the 5 smallest singletons with
///    count=1 via the per-worker singleton floor, including `0` and
///    `i64::MIN` boundary keys).
/// 3. Bounded `peak_reserved` (no O(N) `FlatTagTable` + hash-vec + bitmap
///    blowup) and exact `pool.reserved() == 0` settlement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn high_cardinality_1_to_1_bare_pass1_parity_and_bounded_peak_memory() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = high_card_hits_schema();
    let files = write_high_card_1to1_files(&fixture, tenant, &schema).await;

    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
    MultiFileTable {
        schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(4),
    }
    .register(&ctx, "hits");

    assert_high_card_1to1_parity_and_peak_memory(&ctx).await;
}

/// Shared schema for Q18 computed timestamp + functional dependence parity tests.
fn q18_test_schema(ts_i64: bool) -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("user_id", DataType::Int64, true),
        Field::new("ip", DataType::Int32, true),
        Field::new(
            "event_time",
            if ts_i64 { DataType::Int64 } else { DataType::Int32 },
            true,
        ),
        Field::new("url", DataType::Utf8, true),
        Field::new("phrase", DataType::Utf8, true),
    ]))
}

/// Persists 2 Vortex files totaling 20,000 rows covering duplicate/tied/singleton
/// `user_id` keys, negative & positive `event_time` values, empty strings, NULLs,
/// and per-file mixed dictionaries.
async fn write_q18_test_files(
    fixture: &ParityFixture,
    tenant: DataTenantId,
    schema: &SchemaRef,
    ts_i64: bool,
) -> Vec<(String, usize)> {
    let mut files = Vec::with_capacity(2);
    for f_idx in 0..2_usize {
        let rows_per_file = 10_000_usize;
        let mut ts = Vec::with_capacity(rows_per_file);
        let mut user_id: Vec<Option<i64>> = Vec::with_capacity(rows_per_file);
        let mut ip: Vec<Option<i32>> = Vec::with_capacity(rows_per_file);
        let mut ev_i32: Vec<Option<i32>> = Vec::with_capacity(rows_per_file);
        let mut url: Vec<Option<String>> = Vec::with_capacity(rows_per_file);
        let mut phrase: Vec<Option<String>> = Vec::with_capacity(rows_per_file);
        for i in 0..rows_per_file {
            let gid = i64::try_from(f_idx * rows_per_file + i).expect("gid fits i64");
            ts.push(1_700_000_000_000_000_i64 + gid);
            if i < 96 {
                // 12 groups (8 rows each per file -> 16 total); pairs tie on COUNT(*)
                // with strictly distinct user_id so ORDER BY c DESC, user_id ASC is unique.
                let grp = i32::try_from(i / 8).expect("grp fits i32");
                let keep = (i % 8) < usize::try_from(8 - (grp / 2)).expect("fits");
                let key_id = if keep { grp } else { 100 + i32::try_from(i).expect("fits") };
                user_id.push(Some(10_i64 + i64::from(key_id)));
                ip.push(Some(100 + key_id));
                ev_i32.push(Some(if key_id % 2 == 0 { 1_700_000_040 } else { -125 }));
                url.push(Some(format!("https://u.test/{key_id}")));
                phrase.push(if key_id == 0 {
                    Some(String::new())
                } else {
                    Some(format!("hot_{}", key_id % 5))
                });
            } else if i < 100 {
                user_id.push(None);
                ip.push(None);
                ev_i32.push(None);
                url.push(None);
                phrase.push(None);
            } else {
                user_id.push(Some(1_000_000_i64 + gid));
                ip.push(Some(i32::try_from(gid % 50).expect("mod fits i32") - 25));
                ev_i32.push(Some(
                    1_700_000_000 + i32::try_from(gid % 600).expect("mod fits i32"),
                ));
                url.push(Some(format!("https://uniq.test/{f_idx}/{}", gid % 128)));
                phrase.push(Some(format!("uniq_f{f_idx}_{}", gid % 128)));
            }
        }
        let ev_col: ArrayRef = if ts_i64 {
            Arc::new(Int64Array::from(
                ev_i32.into_iter().map(|o| o.map(i64::from)).collect::<Vec<_>>(),
            ))
        } else {
            Arc::new(Int32Array::from(ev_i32))
        };
        let rb = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
                Arc::new(Int64Array::from(user_id)),
                Arc::new(Int32Array::from(ip)),
                ev_col,
                Arc::new(StringArray::from(url)),
                Arc::new(StringArray::from(phrase)),
            ],
        )
        .expect("q18 batch");
        files.push(
            fixture
                .write_vortex_batch(tenant, &format!("tenant/q18_f{f_idx}.vortex"), &rb)
                .await,
        );
    }
    files
}

/// Runs one SQL query on baseline vs fused plan (optionally transforming baseline
/// stats before fusion) and asserts exact parity plus 0 leak.
async fn assert_two_pass_sql_parity_with_stats(
    ctx: &SessionContext,
    sql: &str,
    stats_fn: impl FnOnce(Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan>,
    expect_two_pass: bool,
    expect_outer_proj: bool,
) -> Arc<dyn ExecutionPlan> {
    let baseline = plan_sql(ctx, sql).await;
    let base_display = format!("{}", displayable(baseline.as_ref()).indent(true));
    let fused = fuse_vortex_plans(stats_fn(Arc::clone(&baseline)));
    let display = format!("{}", displayable(fused.as_ref()).indent(true));
    assert_eq!(
        display.contains("FusedTwoPassTopKExec"),
        expect_two_pass,
        "unexpected two-pass admission for `{sql}`:\nbaseline:\n{base_display}\nfused:\n{display}"
    );
    if expect_outer_proj {
        assert!(
            display.starts_with("ProjectionExec:"),
            "expected outer ProjectionExec for functional dependence:\n{display}"
        );
    }
    let b_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let f_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let expected = collect(baseline, make_pool_task_ctx(ctx, "q18_base", &b_pool))
        .await
        .expect("baseline");
    let actual = collect(Arc::clone(&fused), make_pool_task_ctx(ctx, "q18_fused", &f_pool))
        .await
        .expect("fused");
    assert_batches_pretty_eq(&actual, &expected, sql);
    drop((expected, actual));
    assert_eq!(f_pool.reserved(), 0, "pool leak on `{sql}`");
    fused
}

/// Runs one SQL query on baseline vs fused plan and asserts exact parity plus 0 leak.
async fn assert_two_pass_sql_parity(
    ctx: &SessionContext,
    sql: &str,
    expect_two_pass: bool,
    expect_outer_proj: bool,
) -> Arc<dyn ExecutionPlan> {
    assert_two_pass_sql_parity_with_stats(ctx, sql, |p| p, expect_two_pass, expect_outer_proj)
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q18_computed_timestamp_two_pass_parity_ties_and_empty_strings() {
    let _diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = q18_test_schema(false);
    let files = write_q18_test_files(&fixture, tenant, &schema, false).await;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
    MultiFileTable {
        schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(4),
    }
    .register(&ctx, "hits");

    let q18_extract = "SELECT user_id, extract(minute FROM to_timestamp_seconds(event_time)) AS m, \
         phrase, COUNT(*) AS c FROM hits GROUP BY user_id, m, phrase \
         ORDER BY c DESC, user_id ASC LIMIT 10 OFFSET 2";
    // Unknown NDV declines two-pass and routes to single-pass FixedPlusStr.
    let q18_declined = assert_two_pass_sql_parity(&ctx, q18_extract, false, false).await;
    let declined_display = format!("{}", displayable(q18_declined.as_ref()).indent(true));
    assert!(
        declined_display.contains("VortexAggregateExec")
            && declined_display.contains("layout=FixedPlusStr"),
        "declined Q18 must route to single-pass FixedPlusStr:\n{declined_display}"
    );

    // High-elimination NDV admits computed timestamp two-pass with exact parity.
    let f1 = assert_two_pass_sql_parity_with_stats(
        &ctx,
        q18_extract,
        |p| attach_q18_test_scan_stats(p, Some(19_800), true),
        true,
        false,
    )
    .await;
    assert!(plan_metric_sum(f1.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC) > 10_000);

    let q18_trunc = "SELECT user_id, date_trunc('minute', to_timestamp_seconds(event_time)) AS dt, \
         phrase, COUNT(*) AS c FROM hits GROUP BY user_id, dt, phrase \
         ORDER BY c DESC, user_id ASC LIMIT 10";
    let _ = assert_two_pass_sql_parity_with_stats(
        &ctx,
        q18_trunc,
        |p| attach_q18_test_scan_stats(p, Some(19_800), true),
        true,
        false,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q18_unbounded_int64_timestamp_declines_two_pass_safely() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = q18_test_schema(true);
    let files = write_q18_test_files(&fixture, tenant, &schema, true).await;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(2));
    MultiFileTable {
        schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(2),
    }
    .register(&ctx, "hits");
    let sql = "SELECT user_id, extract(minute FROM to_timestamp_seconds(event_time)) AS m, \
               phrase, COUNT(*) AS c FROM hits GROUP BY user_id, m, phrase \
               ORDER BY c DESC, user_id ASC LIMIT 10";
    let _ = assert_two_pass_sql_parity_with_stats(
        &ctx,
        sql,
        |p| attach_q18_test_scan_stats(p, Some(19_800), false),
        false,
        false,
    )
    .await;
}

/// Builds a 2-file, 20,000-row ClickBench-typed `hits` fixture (`UserID: Int64`,
/// `EventTime: Int64`, `SearchPhrase: Utf8`) with strictly distinct counts across
/// the top 12 composite groups so `ORDER BY COUNT(*) DESC LIMIT 10` is deterministic.
async fn build_clickbench_q18_ctx(
    fixture: &ParityFixture,
    tenant: DataTenantId,
) -> (SessionContext, Arc<dyn MemoryPool>) {
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("UserID", DataType::Int64, true),
        Field::new("EventTime", DataType::Int64, true),
        Field::new("SearchPhrase", DataType::Utf8, true),
    ]));
    let mut files = Vec::with_capacity(2);
    for f_idx in 0..2_usize {
        let rows_per_file = 10_000_usize;
        let mut ts = Vec::with_capacity(rows_per_file);
        let mut user_id: Vec<Option<i64>> = Vec::with_capacity(rows_per_file);
        let mut ev: Vec<Option<i64>> = Vec::with_capacity(rows_per_file);
        let mut phrase: Vec<Option<String>> = Vec::with_capacity(rows_per_file);
        for i in 0..rows_per_file {
            let gid = i64::try_from(f_idx * rows_per_file + i).expect("gid");
            ts.push(1_700_000_000_000_000_i64 + gid);
            let slot = i % 20;
            if i < 240 && slot < 12 && (i / 20) < (12 - slot) {
                let grp = i64::try_from(slot).expect("grp");
                user_id.push(Some(10 + grp));
                ev.push(Some(1_372_636_800 + (grp % 10) * 60));
                phrase.push(Some(if grp == 0 {
                    String::new()
                } else {
                    format!("hot_{}", grp % 5)
                }));
            } else if i == 240 {
                user_id.push(None);
                ev.push(None);
                phrase.push(None);
            } else {
                user_id.push(Some(1_000_000 + gid));
                ev.push(Some(1_372_636_800 + (gid % 600)));
                phrase.push(Some(format!("uniq_f{f_idx}_{}", gid % 128)));
            }
        }
        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
                Arc::new(Int64Array::from(user_id)),
                Arc::new(Int64Array::from(ev)),
                Arc::new(StringArray::from(phrase)),
            ],
        )
        .expect("batch");
        files.push(
            fixture
                .write_vortex_batch(tenant, &format!("tenant/cb_q18_f{f_idx}.vortex"), &rb)
                .await,
        );
    }
    let ctx = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::new(4).session_config(),
    );
    MultiFileTable {
        schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(4),
    }
    .register(&ctx, "hits");
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    (ctx, pool)
}

/// Attaches scan-level statistics to `DataSourceExec(FileScanConfig)` nodes.
fn attach_scan_stats_with_cols(
    plan: Arc<dyn ExecutionPlan>,
    stats: datafusion::common::stats::Statistics,
) -> Arc<dyn ExecutionPlan> {
    use datafusion::common::tree_node::{Transformed, TreeNode as _};
    use datafusion::datasource::memory::DataSourceExec;

    plan.transform_up(|node| {
        let Some(dse) = node.downcast_ref::<DataSourceExec>() else {
            return Ok(Transformed::no(node));
        };
        let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>() else {
            return Ok(Transformed::no(node));
        };
        let next = FileScanConfigBuilder::from(fsc.clone())
            .with_statistics(stats.clone())
            .build();
        Ok(Transformed::yes(Arc::new(DataSourceExec::new(Arc::new(
            next,
        )))))
    })
    .expect("transform")
    .data
}

/// Attaches scan-level statistics for `q18_test_schema` (`user_id` at col 1,
/// `event_time` at col 3).
fn attach_q18_test_scan_stats(
    plan: Arc<dyn ExecutionPlan>,
    user_ndv: Option<usize>,
    include_event_bounds: bool,
) -> Arc<dyn ExecutionPlan> {
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
    use datafusion::scalar::ScalarValue;

    let ev_stats = if include_event_bounds {
        ColumnStatistics {
            null_count: Precision::Exact(8),
            min_value: Precision::Exact(ScalarValue::Int32(Some(-125))),
            max_value: Precision::Exact(ScalarValue::Int32(Some(1_700_000_600))),
            ..ColumnStatistics::new_unknown()
        }
    } else {
        ColumnStatistics::new_unknown()
    };
    let stats = Statistics {
        num_rows: Precision::Exact(20_000),
        total_byte_size: Precision::Absent,
        column_statistics: vec![
            ColumnStatistics::new_unknown(),
            ColumnStatistics {
                null_count: Precision::Exact(8),
                distinct_count: user_ndv.map_or(Precision::Absent, Precision::Exact),
                ..ColumnStatistics::new_unknown()
            },
            ColumnStatistics::new_unknown(),
            ev_stats,
            ColumnStatistics::new_unknown(),
            ColumnStatistics::new_unknown(),
        ],
    };
    attach_scan_stats_with_cols(plan, stats)
}

/// Attaches scan-level exact statistics on `DataSourceExec(FileScanConfig)`
/// matching `OracleTableProvider::persisted_input` for ClickBench `hits`.
fn attach_clickbench_q18_scan_stats(
    plan: Arc<dyn ExecutionPlan>,
    user_ndv: Option<usize>,
) -> Arc<dyn ExecutionPlan> {
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
    use datafusion::scalar::ScalarValue;

    let stats = Statistics {
        num_rows: Precision::Exact(20_000),
        total_byte_size: Precision::Absent,
        column_statistics: vec![
            ColumnStatistics::new_unknown(),
            ColumnStatistics {
                null_count: Precision::Exact(2),
                distinct_count: user_ndv.map_or(Precision::Absent, Precision::Exact),
                min_value: Precision::Exact(ScalarValue::Int64(Some(10))),
                max_value: Precision::Exact(ScalarValue::Int64(Some(1_020_000))),
                ..ColumnStatistics::new_unknown()
            },
            ColumnStatistics {
                null_count: Precision::Exact(2),
                min_value: Precision::Exact(ScalarValue::Int64(Some(1_372_636_800))),
                max_value: Precision::Exact(ScalarValue::Int64(Some(1_372_637_400))),
                ..ColumnStatistics::new_unknown()
            },
            ColumnStatistics::new_unknown(),
        ],
    };
    attach_scan_stats_with_cols(plan, stats)
}

/// Verifies ClickBench Q18 admission routing and SQL parity for `user_ndv`.
async fn assert_clickbench_q18_route(
    ctx: &SessionContext,
    pool: &Arc<dyn MemoryPool>,
    sql: &str,
    user_ndv: Option<usize>,
    expect_two_pass: bool,
) {
    let baseline = plan_sql(ctx, sql).await;
    let fused = fuse_vortex_plans(attach_clickbench_q18_scan_stats(
        Arc::clone(&baseline),
        user_ndv,
    ));
    let display = format!("{}", displayable(fused.as_ref()).indent(true));
    if expect_two_pass {
        assert!(
            display.contains("FusedTwoPassTopKExec"),
            "high-elimination NDV Q18 must fuse into FusedTwoPassTopKExec:\n{display}"
        );
    } else {
        assert!(
            !display.contains("FusedTwoPassTopKExec")
                && display.contains("VortexAggregateExec")
                && display.contains("layout=FixedPlusStr"),
            "unknown/low-elimination NDV Q18 must route to single-pass FixedPlusStr:\n{display}"
        );
    }
    let expected = collect(baseline, make_pool_task_ctx(ctx, "cb_q18_base", pool))
        .await
        .expect("baseline");
    let actual = collect(
        Arc::clone(&fused),
        make_pool_task_ctx(ctx, "cb_q18_fused", pool),
    )
    .await
    .expect("fused");
    assert_batches_pretty_eq(&actual, &expected, sql);
    if expect_two_pass {
        assert!(plan_metric_sum(fused.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC) > 10_000);
        assert!(plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC) <= 32);
    }
    drop((expected, actual, fused));
    assert_eq!(pool.reserved(), 0, "ClickBench Q18 must release all pool memory");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clickbench_q18_scan_stats_admits_two_pass_with_exact_parity() {
    let _diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let (ctx, pool) = build_clickbench_q18_ctx(&fixture, tenant).await;

    let sql = r#"SELECT "UserID", extract(minute FROM to_timestamp_seconds("EventTime")) AS m, "SearchPhrase", COUNT(*) FROM hits GROUP BY "UserID", m, "SearchPhrase" ORDER BY COUNT(*) DESC LIMIT 10"#;
    // Unknown NDV -> declines to single-pass FixedPlusStr.
    assert_clickbench_q18_route(&ctx, &pool, sql, None, false).await;
    // Low-elimination NDV (~17.5% NDV mirroring Q18) -> declines to FixedPlusStr.
    assert_clickbench_q18_route(&ctx, &pool, sql, Some(3_500), false).await;
    // High-elimination NDV (~98.8% singletons) -> admits two-pass with exact parity.
    assert_clickbench_q18_route(&ctx, &pool, sql, Some(19_750), true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn functional_dependence_trims_safe_expr_and_rejects_overflow_risk() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = q18_test_schema(false);
    let files = write_q18_test_files(&fixture, tenant, &schema, false).await;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(2));
    MultiFileTable {
        schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(2),
    }
    .register(&ctx, "hits");

    // Widened arithmetic CAST(ip AS BIGINT) - 1 over Int32 is statically overflow-safe;
    // with 2 varlen cols (url, phrase), two-pass fuses with group_cols trimmed from 4 -> 3.
    let sql_safe = "SELECT ip, CAST(ip AS BIGINT) - 1 AS ip_prev, url, phrase, COUNT(*) AS c \
                    FROM hits GROUP BY ip, ip_prev, url, phrase \
                    ORDER BY c DESC, ip ASC LIMIT 10";
    let fused_safe = assert_two_pass_sql_parity(&ctx, sql_safe, true, true).await;
    let display_safe = format!("{}", displayable(fused_safe.as_ref()).indent(true));
    assert!(
        display_safe.contains("group_cols=3"),
        "expected 4->3 trimmed group_cols:\n{display_safe}"
    );

    // Narrowing cast has potential overflow risk and must NOT defer onto post-Top-K ProjectionExec.
    let sql_risky = "SELECT ip, CAST(CAST(ip AS BIGINT) AS SMALLINT) AS ip_prev, url, phrase, \
                     COUNT(*) AS c FROM hits GROUP BY ip, ip_prev, url, phrase \
                     ORDER BY c DESC, ip ASC LIMIT 10";
    let _ = assert_two_pass_sql_parity(&ctx, sql_risky, false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q18_two_pass_cancellation_releases_all_memory() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = q18_test_schema(false);
    let files = write_q18_test_files(&fixture, tenant, &schema, false).await;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(2));
    MultiFileTable {
        schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(2),
    }
    .register(&ctx, "hits");

    let sql = "SELECT user_id, extract(minute FROM to_timestamp_seconds(event_time)) AS m, \
               phrase, COUNT(*) AS c FROM hits GROUP BY user_id, m, phrase \
               ORDER BY c DESC, user_id ASC LIMIT 10";
    let fused = fuse_vortex_plans(attach_q18_test_scan_stats(
        plan_sql(&ctx, sql).await,
        Some(19_800),
        true,
    ));
    assert!(
        displayable(fused.as_ref())
            .indent(true)
            .to_string()
            .contains("FusedTwoPassTopKExec"),
        "high-NDV Q18 cancellation test must plan through FusedTwoPassTopKExec"
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    grant.cancellation.cancel();
    bind_plan_attempt_context(
        fused.as_ref(),
        Some(grant.cancellation.clone()),
        Some(Arc::clone(&pool)),
    );
    let task_ctx = bind_test_session(
        SessionConfig::new().with_target_partitions(2),
        Arc::clone(&pool),
        grant,
    );
    let res = collect(fused, task_ctx).await;
    assert!(res.is_err(), "cancelled Q18 two-pass query must error");
    assert_eq!(pool.reserved(), 0);
}
