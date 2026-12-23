//! Group WAL write planning, vectored slice/commit writes, sync, and PostgreSQL batch fencing.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow::record_batch::RecordBatch;
use chrono::{DateTime, Utc};
use vala_sql::OperatorPool;
use vala_sql::queries::scribe_batch_commits::ScribeBatchCommit;

use crate::contracts::ScribeError;
use crate::resources::scribe_memory::MemoryCategory;
use crate::scribe::execution_lanes::{ScribeWalIoOp, ScribeWalIoResult};
use crate::scribe::memory::ScribeOwnership;
use crate::scribe::preprocess::{PreparedAppend, PreparedSlice, PreparedSliceSet};
use crate::scribe::profile::{GroupStages, record_group_stage};
use crate::tables::identity::ContentHasher;

use super::ShardOwner;
use super::conversion::{PlannedConversion, run_conversions};
use super::group_pipeline::{
    BatchCommitIdentity, BoundSlice, DurableSlice, GroupCommit, GroupWalLane, GroupWalState,
    LayoutChoices, PlannedGroupWrite, WalSliceState,
};
use super::sealing::KeyedSegments;

impl ShardOwner {
    /// Derives the ordered slice-set identity needed for one terminal COMMIT.
    ///
    /// Returns `None` when the batch has no durable slice or its complete retry
    /// was already committed and synced.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when retry state is mixed or the durable slices
    /// are incomplete, inconsistent, or out of order.
    pub(super) fn batch_commit_identity(
        state: &GroupWalState,
        append: &PreparedAppend,
    ) -> Result<Option<BatchCommitIdentity>, ScribeError> {
        let batch_id = *append.batch_id.as_bytes();
        let Some(first_index) = state
            .durable
            .iter()
            .position(|slice| slice.batch_id == batch_id)
        else {
            return Ok(None);
        };
        let slice_count = state.durable[first_index].slice_count;
        let batch_slice_len = state
            .durable
            .iter()
            .filter(|slice| slice.batch_id == batch_id)
            .count();
        let committed_retries = state
            .durable
            .iter()
            .filter(|slice| slice.batch_id == batch_id && slice.commit_already_synced)
            .count();
        if committed_retries == batch_slice_len {
            return Ok(None);
        }
        if committed_retries != 0 {
            return Err(ScribeError::Internal {
                detail: "WAL retry mixed committed and uncommitted slices".to_owned(),
            });
        }
        if slice_count == 0 || usize::try_from(slice_count).ok() != Some(batch_slice_len) {
            return Err(ScribeError::Internal {
                detail: "cannot commit an incomplete or unordered WAL slice set".to_owned(),
            });
        }
        let mut wal_digest = ContentHasher::new();
        let mut logical = crate::scribe::preprocess::LogicalBatchDigest::new();
        for slice_index in 0..slice_count {
            let slice = state
                .durable
                .iter()
                .find(|slice| slice.batch_id == batch_id && slice.slice_index == slice_index)
                .ok_or_else(|| ScribeError::Internal {
                    detail: "cannot commit an incomplete or unordered WAL slice set".to_owned(),
                })?;
            if slice.slice_count != slice_count {
                return Err(ScribeError::Internal {
                    detail: "cannot commit an incomplete or unordered WAL slice set".to_owned(),
                });
            }
            wal_digest.update(slice.slice_index.to_le_bytes());
            wal_digest.update(slice.payload_len.to_le_bytes());
            wal_digest.update(slice.payload_digest);
            logical.push_slice(
                slice.slice_index,
                &slice.schema_fingerprint,
                &slice.data_digest,
                slice.data_len,
            );
        }
        Ok(Some(BatchCommitIdentity {
            first_index,
            slice_count,
            wal_digest: wal_digest.finish(),
            logical_digest: logical.finish(),
        }))
    }

