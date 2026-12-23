//! Unit tests for shard replay cohorts, fencing, backpressure, identity settlement, and retirement.

use super::*;

/// Post-suppression replay installs one segment union owned only by the
/// surviving member set.
#[test]
fn replay_cohort_plan_makes_suppressed_refs_non_authoritative() {
    let first = crate::scribe::wal::WalSegmentRef {
        path: std::path::PathBuf::from("segment-1.wal"),
    };
    let second = crate::scribe::wal::WalSegmentRef {
        path: std::path::PathBuf::from("segment-2.wal"),
    };
    let pending_a = vec![first.clone()];
    let pending_b = vec![first.clone(), second.clone()];
    let suppressed = vec![second.clone()];
    let plan = plan_replay_cohort(
        [(41, pending_a.as_slice()), (43, pending_b.as_slice())],
        [suppressed.as_slice()],
    );
    assert_eq!(plan.wal_segments, vec![first, second]);
    assert_eq!(
        plan.pending_member_seal_ids,
        BTreeSet::from([41_u64, 43_u64]),
        "suppressed members contribute no retirement vote"
    );
}

/// Same-segment replay chunks reuse one retained path and yield it only
/// after the final logical member retires.
///
/// # Panics
///
/// Panics if the merge requests a duplicate retain, loses either member,
/// or makes the physical segment terminal before the final member.
#[test]
fn replay_same_segment_cohort_retains_once_and_yields_once() {
    let segment = crate::scribe::wal::WalSegmentRef {
        path: std::path::PathBuf::from("segment-shared.wal"),
    };
    let cohorts = VecDeque::from([ShardRotationCohort {
        shard_id: 0,
        wal_segments: vec![segment.clone()],
        pending_member_seal_ids: BTreeSet::from([11]),
    }]);
    let (plan, retain, absorbed) = merge_replay_cohort(
        &cohorts,
        ReplayCohortPlan {
            wal_segments: vec![segment.clone()],
            pending_member_seal_ids: BTreeSet::from([12]),
        },
    );
    assert!(retain.is_empty(), "the shared path already has one owner");
    assert_eq!(absorbed, vec![0]);
    let mut merged = ShardRotationCohort {
        shard_id: 0,
        wal_segments: plan.wal_segments,
        pending_member_seal_ids: plan.pending_member_seal_ids,
    };
    assert!(!merged.complete_member(11));
    assert!(merged.complete_member(12));
    assert_eq!(merged.wal_segments, vec![segment]);
}

/// Physical overlap closes transitively across independently handed-off
/// replay chunks without introducing a shard-wide cohort.
///
/// # Panics
///
/// Panics if `[A] -> [A, B] -> [B, C]` does not form one exact segment and
/// member union or if an already-owned path is retained again.
#[test]
fn replay_cohort_merge_follows_transitive_segment_overlap() {
    let segment = |name: &str| crate::scribe::wal::WalSegmentRef {
        path: std::path::PathBuf::from(name),
    };
    let a = segment("segment-a.wal");
    let b = segment("segment-b.wal");
    let c = segment("segment-c.wal");
    let cohorts = VecDeque::from([
        ShardRotationCohort {
            shard_id: 0,
            wal_segments: vec![a.clone(), b.clone()],
            pending_member_seal_ids: BTreeSet::from([21]),
        },
        ShardRotationCohort {
            shard_id: 0,
            wal_segments: vec![b.clone(), c.clone()],
            pending_member_seal_ids: BTreeSet::from([22]),
        },
    ]);
    let (plan, retain, absorbed) = merge_replay_cohort(
        &cohorts,
        ReplayCohortPlan {
            wal_segments: vec![a.clone()],
            pending_member_seal_ids: BTreeSet::from([23]),
        },
    );
    assert!(retain.is_empty());
    assert_eq!(absorbed, vec![0, 1]);
    assert_eq!(plan.wal_segments, vec![a, b, c]);
    assert_eq!(plan.pending_member_seal_ids, BTreeSet::from([21, 22, 23]));
}

/// The cohort alone releases its closed WAL set after its last independently
/// completed member; repeated or unknown completions cannot retire early.
#[test]
fn cohort_wal_retires_only_after_every_member_terminal() {
    let mut cohort = ShardRotationCohort {
        shard_id: 7,
        wal_segments: Vec::new(),
        pending_member_seal_ids: [11_u64, 12_u64].into_iter().collect(),
    };
    assert_eq!(cohort.shard_id, 7);
    assert!(cohort.wal_segments.is_empty());
    assert!(!cohort.complete_member(11));
    assert!(!cohort.complete_member(11));
    assert!(cohort.complete_member(12));
}

