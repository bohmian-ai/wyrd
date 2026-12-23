use super::{
    Arc, GroupPipeline, GroupSlot, GroupStage, Handle, HashMap, HashSet, ImmutableGeneration,
    MAILBOX_SERVICE_CHUNK, Mutex, Ordering, PendingGeneration, PersistenceCompletion,
    PersistenceJob, PersistenceSubmitError, PreparedReplayChunk, PreparedReplayState,
    PressureSignal, PublishedReplayRange, ReplayChunkGeneration, ReplayChunkOwner,
    ReplayCohortPlan, ReplayRetirement, RetainedGeneration, ScribeError, SealTriggerReason,
    ShardCommand, ShardMemtableSnapshot, ShardOwner, ShardRotationCohort, ShardWake, VecDeque,
    assign_replay_segment_authority, exact_published_replay_batches, merge_replay_cohort,
    record_flush, record_retirement, record_seal, record_seal_failure, replay_binding,
    retain_replayed_batches,
};

impl ShardOwner {
    /// Publishes this owner's read-only inspection projection.
    pub(super) fn publish_snapshot(&self) {
        debug_assert!(self.rotation_cohorts.iter().all(|cohort| {
            cohort.shard_id == self.id
                && !cohort.pending_member_seal_ids.is_empty()
                && !cohort.wal_segments.is_empty()
        }));
        let snapshot = ShardMemtableSnapshot {
            stats: self.memtable.stats().unwrap_or_default(),
            bucket_memory: self.memtable.bucket_memory().unwrap_or_default(),
            pressure_candidates: self.memtable.pressure_candidates().unwrap_or_default(),
        };
        if let Ok(mut published) = self.snapshot.lock() {
            *published = snapshot;
        }
    }

    /// Runs the shard mailbox until accepted work drains and shutdown completes.
    ///
    /// Commands are consumed FIFO at the shard boundary. Up to two groups are
    /// dispatched at once: the younger writes and syncs its WAL while the
    /// older fences, and groups fence, insert, and ACK in dispatch order.
    /// A control command waits for the dispatched groups to settle, as does
    /// a pressure signal or a group that needs a generation rotation, and no
    /// group dispatches while one waits. Shutdown waits for the scheduler,
    /// the dispatched groups, and the accepted-item counter before the owner
    /// exits.
    ///
    /// # Cancellation
    ///
    /// Cancellation may stop after a WAL or persistence side effect. Retained
    /// generations and WAL replay provide the recovery path for that partial
    /// progress.
    pub(super) async fn run(mut self) {
        self.publish_snapshot();
        let mut detached = false;
        loop {
            if self.memory_ownership.is_poisoned() {
                if self.poisoned_step(detached).await.is_break() {
                    break;
                }
                continue;
            }
            if let Some((slot, meta, done)) = self.pipeline.ready_stage().await {
                if let Some(Err(error)) = self.finish_stage(slot, meta, done) {
                    self.log_group_failure(&error);
                }
                continue;
            }
            if self.pipeline.is_idle() {
                if detached {
                    break;
                }
                self.service_idle().await;
            }
            if !detached {
                self.drain_mailbox().await;
            }
            if let Some(held) = self.due_group() {
                #[cfg(test)]
                self.hold_preparation_for_test().await;
                if self.dispatch_due(&held) {
                    continue;
                }
            }
            if self.shutdown_settled() {
                break;
            }
            let idle = self.pipeline.is_idle();
            let pressure_waits = self.pressure_receiver.has_changed().unwrap_or(false) && !idle;
            let collected = self.collection_wake();
            let wake = tokio::select! {
                biased;
                (meta, done) = GroupPipeline::stage_done(&mut self.pipeline.older) => {
                    ShardWake::Stage(GroupSlot::Older, meta, done)
                }
                (meta, done) = GroupPipeline::stage_done(&mut self.pipeline.newer) => {
                    ShardWake::Stage(GroupSlot::Newer, meta, done)
                }
                command = self.receiver.recv(), if !detached => ShardWake::Command(command),
                changed = self.pressure_receiver.changed(), if !detached && !pressure_waits => {
                    ShardWake::Pressure(changed.is_ok())
                }
                () = tokio::time::sleep_until(collected.unwrap_or_else(tokio::time::Instant::now)),
                    if collected.is_some() => ShardWake::Collected,
            };
            detached |= self.apply_wake(wake).await;
        }
    }

    /// Takes one run-loop step while the memory ownership is poisoned: it
    /// settles dispatched groups, then deferred commands, then mailbox
    /// commands, and accepts no new group.
    ///
    /// Returns [`ControlFlow::Break`] once the owner must exit: the mailbox
    /// is detached, closed, or shut down, or a command ends the owner.
    pub(super) async fn poisoned_step(&mut self, detached: bool) -> std::ops::ControlFlow<()> {
        use std::ops::ControlFlow;
        if self.pipeline.is_running() {
            self.settle_next().await;
            return ControlFlow::Continue(());
        }
        if let Some(command) = self.pipeline.deferred.pop_front() {
            self.apply_command(command).await;
            return ControlFlow::Continue(());
        }
        if detached {
            return ControlFlow::Break(());
        }
        match self.receiver.recv().await {
            Some(ShardCommand::Shutdown) | None => ControlFlow::Break(()),
            Some(command) => {
                if self.handle_command(command).await {
                    return ControlFlow::Break(());
                }
                self.publish_snapshot();
                ControlFlow::Continue(())
            }
        }
    }

    /// Applies the work an idle pipeline admits: every deferred command in
    /// FIFO order, then a changed pressure signal.
    pub(super) async fn service_idle(&mut self) {
        while let Some(command) = self.pipeline.deferred.pop_front() {
            self.apply_command(command).await;
        }
        if self.pressure_receiver.has_changed().unwrap_or(false) {
            let signal = self.pressure_receiver.borrow_and_update().clone();
            if let Some(signal) = signal {
                self.handle_pressure_signal(signal);
                self.publish_snapshot();
            }
        }
    }

    /// Returns whether a shutting-down owner has nothing left to settle: no
    /// scheduled or accepted item, no dispatched group, and no deferred
    /// command.
    pub(super) fn shutdown_settled(&self) -> bool {
        self.shutting_down
            && self.scheduler.is_empty()
            && self.pending.load(Ordering::Acquire) == 0
            && self.pipeline.is_idle()
            && self.pipeline.deferred.is_empty()
    }

    /// Applies one run-loop wake and returns whether it detached the owner
    /// from its mailbox and pressure channel.
    pub(super) async fn apply_wake(&mut self, wake: ShardWake) -> bool {
        match wake {
            ShardWake::Stage(slot, meta, done) => {
                if let Some(Err(error)) = self.finish_stage(slot, meta, done) {
                    self.log_group_failure(&error);
                }
            }
            ShardWake::Command(Some(command)) => self.route_command(command).await,
            ShardWake::Command(None) | ShardWake::Pressure(false) => return true,
            // `changed()` marked the signal seen; keep it for the idle
            // seal and the dispatch barrier.
            ShardWake::Pressure(true) => self.pressure_receiver.mark_changed(),
            ShardWake::Collected => {}
        }
        false
    }

    /// Waits for the next dispatched stage and applies it, logging a failed
    /// group.
    pub(super) async fn settle_next(&mut self) {
        if let Some(Err(error)) = self.advance_pipeline().await {
            self.log_group_failure(&error);
        }
    }

    /// Routes up to [`MAILBOX_SERVICE_CHUNK`] commands already queued in the
    /// mailbox; see [`Self::route_command`]. The run loop services ready
    /// group completions between chunks.
    pub(super) async fn drain_mailbox(&mut self) {
        for _ in 0..MAILBOX_SERVICE_CHUNK {
            let Ok(command) = self.receiver.try_recv() else {
                break;
            };
            self.route_command(command).await;
        }
    }

    /// Queues an append, or applies a control command once no group is
    /// dispatched.
    ///
    /// Queuing an append changes no memtable state, so it publishes nothing;
    /// its rows reach inspection in the group's publication before its ACK.
    /// A control command that arrives while groups are dispatched, or behind
    /// another waiting command, waits in FIFO order until they settle, so it
    /// observes the same generation the serial owner would have. Shutdown
    /// only marks the owner for exit and applies at once.
    pub(super) async fn route_command(&mut self, command: ShardCommand) {
        let waits = !matches!(command, ShardCommand::Append(_) | ShardCommand::Shutdown)
            && (!self.pipeline.is_idle() || !self.pipeline.deferred.is_empty());
        if waits {
            self.pipeline.deferred.push_back(command);
        } else {
            self.apply_command(command).await;
        }
    }