    /// Appends one COMMIT record per complete batch after the group's SLICE
    /// records, without syncing them.
    ///
    /// The volume writer's one sync then covers every segment the returned
    /// map names, together with every other part of its volume group, so no
    /// fence, and therefore no ACK, can precede durability. A crash during
    /// that sync may persist any subset of the records; replay ends the chain
    /// at the first bad record, which the absent fences prove
    /// unacknowledged. Every segment the group wrote is pushed onto
    /// `segments` under every seal key the group touched. The COMMIT appends
    /// accrue to `stages.commit`. Returns each committed batch's prepared
    /// index, identity, segment header, and COMMIT LSN for
    /// [`Self::fence_group`], with the segments the sync must cover.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a batch is incomplete, its digest cannot
    /// be prepared, or the WAL lane cannot append the COMMIT records.
    pub(super) async fn write_commits(
        lane: &GroupWalLane,
        state: &mut GroupWalState,
        stages: &GroupStages,
        segments: &mut KeyedSegments,
    ) -> Result<
        (
            Vec<GroupCommit>,
            HashMap<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>,
        ),
        ScribeError,
    > {
        let commit = stages.commit.timer();
        let mut commits = Vec::with_capacity(state.prepared.len());
        let mut group_segments = std::mem::take(&mut state.touched);
        let mut identities = Vec::with_capacity(state.prepared.len());
        let mut records = Vec::with_capacity(state.prepared.len());
        for (index, append) in state.prepared.iter().enumerate() {
            let Some(identity) = Self::batch_commit_identity(state, append)? else {
                continue;
            };
            records.push(crate::scribe::wal::PreparedWalAppend::commit(
                *append.batch_id.as_bytes(),
                *append.tenant.as_uuid().as_bytes(),
                identity.slice_count,
                crate::scribe::wal::WalCommitIdentity {
                    wal_digest: identity.wal_digest,
                    logical_digest: identity.logical_digest,
                    request_id: *state.durable[identity.first_index].request_id.as_bytes(),
                },
            ));
            identities.push((index, identity));
        }
        if !records.is_empty() {
            let ScribeWalIoResult::WalWritten { results } = lane
                .wal_io
                .submit(ScribeWalIoOp::WritePrepared {
                    wal: lane.wal.clone(),
                    appends: records,
                })
                .await?
            else {
                return Err(ScribeError::Internal {
                    detail: "WAL IO lane returned the wrong batch commit result".to_owned(),
                });
            };
            if results.len() != identities.len() {
                return Err(ScribeError::Internal {
                    detail: "WAL IO lane returned the wrong batch commit count".to_owned(),
                });
            }
            for ((index, identity), result) in identities.into_iter().zip(results) {
                let header = result
                    .touched_segments
                    .first()
                    .ok_or_else(|| ScribeError::Internal {
                        detail: "WAL v8 batch commit did not retain its segment identity"
                            .to_owned(),
                    })?
                    .header()
                    .clone();
                for segment in result.touched_segments {
                    group_segments.insert(segment.path().to_path_buf(), segment);
                }
                commits.push((index, identity, header, result.lsn));
            }
        }
        commit.done();
        // A batch's partitions seal and retire independently, so each keeps
        // every segment the group wrote: otherwise retiring one partition
        // could free a segment still holding another's slice or the COMMIT.
        // ponytail: group-wide rather than per batch; narrow it if retained
        // WAL grows.
        for slice in &state.durable {
            for segment in group_segments.values() {
                segments.push((slice.seal_key.clone(), Arc::clone(segment)));
            }
        }
        Ok((commits, group_segments))
    }

    /// Commits every synced batch's `PostgreSQL` identity fence, across all
    /// the group's tenants, in one operator transaction.
    ///
    /// `states` are the parts of one volume group, one per shard, and each
    /// commit names the part it belongs to, so one transaction covers every
    /// tenant's batches from every shard and fence cost does not grow with the
    /// tenant count. Only the oldest volume group runs this, so fences commit
    /// in group order across the volume. A batch a fence accepted under another
    /// table version holds the group's fresh fences rolled back while its waiter
    /// proves it identical under that version; only then are the remaining
    /// fences offered again, in group order. A crash after the sync but
    /// before a fence leaves an unfenced COMMIT that replay and a same-ID
    /// retry settle exactly once. Without an operator session the group is
    /// accepted on its synced WAL alone.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a fence cannot be built, a
    /// batch-control fence fails, or a batch accepted under another table
    /// version is not proved identical. The group's fences commit together or
    /// not at all, so no tenant of a group is accepted while another fails.
    pub(super) async fn fence_group(
        operator: Option<&OperatorPool>,
        ownership: &ScribeOwnership,
        states: &mut [&mut GroupWalState],
        commits: Vec<(usize, GroupCommit)>,
    ) -> Result<(), ScribeError> {
        let Some(operator) = operator else {
            return Ok(());
        };
        let mut indices = Vec::with_capacity(commits.len());
        let mut offered = Vec::with_capacity(commits.len());
        for (part, (index, identity, header, commit_lsn)) in commits {
            let state = &mut *states[part];
            state.fenced.push((
                index,
                identity.logical_digest,
                identity.slice_count,
                state.durable[identity.first_index].seal_key.table_version,
            ));
            offered.push(Self::batch_commit_fence(
                &state.prepared[index],
                &state.durable[identity.first_index],
                &identity,
                &header,
                commit_lsn,
            )?);
            indices.push((part, index));
        }
        Self::fence_batches(operator, ownership, states, indices, offered).await
    }