/// Failed replay binding or adoption restores memtable and memory baselines.
///
/// # Panics
///
/// Panics if invalid catalog identity inserts reconstructed state, a
/// foreign-root lease merges, or either failure retains root/category bytes.
#[tokio::test]
async fn replay_insert_adoption_failure_rolls_back_identity_and_immutable() {
    let owner_resources =
        crate::scribe::embedded_scribe_resources(crate::scribe::AdmissionConfig::default());
    let foreign_resources =
        crate::scribe::embedded_scribe_resources(crate::scribe::AdmissionConfig::default());
    let ownership =
        crate::scribe::memory::ScribeOwnership::new(&owner_resources).expect("shard ownership");
    let owner_baseline = owner_resources.snapshot().expect("owner baseline");
    let foreign_baseline = foreign_resources.snapshot().expect("foreign baseline");
    let lease = foreign_resources
        .try_reserve_maintenance(MemoryCategory::Decode, 64)
        .expect("foreign replay lease");
    ownership
        .adopt_replay_immutable(lease, 64)
        .expect_err("foreign replay lease must not merge");
    assert_eq!(
        ownership
            .immutable_bytes()
            .expect("immutable ledger readable"),
        0
    );
    assert_eq!(
        owner_resources
            .snapshot()
            .expect("owner restored")
            .scribe_memory_used_bytes,
        owner_baseline.scribe_memory_used_bytes
    );
    assert_eq!(
        foreign_resources
            .snapshot()
            .expect("foreign restored")
            .scribe_memory_used_bytes,
        foreign_baseline.scribe_memory_used_bytes
    );

    let wal_root = tempfile::tempdir().expect("WAL directory");
    let node = crate::stream_identity::NodeId::generate();
    let stream = StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1));
    let wal = Arc::new(
        WalWriter::new(
            wal_root.path(),
            *node.as_bytes(),
            1,
            crate::scribe::wal::WalConfig::default(),
        )
        .expect("WAL writer"),
    );
    let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
    let (mut owner, budget) =
        owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
    let root_baseline = budget.snapshot().expect("root baseline");
    let memtable_baseline = owner.memtable.stats().expect("memtable baseline");
    let replayed = crate::scribe::replay::ReplayedSealKey {
        stream,
        seal_key: owner_bad_binding_key(),
        shard_id: 0,
        wal_lane: 0,
        data_records: Vec::new(),
        append_metas: Vec::new(),
        wal_segments: Vec::new(),
        commits: Vec::new(),
    };
    assert!(
        owner.prepare_replay_state(replayed).await.is_err(),
        "invalid catalog binding must fail before reconstruction"
    );
    assert_eq!(
        owner.memtable.stats().expect("memtable restored"),
        memtable_baseline
    );
    assert_eq!(owner.memory_ownership.active_bytes(), 0);
    assert_eq!(
        owner
            .memory_ownership
            .immutable_bytes()
            .expect("immutable ledger readable"),
        0
    );
    let restored = budget.snapshot().expect("root restored");
    assert_eq!(
        restored.scribe_memory_used_bytes,
        root_baseline.scribe_memory_used_bytes
    );
    let categories = budget.memory_snapshot().categories;
    assert_eq!(categories[MemoryCategory::Decode as usize], 0);
    assert_eq!(categories[MemoryCategory::Immutable as usize], 0);
}

/// Drives one replay generation through queue backpressure and back.
///
/// The one-slot persistence runtime is deliberately full at entry, so
/// `submit_ready` must record a scheduled retry rather than a submission.
/// Completing the blocker then has to wake the replay waiter with the exact
/// generation-keyed retry command — not an age tick — which flips the front
/// entry to submitted. The sequence is then re-armed by refilling the slot
/// and submitting again, leaving the caller with a retry-scheduled front
/// entry to settle under shutdown.
///
/// # Panics
///
/// Panics if the front entry's submitted/retry-scheduled state does not
/// follow that sequence, or if the retry wakeup does not arrive within one
/// second.
async fn drive_replay_backpressure_retries(
    owner: &mut ShardOwner,
    key: &SealKey,
    persistence: &Arc<PersistenceRuntime>,
    persistence_rx: &mut mpsc::Receiver<Box<PersistenceJob>>,
    completion_rx: &mut mpsc::Receiver<ShardCommand>,
    generation: &Arc<ImmutableGeneration>,
) {
    owner.submit_ready(key);
    assert!(
        owner
            .pending_generations
            .get(key)
            .and_then(VecDeque::front)
            .is_some_and(|front| front.retry_scheduled && !front.submitted)
    );
    let blocker = persistence_rx.recv().await.expect("queued blocker");
    persistence.complete_for_test(blocker.generation.arrow_bytes);
    let retry = tokio::time::timeout(std::time::Duration::from_secs(1), completion_rx.recv())
        .await
        .expect("replay retry wakeup")
        .expect("retry command");
    assert!(!owner.handle_command(retry).await);
    assert!(
        owner
            .pending_generations
            .get(key)
            .and_then(VecDeque::front)
            .is_some_and(|front| front.submitted && !front.retry_scheduled)
    );
    let submitted = persistence_rx.recv().await.expect("submitted replay");
    persistence.complete_for_test(submitted.generation.arrow_bytes);
    drop(submitted);
    owner
        .pending_generations
        .get_mut(key)
        .and_then(VecDeque::front_mut)
        .expect("active replay generation")
        .submitted = false;
    persistence
        .try_submit(PersistenceJob {
            generation: Arc::clone(generation),
            binding: crate::catalog::TenantTableBinding::resolve((key.tenant, key.table.clone()))
                .expect("blocker binding"),
            completion_tx: owner.completion_tx.clone(),
            completion_waiter: None,
            order: crate::scribe::persistence::StagingOrder::default(),
        })
        .expect("refill one-slot queue");
    owner.submit_ready(key);
    assert!(
        owner
            .pending_generations
            .get(key)
            .and_then(VecDeque::front)
            .is_some_and(|front| front.retry_scheduled && !front.submitted)
    );
}

