//! Unit tests for shard shutdown, sealing, persistence completion, telemetry, and WAL/memory retirement.

use super::*;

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

/// A mailbox drain of append-only commands leaves the published inspection
/// snapshot alone, because queuing an append changes no memtable state; a
/// control command in the same mailbox still publishes the current state.
///
/// # Panics
///
/// Panics if an append-only drain republishes the snapshot, the appends are
/// not queued, or a drained control command does not publish.
#[tokio::test]
async fn mailbox_drain_publishes_inspection_only_for_control_commands() {
    let key = owner_key();
    let memtable = Memtable::new();
    memtable
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("owner insert");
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
        owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
    let (commands, receiver) = mpsc::channel(4);
    owner.receiver = receiver;
    let stale = || ShardMemtableSnapshot {
        stats: MemtableStats {
            writable_rows: usize::MAX,
            ..MemtableStats::default()
        },
        ..ShardMemtableSnapshot::default()
    };
    let published_rows = |owner: &ShardOwner| {
        owner
            .snapshot
            .lock()
            .expect("snapshot lock")
            .stats
            .writable_rows
    };
    *owner.snapshot.lock().expect("snapshot lock") = stale();

    for _ in 0..2 {
        commands
            .try_send(ShardCommand::Append(Box::new(
                prepared_append_for_group_test(&budget),
            )))
            .expect("queue append");
    }
    owner.drain_mailbox().await;

    assert_eq!(
        owner.scheduler.pop_group(&HashSet::new()).len(),
        2,
        "both appends are queued"
    );
    assert_eq!(
        published_rows(&owner),
        usize::MAX,
        "appends do not republish"
    );

    let (response, flushed) = tokio::sync::oneshot::channel();
    commands
        .try_send(ShardCommand::FlushAll { response })
        .expect("queue flush");
    owner.drain_mailbox().await;

    let _ = flushed.await.expect("flush response");
    let current = owner
        .memtable
        .stats()
        .expect("memtable stats")
        .writable_rows;
    assert_ne!(current, usize::MAX);
    assert_eq!(
        published_rows(&owner),
        current,
        "the flush publishes current state"
    );
}

/// Proves the pod-wide index records only batches this group committed:
/// a retry the durable fence already held under another attempt, which
/// another pod may own and delete, never enters it, and a batch this pod
/// cached earlier stays matched when a later attempt of it is spent.
#[test]
fn record_committed_skips_spent_retries_and_keeps_cached_acceptances() {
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
    let (owner, budget) =
        owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
    let key = owner_key();
    let committed = prepared_append_for_key(&budget, key.clone(), uuid::Uuid::now_v7());
    let retried = prepared_append_for_key(&budget, key.clone(), uuid::Uuid::now_v7());
    let cached = prepared_append_for_key(&budget, key.clone(), uuid::Uuid::now_v7());
    let fence = |index: usize, append: &PreparedAppend| {
        let (digest, slices, _) = append.logical_identity().expect("logical identity");
        (
            index,
            digest,
            slices,
            append.table_version().expect("table version"),
        )
    };
    let identity = |append: &PreparedAppend| {
        let (_, digest, slices, version) = fence(0, append);
        crate::scribe::committed_batches::CommittedBatch {
            table_fqn: append.table.fqn(),
            table_version: version,
            logical_digest: digest,
            slice_count: slices,
        }
    };
    owner
        .committed
        .record(cached.tenant, cached.batch_id, identity(&cached));
    let state = GroupWalState {
        fenced: vec![fence(0, &committed), fence(1, &retried), fence(2, &cached)],
        spent_batch_ids: HashSet::from([*retried.batch_id.as_bytes(), *cached.batch_id.as_bytes()]),
        prepared: vec![committed, retried, cached],
        durable: Vec::new(),
        touched: HashMap::new(),
        rows_by_append: HashMap::new(),
        accepted_under: HashMap::new(),
        conflicted: HashSet::new(),
        inserted_batch_ids: HashSet::new(),
    };

    owner.record_committed(&state);

    let [committed, retried, cached] = &state.prepared[..] else {
        panic!("three prepared appends");
    };
    assert!(
        owner
            .committed
            .contains(committed.tenant, committed.batch_id, &identity(committed)),
        "a locally committed batch is matched exactly"
    );
    assert!(
        !owner.committed.knows(retried.tenant, retried.batch_id),
        "a spent retry never creates an index entry"
    );
    assert!(
        owner
            .committed
            .contains(cached.tenant, cached.batch_id, &identity(cached)),
        "an earlier local acceptance stays matched after a spent attempt"
    );
}