    /// Applies one mailbox command, publishing inspection after a control
    /// command; see [`Self::drain_mailbox`].
    pub(super) async fn apply_command(&mut self, command: ShardCommand) {
        let control = !matches!(command, ShardCommand::Append(_));
        if self.handle_command(command).await {
            self.shutting_down = true;
        }
        if control {
            self.publish_snapshot();
        }
    }

    /// Applies one coalesced memory pressure signal.
    ///
    /// The primary `flush_keys` call is unconditional — the previous
    /// empty-`keys` short-circuit is removed — so a pressure signal that
    /// selects no victims of its own still reaches `flush_keys` and re-drives
    /// any stranded state-A seals through the entry drain (change 3). An empty
    /// worked set is a cheap no-op.
    pub(super) fn handle_pressure_signal(&mut self, signal: PressureSignal) {
        if let Err(error) = self.flush_keys(signal.keys, Some(SealTriggerReason::Pressure)) {
            record_seal_failure();
            tracing::warn!(error = %error, shard = self.id, "pressure flush failed");
        }
    }

    /// Applies one command and returns whether it requested owner shutdown.
    pub(super) async fn handle_command(&mut self, command: ShardCommand) -> bool {
        match command {
            ShardCommand::Append(append) => self.scheduler.push(*append),
            ShardCommand::FlushExpired { now } => {
                if let Err(error) = self.flush_expired(now) {
                    tracing::warn!(error = %error, shard = self.id, "age flush failed");
                }
                // Retirement runs on the shard's cleanup backlog: nothing here
                // waits on cleanup IO.
                if let Err(error) = self.start_retirement() {
                    tracing::warn!(error = %error, shard = self.id, "committed generation retirement failed");
                }
            }
            ShardCommand::RetireCommitted { response } => match self.start_retirement() {
                // The caller awaits the physical boundary; the owner does not.
                Ok(()) => self.cleanup.answer_when_finished(response),
                Err(error) => {
                    let _ = response.send(Err(error));
                }
            },
            ShardCommand::FlushAll { response } => {
                let _ = response.send(self.flush_all());
            }
            ShardCommand::PersistenceComplete {
                completion,
                waiter,
                visibility_result,
            } => {
                let result = self.handle_persistence_completion(*completion, waiter);
                let _ = visibility_result.send(result);
            }
            ShardCommand::Replay { chunk, response } => {
                self.replay_state(*chunk, response).await;
            }
            ShardCommand::RetryReplayPersistence {
                seal_key,
                generation_id,
                progress,
            } => self.retry_replay_persistence(&seal_key, generation_id, progress),
            ShardCommand::Shutdown => return true,
        }
        false
    }

    /// Resolves and reconstructs every replay state in stable seal-key order.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when durable suppression, Arrow reconstruction, accounting, or
    /// immutable retention fails. Any already-prepared generation is discarded before return.
    ///
    /// # Cancellation
    ///
    /// Cancellation ends the owning shard task; WAL remains authoritative and startup replay
    /// reconstructs any state that had not reached fenced publication.
    pub(super) async fn prepare_replay_chunk(
        &mut self,
        states: HashMap<String, crate::scribe::replay::ReplayedSealKey>,
    ) -> Result<PreparedReplayChunk, ScribeError> {
        let mut ordered = states.into_iter().collect::<Vec<_>>();
        ordered.sort_by(|left, right| left.0.cmp(&right.0));
        let mut generations = VecDeque::new();
        let mut retirements = Vec::new();
        let mut total_arrow_bytes = 0_usize;
        for (_, replayed) in ordered {
            match self.prepare_replay_state(replayed).await {
                Ok(PreparedReplayState::Retired(retirement)) => retirements.push(retirement),
                Ok(PreparedReplayState::Generation {
                    prepared,
                    arrow_bytes,
                }) => {
                    let Some(total) = total_arrow_bytes.checked_add(arrow_bytes) else {
                        self.discard_prepared_replay(&mut generations);
                        return Err(ScribeError::Internal {
                            detail: "replay chunk Arrow ownership overflowed".to_owned(),
                        });
                    };
                    total_arrow_bytes = total;
                    generations.push_back(prepared);
                }
                Err(error) => {
                    self.discard_prepared_replay(&mut generations);
                    return Err(error);
                }
            }
        }
        Ok(PreparedReplayChunk {
            generations,
            retirements,
            total_arrow_bytes,
        })
    }

    /// Installs one replay cohort after retaining only newly discovered paths.
    ///
    /// Existing cohorts connected by physical-segment overlap are removed only
    /// after the new reference acquisition succeeds, so refusal preserves the
    /// previous sole owners unchanged.
    ///
    /// # Errors
    ///
    /// Returns the WAL retention failure without mutating existing cohorts.
    pub(super) fn retain_replay_cohort(
        &mut self,
        cohort: ReplayCohortPlan,
    ) -> Result<(), ScribeError> {
        let (cohort, segments_to_retain, absorbed_indices) =
            merge_replay_cohort(&self.rotation_cohorts, cohort);
        self.wal_handle.retain_segments(&segments_to_retain)?;
        for index in absorbed_indices.into_iter().rev() {
            self.rotation_cohorts
                .remove(index)
                .expect("absorbed replay cohort index came from this deque");
        }
        self.rotation_cohorts.push_back(ShardRotationCohort {
            shard_id: self.id,
            wal_segments: cohort.wal_segments,
            pending_member_seal_ids: cohort.pending_member_seal_ids,
        });
        Ok(())
    }