/// Replay chunks retain exactly one committed-identity lease across states.
///
/// Adding multiple reconstructed seal states to one chunk must neither
/// duplicate the identity lease nor release it early: the chunk owns a
/// single lease regardless of how many states it reconstructs, and dropping
/// the chunk returns exactly that lease.
///
/// # Panics
///
/// Panics if adding multiple reconstructed states duplicates or releases
/// the chunk's single committed-identity lease.
#[tokio::test]
async fn replay_chunk_serializes_identity_across_multiple_states() {
    let resources =
        crate::scribe::embedded_scribe_resources(crate::scribe::AdmissionConfig::default());
    let identity = resources
        .try_reserve_maintenance(MemoryCategory::Decode, 64)
        .expect("identity lease");
    let mut chunk = crate::scribe::replay::ReplayChunk {
        states: HashMap::new(),
        memory: None,
        identity_memory: Some(identity),
    };
    let stream = StreamIdentity::new(
        crate::stream_identity::NodeId::generate(),
        crate::stream_identity::WriterEpoch::new(1),
    );
    for table in ["state-b", "state-a"] {
        let seal_key = SealKey::new(
            DataTenantId::new_v7(),
            TableRef::new(BifrostNamespace::Bifrost, table),
            crate::test_support::day_partition(2026, 8, 18),
        );
        chunk.states.insert(
            seal_key.canonical_key(),
            crate::scribe::replay::ReplayedSealKey {
                stream,
                seal_key,
                shard_id: 0,
                wal_lane: 0,
                data_records: Vec::new(),
                append_metas: Vec::new(),
                wal_segments: Vec::new(),
                commits: Vec::new(),
            },
        );
    }
    assert_eq!(chunk.states.len(), 2);
    assert_eq!(
        chunk
            .identity_memory
            .as_ref()
            .map(crate::resources::ScribeMemoryLease::bytes),
        Some(64)
    );
    drop(chunk);
    assert_eq!(
        resources
            .snapshot()
            .expect("released identity")
            .scribe_memory_used_bytes,
        0
    );
}

/// Replay owns its own retries across persistence-queue backpressure.
///
/// A workerless one-slot runtime proves that capacity release posts the
/// exact generation-keyed retry command rather than relying on an age tick,
/// and that aborting the runtime settles the replay response as an error
/// while returning every byte of immutable ownership to the root budget.
///
/// # Panics
///
/// Panics if a retry or shutdown wakeup does not arrive within one second,
/// if the replay chunk or pending generations survive shutdown, or if the
/// budget does not return to its baseline.
#[tokio::test]
async fn replay_owns_retries_across_queue_backpressure_and_shutdown() {
    let key = owner_key();
    let memtable = Memtable::new();
    memtable
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("owner insert");
    let frozen = memtable.freeze(&key).expect("owner freeze");
    let (_wal_root, stream, wal, wal_handle) = retirement_wal_fixture();
    let generation = owner_generation(&key, &frozen, stream, wal_handle.clone());
    let (mut owner, budget) =
        owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
    let root_baseline = budget.snapshot().expect("root baseline");
    owner
        .memory_ownership
        .reserve_immutable(generation.arrow_bytes)
        .expect("replay immutable ownership");
    let (completion_tx, mut completion_rx) = mpsc::channel(1);
    owner.completion_tx = completion_tx.clone();
    let (persistence, mut persistence_rx) = PersistenceRuntime::bounded_for_test(1);
    let persistence = Arc::new(persistence);
    let binding = crate::catalog::TenantTableBinding::resolve((key.tenant, key.table.clone()))
        .expect("test binding");
    persistence
        .try_submit(PersistenceJob {
            generation: Arc::clone(&generation),
            binding: binding.clone(),
            completion_tx,
            completion_waiter: None,
            order: crate::scribe::persistence::StagingOrder::default(),
        })
        .expect("fill one-slot queue");
    owner.persistence = Some(Arc::clone(&persistence));
    owner.pending_generations.insert(
        key.clone(),
        VecDeque::from([queued_generation(&generation, binding, true)]),
    );
    let (response, response_rx) = tokio::sync::oneshot::channel();
    owner.replay_chunk = Some(ReplayChunkOwner {
        remaining: VecDeque::new(),
        current_generation: Some(generation.generation_id.0),
        retirements: Vec::new(),
        identity: None,
        response: Some(response),
    });

    drive_replay_backpressure_retries(
        &mut owner,
        &key,
        &persistence,
        &mut persistence_rx,
        &mut completion_rx,
        &generation,
    )
    .await;
    let runtime_weak = Arc::downgrade(&persistence);
    assert_eq!(persistence.abort_retained(), 0);
    let shutdown_retry =
        tokio::time::timeout(std::time::Duration::from_secs(1), completion_rx.recv())
            .await
            .expect("shutdown wakes replay waiter")
            .expect("shutdown retry command");
    assert!(!owner.handle_command(shutdown_retry).await);
    assert!(
        response_rx
            .await
            .expect("replay shutdown response")
            .is_err()
    );
    assert!(!owner.pending_generations.contains_key(&key));
    assert!(owner.replay_chunk.is_none());
    assert_eq!(
        owner
            .memory_ownership
            .immutable_bytes()
            .expect("immutable ledger readable"),
        0
    );
    assert_eq!(
        budget
            .snapshot()
            .expect("shutdown ownership settlement")
            .scribe_memory_used_bytes,
        root_baseline.scribe_memory_used_bytes
    );
    drop(persistence_rx.recv().await.expect("aborted queued blocker"));
    owner.persistence = None;
    drop(persistence);
    tokio::task::yield_now().await;
    assert!(runtime_weak.upgrade().is_none());
}

