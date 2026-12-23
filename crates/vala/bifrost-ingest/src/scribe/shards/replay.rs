//! WAL replay chunk preparation, published-range suppression, and rotation cohorts.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::contracts::ScribeError;
use crate::scribe::persistence::ImmutableGeneration;
use crate::scribe::wal::WalHandle;
use crate::stream_identity::StreamIdentity;

use super::ShardOwner;
use super::sealing::PendingGeneration;

/// One reconstructed generation waiting behind the sole replay identity owner.
#[derive(Debug)]
pub(super) struct ReplayChunkGeneration {
    /// Immutable generation prepared from one sorted seal-key state.
    pub(super) generation: Arc<ImmutableGeneration>,
    /// Catalog binding used by the persistence worker.
    pub(super) binding: crate::catalog::TenantTableBinding,
}

/// Result of preparing one sorted seal-key state from a replay chunk.
pub(super) enum PreparedReplayState {
    /// Durable identity already exists, so only WAL retirement remains.
    Retired(ReplayRetirement),
    /// Reconstructed generation and its exact Arrow ownership.
    Generation {
        /// Generation ready for serialized persistence.
        prepared: ReplayChunkGeneration,
        /// Exact reconstructed Arrow bytes adopted by the chunk owner.
        arrow_bytes: usize,
    },
}

/// Serializes every generation from one replay chunk through one identity lease.
#[derive(Debug)]
pub(super) struct ReplayChunkOwner {
    /// Prepared generations not yet submitted, in stable seal-key order.
    pub(super) remaining: VecDeque<ReplayChunkGeneration>,
    /// Generation currently awaiting persistence completion.
    pub(super) current_generation: Option<u64>,
    /// Durable retirements accumulated for the complete chunk.
    pub(super) retirements: Vec<ReplayRetirement>,
    /// Sole identity owner, present only between persistence generations.
    pub(super) identity: Option<crate::scribe::memory::ReplayIdentityOwnership>,
    /// Synchronous WAL-lane response completed after the final generation.
    pub(super) response: Option<
        tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    >,
}

/// Stable reconstruction output prepared before replay ownership is adopted.
pub(super) struct PreparedReplayChunk {
    /// Reconstructed generations awaiting serialized persistence.
    generations: VecDeque<ReplayChunkGeneration>,
    /// Already-published generations eligible for WAL retirement.
    retirements: Vec<ReplayRetirement>,
    /// Exact Arrow bytes represented by `generations`.
    total_arrow_bytes: usize,
}

/// Resolves the physical table binding needed to persist one replayed seal.
///
/// # Errors
///
/// Returns an internal Scribe error when the replayed tenant/table identity is
/// not a valid catalog binding.
pub(super) fn replay_binding(
    seal_key: &crate::scribe::seal_key::SealKey,
) -> Result<crate::catalog::TenantTableBinding, ScribeError> {
    crate::catalog::TenantTableBinding::resolve((seal_key.tenant, seal_key.table.clone())).map_err(
        |error| ScribeError::Internal {
            detail: error.to_string(),
        },
    )
}

/// Removes suppressed WAL attempts from one replay group while preserving
/// append order.
///
/// An attempt is a batch id plus the inclusive WAL range from its first slice
/// to its COMMIT, so suppressing one attempt keeps every other attempt at the
/// same id, including the canonical one the fence accepted.
pub(super) fn retain_replayed_batches(
    replayed: &mut crate::scribe::replay::ReplayedSealKey,
    suppressed: &[([u8; 16], std::ops::RangeInclusive<u64>)],
) {
    let is_suppressed = |batch_id: &[u8; 16], lsn: u64| {
        suppressed
            .iter()
            .any(|(id, range)| id == batch_id && range.contains(&lsn))
    };
    let metas = std::mem::take(&mut replayed.append_metas);
    let data = std::mem::take(&mut replayed.data_records);
    for (meta, payload) in metas.into_iter().zip(data) {
        if !is_suppressed(&meta.batch_id, meta.wal_lsn.as_u64()) {
            replayed.append_metas.push(meta);
            replayed.data_records.push(payload);
        }
    }
    replayed
        .commits
        .retain(|commit| !is_suppressed(&commit.batch_id, commit.wal_lsn_max.as_u64()));
}

