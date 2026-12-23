use super::*;
use crate::namespaces::BifrostNamespace;
use crate::scribe::seal_key::SealKey;
use crate::scribe::wal::{ScribeAppendMeta, WalLsn};
use arrow::array::{Int64Array, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use arrow::record_batch::RecordBatch;
use chrono::NaiveDate;
use std::sync::Arc;

/// Selective pressure freezes only its chosen key and leaves its peer
/// writable.
///
/// # Panics
///
/// Panics when selective pressure cannot transfer the chosen key or when it
/// freezes the peer.
#[test]
fn selective_pressure_freezes_only_its_chosen_key() {
    let first = owner_key();
    let second = SealKey::new(
        first.tenant,
        TableRef::new(BifrostNamespace::Bifrost, "pressure-owner-peer"),
        first.partition.clone(),
    );
    let memtable = Memtable::new();
    for key in [&first, &second] {
        memtable
            .insert(key, owner_meta(key), owner_batch())
            .expect("seed owner member");
    }
    let active_bytes = memtable.stats().expect("active stats").writable_bytes;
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
    for key in [&first, &second] {
        wal.append_and_commit_on_shard_for_replay_test(key, 0, [1; 16], b"data")
            .expect("owner WAL append");
    }
    let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
    let (mut owner, _budget) =
        owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
    owner
        .memory_ownership
        .reserve_active(active_bytes)
        .expect("active memory ownership");

    owner.handle_pressure_signal(PressureSignal {
        keys: vec![first.clone()],
    });

    assert_eq!(owner.memtable.row_count(&first).expect("sealed key"), 0);
    assert_eq!(owner.memtable.row_count(&second).expect("younger peer"), 1);
    assert_eq!(
        owner
            .memtable
            .stats()
            .expect("selective immutable owner")
            .immutable_generations,
        1
    );
}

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
            binding: crate::catalog::TenantTableBinding::resolve((
                key.tenant,
                key.table.clone(),
            ))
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

/// An explicit flush resubmits a generation a failed stage attempt left
/// retryable instead of waiting for the next age tick.
///
/// # Panics
///
/// Panics if the flush fails or the retained front is not resubmitted.
#[tokio::test]
async fn flush_all_resubmits_a_retained_generation() {
    let key = owner_key();
    let memtable = Memtable::new();
    memtable
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("owner insert");
    let frozen = memtable.freeze(&key).expect("owner freeze");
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
    let generation = owner_generation(&key, &frozen, stream, wal_handle.clone());
    let mut owner = owner_for_completion_test(memtable, &wal, wal_handle, stream);
    let (persistence, mut persistence_rx) = PersistenceRuntime::bounded_for_test(1);
    owner.persistence = Some(Arc::new(persistence));
    let binding = crate::catalog::TenantTableBinding::resolve((key.tenant, key.table.clone()))
        .expect("test binding");
    owner.pending_generations.insert(
        key.clone(),
        VecDeque::from([PendingGeneration {
            generation: Arc::clone(&generation),
            binding,
            submitted: false,
            retry_scheduled: false,
            replay_response: None,
            replay_owned: false,
            successor: None,
        }]),
    );

    owner.flush_all().expect("explicit flush");

    let front = owner
        .pending_generations
        .get(&key)
        .and_then(VecDeque::front)
        .expect("retained front");
    assert!(front.submitted, "the flush resubmits the retained front");
    let job = persistence_rx.recv().await.expect("resubmitted job");
    assert_eq!(job.generation.generation_id, generation.generation_id);
}

/// An age flush settles a committed generation's ownership and returns
/// while its physical WAL retirement is still running, so the owner
/// never waits on cleanup IO before dispatching the next group.
///
/// # Panics
///
/// Panics if the flush waits for the held retirement, ownership is not
/// settled when it returns, or the retirement does not finish once
/// released.
#[tokio::test]
async fn an_age_flush_does_not_wait_for_physical_wal_retirement() {
    const BOUND: std::time::Duration = std::time::Duration::from_secs(10);
    let key = owner_key();
    let memtable = Memtable::new();
    memtable
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("owner insert");
    let frozen = memtable.freeze(&key).expect("owner freeze");
    let (seal_id, arrow_bytes) = (frozen.seal_id, frozen.arrow_bytes);
    drop(frozen);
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
    let mut owner = owner_for_completion_test(memtable, &wal, wal_handle.clone(), stream);
    owner
        .memtable
        .complete_staged(seal_id, owner_staged_member(seal_id))
        .expect("owner completion");
    owner
        .memory_ownership
        .reserve_immutable(arrow_bytes)
        .expect("immutable ledger ownership");
    owner.retained_generations.insert(
        seal_id,
        RetainedGeneration {
            arrow_bytes,
            memory_released: false,
            wal_segments: vec![crate::scribe::wal::WalSegmentRef {
                path: std::path::PathBuf::from("segment-age.wal"),
            }],
            replay_identity: Arc::new(Mutex::new(None)),
        },
    );
    let (reached, release) = owner
        .wal_io
        .hold_next_for_test(crate::scribe::execution_lanes::WalHoldKind::Retire);

    tokio::time::timeout(
        BOUND,
        owner.handle_command(ShardCommand::FlushExpired {
            now: std::time::Instant::now(),
        }),
    )
    .await
    .expect("the age flush returns while its retirement is held");
    assert!(
        !owner.retained_generations.contains_key(&seal_id),
        "ownership settles before the flush returns"
    );
    assert_eq!(
        owner
            .memory_ownership
            .immutable_bytes()
            .expect("immutable ledger readable"),
        0
    );
    tokio::time::timeout(BOUND, reached)
        .await
        .expect("the retirement runs in the background")
        .expect("the hold reports");

    drop(release);
    tokio::time::timeout(BOUND, owner.wal_io.drain())
        .await
        .expect("the released retirement finishes");
    assert_eq!(owner.wal_io.retire_submissions_for_test(), 1);
}

/// A seal key's generations stage concurrently but publish in order.
///
/// Three queued generations of one key are all submitted at once, each
/// behind the previous one's ordering link. A dropped link (a failed
/// generation) fails the generation behind it instead of letting it publish
/// its staged record first, and a later generation's completion settles
/// while an earlier one is still in flight.
///
/// # Panics
///
/// Panics if any generation is not submitted, a link does not chain to the
/// previous submission, or the out-of-order completion is refused or
/// removes the wrong generation.
#[tokio::test]
async fn one_seal_key_pipelines_generations_in_order() {
    let key = owner_key();
    let memtable = Memtable::new();
    let frozen = (0..3)
        .map(|_| {
            memtable
                .insert(&key, owner_meta(&key), owner_batch())
                .expect("owner insert");
            memtable.freeze(&key).expect("owner freeze")
        })
        .collect::<Vec<_>>();
    let (_wal_root, stream, wal, wal_handle) = retirement_wal_fixture();
    let generations = frozen
        .iter()
        .map(|frozen| owner_generation(&key, frozen, stream, wal_handle.clone()))
        .collect::<Vec<_>>();
    let mut owner = owner_for_completion_test(memtable, &wal, wal_handle, stream);
    let (persistence, mut persistence_rx) = PersistenceRuntime::bounded_for_test(3);
    owner.persistence = Some(Arc::new(persistence));
    let binding = crate::catalog::TenantTableBinding::resolve((key.tenant, key.table.clone()))
        .expect("test binding");
    owner.pending_generations.insert(
        key.clone(),
        generations
            .iter()
            .map(|generation| queued_generation(generation, binding.clone(), false))
            .collect(),
    );

    owner.submit_ready(&key);

    let mut jobs = Vec::new();
    for _ in 0..3 {
        jobs.push(persistence_rx.recv().await.expect("pipelined job"));
    }
    assert_eq!(
        jobs.iter()
            .map(|job| job.generation.generation_id)
            .collect::<Vec<_>>(),
        generations
            .iter()
            .map(|generation| generation.generation_id)
            .collect::<Vec<_>>(),
        "every generation of the key is submitted, oldest first"
    );
    assert!(
        jobs[0].order.predecessor.is_none(),
        "the front waits on nothing"
    );
    jobs[0]
        .order
        .successor
        .take()
        .expect("first link")
        .send(())
        .expect("second generation holds the first link");
    jobs[1]
        .order
        .predecessor
        .take()
        .expect("second waits on the first")
        .await
        .expect("first published its staged record");
    drop(jobs[1].order.successor.take());
    assert!(
        jobs[2]
            .order
            .predecessor
            .take()
            .expect("third waits on the second")
            .await
            .is_err(),
        "a failed generation fails the one behind it"
    );

    owner
        .handle_persistence_completion(
            PersistenceCompletion {
                generation_id: generations[1].generation_id,
                durable: Some(crate::scribe::memtable::DurableEvidence::Staged(
                    owner_staged_member(2),
                )),
                wal_segments: Vec::new(),
                arrow_bytes: generations[1].arrow_bytes,
                replay_identity: None,
                error: None,
            },
            None,
        )
        .expect("a later generation settles before an earlier one");
    assert_eq!(
        owner
            .pending_generations
            .get(&key)
            .expect("earlier and later generations stay queued")
            .iter()
            .map(|pending| pending.generation.generation_id)
            .collect::<Vec<_>>(),
        vec![generations[0].generation_id, generations[2].generation_id]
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

/// Builds a default-config WAL writer and shard-0 handle for one owner test.
///
/// The returned temporary directory must be held by the caller: dropping it
/// removes the WAL root out from under the writer. Shard 0 is used because
/// these tests drive a single owner and never exercise routing.
///
/// # Panics
///
/// Panics if the temporary directory, WAL writer, or shard handle cannot be
/// created.
fn retirement_wal_fixture() -> (tempfile::TempDir, StreamIdentity, Arc<WalWriter>, WalHandle) {
    let wal_root = tempfile::tempdir().expect("retirement WAL directory");
    let node = crate::stream_identity::NodeId::generate();
    let stream = StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1));
    let wal = Arc::new(
        WalWriter::new(
            wal_root.path(),
            *node.as_bytes(),
            1,
            crate::scribe::wal::WalConfig::default(),
        )
        .expect("retirement WAL writer"),
    );
    let wal_handle = wal.handle_for_shard(0).expect("retirement WAL handle");
    (wal_root, stream, wal, wal_handle)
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

/// Only typed WAL exhaustion is downgraded from an unexpected shard failure.
///
/// # Panics
///
/// Panics when WAL exhaustion or another shard failure is classified under
/// the wrong operational severity.
#[test]
fn only_wal_disk_full_is_expected_shard_capacity() {
    assert!(is_expected_wal_capacity(&ScribeError::WalDiskFull));
    assert!(!is_expected_wal_capacity(&ScribeError::Internal {
        detail: "unexpected failure".to_owned(),
    }));
}

#[derive(Debug)]
struct Item {
    tenant: DataTenantId,
    table: TableRef,
    bytes: usize,
    sequence: usize,
}

impl ShardItem for Item {
    fn tenant(&self) -> DataTenantId {
        self.tenant
    }

    fn table(&self) -> &TableRef {
        &self.table
    }

    fn bytes(&self) -> usize {
        self.bytes
    }

    /// Derives the batch identity from the arrival sequence, so items that
    /// share a sequence model one batch and its resent copy.
    fn batch_id(&self) -> [u8; 16] {
        let mut id = [0; 16];
        id[..size_of::<usize>()].copy_from_slice(&self.sequence.to_le_bytes());
        id
    }
}

/// Proves an ample shutdown budget flushes every owner before draining tasks.
#[tokio::test]
async fn ample_time_scribe_shutdown_flushes_all_shard_owners() {
    let scribe = crate::scribe::ScribeImpl::new();
    assert_eq!(scribe.runtime_snapshot().shards.pending_items, 0);
    assert_eq!(
        scribe
            .shards
            .shutdown_flush_completions
            .load(Ordering::Acquire),
        0
    );
    scribe
        .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
    assert_eq!(scribe.runtime_snapshot().shards.pending_items, 0);
    assert_eq!(
        scribe
            .shards
            .shutdown_flush_completions
            .load(Ordering::Acquire),
        scribe.shards.shard_count()
    );
    assert!(scribe.shards.tasks.lock().await.is_empty());
    assert!(scribe.shards.abort_handles.lock().unwrap().is_empty());
}

/// Proves deadline expiry aborts every retained shard owner after all admission closes.
#[tokio::test]
async fn expired_scribe_shutdown_aborts_retained_shard_tasks() {
    let scribe = crate::scribe::ScribeImpl::new();
    let stalled = tokio::spawn(std::future::pending::<()>());
    let stalled_abort = stalled.abort_handle();
    scribe
        .shards
        .abort_handles
        .lock()
        .expect("abort registry is healthy")
        .push(stalled_abort.clone());
    scribe.shards.tasks.lock().await.push(stalled);

    scribe.shutdown(std::time::Instant::now()).await;
    tokio::task::yield_now().await;

    assert!(scribe.closed.load(Ordering::Acquire));
    assert!(scribe.shards.closed.load(Ordering::Acquire));
    assert!(stalled_abort.is_finished());
    assert!(scribe.shards.tasks.lock().await.is_empty());
    assert!(scribe.shards.abort_handles.lock().unwrap().is_empty());
}

/// Proves the synchronous abort finalizer cancels owners while graceful
/// shutdown still holds the async join-registry lock.
#[tokio::test]
async fn abort_retained_cancels_owner_when_join_registry_is_contended() {
    let scribe = crate::scribe::ScribeImpl::new();
    scribe.shards.abort_handles.lock().unwrap().clear();
    let stalled = tokio::spawn(std::future::pending::<()>());
    let stalled_abort = stalled.abort_handle();
    scribe
        .shards
        .abort_handles
        .lock()
        .expect("abort registry is healthy")
        .push(stalled_abort.clone());
    scribe.shards.tasks.lock().await.push(stalled);

    let tasks_guard = scribe.shards.tasks.lock().await;
    let recorder = wyrd_bench::BenchmarkRecorder::new();
    let (aborted, repeated) = metrics::with_local_recorder(&recorder, || {
        let aborted = scribe.shards.abort_retained();
        let repeated = scribe.shards.abort_retained();
        (aborted, repeated)
    });
    tokio::task::yield_now().await;

    assert_eq!(aborted, 1);
    assert_eq!(repeated, 0);
    assert!(stalled_abort.is_finished());
    assert!(scribe.shards.abort_handles.lock().unwrap().is_empty());
    assert_eq!(
        recorder
            .snapshot()
            .counters
            .get("bifrost_scribe_shard_abort_total"),
        Some(&1)
    );
    drop(tasks_guard);
    scribe.shards.close();
    scribe
        .shards
        .shutdown(std::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
}

/// The shard set owns exactly one bounded mailbox per configured shard.
///
/// # Panics
///
/// Panics when the mailbox count differs from the configured count.
#[test]
fn topology_has_one_mailbox_per_configured_shard() {
    let set = ScribeShardSet::<Item>::new(3);
    assert_eq!(set.len(), 3);
    assert!(!set.is_empty());
    assert_eq!(SHARD_COMMAND_CAPACITY, 256);
}

fn owner_key() -> SealKey {
    SealKey::new(
        DataTenantId::new_v7(),
        TableRef::new(BifrostNamespace::Bifrost, "owner-test"),
        crate::test_support::day_partition(2026, 7, 24),
    )
}

/// Queues `generation` unsubmitted under `binding`, owned by replay when
/// `replay_owned`.
fn queued_generation(
    generation: &Arc<ImmutableGeneration>,
    binding: crate::catalog::TenantTableBinding,
    replay_owned: bool,
) -> PendingGeneration {
    PendingGeneration {
        generation: Arc::clone(generation),
        binding,
        submitted: false,
        retry_scheduled: false,
        replay_response: None,
        replay_owned,
        successor: None,
    }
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

fn owner_batch() -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )])),
        vec![Arc::new(Int64Array::from(vec![1_i64]))],
    )
    .expect("owner batch")
}