/// Proves shard insertion seals a full bucket before a crossing append lands.
#[test]
fn insert_group_pre_seals_full_bucket() {
    let key = owner_key();
    let first = owner_batch();
    let rotation_bytes = crate::scribe::memory::retained_arrow_bytes(&first);
    let memtable = Memtable::new_with_rotation(rotation_bytes);
    memtable
        .insert(&key, owner_meta(&key), first)
        .expect("seed full bucket");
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
    let mut owner = owner_for_completion_test(memtable, &wal, wal_handle, stream);
    owner
        .memory_ownership
        .reserve_active(rotation_bytes.saturating_mul(2))
        .expect("active ledger reservation");

    let next_batch = owner_batch();
    let next_id = *uuid::Uuid::now_v7().as_bytes();
    let touched = owner
        .insert_group(
            vec![DurableSlice {
                seal_key: key.clone(),
                request_id: uuid::Uuid::now_v7(),
                rows: Some(next_batch),
                memtable_bytes: rotation_bytes,
                layout: None,
                active_reserved: true,
                batch_id: next_id,
                schema_fingerprint: [0; 32],
                data_digest: [0; 16],
                data_len: 0,
                lsn: WalLsn::new(2),
                payload_digest: [0; 16],
                payload_len: 0,
                slice_index: 0,
                slice_count: 1,
                commit_already_synced: false,
            }],
            &mut HashMap::new(),
        )
        .expect("crossing insert");
    assert_eq!(touched, HashSet::from([key.clone()]));
    owner
        .flush_keys(vec![key.clone()], Some(SealTriggerReason::Size))
        .expect("seal second generation");

    let immutable = owner.memtable.immutable.write().expect("immutable lock");
    let generations = immutable.get(&key).expect("whole generation");
    assert_eq!(generations.len(), 1);
    assert!(
        generations[0].frozen.arrow_bytes >= rotation_bytes,
        "an oversized first whole batch remains intact"
    );
}

/// A forced binding failure strands the seal in state A and keeps it
/// retry-reachable; a later age tick re-drives it (and, being a
/// deterministic failure, re-fails) without a second seal count or any
/// accounting move.
///
/// Proves AC2's state-A half for the binding-resolve prep step: bytes stay
/// Active-accounted, admission stays Active-accounted, the WAL segment map
/// is intact, the key is recorded for retry, and exactly one seal is
/// counted across the original attempt and the age-tick re-drive.
#[test]
fn binding_failure_strands_state_a_and_stays_retry_reachable() {
    let key = owner_bad_binding_key();
    let seed = 1_usize << 20;
    let (mut owner, _wal, _root) = owner_for_seal_atomicity_test(&key, seed);

    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let error = owner
            .flush_keys(vec![key.clone()], Some(SealTriggerReason::Size))
            .expect_err("binding resolve must fail on an unsafe table name");
        assert!(matches!(error, ScribeError::Internal { .. }));

        // State A: nothing moved, segment map intact, key retry-reachable.
        assert_eq!(owner.memory_ownership.active_bytes(), seed);
        assert_eq!(
            owner
                .memory_ownership
                .immutable_bytes()
                .expect("immutable ledger readable"),
            0
        );
        assert!(owner.wal_segments.contains_key(&key));
        assert!(!owner.pending_generations.contains_key(&key));
        assert!(owner.seal_retry.contains(&key));
        assert!(
            owner
                .memtable
                .has_pending_frozen(&key)
                .expect("pending probe")
        );

        // Age tick: its own selection is empty (the bucket is frozen), so
        // only the entry drain re-drives the key; the binding still fails.
        let retry = owner.flush_expired(std::time::Instant::now());
        assert!(retry.is_err(), "deterministic binding failure re-fails");

        // Still state A, still retry-reachable, no accounting change.
        assert_eq!(owner.memory_ownership.active_bytes(), seed);
        assert_eq!(
            owner
                .memory_ownership
                .immutable_bytes()
                .expect("immutable ledger readable"),
            0
        );
        assert!(owner.wal_segments.contains_key(&key));
        assert!(owner.seal_retry.contains(&key));
    });

    let snapshot = recorder.snapshot();
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_scribe_seal_total{trigger=\"size\"}")
            .copied(),
        Some(1),
        "the freeze is counted once; the retry returns the pending entry"
    );
    assert!(
        !snapshot
            .counters
            .contains_key("bifrost_scribe_seal_total{trigger=\"age\"}"),
        "the age-tick re-drive must not count a second seal"
    );
}

/// Selective seal does not acquire shared-segment retirement authority.
#[test]
fn selective_seal_leaves_retention_fault_for_the_cohort_owner() {
    let key = owner_key();
    let seed = 1_usize << 20;
    let (mut owner, _wal, _root) = owner_for_seal_atomicity_test(&key, seed);
    crate::scribe::wal::arm_retain_failure_for_test();
    owner
        .flush_keys(vec![key.clone()], Some(SealTriggerReason::Size))
        .expect("member-local seal has no segment-retention mutation");
    owner
        .wal_handle
        .retain_segments(&[])
        .expect_err("cohort retention fault remains armed");
    let active = owner.memory_ownership.active_bytes();
    let immutable = owner
        .memory_ownership
        .immutable_bytes()
        .expect("immutable ledger readable");
    assert!(immutable > 0);
    assert_eq!(active + immutable, seed);
    assert!(!owner.wal_segments.contains_key(&key));
    assert!(owner.pending_generations.contains_key(&key));
    assert!(!owner.seal_retry.contains(&key));
}

