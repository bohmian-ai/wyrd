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
        spent_batch_ids: HashSet::from([
            *retried.batch_id.as_bytes(),
            *cached.batch_id.as_bytes(),
        ]),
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
                usage: None,
                estimated_ingress_bytes: 0,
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

/// A seal key whose table name is unsafe, so `TenantTableBinding::resolve`
/// fails deterministically — the forced binding-failure fixture.
fn owner_bad_binding_key() -> SealKey {
    SealKey::new(
        DataTenantId::new_v7(),
        TableRef::new(BifrostNamespace::Bifrost, "bad/name"),
        crate::test_support::day_partition(2026, 7, 24),
    )
}

/// Builds a `persistence: Some` owner seeded for seal-path atomicity tests.
///
/// The memtable holds one writable bucket for `key`; the ledger and
/// admission are pre-charged with `active_seed` Active bytes so the
/// accounting move is observable via [`ScribeOwnership::active_bytes`] /
/// [`ScribeOwnership::immutable_bytes`] and the admission snapshot; and
/// `wal_segments` holds an entry for `key` so the segment-map lifecycle
/// (removed only after retention success) is assertable. Returns the WAL
/// writer and temp directory so the caller keeps them alive.
fn owner_for_seal_atomicity_test(
    key: &SealKey,
    active_seed: usize,
) -> (ShardOwner, Arc<WalWriter>, tempfile::TempDir) {
    let memtable = Memtable::new();
    memtable
        .insert(key, owner_meta(key), owner_batch())
        .expect("seed writable bucket");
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
    owner.persistence = Some(Arc::new(
        crate::scribe::persistence::PersistenceRuntime::empty_for_test(),
    ));
    owner.wal_segments.insert(key.clone(), HashMap::new());
    owner
        .memory_ownership
        .reserve_active(active_seed)
        .expect("seed active ledger");
    (owner, wal, wal_root)
}

/// Builds one owner with a committed retained generation and matching immutable ownership.
///
/// The fixture seeds admission and ledger ownership from the same Scribe
/// budget so retirement preflight succeeds before a post-preflight fault is
/// armed. Returning the budget lets callers snapshot every governor counter.
fn committed_retirement_owner_for_test() -> (
    ShardOwner,
    u64,
    Arc<WalWriter>,
    tempfile::TempDir,
    crate::resources::ScribeResources,
) {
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
    owner
        .memory_ownership
        .reserve_immutable(frozen.arrow_bytes)
        .expect("immutable ledger ownership");
    owner
        .memory_ownership
        .preflight_release_immutable(frozen.arrow_bytes)
        .expect("immutable ledger preflight");
    owner.retained_generations.insert(
        frozen.seal_id,
        RetainedGeneration {
            arrow_bytes: frozen.arrow_bytes,
            memory_released: false,
            wal_segments: Vec::new(),
            replay_identity: Arc::new(Mutex::new(None)),
        },
    );
    (owner, frozen.seal_id, wal, wal_root, budget)
}

/// Builds one real prepared append with reservations owned by `budget`.
///
/// The lease is resized to the exact prepared bytes after preprocessing,
/// matching the ingress charge made before `process_group` owns the append.
fn prepared_append_for_group_test(
    budget: &crate::resources::ScribeResources,
) -> PreparedAppend {
    prepared_append_for_key(budget, owner_key(), uuid::Uuid::now_v7())
}

/// Builds one real prepared append for an exact key and batch identity.
///
/// Crash/retry tests need the same tenant, table, and batch ID across two
/// owner lifetimes; every other field matches
/// [`prepared_append_for_group_test`].
///
/// # Panics
///
/// Panics if `budget` cannot reserve the item or the prepared bytes, or
/// preprocessing rejects the fixed owner batch.
fn prepared_append_for_key(
    budget: &crate::resources::ScribeResources,
    key: SealKey,
    batch_id: uuid::Uuid,
) -> PreparedAppend {
    prepared_append_with_rows(budget, key, batch_id, owner_prepared_batch())
}

/// Builds one real prepared append of `rows` for an exact key and batch identity.
///
/// # Panics
///
/// Panics if `budget` cannot reserve the item or the prepared bytes, or
/// preprocessing rejects `rows`.
fn prepared_append_with_rows(
    budget: &crate::resources::ScribeResources,
    key: SealKey,
    batch_id: uuid::Uuid,
    rows: RecordBatch,
) -> PreparedAppend {
    let initial_bytes = 1024 * 1024;
    let reservation = crate::scribe::admission::AdmissionController::with_config_and_memory(
        crate::scribe::admission::AdmissionConfig::default(),
        budget.clone(),
    )
    .try_reserve("owner-test")
    .expect("in-flight admission");
    let memory = budget
        .try_reserve_ingress(MemoryCategory::Raw, initial_bytes)
        .expect("ingress memory");
    let mut prepared = crate::scribe::preprocess::prepare_append(
        crate::scribe::preprocess::AdmittedAppend {
            batch_id,
            request_id: uuid::Uuid::now_v7(),
            ingested_at_micros: 0,
            rows: crate::scribe::preprocess::AdmittedRows::Projected(rows),
            measured_wire_bytes: initial_bytes,
            reservation,
            memory,
            tenant: key.tenant,
            table: key.table,
            partition_scheme: crate::catalog::PartitionScheme::time_only(
                crate::catalog::TimeAxis::new("event_time", key.partition.time().granularity()),
            ),
            queued_at: std::time::Instant::now(),
            durable_ack: None,
            profile: Arc::default(),
        },
        &crate::scribe::preprocess::EncoderContexts::default(),
    )
    .expect("prepared append");
    let prepared_bytes = prepared.prepared_bytes;
    prepared
        .memory
        .as_mut()
        .expect("prepared lease")
        .resize_ingress(prepared_bytes)
        .expect("prepared bytes fit the test budget");
    prepared
}

