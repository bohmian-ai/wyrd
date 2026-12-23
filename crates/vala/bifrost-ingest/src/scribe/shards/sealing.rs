//! Shard sealing, pending generation persistence queues, completion handling, and WAL/memory retirement.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use tokio::runtime::Handle;

use crate::contracts::ScribeError;
use crate::scribe::memtable::SealTriggerReason;
use crate::scribe::persistence::{
    ImmutableGeneration, PersistenceCompletion, PersistenceJob, PersistenceSubmitError,
};

use super::group_pipeline::GroupStage;
use super::replay::ReplayRetirement;
use super::{ShardCommand, ShardOwner, record_flush, record_retirement, record_seal};

/// Every segment one group wrote, under each seal key that must retain it.
pub(super) type KeyedSegments = Vec<(
    crate::scribe::seal_key::SealKey,
    Arc<crate::scribe::wal::WalSegment>,
)>;

pub(super) type WalSegmentsByKey = HashMap<
    crate::scribe::seal_key::SealKey,
    HashMap<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>,
>;

#[derive(Debug)]
pub(super) struct PendingGeneration {
    pub(super) generation: Arc<ImmutableGeneration>,
    pub(super) binding: crate::catalog::TenantTableBinding,
    pub(super) submitted: bool,
    /// Whether replay owns one queued wakeup for a full persistence queue.
    pub(super) retry_scheduled: bool,
    pub(super) replay_response: Option<
        tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    >,
    /// Whether this generation belongs to the shard's synchronous replay owner.
    pub(super) replay_owned: bool,
    /// Ordering link the key's next generation waits on before its staged
    /// record; held while this generation is in flight until a later
    /// submission takes it (see [`crate::scribe::persistence::StagingOrder`]).
    pub(super) successor: Option<tokio::sync::oneshot::Receiver<()>>,
}

pub(super) type PendingGenerationsByKey =
    HashMap<crate::scribe::seal_key::SealKey, VecDeque<PendingGeneration>>;

#[derive(Debug, Clone)]
pub(super) struct RetainedGeneration {
    pub(super) arrow_bytes: usize,
    /// Whether governed Arrow and memtable ownership has already been released.
    pub(super) memory_released: bool,
    pub(super) wal_segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Replay identity retained when committed retirement cannot finish.
    pub(super) replay_identity: Arc<Mutex<Option<crate::scribe::memory::ReplayIdentityOwnership>>>,
}

impl ShardOwner {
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
    fn flush_worked_keys(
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
    fn defers_freeze(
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
    fn prepare_and_queue_generation(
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
    fn submit_at(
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
    fn fail_active_replay_submission(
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
    fn registered_wal_bound(&self) -> crate::scribe::wal::WalLsn {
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
    fn release_committed_generation_memory(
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
    fn referenced_wal_paths(&self) -> HashSet<std::path::PathBuf> {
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
    fn fail_persistence_completion(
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
    fn trace_persistence_settlement(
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
    fn send_waiter_success(waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>) {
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
    fn complete_replay_generation(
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
    fn complete_owned_replay_generation(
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
    fn complete_single_replay_generation(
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
    fn pending_mut(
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
    fn mark_retryable(&mut self, seal_key: &crate::scribe::seal_key::SealKey, generation_id: u64) {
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
    fn handle_unowned_completion(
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

    /// Arms the next retirement after both preflights but before any release mutation.
    #[cfg(test)]
    pub(super) fn arm_retirement_release_fault_for_test(&mut self) {
        self.fail_next_retirement_release = true;
    }
}