/// Builds the same owner row with the managed event-time and row-ordinal
/// columns a stamped production batch carries into preprocessing and replay.
fn owner_prepared_batch() -> RecordBatch {
    let event_micros = NaiveDate::from_ymd_opt(2026, 7, 24)
        .and_then(|date| date.and_hms_opt(12, 0, 0))
        .expect("valid event timestamp")
        .and_utc()
        .timestamp_micros();
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("value", DataType::Int64, false),
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
        ])),
        vec![
            Arc::new(Int64Array::from(vec![1_i64])),
            Arc::new(TimestampMicrosecondArray::from(vec![event_micros]).with_timezone("UTC")),
            Arc::new(TimestampMicrosecondArray::from(vec![event_micros]).with_timezone("UTC")),
        ],
    )
    .expect("owner prepared batch")
}

fn owner_meta(key: &SealKey) -> ScribeAppendMeta {
    ScribeAppendMeta {
        batch_id: *uuid::Uuid::now_v7().as_bytes(),
        schema_fingerprint: [0; 32],
        data_digest: [0; 16],
        data_len: 0,
        payload_digest: [0; 16],
        payload_len: 0,
        slice_index: 0,
        slice_count: 1,
        rows_accepted: 1,
        wal_lsn_min: WalLsn::new(1),
        wal_lsn_max: WalLsn::new(1),
        seal_key: key.canonical_key(),
    }
}