    /// Reconstructs one WAL-restored generation and queues it for persistence.
    ///
    /// Any replay decoding, accounting, retention, or persistence-submission
    /// error is returned through `response`. Successful persistence-backed
    /// replay leaves that response owned by the exact pending generation until
    /// publication and checked immutable retirement finish.
    pub(super) async fn replay_state(
        &mut self,
        chunk: crate::scribe::replay::ReplayChunk,
        response: tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    ) {
        let crate::scribe::replay::ReplayChunk {
            states,
            memory,
            identity_memory,
        } = chunk;
        if self.replay_chunk.is_some() {
            let _ = response.send(Err(ScribeError::Internal {
                detail: "a synchronous replay chunk is already active".to_owned(),
            }));
            return;
        }
        let PreparedReplayChunk {
            generations: mut prepared,
            mut retirements,
            total_arrow_bytes,
        } = match self.prepare_replay_chunk(states).await {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = response.send(Err(error));
                return;
            }
        };
        let cohort = assign_replay_segment_authority(&prepared, &mut retirements);
        let adoption = match memory {
            Some(memory) => self
                .memory_ownership
                .adopt_replay_immutable(memory, total_arrow_bytes),
            None => self.memory_ownership.reserve_immutable(total_arrow_bytes),
        };
        if let Err(error) = adoption {
            self.discard_prepared_replay(&mut prepared);
            let _ = response.send(Err(error));
            return;
        }
        let identity = match self.adopt_replay_identity_owner(identity_memory) {
            Ok(identity) => identity,
            Err(error) => {
                self.rollback_prepared_replay(&mut prepared);
                let _ = response.send(Err(error));
                return;
            }
        };
        if self.persistence.is_none() {
            let identity_memory = identity
                .map(crate::scribe::memory::ReplayIdentityOwnership::return_to_decode)
                .transpose();
            let _ = response.send(identity_memory.map(|identity_memory| {
                crate::scribe::replay::ReplayChunkResponse {
                    retirements,
                    identity_memory,
                }
            }));
            return;
        }
        if !cohort.pending_member_seal_ids.is_empty()
            && let Err(error) = self.retain_replay_cohort(cohort)
        {
            self.rollback_prepared_replay(&mut prepared);
            let identity_memory = identity
                .map(crate::scribe::memory::ReplayIdentityOwnership::return_to_decode)
                .transpose();
            let result = match identity_memory {
                Ok(_) => Err(error),
                Err(identity_error) => Err(identity_error),
            };
            let _ = response.send(result);
            return;
        }
        self.replay_chunk = Some(ReplayChunkOwner {
            remaining: prepared,
            current_generation: None,
            retirements,
            identity,
            response: Some(response),
        });
        if let Err(error) = self.advance_replay_chunk() {
            self.fail_replay_chunk(error);
        }
    }

    /// Resolves, reconstructs, and retains one state for serialized persistence.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for durable-fence conflicts, reconstruction or
    /// memtable failure, invalid catalog identity, or WAL segment retention.
    pub(super) async fn prepare_replay_state(
        &mut self,
        mut replayed: crate::scribe::replay::ReplayedSealKey,
    ) -> Result<PreparedReplayState, ScribeError> {
        if let Some(retirement) = self.resolve_replay_fence(&mut replayed).await? {
            return Ok(PreparedReplayState::Retired(retirement));
        }
        let source_stream = replayed.stream;
        let seal_key = replayed.seal_key.clone();
        let segment_refs = replayed.wal_segments.clone();
        let binding = replay_binding(&seal_key)?;
        let restored = self
            .persistence_cpu
            .submit(
                crate::scribe::execution_lanes::ScribePersistenceCpuOp::RestoreReplay {
                    replayed: Box::new(replayed),
                },
            )
            .await?;
        let crate::scribe::execution_lanes::ScribePersistenceCpuResult::ReplayRestored(frozen) =
            restored
        else {
            return Err(ScribeError::Internal {
                detail: "persistence CPU lane returned the wrong replay result".to_owned(),
            });
        };
        let frozen = self.memtable.insert_replayed_frozen(*frozen)?;
        let generation = Arc::new(ImmutableGeneration::from_frozen(
            &frozen,
            (seal_key.tenant, seal_key.table.clone()),
            source_stream,
            segment_refs.clone(),
            self.wal_handle.clone(),
        ));
        Ok(PreparedReplayState::Generation {
            prepared: ReplayChunkGeneration {
                generation,
                binding,
            },
            arrow_bytes: frozen.arrow_bytes,
        })
    }

    /// Moves the current stream's identity lease into replay persistence ownership.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the lease cannot be transferred between
    /// Scribe memory categories without violating root accounting.
    pub(super) fn adopt_replay_identity_owner(
        &self,
        identity_memory: Option<crate::resources::ScribeMemoryLease>,
    ) -> Result<Option<crate::scribe::memory::ReplayIdentityOwnership>, ScribeError> {
        identity_memory
            .map(|lease| self.memory_ownership.adopt_replay_identity(lease))
            .transpose()
    }

    /// Discards reconstructed values that failed before immutable adoption.
    pub(super) fn discard_prepared_replay(
        &mut self,
        prepared: &mut VecDeque<ReplayChunkGeneration>,
    ) {
        for pending in prepared.drain(..) {
            let _ = self
                .memtable
                .discard_pending_generation(pending.generation.generation_id.0);
        }
    }

    /// Rolls back reconstructed generations that never entered serialized persistence.
    pub(super) fn rollback_prepared_replay(
        &mut self,
        prepared: &mut VecDeque<ReplayChunkGeneration>,
    ) {
        for pending in prepared.drain(..) {
            let _ = self.rollback_replayed_generation(
                pending.generation.generation_id.0,
                pending.generation.arrow_bytes,
            );
        }
    }

    /// Submits the next sorted generation while moving the sole identity owner into it.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when owner state is inconsistent or the identity lock is poisoned.
    pub(super) fn advance_replay_chunk(&mut self) -> Result<(), ScribeError> {
        let Some(mut owner) = self.replay_chunk.take() else {
            return Ok(());
        };
        let Some(next) = owner.remaining.pop_front() else {
            let identity_memory = match owner.identity.take() {
                Some(identity) => match identity.return_to_decode() {
                    Ok(identity) => Some(identity),
                    Err(error) => {
                        self.replay_chunk = Some(owner);
                        return Err(error);
                    }
                },
                None => None,
            };
            if let Some(response) = owner.response.take() {
                let _ = response.send(Ok(crate::scribe::replay::ReplayChunkResponse {
                    retirements: owner.retirements,
                    identity_memory,
                }));
            }
            return Ok(());
        };
        let next_generation = Arc::clone(&next.generation);
        let mut identity_slot = if owner.identity.is_some() {
            let Ok(identity) = next_generation.replay_identity.lock() else {
                owner.remaining.push_front(next);
                self.replay_chunk = Some(owner);
                return Err(ScribeError::Internal {
                    detail: "replay identity owner lock poisoned".to_owned(),
                });
            };
            Some(identity)
        } else {
            None
        };
        if let (Some(identity), Some(slot)) = (owner.identity.take(), identity_slot.as_mut()) {
            slot.replace(identity);
        }
        drop(identity_slot);
        let seal_key = next.generation.seal_key.clone();
        owner.current_generation = Some(next.generation.generation_id.0);
        self.pending_generations
            .entry(seal_key.clone())
            .or_default()
            .push_back(PendingGeneration {
                generation: next.generation,
                binding: next.binding,
                submitted: false,
                retry_scheduled: false,
                replay_response: None,
                replay_owned: true,
                successor: None,
            });
        self.replay_chunk = Some(owner);
        self.submit_ready(&seal_key);
        Ok(())
    }

    /// Terminates the active synchronous replay response after an owned failure.
    pub(super) fn fail_replay_chunk(&mut self, error: ScribeError) {
        if let Some(mut owner) = self.replay_chunk.take() {
            for pending in owner.remaining.drain(..) {
                let _ = self.rollback_replayed_generation(
                    pending.generation.generation_id.0,
                    pending.generation.arrow_bytes,
                );
            }
            if let Some(response) = owner.response.take() {
                let _ = response.send(Err(error));
            }
        }
    }

    /// Resolves one replay commit against the tenant-scoped durable batch fence.
    ///
    /// The canonical WAL location restores. A later exact logical retry is
    /// suppressed before Arrow reconstruction or publication. Without
    /// configured Postgres (isolated unit mode), replay uses its in-memory WAL
    /// identity checks only.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when production replay lacks terminal identity,
    /// integer conversion fails, tenant-scoped SQL is unavailable, or the
    /// durable tenant/table/batch identity contradicts digest or slice count.
    pub(super) async fn resolve_replay_fence(
        &self,
        replayed: &mut crate::scribe::replay::ReplayedSealKey,
    ) -> Result<Option<ReplayRetirement>, ScribeError> {
        if self.control_postgres.is_none() {
            return Ok(None);
        }
        if replayed.commits.is_empty() {
            return Err(ScribeError::Internal {
                detail: "production WAL replay lacks terminal commit identity".to_owned(),
            });
        }
        let commits = replayed.commits.clone();
        let mut suppressed = Vec::new();
        for commit in &commits {
            match self.resolve_replayed_commit(replayed, commit).await? {
                // Only an accepted batch was ever acknowledged, so an
                // unfenced attempt restores nothing, and neither does a
                // later attempt of an accepted batch.
                vala_sql::queries::scribe_batch_commits::ScribeBatchReplayResolution::Unfenced
                | vala_sql::queries::scribe_batch_commits::ScribeBatchReplayResolution::Suppress => {
                    suppressed.push((
                        commit.batch_id,
                        commit.wal_lsn_min.as_u64()..=commit.wal_lsn_max.as_u64(),
                    ));
                }
                vala_sql::queries::scribe_batch_commits::ScribeBatchReplayResolution::Restore => {}
            }
        }
        suppressed.extend(
            self.resolve_published_replay_batches(replayed)
                .await?
                .into_iter()
                .map(|batch_id| (batch_id, 0..=u64::MAX)),
        );
        if suppressed.is_empty() {
            return Ok(None);
        }
        retain_replayed_batches(replayed, &suppressed);
        if !replayed.data_records.is_empty() {
            return Ok(None);
        }
        let sealed_lsn = commits
            .iter()
            .map(|commit| commit.wal_lsn_max)
            .max()
            .ok_or_else(|| ScribeError::Internal {
                detail: "production WAL replay lacks a retirement watermark".to_owned(),
            })?;
        Ok(Some(ReplayRetirement {
            wal: self.wal_handle.clone(),
            segments: replayed.wal_segments.clone(),
            stream: replayed.stream,
            seal_key: replayed.seal_key.clone(),
            sealed_lsn,
        }))
    }

    /// Finds canonical WAL batches already represented by one atomic file-list publication.
    ///
    /// The durable batch fence deliberately restores the canonical WAL location because an
    /// acknowledged batch can still be hot-only. Once a tenant-qualified file-list transaction
    /// covers that batch's exact slice range, replay must suppress it before rebuilding Arrow or
    /// attempting a second physical artifact set. This is the Wyrd replacement for removing the
    /// local WAL as the persistence-winner signal.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when WAL coordinates exceed `PostgreSQL` integer bounds, the
    /// tenant-scoped read fails, or its read transaction cannot commit.
    pub(super) async fn resolve_published_replay_batches(
        &self,
        replayed: &crate::scribe::replay::ReplayedSealKey,
    ) -> Result<HashSet<[u8; 16]>, ScribeError> {
        let postgres = self
            .control_postgres
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "production WAL replay lacks control Postgres".to_owned(),
            })?;
        let mut conn = postgres.tenant_conn(replayed.seal_key.tenant).await?;
        let published_ranges: Vec<PublishedReplayRange> = sqlx::query_as(
            "SELECT wal_lsn_min, wal_lsn_max, COUNT(*)::bigint AS artifact_count, \
                    MIN(file_ordinal)::smallint AS first_ordinal, \
                    MAX(file_ordinal)::smallint AS last_ordinal \
             FROM vala.file_list \
             WHERE data_tenant_id=wyrd.current_tenant() AND namespace=$1 AND table_name=$2 \
               AND partition_granularity=$3 AND partition_start=$4 AND partition_dimensions=$5 \
               AND node_id=$6 AND writer_epoch=$7 \
             GROUP BY wal_lsn_min, wal_lsn_max",
        )
        .bind(replayed.seal_key.table.namespace.as_str())
        .bind(&replayed.seal_key.table.name)
        .bind(replayed.seal_key.partition.time().granularity_str())
        .bind(replayed.seal_key.partition.time().start_utc())
        .bind(replayed.seal_key.partition.dimension_bytes())
        .bind(replayed.stream.node_id.as_uuid())
        .bind(replayed.stream.writer_epoch.as_i64())
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(vala_sql::SqlError::from)?;
        conn.commit().await?;

        exact_published_replay_batches(&replayed.append_metas, &published_ranges)
    }

    /// Resolves one reconstructed batch against its tenant-scoped SQL fence.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for invalid SQL integer coordinates, unavailable
    /// tenant control storage, or a contradictory durable batch identity.
    pub(super) async fn resolve_replayed_commit(
        &self,
        replayed: &crate::scribe::replay::ReplayedSealKey,
        commit: &crate::scribe::replay::ReplayedCommitIdentity,
    ) -> Result<vala_sql::queries::scribe_batch_commits::ScribeBatchReplayResolution, ScribeError>
    {
        let postgres = self
            .control_postgres
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "production WAL replay lacks control Postgres".to_owned(),
            })?;
        let durable = vala_sql::queries::scribe_batch_commits::ScribeBatchCommit {
            tenant: replayed.seal_key.tenant,
            logical_table_fqn: replayed.seal_key.table.fqn(),
            batch_id: uuid::Uuid::from_bytes(commit.batch_id),
            table_version: replayed.seal_key.table_version,
            slice_set_digest: commit.slice_set_digest,
            slice_count: i32::try_from(commit.slice_count).map_err(|_| ScribeError::Internal {
                detail: "WAL replay slice count exceeds SQL integer range".to_owned(),
            })?,
            wal_node_id: replayed.stream.node_id.as_uuid(),
            wal_writer_epoch: replayed.stream.writer_epoch.as_i64(),
            wal_shard_id: i16::from(replayed.wal_lane),
            wal_segment_sequence: i64::try_from(commit.segment_sequence).map_err(|_| {
                ScribeError::Internal {
                    detail: "WAL replay segment sequence exceeds SQL bigint range".to_owned(),
                }
            })?,
            wal_lsn_min: i64::try_from(commit.wal_lsn_min.as_u64()).map_err(|_| {
                ScribeError::Internal {
                    detail: "WAL replay first LSN exceeds SQL bigint range".to_owned(),
                }
            })?,
            wal_lsn_max: i64::try_from(commit.wal_lsn_max.as_u64()).map_err(|_| {
                ScribeError::Internal {
                    detail: "WAL replay commit LSN exceeds SQL bigint range".to_owned(),
                }
            })?,
            request_id: commit.request_id,
        };
        let mut conn = postgres.tenant_conn(durable.tenant).await?;
        let resolution =
            vala_sql::queries::scribe_batch_commits::resolve_replay(&mut conn, &durable)
                .await
                .map_err(ScribeError::from)?;
        Ok(resolution)
    }

    /// Rolls back a replay generation that failed after immutable admission.
    ///
    /// The checked ledger release precedes memtable removal, matching committed
    /// retirement ordering. Admission mirrors the resulting memtable snapshot
    /// only after both owners have completed their transition.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the immutable reservation cannot be
    /// released exactly, the pending generation cannot be removed, or the
    /// resulting memtable snapshot cannot be read.
    pub(super) fn rollback_replayed_generation(
        &mut self,
        seal_id: u64,
        arrow_bytes: usize,
    ) -> Result<(), ScribeError> {
        self.memory_ownership
            .preflight_release_immutable(arrow_bytes)?;
        self.memory_ownership.release_immutable(arrow_bytes)?;
        self.memtable.discard_pending_generation(seal_id)?;
        Ok(())
    }

    /// Flushes expired buckets and retries pending persistence submissions.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when bucket selection, freezing, or generation
    /// construction fails; a full persistence queue remains pending for retry.
    pub(super) fn flush_expired(&mut self, now: std::time::Instant) -> Result<(), ScribeError> {
        let keys = self.memtable.expired_seal_keys_for_shard(self.id, now)?;
        self.flush_keys(keys, Some(SealTriggerReason::Age))?;
        let deferred = self.memtable.active_seal_keys_for_shard(self.id)?;
        self.flush_keys_at_target(deferred.into_iter().collect());
        let keys = self.wal_cap_keys()?;
        if !keys.is_empty() {
            self.flush_keys(keys, Some(SealTriggerReason::WalCap))?;
        }
        self.retry_pending();
        Ok(())
    }

    /// This shard's writable keys with records in the volume's oldest
    /// still-needed segment, once the volume's retained WAL passes its cap.
    ///
    /// Flushing exactly these keys is what lets that segment, and every
    /// released one behind it, be deleted; a key whose records are all in
    /// later segments stays writable. Keys of other shards are their own
    /// shard's to flush.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the WAL's retirement state is
    /// poisoned.
    pub(super) fn wal_cap_keys(
        &self,
    ) -> Result<Vec<crate::scribe::seal_key::SealKey>, ScribeError> {
        let retained = self.wal_handle.retained()?;
        let Some(oldest) = retained.oldest_owned else {
            return Ok(Vec::new());
        };
        if retained.bytes <= self.wal_retained_bytes {
            return Ok(Vec::new());
        }
        Ok(self
            .wal_segments
            .iter()
            .filter(|(_, segments)| segments.contains_key(&oldest))
            .map(|(key, _)| key.clone())
            .collect())
    }

    /// Flushes every active bucket owned by this shard.
    ///
    /// Generations a failed stage attempt left retryable are resubmitted first,
    /// so an explicit flush or shutdown drain re-drives them rather than
    /// waiting for the next age tick; `submit_ready` submits unsubmitted
    /// generations in FIFO order and never double-submits an in-flight one.
    /// Returns the writable rows the selected buckets held when they froze.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when active bucket selection or generation
    /// preparation fails.
    pub(super) fn flush_all(&mut self) -> Result<usize, ScribeError> {
        self.retry_pending();
        let keys = self.memtable.active_seal_keys_for_shard(self.id)?;
        let mut rows = 0;
        for key in &keys {
            rows += self.memtable.row_count(key)?;
        }
        self.flush_keys(keys, None)?;
        Ok(rows)
    }

    /// Freezes selected writable buckets and queues immutable generations.
    ///
    /// `trigger` names the lifecycle reason these keys were selected so each
    /// executed freeze counts one `bifrost_scribe_seal_total{trigger}` seal
    /// (D84). Counting here — after the empty-bucket skip and a successful
    /// freeze — is deliberate: the coordinated pressure path fans one request to
    /// every shard, so counting at the request site would over-count by the
    /// shard count, while counting at the actual freeze records exactly the
    /// buckets that sealed. Callers with no lifecycle trigger (shutdown drain)
    /// pass `None` and are not counted.
    ///
    /// On entry the shard's `seal_retry` set is unioned into the worked keys so
    /// a stranded state-A seal (freeze succeeded but a persistence-prep step
    /// failed before the accounting move) is re-driven by every lifecycle
    /// signal, including one whose own selection is empty. Per-key work is
    /// delegated to [`Self::prepare_and_queue_generation`], which guarantees the
    /// two-legal-states invariant; a failing key is recorded in `seal_retry`
    /// before the error propagates.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a bucket, memory transfer, table binding,
    /// or WAL retention operation fails. A full persistence queue leaves the
    /// generation unsubmitted for the next retry signal. On any failure the
    /// bytes remain Active-accounted and the key stays retry-reachable.
    pub(super) fn flush_keys(
        &mut self,
        keys: Vec<crate::scribe::seal_key::SealKey>,
        trigger: Option<SealTriggerReason>,
    ) -> Result<(), ScribeError> {
        // Re-drive site: every lifecycle signal that reaches `flush_keys`
        // retries the shard's stranded state-A seals, even when its own `keys`
        // selection is empty. The retry set is snapshotted (not drained) so a
        // mid-loop `?` early return leaves any not-yet-reached retry key
        // recorded for the next signal; a key leaves the set only on the
        // attempt that resolves it (completed, or nothing left to complete).
        let mut seen = HashSet::with_capacity(keys.len() + self.seal_retry.len());
        let mut worked = Vec::with_capacity(keys.len() + self.seal_retry.len());
        for seal_key in keys {
            if seen.insert(seal_key.clone()) {
                worked.push(seal_key);
            }
        }
        for seal_key in self.seal_retry.iter().cloned().collect::<Vec<_>>() {
            if seen.insert(seal_key.clone()) {
                worked.push(seal_key);
            }
        }

        let mut members = 0;
        let flushed = self.flush_worked_keys(worked, trigger, &mut members);
        if let Some(trigger) = trigger {
            record_flush(trigger.as_label(), members);
        }
        flushed
    }

    /// Freezes and queues each of `worked` for [`Self::flush_keys`], counting
    /// every fresh freeze in `members`, including those before a failure.
    ///
    /// # Errors
    ///
    /// Returns the first key's bucket, memory transfer, table binding, or WAL
    /// retention failure; that key stays in `seal_retry`.
    pub(super) fn flush_worked_keys(
        &mut self,
        worked: Vec<crate::scribe::seal_key::SealKey>,
        trigger: Option<SealTriggerReason>,
        members: &mut usize,
    ) -> Result<(), ScribeError> {
        for seal_key in worked {
            // A writable bucket is the fresh-seal path. With no writable bucket
            // the key is only worth touching when a stranded pending frozen
            // generation exists AND was never queued; otherwise it is a stale
            // retry mark or an already-completed seal, so dropping the mark and
            // skipping is the safe no-op (no double freeze, move, or queue).
            let has_rows = self.memtable.row_count(&seal_key)? > 0;
            if !has_rows {
                let strandable = !self.pending_generations.contains_key(&seal_key)
                    && self.memtable.has_pending_frozen(&seal_key)?;
                if !strandable {
                    self.seal_retry.remove(&seal_key);
                    continue;
                }
            }

            // freeze is retry-safe: with a writable bucket it produces a new
            // pending entry; with none it returns the existing stranded one.
            // The seal is counted only for a newly created pending entry so a
            // retried freeze never double-counts `bifrost_scribe_seal_total`.
            let active_bytes = self.memtable.writable_bytes(&seal_key)?;
            if has_rows && self.defers_freeze(trigger, active_bytes)? {
                continue;
            }
            if let Err(error) = self
                .memory_ownership
                .preflight_move_active_to_immutable(active_bytes)
            {
                self.seal_retry.insert(seal_key.clone());
                return Err(error);
            }
            let frozen = self.memtable.freeze(&seal_key)?;
            if has_rows && let Some(trigger) = trigger {
                record_seal(trigger);
                *members += 1;
            }

            if self.persistence.is_none() {
                // No persistence target: the accounting move is the terminal
                // legal state for this path (semantics unchanged by this task).
                self.memory_ownership
                    .move_active_to_immutable(frozen.arrow_bytes)?;
                self.seal_retry.remove(&seal_key);
                continue;
            }

            // All fallible persistence-prep completes BEFORE the accounting
            // move, so a failure here leaves bytes Active-accounted and the
            // segment map intact (state A). Record the key for retry before
            // propagating so a later lifecycle signal re-drives it.
            match self.prepare_and_queue_generation(&seal_key, &frozen) {
                Ok(()) => {
                    self.seal_retry.remove(&seal_key);
                }
                Err(error) => {
                    self.seal_retry.insert(seal_key.clone());
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Reports whether a key selected by its size target or by memory
    /// pressure, holding `active_bytes`, stays writable for now because the
    /// pod's frozen bytes awaiting staging or upload would pass
    /// `freeze_limit_bytes`.
    ///
    /// The key keeps its rows, WAL pins and memtable-budget charge; the next
    /// group that touches it, pressure signal or lifecycle tick freezes it
    /// once staging drains. A pod holding no frozen bytes always freezes, so
    /// one key larger than the limit still progresses. Dwell, WAL-cap and
    /// shutdown freezes never defer.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the immutable ledger is poisoned.
    pub(super) fn defers_freeze(
        &self,
        trigger: Option<SealTriggerReason>,
        active_bytes: usize,
    ) -> Result<bool, ScribeError> {
        if !matches!(
            trigger,
            Some(SealTriggerReason::Size | SealTriggerReason::Pressure)
        ) {
            return Ok(false);
        }
        let frozen = self.memory_ownership.immutable_bytes()?;
        Ok(frozen > 0 && frozen.saturating_add(active_bytes) > self.freeze_limit_bytes)
    }

    /// Runs every fallible persistence-prep step for one frozen generation
    /// before the accounting move, then queues it through the infallible tail.
    ///
    /// This is the transactional pivot of the seal path. Table-binding
    /// resolution and informational WAL-segment capture execute before
    /// `move_active_to_immutable`, and the ledger move (T52
    /// net-zero, poison-only failure) is the last fallible step, run
    /// immediately before the infallible queue push. As a result a single-step
    /// failure leaves exactly one of two states: (A) prep failed, bytes remain
    /// Active-accounted and the `wal_segments`
    /// entry is intact for an identical retry; or (B) the generation is queued,
    /// bytes are Immutable-accounted, and its segments are retained. There is
    /// no state in which bytes are Immutable-accounted with no queued
    /// generation. Segment references remain discovery/replay facts while the
    /// open shard owner or a closed cohort still reaches them; the last
    /// committed member retires a segment no other owner references.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] when the table binding cannot be
    /// resolved, or propagates [`ScribeError`] from the ledger move (poison
    /// only). Every such failure occurs at or before the
    /// accounting move, so no partial queue or Immutable accounting is left
    /// behind.
    pub(super) fn prepare_and_queue_generation(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        frozen: &crate::scribe::memtable::FrozenMemtable,
    ) -> Result<(), ScribeError> {
        let binding =
            crate::catalog::TenantTableBinding::resolve((seal_key.tenant, seal_key.table.clone()))
                .map_err(|error| ScribeError::Internal {
                    detail: error.to_string(),
                })?;
        // These references locate replay bytes; deletion waits for every owner.
        let segment_refs = self
            .wal_segments
            .get(seal_key)
            .map(|segments| {
                segments
                    .values()
                    .map(|segment| segment.reference())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // Accounting move is the last fallible step; everything below is
        // infallible, so no fallible step runs between the move and the queue
        // push (AC1).
        self.memory_ownership
            .move_active_to_immutable(frozen.arrow_bytes)?;
        self.wal_segments.remove(seal_key);
        tracing::debug!(
            tenant = %seal_key.tenant,
            table = %seal_key.table,
            shard_id = self.id,
            writer_epoch = self.stream.writer_epoch.as_i64(),
            shard_generation = ?segment_refs.first().map(|segment| &segment.path),
            cohort_id = ?segment_refs.first().map(|segment| &segment.path),
            member_generation = frozen.seal_id,
            terminal = false,
            "Scribe shard rotation member queued"
        );
        let generation = Arc::new(ImmutableGeneration::from_frozen(
            frozen,
            (seal_key.tenant, seal_key.table.clone()),
            self.stream,
            segment_refs,
            self.wal_handle.clone(),
        ));
        let queue = self
            .pending_generations
            .entry(seal_key.clone())
            .or_default();
        queue.push_back(PendingGeneration {
            generation,
            binding,
            submitted: false,
            retry_scheduled: false,
            replay_response: None,
            replay_owned: false,
            successor: None,
        });
        self.submit_ready(seal_key);
        Ok(())
    }

    /// Submits every generation of one seal key that can stage now, oldest first.
    ///
    /// A key's live generations stage concurrently: each submission behind an
    /// in-flight generation takes that generation's ordering link, so the
    /// encodes and fsyncs overlap while staged records and manifest advances
    /// still land in FIFO order (see
    /// [`crate::scribe::persistence::StagingOrder`]). The walk stops at a full
    /// persistence queue, so no generation is submitted ahead of an older
    /// unsubmitted one, and at an in-flight generation whose link a failed
    /// submission already consumed; that generation's completion re-drives the
    /// key. Replay generations stage alone: one is submitted only as the queue
    /// front, and nothing is submitted behind it.
    pub(super) fn submit_ready(&mut self, seal_key: &crate::scribe::seal_key::SealKey) {
        let mut index = 0;
        loop {
            let Some(queue) = self.pending_generations.get_mut(seal_key) else {
                return;
            };
            let Some(entry) = queue.get(index) else {
                return;
            };
            let replay = entry.replay_owned || entry.replay_response.is_some();
            if replay && index > 0 {
                return;
            }
            if entry.submitted {
                if replay {
                    return;
                }
                index += 1;
                continue;
            }
            let predecessor = match index.checked_sub(1) {
                None => None,
                Some(previous) => {
                    let Some(link) = queue
                        .get_mut(previous)
                        .and_then(|previous| previous.successor.take())
                    else {
                        return;
                    };
                    Some(link)
                }
            };
            if !self.submit_at(seal_key, index, predecessor) || replay {
                return;
            }
            index += 1;
        }
    }

    /// Attempts a non-blocking submission of one queued generation.
    ///
    /// Returns whether the generation entered the persistence queue. A full
    /// queue hands `predecessor` back to the previous generation and leaves
    /// this one unsubmitted, so a later flush or completion event retries it
    /// without changing FIFO order.
    pub(super) fn submit_at(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        index: usize,
        predecessor: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> bool {
        let Some(persistence) = &self.persistence else {
            return false;
        };
        let Some(queue) = self.pending_generations.get_mut(seal_key) else {
            return false;
        };
        let Some(front) = queue.get_mut(index) else {
            return false;
        };
        let generation = Arc::clone(&front.generation);
        let binding = front.binding.clone();
        let (successor_tx, successor_rx) = tokio::sync::oneshot::channel();
        let result = persistence.try_submit(PersistenceJob {
            generation: Arc::clone(&generation),
            binding,
            completion_tx: self.completion_tx.clone(),
            completion_waiter: None,
            order: crate::scribe::persistence::StagingOrder {
                predecessor,
                successor: Some(successor_tx),
            },
        });
        let refused = match result {
            Ok(()) => {
                front.submitted = true;
                front.successor = Some(successor_rx);
                None
            }
            Err(PersistenceSubmitError::Full(job)) => Some((job, false)),
            Err(PersistenceSubmitError::Closed(job)) => Some((job, true)),
        };
        let Some((mut job, closed)) = refused else {
            return true;
        };
        if let Some(previous) = index
            .checked_sub(1)
            .and_then(|previous| queue.get_mut(previous))
        {
            previous.successor = job.order.predecessor.take();
        }
        let Some(front) = queue.get_mut(index) else {
            return false;
        };
        if !front.replay_owned {
            return false;
        }
        let generation_id = generation.generation_id.0;
        if closed {
            self.fail_active_replay_submission(
                seal_key,
                generation_id,
                ScribeError::Internal {
                    detail: "Scribe persistence queue closed during replay".to_owned(),
                },
            );
            return false;
        }
        if !front.retry_scheduled {
            front.retry_scheduled = true;
            let persistence = Arc::clone(persistence);
            let completion_tx = self.completion_tx.clone();
            let seal_key = seal_key.clone();
            Handle::current().spawn(async move {
                let progress = persistence.wait_for_submission_progress().await;
                let _ = completion_tx
                    .send(ShardCommand::RetryReplayPersistence {
                        seal_key: Box::new(seal_key),
                        generation_id,
                        progress,
                    })
                    .await;
            });
        }
        false
    }

    /// Re-drives the active replay generation after bounded queue progress.
    pub(super) fn retry_replay_persistence(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
        progress: Result<(), ScribeError>,
    ) {
        let Some(front) = self
            .pending_generations
            .get_mut(seal_key)
            .and_then(VecDeque::front_mut)
        else {
            return;
        };
        if front.generation.generation_id.0 != generation_id || !front.replay_owned {
            return;
        }
        front.retry_scheduled = false;
        if let Err(error) = progress {
            self.fail_active_replay_submission(seal_key, generation_id, error);
            return;
        }
        self.submit_ready(seal_key);
    }

    /// Rolls back a replay generation that could not enter persistence.
    pub(super) fn fail_active_replay_submission(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
        error: ScribeError,
    ) {
        let pending = self
            .pending_generations
            .get_mut(seal_key)
            .and_then(|queue| {
                (queue.front().is_some_and(|front| {
                    front.generation.generation_id.0 == generation_id && front.replay_owned
                }))
                .then(|| queue.pop_front())
                .flatten()
            });
        if self
            .pending_generations
            .get(seal_key)
            .is_some_and(VecDeque::is_empty)
        {
            self.pending_generations.remove(seal_key);
        }
        if let Some(pending) = pending {
            let rollback = self.rollback_replayed_generation(
                pending.generation.generation_id.0,
                pending.generation.arrow_bytes,
            );
            if let Err(rollback_error) = rollback {
                self.fail_replay_chunk(rollback_error);
                return;
            }
        }
        self.fail_replay_chunk(error);
    }

    /// Retries the oldest unsubmitted generation for every seal key.
    pub(super) fn retry_pending(&mut self) {
        let keys = self.pending_generations.keys().cloned().collect::<Vec<_>>();
        for key in keys {
            self.submit_ready(&key);
        }
    }

    /// Retires all committed generations on the current lifecycle sweep.
    ///
    /// A generation is eligible the moment its state is
    /// `ImmutableState::Durable`, which is reached once its rows are a staged
    /// member; the staged record is the replay watermark for its WAL range.
    /// Retirement ordering is
    /// preserved: the generation's memory ownership is settled before `ScribeWalIoOp::RetireWal` is submitted, so WAL
    /// segment refcounts are released last.
    ///
    /// A failed WAL retirement is logged and remains recoverable on the next
    /// lifecycle pass.
    ///
    /// Awaits every physical retirement this pass started; the owner itself
    /// uses [`Self::start_retirement`], which does not.
    ///
    /// # Errors
    ///
    /// Returns the ownership-transition error from
    /// [`Self::retire_committed_generation`], or an internal error when a
    /// retirement job panicked.
    ///
    /// # Cancellation
    ///
    /// Cancellation may leave a generation retained; its memory and WAL
    /// references remain owned until the next retirement pass.
    #[cfg(test)]
    pub(super) async fn retire_committed(&mut self) -> Result<(), ScribeError> {
        self.start_retirement()?;
        self.cleanup
            .finished()
            .await
            .map_err(|_| ScribeError::Internal {
                detail: "WAL cleanup ended before answering".to_owned(),
            })?
    }

    /// Settles every committed generation's ownership and starts its physical
    /// WAL retirement in the background.
    ///
    /// Ownership settles here, in order, before each `RetireWal` is spawned,
    /// so WAL segment refcounts are still released last. Only the physical
    /// retirement (manifest frontier, recycle, delete) runs after this
    /// returns: its result changes no owner state, and a failure stays
    /// deferred in the WAL for the next pass. The owner therefore returns to
    /// dispatching appends instead of waiting on cleanup IO. The returned
    /// handles let a caller that needs the physical boundary await it.
    ///
    /// # Errors
    ///
    /// Returns the ownership-transition error from
    /// [`Self::retire_committed_generation`]; retirements already started
    /// keep running.
    pub(super) fn start_retirement(&mut self) -> Result<(), ScribeError> {
        let below = self.registered_wal_bound();
        let generation_ids = self
            .retained_generations
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for generation_id in generation_ids {
            let Some(retained) = self.retire_committed_generation(generation_id)? else {
                continue;
            };
            self.cleanup.retire(retained.wal_segments, below);
        }
        Ok(())
    }

    /// The LSN below which every append this shard made has registered its
    /// segments with an owner here.
    ///
    /// A group still writing may append at or above its dispatch floor
    /// without any owner here knowing the segment yet; any later group
    /// appends at or above the volume's current next LSN. Retirement runs in
    /// the background, so it releases only append claims below this bound.
    pub(super) fn registered_wal_bound(&self) -> crate::scribe::wal::WalLsn {
        [&self.pipeline.older, &self.pipeline.newer]
            .into_iter()
            .flatten()
            .filter(|group| matches!(group.stage, GroupStage::Writing(_)))
            .map(|group| group.meta.wal_floor)
            .min()
            .unwrap_or_else(|| self.wal_handle.next_lsn())
    }

    /// Releases one committed generation's governed immutable and memtable ownership once.
    ///
    /// The generation's exact bytes leave the shard ledger and move into its
    /// shared [`crate::scribe::memory::RetainedArrowCharge`] rather than back
    /// to the root, so a live capture or opened read still holding its Arrow
    /// keeps them charged until it drops; with no such holder they return when
    /// the memtable drops the generation.
    ///
    /// Replay uses this transition as soon as a published member is terminal,
    /// while leaving the retained generation and its cohort vote in place for
    /// the later physical-WAL retirement pass.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when retirement accounting is inconsistent,
    /// poisoned, or cannot commit the exact planned generation transition.
    pub(super) fn release_committed_generation_memory(
        &mut self,
        generation_id: u64,
    ) -> Result<bool, ScribeError> {
        let Some(retained) = self.retained_generations.get(&generation_id) else {
            return Ok(false);
        };
        if retained.memory_released {
            return Ok(true);
        }
        let arrow_bytes = retained.arrow_bytes;
        let Some(token) = self.memtable.plan_committed_retirement(generation_id)? else {
            return Ok(false);
        };
        if token.arrow_bytes != arrow_bytes {
            self.memory_ownership.poison();
            return Err(ScribeError::Internal {
                detail: format!("retirement bytes mismatch for generation {generation_id}"),
            });
        }
        self.memory_ownership
            .preflight_release_immutable(token.arrow_bytes)?;
        #[cfg(test)]
        if self.fail_next_retirement_release {
            self.fail_next_retirement_release = false;
            self.memory_ownership.poison();
            return Err(ScribeError::Internal {
                detail: "injected immutable retirement release failure".to_owned(),
            });
        }
        let retained = self.memory_ownership.detach_immutable(token.arrow_bytes)?;
        if let Err(error) = self.memtable.commit_retirement(token, retained) {
            self.memory_ownership.poison();
            return Err(error);
        }
        self.retained_generations
            .get_mut(&generation_id)
            .ok_or_else(|| ScribeError::Internal {
                detail: "retained generation disappeared during memory release".to_owned(),
            })?
            .memory_released = true;
        record_retirement(arrow_bytes);
        Ok(true)
    }

    /// Releases one committed generation's remaining cohort and WAL ownership.
    ///
    /// The returned WAL ownership remains retained so the caller can choose the
    /// safe IO boundary for segment retirement. This is required during replay,
    /// where submitting WAL work from the sole WAL worker would self-deadlock.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when retirement accounting is inconsistent,
    /// poisoned, or cannot commit the exact planned generation transition.
    pub(super) fn retire_committed_generation(
        &mut self,
        generation_id: u64,
    ) -> Result<Option<RetainedGeneration>, ScribeError> {
        if !self.release_committed_generation_memory(generation_id)? {
            return Ok(None);
        }
        let Some(mut retained) = self.retained_generations.remove(&generation_id) else {
            return Ok(None);
        };
        if let Some(index) = self
            .rotation_cohorts
            .iter_mut()
            .position(|cohort| cohort.pending_member_seal_ids.contains(&generation_id))
        {
            let terminal = self.rotation_cohorts[index].complete_member(generation_id);
            if terminal {
                let cohort = self
                    .rotation_cohorts
                    .remove(index)
                    .expect("cohort index was selected from this deque");
                retained.wal_segments = cohort.wal_segments;
            } else {
                retained.wal_segments.clear();
            }
        } else {
            // Selective members carry replay/discovery references only while
            // another owner still reaches the segment. The last member to
            // commit after every active bucket, pending or retained member,
            // and cohort has let go is its sole remaining retirement owner.
            let referenced = self.referenced_wal_paths();
            retained
                .wal_segments
                .retain(|segment| !referenced.contains(&segment.path));
        }
        Ok(Some(retained))
    }

    /// Collects every WAL path still reachable from this shard's owners.
    ///
    /// Active buckets, queued and retained generations, and rotation cohorts
    /// each keep replay bytes alive. A committed selective member may retire a
    /// segment only when it is absent from this set; segments still current
    /// are additionally skipped by the WAL itself.
    pub(super) fn referenced_wal_paths(&self) -> HashSet<std::path::PathBuf> {
        let active = self
            .wal_segments
            .values()
            .flat_map(|segments| segments.keys().cloned());
        let pending = self.pending_generations.values().flat_map(|queue| {
            queue.iter().flat_map(|pending| {
                pending
                    .generation
                    .wal_segments
                    .iter()
                    .map(|segment| segment.path.clone())
            })
        });
        let retained = self.retained_generations.values().flat_map(|retained| {
            retained
                .wal_segments
                .iter()
                .map(|segment| segment.path.clone())
        });
        let cohorts = self.rotation_cohorts.iter().flat_map(|cohort| {
            cohort
                .wal_segments
                .iter()
                .map(|segment| segment.path.clone())
        });
        active
            .chain(pending)
            .chain(retained)
            .chain(cohorts)
            .collect()
    }

    /// Reconciles one persistence result with this owner's FIFO generation queue.
    ///
    /// Successful publication moves the generation, wherever it sits in its
    /// key's queue, to retained state and submits the key's ready
    /// generations. Failures mark only that generation retryable and deliver
    /// the error to its waiter.
    ///
    /// # Errors
    ///
    /// Returns the same publication failure delivered to the caller waiter, or
    /// an invariant error when the owning FIFO cannot advance exactly once.
    pub(super) fn handle_persistence_completion(
        &mut self,
        mut completion: PersistenceCompletion,
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> Result<(), String> {
        let mut replay_identity = completion.replay_identity.take();
        let generation_id = completion.generation_id.0;
        let owner = self.pending_generations.iter().find_map(|(key, queue)| {
            queue
                .iter()
                .find(|pending| {
                    pending.submitted && pending.generation.generation_id.0 == generation_id
                })
                .map(|pending| (key.clone(), pending.replay_owned))
        });
        let Some((seal_key, replay_owned)) = owner else {
            return self.handle_unowned_completion(completion, waiter);
        };
        self.trace_persistence_settlement(&seal_key, generation_id, completion.error.is_some());
        if let Some(error) = completion.error.as_ref() {
            let detail = error.clone();
            tracing::warn!(error = %error, generation_id, "shard persistence failed; retaining immutable generation");
            return self.fail_persistence_completion(
                &seal_key,
                generation_id,
                replay_owned,
                &mut replay_identity,
                detail,
                waiter,
            );
        }
        let Some(evidence) = completion.durable.take() else {
            let detail = "persistence completion omitted its durable evidence".to_owned();
            return self.fail_persistence_completion(
                &seal_key,
                generation_id,
                replay_owned,
                &mut replay_identity,
                detail,
                waiter,
            );
        };
        if let Err(error) = self.memtable.complete_durable(generation_id, evidence) {
            let detail = error.to_string();
            tracing::warn!(error = %error, generation_id, "shard persistence completion could not publish generation");
            return self.fail_persistence_completion(
                &seal_key,
                generation_id,
                replay_owned,
                &mut replay_identity,
                detail,
                waiter,
            );
        }
        let Some(queue) = self.pending_generations.get_mut(&seal_key) else {
            return Err("persistence completion queue disappeared".to_owned());
        };
        let Some(mut front) = queue
            .iter()
            .position(|pending| pending.generation.generation_id.0 == generation_id)
            .and_then(|position| queue.remove(position))
        else {
            return Err("persistence completion generation left its queue".to_owned());
        };
        self.retained_generations.insert(
            generation_id,
            RetainedGeneration {
                arrow_bytes: completion.arrow_bytes,
                memory_released: false,
                wal_segments: completion.wal_segments,
                replay_identity: Arc::new(Mutex::new(None)),
            },
        );
        if queue.is_empty() {
            self.pending_generations.remove(&seal_key);
        }
        if front.replay_owned {
            self.complete_owned_replay_generation(&front, generation_id, replay_identity.take())?;
        }
        if let Some(replay_response) = front.replay_response.take() {
            self.complete_single_replay_generation(
                &front,
                generation_id,
                replay_identity,
                replay_response,
            )?;
        }
        Self::send_waiter_success(waiter);
        if self.persistence.is_some() {
            self.submit_ready(&seal_key);
        }
        Ok(())
    }

    /// Retains one failed generation and propagates its terminal replay result.
    ///
    /// Replay identity returns to the active chunk before failure settlement so
    /// its sole root lease remains owned until the replay waiter observes the error.
    ///
    /// # Errors
    ///
    /// Always returns the supplied persistence failure after every owner and
    /// waiter has observed the same terminal detail.
    pub(super) fn fail_persistence_completion(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
        replay_owned: bool,
        replay_identity: &mut Option<crate::scribe::memory::ReplayIdentityOwnership>,
        detail: String,
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> Result<(), String> {
        self.mark_retryable(seal_key, generation_id);
        if replay_owned {
            if let Some(owner) = self.replay_chunk.as_mut() {
                owner.identity = replay_identity.take();
            }
            self.fail_replay_chunk(ScribeError::Internal {
                detail: detail.clone(),
            });
        }
        self.send_replay_error(seal_key, generation_id, &detail);
        Self::send_waiter_error(waiter, detail.clone());
        Err(detail)
    }

    /// Emits the full shard and cohort identity for one terminal persistence result.
    ///
    /// The cohort path remains the stable local identity shared by the shard
    /// generation and cohort fields while member generations settle independently.
    pub(super) fn trace_persistence_settlement(
        &self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
        failed: bool,
    ) {
        let cohort_id = self
            .rotation_cohorts
            .iter()
            .find(|cohort| cohort.pending_member_seal_ids.contains(&generation_id))
            .and_then(|cohort| cohort.wal_segments.first())
            .map(|segment| &segment.path);
        tracing::debug!(
            tenant = %seal_key.tenant,
            table = %seal_key.table,
            shard_id = self.id,
            writer_epoch = self.stream.writer_epoch.as_i64(),
            shard_generation = ?cohort_id,
            cohort_id = ?cohort_id,
            member_generation = generation_id,
            terminal = true,
            outcome = if failed { "failed" } else { "committed" },
            "Scribe shard persistence settlement received"
        );
    }

    /// Delivers a successful completion to an optional persistence waiter.
    pub(super) fn send_waiter_success(
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) {
        if let Some(waiter) = waiter {
            let _ = waiter.send(Ok(()));
        }
    }

    /// Settles one serialized replay generation and advances the chunk owner.
    ///
    /// # Errors
    ///
    /// Returns an invariant detail when retirement, active-owner identity, or
    /// next-generation submission cannot advance exactly once.
    pub(super) fn complete_replay_generation(
        &mut self,
        front: &PendingGeneration,
        generation_id: u64,
        replay_identity: Option<crate::scribe::memory::ReplayIdentityOwnership>,
    ) -> Result<(), ScribeError> {
        let released = self.release_committed_generation_memory(generation_id);
        match released {
            Ok(true) => {}
            Ok(false) => {
                return Err(ScribeError::Internal {
                    detail: format!(
                        "replay generation {generation_id} was not eligible for memory release"
                    ),
                });
            }
            Err(error) => {
                if let Some(identity) = replay_identity {
                    self.retained_generations
                        .get(&generation_id)
                        .ok_or_else(|| ScribeError::Internal {
                            detail: "replay retirement lost retained generation".to_owned(),
                        })?
                        .replay_identity
                        .lock()
                        .map_err(|_| ScribeError::Internal {
                            detail: "retained replay identity lock poisoned".to_owned(),
                        })?
                        .replace(identity);
                }
                return Err(error);
            }
        }
        let Some(owner) = self.replay_chunk.as_mut() else {
            return Err(ScribeError::Internal {
                detail: "replay completion lost its chunk owner".to_owned(),
            });
        };
        if owner.current_generation != Some(generation_id) {
            return Err(ScribeError::Internal {
                detail: "replay completion does not match the active generation".to_owned(),
            });
        }
        owner.current_generation = None;
        owner.identity = replay_identity;
        owner.retirements.push(ReplayRetirement {
            wal: self.wal_handle.clone(),
            segments: Vec::new(),
            stream: front.generation.stream,
            seal_key: front.generation.seal_key.clone(),
            sealed_lsn: front.generation.wal_lsn_max,
        });
        self.advance_replay_chunk()
    }

    /// Completes one replay generation and terminally settles any advancement failure.
    ///
    /// The visibility result and synchronous WAL replay response observe the
    /// same failure. Remaining reconstructed generations are rolled back by
    /// [`Self::fail_replay_chunk`] before the visibility result returns.
    ///
    /// # Errors
    ///
    /// Returns the replay completion invariant or advancement failure after
    /// the active chunk response and remaining ownership have been settled.
    pub(super) fn complete_owned_replay_generation(
        &mut self,
        front: &PendingGeneration,
        generation_id: u64,
        replay_identity: Option<crate::scribe::memory::ReplayIdentityOwnership>,
    ) -> Result<(), String> {
        match self.complete_replay_generation(front, generation_id, replay_identity) {
            Ok(()) => Ok(()),
            Err(error) => {
                let detail = error.to_string();
                self.fail_replay_chunk(error);
                Err(detail)
            }
        }
    }

    /// Completes the retained single-generation replay compatibility path.
    ///
    /// # Errors
    ///
    /// Returns the retirement or identity-restoration failure delivered to the
    /// synchronous replay caller.
    pub(super) fn complete_single_replay_generation(
        &mut self,
        front: &PendingGeneration,
        generation_id: u64,
        replay_identity: Option<crate::scribe::memory::ReplayIdentityOwnership>,
        response: tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    ) -> Result<(), String> {
        let result = self
            .release_committed_generation_memory(generation_id)
            .and_then(|released| {
                if released {
                    Ok(())
                } else {
                    Err(ScribeError::Internal {
                        detail: format!(
                            "replay generation {generation_id} was not eligible for memory release"
                        ),
                    })
                }
            })
            .and_then(|()| {
                let identity_memory = replay_identity
                    .map(crate::scribe::memory::ReplayIdentityOwnership::return_to_decode)
                    .transpose()?;
                Ok(crate::scribe::replay::ReplayChunkResponse {
                    retirements: vec![ReplayRetirement {
                        wal: self.wal_handle.clone(),
                        segments: Vec::new(),
                        stream: front.generation.stream,
                        seal_key: front.generation.seal_key.clone(),
                        sealed_lsn: front.generation.wal_lsn_max,
                    }],
                    identity_memory,
                })
            });
        let detail = result.as_ref().err().map(ToString::to_string);
        let _ = response.send(result);
        detail.map_or(Ok(()), Err)
    }

    /// Returns one queued generation of a seal key by generation id.
    pub(super) fn pending_mut(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
    ) -> Option<&mut PendingGeneration> {
        self.pending_generations
            .get_mut(seal_key)?
            .iter_mut()
            .find(|pending| pending.generation.generation_id.0 == generation_id)
    }

    /// Marks one queued generation for a later persistence retry.
    ///
    /// Its ordering link is dropped with the failed attempt, so the key's
    /// later in-flight generations fail and are retried behind it.
    pub(super) fn mark_retryable(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
    ) {
        if let Some(pending) = self.pending_mut(seal_key, generation_id) {
            pending.submitted = false;
            pending.successor = None;
        }
    }

    /// Fails and detaches the replay waiter owned by one retryable generation.
    pub(super) fn send_replay_error(
        &mut self,
        seal_key: &crate::scribe::seal_key::SealKey,
        generation_id: u64,
        detail: &str,
    ) {
        let response = self
            .pending_mut(seal_key, generation_id)
            .and_then(|pending| pending.replay_response.take());
        if let Some(response) = response {
            let _ = response.send(Err(ScribeError::Internal {
                detail: detail.to_owned(),
            }));
        }
    }

    /// Delivers a persistence failure to an optional post-commit waiter.
    pub(super) fn send_waiter_error(
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
        detail: String,
    ) {
        if let Some(waiter) = waiter {
            let _ = waiter.send(Err(detail));
        }
    }

    /// Reconciles a replayed or otherwise unqueued completion with the memtable.
    ///
    /// # Errors
    ///
    /// Returns the same persistence or publication failure delivered to the
    /// caller waiter.
    pub(super) fn handle_unowned_completion(
        &mut self,
        completion: PersistenceCompletion,
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> Result<(), String> {
        let generation_id = completion.generation_id.0;
        if let Some(error) = completion.error {
            Self::send_waiter_error(waiter, error.clone());
            return Err(error);
        }
        let Some(evidence) = completion.durable else {
            let detail = "persistence completion omitted its durable evidence".to_owned();
            Self::send_waiter_error(waiter, detail.clone());
            return Err(detail);
        };
        if let Err(error) = self.memtable.complete_durable(generation_id, evidence) {
            let detail = error.to_string();
            Self::send_waiter_error(waiter, detail.clone());
            return Err(detail);
        }
        self.retained_generations.insert(
            generation_id,
            RetainedGeneration {
                arrow_bytes: completion.arrow_bytes,
                memory_released: false,
                wal_segments: completion.wal_segments,
                replay_identity: Arc::new(Mutex::new(None)),
            },
        );
        if let Some(waiter) = waiter {
            let _ = waiter.send(Ok(()));
        }
        Ok(())
    }
}