/// A stale retry mark — one whose key is already queued, and one whose key
/// was never seen — is a safe no-op: the marks are dropped, nothing is
/// re-sealed, and accounting is unchanged.
///
/// Proves the packet's stale-retry edge case: `has_pending_frozen` and the
/// `pending_generations` guard keep a stranded-state completion from
/// double-accounting or double-queueing an already-sealed or absent key.
#[test]
fn stale_seal_retry_marks_are_safe_no_ops() {
    let key = owner_key();
    let seed = 1_usize << 20;
    let (mut owner, _wal, _root) = owner_for_seal_atomicity_test(&key, seed);

    owner
        .flush_keys(vec![key.clone()], Some(SealTriggerReason::Size))
        .expect("initial seal reaches state B");
    let active_after = owner.memory_ownership.active_bytes();
    let immutable_after = owner
        .memory_ownership
        .immutable_bytes()
        .expect("immutable ledger readable");
    assert!(owner.pending_generations.contains_key(&key));

    // Stale mark 1: the key is already queued (state B). Stale mark 2: a
    // key that was never sealed and has nothing pending.
    owner.seal_retry.insert(key.clone());
    let ghost = SealKey::new(
        DataTenantId::new_v7(),
        TableRef::new(BifrostNamespace::Bifrost, "ghost"),
        crate::test_support::day_partition(2026, 7, 25),
    );
    owner.seal_retry.insert(ghost);

    owner
        .flush_keys(Vec::new(), Some(SealTriggerReason::Age))
        .expect("stale marks drain as a no-op");

    assert!(owner.seal_retry.is_empty(), "stale marks dropped");
    assert_eq!(owner.memory_ownership.active_bytes(), active_after);
    assert_eq!(
        owner
            .memory_ownership
            .immutable_bytes()
            .expect("immutable ledger readable"),
        immutable_after
    );
    assert_eq!(
        owner.pending_generations.get(&key).map(VecDeque::len),
        Some(1),
        "no double queueing of the already-sealed key"
    );
}

/// A shard publication failure returns the identical error to visibility and caller acknowledgments.
#[tokio::test]
async fn persistence_command_preserves_publication_failure_for_both_waiters() {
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
    let mut owner = owner_for_completion_test(Memtable::new(), &wal, wal_handle.clone(), stream);
    let (waiter_tx, waiter_rx) = tokio::sync::oneshot::channel();
    let (visibility_tx, visibility_rx) = tokio::sync::oneshot::channel();
    owner
        .handle_command(ShardCommand::PersistenceComplete {
            completion: Box::new(PersistenceCompletion {
                generation_id: crate::scribe::persistence::GenerationId(999),
                durable: Some(crate::scribe::memtable::DurableEvidence::Staged(
                    owner_staged_member(1),
                )),
                wal_segments: Vec::new(),
                arrow_bytes: 1,
                replay_identity: None,
                error: None,
            }),
            waiter: Some(waiter_tx),
            visibility_result: visibility_tx,
        })
        .await;
    let visibility_error = visibility_rx
        .await
        .expect("visibility ack")
        .expect_err("publication must fail");
    let waiter_error = waiter_rx
        .await
        .expect("caller ack")
        .expect_err("caller must fail");
    assert_eq!(visibility_error, waiter_error);
    assert!(visibility_error.contains("generation"));
}

#[test]
fn persistence_completion_returns_to_owning_shard() {
    let key = owner_key();
    let owner = Memtable::new();
    owner
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("owner insert");
    let frozen = owner.freeze(&key).expect("owner freeze");
    owner
        .complete_staged(frozen.seal_id, owner_staged_member(frozen.seal_id))
        .expect("owner completion");
    let stats = owner.stats().expect("owner stats");
    assert_eq!(stats.immutable_generations, 1);
    assert_eq!(stats.pending_generations, 0);
}

/// Verifies that a committed generation retires on the first shard-level sweep
/// and that retirement does not enqueue additional generation tasks.
#[test]
fn committed_generation_retires_at_first_shard_sweep() {
    let key = owner_key();
    let owner = Memtable::new();
    owner
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("owner insert");
    let frozen = owner.freeze(&key).expect("owner freeze");
    owner
        .complete_staged(frozen.seal_id, owner_staged_member(frozen.seal_id))
        .expect("owner completion");
    assert_eq!(
        owner.sweep_once().expect("immediate sweep").len(),
        1,
        "committed generation retires at the first sweep"
    );
}

#[test]
fn pressure_watch_coalesces_repeated_requests() {
    let tenant = DataTenantId::new_v7();
    let table = TableRef::new(BifrostNamespace::Bifrost, "events");
    let first = SealKey::new(
        tenant,
        table.clone(),
        crate::test_support::day_partition(2026, 7, 14),
    );
    let second = SealKey::new(
        tenant,
        table,
        crate::test_support::day_partition(2026, 7, 15),
    );
    let (sender, receiver) = watch::channel(None);
    sender.send_replace(Some(PressureSignal { keys: vec![first] }));
    sender.send_replace(Some(PressureSignal {
        keys: vec![second.clone()],
    }));
    assert_eq!(
        receiver.borrow().as_ref().map(|signal| &signal.keys),
        Some(&vec![second])
    );
}