/// Settles a chunk advance whose next generation holds a poisoned identity lock.
///
/// The advance is driven through a real persistence completion so the
/// poisoned lock is observed on the production settlement path rather than
/// by calling the failure directly. The chunk response must surface the
/// poisoned-lock error, and the owner must be left with no replay chunk, no
/// pending generations, and an empty immutable ledger. The completed
/// `current` generation retires, so its bytes stay charged while this
/// helper still holds its payload and return exactly when that last
/// holder drops, settling the root at the baseline.
///
/// # Panics
///
/// Panics if the response does not settle within one second, does not name
/// the poisoned identity owner lock, or if any ownership survives the last
/// payload holder.
async fn settle_poisoned_advance(
    owner: &mut ShardOwner,
    budget: &crate::resources::ScribeResources,
    baseline: &crate::resources::ResourceSnapshot,
    current: Arc<ImmutableGeneration>,
    current_key: &SealKey,
    next: Arc<ImmutableGeneration>,
    next_key: &SealKey,
) {
    let next_for_poison = Arc::clone(&next);
    owner.pending_generations.insert(
        current_key.clone(),
        VecDeque::from([PendingGeneration {
            generation: Arc::clone(&current),
            binding: crate::catalog::TenantTableBinding::resolve((
                current_key.tenant,
                current_key.table.clone(),
            ))
            .expect("current replay binding"),
            submitted: true,
            retry_scheduled: false,
            replay_response: None,
            replay_owned: true,
            successor: None,
        }]),
    );
    let (response, response_rx) = tokio::sync::oneshot::channel();
    owner.replay_chunk = Some(ReplayChunkOwner {
        remaining: VecDeque::from([ReplayChunkGeneration {
            generation: next,
            binding: crate::catalog::TenantTableBinding::resolve((
                next_key.tenant,
                next_key.table.clone(),
            ))
            .expect("next replay binding"),
        }]),
        current_generation: Some(current.generation_id.0),
        retirements: Vec::new(),
        identity: None,
        response: Some(response),
    });
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = next_for_poison
            .replay_identity
            .lock()
            .expect("next identity lock");
        panic!("poison next replay identity lock");
    }));
    let advance_lease = budget
        .try_reserve_maintenance(MemoryCategory::Decode, 64)
        .expect("advance-failure identity lease");
    let advance_identity = owner
        .memory_ownership
        .adopt_replay_identity(advance_lease)
        .expect("advance-failure identity adoption");
    let completion_result = owner.handle_persistence_completion(
        PersistenceCompletion {
            generation_id: current.generation_id,
            durable: Some(crate::scribe::memtable::DurableEvidence::Staged(
                owner_staged_member(1),
            )),
            wal_segments: Vec::new(),
            arrow_bytes: current.arrow_bytes,
            replay_identity: Some(advance_identity),
            error: None,
        },
        None,
    );
    let response = tokio::time::timeout(std::time::Duration::from_secs(1), response_rx)
        .await
        .expect("advance failure settles replay response")
        .expect("advance failure response sender");
    let response_error = response.expect_err("advance failure response must be an error");
    assert!(
        response_error
            .to_string()
            .contains("replay identity owner lock poisoned"),
        "unexpected response: {response_error}; completion: {completion_result:?}"
    );
    assert!(completion_result.is_err());
    assert!(owner.replay_chunk.is_none());
    assert!(owner.pending_generations.is_empty());
    assert_eq!(
        owner
            .memory_ownership
            .immutable_bytes()
            .expect("immutable ledger readable"),
        0
    );
    assert_eq!(
        budget
            .snapshot()
            .expect("retired payload still held")
            .scribe_memory_used_bytes,
        baseline.scribe_memory_used_bytes + current.arrow_bytes,
        "the held payload keeps its retired generation charged"
    );
    drop((current, next_for_poison));
    assert_eq!(
        budget
            .snapshot()
            .expect("advance-failure ownership settlement")
            .scribe_memory_used_bytes,
        baseline.scribe_memory_used_bytes
    );
}