/// Builds the staged member identity one completion fixture reports.
///
/// Completions carry staged evidence rather than a file-list key: what a
/// shard reconciles is the member its generation became durable as.
fn owner_staged_member(generation: u64) -> crate::scribe::assembly::StagedMemberId {
    crate::scribe::assembly::StagedMemberId::new(0, generation)
}

/// Builds one isolated owner whose mailbox handler can be exercised directly.
fn owner_for_completion_test(
    memtable: Memtable,
    wal: &Arc<WalWriter>,
    wal_handle: WalHandle,
    stream: StreamIdentity,
) -> ShardOwner {
    owner_for_completion_test_with_budget(memtable, wal, wal_handle, stream).0
}

/// Builds an isolated owner and returns its exact shared Scribe budget for fault setup.
fn owner_for_completion_test_with_budget(
    memtable: Memtable,
    wal: &Arc<WalWriter>,
    wal_handle: WalHandle,
    stream: StreamIdentity,
) -> (ShardOwner, crate::resources::ScribeResources) {
    let (owner, budget, _command_tx, _completion_tx, _pressure_tx) =
        owner_for_completion_test_with_channels(memtable, wal, wal_handle, stream);
    (owner, budget)
}

/// Starts a volume writer for one isolated test owner on the current
/// runtime; outside a runtime the writer is dropped, so a group submitted
/// to it is refused as closed.
fn test_volume() -> (VolumeSender, Option<tokio::task::JoinHandle<()>>) {
    let (volume, writer) = VolumeWriter::new();
    let task = Handle::try_current()
        .ok()
        .map(|runtime| runtime.spawn(writer.run()));
    (volume, task)
}