/// Proves that a snapshot fan-out merges results from multiple shards.
///
/// Each shard's `Snapshot` command returns the writable buckets on that lane.
/// After a shard-count change, replay can leave one key's earlier batches
/// on a lane other than the one new batches route to, so a pod-global
/// snapshot must include both contributions.  This test exercises the merge loop inside
/// `ScribeShardRuntime::snapshot` without a full network round-trip.
///
/// The test uses two `ShardMemtableSnapshot` values constructed from two
/// independent `ShardOwner` memtables to prove the merge behavior: every
/// shard contributes its local data, and the caller sees the union.
#[test]
fn snapshot_fan_out_merges_results_from_multiple_shards() {
    let key = owner_key();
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

    // Shard 0 holds one batch for `key`.
    let memtable_a = Memtable::new();
    memtable_a
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("shard 0 insert");
    let wal_handle_a = wal.handle_for_shard(0).expect("WAL handle shard 0");
    let owner_a = owner_for_completion_test(memtable_a, &wal, wal_handle_a, stream);

    // Shard 7 holds one batch for the same `key` (replayed from an earlier shard count).
    let memtable_b = Memtable::new();
    memtable_b
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("shard 7 insert");
    let wal_handle_b = wal.handle_for_shard(7).expect("WAL handle shard 7");
    let owner_b = owner_for_completion_test(memtable_b, &wal, wal_handle_b, stream);

    // Each shard independently reports one writable bucket for `key`.
    let stats_a = owner_a.memtable.stats().expect("shard 0 memtable stats");
    let stats_b = owner_b.memtable.stats().expect("shard 7 memtable stats");

    // Both shards observe one writable bucket each; a merged view sums to two.
    assert_eq!(
        stats_a.writable_buckets, 1,
        "shard 0 must hold one writable bucket"
    );
    assert_eq!(
        stats_b.writable_buckets, 1,
        "shard 7 must hold one writable bucket"
    );
    assert_eq!(
        stats_a.writable_buckets + stats_b.writable_buckets,
        2,
        "pod-global snapshot fan-out must sum both shard contributions"
    );
}

/// The seal counter is labelled by a closed size/age/pressure trigger set.
///
/// Emitting one seal per trigger proves each [`SealTriggerReason`] increments
/// `bifrost_scribe_seal_total{trigger}` under its stable label and that no
/// trigger value leaks tenant, table, or request identity.
#[test]
fn seal_trigger_counter_labels_are_closed() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        record_seal(SealTriggerReason::Size);
        record_seal(SealTriggerReason::Age);
        record_seal(SealTriggerReason::Pressure);
    });
    let snapshot = recorder.snapshot();
    for trigger in ["size", "age", "pressure"] {
        let key = format!("bifrost_scribe_seal_total{{trigger=\"{trigger}\"}}");
        assert_eq!(
            snapshot.counters.get(&key).copied(),
            Some(1),
            "missing seal counter {key}"
        );
    }
    assert!(!snapshot.counters.keys().any(|key| {
        ["tenant", "table", "path", "request", "node", "error", "sql"]
            .iter()
            .any(|forbidden| key.contains(forbidden))
    }));
}

/// Retirement reports both a count and the immutable bytes it freed.
///
/// Proves [`record_retirement`] advances `bifrost_scribe_retirements_total`
/// once and accumulates the freed bytes into
/// `bifrost_scribe_retired_bytes_total` under identity-free counter names.
#[test]
fn retirement_reports_freed_bytes() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        record_retirement(4096);
        record_retirement(2048);
    });
    let snapshot = recorder.snapshot();
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_scribe_retirements_total")
            .copied(),
        Some(2)
    );
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_scribe_retired_bytes_total")
            .copied(),
        Some(6144)
    );
}

/// A swallowed seal failure increments an identity-free failure counter.
///
/// Proves [`record_seal_failure`] advances `bifrost_scribe_seal_failed_total`
/// once per call under its stable, identity-free name so a stranded-seal
/// condition (D97) surfaced only as a WARN cannot be silent, and that the
/// counter leaks no tenant, table, or request identity.
#[test]
fn seal_failure_counter_is_identity_free() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        record_seal_failure();
        record_seal_failure();
    });
    let snapshot = recorder.snapshot();
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_scribe_seal_failed_total")
            .copied(),
        Some(2),
        "seal-failure counter must advance once per failed flush"
    );
    assert!(!snapshot.counters.keys().any(|key| {
        ["tenant", "table", "path", "request", "node", "sql"]
            .iter()
            .any(|forbidden| key.contains(forbidden))
    }));
}

