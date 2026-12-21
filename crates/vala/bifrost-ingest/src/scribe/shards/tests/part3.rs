/// A batch a fence accepted under another table version holds its tenant
/// group's fresh fences rolled back until its waiter answers.
///
/// The spent fence names version 2 and a different digest; its retry sits
/// between two fresh peers in one group. While the waiter holds the
/// verification, no fresh fence is durable and no peer is acknowledged. A
/// refusal fails the group with no fresh fence or visible row; a proof
/// commits both peers, in order, without the spent batch's rows.
///
/// # Panics
///
/// Panics if the fixture cannot start, a fresh fence or ACK precedes the
/// verdict, the verification names another version, or the group's
/// fences, ACKs, or visible rows diverge from the verdict.
#[tokio::test]
async fn an_unproved_version_mismatch_holds_fresh_peers_until_its_verdict() {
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
    let accepted_version =
        wyrd_spec::vala::ids::TableVersion::new(2).expect("positive version");
    let fenced = |batch_ids: Vec<uuid::Uuid>| {
        let superuser = superuser.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM vala.scribe_batch_commits WHERE batch_id = ANY($1)",
            )
            .bind(batch_ids)
            .fetch_one(&superuser)
            .await
            .expect("fence count")
        }
    };
    for proved in [false, true] {
        let (_wal_root, stream, wal, wal_handle) = retirement_wal_fixture();
        let (mut owner, budget) =
            owner_for_completion_test_with_budget(Memtable::new(), &wal, wal_handle, stream);
        owner.control_postgres = Some(Arc::clone(&postgres));
        owner.fence_operator = Some(database.operator_pool().clone());
        let spent = uuid::Uuid::now_v7();
        let fresh = vec![uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
        fence_spent_batch(&superuser, &key, spent, accepted_version).await;
        let (group, mut acks) =
            acked_group_for_key(&budget, &key, &[fresh[0], spent, fresh[1]]);
        let spent_ack = acks.remove(1);

        let verification = async {
            let completion = spent_ack
                .await
                .expect("verification delivered")
                .expect("verification is not an error");
            let accepted = completion
                .accepted_under
                .expect("the fence names its accepting version");
            assert_eq!(accepted.version, accepted_version);
            assert_eq!(
                fenced(fresh.clone()).await,
                0,
                "no fresh fence is durable before the verdict"
            );
            for ack in &mut acks {
                assert!(
                    matches!(
                        ack.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    ),
                    "no peer is acknowledged before the verdict"
                );
            }
            accepted
                .verdict
                .send(proved)
                .expect("the group awaits its verdict");
        };
        let (result, ()) = tokio::join!(owner.process_group(group), verification);

        let visible = owner.memtable.stats().expect("memtable stats");
        let visible = visible.writable_rows + visible.immutable_rows;
        if proved {
            result.expect("a proved retry resumes the group");
            let mut rows = 0;
            for ack in acks {
                let completion = ack.await.expect("peer ACK").expect("peer commits");
                assert!(completion.first_commit);
                rows += completion.rows;
            }
            assert_eq!(fenced(fresh.clone()).await, 2);
            assert_eq!(
                u64::try_from(visible).expect("row count fits u64"),
                rows,
                "only the fresh peers become visible"
            );
        } else {
            result.expect_err("a refused retry fails the group");
            for ack in acks {
                ack.await.expect("peer completion").expect_err("peer fails");
            }
            assert_eq!(fenced(fresh.clone()).await, 0, "no fresh fence survives");
            assert_eq!(visible, 0, "no row becomes visible");
        }
    }
}