    /// Commits a synced group's fences, across every tenant, in one
    /// transaction, settling batches an earlier attempt or another table
    /// version already holds.
    ///
    /// A conflicted or version-held batch rolls the transaction back; the
    /// remaining batches are then offered again together, so a refused batch
    /// never refuses another tenant's.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the fences fail or a batch accepted under
    /// another table version is not proved identical; none of the group's
    /// fresh fences is then durable unless the failure is an unresolved
    /// COMMIT, which poisons `ownership`.
    pub(super) async fn fence_batches(
        operator: &OperatorPool,
        ownership: &ScribeOwnership,
        states: &mut [&mut GroupWalState],
        mut indices: Vec<(usize, usize)>,
        mut offered: Vec<(ScribeBatchCommit, DateTime<Utc>)>,
    ) -> Result<(), ScribeError> {
        use vala_sql::queries::scribe_batch_commits::ScribeBatchCommitResolution;
        let resolved = loop {
            let resolved = Self::commit_batch_control_fences(ownership, operator, &offered).await?;
            let refused: Vec<usize> = resolved
                .iter()
                .enumerate()
                .filter(|(_, resolution)| **resolution == ScribeBatchCommitResolution::Conflicted)
                .map(|(position, _)| position)
                .collect();
            if !refused.is_empty() {
                for &position in &refused {
                    let (part, index) = indices[position];
                    let state = &mut *states[part];
                    let append = &mut state.prepared[index];
                    Self::refuse_conflict(append);
                    let batch_id = *append.batch_id.as_bytes();
                    state.conflicted.insert(batch_id);
                    state.spent_batch_ids.insert(batch_id);
                }
                for &position in refused.iter().rev() {
                    indices.remove(position);
                    offered.remove(position);
                }
                if offered.is_empty() {
                    break Vec::new();
                }
                continue;
            }
            let unproved: Vec<(usize, wyrd_spec::vala::ids::TableVersion)> = resolved
                .iter()
                .enumerate()
                .filter_map(|(position, resolution)| match resolution {
                    ScribeBatchCommitResolution::AcceptedUnder(version) => {
                        Some((position, *version))
                    }
                    _ => None,
                })
                .collect();
            if unproved.is_empty() {
                break resolved;
            }
            for &(position, version) in &unproved {
                let (part, index) = indices[position];
                let state = &mut *states[part];
                let append = &mut state.prepared[index];
                Self::verify_accepted_retry(append, version).await?;
                let batch_id = *append.batch_id.as_bytes();
                state.accepted_under.insert(batch_id, version);
                state.spent_batch_ids.insert(batch_id);
            }
            for &(position, _) in unproved.iter().rev() {
                indices.remove(position);
                offered.remove(position);
            }
            if offered.is_empty() {
                break Vec::new();
            }
        };
        for ((part, index), resolution) in indices.into_iter().zip(resolved) {
            let state = &mut *states[part];
            let append = &state.prepared[index];
            let batch_id = *append.batch_id.as_bytes();
            match resolution {
                ScribeBatchCommitResolution::AlreadyCommitted => {}
                ScribeBatchCommitResolution::AcceptedUnder(_)
                | ScribeBatchCommitResolution::Conflicted => {
                    return Err(ScribeError::Internal {
                        detail: "a committed fence group held an unproved batch".to_owned(),
                    });
                }
                ScribeBatchCommitResolution::Absent | ScribeBatchCommitResolution::Committed => {
                    continue;
                }
            }
            tracing::debug!(
                tenant = %append.tenant,
                table = %append.table.fqn(),
                batch_id = %append.batch_id,
                "Scribe batch identity already committed; suppressing a second insertion"
            );
            state.spent_batch_ids.insert(batch_id);
        }
        Ok(())
    }
    /// Asks one append's waiter to prove it is the batch a durable fence
    /// accepted under `version`, while its tenant group's fresh fences stay
    /// rolled back.
    ///
    /// The waiter receives an early [`DurableCompletion`] naming the version
    /// and compares its retained input under that definition on the bounded
    /// ingress CPU lane, outside any SQL transaction. The append's waiter is
    /// consumed here, so the group's eventual ACK or error never reaches it a
    /// second time.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the append has no waiter, or the
    /// waiter refuses, abandons, or cannot receive the verification; the
    /// group then fails and commits none of the tenant's fresh fences.
    pub(super) async fn verify_accepted_retry(
        append: &mut PreparedAppend,
        version: wyrd_spec::vala::ids::TableVersion,
    ) -> Result<(), ScribeError> {
        let (verdict, proved) = tokio::sync::oneshot::channel();
        let asked = append.durable_ack.take().is_some_and(|waiter| {
            waiter
                .send(Ok(crate::scribe::preprocess::DurableCompletion {
                    rows: 0,
                    first_commit: false,
                    accepted_under: Some(crate::scribe::preprocess::AcceptedUnder {
                        version,
                        verdict,
                    }),
                    sent: std::time::Instant::now(),
                }))
                .is_ok()
        });
        if asked && proved.await == Ok(true) {
            return Ok(());
        }
        tracing::warn!(
            tenant = %append.tenant,
            table = %append.table.fqn(),
            batch_id = %append.batch_id,
            accepted_under = %version,
            "Scribe batch contradicts the fence that accepted its id under another version"
        );
        Err(ScribeError::Internal {
            detail: "scribe batch commit identity mismatch".to_owned(),
        })
    }

    /// Answers one append's waiter that another batch's fence already holds
    /// its batch id with different rows.
    ///
    /// The waiter is consumed here, so the group's eventual ACK never
    /// reaches it; the batch's synced slices stay invisible and replay
    /// suppresses them, since the fence names another attempt.
    pub(super) fn refuse_conflict(append: &mut PreparedAppend) {
        tracing::debug!(
            tenant = %append.tenant,
            table = %append.table.fqn(),
            batch_id = %append.batch_id,
            "Scribe refused a batch whose id another batch already holds"
        );
        if let Some(waiter) = append.durable_ack.take() {
            let _ = waiter.send(Err(ScribeError::BatchConflict));
        }
    }