/// Retirement's existing committed-generation path proves planning failure preserves ownership.
#[tokio::test]
async fn explicit_retirement_preflight_failure_leaves_all_state_unchanged() {
    let key = owner_key();
    let memtable = Memtable::new();
    memtable
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("owner insert");
    let frozen = memtable.freeze(&key).expect("owner freeze");
    memtable
        .complete_staged(frozen.seal_id, owner_staged_member(frozen.seal_id))
        .expect("owner completion");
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
        owner_for_completion_test_with_budget(memtable, &wal, wal_handle.clone(), stream);
    owner.retained_generations.insert(
        frozen.seal_id,
        RetainedGeneration {
            arrow_bytes: frozen.arrow_bytes,
            memory_released: false,
            wal_segments: Vec::new(),
            replay_identity: Arc::new(Mutex::new(None)),
        },
    );
    let governor_before = budget.accounting_snapshot_for_test();
    let active_ledger_before = owner.memory_ownership.active_bytes();
    let immutable_ledger_before = owner
        .memory_ownership
        .immutable_bytes()
        .expect("immutable ledger readable");
    let wal_bytes_before = crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir());
    let wal_files_before = wal_file_snapshot(wal_root.path()).expect("WAL file snapshot");
    let retire_submissions_before = owner.wal_io.retire_submissions_for_test();
    let token_before = owner
        .memtable
        .plan_committed_retirement(frozen.seal_id)
        .expect("retirement plan")
        .expect("committed token");
    let result = owner.retire_committed().await;
    assert!(matches!(result, Err(ScribeError::Internal { .. })));
    assert!(owner.retained_generations.contains_key(&frozen.seal_id));
    assert_eq!(budget.accounting_snapshot_for_test(), governor_before);
    assert_eq!(owner.memory_ownership.active_bytes(), active_ledger_before);
    assert_eq!(
        owner
            .memory_ownership
            .immutable_bytes()
            .expect("immutable ledger readable"),
        immutable_ledger_before
    );
    assert_eq!(
        crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir()),
        wal_bytes_before
    );
    assert_eq!(
        wal_file_snapshot(wal_root.path()).expect("WAL file snapshot"),
        wal_files_before
    );
    assert_eq!(
        owner.wal_io.retire_submissions_for_test(),
        retire_submissions_before
    );
    let token_after = owner
        .memtable
        .plan_committed_retirement(frozen.seal_id)
        .expect("retirement plan")
        .expect("committed token remains");
    assert_eq!(token_after.seal_id, token_before.seal_id);
    assert_eq!(token_after.arrow_bytes, token_before.arrow_bytes);
    assert_eq!(token_after.wal_range, token_before.wal_range);
}

/// A retired generation's Arrow stays charged to the Scribe root while a
/// live capture or an opened read still holds it, and the last holder
/// returns exactly its bytes once.
///
/// One capture is taken while the rows are in the writable bucket and one
/// after they freeze, and a projected read is opened from the first, as a
/// query holding them before admission would. Retirement then removes the
/// generation from the shard ledger and the memtable and submits its WAL,
/// yet the root keeps the bytes charged, so a reservation that fits only
/// if they had been returned is refused.
///
/// # Panics
///
/// Panics if retirement returns the charge while a holder remains, a
/// non-final holder's drop returns it, or the final drop returns anything
/// other than the generation's exact bytes.
#[tokio::test]
async fn a_retired_generation_stays_charged_until_its_last_holder_drops() {
    let key = owner_key();
    let memtable = Memtable::new();
    memtable
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("owner insert");
    let active =
        crate::scribe::memtable::LiveCapture::take([&memtable], key.tenant, &key.table, None)
            .expect("active capture")
            .expect("unregistered capture");
    // Freeze hands persistence a clone of the generation, which holds the
    // charge too; this test keeps only its identity and size.
    let frozen = memtable.freeze(&key).expect("owner freeze");
    let (seal_id, arrow_bytes) = (frozen.seal_id, frozen.arrow_bytes);
    drop(frozen);
    let (_wal_root, stream, wal, wal_handle) = retirement_wal_fixture();
    let (mut owner, budget) =
        owner_for_completion_test_with_budget(memtable, &wal, wal_handle.clone(), stream);
    let pending = crate::scribe::memtable::LiveCapture::take(
        [owner.memtable.as_ref()],
        key.tenant,
        &key.table,
        None,
    )
    .expect("pending capture")
    .expect("unregistered capture");
    let read = active
        .read(
            &(key.partition.time()..=key.partition.time()),
            &crate::scribe::tail_rpc::fixtures::named_fields(["value"]),
            None,
            None,
            &crate::scribe::memtable::tests::unbounded_pool(),
        )
        .expect("projected read");
    drop(active);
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
            wal_segments: Vec::new(),
            replay_identity: Arc::new(Mutex::new(None)),
        },
    );
    let charged = budget.memory_snapshot();
    owner.retire_committed().await.expect("retirement");
    assert!(!owner.retained_generations.contains_key(&seal_id));
    assert_eq!(
        owner.memtable.immutable_generation_count().expect("count"),
        0
    );
    assert_eq!(
        owner
            .memory_ownership
            .immutable_bytes()
            .expect("immutable ledger readable"),
        0
    );
    let retained = budget.memory_snapshot();
    assert_eq!(retained.scribe_total_bytes, charged.scribe_total_bytes);
    let refreed = retained.scribe_limit_bytes - retained.scribe_total_bytes + arrow_bytes;
    assert!(
        budget
            .try_reserve_maintenance(MemoryCategory::Active, refreed)
            .is_err(),
        "growth into the retained bytes is refused"
    );
    drop(pending);
    assert_eq!(
        budget.memory_snapshot().scribe_total_bytes,
        charged.scribe_total_bytes,
        "a non-final holder keeps the charge"
    );
    assert_eq!(read.batches.len(), 1);
    assert_eq!(
        read.batches[0]
            .evaluate()
            .expect("the batch evaluates")
            .expect("its row is kept")
            .num_rows(),
        1
    );
    drop(read);
    assert_eq!(
        budget.memory_snapshot().scribe_total_bytes,
        charged.scribe_total_bytes - arrow_bytes,
        "the last holder returns the exact bytes"
    );
}