/// Durable artifact-range projection used to suppress already-published replay input.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct PublishedReplayRange {
    /// Inclusive first WAL slice represented by the atomic artifact set.
    pub(super) wal_lsn_min: i64,
    /// Inclusive final WAL slice represented by the atomic artifact set.
    pub(super) wal_lsn_max: i64,
    /// Number of artifact rows committed by the set transaction.
    pub(super) artifact_count: i64,
    /// Smallest committed artifact ordinal.
    pub(super) first_ordinal: Option<i16>,
    /// Largest committed artifact ordinal.
    pub(super) last_ordinal: Option<i16>,
}

/// Selects only replay batches covered by one exact, contiguous atomic artifact set.
///
/// A range is evidence only when its stored ordinals are complete and its endpoints match the
/// first and last recovered append it covers. Ambiguous overlapping ranges suppress nothing.
///
/// # Errors
///
/// Returns [`ScribeError`] when a recovered WAL coordinate cannot fit `PostgreSQL` `bigint`.
pub(super) fn exact_published_replay_batches(
    metas: &[crate::scribe::replay::ReplayedAppendMeta],
    published_ranges: &[PublishedReplayRange],
) -> Result<HashSet<[u8; 16]>, ScribeError> {
    let mut candidates = HashMap::<[u8; 16], usize>::new();
    for (range_index, published) in published_ranges.iter().enumerate() {
        let complete_ordinals = published.first_ordinal == Some(0)
            && published
                .last_ordinal
                .map(i64::from)
                .and_then(|ordinal| ordinal.checked_add(1))
                == Some(published.artifact_count);
        if !complete_ordinals || published.wal_lsn_min > published.wal_lsn_max {
            continue;
        }
        let overlaps_another_range =
            published_ranges
                .iter()
                .enumerate()
                .any(|(other_index, other)| {
                    other_index != range_index
                        && published.wal_lsn_min <= other.wal_lsn_max
                        && other.wal_lsn_min <= published.wal_lsn_max
                });
        if overlaps_another_range {
            continue;
        }
        let mut covered = Vec::new();
        for meta in metas {
            let lsn = i64::try_from(meta.wal_lsn.as_u64()).map_err(|_| ScribeError::Internal {
                detail: "replay file-list WAL coordinate exceeds bigint".to_owned(),
            })?;
            if published.wal_lsn_min <= lsn && lsn <= published.wal_lsn_max {
                covered.push((meta.batch_id, lsn));
            }
        }
        if covered.first().map(|(_, lsn)| *lsn) != Some(published.wal_lsn_min)
            || covered.last().map(|(_, lsn)| *lsn) != Some(published.wal_lsn_max)
        {
            continue;
        }
        for (batch_id, _) in covered {
            *candidates.entry(batch_id).or_default() += 1;
        }
    }
    Ok(candidates
        .into_iter()
        .filter_map(|(batch_id, evidence_count)| (evidence_count == 1).then_some(batch_id))
        .collect())
}

/// Sole retirement authority for one automatically rotated shard generation.
///
/// Members remain independent persistence units. They reference the same
/// closed segment set, but only this cohort may retire it after every member
/// reaches a terminal committed or already-identical outcome.
#[derive(Debug)]
pub(super) struct ShardRotationCohort {
    /// Fixed shard whose active WAL and memtable were swapped together.
    pub(super) shard_id: usize,
    /// Closed segments retained exactly once for the complete cohort.
    pub(super) wal_segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Stable seal identifiers that have not reached a terminal outcome.
    pub(super) pending_member_seal_ids: BTreeSet<u64>,
}

/// Deterministic replay result used to install the sole segment owner.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ReplayCohortPlan {
    /// Union of every segment still required after SQL/file-list suppression.
    pub(super) wal_segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Reconstructed members that must settle before that union can retire.
    pub(super) pending_member_seal_ids: BTreeSet<u64>,
}

/// Plans one replay cohort from post-suppression members and retirements.
///
/// Suppressed or already-reconciled members contribute segment identity but no
/// pending seal ID. Surviving generations contribute both. This keeps replay's
/// sole retirement authority independent from member-local references.
pub(super) fn plan_replay_cohort<'a>(
    pending: impl IntoIterator<Item = (u64, &'a [crate::scribe::wal::WalSegmentRef])>,
    suppressed: impl IntoIterator<Item = &'a [crate::scribe::wal::WalSegmentRef]>,
) -> ReplayCohortPlan {
    let mut wal_segments = Vec::new();
    let mut pending_member_seal_ids = BTreeSet::new();
    for (seal_id, segments) in pending {
        pending_member_seal_ids.insert(seal_id);
        wal_segments.extend_from_slice(segments);
    }
    for segments in suppressed {
        wal_segments.extend_from_slice(segments);
    }
    wal_segments.sort_by(|left, right| left.path.cmp(&right.path));
    wal_segments.dedup_by(|left, right| left.path == right.path);
    ReplayCohortPlan {
        wal_segments,
        pending_member_seal_ids,
    }
}