    /// Builds the durable batch-control fence for one synced batch COMMIT.
    ///
    /// The fence carries the batch's logical identity, the WAL coordinates
    /// from its first durable slice to its COMMIT record, and its admission
    /// instant, which the fence stores unchanged as `ingested_at`. It reads
    /// its inputs only.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a count, sequence, or LSN
    /// exceeds its SQL integer range, or the admission instant leaves the
    /// `PostgreSQL` timestamp range.
    pub(super) fn batch_commit_fence(
        append: &PreparedAppend,
        first: &DurableSlice,
        identity: &BatchCommitIdentity,
        header: &crate::scribe::wal::SegmentHeader,
        commit_lsn: crate::scribe::wal::WalLsn,
    ) -> Result<(ScribeBatchCommit, DateTime<Utc>), ScribeError> {
        let commit = vala_sql::queries::scribe_batch_commits::ScribeBatchCommit {
            tenant: append.tenant,
            logical_table_fqn: append.table.fqn(),
            batch_id: append.batch_id,
            table_version: first.seal_key.table_version,
            slice_set_digest: identity.logical_digest,
            slice_count: i32::try_from(identity.slice_count).map_err(|_| {
                ScribeError::Internal {
                    detail: "WAL v8 slice count exceeds SQL integer range".to_owned(),
                }
            })?,
            wal_node_id: uuid::Uuid::from_bytes(header.node_id),
            wal_writer_epoch: header.writer_epoch,
            wal_shard_id: i16::from(header.shard_id),
            wal_segment_sequence: i64::try_from(header.seg_seq).map_err(|_| {
                ScribeError::Internal {
                    detail: "WAL segment sequence exceeds SQL bigint range".to_owned(),
                }
            })?,
            wal_lsn_min: i64::try_from(first.lsn.as_u64()).map_err(|_| ScribeError::Internal {
                detail: "WAL slice LSN exceeds SQL bigint range".to_owned(),
            })?,
            wal_lsn_max: i64::try_from(commit_lsn.as_u64()).map_err(|_| ScribeError::Internal {
                detail: "WAL commit LSN exceeds SQL bigint range".to_owned(),
            })?,
            request_id: first.request_id,
        };
        let ingested_at = chrono::DateTime::from_timestamp_micros(append.ingested_at_micros)
            .ok_or_else(|| ScribeError::Internal {
                detail: "Scribe admission instant exceeds the PostgreSQL range".to_owned(),
            })?;
        Ok((commit, ingested_at))
    }

    /// Commits or durably reconciles one WAL group's batch-control fences in a
    /// single `PostgreSQL` operator transaction.
    ///
    /// `offered` may span tenants; each fence names its batch's authenticated
    /// tenant. One statement records them all, so the group pays one INSERT and
    /// one COMMIT whatever its batch and tenant counts. `ingested_at` is each batch's admission instant, the value
    /// stamped on its rows as `wyrd_ingested_at`; the fence stores it
    /// unchanged. The result holds, per fence and in order, its durable
    /// resolution: whether the batch was already committed by an earlier
    /// attempt and must not become visible again. When any fence names
    /// another accepting table version, the transaction is dropped without
    /// COMMIT, so none of the group's fresh fences is durable until the
    /// caller proves or refuses that batch and offers the rest again.
    ///
    /// A `PostgreSQL` COMMIT error is always ambiguous. The method then opens
    /// a fresh operator transaction and resolves every fence in one read by
    /// comparing its durable identity fields. When every fence resolves, the result is
    /// returned; when any is absent, the method retries the identical inserts,
    /// which reclassify the fences that did land. An unavailable or
    /// contradictory lookup poisons the shared governor so the shard
    /// retains the complete admitted owner without ACK
    /// or cleanup.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for a known pre-COMMIT SQL failure, which
    /// commits none of the fences, or when exact durable reconciliation is
    /// unavailable or contradictory. The latter failures poison admission and
    /// retain the group until restart.
    pub(super) async fn commit_batch_control_fences(
        ownership: &ScribeOwnership,
        operator: &OperatorPool,
        offered: &[(ScribeBatchCommit, DateTime<Utc>)],
    ) -> Result<
        Vec<vala_sql::queries::scribe_batch_commits::ScribeBatchCommitResolution>,
        ScribeError,
    > {
        use vala_sql::queries::scribe_batch_commits::{
            ScribeBatchCommitResolution, record, resolve,
        };
        loop {
            let connecting = Instant::now();
            let mut conn = operator.begin_platform_audited().await?;
            record_group_stage("fence_conn", connecting.elapsed());
            let recorded = record(&mut conn, offered).await?;
            if recorded.iter().any(|resolution| {
                matches!(
                    resolution,
                    ScribeBatchCommitResolution::AcceptedUnder(_)
                        | ScribeBatchCommitResolution::Conflicted
                )
            }) {
                return Ok(recorded);
            }
            if conn.commit().await.is_ok() {
                return Ok(recorded);
            }

            let mut reconciliation = match operator.begin_platform_audited().await {
                Ok(conn) => conn,
                Err(error) => {
                    ownership.poison();
                    return Err(error.into());
                }
            };
            let resolved = match resolve(
                &mut reconciliation,
                offered.iter().map(|(commit, _)| commit),
            )
            .await
            {
                Ok(resolved) => resolved,
                Err(error) => {
                    ownership.poison();
                    return Err(error.into());
                }
            };
            if !resolved.contains(&ScribeBatchCommitResolution::Absent) {
                return Ok(resolved);
            }
        }
    }

