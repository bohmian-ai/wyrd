/// Real-`PostgreSQL` proofs of the shard's two-group pipeline.
mod pg_tests {
    use super::*;

    /// One real fence fixture: a migrated database, its superuser pool, a
    /// shard owner fencing through it, and the WAL the owner writes.
    struct PipelineFixture {
        /// The test database.
        database: wyrd_dev_fixtures::pg::PgFixture,
        /// Superuser pool that holds fence keys and probes lock waits.
        superuser: sqlx::PgPool,
        /// The fenced seal key every group writes.
        key: SealKey,
        /// WAL node the fixture owner writes as.
        node: crate::stream_identity::NodeId,
        /// The WAL directory every opened owner writes.
        wal_root: tempfile::TempDir,
        /// Keeps each opened owner's pressure channel open, as the shard
        /// runtime does.
        pressure: Vec<watch::Sender<Option<PressureSignal>>>,
        /// Each opened owner's WAL writer, for fault injection.
        writers: Vec<Arc<WalWriter>>,
    }

    impl PipelineFixture {
        /// Starts a migrated database and a fencing owner on a fresh WAL.
        async fn start() -> (
            Self,
            ShardOwner,
            crate::resources::ScribeResources,
            mpsc::Sender<ShardCommand>,
        ) {
            let database = wyrd_dev_fixtures::pg::PgFixture::start()
                .await
                .expect("Postgres fixture");
            let superuser = database.superuser_pool().expect("superuser pool");
            let key = SealKey::new(
                database.data_tenant_id(),
                TableRef::new(BifrostNamespace::Bifrost, "owner-test"),
                crate::test_support::day_partition(2026, 7, 24),
            );
            let wal_root = tempfile::tempdir().expect("WAL directory");
            let node = crate::stream_identity::NodeId::generate();
            let mut fixture = Self {
                database,
                superuser,
                key,
                node,
                wal_root,
                pressure: Vec::new(),
                writers: Vec::new(),
            };
            let (owner, budget, command_tx, _, _) = fixture.open(1);
            (fixture, owner, budget, command_tx)
        }

        /// Opens a fenced shard owner on the fixture's WAL and database as
        /// writer `epoch`, keeping its pressure channel open.
        fn open(
            &mut self,
            epoch: i64,
        ) -> (
            ShardOwner,
            crate::resources::ScribeResources,
            mpsc::Sender<ShardCommand>,
            Arc<WalWriter>,
            StreamIdentity,
        ) {
            let stream =
                StreamIdentity::new(self.node, crate::stream_identity::WriterEpoch::new(epoch));
            let wal = Arc::new(
                WalWriter::new(
                    self.wal_root.path(),
                    *self.node.as_bytes(),
                    epoch,
                    crate::scribe::wal::WalConfig::default(),
                )
                .expect("WAL writer"),
            );
            let wal_handle = wal.handle_for_shard(0).expect("WAL handle");
            let (mut owner, budget, command_tx, _completion_tx, pressure) =
                owner_for_completion_test_with_channels(
                    Memtable::new(),
                    &wal,
                    wal_handle,
                    stream,
                );
            owner.control_postgres = Some(Arc::new(self.database.vala_postgres().clone()));
            owner.fence_operator = Some(self.database.operator_pool().clone());
            self.pressure.push(pressure);
            self.writers.push(Arc::clone(&wal));
            (owner, budget, command_tx, wal, stream)
        }

        /// Holds `batch_id`'s fence key in an uncommitted transaction, so the
        /// fence that records it waits until the transaction ends.
        async fn hold_fence(
            &self,
            batch_id: uuid::Uuid,
        ) -> sqlx::Transaction<'static, sqlx::Postgres> {
            let mut blocker = self.superuser.begin().await.expect("fence blocker");
            sqlx::query(
                "INSERT INTO vala.scribe_batch_commits (data_tenant_id, logical_table_fqn, \
                 batch_id, slice_set_digest, slice_count, wal_node_id, wal_writer_epoch, \
                 wal_shard_id, wal_segment_sequence, wal_lsn_min, wal_lsn_max, request_id, \
                 ingested_at) \
                 VALUES ($1, $2, $3, $4, 1, $5, 1, 0, 0, 0, 0, $6, statement_timestamp())",
            )
            .bind(self.key.tenant.as_uuid())
            .bind(self.key.table.fqn())
            .bind(batch_id)
            .bind([0_u8; 16].as_slice())
            .bind(self.node.as_uuid())
            .bind(uuid::Uuid::now_v7())
            .execute(&mut *blocker)
            .await
            .expect("hold the fence key");
            blocker
        }