/// Builds one ACK-observed group for exact batch identities under `key`.
///
/// Returns the appends and, in the same order, the receivers their durable
/// ACKs are delivered on, so a crash/retry test can prove which batches
/// acknowledged.
///
/// # Panics
///
/// Panics under the same conditions as [`prepared_append_for_key`].
fn acked_group_for_key(
    budget: &crate::resources::ScribeResources,
    key: &SealKey,
    batch_ids: &[uuid::Uuid],
) -> (
    Vec<PreparedAppend>,
    Vec<
        tokio::sync::oneshot::Receiver<
            Result<crate::scribe::preprocess::DurableCompletion, ScribeError>,
        >,
    >,
) {
    batch_ids
        .iter()
        .map(|batch_id| {
            let mut append = prepared_append_for_key(budget, key.clone(), *batch_id);
            let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
            append.durable_ack = Some(ack_tx);
            (append, ack_rx)
        })
        .unzip()
}

/// Replays `wal`'s directory into `owner` exactly as startup recovery does.
///
/// The production replay lane streams every recorded lane to the one sender
/// while this test drives the owner's own command loop, so replayed
/// generations pass through the real fence and memtable path.
///
/// # Panics
///
/// Panics if replay fails or finishes without a completed stream.
async fn replay_into_owner(
    owner: &mut ShardOwner,
    wal: &Arc<WalWriter>,
    stream: StreamIdentity,
    command_tx: mpsc::Sender<ShardCommand>,
    budget: &crate::resources::ScribeResources,
) {
    let shard_senders = vec![command_tx];
    let replay_lane = ScribeWalIoPool::new(1);
    let replay = replay_lane.submit(ScribeWalIoOp::ReplayDirectoryStream {
        path: wal.base_dir().to_path_buf(),
        wal: Arc::clone(wal),
        recovery_stream: stream,
        shard_senders,
        memory: budget.clone(),
        cancelled: Arc::new(AtomicBool::new(false)),
        fences: None,
    });
    tokio::pin!(replay);
    let replayed = loop {
        tokio::select! {
            result = &mut replay => break result,
            Some(command) = owner.receiver.recv() => {
                owner.handle_command(command).await;
            }
        }
    };
    assert!(matches!(
        replayed.expect("replay"),
        ScribeWalIoResult::ReplayStreamCompleted { .. }
    ));
}

/// Lists deterministic relative WAL file paths and lengths beneath one test root.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when a WAL test directory cannot be
/// enumerated or one file's metadata cannot be read.
fn wal_file_snapshot(
    root: &std::path::Path,
) -> Result<Vec<(std::path::PathBuf, u64)>, ScribeError> {
    /// Recursively appends file-relative entries for one WAL snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a directory, entry, metadata,
    /// or relative path cannot be read while walking the test WAL root.
    fn visit(
        root: &std::path::Path,
        directory: &std::path::Path,
        files: &mut Vec<(std::path::PathBuf, u64)>,
    ) -> Result<(), ScribeError> {
        for entry in std::fs::read_dir(directory).map_err(|error| ScribeError::Internal {
            detail: format!("WAL snapshot directory read failed: {error}"),
        })? {
            let entry = entry.map_err(|error| ScribeError::Internal {
                detail: format!("WAL snapshot directory entry failed: {error}"),
            })?;
            let path = entry.path();
            let metadata = entry.metadata().map_err(|error| ScribeError::Internal {
                detail: format!("WAL snapshot metadata read failed: {error}"),
            })?;
            if metadata.is_dir() {
                visit(root, &path, files)?;
            } else if metadata.is_file() {
                let relative =
                    path.strip_prefix(root)
                        .map_err(|error| ScribeError::Internal {
                            detail: format!("WAL snapshot relative path failed: {error}"),
                        })?;
                files.push((relative.to_path_buf(), metadata.len()));
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    visit(root, root, &mut files)?;
    files.sort_unstable();
    Ok(files)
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

/// Builds the immutable generation paired with one frozen owner bucket.
fn owner_generation(
    key: &SealKey,
    frozen: &crate::scribe::memtable::FrozenMemtable,
    stream: StreamIdentity,
    wal: WalHandle,
) -> Arc<ImmutableGeneration> {
    Arc::new(ImmutableGeneration {
        table_key: (key.tenant, key.table.clone()),
        seal_key: key.clone(),
        generation_id: crate::scribe::persistence::GenerationId(frozen.seal_id),
        stream,
        wal_lsn_min: WalLsn::new(1),
        wal_lsn_max: WalLsn::new(1),
        wal_segments: Vec::new(),
        wal,
        rows: frozen.batches.clone(),
        schema: Arc::clone(&frozen.schema),
        append_metas: frozen.metas.clone(),
        row_count: frozen.row_count(),
        arrow_bytes: frozen.arrow_bytes,
        charge: Arc::clone(&frozen.charge),
        replay_identity: std::sync::Mutex::new(None),
        opened_at: frozen.opened_at,
        closed_at: frozen.closed_at,
        shard_id: frozen.shard_id,
        usage: frozen.usage.clone(),
        oldest_usage_at_micros: frozen.oldest_usage_at_micros,
    })
}

/// The real shard command returns visibility success only after publishing and advancing FIFO ownership.
#[tokio::test]
async fn accepted_batches_are_serialized_then_inserted_without_regeneration() {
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
    let (mut owner, _budget) =
        owner_for_completion_test_with_budget(memtable, &wal, wal_handle.clone(), stream);
    owner.pending_generations.insert(
        key.clone(),
        VecDeque::from([PendingGeneration {
            generation: Arc::clone(&generation),
            binding: crate::catalog::TenantTableBinding::resolve((
                key.tenant,
                key.table.clone(),
            ))
            .expect("binding"),
            submitted: true,
            retry_scheduled: false,
            replay_response: None,
            replay_owned: false,
            successor: None,
        }]),
    );
    let (waiter_tx, waiter_rx) = tokio::sync::oneshot::channel();
    let (visibility_tx, visibility_rx) = tokio::sync::oneshot::channel();
    owner
        .handle_command(ShardCommand::PersistenceComplete {
            completion: Box::new(PersistenceCompletion {
                generation_id: generation.generation_id,
                durable: Some(crate::scribe::memtable::DurableEvidence::Staged(
                    owner_staged_member(1),
                )),
                wal_segments: Vec::new(),
                arrow_bytes: generation.arrow_bytes,
                replay_identity: None,
                error: None,
            }),
            waiter: Some(waiter_tx),
            visibility_result: visibility_tx,
        })
        .await;
    assert_eq!(visibility_rx.await.expect("visibility ack"), Ok(()));
    assert_eq!(waiter_rx.await.expect("caller ack"), Ok(()));
    assert!(!owner.pending_generations.contains_key(&key));
    assert!(owner.retained_generations.contains_key(&frozen.seal_id));
    assert_eq!(
        owner
            .memtable
            .stats()
            .expect("memtable stats")
            .pending_generations,
        0
    );
}

/// Owner rows on July `day`, 2026, with one Variant column `attrs` parsed from `json`.
fn owner_variant_batch(day: u32, json: &[&str]) -> RecordBatch {
    let event_micros = NaiveDate::from_ymd_opt(2026, 7, day)
        .and_then(|date| date.and_hms_opt(12, 0, 0))
        .expect("valid event timestamp")
        .and_utc()
        .timestamp_micros();
    let text: arrow::array::ArrayRef = Arc::new(arrow::array::StringArray::from(json.to_vec()));
    let attrs: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&text)
        .expect("valid JSON")
        .into();
    let attrs = arrow::compute::cast(&attrs, &wyrd_types::variant::variant_storage_type())
        .expect("Variant storage casts to the stored shape");
    let rows = i64::try_from(json.len()).expect("test row count fits i64");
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
            wyrd_types::variant::variant_field("attrs", true),
        ])),
        vec![
            Arc::new(Int64Array::from_iter_values(0..rows)),
            Arc::new(
                TimestampMicrosecondArray::from(vec![event_micros; json.len()])
                    .with_timezone("UTC"),
            ),
            Arc::new(
                TimestampMicrosecondArray::from(vec![event_micros; json.len()])
                    .with_timezone("UTC"),
            ),
            attrs,
        ],
    )
    .expect("owner Variant batch")
}