/// Settles a terminal chunk advance whose identity return itself fails.
///
/// This is the last-writer case: the chunk has no remaining generations, so
/// the only work left is returning the identity lease. Arming that return to
/// fail proves the owner still settles the response as an error and still
/// returns the lease bytes to the baseline rather than leaking them.
///
/// # Panics
///
/// Panics if the terminal advance succeeds, if the response does not settle
/// within one second, or if the budget does not return to its baseline.
async fn settle_failed_terminal_identity_return(
    owner: &mut ShardOwner,
    budget: &crate::resources::ScribeResources,
    baseline: &crate::resources::ResourceSnapshot,
) {
    let terminal_lease = budget
        .try_reserve_maintenance(MemoryCategory::Decode, 64)
        .expect("terminal identity lease");
    let terminal_identity = owner
        .memory_ownership
        .adopt_replay_identity(terminal_lease)
        .expect("terminal identity adoption");
    let (terminal_response, terminal_rx) = tokio::sync::oneshot::channel();
    owner.replay_chunk = Some(ReplayChunkOwner {
        remaining: VecDeque::new(),
        current_generation: None,
        retirements: Vec::new(),
        identity: Some(terminal_identity),
        response: Some(terminal_response),
    });
    crate::scribe::memory::arm_replay_identity_return_failure_for_test();
    let terminal_error = owner
        .advance_replay_chunk()
        .expect_err("terminal identity return must fail");
    owner.fail_replay_chunk(terminal_error);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), terminal_rx)
            .await
            .expect("terminal return settles response")
            .expect("terminal response sender")
            .is_err()
    );
    assert_eq!(
        budget
            .snapshot()
            .expect("terminal return settlement")
            .scribe_memory_used_bytes,
        baseline.scribe_memory_used_bytes
    );
}

/// Settles a chunk whose own retained generation holds a poisoned identity lock.
///
/// Unlike the advance case, the poisoned lock here belongs to a generation
/// the chunk already owns, so the failure is raised by the advance itself
/// rather than by a persistence completion. The owner must still settle the
/// response as an error and return to the baseline.
///
/// # Panics
///
/// Panics if the advance succeeds, if the response does not settle within
/// one second, or if the budget does not return to its baseline.
async fn settle_poisoned_identity_lock(
    owner: &mut ShardOwner,
    budget: &crate::resources::ScribeResources,
    baseline: &crate::resources::ResourceSnapshot,
    current_key: &SealKey,
    stream: StreamIdentity,
) {
    let lock_key = SealKey::new(
        current_key.tenant,
        TableRef::new(BifrostNamespace::Bifrost, "replay-identity-lock"),
        current_key.partition.clone(),
    );
    owner
        .memtable
        .insert(&lock_key, owner_meta(&lock_key), owner_batch())
        .expect("lock-failure replay insert");
    let lock_frozen = owner
        .memtable
        .freeze(&lock_key)
        .expect("lock-failure replay freeze");
    let poisoned_generation =
        owner_generation(&lock_key, &lock_frozen, stream, owner.wal_handle.clone());
    owner
        .memory_ownership
        .reserve_immutable(poisoned_generation.arrow_bytes)
        .expect("lock-failure immutable ownership");
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _identity = poisoned_generation
            .replay_identity
            .lock()
            .expect("identity lock before poison");
        panic!("poison replay identity lock");
    }));
    let lock_lease = budget
        .try_reserve_maintenance(MemoryCategory::Decode, 64)
        .expect("lock-failure identity lease");
    let lock_identity = owner
        .memory_ownership
        .adopt_replay_identity(lock_lease)
        .expect("lock-failure identity adoption");
    let (lock_response, lock_rx) = tokio::sync::oneshot::channel();
    owner.replay_chunk = Some(ReplayChunkOwner {
        remaining: VecDeque::from([ReplayChunkGeneration {
            generation: Arc::clone(&poisoned_generation),
            binding: crate::catalog::TenantTableBinding::resolve((
                lock_key.tenant,
                lock_key.table.clone(),
            ))
            .expect("lock-failure binding"),
        }]),
        current_generation: None,
        retirements: Vec::new(),
        identity: Some(lock_identity),
        response: Some(lock_response),
    });
    let lock_error = owner
        .advance_replay_chunk()
        .expect_err("poisoned identity lock must fail advancement");
    owner.fail_replay_chunk(lock_error);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), lock_rx)
            .await
            .expect("identity-lock failure settles response")
            .expect("identity-lock response sender")
            .is_err()
    );
    assert_eq!(
        budget
            .snapshot()
            .expect("identity-lock settlement")
            .scribe_memory_used_bytes,
        baseline.scribe_memory_used_bytes
    );
}