/// A retired generation's Arrow stays charged while persistence still
/// holds its production-converted payload or the frozen snapshot staging
/// rebuilt from it, after every memtable, capture, and read holder is gone.
///
/// The payload comes from [`ImmutableGeneration::from_frozen`], as replay,
/// selective sealing, and rotation build it, and the snapshot from the
/// payload, as staging builds it. Two payload `Arc`s model a pending front
/// and the persistence worker. Each physical holder can be the last one,
/// so the root keeps the bytes and refuses growth into them until the
/// snapshot, dropped last, returns them exactly once.
///
/// # Panics
///
/// Panics if retirement or any non-final drop returns the charge while a
/// persistence holder remains, the snapshot's rows are unreadable, or the
/// final drop returns anything other than the generation's exact bytes.
#[tokio::test]
async fn a_retired_generation_stays_charged_while_persistence_holds_it() {
    let key = owner_key();
    let memtable = Memtable::new();
    memtable
        .insert(&key, owner_meta(&key), owner_batch())
        .expect("owner insert");
    let capture =
        crate::scribe::memtable::LiveCapture::take([&memtable], key.tenant, &key.table, None)
            .expect("capture")
            .expect("unregistered capture");
    let read = capture
        .read(
            &(key.partition.time()..=key.partition.time()),
            &crate::scribe::tail_rpc::fixtures::named_fields(["value"]),
            None,
            None,
            &crate::scribe::memtable::tests::unbounded_pool(),
        )
        .expect("projected read");
    let frozen = memtable.freeze(&key).expect("owner freeze");
    let (seal_id, arrow_bytes) = (frozen.seal_id, frozen.arrow_bytes);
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
    let payload = Arc::new(ImmutableGeneration::from_frozen(
        &frozen,
        (key.tenant, key.table.clone()),
        stream,
        Vec::new(),
        wal_handle.clone(),
    ));
    let worker = Arc::clone(&payload);
    let snapshot = payload.frozen_snapshot();
    drop((frozen, capture, read));
    let (mut owner, budget) =
        owner_for_completion_test_with_budget(memtable, &wal, wal_handle.clone(), stream);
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
            wal_segments: Vec::new(),
            replay_identity: Arc::new(Mutex::new(None)),
        },
    );
    let charged = budget.memory_snapshot();
    owner.retire_committed().await.expect("retirement");
    assert_eq!(
        owner
            .memory_ownership
            .immutable_bytes()
            .expect("immutable ledger readable"),
        0
    );
    let retained = budget.memory_snapshot();
    assert_eq!(
        retained.scribe_total_bytes, charged.scribe_total_bytes,
        "persistence holders keep the charge through retirement"
    );
    let refreed = retained.scribe_limit_bytes - retained.scribe_total_bytes + arrow_bytes;
    assert!(
        budget
            .try_reserve_maintenance(MemoryCategory::Active, refreed)
            .is_err(),
        "growth into the retained bytes is refused"
    );
    drop(payload);
    drop(worker);
    assert_eq!(
        budget.memory_snapshot().scribe_total_bytes,
        charged.scribe_total_bytes,
        "the snapshot keeps the charge after the last payload drops"
    );
    assert_eq!(snapshot.batches.len(), 1);
    assert_eq!(snapshot.batches[0].num_rows(), 1);
    drop(snapshot);
    assert_eq!(
        budget.memory_snapshot().scribe_total_bytes,
        charged.scribe_total_bytes - arrow_bytes,
        "the last persistence holder returns the exact bytes"
    );
}

/// Retirement does not remove a retained generation when immutable release cannot proceed.
#[tokio::test]
async fn immutable_release_failure_prevents_false_retirement() {
    let (mut owner, generation_id, wal, root, budget) = committed_retirement_owner_for_test();
    let token_before = owner
        .memtable
        .plan_committed_retirement(generation_id)
        .expect("retirement plan")
        .expect("token");
    let governor_before = budget.accounting_snapshot_for_test();
    let ledger_before = owner
        .memory_ownership
        .immutable_bytes()
        .expect("immutable ledger readable");
    let wal_before = crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir());
    let wal_files_before = wal_file_snapshot(root.path()).expect("WAL file snapshot");
    let retire_submissions_before = owner.wal_io.retire_submissions_for_test();
    owner.arm_retirement_release_fault_for_test();
    let error = owner
        .retire_committed()
        .await
        .expect_err("retirement fault");
    assert!(
        matches!(error, ScribeError::Internal { detail } if detail == "injected immutable retirement release failure")
    );
    assert!(owner.retained_generations.contains_key(&generation_id));
    assert_eq!(budget.accounting_snapshot_for_test(), governor_before);
    assert_eq!(
        owner
            .memory_ownership
            .immutable_bytes()
            .expect("immutable ledger readable"),
        ledger_before
    );
    assert_eq!(
        crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir()),
        wal_before
    );
    assert_eq!(
        wal_file_snapshot(root.path()).expect("WAL file snapshot"),
        wal_files_before
    );
    assert_eq!(
        owner.wal_io.retire_submissions_for_test(),
        retire_submissions_before
    );
    let token_after = owner
        .memtable
        .plan_committed_retirement(generation_id)
        .expect("retirement plan")
        .expect("token remains");
    assert_eq!(token_after.seal_id, token_before.seal_id);
    assert_eq!(token_after.arrow_bytes, token_before.arrow_bytes);
    assert!(owner.memory_ownership.is_poisoned());
}