/// The `attrs` values of every readable row of `key`'s table, as JSON, and whether any
/// retained batch of the table holds `attrs` shredded.
fn readable_attrs(memtable: &Memtable, key: &SealKey) -> Vec<String> {
    let mut values = Vec::new();
    for readable in memtable
        .readable_batches(key.tenant, &key.table)
        .expect("readable rows")
    {
        if readable.partition_day != key.partition.time() {
            continue;
        }
        let attrs = readable.batch.column_by_name("attrs").expect("attrs");
        assert_eq!(
            attrs.data_type(),
            &wyrd_types::variant::variant_storage_type(),
            "capture reads the logical Variant storage"
        );
        let json = parquet_variant_compute::variant_to_json(attrs).expect("Variant JSON");
        values.extend(json.iter().map(|value| value.expect("non-null").to_owned()));
    }
    values
}

/// The `attrs` values, as JSON, of the rows a capture of `key`'s partition
/// returns under the SQL `filter`, planned over `logical`; each batch must
/// come back in the logical Variant storage.
fn filtered_attrs(
    memtable: &Memtable,
    key: &SealKey,
    logical: &arrow::datatypes::SchemaRef,
    filter: &str,
) -> Vec<String> {
    let context = datafusion::prelude::SessionContext::new();
    let df_schema =
        datafusion::common::DFSchema::try_from(Arc::clone(logical)).expect("logical schema");
    let predicate = context
        .create_physical_expr(
            context
                .parse_sql_expr(filter, &df_schema)
                .expect("filter parses"),
            &df_schema,
        )
        .expect("filter plans");
    let pruning =
        crate::scan_sizing::BatchPruning::try_new(logical, predicate).expect("pruning plans");
    let capture =
        crate::scribe::memtable::LiveCapture::take([memtable], key.tenant, &key.table, None)
            .expect("locks")
            .expect("no registry to wait on");
    let day = key.partition.time();
    let read = capture
        .read(
            &(day..=day),
            logical.fields(),
            Some(&pruning),
            None,
            &crate::scribe::memtable::tests::unbounded_pool(),
        )
        .expect("capture reads");
    let mut values = Vec::new();
    for readable in read.evaluated().expect("batches evaluate") {
        let attrs = readable.batch.column_by_name("attrs").expect("attrs");
        assert_eq!(
            attrs.data_type(),
            &wyrd_types::variant::variant_storage_type(),
            "a filtered capture reads the logical Variant storage"
        );
        let json = parquet_variant_compute::variant_to_json(attrs).expect("Variant JSON");
        values.extend(json.iter().map(|value| value.expect("non-null").to_owned()));
    }
    values
}

/// A one-row batch tagging which planned conversion produced it.
fn conversion_output(tag: i64) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![Field::new("tag", DataType::Int64, false)]));
    RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![tag]))])
        .expect("tag batch")
}

/// A planned conversion of append `append` reserving `reserve` bytes.
fn planned_conversion(
    append: usize,
    reserve: usize,
    job: impl FnOnce() -> Result<RecordBatch, ScribeError> + Send + 'static,
) -> PlannedConversion {
    PlannedConversion {
        append,
        reserve,
        replaces: 0,
        job: Box::new(job),
    }
}

/// The tags of converted batches, in the order they were returned.
fn conversion_tags(converted: &[(RecordBatch, usize)]) -> Vec<i64> {
    converted
        .iter()
        .map(|(rows, _)| {
            rows.column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("tag column")
                .value(0)
        })
        .collect()
}