    /// Plans one group's WAL write on the coordinator.
    ///
    /// In submission order this refuses conflicting batches, skips slices
    /// already retained, pins each seal key's layout in `layouts`, and
    /// records which slices an earlier attempt already synced. `layouts`
    /// carries the choices of every dispatched group that has not settled,
    /// so a group overlapping an older one converts its slices into the
    /// layouts the older group's insertion will install. The returned plan
    /// is owned work for the volume writer.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when duplicate detection, layout selection,
    /// or sizing fails; every waiter has then received the error.
    pub(super) fn plan_group_write(
        &mut self,
        mut prepared: Vec<PreparedAppend>,
        layouts: &mut LayoutChoices,
    ) -> Result<PlannedGroupWrite, ScribeError> {
        let started = Instant::now();
        let durable_capacity = prepared.iter().try_fold(0_usize, |total, append| {
            total
                .checked_add(append.slices.exact_slice_capacity())
                .ok_or_else(|| ScribeError::Internal {
                    detail: "WAL durable slice metadata capacity overflow".to_owned(),
                })
        })?;
        let mut rows_by_append = HashMap::<[u8; 16], u64>::new();
        let mut bound = Vec::new();
        let mut planned = Vec::new();
        let mut planned_slices = Vec::new();
        for (append_index, append) in prepared.iter_mut().enumerate() {
            if let Some(memory) = append.memory.as_mut() {
                memory.transfer_category(MemoryCategory::Prepared)?;
            }
            let batch_id = *append.batch_id.as_bytes();
            match self.contradicts_retained(append) {
                Ok(false) => {}
                Ok(true) => {
                    Self::refuse_conflict(append);
                    let PreparedSliceSet::Materialized(slices) = &mut append.slices;
                    slices.clear();
                    continue;
                }
                Err(error) => {
                    Self::notify_prepared_error(&mut prepared, &error);
                    return Err(error);
                }
            }
            while let Some(mut slice) = Self::next_prepared_slice(append) {
                let identity = slice.wal_append.payload_identity()?;
                match self.memtable.retained_batch_rows(&slice.seal_key, identity) {
                    Ok(Some(rows)) => {
                        let entry = rows_by_append.entry(batch_id).or_default();
                        *entry = entry.saturating_add(rows);
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        Self::notify_prepared_error(&mut prepared, &error);
                        return Err(error);
                    }
                }
                let layout = match self.slice_layout(&slice, layouts) {
                    Ok(layout) => layout,
                    Err(error) => {
                        Self::notify_prepared_error(&mut prepared, &error);
                        return Err(error);
                    }
                };
                if let Some(layout) = &layout {
                    // The job takes the originals so its worker drops them
                    // before the root stops charging for them.
                    let reserve = layout.conversion_bytes(&slice.rows);
                    let empty = RecordBatch::new_empty(slice.rows.schema());
                    let rows = std::mem::replace(&mut slice.rows, empty);
                    let job = Arc::clone(layout);
                    planned.push(PlannedConversion {
                        append: append_index,
                        reserve,
                        replaces: slice.memtable_bytes,
                        job: Box::new(move || job.shred(&rows)),
                    });
                    planned_slices.push(bound.len());
                }
                let synced = self.synced_not_inserted.get(&slice.id).copied();
                bound.push(BoundSlice {
                    append: append_index,
                    slice,
                    layout,
                    synced,
                });
            }
        }
        Ok(PlannedGroupWrite {
            started,
            prepared,
            durable_capacity,
            rows_by_append,
            bound,
            planned,
            planned_slices,
        })
    }

