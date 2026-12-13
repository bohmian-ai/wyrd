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

/// Verifies that [`collect_parallel_morsel_workers`] pre-admits
/// [`MorselScheduler`] scheduling vectors plus seed storage via
/// [`MorselScheduler::try_new_reserved`], refuses a tight pool cleanly
/// BEFORE starting any worker with `0` settlement, retains the scheduler
/// reservation while workers execute, and settles to `0` after completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn morsel_scheduler_pre_admission_rejects_tight_pool_before_worker_startup() {
    use datafusion::datasource::listing::PartitionedFile;

    let schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
    let vx_source = Arc::new(VortexSource::new(
        Arc::clone(&schema).into(),
        vortex::session::VortexSession::empty(),
    ));
    let many_files: Vec<PartitionedFile> = (0..128_usize)
        .map(|i| PartitionedFile::new(format!("tenant/sched_oom_{i:03}.vortex"), 16 * 1024))
        .collect();
    let fsc = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
        datafusion::datasource::object_store::ObjectStoreUrl::parse("memory://sched-oom/")
            .expect("url"),
        vx_source as Arc<dyn FileSource>,
    )
    .with_file_group(datafusion::datasource::physical_plan::FileGroup::new(
        many_files,
    ))
    .build();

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

    // Adequate pool retains scheduler reservation while workers execute and
    // settles to 0 once workers complete.
    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let observed_live_reserved = Arc::new(AtomicUsize::new(0));
    let (_parts, results) = collect_parallel_morsel_workers::<(), _, _, _>(
        &fsc,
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

/// Verifies that [`combine_pass1_bytes_owners`] pre-admits slab-accurate
/// arena bytes via [`StringArena::estimate_fresh_slab_bytes`] BEFORE
/// allocating `combined_arena` and reconciles against
/// `combined_arena.allocated_bytes()`: two `600 KiB` keys from separate
/// owners require two `1 MiB` slabs (`2 MiB`) rather than raw `1200 KiB`,
/// so a tight pool between `owners + 1200 KiB` and `owners + 2 MiB` refuses
/// cleanly with [`DataFusionError::ResourcesExhausted`] and settles to `0`.
#[test]
fn combine_pass1_bytes_owners_pre_admits_slab_accurate_arena_bytes_for_two_600kib_keys() {
    use datafusion::common::hash_utils::LocalByteHasher;

    use crate::oracle::fused::admission::{
        DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind, ScalarKeyMembership,
        TwoPassEligibilityInput,
    };
    use crate::oracle::fused::spec::AggregateOutputMode;

    let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
        output_mode: AggregateOutputMode::Single,
        domain_coverage: DomainCoverage::Complete,
        total_selected_files: 2,
        total_selected_partitions: 2,
        scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
        primary_order: PrimaryOrderKind::CountStarDesc,
        secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
        having_clause: HavingClause::Absent,
        expression_fallibility: ExpressionFallibility::Infallible,
        limit: 5,
        offset: 0,
    })
    .expect("admission spec");

    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let make_owner = |fill: u8, pool: &Arc<dyn MemoryPool>| -> Pass1BytesOwnerOut {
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
    };

    // Raw payload of both keys is 1,200 KiB, while `StringArena` allocates
    // two 1 MiB slabs (>= 2 MiB). Size the tight pool strictly above
    // `owners + 1,200 KiB` (+256 KiB headroom) and strictly below
    // `owners + 2 MiB` so raw-payload accounting would have let the
    // allocation proceed over budget while slab-accurate pre-admission
    // rejects BEFORE allocating `combined_arena` or reaching
    // `FlatBytesAdmitSet::try_from_owned_keys`.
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

    let tight_audit = Arc::new(PreAdmissionAuditPool::new(tight_cap));
    let tight_pool: Arc<dyn MemoryPool> = tight_audit.clone();
    let tight_owners = vec![make_owner(b'a', &tight_pool), make_owner(b'b', &tight_pool)];
    let owners_reserved = tight_pool.reserved();

    // Baseline allocation count of a pure pre-admission refusal under the
    // exact same pool capacity and live owner reservation (creating one
    // reservation + failing `sync_exact` with zero arena/key allocations).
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

    let grows_before = tight_audit.grow_calls.load(AtomicOrdering::SeqCst);
    let peak_before = tight_audit.peak_reserved.load(AtomicOrdering::SeqCst);
    let (combine_res, refused_allocs) =
        crate::oracle::fused::test_support::count_thread_allocations(|| {
            combine_pass1_bytes_owners(tight_owners, &admission_spec, &tight_pool, None)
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
    assert_eq!(
        tight_audit.failed_try_grows.load(AtomicOrdering::SeqCst),
        1,
        "expected exactly one failed try_grow during combine_pass1_bytes_owners"
    );
    assert_eq!(
        tight_audit
            .first_failed_existing
            .load(AtomicOrdering::SeqCst),
        0,
        "refused try_grow must originate from combine_pass1_bytes_owners pre-admission \
         (0 bytes already reserved), not downstream FlatBytesAdmitSet::try_from_owned_keys"
    );
    assert_eq!(
        tight_audit
            .first_failed_additional
            .load(AtomicOrdering::SeqCst),
        expected_combined_est_bytes,
        "refused try_grow must request exact slab-accurate combined bytes, not raw payload"
    );
    assert_eq!(
        tight_audit
            .first_failed_pool_reserved
            .load(AtomicOrdering::SeqCst),
        owners_reserved,
        "owners must still be live when pre-admission refuses (before drop(owners) / admit-set handoff)"
    );
    assert_eq!(
        tight_audit.grow_calls.load(AtomicOrdering::SeqCst),
        grows_before,
        "refused combine_pass1_bytes_owners must not succeed on any intermediate pool growth"
    );
    assert_eq!(
        tight_audit.peak_reserved.load(AtomicOrdering::SeqCst),
        peak_before,
        "refused combine_pass1_bytes_owners must not raise peak reserved above initial owners"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "failed combine_pass1_bytes_owners must settle pool to 0"
    );

    // Generous pool succeeds, performs real arena/key allocations above the
    // refusal baseline (proving allocation-count non-vacuity), accounts for
    // the full two 1 MiB slabs in the resulting `FlatBytesAdmitSet`, and
    // settles to 0 on drop.
    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let ok_owners = vec![make_owner(b'a', &ok_pool), make_owner(b'b', &ok_pool)];
    let (ok_res, ok_allocs) = crate::oracle::fused::test_support::count_thread_allocations(|| {
        combine_pass1_bytes_owners(ok_owners, &admission_spec, &ok_pool, None)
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

/// Verifies that [`CompositeGroupTable`] insertion (`add_group_with_hash`)
/// and merge (`merge_filtered_bounded`) preserve individual string field
/// lengths during pre-admission so two `600 KiB` string fields estimate two
/// `1 MiB` slabs (`>= 2 MiB`) rather than a single `1.2 MiB` allocation,
/// refusing under a `1.5 MiB` pool BEFORE allocating arena slabs or table
/// storage and settling the pool to `0`.
#[test]
fn composite_two_600kib_fields_refuse_before_allocation_under_1_5_mib_pool() {
    /// Fixed-limit memory pool whose `try_grow` refusal returns an empty
    /// `ResourcesExhausted` error with zero heap allocations, isolating
    /// caller allocations under `count_thread_allocations`.
    #[derive(Debug)]
    struct ZeroAllocLimitPool {
        limit: usize,
        reserved: AtomicUsize,
    }

    impl ZeroAllocLimitPool {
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

    let field_a = vec![b'a'; 600 * 1024];
    let field_b = vec![b'b'; 600 * 1024];
    let vals = [
        BorrowedKeyVal::Bytes(&field_a),
        BorrowedKeyVal::Bytes(&field_b),
    ];
    let cols = [(0_usize, DataType::Utf8), (1_usize, DataType::Utf8)];
    let tight_limit = 1_536 * 1024; // 1.5 MiB: above 1.2 MiB sum, below 2 MiB slabs.

    // Measure pure reservation refusal baseline under the same 1.5 MiB pool.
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

    // 1. Direct composite insertion under 1.5 MiB pool must refuse BEFORE
    // allocating any arena slab or hash table storage.
    {
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(tight_limit));
        let mut table = CompositeGroupTable::try_new(&cols, &tight_pool).expect("new table");
        let hash = hash_composite_probe(&vals, &table.hasher);
        let (insert_out, refused_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                table.add_group_with_hash(&vals, None, hash, 1)
            });
        assert!(
            matches!(insert_out, Err(DataFusionError::ResourcesExhausted(_))),
            "1.5 MiB pool must refuse composite insert of two 600 KiB fields, got {insert_out:?}"
        );
        assert_eq!(
            refused_allocs, baseline_refusal_allocs,
            "refused composite insert must perform zero arena/table allocations beyond \
             refusal baseline (got {refused_allocs}, baseline {baseline_refusal_allocs})"
        );
        assert_eq!(table.len(), 0);
        assert_eq!(table.allocated_bytes(), 0);
        drop(table);
        assert_eq!(tight_pool.reserved(), 0);
    }

    // 2. Generous pool succeeds on composite insert, allocates both 1 MiB
    // slabs (> refusal baseline), and serves as the source shard for merge.
    let src_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(8 * 1024 * 1024));
    let mut src_table = CompositeGroupTable::try_new(&cols, &src_pool).expect("src table");
    let hash = hash_composite_probe(&vals, &src_table.hasher);
    let (ok_insert, ok_insert_allocs) =
        crate::oracle::fused::test_support::count_thread_allocations(|| {
            src_table.add_group_with_hash(&vals, None, hash, 7)
        });
    ok_insert.expect("generous pool must admit composite insert");
    assert!(
        ok_insert_allocs > baseline_refusal_allocs,
        "generous composite insert must perform real arena/table allocations \
         (got {ok_insert_allocs}, baseline {baseline_refusal_allocs})"
    );
    assert_eq!(src_table.len(), 1);
    assert!(
        src_pool.reserved() >= 2 * STRING_ARENA_SLAB_BYTES,
        "source composite table reservation ({}) must cover two 1 MiB slabs",
        src_pool.reserved()
    );

    // 3. Composite merge into a 1.5 MiB destination pool must refuse BEFORE
    // allocating any destination arena slab or hash table storage.
    {
        let tight_dst_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(tight_limit));
        let mut dst_table =
            CompositeGroupTable::try_new(&cols, &tight_dst_pool).expect("dst table");
        let (merge_out, refused_merge_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                dst_table.merge_filtered_bounded(&src_table, 0, 0, usize::MAX, None)
            });
        assert!(
            matches!(merge_out, Err(DataFusionError::ResourcesExhausted(_))),
            "1.5 MiB pool must refuse composite merge of two 600 KiB fields, got {merge_out:?}"
        );
        assert_eq!(
            refused_merge_allocs, baseline_refusal_allocs,
            "refused composite merge must perform zero arena/table allocations beyond \
             refusal baseline (got {refused_merge_allocs}, baseline {baseline_refusal_allocs})"
        );
        assert_eq!(dst_table.len(), 0);
        assert_eq!(dst_table.allocated_bytes(), 0);
        drop(dst_table);
        assert_eq!(tight_dst_pool.reserved(), 0);
    }

    // 4. Generous destination pool succeeds on composite merge and accounts
    // for both 1 MiB slabs, settling to 0 on drop.
    {
        let ok_dst_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(8 * 1024 * 1024));
        let mut dst_table =
            CompositeGroupTable::try_new(&cols, &ok_dst_pool).expect("ok dst table");
        let (ok_merge, ok_merge_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                dst_table.merge_filtered_bounded(&src_table, 0, 0, usize::MAX, None)
            });
        assert!(ok_merge.expect("generous composite merge must succeed"));
        assert!(
            ok_merge_allocs > baseline_refusal_allocs,
            "generous composite merge must perform real arena/table allocations \
             (got {ok_merge_allocs}, baseline {baseline_refusal_allocs})"
        );
        assert_eq!(dst_table.len(), 1);
        assert!(ok_dst_pool.reserved() >= 2 * STRING_ARENA_SLAB_BYTES);
        drop(dst_table);
        assert_eq!(ok_dst_pool.reserved(), 0);
    }

    drop(src_table);
    assert_eq!(src_pool.reserved(), 0);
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
    type HitsRow = (
        Option<i64>,
        Option<i32>,
        Option<i16>,
        Option<i16>,
        Option<f64>,
    );

    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();

    let schema = Arc::new(Schema::new(vec![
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
    ]));

    // Write 2 Vortex files with overlapping hot groups, ties, NULL rider
    // values, an all-NULL rider group, NULL watch_id rows, and many
    // singleton watch_id rows eliminated by Pass 1.
    let write_hits_file = |rel_path: &str, base_ts: i64, rows: Vec<HitsRow>| {
        let schema = Arc::clone(&schema);
        let warehouse = Arc::clone(&fixture.warehouse);
        let rel_path = rel_path.to_owned();
        async move {
            let n = rows.len();
            let batch = RecordBatch::try_new(
                schema,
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
            let mut writer = BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                batch.schema_ref(),
                &rel_path,
                VortexWriterOptions {
                    time_column: Some("ts"),
                    two_layer_compact: false,
                    ..VortexWriterOptions::default()
                },
            )
            .expect("writer");
            writer.write(&batch).expect("write batch");
            let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish vortex");
            let bytes = Bytes::from(raw_bytes);
            let len = bytes.len();
            warehouse
                .storage()
                .objects()
                .put(&ObjectPath::from(rel_path.as_str()), bytes.into())
                .await
                .expect("put vortex");
            (rel_path, len)
        }
    };

    let mut rows_f1 = vec![
        // Top group (watch_id=10, client_ip=100): 4 rows across both files
        (Some(10), Some(100), Some(1), Some(1920), Some(1.5)),
        (Some(10), Some(100), None, Some(1280), Some(-2.0)),
        // Tied count=3 group A (watch_id=20, client_ip=200): all-NULL riders
        (Some(20), Some(200), None, None, None),
        (Some(20), Some(200), None, None, None),
        // Tied count=3 group B (watch_id=30, client_ip=300): mixed NULLs
        (Some(30), Some(300), Some(0), Some(800), Some(10.0)),
        (Some(30), Some(300), Some(1), None, Some(20.0)),
        // Count=2 group with NULL watch_id
        (None, Some(400), Some(1), Some(1024), Some(3.25)),
        (None, Some(400), Some(0), Some(2048), None),
        // Same watch_id=10, different client_ip=101 (count=2)
        (Some(10), Some(101), Some(1), Some(640), Some(0.5)),
    ];
    // Add 60 singleton watch_id rows in file 1.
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
        // Remaining rows for (10, 100) -> total count=4
        (Some(10), Some(100), Some(1), Some(1600), Some(4.5)),
        (Some(10), Some(100), Some(0), None, Some(2.0)),
        // Remaining row for (20, 200) -> total count=3, still all-NULL riders
        (Some(20), Some(200), None, None, None),
        // Remaining row for (30, 300) -> total count=3
        (Some(30), Some(300), Some(1), Some(1200), Some(5.0)),
        // Remaining row for (10, 101) -> total count=2
        (Some(10), Some(101), Some(0), Some(800), Some(-1.5)),
        // Another count=2 group (watch_id=40, client_ip=NULL)
        (Some(40), None, Some(1), Some(1440), Some(7.0)),
        (Some(40), None, Some(1), Some(1440), Some(9.0)),
    ];
    // Add 60 more singleton watch_id rows in file 2.
    for s in 2_000_i64..2_060 {
        rows_f2.push((
            Some(s),
            Some((s % 19) as i32),
            Some((s % 2) as i16),
            Some(900 + (s % 40) as i16),
            Some(s as f64 * 0.2),
        ));
    }

    let f1 = write_hits_file("tenant/q32_f1.vortex", 1_700_000_000_000_000, rows_f1).await;
    let f2 = write_hits_file("tenant/q32_f2.vortex", 1_700_000_001_000_000, rows_f2).await;

    let config = SessionConfig::new().with_target_partitions(4);
    let ctx = SessionContext::new_with_config(config);
    ctx.register_table(
        "hits",
        Arc::new(MultiFileTable {
            schema: Arc::clone(&schema),
            warehouse: Arc::clone(&fixture.warehouse),
            tenant,
            files: vec![f1, f2],
            max_partitions: Some(4),
        }),
    )
    .expect("register hits");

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
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(Arc::clone(&baseline));
        let display = format!("{}", displayable(fused.as_ref()).indent(true));
        assert!(
            display.contains("FusedTwoPassTopKExec"),
            "{label} must fuse into FusedTwoPassTopKExec, got:\n{display}"
        );

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
        let runtime = Arc::new(
            datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build()
                .expect("runtime"),
        );
        let task_ctx = Arc::new(TaskContext::new(
            None,
            "q32_parity".to_owned(),
            ctx.copied_config(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            runtime,
        ));

        let expected_batches = collect(baseline, Arc::clone(&task_ctx))
            .await
            .expect("baseline collect");
        let actual_batches = collect(Arc::clone(&fused), Arc::clone(&task_ctx))
            .await
            .expect("fused collect");

        let expected_str = format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&expected_batches).expect("format")
        );
        let actual_str = format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&actual_batches).expect("format")
        );
        assert_eq!(
            actual_str, expected_str,
            "{label} exact row-by-row parity mismatch"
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

    // Verify rider accumulator bytes are pre-admitted on CompositeGroupTable
    // and settle cleanly to 0 on OOM refusal.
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

/// Verifies L2-cache-sized Pass-1 primitive partition sizing, sentinel
/// handling (`0`, `u64::MAX`, `i64::MIN`, `i64::MAX`) in
/// [`ReusableU64DupSet`], and distinct top-`K` singleton floor behavior.
#[test]
fn pass1_bare_l2_partition_sizing_sentinels_and_floor() {
    // 1. L2 partition count scales to 2,048 for 100M rows, uses div_ceil
    //    at the 512 KiB boundary (65,536 rows = 512 KiB -> 1; 65,537 -> 2),
    //    and clamps cleanly.
    assert_eq!(pass1_prim_partition_count(16, Some(100_000_000)), 2048);
    assert_eq!(pass1_prim_partition_count(1, Some(100_000_000)), 2048);
    assert_eq!(pass1_prim_partition_count(1, Some(65_536)), 1);
    assert_eq!(pass1_prim_partition_count(1, Some(65_537)), 2);
    assert_eq!(pass1_prim_partition_count(16, Some(100_000)), 16);
    assert_eq!(pass1_prim_partition_count(1, Some(100)), 1);
    assert_eq!(pass1_prim_partition_count(16, None), 16);

    // 2. ReusableU64DupSet handles 0, u64::MAX, i64::MIN, i64::MAX and
    //    multi-partition resets without leaking stale state.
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

    // 3. Pass1TopKFloor deduplicates repeated keys so duplicates never
    //    evict distinct top-K candidates in either Asc or Desc order, with
    //    exact Vec capacity pre-admission.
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

    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("watch_id", DataType::Int64, false),
        Field::new("client_ip", DataType::Int32, false),
        Field::new("is_refresh", DataType::Int16, false),
        Field::new("resolution_width", DataType::Int16, false),
    ]));

    // Build 100,000 rows split across 4 files (25,000 rows each):
    // - 99,990 unique `watch_id` keys (including boundary values `i64::MIN`,
    //   `-100`, `0`, `1`, `i64::MAX`)
    // - 5 repeated `watch_id` keys appearing 2x each across different files
    let total_rows = 100_000usize;
    let mut watch_ids = Vec::with_capacity(total_rows);
    let mut client_ips = Vec::with_capacity(total_rows);
    let mut is_refresh = Vec::with_capacity(total_rows);
    let mut res_width = Vec::with_capacity(total_rows);

    // 5 keys repeated 2x (placed across file boundaries so cross-worker
    // duplicate detection is exercised, not just intra-file runs).
    let repeated_keys: [i64; 5] = [500_001, 500_002, 500_003, 500_004, 500_005];
    for (i, &k) in repeated_keys.iter().enumerate() {
        watch_ids.push(k);
        client_ips.push(100 + i32::try_from(i).expect("fits"));
        is_refresh.push(1);
        res_width.push(1920);
    }
    // Boundary singleton keys so sentinel handling (`0`, `i64::MIN`, `i64::MAX`)
    // and signed ordering are exercised end-to-end.
    let boundary_singletons: [i64; 5] = [i64::MIN, -100, 0, 1, i64::MAX];
    for (i, &k) in boundary_singletons.iter().enumerate() {
        watch_ids.push(k);
        client_ips.push(200 + i32::try_from(i).expect("fits"));
        is_refresh.push(0);
        res_width.push(1280);
    }
    // Fill remaining 99,985 unique keys.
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
    // Second occurrence of the 5 repeated keys at the end (file 3).
    for (i, &k) in repeated_keys.iter().enumerate() {
        watch_ids.push(k);
        client_ips.push(100 + i32::try_from(i).expect("fits"));
        is_refresh.push(2);
        res_width.push(1080);
    }
    assert_eq!(watch_ids.len(), total_rows);

    let mut files = Vec::with_capacity(4);
    let chunk_size = total_rows / 4;
    for f_idx in 0..4 {
        let start = f_idx * chunk_size;
        let end = start + chunk_size;
        let base_ts =
            1_700_000_000_000_000_i64 + i64::try_from(f_idx).expect("fits") * 1_000_000_000;
        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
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
        let rel_path = format!("tenant/high_card_1to1_f{f_idx}.vortex");
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            rb.schema_ref(),
            &rel_path,
            VortexWriterOptions {
                time_column: Some("ts"),
                two_layer_compact: false,
                ..VortexWriterOptions::default()
            },
        )
        .expect("writer");
        writer.write(&rb).expect("write batch");
        let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish vortex");
        let bytes = Bytes::from(raw_bytes);
        let len = bytes.len();
        fixture
            .warehouse
            .storage()
            .objects()
            .put(&ObjectPath::from(rel_path.as_str()), bytes.into())
            .await
            .expect("put vortex");
        files.push((rel_path, len));
    }

    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
    ctx.register_table(
        "hits",
        Arc::new(MultiFileTable {
            schema: Arc::clone(&schema),
            warehouse: Arc::clone(&fixture.warehouse),
            tenant,
            files,
            max_partitions: Some(4),
        }),
    )
    .expect("register hits");

    let sql = "SELECT watch_id, client_ip, COUNT(*) AS c, SUM(is_refresh) AS s_ref, \
               AVG(resolution_width) AS avg_w \
               FROM hits GROUP BY watch_id, client_ip \
               ORDER BY c DESC, watch_id ASC LIMIT 10";

    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(Arc::clone(&baseline));
    let display = format!("{}", displayable(fused.as_ref()).indent(true));
    assert!(
        display.contains("FusedTwoPassTopKExec"),
        "high-cardinality 1:1 query must fuse into FusedTwoPassTopKExec, got:\n{display}"
    );

    let baseline_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let baseline_runtime = Arc::new(
        datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(baseline_pool)
            .build()
            .expect("baseline runtime"),
    );
    let baseline_ctx = Arc::new(TaskContext::new(
        None,
        "high_card_baseline".to_owned(),
        ctx.copied_config(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        baseline_runtime,
    ));
    let expected_batches = collect(baseline, baseline_ctx)
        .await
        .expect("baseline collect");

    // Measure exact peak_reserved on the fused operator using PreAdmissionAuditPool.
    let audit_pool = Arc::new(PreAdmissionAuditPool::new(64 * 1024 * 1024));
    let fused_pool: Arc<dyn MemoryPool> = audit_pool.clone();
    let fused_runtime = Arc::new(
        datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&fused_pool))
            .build()
            .expect("fused runtime"),
    );
    let fused_ctx = Arc::new(TaskContext::new(
        None,
        "high_card_fused".to_owned(),
        ctx.copied_config(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        fused_runtime,
    ));
    let actual_batches = collect(Arc::clone(&fused), fused_ctx)
        .await
        .expect("fused collect");

    let expected_str = format!(
        "{}",
        arrow::util::pretty::pretty_format_batches(&expected_batches).expect("format")
    );
    let actual_str = format!(
        "{}",
        arrow::util::pretty::pretty_format_batches(&actual_batches).expect("format")
    );
    assert_eq!(
        actual_str, expected_str,
        "high-cardinality 1:1 fused output must match DataFusion SQL baseline exactly"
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
    // 100,000 raw 8-byte keys = 800 KiB. Bare 8-byte scatter + reusable
    // L2-sized table must stay well under 4 MiB (avoiding O(N) FlatTagTable
    // + key/hash/bitmap blowup).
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