/// Replay identity failures settle the chunk response and return ownership.
///
/// Three identity failure modes run against one owner in sequence — a
/// poisoned identity lock during chunk advance, a failed identity return at
/// the terminal advance, and a poisoned lock on a later generation — because
/// the property under test is that the owner stays usable and fully settled
/// after each one, not merely that each fails.
///
/// # Panics
///
/// Panics if any failure does not settle the replay response as an error,
/// leaves a replay chunk or pending generation behind, or leaves the budget
/// above its baseline.
#[tokio::test]
async fn replay_identity_failures_settle_response_and_release_ownership() {
    let current_key = owner_key();
    let next_key = SealKey::new(
        current_key.tenant,
        TableRef::new(BifrostNamespace::Bifrost, "replay-advance-failure"),
        current_key.partition.clone(),
    );
    let memtable = Memtable::new();
    memtable
        .insert(&current_key, owner_meta(&current_key), owner_batch())
        .expect("current replay insert");
    let current_frozen = memtable
        .freeze(&current_key)
        .expect("current replay freeze");
    memtable
        .insert(&next_key, owner_meta(&next_key), owner_batch())
        .expect("next replay insert");
    let next_frozen = memtable.freeze(&next_key).expect("next replay freeze");
    let wal_root = tempfile::tempdir().expect("advance-failure WAL directory");
    let node = crate::stream_identity::NodeId::generate();
    let stream = StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1));
    let wal = Arc::new(
        WalWriter::new(
            wal_root.path(),
            *node.as_bytes(),
            1,
            crate::scribe::wal::WalConfig::default(),
        )
        .expect("advance-failure WAL writer"),
    );
    let wal_handle = wal.handle_for_shard(0).expect("advance-failure WAL handle");
    let current = owner_generation(&current_key, &current_frozen, stream, wal_handle.clone());
    let next = owner_generation(&next_key, &next_frozen, stream, wal_handle.clone());
    // Freeze returns a clone sharing each generation's retained charge, as
    // production hands persistence one; keeping it would hold a retired
    // generation's bytes past settlement.
    drop((current_frozen, next_frozen));
    let (mut owner, budget) =
        owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
    let baseline = budget.snapshot().expect("advance-failure baseline");
    let replay_bytes = current
        .arrow_bytes
        .checked_add(next.arrow_bytes)
        .expect("replay immutable byte sum");
    owner
        .memory_ownership
        .reserve_immutable(replay_bytes)
        .expect("advance-failure immutable ownership");
    settle_poisoned_advance(
        &mut owner,
        &budget,
        &baseline,
        current,
        &current_key,
        next,
        &next_key,
    )
    .await;
    settle_failed_terminal_identity_return(&mut owner, &budget, &baseline).await;
    settle_poisoned_identity_lock(&mut owner, &budget, &baseline, &current_key, stream).await;
}

/// Asserts a retired replay generation settled exactly and released cleanly.
///
/// The replay response must carry the same error text the visibility path
/// raised, so a caller sees one consistent failure rather than two
/// divergent ones. The owner must then hold no replay chunk and no pending
/// generation, while retaining exactly the one surviving generation with its
/// 64-byte identity lease — proving retirement released the replay-owned
/// bytes without also releasing the retained generation's.
///
/// # Panics
///
/// Panics if the two error texts differ, if replay state survives, or if the
/// immutable attribution is not exactly the retained generation plus its
/// identity lease.
fn assert_retirement_settlement(
    retirement_owner: &ShardOwner,
    retirement_budget: &crate::resources::ScribeResources,
    retirement_generation: &Arc<ImmutableGeneration>,
    replay_error: &str,
    visibility_error: &str,
) {
    assert_eq!(replay_error, visibility_error);
    assert!(retirement_owner.replay_chunk.is_none());
    assert!(retirement_owner.pending_generations.is_empty());
    assert_eq!(retirement_owner.retained_generations.len(), 1);
    assert!(
        retirement_owner.retained_generations[&retirement_generation.generation_id.0]
            .replay_identity
            .lock()
            .expect("retained retirement identity")
            .is_some()
    );
    assert_eq!(
        retirement_owner
            .memory_ownership
            .immutable_bytes()
            .expect("immutable ledger readable"),
        retirement_generation.arrow_bytes
    );
    let retirement_snapshot = retirement_budget.memory_snapshot();
    assert_eq!(
        retirement_snapshot.scribe_total_bytes,
        retirement_generation.arrow_bytes + 64
    );
    let retirement_attribution = retirement_budget.accounting_snapshot_for_test();
    assert_eq!(
        retirement_attribution.category_bytes[MemoryCategory::Decode as usize],
        0
    );
    assert_eq!(
        retirement_attribution.category_bytes[MemoryCategory::Immutable as usize],
        retirement_generation.arrow_bytes + 64
    );
}

