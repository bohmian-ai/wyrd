//! Unit tests for tenant-table round-robin scheduling, group collection, and mailbox ordering.

use super::*;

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
        .filter(|item| item.tenant() == busy && item.table().namespace == BifrostNamespace::Audit)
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