/// Bound on how long a conversion test job waits for its partner, so a
/// scheduler that never overlaps them fails instead of hanging.
const PARTNER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// A full window of conversions runs at once, never more, and their rows
/// return in plan order.
///
/// The first [`CONVERSION_WINDOW`] jobs each wait until all of them have
/// started, so they finish only if the whole window overlaps; the job past
/// the window may start only after one of them ends.
#[tokio::test]
async fn conversions_overlap_a_full_window_and_return_in_plan_order() {
    let budget = crate::resources::ScribeResources::for_test();
    let lane = ScribeIngressCpuPool::new(CONVERSION_WINDOW + 1);
    let mut prepared: Vec<_> = (0..CONVERSION_WINDOW)
        .map(|_| prepared_append_for_group_test(&budget))
        .collect();
    let started = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let job = |tag: i64, waits_for_window: bool| {
        let started = Arc::clone(&started);
        let running = Arc::clone(&running);
        let peak = Arc::clone(&peak);
        move || {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            started.fetch_add(1, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + PARTNER_WAIT;
            let overlapped = !waits_for_window
                || loop {
                    if started.load(Ordering::SeqCst) >= CONVERSION_WINDOW {
                        break true;
                    }
                    if std::time::Instant::now() >= deadline {
                        break false;
                    }
                    std::thread::yield_now();
                };
            running.fetch_sub(1, Ordering::SeqCst);
            if overlapped {
                Ok(conversion_output(tag))
            } else {
                Err(ScribeError::Internal {
                    detail: format!("conversion {tag} never overlapped its window"),
                })
            }
        }
    };
    let tags: Vec<i64> = (0..=CONVERSION_WINDOW)
        .map(|tag| i64::try_from(tag).expect("a small tag fits in i64"))
        .collect();
    let planned = tags
        .iter()
        .map(|&tag| {
            let index = usize::try_from(tag).expect("tag is a small index");
            let append = if index < CONVERSION_WINDOW { index } else { 0 };
            planned_conversion(append, 1024, job(tag, index < CONVERSION_WINDOW))
        })
        .collect();

    let converted = run_conversions(&lane, &mut prepared, planned)
        .await
        .expect("overlapping conversions succeed");

    assert_eq!(conversion_tags(&converted), tags);
    assert_eq!(
        peak.load(Ordering::SeqCst),
        CONVERSION_WINDOW,
        "at most one window of conversions runs at once"
    );
}

/// An optional second conversion that finds the lane full waits and runs
/// after the first instead of refusing the group, and is not counted as
/// lane saturation.
#[tokio::test]
async fn a_full_lane_falls_back_to_sequential_conversion() {
    let budget = crate::resources::ScribeResources::for_test();
    let lane = ScribeIngressCpuPool::new_with_capacity(2, 1);
    let mut prepared = vec![prepared_append_for_group_test(&budget)];
    let planned = vec![
        planned_conversion(0, 1024, || Ok(conversion_output(0))),
        planned_conversion(0, 1024, || Ok(conversion_output(1))),
    ];

    let converted = run_conversions(&lane, &mut prepared, planned)
        .await
        .expect("sequential fallback succeeds");

    assert_eq!(conversion_tags(&converted), [0, 1]);
    assert_eq!(lane.snapshot().saturation_events, 0);
}

/// An optional conversion whose reservation the root cannot admit beside
/// the running one waits for it, then runs alone.
#[tokio::test]
async fn a_tight_root_falls_back_to_sequential_conversion() {
    let budget = crate::resources::ScribeResources::for_test();
    let lane = ScribeIngressCpuPool::new(4);
    let mut prepared = vec![prepared_append_for_group_test(&budget)];
    let reserve = budget.limit_bytes() / 5 * 3;
    let running = Arc::new(AtomicUsize::new(0));
    let overlapped = Arc::new(AtomicBool::new(false));
    let job = |tag: i64| {
        let running = Arc::clone(&running);
        let overlapped = Arc::clone(&overlapped);
        move || {
            if running.fetch_add(1, Ordering::SeqCst) > 0 {
                overlapped.store(true, Ordering::SeqCst);
            }
            running.fetch_sub(1, Ordering::SeqCst);
            Ok(conversion_output(tag))
        }
    };
    let planned = vec![
        planned_conversion(0, reserve, job(0)),
        planned_conversion(0, reserve, job(1)),
    ];

    let converted = run_conversions(&lane, &mut prepared, planned)
        .await
        .expect("sequential fallback succeeds");

    assert_eq!(conversion_tags(&converted), [0, 1]);
    assert!(
        !overlapped.load(Ordering::SeqCst),
        "the root never held both reservations"
    );
}

/// A failed conversion fails the group only after every started
/// conversion finished, starts no further conversion, returns the
/// earliest failure, and leaves every root holding exactly what it held
/// before its conversions; the rows a conversion finished after the
/// failure are dropped with its reservation.
///
/// The oldest conversion fails once the whole window has started, and
/// the others finish only after it failed, so the conversion past the
/// window could start only after the failure was observed.
#[tokio::test]
async fn a_failed_conversion_awaits_started_ones_and_releases_their_reservations() {
    let budget = crate::resources::ScribeResources::for_test();
    let lane = ScribeIngressCpuPool::new(CONVERSION_WINDOW + 1);
    let mut prepared: Vec<_> = (0..CONVERSION_WINDOW)
        .map(|_| prepared_append_for_group_test(&budget))
        .collect();
    let held: Vec<usize> = prepared
        .iter()
        .map(|append| append.memory.as_ref().expect("root").bytes())
        .collect();
    let prepared_bytes = budget.category_bytes(MemoryCategory::Prepared);
    let started = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicUsize::new(0));
    let past_window_ran = Arc::new(AtomicBool::new(false));
    let wait_until = |flag: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + PARTNER_WAIT;
        while !flag() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
    };
    let mut planned = vec![planned_conversion(0, 4096, {
        let started = Arc::clone(&started);
        let failed = Arc::clone(&failed);
        move || {
            started.fetch_add(1, Ordering::SeqCst);
            wait_until(&|| started.load(Ordering::SeqCst) >= CONVERSION_WINDOW);
            failed.store(true, Ordering::SeqCst);
            Err(ScribeError::Internal {
                detail: "first conversion failed".to_owned(),
            })
        }
    })];
    for append in 1..CONVERSION_WINDOW {
        let started = Arc::clone(&started);
        let failed = Arc::clone(&failed);
        let finished = Arc::clone(&finished);
        planned.push(planned_conversion(append, 4096, move || {
            started.fetch_add(1, Ordering::SeqCst);
            wait_until(&|| failed.load(Ordering::SeqCst));
            finished.fetch_add(1, Ordering::SeqCst);
            Ok(conversion_output(1))
        }));
    }
    planned.push(planned_conversion(0, 4096, {
        let ran = Arc::clone(&past_window_ran);
        move || {
            ran.store(true, Ordering::SeqCst);
            Ok(conversion_output(2))
        }
    }));

    let refused = run_conversions(&lane, &mut prepared, planned).await;

    assert!(
        matches!(&refused, Err(ScribeError::Internal { detail }) if detail == "first conversion failed"),
        "the earliest failure fails the group: {refused:?}"
    );
    assert_eq!(
        finished.load(Ordering::SeqCst),
        CONVERSION_WINDOW - 1,
        "every started conversion was awaited"
    );
    assert!(
        !past_window_ran.load(Ordering::SeqCst),
        "no conversion starts after a failure"
    );
    let settled: Vec<usize> = prepared
        .iter()
        .map(|append| append.memory.as_ref().expect("root").bytes())
        .collect();
    assert_eq!(settled, held, "every conversion reservation is released");
    assert_eq!(
        budget.category_bytes(MemoryCategory::Prepared),
        prepared_bytes,
        "no converted rows stay charged after the group fails"
    );
}