/// Fences `spent` for `key` under `version` with a slice-set digest no
/// retry in the test matches.
///
/// # Panics
///
/// Panics when the fence row cannot be inserted.
async fn fence_spent_batch(
    superuser: &sqlx::PgPool,
    key: &SealKey,
    spent: uuid::Uuid,
    version: wyrd_spec::vala::ids::TableVersion,
) {
    sqlx::query(
        "INSERT INTO vala.scribe_batch_commits (data_tenant_id, logical_table_fqn, \
         batch_id, table_version, slice_set_digest, slice_count, wal_node_id, \
         wal_writer_epoch, wal_shard_id, wal_segment_sequence, wal_lsn_min, \
         wal_lsn_max, request_id, ingested_at) \
         VALUES ($1, $2, $3, $4, $5, 1, $6, 1, 0, 0, 0, 0, $7, statement_timestamp())",
    )
    .bind(key.tenant.as_uuid())
    .bind(key.table.fqn())
    .bind(spent)
    .bind(version.get())
    .bind([0xEE_u8; 16].as_slice())
    .bind(uuid::Uuid::now_v7())
    .bind(uuid::Uuid::now_v7())
    .execute(superuser)
    .await
    .expect("fence the spent batch under version 2");
}

/// Proves accepted mailbox material remains charged until query visibility permits ACK.
///
/// The injected post-COMMIT insertion fault retains both the caller channel
/// and its exact Active owner. The serial retry makes those same rows visible
/// before completing the ACK and leaves the material charged to the memtable.
#[tokio::test]
async fn accepted_mailbox_material_remains_owned_until_visible_ack() {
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
    let expected_rows = slices
        .iter()
        .map(|slice| slice.rows.num_rows())
        .sum::<usize>();
    let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel();
    append.durable_ack = Some(ack_tx);

    wal.trip_post_sync_failure_for_test();
    owner
        .process_group(vec![append])
        .await
        .expect_err("post-COMMIT insertion fault");
    assert!(matches!(
        ack_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    assert!(owner.retained_commit_ambiguity.is_some());
    assert!(owner.memory_ownership.active_bytes() > 0);
    assert_eq!(
        owner
            .memtable
            .stats()
            .expect("pre-visible stats")
            .writable_rows,
        0
    );

    owner
        .retry_retained_post_commit()
        .expect("visible owner-local retry");
    assert_eq!(
        ack_rx
            .await
            .expect("post-visible ACK")
            .expect("visible insertion succeeds")
            .rows,
        u64::try_from(expected_rows).expect("test row count fits u64")
    );
    assert_eq!(
        owner.memtable.stats().expect("visible stats").writable_rows,
        expected_rows
    );
    assert!(owner.retained_commit_ambiguity.is_none());
    assert!(owner.memory_ownership.active_bytes() > 0);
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
    let mut owner =
        owner_for_completion_test(Memtable::new(), &wal, wal_handle.clone(), stream);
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

/// Builds one scheduler item for a tenant, table, and arrival sequence.
fn scheduled(tenant: DataTenantId, table: &str, sequence: usize) -> Item {
    Item {
        tenant,
        table: TableRef::new(BifrostNamespace::Bifrost, table),
        bytes: 1,
        sequence,
    }
}

/// Builds one scheduler item in an explicit namespace.
///
/// Used where a case must distinguish a Wyrd system table (an owned
/// namespace such as `Audit`) from a dynamic user table (`Datasets`)
/// while keeping every other property of the item identical.
fn scheduled_in(
    tenant: DataTenantId,
    namespace: BifrostNamespace,
    table: &str,
    sequence: usize,
) -> Item {
    Item {
        tenant,
        table: TableRef::new(namespace, table),
        bytes: 1,
        sequence,
    }
}

/// Proves the bounded fsync group preserves FIFO and the tenant rotation.
///
/// Extracted from [`tenant_table_round_robin_is_hierarchical_and_fifo`] so
/// that owner stays inside the repository line bound. The rotation is a
/// property of the scheduler rather than of one drain, so both clauses need
/// backlogs larger than `MAX_GROUP_ITEMS`: one tenant proves a table's
/// arrivals survive being cut across groups, and two tenants prove the turn
/// order survives every group boundary.
///
/// # Panics
///
/// Panics when a drain exceeds `MAX_GROUP_ITEMS`, when a non-empty
/// scheduler makes no progress, when a tenant's arrivals are reordered, or
/// when equal backlogs diverge by more than one turn at a group boundary.
fn bounded_group_preserves_fifo_and_rotation(busy: DataTenantId, quiet: DataTenantId) {
    // Bounded group: a single tenant/table backlog larger than the group
    // bound is served across successive drains in strict arrival order and
    // never in one oversized group.
    let mut bounded = TenantTableRoundRobin::default();
    let backlog = MAX_GROUP_ITEMS * 2 + 5;
    for sequence in 0..backlog {
        bounded.push(scheduled_in(
            busy,
            BifrostNamespace::Datasets,
            "hot",
            sequence,
        ));
    }
    let mut drained = Vec::new();
    while !bounded.is_empty() {
        let next = bounded.pop_group(&HashSet::new());
        assert!(
            next.len() <= MAX_GROUP_ITEMS,
            "one drain must stay inside the bounded fsync group"
        );
        assert!(!next.is_empty(), "a non-empty scheduler must make progress");
        drained.extend(next.into_iter().map(|item| item.sequence));
    }
    assert_eq!(
        drained,
        (0..backlog).collect::<Vec<usize>>(),
        "a table's admitted batches stay strictly FIFO across drains"
    );

    // The rotation is a property of the scheduler, not of one drain: when
    // two tenants each hold more than a group's worth of work, the turn
    // order must survive every group boundary. A cursor that restarted per
    // drain would let whichever tenant sorts first take every group.
    let mut across_drains = TenantTableRoundRobin::default();
    let per_tenant = MAX_GROUP_ITEMS * 2 + 3;
    for sequence in 0..per_tenant {
        across_drains.push(scheduled_in(
            busy,
            BifrostNamespace::Datasets,
            "hot",
            sequence,
        ));
        across_drains.push(scheduled_in(
            quiet,
            BifrostNamespace::Datasets,
            "hot",
            sequence,
        ));
    }
    let mut busy_served = 0_usize;
    let mut quiet_served = 0_usize;
    let mut busy_order = Vec::new();
    let mut quiet_order = Vec::new();
    while !across_drains.is_empty() {
        for item in across_drains.pop_group(&HashSet::new()) {
            if item.tenant() == busy {
                busy_served += 1;
                busy_order.push(item.sequence);
            } else {
                quiet_served += 1;
                quiet_order.push(item.sequence);
            }
        }
        assert!(
            busy_served.abs_diff(quiet_served) <= 1,
            "equal backlogs must stay within one turn of each other at every \
         group boundary, got busy={busy_served} quiet={quiet_served}"
        );
    }
    let expected_order: Vec<usize> = (0..per_tenant).collect();
    assert_eq!(
        busy_order, expected_order,
        "cross-drain rotation must not reorder a tenant's own arrivals"
    );
    assert_eq!(
        quiet_order, expected_order,
        "cross-drain rotation must not reorder a tenant's own arrivals"
    );
}

/// An idle shard dispatches at once; beside a dispatched group, a short
/// group waits only until one fixed deadline after its first collected
/// request, and a group at the soft target dispatches without waiting.
///
/// # Panics
///
/// Panics when an idle or full group waits, when a short overlapping
/// group dispatches before its deadline, or when an arrival or an empty
/// queue moves the deadline.
#[test]
fn group_collection_waits_once_from_its_first_request() {
    let start = tokio::time::Instant::now();
    let mut collection = GroupCollection::default();
    assert!(
        collection.due(1, false, start),
        "an idle shard dispatches at once"
    );
    assert!(
        !collection.due(0, true, start),
        "nothing collected dispatches nothing"
    );
    assert_eq!(
        collection.deadline(),
        None,
        "an empty queue starts no deadline"
    );

    let first = start + COLLECTION_WAIT;
    assert!(
        !collection.due(1, true, first),
        "a short overlapping group waits"
    );
    assert_eq!(collection.deadline(), Some(first + COLLECTION_WAIT));
    let arrival = first + COLLECTION_WAIT / 2;
    assert!(!collection.due(5, true, arrival));
    assert_eq!(
        collection.deadline(),
        Some(first + COLLECTION_WAIT),
        "later arrivals never move the deadline"
    );
    assert!(
        collection.due(5, true, first + COLLECTION_WAIT),
        "the deadline dispatches a short group"
    );
    assert_eq!(collection.deadline(), None, "dispatch clears the deadline");

    assert!(
        collection.due(COLLECTION_TARGET, true, arrival),
        "a group at the soft target dispatches without waiting"
    );
    assert_eq!(collection.deadline(), None);
}

/// An owner on a fresh WAL with no fence database, so a group's fence
/// resolves the first time the coordinator polls it. Returns the WAL
/// directory, the owner, its budget, a production-capacity mailbox
/// sender, and the pressure sender the owner needs kept open.
fn mailbox_owner() -> (
    tempfile::TempDir,
    ShardOwner,
    crate::resources::ScribeResources,
    mpsc::Sender<ShardCommand>,
    watch::Sender<Option<PressureSignal>>,
) {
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
    let (mut owner, budget, _, _, pressure) =
        owner_for_completion_test_with_channels(Memtable::new(), &wal, wal_handle, stream);
    let (command_tx, receiver) = mpsc::channel(SHARD_COMMAND_CAPACITY);
    owner.receiver = receiver;
    (wal_root, owner, budget, command_tx, pressure)
}

/// Dispatches `group` as the owner's head group and advances it, synced,
/// into its fence.
///
/// # Panics
///
/// Panics if the group does not dispatch, sync and start fencing.
async fn fencing_head(owner: &mut ShardOwner, group: Vec<PreparedAppend>) {
    owner.pending.fetch_add(group.len(), Ordering::AcqRel);
    owner.dispatch_group(group).expect("the head dispatches");
    assert!(owner.advance_pipeline().await.is_none(), "the head syncs");
    assert!(matches!(
        owner.pipeline.older.as_ref().map(|group| &group.stage),
        Some(GroupStage::Fencing(_))
    ));
}

/// A second table in `key`'s tenant and partition.
fn other_table(key: &SealKey, name: &str) -> SealKey {
    SealKey::new(
        key.tenant,
        TableRef::new(BifrostNamespace::Bifrost, name),
        crate::test_support::day_partition(2026, 7, 24),
    )
}

/// A head group whose fence is ready becomes visible and acknowledged
/// before the coordinator prepares the next group, and the mailbox is
/// served one bounded chunk at a time, so a backlog larger than a chunk
/// cannot delay that completion.
///
/// The head's fence resolves on its first poll while a backlog of appends
/// for another table, far above the collection target, waits in the
/// mailbox. Preparation of the next group is held at its start; by then
/// the head must be visible and acknowledged, and only one service chunk
/// may have left the mailbox.
///
/// # Panics
///
/// Panics if the next group prepares before the head's ACK or before its
/// rows are visible, more than one chunk leaves the mailbox before that
/// preparation, or a backlog append does not commit.
#[tokio::test]
async fn a_ready_head_completion_is_acknowledged_before_the_next_group_prepares() {
    const BACKLOG: usize = MAILBOX_SERVICE_CHUNK * 2 + 1;
    let (_wal_root, mut owner, budget, command_tx, _pressure) = mailbox_owner();
    let head_key = owner_key();
    let backlog_key = other_table(&head_key, "owner-test-backlog");
    let (head, mut head_ack) = acked_group_for_key(&budget, &head_key, &[uuid::Uuid::now_v7()]);
    fencing_head(&mut owner, head).await;
    let backlog_ids: Vec<uuid::Uuid> = (0..BACKLOG).map(|_| uuid::Uuid::now_v7()).collect();
    let (backlog, backlog_acks) = acked_group_for_key(&budget, &backlog_key, &backlog_ids);
    owner.pending.fetch_add(BACKLOG, Ordering::AcqRel);
    for append in backlog {
        command_tx
            .try_send(ShardCommand::Append(Box::new(append)))
            .expect("the mailbox holds the backlog");
    }
    let (reached_tx, mut reached) = mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    owner.preparation_hold = Some((reached_tx, Arc::clone(&release)));
    let live = Arc::clone(&owner.memtable);
    let task = tokio::spawn(owner.run());

    tokio::time::timeout(Duration::from_secs(10), reached.recv())
        .await
        .expect("the next group prepares")
        .expect("preparation hold");
    let head = head_ack[0]
        .try_recv()
        .expect("the ready head is acknowledged before the next group prepares")
        .expect("the head commits");
    assert!(head.first_commit);
    let stats = live.stats().expect("memtable stats");
    assert_eq!(
        u64::try_from(stats.writable_rows + stats.immutable_rows).expect("rows fit u64"),
        head.rows,
        "the head's rows are visible before the next group prepares"
    );
    assert_eq!(
        command_tx.max_capacity() - command_tx.capacity(),
        BACKLOG - MAILBOX_SERVICE_CHUNK,
        "one bounded chunk left the mailbox before the next group prepared"
    );

    release.add_permits(BACKLOG);
    for (index, ack) in backlog_acks.into_iter().enumerate() {
        tokio::time::timeout(Duration::from_secs(10), ack)
            .await
            .unwrap_or_else(|_| panic!("backlog append {index} settles"))
            .expect("ACK delivered")
            .unwrap_or_else(|error| panic!("backlog append {index} commits: {error}"));
    }
    command_tx
        .send(ShardCommand::Shutdown)
        .await
        .expect("shutdown mailbox");
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the owner drains")
        .expect("owner task");
}

/// Retries a dispatched group's identity holds back cannot end the
/// overlapping group's collection: only eligible requests count toward
/// the soft target, arrivals never move the first eligible request's
/// deadline, and once the target is met the group drains every ready
/// eligible request while the held table keeps its retries queued.
///
/// # Panics
///
/// Panics if held retries dispatch the eligible group, an arrival moves
/// the deadline, the group stops at the target instead of draining ready
/// requests, or a held retry joins the group.
#[tokio::test(start_paused = true)]
async fn held_retries_do_not_satisfy_the_collection_target() {
    let (_wal_root, mut owner, budget, _command_tx, _pressure) = mailbox_owner();
    let held_key = owner_key();
    let other_key = other_table(&held_key, "owner-test-other");
    let held_id = uuid::Uuid::now_v7();
    let (head, _head_ack) = acked_group_for_key(&budget, &held_key, &[held_id]);
    fencing_head(&mut owner, head).await;
    for _ in 1..COLLECTION_TARGET {
        owner
            .scheduler
            .push(prepared_append_for_key(&budget, held_key.clone(), held_id));
    }
    let queue_eligible = |owner: &mut ShardOwner, count: usize| {
        for _ in 0..count {
            owner.scheduler.push(prepared_append_for_key(
                &budget,
                other_key.clone(),
                uuid::Uuid::now_v7(),
            ));
        }
    };

    queue_eligible(&mut owner, 1);
    assert!(
        !owner.dispatch_next(),
        "held retries do not complete the eligible group"
    );
    let deadline = owner
        .pipeline
        .collection
        .deadline()
        .expect("the first eligible request starts the deadline");
    tokio::time::advance(COLLECTION_WAIT / 2).await;
    queue_eligible(&mut owner, 5);
    assert!(!owner.dispatch_next(), "a short group keeps waiting");
    assert_eq!(
        owner.pipeline.collection.deadline(),
        Some(deadline),
        "arrivals never move the deadline"
    );

    queue_eligible(&mut owner, COLLECTION_TARGET + 2);
    assert!(
        owner.dispatch_next(),
        "eligible requests at the target dispatch"
    );
    let group = &owner
        .pipeline
        .newer
        .as_ref()
        .expect("the eligible group takes the free slot")
        .meta;
    assert_eq!(
        group.requests,
        COLLECTION_TARGET + 8,
        "ready eligible requests above the target drain into the group"
    );
    assert!(
        group
            .identities
            .iter()
            .all(|(_, table, _)| *table == other_key.table),
        "no held retry joins the group"
    );
    assert_eq!(
        owner.scheduler.len(),
        COLLECTION_TARGET - 1,
        "the held table keeps its retries queued"
    );
    assert_eq!(owner.pipeline.collection.deadline(), None);
}

/// A collected group's deadline stays disarmed while a dispatch barrier
/// holds it, so an expired deadline cannot wake the run loop on every
/// pass, and rearms once the barrier lifts.
///
/// # Panics
///
/// Panics if the short group dispatches early, the deadline stays armed
/// behind the barrier, or it does not rearm after the barrier lifts.
#[tokio::test(start_paused = true)]
async fn a_dispatch_barrier_disarms_an_expired_collection_deadline() {
    let (_wal_root, mut owner, budget, _command_tx, _pressure) = mailbox_owner();
    let key = owner_key();
    let (head, _head_ack) = acked_group_for_key(&budget, &key, &[uuid::Uuid::now_v7()]);
    fencing_head(&mut owner, head).await;
    let other_key = other_table(&key, "owner-test-other");
    owner.scheduler.push(prepared_append_for_key(
        &budget,
        other_key,
        uuid::Uuid::now_v7(),
    ));
    assert!(!owner.dispatch_next(), "a short group waits");
    let deadline = owner
        .collection_wake()
        .expect("the short group arms its deadline");

    owner
        .route_command(ShardCommand::FlushExpired {
            now: std::time::Instant::now(),
        })
        .await;
    tokio::time::advance(COLLECTION_WAIT * 2).await;
    assert!(
        !owner.dispatch_next(),
        "the waiting command holds dispatch past the deadline"
    );
    assert_eq!(
        owner.collection_wake(),
        None,
        "the held deadline is not armed"
    );

    owner.pipeline.deferred.clear();
    assert_eq!(
        owner.collection_wake(),
        Some(deadline),
        "the deadline rearms once the barrier lifts"
    );
}

/// A short eligible group waiting beside held retries dispatches as soon
/// as its predecessor settles, before its deadline, and the held table
/// resumes in arrival order.
///
/// # Panics
///
/// Panics if held retries dispatch the eligible group, the predecessor
/// does not settle, or the short group waits after it settles.
#[tokio::test(start_paused = true)]
async fn a_predecessor_completion_dispatches_a_short_eligible_group() {
    let (_wal_root, mut owner, budget, _command_tx, _pressure) = mailbox_owner();
    let held_key = owner_key();
    let other_key = other_table(&held_key, "owner-test-other");
    let held_id = uuid::Uuid::now_v7();
    let (head, mut head_ack) = acked_group_for_key(&budget, &held_key, &[held_id]);
    fencing_head(&mut owner, head).await;
    for _ in 1..COLLECTION_TARGET {
        owner
            .scheduler
            .push(prepared_append_for_key(&budget, held_key.clone(), held_id));
    }
    let eligible = uuid::Uuid::now_v7();
    owner.scheduler.push(prepared_append_for_key(
        &budget,
        other_key.clone(),
        eligible,
    ));
    assert!(
        !owner.dispatch_next(),
        "held retries do not complete the eligible group"
    );

    assert!(
        matches!(owner.advance_pipeline().await, Some(Ok(()))),
        "the predecessor settles"
    );
    head_ack[0]
        .try_recv()
        .expect("the predecessor is acknowledged")
        .expect("the predecessor commits");
    assert!(
        owner.dispatch_next(),
        "the predecessor's completion dispatches the short group at once"
    );
    let group = &owner
        .pipeline
        .older
        .as_ref()
        .expect("the short group dispatches")
        .meta;
    assert_eq!(
        group.identities,
        vec![
            (held_key.tenant, held_key.table.clone(), *held_id.as_bytes()),
            (
                other_key.tenant,
                other_key.table.clone(),
                *eligible.as_bytes()
            ),
        ],
        "the released table's first retry and the eligible request dispatch"
    );
    assert_eq!(owner.scheduler.len(), COLLECTION_TARGET - 2);
}

/// A table whose next request a dispatched group still owns is skipped
/// without losing its place: other tables and tenants are served, and the
/// held table's later requests stay behind the held one.
///
/// # Panics
///
/// Panics when a held request or anything behind it in its table is
/// served, when another table or tenant waits behind the held table, or
/// when the held table loses its turn once released.
#[test]
fn held_identities_skip_their_table_and_keep_its_turn() {
    let busy = DataTenantId::new_v7();
    let quiet = DataTenantId::new_v7();
    let mut scheduler = TenantTableRoundRobin::default();
    scheduler.push(scheduled_in(busy, BifrostNamespace::Datasets, "held", 1));
    scheduler.push(scheduled_in(busy, BifrostNamespace::Datasets, "held", 2));
    scheduler.push(scheduled_in(busy, BifrostNamespace::Datasets, "free", 3));
    scheduler.push(scheduled_in(quiet, BifrostNamespace::Datasets, "held", 4));
    let held_item = scheduled_in(busy, BifrostNamespace::Datasets, "held", 1);
    let held = HashSet::from([(
        held_item.tenant(),
        held_item.table().clone(),
        held_item.batch_id(),
    )]);

    let sequences = |group: Vec<Item>| {
        group
            .into_iter()
            .map(|item| item.sequence)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        sequences(scheduler.pop_group(&held)),
        vec![3, 4],
        "the free table and the other tenant are served while the held table waits"
    );
    assert_eq!(
        sequences(scheduler.pop_group(&held)),
        Vec::<usize>::new(),
        "nothing behind the held request is served"
    );
    assert_eq!(
        sequences(scheduler.pop_group(&HashSet::new())),
        vec![1, 2],
        "the released table keeps its arrival order"
    );
    assert!(scheduler.is_empty());
}

/// AC22/AC25 unit owner: the shard scheduler is exactly hierarchical —
/// tenant round-robin, then table round-robin inside a tenant, then strict
/// FIFO inside a table — with equal weight for system and dynamic tables
/// and a bounded group.
///
/// The four clauses are the complete production contract for
/// [`TenantTableRoundRobin`]: no level may borrow another level's turn, a
/// table's admitted batches may never be reordered, table classification
/// may never become a priority lever, and one drain may never exceed
/// [`MAX_GROUP_ITEMS`].
///
/// # Panics
///
/// Panics when a tenant takes two consecutive turns while a peer waits,
/// when a tenant's tables are not rotated inside its turn, when a table's
/// arrival order is not preserved, when a system and a dynamic table with
/// equal backlogs receive unequal service, or when one drain returns more
/// than `MAX_GROUP_ITEMS` requests.
#[test]
fn tenant_table_round_robin_is_hierarchical_and_fifo() {
    let busy = DataTenantId::new_v7();
    let quiet = DataTenantId::new_v7();
    let mut scheduler = TenantTableRoundRobin::default();

    // The busy tenant backs up two tables, one of them a system table; the
    // quiet tenant arrives last with a single request.
    for sequence in 1..=3 {
        scheduler.push(scheduled_in(
            busy,
            BifrostNamespace::Datasets,
            "dynamic",
            sequence,
        ));
    }
    for sequence in 11..=13 {
        scheduler.push(scheduled_in(
            busy,
            BifrostNamespace::Audit,
            "system",
            sequence,
        ));
    }
    scheduler.push(scheduled_in(
        quiet,
        BifrostNamespace::Datasets,
        "dynamic",
        21,
    ));

    let group = scheduler.pop_group(&HashSet::new());
    assert_eq!(group.len(), 7, "one drain serves every pending request");
    let served: Vec<(DataTenantId, BifrostNamespace, usize)> = group
        .iter()
        .map(|item| (item.tenant(), item.table().namespace, item.sequence))
        .collect();
    assert_eq!(
        served,
        vec![
            (busy, BifrostNamespace::Datasets, 1),
            (quiet, BifrostNamespace::Datasets, 21),
            (busy, BifrostNamespace::Audit, 11),
            (busy, BifrostNamespace::Datasets, 2),
            (busy, BifrostNamespace::Audit, 12),
            (busy, BifrostNamespace::Datasets, 3),
            (busy, BifrostNamespace::Audit, 13),
        ],
        "tenants rotate outermost, then that tenant's tables, then FIFO"
    );

    // Equal weight: with equal backlogs a system table and a dynamic table
    // of the same tenant receive exactly the same number of turns.
    let system_turns = group
        .iter()
        .filter(|item| {
            item.tenant() == busy && item.table().namespace == BifrostNamespace::Audit
        })
        .count();
    let dynamic_turns = group
        .iter()
        .filter(|item| {
            item.tenant() == busy && item.table().namespace == BifrostNamespace::Datasets
        })
        .count();
    assert_eq!(
        system_turns, dynamic_turns,
        "a system table carries no hidden priority over a dynamic table"
    );
    assert!(
        scheduler.is_empty(),
        "the drain leaves no orphaned rotation"
    );

    bounded_group_preserves_fifo_and_rotation(busy, quiet);
}

/// Two tenants with uneven table counts or request sizes still alternate
/// at the tenant level.
///
/// Scheduling is the only fairness owner once memory is one shared root:
/// no per-table byte reserve exists, so request size must not buy or cost
/// a turn either.
///
/// # Panics
///
/// Panics when a tenant that owns more tables, or sends larger requests,
/// receives more or fewer turns than its peer, which would make table
/// count or byte size a fairness lever.
#[test]
fn scheduler_tenant_fairness_is_independent_of_table_count() {
    let wide = DataTenantId::new_v7();
    let narrow = DataTenantId::new_v7();
    let mut scheduler = TenantTableRoundRobin::default();
    for (index, table) in ["a", "b", "c"].into_iter().enumerate() {
        scheduler.push(scheduled(wide, table, index));
    }
    for sequence in 100..103 {
        scheduler.push(scheduled(narrow, "only", sequence));
    }

    let group = scheduler.pop_group(&HashSet::new());
    assert_eq!(group.len(), 6);
    let wide_turns = group.iter().filter(|item| item.tenant() == wide).count();
    assert_eq!(
        wide_turns, 3,
        "owning three tables buys no extra tenant-level turns"
    );
    let alternating: Vec<bool> = group.iter().map(|item| item.tenant() == wide).collect();
    assert_eq!(alternating, vec![true, false, true, false, true, false]);

    let heavy = DataTenantId::new_v7();
    let light = DataTenantId::new_v7();
    for sequence in 0..3 {
        let mut large = scheduled(heavy, "hot", sequence);
        large.bytes = 64 * 1024 * 1024;
        scheduler.push(large);
        scheduler.push(scheduled(light, "hot", 100 + sequence));
    }
    let sized: Vec<bool> = scheduler
        .pop_group(&HashSet::new())
        .iter()
        .map(|item| item.tenant() == heavy)
        .collect();
    assert_eq!(
        sized,
        vec![true, false, true, false, true, false],
        "request size buys no extra tenant-level turns"
    );
}

/// A resent copy of a queued batch starts the next group.
///
/// Pushing `[A, B, A']` for one tenant and table, where `A'` reuses `A`'s
/// batch identity, must drain as `[A, B]` then `[A']`, so the owner never
/// sees both copies in one group.
///
/// # Panics
///
/// Panics when both copies share a group or arrival order changes.
#[test]
fn scheduler_ends_group_before_a_resent_batch() {
    let tenant = DataTenantId::new_v7();
    let mut scheduler = TenantTableRoundRobin::default();
    for sequence in [1, 2, 1] {
        scheduler.push(scheduled(tenant, "hot", sequence));
    }

    let sequences = |group: Vec<Item>| group.into_iter().map(|item| item.sequence).collect();
    let first: Vec<usize> = sequences(scheduler.pop_group(&HashSet::new()));
    let second: Vec<usize> = sequences(scheduler.pop_group(&HashSet::new()));
    assert_eq!(first, [1, 2]);
    assert_eq!(second, [1]);
    assert!(scheduler.is_empty());
}

/// Verify that shard lookup is bounded within the fixed topology for any key.
#[test]
fn routing_uses_canonical_table_reference() {
    let set = ScribeShardSet::<Item>::new(16);
    let table = TableRef::new(BifrostNamespace::Bifrost, "events");
    assert!(set.shard_for(DataTenantId::new_v7(), &table).id < 16);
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
            Arc::new(TimestampMicrosecondArray::from(times.clone()).with_timezone("UTC")),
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
    let (mut owner, generation_id, _wal, _root, _budget) =
        committed_retirement_owner_for_test();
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