/// Retired replay generations settle their response and release ownership.
///
/// A generation retired mid-replay must fail its replay response rather than
/// completing silently, and the immutable category must retain only the
/// bytes the surviving generation and its identity lease legitimately own.
///
/// # Panics
///
/// Panics if the retirement response does not settle within one second or
/// if the immutable attribution does not match the surviving generation.
#[tokio::test]
async fn replay_retirement_settles_response_and_releases_ownership() {
    let (_wal_root, stream, wal, wal_handle) = retirement_wal_fixture();
    let retirement_key = owner_key();
    let retirement_memtable = Memtable::new();
    retirement_memtable
        .insert(&retirement_key, owner_meta(&retirement_key), owner_batch())
        .expect("retirement replay insert");
    let retirement_frozen = retirement_memtable
        .freeze(&retirement_key)
        .expect("retirement replay freeze");
    let retirement_generation = owner_generation(
        &retirement_key,
        &retirement_frozen,
        stream,
        wal_handle.clone(),
    );
    let (mut retirement_owner, retirement_budget) = owner_for_completion_test_with_budget(
        retirement_memtable,
        &wal,
        wal_handle.clone(),
        stream,
    );
    retirement_owner
        .memory_ownership
        .reserve_immutable(retirement_generation.arrow_bytes)
        .expect("retirement immutable ownership");
    retirement_owner.pending_generations.insert(
        retirement_key.clone(),
        VecDeque::from([PendingGeneration {
            generation: Arc::clone(&retirement_generation),
            binding: crate::catalog::TenantTableBinding::resolve((
                retirement_key.tenant,
                retirement_key.table.clone(),
            ))
            .expect("retirement binding"),
            submitted: true,
            retry_scheduled: false,
            replay_response: None,
            replay_owned: true,
            successor: None,
        }]),
    );
    let (retirement_response, retirement_rx) = tokio::sync::oneshot::channel();
    retirement_owner.replay_chunk = Some(ReplayChunkOwner {
        remaining: VecDeque::new(),
        current_generation: Some(retirement_generation.generation_id.0),
        retirements: Vec::new(),
        identity: None,
        response: Some(retirement_response),
    });
    let retirement_identity = retirement_owner
        .memory_ownership
        .adopt_replay_identity(
            retirement_budget
                .try_reserve_maintenance(MemoryCategory::Decode, 64)
                .expect("retirement identity lease"),
        )
        .expect("retirement identity adoption");
    retirement_owner.fail_next_retirement_release = true;
    let visibility_error = retirement_owner
        .handle_persistence_completion(
            PersistenceCompletion {
                generation_id: retirement_generation.generation_id,
                durable: Some(crate::scribe::memtable::DurableEvidence::Staged(
                    owner_staged_member(1),
                )),
                wal_segments: Vec::new(),
                arrow_bytes: retirement_generation.arrow_bytes,
                replay_identity: Some(retirement_identity),
                error: None,
            },
            None,
        )
        .expect_err("retirement release failure reaches visibility");
    let replay_error = tokio::time::timeout(std::time::Duration::from_secs(1), retirement_rx)
        .await
        .expect("retirement failure settles replay response")
        .expect("retirement response sender")
        .expect_err("retirement replay response must fail")
        .to_string();
    assert_retirement_settlement(
        &retirement_owner,
        &retirement_budget,
        &retirement_generation,
        &replay_error,
        &visibility_error,
    );
}

/// Suppressed attempts are removed by batch id and WAL range, so a
/// refused attempt at a spent id never drops the canonical attempt or a
/// sibling batch in the same seal.
#[test]
fn replay_fence_filters_only_suppressed_batches_in_same_seal() {
    let key = owner_key();
    let canonical = [1_u8; 16];
    let retry = [2_u8; 16];
    let commit = |batch_id, lsn: u64| crate::scribe::replay::ReplayedCommitIdentity {
        batch_id,
        slice_set_digest: [3; 16],
        slice_count: 1,
        segment_sequence: 1,
        wal_lsn_min: WalLsn::new(lsn),
        wal_lsn_max: WalLsn::new(lsn + 1),
        request_id: uuid::Uuid::now_v7(),
        contested: false,
    };
    let meta = |batch_id, lsn| crate::scribe::replay::ReplayedAppendMeta {
        batch_id,
        payload_digest: [0; 16],
        payload_len: 0,
        slice_count: 1,
        wal_lsn: WalLsn::new(lsn),
        rows_accepted: 1,
        append_slice_id: crate::scribe::preprocess::AppendSliceId {
            batch_id: uuid::Uuid::from_bytes(batch_id),
            seal_key: key.clone(),
            slice_index: 0,
        },
        schema_fingerprint: [4; 32],
    };
    let mut replayed = crate::scribe::replay::ReplayedSealKey {
        stream: StreamIdentity::new(
            crate::stream_identity::NodeId::generate(),
            crate::stream_identity::WriterEpoch::new(2),
        ),
        seal_key: key.clone(),
        shard_id: 0,
        wal_lane: 0,
        data_records: vec![vec![1], vec![2], vec![3]],
        append_metas: vec![meta(canonical, 1), meta(retry, 3), meta(canonical, 5)],
        wal_segments: Vec::new(),
        commits: vec![commit(canonical, 1), commit(retry, 3), commit(canonical, 5)],
    };

    retain_replayed_batches(&mut replayed, &[(retry, 3..=4), (canonical, 5..=6)]);

    assert_eq!(replayed.append_metas.len(), 1);
    assert_eq!(replayed.append_metas[0].batch_id, canonical);
    assert_eq!(replayed.data_records, vec![vec![1]]);
    assert_eq!(replayed.commits.len(), 1);
    assert_eq!(replayed.commits[0].batch_id, canonical);
}