/// Cancelling a group while its conversion runs leaves the original rows
/// the job owns charged, beside its reservation, after the prepared
/// append's root is gone.
#[tokio::test]
async fn a_cancelled_group_keeps_its_converting_rows_charged() {
    let budget = crate::resources::ScribeResources::for_test();
    let lane = ScribeIngressCpuPool::new(4);
    let mut prepared = vec![prepared_append_for_group_test(&budget)];
    let originals = prepared[0].memory.as_ref().expect("root").bytes();
    let before = budget.category_bytes(MemoryCategory::Prepared);
    let reserve = 4096;
    let (started, job_started) = tokio::sync::oneshot::channel::<()>();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let planned = vec![PlannedConversion {
        append: 0,
        reserve,
        replaces: originals,
        job: Box::new(move || {
            let _ = started.send(());
            let _ = released.recv_timeout(PARTNER_WAIT);
            Ok(conversion_output(0))
        }),
    }];

    let mut conversion = Box::pin(run_conversions(&lane, &mut prepared, planned));
    tokio::select! {
        finished = conversion.as_mut() => panic!("the conversion ended before cancellation: {finished:?}"),
        _ = job_started => {}
    }
    drop(conversion);
    drop(prepared);

    assert_eq!(
        budget.category_bytes(MemoryCategory::Prepared),
        before + reserve,
        "the running job's originals and reservation stay charged"
    );
    let _ = release.send(());
}