    /// Converts a planned group's slices and writes them in one WAL IO
    /// operation.
    ///
    /// Conversions overlap on the ingress CPU lane; staging then reserves
    /// each slice's active charge in submission order. Any failure before
    /// the WAL operation fails the whole group with nothing written. Each
    /// written slice's segments are pushed onto `segments` under its seal
    /// key.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when conversion, memory reservation, or the
    /// WAL append fails; every waiter has then received the error and the
    /// group's active reservations are released.
    pub(super) async fn write_slices(
        lane: &GroupWalLane,
        plan: PlannedGroupWrite,
        segments: &mut KeyedSegments,
    ) -> Result<GroupWalState, ScribeError> {
        let PlannedGroupWrite {
            started,
            mut prepared,
            durable_capacity,
            rows_by_append,
            mut bound,
            planned,
            planned_slices,
        } = plan;
        let ownership = &lane.ownership;
        let mut writing = Duration::ZERO;
        let mut durable = Vec::with_capacity(durable_capacity);
        let fixed_durable_capacity = durable.capacity();
        let mut touched = HashMap::<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>::new();
        let mut staged = Vec::<usize>::new();
        let mut records = Vec::new();
        let mut owners = Vec::<usize>::new();
        let mut leases = Vec::new();
        let conversion = Instant::now();
        let converted = run_conversions(&lane.ingress_cpu, &mut prepared, planned).await;
        let converting = conversion.elapsed();
        match converted {
            Ok(converted) => Self::apply_conversions(&mut bound, planned_slices, converted),
            Err(error) => {
                Self::notify_prepared_error(&mut prepared, &error);
                return Err(error);
            }
        }
        let mut bound = bound.into_iter().peekable();
        for (append_index, append) in prepared.iter_mut().enumerate() {
            let mut writes_records = false;
            while let Some(BoundSlice {
                slice,
                layout,
                synced,
                ..
            }) = bound.next_if(|bound| bound.append == append_index)
            {
                let (mut slice, record) =
                    match Self::stage_bound_slice(ownership, append, slice, synced) {
                        Ok(value) => value,
                        Err(error) => {
                            return Err(Self::fail_group(
                                ownership,
                                &durable,
                                &mut prepared,
                                error,
                            ));
                        }
                    };
                slice.layout = layout;
                if let Some(record) = record {
                    staged.push(durable.len());
                    records.push(record);
                    writes_records = true;
                }
                Self::push_durable(&mut durable, slice, fixed_durable_capacity)?;
            }
            if writes_records {
                let Some(memory) = append.memory.take() else {
                    let error = ScribeError::Internal {
                        detail: "ingress root owner missing before WAL dispatch".to_owned(),
                    };
                    return Err(Self::fail_group(ownership, &durable, &mut prepared, error));
                };
                owners.push(append_index);
                leases.push(memory);
            }
        }
        if !records.is_empty() {
            let submitted = Instant::now();
            let written = Self::submit_records(lane, records, leases).await;
            writing = submitted.elapsed();
            match Self::written_results(written, staged.len(), owners, &mut prepared) {
                Ok(results) => {
                    Self::apply_written(&mut durable, staged, results, segments, &mut touched);
                }
                Err(error) => {
                    return Err(Self::fail_group(ownership, &durable, &mut prepared, error));
                }
            }
        }
        Self::record_group_stages(&durable, started, converting, writing);
        Ok(GroupWalState {
            prepared,
            durable,
            touched,
            rows_by_append,
            spent_batch_ids: HashSet::new(),
            accepted_under: HashMap::new(),
            conflicted: HashSet::new(),
            inserted_batch_ids: HashSet::new(),
            fenced: Vec::new(),
        })
    }

    /// Pushes one durable slice onto the group's metadata, which is sized
    /// exactly up front and must never reallocate.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the push grew `durable` past
    /// `capacity`.
    fn push_durable(
        durable: &mut Vec<DurableSlice>,
        slice: DurableSlice,
        capacity: usize,
    ) -> Result<(), ScribeError> {
        durable.push(slice);
        if durable.capacity() != capacity {
            return Err(ScribeError::Internal {
                detail: "WAL durable slice metadata exceeded its exact capacity".to_owned(),
            });
        }
        Ok(())
    }

    /// Submits one group's staged WAL records, with the root leases that own
    /// them, to the lane's WAL IO owner and waits for its answer.
    ///
    /// # Errors
    ///
    /// Returns the WAL IO lane's submission or write failure.
    async fn submit_records(
        lane: &GroupWalLane,
        appends: Vec<crate::scribe::wal::PreparedWalAppend>,
        memory: Vec<crate::resources::ScribeMemoryLease>,
    ) -> Result<ScribeWalIoResult, ScribeError> {
        lane.wal_io
            .submit(ScribeWalIoOp::WriteIngressSlices {
                wal: lane.wal.clone(),
                appends,
                memory,
            })
            .await
    }

    /// Moves each finished conversion's retained rows and memtable bytes into
    /// the bound slice `planned_slices` names for it, in planning order.
    ///
    /// # Panics
    ///
    /// Panics when a planned index is outside `bound`; planning only names
    /// slices of this group.
    fn apply_conversions(
        bound: &mut [BoundSlice],
        planned_slices: Vec<usize>,
        converted: Vec<(RecordBatch, usize)>,
    ) {
        for (index, (rows, retained)) in planned_slices.into_iter().zip(converted) {
            let slice = &mut bound[index].slice;
            slice.rows = rows;
            slice.memtable_bytes = retained;
        }
    }

    /// Stamps each staged durable slice with its WAL record identity and
    /// records every WAL segment the group's write touched, keyed by the
    /// slice's seal key in `segments` and by path in `touched`.
    ///
    /// # Panics
    ///
    /// Panics when a staged index is outside `durable`; staging only records
    /// indexes of slices it pushed.
    fn apply_written(
        durable: &mut [DurableSlice],
        staged: Vec<usize>,
        results: Vec<crate::scribe::wal::WalAppendResult>,
        segments: &mut KeyedSegments,
        touched: &mut HashMap<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>,
    ) {
        for (index, result) in staged.into_iter().zip(results) {
            let slice = &mut durable[index];
            slice.lsn = result.lsn;
            slice.payload_digest = result.payload_digest;
            slice.payload_len = result.payload_len;
            for segment in result.touched_segments {
                segments.push((slice.seal_key.clone(), Arc::clone(&segment)));
                touched.insert(segment.path().to_path_buf(), segment);
            }
        }
    }