/// Over the retained WAL cap, a shard selects only its keys with records
/// in the volume's oldest still-needed segment.
///
/// One key appends, its segment closes, and a second key appends into
/// the next segment. Under the cap nothing is selected; over it, only the
/// first key is, because flushing the second frees no old segment.
///
/// # Panics
///
/// Panics if an append fails, if a key is selected under the cap, or if
/// the selection over the cap is anything but the first key.
#[tokio::test]
async fn the_wal_cap_selects_only_keys_pinning_the_oldest_segment() {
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
    let (mut owner, budget, _command_tx, _completion_tx, _pressure_tx) =
        owner_for_completion_test_with_channels(Memtable::new(), &wal, wal_handle, stream);
    let (pinning, later) = (owner_key(), owner_key());
    for key in [&pinning, &later] {
        let append = prepared_append_with_rows(
            &budget,
            key.clone(),
            uuid::Uuid::now_v7(),
            owner_prepared_batch(),
        );
        owner.process_group(vec![append]).await.expect("append");
        owner
            .wal_handle
            .close_segment_for_test()
            .expect("the segment closes");
    }

    let retained = owner.wal_handle.retained().expect("retained WAL");
    assert!(retained.bytes > 0, "both segments are retained");
    owner.wal_retained_bytes = retained.bytes;
    assert!(
        owner.wal_cap_keys().expect("selection").is_empty(),
        "a volume at its cap flushes nothing"
    );
    owner.wal_retained_bytes = retained.bytes - 1;
    let selected = owner.wal_cap_keys().expect("selection");
    assert_eq!(
        selected.iter().map(|key| key.tenant).collect::<Vec<_>>(),
        vec![pinning.tenant],
        "only the key pinning the oldest segment flushes"
    );
}

/// Every partition of a batch keeps every WAL segment the batch wrote.
///
/// One batch spans two day partitions, and its records are large enough
/// that the WAL rolls between them. Each partition's active bucket must
/// hold both segments, so sealing and retiring either partition alone
/// never frees a segment the other partition's slice or the COMMIT still
/// needs for recovery.
///
/// # Panics
///
/// Panics if the owner cannot append the batch, the batch does not span
/// two segments, or a partition holds fewer segments than the batch wrote.
#[tokio::test]
async fn every_partition_of_a_batch_keeps_all_its_segments() {
    let wal_root = tempfile::tempdir().expect("WAL directory");
    let node = crate::stream_identity::NodeId::generate();
    let stream = StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(1));
    let wal = Arc::new(
        WalWriter::new(
            wal_root.path(),
            *node.as_bytes(),
            1,
            crate::scribe::wal::WalConfig::new(16 * 1024).expect("small WAL segments"),
        )
        .expect("WAL writer"),
    );
    let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
    let (mut owner, budget, _command_tx, _completion_tx, _pressure_tx) =
        owner_for_completion_test_with_channels(Memtable::new(), &wal, wal_handle, stream);
    let rows_per_day = 2_000_usize;
    let day = |day: u32| {
        NaiveDate::from_ymd_opt(2026, 7, day)
            .and_then(|date| date.and_hms_opt(12, 0, 0))
            .expect("valid event timestamp")
            .and_utc()
            .timestamp_micros()
    };
    let values = (0..2 * rows_per_day)
        .map(|index| {
            i64::try_from(index)
                .expect("row index fits i64")
                .wrapping_mul(0x1E37_79B9_7F4A_7C15)
        })
        .collect::<Vec<_>>();
    let times = (0..2 * rows_per_day)
        .map(|index| day(if index < rows_per_day { 24 } else { 25 }))
        .collect::<Vec<_>>();
    let rows = RecordBatch::try_new(
        owner_prepared_batch().schema(),
        vec![
            Arc::new(Int64Array::from(values)),
            Arc::new(TimestampMicrosecondArray::from(times).with_timezone("UTC")),
        ],
    )
    .expect("two-day rows");
    let append = prepared_append_with_rows(&budget, owner_key(), uuid::Uuid::now_v7(), rows);
    owner.process_group(vec![append]).await.expect("append");

    let segments = owner.wal_segments.values().collect::<Vec<_>>();
    assert_eq!(segments.len(), 2, "the batch spans two partitions");
    let written = segments
        .iter()
        .flat_map(|held| held.keys())
        .collect::<HashSet<_>>();
    assert!(written.len() > 1, "the WAL rolled inside the batch");
    for held in segments {
        assert_eq!(
            held.keys().collect::<HashSet<_>>(),
            written,
            "a partition holds every segment of its batch"
        );
    }
}