/// A generation keeps the layout it opened with; only a later generation
/// is shredded, while the WAL keeps canonical identity and memory settles.
///
/// The cold generation opens canonical. Installing a learned layout does
/// not change it: a later append to the same seal key stays canonical. A
/// new seal key of the same table definition opens a generation that pins
/// the learned layout, so its retained rows are shredded, yet every WAL
/// slice keeps the canonical fingerprint and digest preprocessing
/// computed. Capture reads exact logical values from both generations,
/// and once each group settles the only Scribe memory left is the active
/// rows the memtable retains. A capture filtered by a Variant path or by a
/// plain Variant predicate returns exactly the matching shredded rows,
/// reconstructed.
#[tokio::test]
async fn generation_layout_binding_keeps_canonical_wal_and_bounded_memory() {
    let (_wal_root, stream, wal, wal_handle) = retirement_wal_fixture();
    let (mut owner, budget) =
        owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
    let cold = owner_key();
    let json = [r#"{"a":1}"#, r#"{"a":2,"b":"x"}"#];
    let rows = owner_variant_batch(24, &json);
    let logical = rows.schema();

    let append =
        prepared_append_with_rows(&budget, cold.clone(), uuid::Uuid::now_v7(), rows.clone());
    owner.process_group(vec![append]).await.expect("cold group");
    let open = || unreachable!("the cold generation is open");
    assert!(
        owner
            .memtable
            .generation_layout(&cold, open)
            .expect("bucket lookup")
            .is_none(),
        "a cold process opens a canonical generation"
    );
    assert_group_memory_settled(&owner, &budget);

    install_learned_layout(&owner, &budget, &cold, &rows);

    let late =
        prepared_append_with_rows(&budget, cold.clone(), uuid::Uuid::now_v7(), rows.clone());
    let late_wal = wal_identity(&late);
    owner.process_group(vec![late]).await.expect("late group");
    assert!(
        owner
            .memtable
            .generation_layout(&cold, open)
            .expect("bucket lookup")
            .is_none(),
        "a refresh never changes an open generation"
    );
    assert_group_memory_settled(&owner, &budget);

    let fresh = SealKey::new(
        cold.tenant,
        cold.table.clone(),
        crate::test_support::day_partition(2026, 7, 25),
    );
    let next = prepared_append_with_rows(
        &budget,
        fresh.clone(),
        uuid::Uuid::now_v7(),
        owner_variant_batch(25, &json),
    );
    let next_wal = wal_identity(&next);
    assert_eq!(
        next_wal
            .iter()
            .map(|(schema, _)| *schema)
            .collect::<Vec<_>>(),
        late_wal
            .iter()
            .map(|(schema, _)| *schema)
            .collect::<Vec<_>>(),
        "both generations' WAL slices carry one logical fingerprint"
    );
    owner
        .process_group(vec![next])
        .await
        .expect("learned group");
    let pinned = owner
        .memtable
        .generation_layout(&fresh, || None)
        .expect("bucket lookup")
        .expect("the open new generation pins the learned layout");
    let cached = owner
        .variant_layouts
        .get(fresh.tenant, &fresh.table, fresh.table_version)
        .expect("cached layout");
    assert!(Arc::ptr_eq(&pinned, &cached));
    assert_group_memory_settled(&owner, &budget);

    assert_eq!(readable_attrs(&owner.memtable, &fresh), json);
    assert_eq!(
        filtered_attrs(&owner.memtable, &fresh, &logical, "attrs ->> 'b' = 'x'"),
        [json[1]]
    );
    assert_eq!(
        filtered_attrs(&owner.memtable, &fresh, &logical, "attrs ->> 'a' = '1'"),
        [json[0]]
    );
    assert_eq!(
        filtered_attrs(&owner.memtable, &fresh, &logical, "attrs IS NOT NULL"),
        json
    );
    assert!(
        filtered_attrs(&owner.memtable, &fresh, &logical, "attrs ->> 'b' = 'y'").is_empty()
    );
    assert_eq!(
        readable_attrs(&owner.memtable, &cold),
        [json.as_slice(), json.as_slice()].concat()
    );

    assert_generation_layouts(&owner.memtable, &fresh, &cold, &logical, &next_wal);
}

/// Each WAL slice's logical schema fingerprint and data digest, in order.
fn wal_identity(
    append: &PreparedAppend,
) -> Vec<([u8; 32], crate::tables::identity::ContentDigest)> {
    let PreparedSliceSet::Materialized(slices) = &append.slices;
    slices
        .iter()
        .map(|slice| {
            (
                slice.wal_append.schema_fingerprint,
                slice.wal_append.logical_data_digest,
            )
        })
        .collect()
}

/// Asserts a processed group left no prepared or raw bytes and that the
/// owner's active ledger matches the root's active category.
///
/// # Panics
///
/// Panics when any of those charges diverge.
fn assert_group_memory_settled(owner: &ShardOwner, budget: &crate::resources::ScribeResources) {
    assert_eq!(budget.category_bytes(MemoryCategory::Prepared), 0);
    assert_eq!(budget.category_bytes(MemoryCategory::Raw), 0);
    assert_eq!(
        owner.memory_ownership.active_bytes(),
        budget.category_bytes(MemoryCategory::Active),
    );
}

/// Learns a shredding layout from `rows` and installs it for `key`'s
/// table definition.
///
/// # Panics
///
/// Panics when the sample cannot be offered or does not shred `attrs`.
fn install_learned_layout(
    owner: &ShardOwner,
    budget: &crate::resources::ScribeResources,
    key: &SealKey,
    rows: &RecordBatch,
) {
    let logical = rows.schema();
    let mut sampler = iceberg::writer::file_writer::variant_shredding::VariantSampler::new(
        &logical,
        crate::parquet::writer_properties::BIFROST_VARIANT_SHREDDING,
        0,
        &[rows.num_rows()],
    );
    sampler.offer(rows, &[0, 0], 0).expect("sample offer");
    let learned = sampler.layout();
    assert!(!learned.is_unshredded(), "the sample shreds `attrs`");
    owner.variant_layouts.install(
        budget,
        (key.tenant, key.table.clone(), key.table_version),
        Arc::clone(&logical),
        learned,
    );
}

/// Asserts the `fresh` generation retains shredded rows under its
/// canonical WAL identity and the `cold` generation stays canonical.
///
/// # Panics
///
/// Panics when either generation cannot freeze or retains another layout
/// or WAL identity.
fn assert_generation_layouts(
    memtable: &Memtable,
    fresh: &SealKey,
    cold: &SealKey,
    logical: &arrow::datatypes::SchemaRef,
    next_wal: &[([u8; 32], crate::tables::identity::ContentDigest)],
) {
    let retained = memtable.freeze(fresh).expect("freeze fresh");
    assert_eq!(
        retained.schema, *logical,
        "the generation's schema is logical"
    );
    for batch in retained.batches.iter() {
        assert_ne!(
            batch
                .schema()
                .field_with_name("attrs")
                .expect("attrs")
                .data_type(),
            &wyrd_types::variant::variant_storage_type(),
            "the new generation retains shredded rows"
        );
    }
    for meta in &retained.metas {
        assert!(
            next_wal.iter().any(|(schema, digest)| {
                *schema == meta.schema_fingerprint && *digest == meta.data_digest
            }),
            "the retained slice keeps its canonical WAL identity"
        );
    }
    let canonical = memtable.freeze(cold).expect("freeze cold");
    for batch in canonical.batches.iter() {
        assert_eq!(
            batch.schema(),
            *logical,
            "the cold generation stays canonical"
        );
    }
}

/// An injected failure after WAL/SQL durability retains the same material
/// owner, retries on the serial shard, and acknowledges only after the
/// original Arrow buffers are visible from the memtable snapshot; that
/// retried ACK still reports the batch's first commit.
#[tokio::test]
async fn post_commit_insertion_failure_retries_without_black_hole_or_early_ack() {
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
    let mut append = prepared_append_for_group_test(&budget);
    let PreparedSliceSet::Materialized(slices) = &append.slices;
    let original_buffer = slices[0].rows.column(0).to_data().buffers()[0].as_ptr();
    let expected_rows = slices
        .iter()
        .map(|slice| slice.rows.num_rows())
        .sum::<usize>();
    let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel();
    append.durable_ack = Some(ack_tx);
    wal.trip_post_sync_failure_for_test();
    assert!(matches!(
        ack_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    owner
        .process_group(vec![append])
        .await
        .expect_err("injected post-COMMIT response must not acknowledge");
    assert!(matches!(
        ack_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    owner
        .retry_retained_post_commit()
        .expect("same-owner retry");
    let completion = ack_rx
        .await
        .expect("visible success response")
        .expect("visible insertion succeeds");
    assert_eq!(
        completion.rows,
        u64::try_from(expected_rows).expect("test row count fits u64")
    );
    assert!(
        completion.first_commit,
        "the retried insertion is the batch's first commit"
    );
    let visible = owner.memtable.stats().expect("query-visible rows");
    assert_eq!(
        visible.writable_rows + visible.immutable_rows,
        expected_rows
    );
    assert_ne!(original_buffer, std::ptr::null());
    assert!(!owner.memory_ownership.is_poisoned());
}

/// One multi-batch group submits two record writes and one sync.
///
/// Every batch's SLICE records reach the WAL lane in one operation and
/// every COMMIT record in a second, both before the single distinct-segment
/// sync, so the WAL lane sees the same three submissions per group no
/// matter how many batches the group carries.
///
/// # Panics
///
/// Panics if the isolated owner cannot be built, the group fails, or the
/// WAL lane observes any other write or sync count.
#[tokio::test]
async fn group_commit_writes_and_syncs_once() {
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
    let group = (0..3)
        .map(|_| prepared_append_for_group_test(&budget))
        .collect::<Vec<_>>();

    owner.process_group(group).await.expect("group commits");

    assert_eq!(owner.wal_io.write_submissions_for_test(), 2);
    assert_eq!(owner.wal_io.sync_submissions_for_test(), 1);
}

/// A retained batch ID reused with other rows refuses only that batch.
///
/// The contradictory copy learns [`ScribeError::BatchConflict`] and
/// writes nothing, while the unrelated batch grouped beside it commits,
/// so one writer's contradiction never fails or stalls its neighbours.
///
/// # Panics
///
/// Panics if the isolated owner cannot be built, a group fails, an ACK is
/// missing or wrong, or the contradictory rows become visible.
#[tokio::test]
async fn contradictory_retained_batch_refuses_only_itself() {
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
    let key = owner_key();
    let reused = uuid::Uuid::now_v7();
    owner
        .process_group(vec![prepared_append_for_key(&budget, key.clone(), reused)])
        .await
        .expect("original commits");
    let original = owner_prepared_batch();
    let other_rows = RecordBatch::try_new(
        original.schema(),
        vec![
            Arc::new(Int64Array::from(vec![2_i64])),
            Arc::clone(original.column(1)),
            Arc::clone(original.column(2)),
        ],
    )
    .expect("contradictory rows");
    let mut contradictory = prepared_append_with_rows(&budget, key.clone(), reused, other_rows);
    let (conflict_tx, conflict_rx) = tokio::sync::oneshot::channel();
    contradictory.durable_ack = Some(conflict_tx);
    let mut neighbour = prepared_append_for_key(&budget, key, uuid::Uuid::now_v7());
    let (neighbour_tx, neighbour_rx) = tokio::sync::oneshot::channel();
    neighbour.durable_ack = Some(neighbour_tx);
    let writes = owner.wal_io.write_submissions_for_test();

    owner
        .process_group(vec![contradictory, neighbour])
        .await
        .expect("the neighbour's group commits");

    assert!(matches!(
        conflict_rx.await.expect("conflict delivered"),
        Err(ScribeError::BatchConflict)
    ));
    assert!(
        neighbour_rx
            .await
            .expect("neighbour ACK delivered")
            .expect("neighbour commits")
            .first_commit
    );
    assert_eq!(owner.wal_io.write_submissions_for_test(), writes + 2);
    let visible = owner.memtable.stats().expect("query-visible rows");
    assert_eq!(visible.writable_rows + visible.immutable_rows, 2);
    assert_eq!(budget.category_bytes(MemoryCategory::Prepared), 0);
    assert_eq!(budget.category_bytes(MemoryCategory::Raw), 0);
}

/// A batch resent while its original is still queued commits once.
///
/// A client retry reuses the batch ID, so both copies can be queued before
/// either is visible. The scheduler closes the group at the resent copy,
/// and the owner's next group absorbs it through the memtable identity: the
/// rows are visible once, both copies acknowledge with the same row count,
/// only the original reports a first commit, and the unrelated batch in the
/// first group commits beside it.
///
/// # Panics
///
/// Panics if the isolated owner cannot be built, a group fails, an ACK is
/// missing, the copies share a group, or the visible rows or first-commit
/// reports diverge.
#[tokio::test]
async fn same_batch_resent_before_commit_lands_in_a_later_group_and_commits_once() {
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
    let key = owner_key();
    let resent = uuid::Uuid::now_v7();
    let (appends, acks) =
        acked_group_for_key(&budget, &key, &[resent, uuid::Uuid::now_v7(), resent]);
    for append in appends {
        assert!(
            !owner
                .handle_command(ShardCommand::Append(Box::new(append)))
                .await
        );
    }

    let mut group_sizes = Vec::new();
    while !owner.scheduler.is_empty() {
        let group = owner.scheduler.pop_group(&HashSet::new());
        group_sizes.push(group.len());
        owner.process_group(group).await.expect("group commits");
    }
    assert_eq!(
        group_sizes,
        [2, 1],
        "the resent copy closes the first group"
    );

    let mut completions = Vec::new();
    for ack in acks {
        completions.push(ack.await.expect("ACK delivered").expect("batch commits"));
    }
    assert_eq!(completions[0].rows, completions[2].rows);
    assert_eq!(
        completions
            .iter()
            .map(|c| c.first_commit)
            .collect::<Vec<_>>(),
        [true, true, false],
        "only the original copy of a resent batch is its first commit"
    );
    let visible = owner.memtable.stats().expect("query-visible rows");
    assert_eq!(
        u64::try_from(visible.writable_rows + visible.immutable_rows)
            .expect("test row count fits u64"),
        completions[0].rows + completions[1].rows
    );
}

/// A crash after the group COMMIT sync but before the last fence restores
/// nothing, and the producer's retry writes every batch once.
///
/// An uncommitted row holds the third batch's fence key, so the real owner
/// syncs all three COMMIT records and blocks inside the group's one fence
/// transaction. Dropping the owner there is the crash: no ACK was delivered
/// and, because the group's fences commit together, none is durable. A
/// next-epoch owner replays the same WAL against `PostgreSQL` and restores
/// none of the never-accepted attempts; a retry of the same IDs
/// acknowledges every batch and holds each row once. A third-epoch owner
/// then replays both attempts' WAL against the same `PostgreSQL` fences
/// and restores each accepted batch once: the retry's records are the
/// fenced ones, and the first attempt's still restore nothing.
///
/// # Panics
///
/// Panics if the fixture cannot start, the group does not block on the last
/// fence, any ACK precedes the crash, replay fails, the first replay
/// restores a row, the retry does not hold each row once, the retry leaves
/// a batch unfenced, or the second replay does not restore each accepted
/// batch exactly once.
/// Holds a fence key for `batch_id` in an open transaction, drives
/// `owner.process_group(group)` until Postgres reports a blocked lock wait,
/// then drops the owner and aborts its volume writer to simulate a crash
/// between WAL sync and fence commit.
async fn crash_owner_while_fence_blocked(
    superuser: &sqlx::PgPool,
    key: &SealKey,
    node: crate::stream_identity::NodeId,
    blocked_batch_id: uuid::Uuid,
    mut owner: ShardOwner,
    group: Vec<PreparedAppend>,
) {
    let mut blocker = superuser.begin().await.expect("fence blocker");
    sqlx::query(
        "INSERT INTO vala.scribe_batch_commits (data_tenant_id, logical_table_fqn, batch_id, \
         slice_set_digest, slice_count, wal_node_id, wal_writer_epoch, wal_shard_id, \
         wal_segment_sequence, wal_lsn_min, wal_lsn_max, request_id, ingested_at) \
         VALUES ($1, $2, $3, $4, 1, $5, 1, 0, 0, 0, 0, $6, statement_timestamp())",
    )
    .bind(key.tenant.as_uuid())
    .bind(key.table.fqn())
    .bind(blocked_batch_id)
    .bind([0_u8; 16].as_slice())
    .bind(node.as_uuid())
    .bind(uuid::Uuid::now_v7())
    .execute(&mut *blocker)
    .await
    .expect("hold the last fence key");
    let last_fence_blocked = async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                 WHERE NOT l.granted AND a.datname = current_database()",
            )
            .fetch_one(superuser)
            .await
            .expect("lock wait probe");
            if waiting > 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        result = owner.process_group(group) => panic!("group must block on its last fence: {result:?}"),
        waited = tokio::time::timeout(std::time::Duration::from_secs(30), last_fence_blocked) => {
            waited.expect("last fence blocks on the held key");
        }
    }
    let volume = owner.volume_task.take().expect("the owner's volume writer");
    drop(owner);
    volume.abort();
    let _ = volume.await;
    blocker.rollback().await.expect("release the fence key");
}

#[tokio::test]
async fn group_commit_crash_between_sync_and_fence_restores_nothing() {
    let database = wyrd_dev_fixtures::pg::PgFixture::start()
        .await
        .expect("Postgres fixture");
    let superuser = database.superuser_pool().expect("superuser pool");
    let postgres = Arc::new(database.vala_postgres().clone());
    let key = SealKey::new(
        database.data_tenant_id(),
        TableRef::new(BifrostNamespace::Bifrost, "owner-test"),
        crate::test_support::day_partition(2026, 7, 24),
    );
    let batch_ids: [uuid::Uuid; 3] = std::array::from_fn(|_| uuid::Uuid::now_v7());
    let wal_root = tempfile::tempdir().expect("WAL directory");
    let node = crate::stream_identity::NodeId::generate();
    let open_owner = |epoch: i64| {
        let stream = StreamIdentity::new(node, crate::stream_identity::WriterEpoch::new(epoch));
        let wal = Arc::new(
            WalWriter::new(
                wal_root.path(),
                *node.as_bytes(),
                epoch,
                crate::scribe::wal::WalConfig::default(),
            )
            .expect("WAL writer"),
        );
        let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
        let (mut owner, budget, command_tx, _completion_tx, _pressure_tx) =
            owner_for_completion_test_with_channels(Memtable::new(), &wal, wal_handle, stream);
        owner.control_postgres = Some(Arc::clone(&postgres));
        owner.fence_operator = Some(database.operator_pool().clone());
        (owner, budget, command_tx, wal, stream)
    };

    let (owner, budget, _command_tx, _wal, _stream) = open_owner(1);
    let (group, acks) = acked_group_for_key(&budget, &key, &batch_ids);
    crash_owner_while_fence_blocked(&superuser, &key, node, batch_ids[2], owner, group).await;
    for ack in acks {
        assert!(ack.await.is_err(), "no batch may ACK before the crash");
    }
    let fenced: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT batch_id FROM vala.scribe_batch_commits WHERE data_tenant_id = $1 \
         ORDER BY batch_id",
    )
    .bind(key.tenant.as_uuid())
    .fetch_all(&superuser)
    .await
    .expect("fence rows");
    assert!(fenced.is_empty(), "a group's fences commit atomically");

    let (mut owner, budget, command_tx, wal, stream) = open_owner(2);
    replay_into_owner(&mut owner, &wal, stream, command_tx, &budget).await;
    let rows = |owner: &ShardOwner| {
        let stats = owner.memtable.stats().expect("memtable stats");
        stats.writable_rows + stats.immutable_rows
    };
    assert_eq!(rows(&owner), 0, "a never-accepted attempt restores no rows");

    let (retry, acks) = acked_group_for_key(&budget, &key, &batch_ids);
    owner.process_group(retry).await.expect("same-ID retry");
    for ack in acks {
        ack.await.expect("retry ACK").expect("retry succeeds");
    }
    assert_eq!(rows(&owner), batch_ids.len());

    drop(owner);
    let accepted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM vala.scribe_batch_commits WHERE data_tenant_id = $1 \
         AND batch_id = ANY($2) AND wal_writer_epoch = 2",
    )
    .bind(key.tenant.as_uuid())
    .bind(batch_ids.as_slice())
    .fetch_one(&superuser)
    .await
    .expect("accepted fence rows");
    assert_eq!(
        usize::try_from(accepted).expect("fence count fits usize"),
        batch_ids.len(),
        "the acknowledged retry holds every batch's fence"
    );
    let (mut owner, budget, command_tx, wal, stream) = open_owner(3);
    replay_into_owner(&mut owner, &wal, stream, command_tx, &budget).await;
    assert_eq!(
        rows(&owner),
        batch_ids.len(),
        "each accepted batch restores once beside its never-accepted attempt"
    );
}