    /// Records one group's slice sizes, when benchmarking, and its convert,
    /// WAL-write, and remaining prepare stage durations since `started`.
    pub(super) fn record_group_stages(
        durable: &[DurableSlice],
        started: Instant,
        converting: Duration,
        writing: Duration,
    ) {
        if wyrd_benchmark::enabled() {
            Self::record_group_sizes(durable);
        }
        record_group_stage("convert", converting);
        record_group_stage("wal_write", writing);
        record_group_stage(
            "prepare",
            started
                .elapsed()
                .saturating_sub(converting)
                .saturating_sub(writing),
        );
    }

    /// Stages one bound slice for the group's WAL write: reuses the record of
    /// an earlier attempt that `synced` it, or stages a new WAL record for it.
    ///
    /// # Errors
    ///
    /// Returns the staging or reuse failure of
    /// [`Self::stage_ingress_slice`] or [`Self::reuse_synced_slice`].
    fn stage_bound_slice(
        ownership: &ScribeOwnership,
        append: &mut PreparedAppend,
        slice: PreparedSlice,
        synced: Option<WalSliceState>,
    ) -> Result<(DurableSlice, Option<crate::scribe::wal::PreparedWalAppend>), ScribeError> {
        if let Some(previous) = synced {
            Self::reuse_synced_slice(ownership, append, slice, &previous)
                .map(|(slice, _)| (slice, None))
        } else {
            Self::stage_ingress_slice(ownership, append, slice)
                .map(|(slice, record)| (slice, Some(record)))
        }
    }

    /// Fails a group whose WAL write cannot complete: releases the active
    /// reservations of its `durable` slices, logging a failed release, sends
    /// `error` to every waiter in `prepared`, and returns `error`.
    pub(super) fn fail_group(
        ownership: &ScribeOwnership,
        durable: &[DurableSlice],
        prepared: &mut [PreparedAppend],
        error: ScribeError,
    ) -> ScribeError {
        if let Err(cleanup_error) = Self::release_active_reservations(ownership, durable) {
            tracing::error!(error = %cleanup_error, "active cleanup failed after WAL error");
        }
        Self::notify_prepared_error(prepared, &error);
        error
    }

    /// Checks the WAL IO lane's answer to one group's slice write and returns
    /// each record's append identity in submission order, handing every
    /// returned root lease back to its owning append.
    ///
    /// # Errors
    ///
    /// Returns the lane's WAL error, and an internal error for an answer of the
    /// wrong kind or with a record or lease count that differs from what was
    /// submitted.
    ///
    /// # Panics
    ///
    /// Panics when an owner index is outside `prepared`; owners only name
    /// appends of this group.
    fn written_results(
        written: Result<ScribeWalIoResult, ScribeError>,
        records: usize,
        owners: Vec<usize>,
        prepared: &mut [PreparedAppend],
    ) -> Result<Vec<crate::scribe::wal::WalAppendResult>, ScribeError> {
        match written {
            Ok(ScribeWalIoResult::IngressSlicesWritten { results, memory })
                if results.len() == records && memory.len() == owners.len() =>
            {
                for (index, memory) in owners.into_iter().zip(memory) {
                    prepared[index].memory = Some(memory);
                }
                Ok(results)
            }
            Ok(_) => Err(ScribeError::Internal {
                detail: "WAL IO lane returned the wrong shard append result".to_owned(),
            }),
            Err(error) => Err(error),
        }
    }

    /// Chooses the Variant layout one slice's rows are retained in: the
    /// layout of the generation they enter.
    ///
    /// The generation open for the slice's seal key keeps the layout it pinned
    /// when it opened — canonical or learned. With no open generation, the
    /// slice takes the process's learned layout for its exact tenant, table,
    /// and table version, which the generation then pins. `chosen` remembers
    /// the choice per seal key for the rest of the group, so every slice of one
    /// generation agrees even before the first is inserted. `None` keeps the
    /// rows canonical.
    ///
    /// The caller converts the rows with [`run_conversions`]. The WAL record
    /// built in preprocessing is untouched: canonical IPC, logical
    /// fingerprint, and digest stay the WAL identity.
    ///
    /// # Errors
    ///
    /// Returns the memtable's error when the open generation cannot be read.
    /// Every error happens before WAL submission.
    fn slice_layout(
        &self,
        slice: &PreparedSlice,
        chosen: &mut HashMap<
            crate::scribe::seal_key::SealKey,
            Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
        >,
    ) -> Result<Option<Arc<crate::scribe::layout_cache::LearnedLayout>>, ScribeError> {
        if let Some(layout) = chosen.get(&slice.seal_key) {
            return Ok(layout.clone());
        }
        let key = &slice.seal_key;
        let layout = self.memtable.generation_layout(key, || {
            self.variant_layouts
                .get(key.tenant, &key.table, key.table_version)
                .filter(|layout| layout.applies_to(slice.rows.schema_ref()))
        })?;
        chosen.insert(key.clone(), layout.clone());
        Ok(layout)
    }