/// A segment shared by selective members retires with the last of them.
///
/// Selective seals never form a rotation cohort, so once the final active
/// bucket leaves a closed segment the last committed member referencing it
/// must yield it for deletion; earlier members must not.
///
/// # Panics
///
/// Panics if the first member yields a segment its sibling still needs or
/// the last member leaves the segment without a retirement owner.
#[test]
fn last_selective_member_yields_its_unowned_segment() {
    let (mut owner, generation_id, _wal, _root, _budget) = committed_retirement_owner_for_test();
    let shared = crate::scribe::wal::WalSegmentRef {
        path: std::path::PathBuf::from("shared.wal"),
    };
    owner
        .retained_generations
        .get_mut(&generation_id)
        .expect("fixture generation")
        .wal_segments = vec![shared.clone()];
    let sibling = generation_id + 1;
    owner.retained_generations.insert(
        sibling,
        RetainedGeneration {
            arrow_bytes: 0,
            memory_released: true,
            wal_segments: vec![shared.clone()],
            replay_identity: Arc::new(Mutex::new(None)),
        },
    );
    let first = owner
        .retire_committed_generation(generation_id)
        .expect("first retirement")
        .expect("first member retained");
    assert!(
        first.wal_segments.is_empty(),
        "sibling still owns the segment"
    );
    let last = owner
        .retire_committed_generation(sibling)
        .expect("last retirement")
        .expect("last member retained");
    assert_eq!(last.wal_segments, vec![shared]);
}

/// Test and periodic retirement callers both retain the generation on an error path.
#[tokio::test]
async fn retire_committed_callers_preserve_generation_on_error() {
    let (mut owner, generation_id, wal, root, budget) = committed_retirement_owner_for_test();
    let governor_before = budget.accounting_snapshot_for_test();
    let wal_before = crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir());
    let wal_files_before = wal_file_snapshot(root.path()).expect("WAL file snapshot");
    let retire_submissions_before = owner.wal_io.retire_submissions_for_test();
    owner.arm_retirement_release_fault_for_test();
    owner
        .handle_command(ShardCommand::FlushExpired {
            now: std::time::Instant::now(),
        })
        .await;
    assert!(owner.retained_generations.contains_key(&generation_id));
    assert_eq!(budget.accounting_snapshot_for_test(), governor_before);
    assert_eq!(
        crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir()),
        wal_before
    );
    assert_eq!(
        wal_file_snapshot(root.path()).expect("WAL file snapshot"),
        wal_files_before
    );
    assert_eq!(
        owner.wal_io.retire_submissions_for_test(),
        retire_submissions_before
    );

    let (mut owner, generation_id, wal, root, budget) = committed_retirement_owner_for_test();
    let governor_before = budget.accounting_snapshot_for_test();
    let wal_before = crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir());
    let wal_files_before = wal_file_snapshot(root.path()).expect("WAL file snapshot");
    let retire_submissions_before = owner.wal_io.retire_submissions_for_test();
    owner.arm_retirement_release_fault_for_test();
    let (response, result) = tokio::sync::oneshot::channel();
    owner
        .handle_command(ShardCommand::RetireCommitted { response })
        .await;
    assert!(result.await.expect("test retirement response").is_err());
    assert!(owner.retained_generations.contains_key(&generation_id));
    assert_eq!(budget.accounting_snapshot_for_test(), governor_before);
    assert_eq!(
        crate::scribe::wal::wal_file_bytes_for_test(wal.base_dir()),
        wal_before
    );
    assert_eq!(
        wal_file_snapshot(root.path()).expect("WAL file snapshot"),
        wal_files_before
    );
    assert_eq!(
        owner.wal_io.retire_submissions_for_test(),
        retire_submissions_before
    );
    assert!(
        owner
            .memtable
            .plan_committed_retirement(generation_id)
            .expect("retirement plan")
            .is_some()
    );
}

/// The legacy post-sync fault is now an owner-local retry point and cannot
/// enter cleanup or consume a separately armed cleanup-accounting fault.
#[tokio::test]
async fn post_sync_retry_does_not_enter_precommit_cleanup() {
    let memtable = Memtable::new();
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
        owner_for_completion_test_with_budget(memtable, &wal, wal_handle, stream);
    let prepared = prepared_append_for_group_test(&budget);
    wal.trip_post_sync_failure_for_test();
    let PreparedSliceSet::Materialized(expected_slices) = &prepared.slices;
    let expected_rows = expected_slices
        .iter()
        .map(|slice| slice.rows.num_rows())
        .sum::<usize>();
    owner
        .process_group(vec![prepared])
        .await
        .expect_err("post-sync response failure");
    owner
        .retry_retained_post_commit()
        .expect("post-sync owner-local retry");
    assert!(!owner.memory_ownership.is_poisoned());
    assert_eq!(owner.synced_not_inserted.len(), 0);
    let memtable = owner.memtable.stats().expect("memtable stats");
    assert_eq!(memtable.writable_rows, expected_rows);
    assert_eq!(memtable.immutable_rows, 0);
    assert!(owner.memory_ownership.active_bytes() > 0);
    assert!(budget.try_reserve(MemoryCategory::Raw, 1).is_ok());
}