/// Transfers replay segment authority into either pending cohort members or final retirement.
pub(super) fn assign_replay_segment_authority(
    prepared: &VecDeque<ReplayChunkGeneration>,
    retirements: &mut [ReplayRetirement],
) -> ReplayCohortPlan {
    let cohort = plan_replay_cohort(
        prepared.iter().map(|pending| {
            (
                pending.generation.generation_id.0,
                pending.generation.wal_segments.as_slice(),
            )
        }),
        retirements
            .iter()
            .map(|retirement| retirement.segments.as_slice()),
    );
    for retirement in retirements.iter_mut() {
        retirement.segments.clear();
    }
    if cohort.pending_member_seal_ids.is_empty()
        && let Some(final_retirement) = retirements.last_mut()
    {
        final_retirement.segments.clone_from(&cohort.wal_segments);
    }
    cohort
}

/// Absorbs every existing cohort connected by physical-segment overlap.
///
/// The repeated scan computes the transitive closure, so chunks that expose
/// `[A]`, then `[A, B]`, then `[B, C]` retain one owner for `[A, B, C]`.
/// Returned paths are the only paths not already retained by an absorbed
/// cohort and therefore the only paths that require a new WAL reference. The
/// returned indices identify cohorts the caller removes only after that retain
/// succeeds, preserving the original owners on refusal.
pub(super) fn merge_replay_cohort(
    cohorts: &VecDeque<ShardRotationCohort>,
    mut plan: ReplayCohortPlan,
) -> (
    ReplayCohortPlan,
    Vec<crate::scribe::wal::WalSegmentRef>,
    Vec<usize>,
) {
    let newly_discovered = plan.wal_segments.clone();
    let mut absorbed_paths = BTreeSet::new();
    let mut absorbed_indices = BTreeSet::new();
    while let Some((index, absorbed)) = cohorts.iter().enumerate().find(|(index, cohort)| {
        !absorbed_indices.contains(index)
            && cohort.wal_segments.iter().any(|existing| {
                plan.wal_segments
                    .iter()
                    .any(|candidate| candidate.path == existing.path)
            })
    }) {
        absorbed_indices.insert(index);
        for segment in &absorbed.wal_segments {
            absorbed_paths.insert(segment.path.clone());
        }
        plan.wal_segments.extend(absorbed.wal_segments.clone());
        plan.pending_member_seal_ids
            .extend(absorbed.pending_member_seal_ids.iter().copied());
        plan.wal_segments
            .sort_by(|left, right| left.path.cmp(&right.path));
        plan.wal_segments
            .dedup_by(|left, right| left.path == right.path);
    }
    let retain = newly_discovered
        .into_iter()
        .filter(|segment| !absorbed_paths.contains(&segment.path))
        .collect();
    (plan, retain, absorbed_indices.into_iter().collect())
}

impl ShardRotationCohort {
    /// Marks one member terminal and reports whether the sole WAL owner may retire.
    pub(super) fn complete_member(&mut self, seal_id: u64) -> bool {
        self.pending_member_seal_ids.remove(&seal_id) && self.pending_member_seal_ids.is_empty()
    }
}

/// WAL ownership deferred until the directory replay worker has stopped reading.
#[derive(Debug)]
pub(crate) struct ReplayRetirement {
    /// WAL handle that owns the replayed generation's retained segments.
    pub(crate) wal: WalHandle,
    /// Exact segment references released after the replay stream completes.
    pub(crate) segments: Vec<crate::scribe::wal::WalSegmentRef>,
    /// Stream whose manifest advances before its retained segments retire.
    pub(crate) stream: StreamIdentity,
    /// Seal key receiving the durable replay watermark.
    pub(crate) seal_key: crate::scribe::seal_key::SealKey,
    /// Inclusive durable watermark published for this generation.
    pub(crate) sealed_lsn: crate::scribe::wal::WalLsn,
}

impl ShardOwner {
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
    fn retain_replay_cohort(&mut self, cohort: ReplayCohortPlan) -> Result<(), ScribeError> {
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
    async fn resolve_replay_fence(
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
    async fn resolve_replayed_commit(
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
}