        /// Returns once a fence is waiting on a held key.
        ///
        /// # Panics
        ///
        /// Panics when no fence waits within the deadlock bound.
        async fn fence_blocked(&self) {
            let probe = async {
                loop {
                    let waiting: i64 =
                        sqlx::query_scalar("SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                 WHERE NOT l.granted AND a.datname = current_database()")
                            .fetch_one(&self.superuser)
                            .await
                            .expect("lock wait probe");
                    if waiting > 0 {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(DEADLOCK_BOUND, probe)
                .await
                .expect("a fence waits on its held key");
        }

        /// Counts the durable fences of `batch_ids`.
        async fn fenced(&self, batch_ids: &[uuid::Uuid]) -> i64 {
            sqlx::query_scalar(
                "SELECT count(*) FROM vala.scribe_batch_commits WHERE batch_id = ANY($1)",
            )
            .bind(batch_ids.to_vec())
            .fetch_one(&self.superuser)
            .await
            .expect("fence count")
        }
    }

    /// Bound that only diagnoses a deadlocked or serial pipeline; no
    /// assertion depends on elapsed time.
    const DEADLOCK_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

    /// Reports whether a durable ACK is still outstanding.
    fn ack_pending(
        ack: &mut tokio::sync::oneshot::Receiver<
            Result<crate::scribe::preprocess::DurableCompletion, ScribeError>,
        >,
    ) -> bool {
        matches!(
            ack.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        )
    }

    /// Sends one append to the owner's mailbox.
    async fn submit(command_tx: &mpsc::Sender<ShardCommand>, append: Vec<PreparedAppend>) {
        for append in append {
            command_tx
                .send(ShardCommand::Append(Box::new(append)))
                .await
                .expect("append mailbox");
        }
    }

    /// Waits for one durable ACK within the deadlock bound.
    ///
    /// # Panics
    ///
    /// Panics when no ACK arrives or the waiter is dropped.
    async fn settled(
        ack: &mut tokio::sync::oneshot::Receiver<
            Result<crate::scribe::preprocess::DurableCompletion, ScribeError>,
        >,
        what: &str,
    ) -> Result<crate::scribe::preprocess::DurableCompletion, ScribeError> {
        tokio::time::timeout(DEADLOCK_BOUND, ack)
            .await
            .unwrap_or_else(|_| panic!("{what} settles"))
            .unwrap_or_else(|_| panic!("{what} is answered"))
    }

    /// Scribe bytes still charged to request-transient categories: raw,
    /// decoded, prepared and queued. Zero once every admitted request's
    /// charge was released or transferred to the memtable.
    fn transient_bytes(budget: &crate::resources::ScribeResources) -> usize {
        let categories = budget.accounting_snapshot_for_test().category_bytes;
        [
            crate::resources::scribe_memory::MemoryCategory::Raw,
            crate::resources::scribe_memory::MemoryCategory::Decode,
            crate::resources::scribe_memory::MemoryCategory::Prepared,
            crate::resources::scribe_memory::MemoryCategory::Queued,
        ]
        .into_iter()
        .map(|category| categories[category as usize])
        .sum()
    }

    /// Counts the owner's query-visible rows.
    fn visible_rows(memtable: &Memtable) -> usize {
        let stats = memtable.stats().expect("memtable stats");
        stats.writable_rows + stats.immutable_rows
    }

    /// A stream of single-batch groups through the production run loop
    /// keeps the WAL progressing while each earlier group fences, and
    /// each group's ACK waits only on its own fence.
    ///
    /// Each batch's fence key is held before its group can fence. For each
    /// group N in turn, with N blocked inside its real fence, N+1 is
    /// submitted and its WAL sync completes; the sync's IO completion is
    /// then held, N's fence is released, and N becomes visible and
    /// acknowledged while N+1's IO is still held. Releasing N+1's IO
    /// moves it into its own fence, which reuses N's slot for N+2. A
    /// serial loop never syncs N+1 while N fences; a pipeline that joins
    /// N's ACK to N+1's IO never acknowledges N under the hold.
    ///
    /// # Panics
    ///
    /// Panics if a later group does not sync during the earlier fence, an
    /// ACK waits on a later group's IO, a group fences out of order, or
    /// any group's rows do not become visible exactly once.
    #[tokio::test]
    async fn later_groups_sync_while_earlier_groups_fence_and_ack_independently() {
        const GROUPS: usize = 4;
        let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let batch_ids: Vec<uuid::Uuid> = (0..GROUPS).map(|_| uuid::Uuid::now_v7()).collect();
        let mut blocker = fixture.hold_fence(batch_ids[0]).await;
        let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &batch_ids);
        let wal_io = owner.wal_io.clone();
        let live = Arc::clone(&owner.memtable);
        owner.pending.fetch_add(GROUPS, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());
        let mut appends = appends.into_iter();
        let mut submit = || {
            let append = appends.next().expect("one append per group");
            let command_tx = command_tx.clone();
            async move {
                command_tx
                    .send(ShardCommand::Append(Box::new(append)))
                    .await
                    .expect("append mailbox");
            }
        };

        submit().await;
        fixture.fence_blocked().await;
        let mut rows = 0;
        for group in 0..GROUPS - 1 {
            let (synced, release_io) = wal_io.hold_next_sync_for_test();
            submit().await;
            tokio::time::timeout(DEADLOCK_BOUND, synced)
                .await
                .expect("the next group syncs while this group fences")
                .expect("the held sync reports");
            assert!(
                ack_pending(&mut acks[group]),
                "group {group} is still fencing"
            );
            assert_eq!(
                fixture.fenced(&batch_ids).await,
                i64::try_from(group).expect("group count fits i64"),
                "only earlier groups' fences are durable"
            );

            blocker
                .rollback()
                .await
                .expect("release this group's fence");
            let completion = tokio::time::timeout(DEADLOCK_BOUND, &mut acks[group])
                .await
                .expect("this group's ACK does not wait on the next group's IO")
                .expect("ACK delivered")
                .expect("group commits");
            assert!(completion.first_commit);
            rows += usize::try_from(completion.rows).expect("row count fits usize");
            assert_eq!(
                visible_rows(&live),
                rows,
                "rows are visible before their ACK"
            );
            assert!(
                ack_pending(&mut acks[group + 1]),
                "the next group's IO is held"
            );
            assert_eq!(
                fixture.fenced(&batch_ids).await,
                i64::try_from(group + 1).expect("group count fits i64"),
                "only the oldest group fences"
            );

            blocker = fixture.hold_fence(batch_ids[group + 1]).await;
            drop(release_io);
            fixture.fence_blocked().await;
        }
        blocker.rollback().await.expect("release the last fence");
        let completion = tokio::time::timeout(DEADLOCK_BOUND, &mut acks[GROUPS - 1])
            .await
            .expect("the last group acknowledges")
            .expect("ACK delivered")
            .expect("group commits");
        rows += usize::try_from(completion.rows).expect("row count fits usize");
        assert_eq!(visible_rows(&live), rows);
        assert_eq!(rows, GROUPS, "each group's one row is visible once");
        assert_eq!(
            fixture.fenced(&batch_ids).await,
            i64::try_from(GROUPS).expect("group count fits i64")
        );
        assert_eq!(
            transient_bytes(&budget),
            0,
            "every request's charge was released or moved into the memtable"
        );
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("owner shutdown mailbox");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("owner drains and stops")
            .expect("owner task");
    }

    /// Groups that several shards submit while the volume writer is busy
    /// become one volume group: one sync makes them durable and one
    /// tenant transaction fences them.
    ///
    /// Three owners on different shards share one WAL writer, WAL lane,
    /// and volume writer. Shard 0's group is durable with its sync result
    /// held, so the writer's producer stays busy while shards 1 and 2
    /// submit. Once the hold is released, both waiting groups are written
    /// and synced together, and their fences share one `PostgreSQL`
    /// transaction.
    ///
    /// # Panics
    ///
    /// Panics if the held sync never reports, the waiting groups take
    /// more than one sync or more than one fence transaction, a group
    /// does not acknowledge, or its rows are not visible on its shard.
    #[tokio::test]
    async fn one_sync_and_fence_cover_every_shard_waiting_for_the_volume_writer() {
        let (fixture, first, budget, _command_tx) = PipelineFixture::start().await;
        let wal = Arc::clone(&fixture.writers[0]);
        let wal_io = first.wal_io.clone();
        let (volume, writer) = VolumeWriter::new();
        let writer = tokio::spawn(writer.run());
        let stream =
            StreamIdentity::new(fixture.node, crate::stream_identity::WriterEpoch::new(1));
        let mut owners = vec![first];
        let mut budgets = vec![budget];
        for shard in 1..3 {
            let wal_handle = wal.handle_for_shard(shard).expect("WAL handle");
            let (owner, budget, _, _, _) = owner_for_completion_test_with_channels(
                Memtable::new(),
                &wal,
                wal_handle,
                stream,
            );
            owners.push(owner);
            budgets.push(budget);
        }
        for (shard, owner) in owners.iter_mut().enumerate() {
            owner.id = shard;
            owner.wal_io = wal_io.clone();
            owner.volume = volume.clone();
            owner.control_postgres = Some(Arc::new(fixture.database.vala_postgres().clone()));
            owner.fence_operator = Some(fixture.database.operator_pool().clone());
            owner.pending.fetch_add(1, Ordering::AcqRel);
        }
        drop(volume);
        let batch_ids: Vec<uuid::Uuid> = (0..3).map(|_| uuid::Uuid::now_v7()).collect();
        let (appends, mut acks): (Vec<_>, Vec<_>) = budgets
            .iter()
            .zip(&batch_ids)
            .map(|(budget, batch_id)| {
                let (mut append, mut ack) =
                    acked_group_for_key(budget, &fixture.key, &[*batch_id]);
                (append.remove(0), ack.remove(0))
            })
            .unzip();

        let (synced, release_io) = wal_io.hold_next_sync_for_test();
        let mut appends = appends.into_iter();
        owners[0]
            .dispatch_group(vec![appends.next().expect("shard 0 append")])
            .expect("shard 0 dispatches");
        tokio::time::timeout(DEADLOCK_BOUND, synced)
            .await
            .expect("shard 0's group syncs")
            .expect("the held sync reports");
        let syncs = wal_io.sync_submissions_for_test();
        for (owner, append) in owners[1..].iter_mut().zip(appends) {
            owner
                .dispatch_group(vec![append])
                .expect("a waiting shard dispatches");
        }
        drop(release_io);
        for owner in &mut owners {
            while owner.pipeline.is_running() {
                if let Some(settled) =
                    tokio::time::timeout(DEADLOCK_BOUND, owner.advance_pipeline())
                        .await
                        .expect("the group settles")
                {
                    settled.expect("the group commits");
                }
            }
        }

        for (shard, ack) in acks.iter_mut().enumerate() {
            let completion = ack
                .try_recv()
                .expect("every group acknowledged")
                .expect("every group commits");
            assert!(completion.first_commit, "shard {shard} commits its batch");
            assert_eq!(
                visible_rows(&owners[shard].memtable),
                1,
                "shard {shard} shows its row"
            );
        }
        assert_eq!(
            wal_io.sync_submissions_for_test(),
            syncs + 1,
            "one sync covers both waiting shards' groups"
        );
        let transactions: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT xmin::text) FROM vala.scribe_batch_commits \
             WHERE batch_id = ANY($1)",
        )
        .bind(batch_ids[1..].to_vec())
        .fetch_one(&fixture.superuser)
        .await
        .expect("fence transactions");
        assert_eq!(
            transactions, 1,
            "one tenant transaction fences both shards' batches"
        );
        drop(owners);
        tokio::time::timeout(DEADLOCK_BOUND, writer)
            .await
            .expect("the volume writer stops once every shard is gone")
            .expect("volume writer task");
    }

    /// Competing tenants and tables share one shard's two-slot pipeline:
    /// each wave of appends for two tenants and two tables per tenant
    /// syncs while the previous wave fences, every wave is acknowledged
    /// while the next wave's IO is held, and rows land under their own
    /// tenant and table exactly once.
    ///
    /// Each wave is queued at once, so it dispatches as one group mixing
    /// both tenants and all four tables. One batch of each wave has its
    /// fence key held, so the wave blocks inside its real fence while the
    /// next wave writes and syncs; the next wave's IO completion is then
    /// held while the fence is released. The last wave also carries a
    /// retry of the wave before it, queued behind that table's fresh
    /// appends: it stays out of the group its first attempt's slot still
    /// owns and later converges on the first attempt's rows.
    ///
    /// # Panics
    ///
    /// Panics if a wave cannot sync during the earlier fence, a later
    /// wave fences before an earlier one settles, an ACK waits on a later
    /// wave's IO, a row lands under another tenant or table or twice, the
    /// retry writes a second copy, or any request keeps its charge.
    #[tokio::test]
    async fn tenants_and_tables_interleave_through_both_slots_with_independent_acks() {
        const WAVES: usize = 4;
        const PER_KEY: usize = 2;
        let (fixture, mut owner, budget, _) = PipelineFixture::start().await;
        let (command_tx, receiver) = mpsc::channel(SHARD_COMMAND_CAPACITY);
        owner.receiver = receiver;
        let keys = interleaved_keys(&fixture).await;
        let ids: Vec<Vec<uuid::Uuid>> = (0..WAVES)
            .map(|_| {
                (0..keys.len() * PER_KEY)
                    .map(|_| uuid::Uuid::now_v7())
                    .collect()
            })
            .collect();
        let (mut waves, mut acks) = queued_waves(&budget, &keys, &ids);
        // The first append of each wave is under the fixture key, whose
        // fence key the fixture can hold.
        let held = |wave: usize| ids[wave][0];
        let retried = held(WAVES - 2);
        let (retry, mut retry_ack) = acked_group_for_key(&budget, &fixture.key, &[retried]);
        waves[WAVES - 1].extend(retry);
        let wal_io = owner.wal_io.clone();
        let live = Arc::clone(&owner.memtable);
        let pending = Arc::clone(&owner.pending);
        owner
            .pending
            .fetch_add(WAVES * keys.len() * PER_KEY + 1, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());
        let mut waves = waves.into_iter();
        let mut submit_wave = || {
            for append in waves.next().expect("one queued wave per group") {
                command_tx
                    .try_send(ShardCommand::Append(Box::new(append)))
                    .expect("the mailbox holds the whole wave");
            }
        };

        let wal_bytes = || crate::scribe::wal::wal_file_bytes_for_test(fixture.wal_root.path());

        let mut blocker = fixture.hold_fence(held(0)).await;
        submit_wave();
        fixture.fence_blocked().await;
        let mut synced_bytes = vec![wal_bytes()];
        for wave in 0..WAVES - 1 {
            let (synced, release_io) = wal_io.hold_next_sync_for_test();
            submit_wave();
            tokio::time::timeout(DEADLOCK_BOUND, synced)
                .await
                .expect("the next wave syncs while this wave fences")
                .expect("the held sync reports");
            synced_bytes.push(wal_bytes());
            assert!(
                acks[wave].iter_mut().all(ack_pending),
                "wave {wave} is still fencing"
            );
            assert_eq!(
                fixture.fenced(&wave_ids(&ids, wave + 1..WAVES)).await,
                0,
                "no later wave fences before wave {wave} settles"
            );

            blocker.rollback().await.expect("release this wave's fence");
            assert_wave_settled(&fixture, &live, &keys, &ids, &mut acks, wave, PER_KEY).await;

            blocker = fixture.hold_fence(held(wave + 1)).await;
            drop(release_io);
            fixture.fence_blocked().await;
        }
        assert_uniform_wave_bytes(&synced_bytes);
        assert!(
            ack_pending(&mut retry_ack[0]),
            "the retry waits for its first attempt's slot"
        );
        blocker.rollback().await.expect("release the last fence");
        for ack in &mut acks[WAVES - 1] {
            settled(ack, "the last wave's append")
                .await
                .expect("the last wave's append commits");
        }
        let retry = settled(&mut retry_ack[0], "the retry")
            .await
            .expect("the retry converges on its first attempt");
        assert!(!retry.first_commit, "the retry is not a second commit");
        for key in &keys {
            assert_eq!(
                live.row_count(key).expect("row count"),
                WAVES * PER_KEY,
                "each tenant and table holds exactly its own rows once"
            );
        }
        assert_eq!(
            fixture.fenced(&wave_ids(&ids, 0..WAVES)).await,
            i64::try_from(WAVES * keys.len() * PER_KEY).expect("fits i64"),
            "every batch, the retried one included, is fenced once"
        );
        assert_eq!(
            wal_io.sync_submissions_for_test(),
            u64::try_from(WAVES).expect("fits u64"),
            "each wave synced as one mixed group and the retry synced nothing"
        );
        shutdown_drained(&command_tx, task, &budget, &pending).await;
    }

    /// A durable ACK waiter for one admitted batch.
    type DurableAck = tokio::sync::oneshot::Receiver<
        Result<crate::scribe::preprocess::DurableCompletion, ScribeError>,
    >;

    /// The fixture key, the fixture tenant's second table, and both tables
    /// under a freshly seeded second tenant.
    ///
    /// # Panics
    ///
    /// Panics when the second tenant cannot be seeded.
    async fn interleaved_keys(fixture: &PipelineFixture) -> [SealKey; 4] {
        let other_tenant = fixture
            .database
            .seed_additional_tenant("pipeline-tenants")
            .await
            .expect("second tenant");
        let partition = || crate::test_support::day_partition(2026, 7, 24);
        let other_table = TableRef::new(BifrostNamespace::Bifrost, "owner-test-other");
        [
            fixture.key.clone(),
            SealKey::new(fixture.key.tenant, other_table.clone(), partition()),
            SealKey::new(other_tenant, fixture.key.table.clone(), partition()),
            SealKey::new(other_tenant, other_table, partition()),
        ]
    }

    /// One acked single-batch append per id, `ids[wave][index]` under
    /// `keys[index % keys.len()]`, grouped per wave with its waiters.
    ///
    /// # Panics
    ///
    /// Panics under the same conditions as `acked_group_for_key`.
    fn queued_waves(
        budget: &crate::resources::ScribeResources,
        keys: &[SealKey],
        ids: &[Vec<uuid::Uuid>],
    ) -> (Vec<Vec<PreparedAppend>>, Vec<Vec<DurableAck>>) {
        let mut waves = Vec::new();
        let mut acks = Vec::new();
        for wave in ids {
            let mut appends = Vec::new();
            let mut wave_acks = Vec::new();
            for (index, batch_id) in wave.iter().enumerate() {
                let (append, ack) =
                    acked_group_for_key(budget, &keys[index % keys.len()], &[*batch_id]);
                appends.extend(append);
                wave_acks.extend(ack);
            }
            waves.push(appends);
            acks.push(wave_acks);
        }
        (waves, acks)
    }

    /// Every batch id of the waves in `range`.
    ///
    /// # Panics
    ///
    /// Panics when `range` reaches past the last wave.
    fn wave_ids(ids: &[Vec<uuid::Uuid>], range: std::ops::Range<usize>) -> Vec<uuid::Uuid> {
        ids[range].iter().flatten().copied().collect()
    }

    /// Asserts `wave` committed once its fence released: each of its
    /// appends is a first commit, the next wave's IO is still held, every
    /// key holds exactly its acknowledged rows, and only settled waves are
    /// fenced.
    ///
    /// # Panics
    ///
    /// Panics when any of those observations diverges.
    async fn assert_wave_settled(
        fixture: &PipelineFixture,
        live: &Memtable,
        keys: &[SealKey],
        ids: &[Vec<uuid::Uuid>],
        acks: &mut [Vec<DurableAck>],
        wave: usize,
        per_key: usize,
    ) {
        let waves = ids.len();
        for ack in &mut acks[wave] {
            let completion = settled(ack, "this wave's append")
                .await
                .expect("this wave's append commits");
            assert!(completion.first_commit);
        }
        assert!(
            acks[wave + 1].iter_mut().all(ack_pending),
            "the next wave's IO is held"
        );
        for key in keys {
            assert_eq!(
                live.row_count(key).expect("row count"),
                (wave + 1) * per_key,
                "each tenant and table holds exactly its own acknowledged rows"
            );
        }
        assert_eq!(
            fixture.fenced(&wave_ids(ids, 0..wave + 1)).await,
            i64::try_from((wave + 1) * keys.len() * per_key).expect("fits i64"),
            "every settled wave is fenced"
        );
        assert_eq!(
            fixture.fenced(&wave_ids(ids, wave + 1..waves)).await,
            0,
            "only the oldest wave fences"
        );
    }

    /// Asserts every wave grew the WAL by the same bytes, so the last
    /// wave's group holds no retry copy.
    ///
    /// # Panics
    ///
    /// Panics when two waves wrote different byte counts.
    fn assert_uniform_wave_bytes(synced_bytes: &[u64]) {
        let wave_bytes: Vec<u64> = synced_bytes
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect();
        assert!(
            wave_bytes.iter().all(|bytes| *bytes == wave_bytes[0]),
            "every wave writes the same records; the last wave's group holds no retry copy: {wave_bytes:?}"
        );
    }

    /// Shuts the owner down, waits for it to drain, and asserts every
    /// request's charge was released and it left the drain count.
    ///
    /// # Panics
    ///
    /// Panics when the owner does not stop within the deadlock bound or a
    /// charge or pending request survives it.
    async fn shutdown_drained(
        command_tx: &mpsc::Sender<ShardCommand>,
        task: tokio::task::JoinHandle<()>,
        budget: &crate::resources::ScribeResources,
        pending: &AtomicUsize,
    ) {
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("owner shutdown mailbox");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("owner drains and stops")
            .expect("owner task");
        assert_eq!(
            transient_bytes(budget),
            0,
            "every request's charge was released or moved into the memtable"
        );
        assert_eq!(
            pending.load(Ordering::Acquire),
            0,
            "every accepted request left the drain count"
        );
    }

    /// A retried batch waits for its dispatched first attempt to settle
    /// while another table's append takes the free slot, so the retry
    /// converges on the first attempt's rows without a second WAL record.
    ///
    /// The first attempt blocks inside its real fence. The retry and an
    /// append on another table then arrive; the other table's group
    /// writes and syncs, and only after the first attempt settles does the
    /// retry dispatch, find its rows retained, and acknowledge without
    /// writing. A pipeline without cross-slot identity exclusion writes
    /// the retry's SLICE beside the first attempt's.
    ///
    /// # Panics
    ///
    /// Panics if the other table cannot sync during the first attempt's
    /// fence, the retry is acknowledged before the first attempt, the
    /// retry submits WAL work, or the batch is made visible twice.
    #[tokio::test]
    async fn a_retried_batch_waits_for_its_in_flight_attempt_while_other_tables_proceed() {
        let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let other = SealKey::new(
            fixture.key.tenant,
            TableRef::new(BifrostNamespace::Bifrost, "owner-test-other"),
            crate::test_support::day_partition(2026, 7, 24),
        );
        let repeated = uuid::Uuid::now_v7();
        let independent = uuid::Uuid::now_v7();
        let blocker = fixture.hold_fence(repeated).await;
        let (first, mut first_ack) = acked_group_for_key(&budget, &fixture.key, &[repeated]);
        let (retry, mut retry_ack) = acked_group_for_key(&budget, &fixture.key, &[repeated]);
        let (elsewhere, mut elsewhere_ack) =
            acked_group_for_key(&budget, &other, &[independent]);
        let wal_io = owner.wal_io.clone();
        let live = Arc::clone(&owner.memtable);
        owner.pending.fetch_add(3, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());
        let send = |append: PreparedAppend| {
            let command_tx = command_tx.clone();
            async move {
                command_tx
                    .send(ShardCommand::Append(Box::new(append)))
                    .await
                    .expect("append mailbox");
            }
        };

        send(first.into_iter().next().expect("first attempt")).await;
        fixture.fence_blocked().await;
        let (synced, release_io) = wal_io.hold_next_sync_for_test();
        send(retry.into_iter().next().expect("retry")).await;
        send(elsewhere.into_iter().next().expect("other table")).await;
        tokio::time::timeout(DEADLOCK_BOUND, synced)
            .await
            .expect("another table syncs while the first attempt fences")
            .expect("the held sync reports");
        assert!(
            ack_pending(&mut retry_ack[0]),
            "the retry waits for its first attempt"
        );

        blocker
            .rollback()
            .await
            .expect("release the first attempt's fence");
        let first_done = tokio::time::timeout(DEADLOCK_BOUND, &mut first_ack[0])
            .await
            .expect("the first attempt settles")
            .expect("ACK delivered")
            .expect("first attempt commits");
        assert!(first_done.first_commit);
        drop(release_io);
        let elsewhere_done = tokio::time::timeout(DEADLOCK_BOUND, &mut elsewhere_ack[0])
            .await
            .expect("the other table settles")
            .expect("ACK delivered")
            .expect("other table commits");
        tokio::time::timeout(DEADLOCK_BOUND, &mut retry_ack[0])
            .await
            .expect("the retry settles")
            .expect("ACK delivered")
            .expect("the retry converges on the first attempt");
        assert_eq!(
            visible_rows(&live),
            usize::try_from(first_done.rows + elsewhere_done.rows).expect("rows fit usize"),
            "the retried batch is visible once"
        );
        assert_eq!(fixture.fenced(&[repeated, independent]).await, 2);
        assert_eq!(
            wal_io.write_submissions_for_test(),
            4,
            "only the first attempt and the other table write SLICE and COMMIT records"
        );
        assert_eq!(
            wal_io.sync_submissions_for_test(),
            2,
            "the retry syncs nothing"
        );

        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("the owner drains")
            .expect("owner task");
    }

    /// An older group whose fence COMMIT is ambiguous and whose fresh
    /// reconciliation lookup then fails leaves the shard failed closed:
    /// both groups stay charged and unanswered, the younger group that
    /// synced meanwhile never fences, its submitted IO is drained before
    /// the owner exits, and restart restores neither provisional batch.
    ///
    /// A deferred constraint trigger holds the older batch's COMMIT on an
    /// advisory lock the test owns, then fails it. While the COMMIT waits,
    /// the younger group syncs and the test revokes read access to the
    /// fence table, so the fresh reconciliation after the ambiguous
    /// COMMIT cannot read it.
    ///
    /// # Panics
    ///
    /// Panics if the shard does not fail closed, a waiter is answered,
    /// a charge is released before restart, the younger group fences, the
    /// owner exits before the younger IO completes, or restart restores
    /// a batch.
    #[tokio::test]
    async fn an_unavailable_commit_reconciliation_retains_both_groups_for_restart() {
        const COMMIT_GATE: i64 = 7_017;
        let (mut fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let (older_id, younger_id) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        install_ambiguous_commit(&fixture.superuser, COMMIT_GATE, older_id).await;
        let readers = fence_table_readers(&fixture.superuser).await;
        let mut gate = fixture.superuser.begin().await.expect("COMMIT gate");
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(COMMIT_GATE)
            .execute(&mut *gate)
            .await
            .expect("hold the COMMIT gate");
        let (older, mut older_ack) = acked_group_for_key(&budget, &fixture.key, &[older_id]);
        let (younger, mut younger_ack) =
            acked_group_for_key(&budget, &fixture.key, &[younger_id]);
        let ownership = owner.memory_ownership.clone();
        let wal_io = owner.wal_io.clone();
        owner.pending.fetch_add(2, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());

        submit(&command_tx, older).await;
        fixture.fence_blocked().await;
        let (synced, release_io) = wal_io.hold_next_sync_for_test();
        submit(&command_tx, younger).await;
        tokio::time::timeout(DEADLOCK_BOUND, synced)
            .await
            .expect("the younger group syncs while the older group fences")
            .expect("the held sync reports");
        sqlx::raw_sql(sqlx::AssertSqlSafe(reader_grants(&readers, "REVOKE")))
            .execute(&fixture.superuser)
            .await
            .expect("make the fence lookup unavailable");
        gate.rollback().await.expect("let the older COMMIT fail");
        let failed_closed = async {
            while !ownership.is_poisoned() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(DEADLOCK_BOUND, failed_closed)
            .await
            .expect("the unresolved COMMIT fails the shard closed");
        assert!(
            ack_pending(&mut older_ack[0]),
            "the uncertain group is unanswered"
        );
        assert!(
            ack_pending(&mut younger_ack[0]),
            "the younger group is unanswered"
        );
        assert!(
            transient_bytes(&budget) > 0,
            "the retained groups keep their charge"
        );

        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        assert_eq!(
            fixture.fenced(&[older_id, younger_id]).await,
            0,
            "neither the uncertain nor the younger group fences"
        );
        assert_eq!(
            command_tx.max_capacity() - command_tx.capacity(),
            1,
            "shutdown waits while the younger group's IO is outstanding"
        );
        assert!(
            !task.is_finished(),
            "the owner does not abandon submitted IO"
        );
        drop(release_io);
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("the owner drains its submitted IO and exits")
            .expect("owner task");
        assert_left_for_restart(&mut older_ack[0], &mut younger_ack[0]);
        assert_eq!(
            fixture.fenced(&[older_id, younger_id]).await,
            0,
            "the younger group never fences"
        );

        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP TRIGGER fail_commit ON vala.scribe_batch_commits; {}",
            reader_grants(&readers, "GRANT")
        )))
        .execute(&fixture.superuser)
        .await
        .expect("restore the fence table");
        let (mut restarted, budget, command_tx, wal, stream) = fixture.open(2);
        replay_into_owner(&mut restarted, &wal, stream, command_tx, &budget).await;
        assert_eq!(
            visible_rows(&restarted.memtable),
            0,
            "restart restores neither provisional batch"
        );
    }

    /// Installs a deferred trigger that holds `older_id`'s fence COMMIT on
    /// advisory lock `gate` and then fails it.
    ///
    /// # Panics
    ///
    /// Panics when the trigger cannot be installed.
    async fn install_ambiguous_commit(
        superuser: &sqlx::PgPool,
        gate: i64,
        older_id: uuid::Uuid,
    ) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE FUNCTION public.fail_commit() RETURNS trigger \
             LANGUAGE plpgsql SECURITY DEFINER AS $body$ BEGIN \
             PERFORM pg_advisory_xact_lock({gate}); \
             RAISE EXCEPTION 'injected ambiguous COMMIT'; END $body$; \
             CREATE CONSTRAINT TRIGGER fail_commit AFTER INSERT \
             ON vala.scribe_batch_commits DEFERRABLE INITIALLY DEFERRED \
             FOR EACH ROW WHEN (NEW.batch_id = '{older_id}') \
             EXECUTE FUNCTION public.fail_commit();"
        )))
        .execute(superuser)
        .await
        .expect("install the ambiguous COMMIT");
    }

    /// Every role granted SELECT on the fence table.
    ///
    /// # Panics
    ///
    /// Panics when the grants cannot be read.
    async fn fence_table_readers(superuser: &sqlx::PgPool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT DISTINCT grantee::text FROM information_schema.role_table_grants \
             WHERE table_schema = 'vala' AND table_name = 'scribe_batch_commits' \
             AND privilege_type = 'SELECT'",
        )
        .fetch_all(superuser)
        .await
        .expect("fence table readers")
    }

    /// The `verb` (`GRANT` or `REVOKE`) statements for every fence table
    /// reader's SELECT privilege.
    fn reader_grants(readers: &[String], verb: &str) -> String {
        readers
            .iter()
            .map(|reader| {
                format!(
                    "{verb} SELECT ON vala.scribe_batch_commits {} \"{reader}\";",
                    if verb == "GRANT" { "TO" } else { "FROM" }
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Asserts both batches' waiters were dropped unanswered, left for
    /// restart recovery.
    ///
    /// # Panics
    ///
    /// Panics when either waiter was answered or is still pending.
    fn assert_left_for_restart(older: &mut DurableAck, younger: &mut DurableAck) {
        for (name, ack) in [("uncertain", older), ("younger", younger)] {
            assert!(
                matches!(
                    ack.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed)
                ),
                "the {name} batch's waiter is left for restart recovery"
            );
        }
    }

    /// A younger group whose WAL sync fails is refused while the older
    /// group fences, and the older group still becomes visible and
    /// acknowledged.
    ///
    /// # Panics
    ///
    /// Panics if the younger group is not refused during the older fence,
    /// the older group does not commit, or a refused row becomes visible.
    #[tokio::test]
    async fn a_younger_group_io_failure_leaves_the_older_group_to_commit() {
        let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let (older_id, younger_id) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let blocker = fixture.hold_fence(older_id).await;
        let (older, mut older_ack) = acked_group_for_key(&budget, &fixture.key, &[older_id]);
        let (younger, mut younger_ack) =
            acked_group_for_key(&budget, &fixture.key, &[younger_id]);
        let live = Arc::clone(&owner.memtable);
        owner.pending.fetch_add(2, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());

        submit(&command_tx, older).await;
        fixture.fence_blocked().await;
        fixture.writers[0].trip_sync_failure_for_test();
        submit(&command_tx, younger).await;
        settled(&mut younger_ack[0], "the younger group")
            .await
            .expect_err("the younger group's sync failure refuses it");
        assert!(
            ack_pending(&mut older_ack[0]),
            "the older group is still fencing"
        );

        blocker.rollback().await.expect("release the older fence");
        let older_done = settled(&mut older_ack[0], "the older group")
            .await
            .expect("the older group commits");
        assert!(older_done.first_commit);
        assert_eq!(
            visible_rows(&live),
            1,
            "only the older group's row is visible"
        );
        assert_eq!(fixture.fenced(&[older_id, younger_id]).await, 1);
        assert_eq!(
            transient_bytes(&budget),
            0,
            "every request's charge was released or moved into the memtable"
        );
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("the owner drains")
            .expect("owner task");
    }

    /// FlushAll waits for the dispatched group to settle and seals
    /// exactly what preceded it in the mailbox; a group queued after it
    /// waits for the flush and lands in the next generation.
    ///
    /// # Panics
    ///
    /// Panics if the flush answers before the dispatched group settles,
    /// seals other than the preceding group's row, or a later group
    /// dispatches before it.
    #[tokio::test]
    async fn flush_all_waits_for_dispatched_groups_and_keeps_its_queue_position() {
        let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let (before_id, after_id) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let blocker = fixture.hold_fence(before_id).await;
        let (before, mut before_ack) = acked_group_for_key(&budget, &fixture.key, &[before_id]);
        let (after, mut after_ack) = acked_group_for_key(&budget, &fixture.key, &[after_id]);
        let wal_io = owner.wal_io.clone();
        let live = Arc::clone(&owner.memtable);
        owner.pending.fetch_add(2, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());

        submit(&command_tx, before).await;
        fixture.fence_blocked().await;
        let (response, mut flushed) = tokio::sync::oneshot::channel();
        command_tx
            .send(ShardCommand::FlushAll { response })
            .await
            .expect("flush mailbox");
        submit(&command_tx, after).await;
        assert!(
            matches!(
                flushed.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "the flush waits for the dispatched group"
        );
        assert_eq!(
            wal_io.write_submissions_for_test(),
            2,
            "no group dispatches behind the waiting flush"
        );

        blocker.rollback().await.expect("release the fence");
        settled(&mut before_ack[0], "the preceding group")
            .await
            .expect("the preceding group commits");
        let sealed = tokio::time::timeout(DEADLOCK_BOUND, flushed)
            .await
            .expect("the flush answers")
            .expect("flush response")
            .expect("flush succeeds");
        assert_eq!(sealed, 1, "the flush seals the preceding group's row");
        settled(&mut after_ack[0], "the later group")
            .await
            .expect("the later group commits");
        let stats = live.stats().expect("memtable stats");
        assert_eq!(
            (stats.immutable_rows, stats.writable_rows),
            (1, 1),
            "the later group lands in the next generation"
        );
        assert_eq!(
            transient_bytes(&budget),
            0,
            "every request's charge was released or moved into the memtable"
        );
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("the owner drains")
            .expect("owner task");
    }

    /// Shutdown while one group fences and another holds its synced IO
    /// drains both: the owner exits only after each is acknowledged.
    ///
    /// # Panics
    ///
    /// Panics if the owner exits before its dispatched groups settle or
    /// either group fails.
    #[tokio::test]
    async fn shutdown_drains_both_dispatched_groups() {
        let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
        let blocker = fixture.hold_fence(ids[0]).await;
        let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &ids);
        let mut appends = appends.into_iter();
        let wal_io = owner.wal_io.clone();
        owner.pending.fetch_add(2, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());

        submit(&command_tx, appends.next().into_iter().collect()).await;
        fixture.fence_blocked().await;
        let (synced, release_io) = wal_io.hold_next_sync_for_test();
        submit(&command_tx, appends.collect()).await;
        tokio::time::timeout(DEADLOCK_BOUND, synced)
            .await
            .expect("the younger group syncs")
            .expect("the held sync reports");
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        assert!(!task.is_finished(), "shutdown waits for dispatched groups");

        blocker.rollback().await.expect("release the fence");
        settled(&mut acks[0], "the older group")
            .await
            .expect("the older group commits");
        drop(release_io);
        settled(&mut acks[1], "the younger group")
            .await
            .expect("the younger group commits");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("the owner exits once drained")
            .expect("owner task");
        assert_eq!(
            transient_bytes(&budget),
            0,
            "every request's charge was released or moved into the memtable"
        );
        assert_eq!(fixture.fenced(&ids).await, 2);
    }

    /// A pressure seal that arrives while a group fences waits for the
    /// group to settle, so the sealed generation holds that group's rows
    /// and the next group writes into a fresh one.
    ///
    /// # Panics
    ///
    /// Panics if the seal mutates the generation before the dispatched
    /// group inserts, or either group fails.
    #[tokio::test]
    async fn pressure_seals_wait_for_the_dispatched_group() {
        let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
        let blocker = fixture.hold_fence(ids[0]).await;
        let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &ids);
        let mut appends = appends.into_iter();
        let live = Arc::clone(&owner.memtable);
        owner.pending.fetch_add(2, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());

        submit(&command_tx, appends.next().into_iter().collect()).await;
        fixture.fence_blocked().await;
        fixture.pressure[0].send_replace(Some(PressureSignal {
            keys: vec![fixture.key.clone()],
        }));
        blocker.rollback().await.expect("release the fence");
        settled(&mut acks[0], "the fencing group")
            .await
            .expect("the fencing group commits");
        submit(&command_tx, appends.collect()).await;
        settled(&mut acks[1], "the next group")
            .await
            .expect("the next group commits");
        let stats = live.stats().expect("memtable stats");
        assert_eq!(
            (stats.immutable_rows, stats.writable_rows),
            (1, 1),
            "the seal holds the fencing group's row and the next group writes fresh"
        );
        assert_eq!(
            transient_bytes(&budget),
            0,
            "every request's charge was released or moved into the memtable"
        );
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("the owner drains")
            .expect("owner task");
    }

    /// A normal batch conflict refuses only the older group: its waiter
    /// gets the conflict while the younger group's IO is still held, and
    /// the younger group then commits.
    ///
    /// # Panics
    ///
    /// Panics if the conflict is not reported independently of the
    /// younger group, the younger group fails, or the shard poisons.
    #[tokio::test]
    async fn an_older_group_conflict_refuses_it_while_the_younger_group_commits() {
        let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let (older_id, younger_id) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let blocker = fixture.hold_fence(older_id).await;
        let (older, mut older_ack) = acked_group_for_key(&budget, &fixture.key, &[older_id]);
        let (younger, mut younger_ack) =
            acked_group_for_key(&budget, &fixture.key, &[younger_id]);
        let ownership = owner.memory_ownership.clone();
        let wal_io = owner.wal_io.clone();
        let live = Arc::clone(&owner.memtable);
        owner.pending.fetch_add(2, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());

        submit(&command_tx, older).await;
        fixture.fence_blocked().await;
        let (synced, release_io) = wal_io.hold_next_sync_for_test();
        submit(&command_tx, younger).await;
        tokio::time::timeout(DEADLOCK_BOUND, synced)
            .await
            .expect("the younger group syncs")
            .expect("the held sync reports");
        blocker
            .commit()
            .await
            .expect("commit a contradictory fence for the older batch");
        settled(&mut older_ack[0], "the older group")
            .await
            .expect_err("the contradictory fence refuses the older group");
        assert!(
            ack_pending(&mut younger_ack[0]),
            "the younger group's IO is still held"
        );
        drop(release_io);
        settled(&mut younger_ack[0], "the younger group")
            .await
            .expect("the younger group commits");
        assert!(
            !ownership.is_poisoned(),
            "a conflict does not fail the shard closed"
        );
        assert_eq!(
            visible_rows(&live),
            1,
            "only the younger group's row is visible"
        );
        assert_eq!(
            transient_bytes(&budget),
            0,
            "every request's charge was released or moved into the memtable"
        );
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("the owner drains")
            .expect("owner task");
    }

    /// An older group whose insertion fails after its fence is retained
    /// unanswered and inserted again before the younger group fences, so
    /// both are acknowledged in order and the older ACK reports its first
    /// commit.
    ///
    /// # Panics
    ///
    /// Panics if the younger group fences while the older owner is
    /// retained, either group fails, or a row is lost or duplicated.
    #[tokio::test]
    async fn a_post_fence_insertion_failure_is_retried_before_the_younger_group_fences() {
        let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
        let blocker = fixture.hold_fence(ids[0]).await;
        let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &ids);
        let mut appends = appends.into_iter();
        let wal_io = owner.wal_io.clone();
        let live = Arc::clone(&owner.memtable);
        let mut retained = fixture.writers[0].post_sync_held_for_test();
        owner.pending.fetch_add(2, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());

        submit(&command_tx, appends.next().into_iter().collect()).await;
        fixture.fence_blocked().await;
        let (synced, release_io) = wal_io.hold_next_sync_for_test();
        submit(&command_tx, appends.collect()).await;
        tokio::time::timeout(DEADLOCK_BOUND, synced)
            .await
            .expect("the younger group syncs")
            .expect("the held sync reports");
        fixture.writers[0].trip_post_sync_failure_for_test();
        blocker.rollback().await.expect("release the older fence");
        tokio::time::timeout(DEADLOCK_BOUND, retained.changed())
            .await
            .expect("the older group is retained after its fence")
            .expect("retention watch");
        assert!(
            ack_pending(&mut acks[0]),
            "the retained group is unanswered"
        );
        assert_eq!(
            fixture.fenced(&ids[1..]).await,
            0,
            "the younger group does not fence while the older owner is retained"
        );

        drop(release_io);
        let older = settled(&mut acks[0], "the retained group")
            .await
            .expect("the retried insertion acknowledges");
        assert!(
            older.first_commit,
            "the retried insertion is the first commit"
        );
        settled(&mut acks[1], "the younger group")
            .await
            .expect("the younger group commits");
        assert_eq!(visible_rows(&live), 2, "each group's row is visible once");
        assert_eq!(fixture.fenced(&ids).await, 2);
        assert_eq!(
            transient_bytes(&budget),
            0,
            "every request's charge was released or moved into the memtable"
        );
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("the owner drains")
            .expect("owner task");
    }

    /// A client that stops waiting for its ACK does not stop its group:
    /// the cancelled older group still fences and becomes visible, and the
    /// younger group is acknowledged.
    ///
    /// # Panics
    ///
    /// Panics if the younger group fails, or the cancelled group is not
    /// fenced and visible once the owner drains.
    #[tokio::test]
    async fn a_cancelled_waiter_does_not_stop_its_group() {
        let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
        let blocker = fixture.hold_fence(ids[0]).await;
        let (appends, acks) = acked_group_for_key(&budget, &fixture.key, &ids);
        let mut appends = appends.into_iter();
        let mut acks = acks.into_iter();
        let live = Arc::clone(&owner.memtable);
        owner.pending.fetch_add(2, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());

        submit(&command_tx, appends.next().into_iter().collect()).await;
        fixture.fence_blocked().await;
        drop(acks.next());
        submit(&command_tx, appends.collect()).await;
        blocker.rollback().await.expect("release the fence");
        let mut younger_ack = acks.next().expect("younger waiter");
        settled(&mut younger_ack, "the younger group")
            .await
            .expect("the younger group commits");
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("the owner drains")
            .expect("owner task");
        assert_eq!(
            transient_bytes(&budget),
            0,
            "every request's charge was released or moved into the memtable"
        );
        assert_eq!(
            fixture.fenced(&ids).await,
            2,
            "the cancelled group still fences"
        );
        assert_eq!(
            visible_rows(&live),
            2,
            "the cancelled group's row is visible"
        );
    }

    /// While the older group's fence COMMIT stays unresolved, the younger
    /// group syncs but never fences and neither group is acknowledged;
    /// once the COMMIT lands, both commit exactly once in order.
    ///
    /// A deferred constraint trigger fails every COMMIT carrying the older
    /// batch, so each attempt is ambiguous and resolves absent; a sequence
    /// counts the failures across rollbacks.
    ///
    /// # Panics
    ///
    /// Panics if the younger group fences or either group is answered
    /// during the ambiguity, or a row is lost or duplicated afterwards.
    #[tokio::test]
    async fn an_unresolved_older_commit_holds_the_younger_group_unfenced() {
        let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE SEQUENCE public.ambiguous_commits; \
             CREATE FUNCTION public.fail_commit() RETURNS trigger \
             LANGUAGE plpgsql SECURITY DEFINER AS $body$ BEGIN \
             PERFORM nextval('public.ambiguous_commits'); \
             RAISE EXCEPTION 'injected ambiguous COMMIT'; END $body$; \
             CREATE CONSTRAINT TRIGGER fail_commit AFTER INSERT \
             ON vala.scribe_batch_commits DEFERRABLE INITIALLY DEFERRED \
             FOR EACH ROW WHEN (NEW.batch_id = '{}') \
             EXECUTE FUNCTION public.fail_commit();",
            ids[0]
        )))
        .execute(&fixture.superuser)
        .await
        .expect("install the ambiguous COMMIT");
        let failures = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT CASE WHEN is_called THEN last_value ELSE 0 END \
                 FROM public.ambiguous_commits",
            )
            .fetch_one(&fixture.superuser)
            .await
            .expect("read the failed COMMITs")
        };
        let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &ids);
        let mut appends = appends.into_iter();
        let wal_io = owner.wal_io.clone();
        let live = Arc::clone(&owner.memtable);
        owner.pending.fetch_add(2, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());

        submit(&command_tx, appends.next().into_iter().collect()).await;
        let retried = async {
            while failures().await < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(DEADLOCK_BOUND, retried)
            .await
            .expect("the older COMMIT fails, resolves absent and retries");
        let (synced, release_io) = wal_io.hold_next_sync_for_test();
        submit(&command_tx, appends.collect()).await;
        tokio::time::timeout(DEADLOCK_BOUND, synced)
            .await
            .expect("the younger group syncs during the ambiguity")
            .expect("the held sync reports");
        drop(release_io);
        let seen = failures().await;
        let still_ambiguous = async {
            while failures().await < seen + 2 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(DEADLOCK_BOUND, still_ambiguous)
            .await
            .expect("the older COMMIT stays unresolved");
        assert_eq!(
            fixture.fenced(&ids[1..]).await,
            0,
            "the younger group never fences while the older COMMIT is unresolved"
        );
        assert!(
            ack_pending(&mut acks[0]),
            "the ambiguous group is unanswered"
        );
        assert!(ack_pending(&mut acks[1]), "the younger group is unanswered");
        assert_eq!(
            visible_rows(&live),
            0,
            "no row is visible during the ambiguity"
        );

        sqlx::raw_sql("DROP TRIGGER fail_commit ON vala.scribe_batch_commits")
            .execute(&fixture.superuser)
            .await
            .expect("let the COMMIT land");
        let older = settled(&mut acks[0], "the older group")
            .await
            .expect("the resolved group commits");
        assert!(older.first_commit);
        settled(&mut acks[1], "the younger group")
            .await
            .expect("the younger group commits");
        assert_eq!(fixture.fenced(&ids).await, 2);
        assert_eq!(visible_rows(&live), 2, "each row is visible exactly once");
        assert_eq!(
            transient_bytes(&budget),
            0,
            "every request's charge was released or moved into the memtable"
        );
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("the owner drains")
            .expect("owner task");
    }

    /// An age seal that arrives while a group fences waits for that group
    /// and seals only its expired key; a group queued after it lands in
    /// the next generation.
    ///
    /// # Panics
    ///
    /// Panics if the seal runs before the dispatched group inserts, a later
    /// group dispatches ahead of it, or either group fails.
    #[tokio::test]
    async fn age_seals_wait_for_the_dispatched_group() {
        let (fixture, owner, budget, command_tx) = PipelineFixture::start().await;
        let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
        let blocker = fixture.hold_fence(ids[0]).await;
        let (appends, mut acks) = acked_group_for_key(&budget, &fixture.key, &ids);
        let mut appends = appends.into_iter();
        let wal_io = owner.wal_io.clone();
        let live = Arc::clone(&owner.memtable);
        owner.pending.fetch_add(2, Ordering::AcqRel);
        let task = tokio::spawn(owner.run());

        submit(&command_tx, appends.next().into_iter().collect()).await;
        fixture.fence_blocked().await;
        command_tx
            .send(ShardCommand::FlushExpired {
                now: std::time::Instant::now() + std::time::Duration::from_hours(24),
            })
            .await
            .expect("age flush mailbox");
        submit(&command_tx, appends.collect()).await;
        assert_eq!(
            wal_io.write_submissions_for_test(),
            2,
            "no group dispatches behind the waiting age seal"
        );
        blocker.rollback().await.expect("release the fence");
        settled(&mut acks[0], "the fencing group")
            .await
            .expect("the fencing group commits");
        settled(&mut acks[1], "the later group")
            .await
            .expect("the later group commits");
        let stats = live.stats().expect("memtable stats");
        assert_eq!(
            (stats.immutable_rows, stats.writable_rows),
            (1, 1),
            "the age seal holds the fencing group's row and the later group writes fresh"
        );
        assert_eq!(
            transient_bytes(&budget),
            0,
            "every request's charge was released or moved into the memtable"
        );
        command_tx
            .send(ShardCommand::Shutdown)
            .await
            .expect("shutdown mailbox");
        tokio::time::timeout(DEADLOCK_BOUND, task)
            .await
            .expect("the owner drains")
            .expect("owner task");
    }
}