/// Proves file-list suppression requires one complete, exact, unambiguous artifact range.
#[test]
fn replay_file_list_suppression_requires_complete_exact_generation_identity() {
    let key = owner_key();
    let meta = |marker, lsn| crate::scribe::replay::ReplayedAppendMeta {
        batch_id: [marker; 16],
        payload_digest: [0; 16],
        payload_len: 0,
        slice_count: 1,
        wal_lsn: WalLsn::new(lsn),
        rows_accepted: 1,
        append_slice_id: crate::scribe::preprocess::AppendSliceId {
            batch_id: uuid::Uuid::from_bytes([marker; 16]),
            seal_key: key.clone(),
            slice_index: 0,
        },
        schema_fingerprint: [marker; 32],
    };
    let metas = vec![meta(1, 4), meta(2, 6), meta(3, 8)];
    let range = |wal_lsn_min, wal_lsn_max, artifact_count, first_ordinal, last_ordinal| {
        PublishedReplayRange {
            wal_lsn_min,
            wal_lsn_max,
            artifact_count,
            first_ordinal,
            last_ordinal,
        }
    };

    let committed = exact_published_replay_batches(&metas, &[range(4, 8, 2, Some(0), Some(1))])
        .expect("complete artifact set");
    assert_eq!(committed, HashSet::from([[1; 16], [2; 16], [3; 16]]));
    assert!(
        exact_published_replay_batches(&metas, &[])
            .expect("ACK-only state")
            .is_empty()
    );
    assert!(
        exact_published_replay_batches(&metas, &[range(4, 8, 1, Some(1), Some(1))])
            .expect("partial ordinal state")
            .is_empty()
    );
    assert!(
        exact_published_replay_batches(&metas, &[range(5, 8, 1, Some(0), Some(0))])
            .expect("non-boundary range")
            .is_empty()
    );
    assert!(
        exact_published_replay_batches(
            &metas,
            &[
                range(4, 8, 1, Some(0), Some(0)),
                range(6, 8, 1, Some(0), Some(0)),
            ],
        )
        .expect("overlapping durable ranges")
        .is_empty()
    );
}

/// Same-hour composite partitions whose published WAL ranges interleave
/// are each suppressed on replay by their own range only.
///
/// # Panics
///
/// Panics when the fixture cannot start, a row cannot be inserted, or the
/// replayed partition is not suppressed exactly.
#[tokio::test]
async fn replay_suppression_reads_only_its_own_composite_partition() {
    use wyrd_spec::vala::api::PartitionValueWire;

    let database = wyrd_dev_fixtures::pg::PgFixture::start()
        .await
        .expect("Postgres fixture");
    let superuser = database.superuser_pool().expect("superuser pool");
    let tenant = database.data_tenant_id();
    let table = TableRef::new(BifrostNamespace::Bifrost, "composite-replay");
    let hour = crate::catalog::TimeGranularity::Hour
        .bucket(chrono::Utc::now())
        .expect("now buckets");
    let customer = |name: &str| {
        crate::catalog::PhysicalPartition::new(
            0,
            hour,
            0,
            vec![Some(PartitionValueWire::Utf8(name.to_owned()))],
        )
        .expect("one dimension")
    };
    let (a, b) = (customer("a"), customer("b"));
    let node = crate::stream_identity::NodeId::generate();
    let stream = StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1));
    for (partition, lsn_min, lsn_max) in [(&a, 4_i64, 8_i64), (&b, 6, 6)] {
        sqlx::query(
            "INSERT INTO vala.file_list (id, data_tenant_id, namespace, table_name, file_path, \
             file_size, row_count, min_event_time, max_event_time, partition_granularity, \
             partition_start, partition_dimensions, node_id, writer_epoch, wal_lsn_min, \
             wal_lsn_max, file_checksum, promotion_record) \
             VALUES ($1, $2, $3, $4, $5, 1, 1, $6, $6, 'hour', $6, $7, $8, 1, $9, $10, $11, \
             '{}'::jsonb)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(tenant.as_uuid())
        .bind(table.namespace.as_str())
        .bind(&table.name)
        .bind(format!("composite/{lsn_min}.parquet"))
        .bind(hour.start_utc())
        .bind(partition.dimension_bytes())
        .bind(node.as_uuid())
        .bind(lsn_min)
        .bind(lsn_max)
        .bind("0".repeat(64))
        .execute(&superuser)
        .await
        .expect("insert a published range");
    }
    let key = SealKey::new(tenant, table, a);
    let meta = |marker, lsn| crate::scribe::replay::ReplayedAppendMeta {
        batch_id: [marker; 16],
        payload_digest: [0; 16],
        payload_len: 0,
        slice_count: 2,
        wal_lsn: WalLsn::new(lsn),
        rows_accepted: 1,
        append_slice_id: crate::scribe::preprocess::AppendSliceId {
            batch_id: uuid::Uuid::from_bytes([marker; 16]),
            seal_key: key.clone(),
            slice_index: 0,
        },
        schema_fingerprint: [0; 32],
    };
    let append_metas = vec![meta(1, 4), meta(2, 8)];
    let replayed = crate::scribe::replay::ReplayedSealKey {
        stream,
        seal_key: key,
        shard_id: 0,
        wal_lane: 0,
        data_records: Vec::new(),
        append_metas,
        wal_segments: Vec::new(),
        commits: Vec::new(),
    };
    let wal_root = tempfile::tempdir().expect("WAL directory");
    let wal = Arc::new(
        WalWriter::new(
            wal_root.path(),
            *node.as_bytes(),
            1,
            crate::scribe::wal::WalConfig::default(),
        )
        .expect("WAL writer"),
    );
    let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
    let (mut owner, _budget, _command_tx, _completion_tx, _pressure_tx) =
        owner_for_completion_test_with_channels(Memtable::new(), &wal, wal_handle, stream);
    owner.control_postgres = Some(Arc::new(database.vala_postgres().clone()));
    owner.fence_operator = Some(database.operator_pool().clone());

    assert_eq!(
        owner
            .resolve_published_replay_batches(&replayed)
            .await
            .expect("published ranges read"),
        HashSet::from([[1; 16], [2; 16]]),
        "a same-hour partition's interleaved range is not this partition's"
    );
}