/// Builds an isolated owner and returns its command/completion mailbox sender.
fn owner_for_completion_test_with_channels(
    memtable: Memtable,
    wal: &Arc<WalWriter>,
    wal_handle: WalHandle,
    stream: StreamIdentity,
) -> (
    ShardOwner,
    crate::resources::ScribeResources,
    mpsc::Sender<ShardCommand>,
    mpsc::Sender<ShardCommand>,
    watch::Sender<Option<PressureSignal>>,
) {
    let (command_tx, receiver) = mpsc::channel(1);
    let completion_tx = command_tx.clone();
    let (pressure_tx, pressure_receiver) = watch::channel(None);
    let budget =
        crate::scribe::embedded_scribe_resources(crate::scribe::AdmissionConfig::default());
    let _ = wal;
    let wal_io = ScribeWalIoPool::new(1);
    let (volume, volume_task) = test_volume();
    let owner = ShardOwner {
        id: 0,
        receiver,
        pressure_receiver,
        scheduler: TenantTableRoundRobin::default(),
        shutting_down: false,
        wal_segments: WalSegmentsByKey::new(),
        synced_not_inserted: HashMap::new(),
        pending_generations: PendingGenerationsByKey::new(),
        rotation_cohorts: VecDeque::new(),
        wal_retained_bytes: crate::scribe::geometry::ScribeGeometry::default()
            .wal_retained_bytes(),
        freeze_limit_bytes: crate::scribe::admission::AdmissionConfig::default()
            .immutable_limit_bytes,
        replay_chunk: None,
        seal_retry: HashSet::new(),
        retained_generations: HashMap::new(),
        retained_commit_ambiguity: None,
        pipeline: GroupPipeline::default(),
        volume,
        memtable: Arc::new(memtable),
        persistence_cpu: ScribePersistenceCpuPool::new(1),
        ingress_cpu: ScribeIngressCpuPool::new(1),
        variant_layouts: Arc::default(),
        wal_io: wal_io.clone(),
        persistence: None,
        control_postgres: None,
        fence_operator: None,
        completion_tx: completion_tx.clone(),
        stream,
        cleanup: ScribeWalCleanup::new(wal_io.clone(), wal_handle.clone()),
        wal_handle,
        memory_ownership: ScribeOwnership::new(&budget).expect("memory ownership"),
        snapshot: Arc::new(Mutex::new(ShardMemtableSnapshot::default())),
        pending: Arc::new(AtomicUsize::new(0)),
        drained: Arc::new(Notify::new()),
        committed: Arc::default(),
        fail_next_retirement_release: false,
        volume_task,
        preparation_hold: None,
    };
    (owner, budget, command_tx, completion_tx, pressure_tx)
}