    /// Reports whether a retained batch already holds this append's batch id
    /// with a different payload.
    ///
    /// `write_group` asks before staging any slice, so a contradictory append
    /// is refused whole and writes nothing while the rest of its group
    /// commits.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a slice's payload identity cannot be read
    /// or a memtable lock is poisoned.
    fn contradicts_retained(&self, append: &PreparedAppend) -> Result<bool, ScribeError> {
        let PreparedSliceSet::Materialized(slices) = &append.slices;
        for slice in slices {
            let identity = slice.wal_append.payload_identity()?;
            match self.memtable.retained_batch_rows(&slice.seal_key, identity) {
                Ok(_) => {}
                Err(ScribeError::BatchConflict) => return Ok(true),
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }

    /// Takes the next prepared slice of one append, in order.
    ///
    /// Slices are fully materialized before the append reaches the shard, so
    /// this only pops the next one; `None` means the append has no slices left.
    fn next_prepared_slice(append: &mut PreparedAppend) -> Option<PreparedSlice> {
        match &mut append.slices {
            PreparedSliceSet::Materialized(slices) => {
                if slices.is_empty() {
                    None
                } else {
                    Some(slices.remove(0))
                }
            }
        }
    }

    /// Reserves active memory for one prepared slice and stages its WAL record.
    ///
    /// The returned slice carries no WAL coordinates yet: `write_group`
    /// writes every staged record of the group in one WAL IO operation and
    /// fills each slice's LSN and payload identity from that result.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when active memory accounting fails; the
    /// reservation helper releases what it acquired.
    fn stage_ingress_slice(
        ownership: &ScribeOwnership,
        append: &mut PreparedAppend,
        slice: PreparedSlice,
    ) -> Result<(DurableSlice, crate::scribe::wal::PreparedWalAppend), ScribeError> {
        let PreparedSlice {
            seal_key,
            request_id,
            rows,
            wal_append,
            memtable_bytes,
            ..
        } = slice;
        Self::reserve_slice_active(ownership, append, memtable_bytes)?;
        Ok((
            DurableSlice {
                seal_key,
                request_id,
                rows: Some(rows),
                memtable_bytes,
                layout: None,
                active_reserved: true,
                batch_id: *append.batch_id.as_bytes(),
                schema_fingerprint: wal_append.schema_fingerprint,
                data_digest: wal_append.logical_data_digest,
                data_len: wal_append.logical_data_len,
                lsn: crate::scribe::wal::WalLsn::ZERO,
                payload_digest: [0; crate::tables::identity::DIGEST_BYTES],
                payload_len: 0,
                slice_index: wal_append.slice_index,
                slice_count: wal_append.slice_count,
                commit_already_synced: false,
            },
            wal_append,
        ))
    }

    /// Reuses a WAL-synced slice after a prior memtable insertion failure.
    ///
    /// No second WAL record is written, preserving replay deduplication and
    /// append-at-most-once behavior for the retry window.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when memory accounting fails.
    fn reuse_synced_slice(
        ownership: &ScribeOwnership,
        append: &mut PreparedAppend,
        slice: PreparedSlice,
        previous: &WalSliceState,
    ) -> Result<(DurableSlice, crate::scribe::wal::WalAppendResult), ScribeError> {
        let retain_rows = true;
        let PreparedSlice {
            seal_key,
            request_id,
            rows,
            wal_append,
            memtable_bytes,
            ..
        } = slice;
        if retain_rows {
            Self::reserve_slice_active(ownership, append, memtable_bytes)?;
        }
        Ok((
            DurableSlice {
                seal_key,
                request_id,
                rows: retain_rows.then_some(rows),
                memtable_bytes,
                layout: None,
                active_reserved: retain_rows,
                batch_id: *append.batch_id.as_bytes(),
                schema_fingerprint: wal_append.schema_fingerprint,
                data_digest: wal_append.logical_data_digest,
                data_len: wal_append.logical_data_len,
                lsn: previous.lsn,
                payload_digest: previous.payload_digest,
                payload_len: previous.payload_len,
                slice_index: previous.slice_index,
                slice_count: previous.slice_count,
                commit_already_synced: true,
            },
            crate::scribe::wal::WalAppendResult {
                lsn: previous.lsn,
                touched_segments: Vec::new(),
                payload_digest: previous.payload_digest,
                payload_len: previous.payload_len,
            },
        ))
    }

    /// Synchronizes every WAL segment touched by one append group.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the WAL lane fails or returns an unexpected result.
    pub(super) async fn sync_group(
        lane: &GroupWalLane,
        touched: &HashMap<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>,
    ) -> Result<(), ScribeError> {
        if touched.is_empty() {
            return Ok(());
        }
        let segments = touched.values().cloned().collect::<Vec<_>>();
        match lane
            .wal_io
            .submit(ScribeWalIoOp::SyncWal {
                wal: lane.wal.clone(),
                segments,
            })
            .await?
        {
            ScribeWalIoResult::WalSynced => Ok(()),
            _ => Err(ScribeError::Internal {
                detail: "WAL IO lane returned the wrong shard sync result".to_owned(),
            }),
        }
    }
}
