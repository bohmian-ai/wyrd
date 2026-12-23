//! Unit tests for parallel Variant conversion, layout binding, and group-commit crash/conflict invariants.

use super::*;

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
            binding: crate::catalog::TenantTableBinding::resolve((key.tenant, key.table.clone()))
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

/// A one-row batch tagging which planned conversion produced it.
fn conversion_output(tag: i64) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![Field::new("tag", DataType::Int64, false)]));
    RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![tag]))]).expect("tag batch")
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

    let late = prepared_append_with_rows(&budget, cold.clone(), uuid::Uuid::now_v7(), rows.clone());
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
    assert!(filtered_attrs(&owner.memtable, &fresh, &logical, "attrs ->> 'b' = 'y'").is_empty());
    assert_eq!(
        readable_attrs(&owner.memtable, &cold),
        [json.as_slice(), json.as_slice()].concat()
    );

    assert_generation_layouts(&owner.memtable, &fresh, &cold, &logical, &next_wal);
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
/// acknowledges every batch and holds each row once.
///
/// # Panics
///
/// Panics if the fixture cannot start, the group does not block on the last
/// fence, any ACK precedes the crash, replay fails, replay restores a row,
/// or the retry does not hold each row once.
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

    let (mut owner, budget, _command_tx, _wal, _stream) = open_owner(1);
    let (group, acks) = acked_group_for_key(&budget, &key, &batch_ids);
    let mut blocker = superuser.begin().await.expect("fence blocker");
    sqlx::query(
        "INSERT INTO vala.scribe_batch_commits (data_tenant_id, logical_table_fqn, batch_id, \
         slice_set_digest, slice_count, wal_node_id, wal_writer_epoch, wal_shard_id, \
         wal_segment_sequence, wal_lsn_min, wal_lsn_max, request_id, ingested_at) \
         VALUES ($1, $2, $3, $4, 1, $5, 1, 0, 0, 0, 0, $6, statement_timestamp())",
    )
    .bind(key.tenant.as_uuid())
    .bind(key.table.fqn())
    .bind(batch_ids[2])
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
            .fetch_one(&superuser)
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
}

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
    let accepted_version = wyrd_spec::vala::ids::TableVersion::new(2).expect("positive version");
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
        let (group, mut acks) = acked_group_for_key(&budget, &key, &[fresh[0], spent, fresh[1]]);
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
