use super::pipeline::{
    BatchCommitIdentity, BoundSlice, DurableSlice, GroupWalLane, GroupWalState, LayoutChoices,
    PlannedConversion, PlannedGroupWrite, WalSliceState, run_conversions,
};
use super::{
    AppendSliceId, Arc, DateTime, Duration, HashMap, HashSet, Instant, KeyedSegments,
    MemoryCategory, OperatorPool, PreparedAppend, PreparedSlice, PreparedSliceSet, RecordBatch,
    ScribeBatchCommit, ScribeError, ScribeOwnership, ScribeWalIoOp, ScribeWalIoResult,
    SealTriggerReason, ShardOwner, Utc, record_group_stage,
};

impl ShardOwner {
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
    pub(super) fn push_durable(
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
    pub(super) async fn submit_records(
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
    pub(super) fn apply_conversions(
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
    pub(super) fn apply_written(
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
    pub(super) fn stage_bound_slice(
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
    pub(super) fn written_results(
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
    pub(super) fn slice_layout(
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
    pub(super) fn contradicts_retained(
        &self,
        append: &PreparedAppend,
    ) -> Result<bool, ScribeError> {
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
    pub(super) fn next_prepared_slice(append: &mut PreparedAppend) -> Option<PreparedSlice> {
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
    pub(super) fn stage_ingress_slice(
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
            usage,
            estimated_ingress_bytes,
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
                usage,
                estimated_ingress_bytes,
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
    pub(super) fn reuse_synced_slice(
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
            usage,
            estimated_ingress_bytes,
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
                usage,
                estimated_ingress_bytes,
            },
            crate::scribe::wal::WalAppendResult {
                lsn: previous.lsn,
                #[cfg(feature = "bench-support")]
                encoded_bytes: 0,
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

    /// Inserts once-materialized rows after the durable fence.
    ///
    /// Slices of a spent batch are discarded; every inserted slice records its
    /// batch in `inserted_batch_ids`, which the ACK reports as a first commit.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when memtable insertion or rotation fails.
    pub(super) fn insert_committed_group(
        &mut self,
        state: &mut GroupWalState,
    ) -> Result<HashSet<crate::scribe::seal_key::SealKey>, ScribeError> {
        let mut touched_keys = HashSet::new();
        while !state.durable.is_empty() {
            let slice = state.durable.remove(0);
            if state.spent_batch_ids.contains(&slice.batch_id) {
                self.discard_already_committed_slice(slice, &mut state.rows_by_append)?;
                continue;
            }
            let batch_id = slice.batch_id;
            self.insert_committed_slice(slice, &mut state.rows_by_append, &mut touched_keys)?;
            state.inserted_batch_ids.insert(batch_id);
        }
        Ok(touched_keys)
    }

    /// Settles one slice whose batch identity the durable fence already spent.
    ///
    /// The rows are dropped rather than inserted: the identical batch is
    /// already query-visible from its first commit, so inserting them would
    /// publish the same rows twice under one batch identity. Everything else
    /// the insertion path settles still has to happen — the active reservation
    /// this slice holds is released, its retry index entry is cleared, and its
    /// row count is reported so the caller's ACK still describes the batch it
    /// sent.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the slice lost its rows before settlement
    /// or when releasing its active memory ownership fails.
    pub(super) fn discard_already_committed_slice(
        &mut self,
        mut slice: DurableSlice,
        rows_by_append: &mut HashMap<[u8; 16], u64>,
    ) -> Result<(), ScribeError> {
        let rows = slice.rows.take().ok_or_else(|| ScribeError::Internal {
            detail: "durable slice rows were lost before duplicate settlement".to_owned(),
        })?;
        let row_count = rows.num_rows();
        drop(rows);
        if slice.active_reserved {
            Self::release_active_ownership(&self.memory_ownership, slice.memtable_bytes, true)?;
        }
        self.synced_not_inserted.remove(&AppendSliceId {
            batch_id: uuid::Uuid::from_bytes(slice.batch_id),
            seal_key: slice.seal_key,
            slice_index: slice.slice_index,
        });
        let entry = rows_by_append.entry(slice.batch_id).or_default();
        *entry = entry.saturating_add(u64::try_from(row_count).unwrap_or(u64::MAX));
        Ok(())
    }

    /// Inserts one post-fence slice and transfers its active owner to memtable.
    ///
    /// Counts the slice's rows in `bifrost_scribe_memtable_rows_inserted_total`
    /// and its charged Arrow bytes in
    /// `bifrost_scribe_memtable_bytes_inserted_total` only after the memtable
    /// accepted them; a spent-batch replay is settled
    /// by [`Self::discard_already_committed_slice`] and adds nothing.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when rows are missing, rotation inspection or
    /// flushing fails, or memtable insertion fails. Active ownership for the
    /// refused current slice is released before returning.
    pub(super) fn insert_committed_slice(
        &mut self,
        mut slice: DurableSlice,
        rows_by_append: &mut HashMap<[u8; 16], u64>,
        touched_keys: &mut HashSet<crate::scribe::seal_key::SealKey>,
    ) -> Result<(), ScribeError> {
        let rows = slice.rows.take().ok_or_else(|| ScribeError::Internal {
            detail: "durable slice rows were lost before visibility".to_owned(),
        })?;
        let row_count = rows.num_rows();
        self.memtable
            .insert_with_layout_and_usage(
                &slice.seal_key,
                crate::scribe::wal::ScribeAppendMeta {
                    batch_id: slice.batch_id,
                    schema_fingerprint: slice.schema_fingerprint,
                    data_digest: slice.data_digest,
                    data_len: slice.data_len,
                    payload_digest: slice.payload_digest,
                    payload_len: slice.payload_len,
                    slice_index: slice.slice_index,
                    slice_count: slice.slice_count,
                    rows_accepted: row_count,
                    wal_lsn_min: slice.lsn,
                    wal_lsn_max: slice.lsn,
                    seal_key: slice.seal_key.canonical_key(),
                },
                rows,
                slice.layout.take(),
                slice.usage.take(),
                slice.estimated_ingress_bytes,
            )
            .map_err(|error| {
                Self::preserve_primary_after_active_cleanup(
                    &self.memory_ownership,
                    error,
                    slice.memtable_bytes,
                    true,
                )
            })?;
        metrics::counter!("bifrost_scribe_memtable_rows_inserted_total")
            .increment(u64::try_from(row_count).unwrap_or(u64::MAX));
        metrics::counter!("bifrost_scribe_memtable_bytes_inserted_total")
            .increment(u64::try_from(slice.memtable_bytes).unwrap_or(u64::MAX));
        touched_keys.insert(slice.seal_key.clone());
        self.synced_not_inserted.remove(&AppendSliceId {
            batch_id: uuid::Uuid::from_bytes(slice.batch_id),
            seal_key: slice.seal_key,
            slice_index: slice.slice_index,
        });
        let entry = rows_by_append.entry(slice.batch_id).or_default();
        *entry = entry.saturating_add(u64::try_from(row_count).unwrap_or(u64::MAX));
        Ok(())
    }

    /// Inserts WAL-synced slices into this owner's memtable and clears retry state.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when insertion fails; the remaining slices'
    /// active reservations are released first.
    #[cfg(test)]
    pub(super) fn insert_group(
        &mut self,
        durable: Vec<DurableSlice>,
        rows_by_append: &mut HashMap<[u8; 16], u64>,
    ) -> Result<HashSet<crate::scribe::seal_key::SealKey>, ScribeError> {
        let mut touched_keys = HashSet::new();
        let mut slices = durable.into_iter();
        while let Some(slice) = slices.next() {
            if let Err(error) =
                self.insert_committed_slice(slice, rows_by_append, &mut touched_keys)
            {
                let bytes = slices.map(|remaining| remaining.memtable_bytes);
                return Err(self.preserve_primary_after_active_cleanups(error, bytes));
            }
        }
        Ok(touched_keys)
    }

    /// Completes every prepared ACK waiter with one group failure.
    pub(super) fn notify_prepared_error(prepared: &mut [PreparedAppend], error: &ScribeError) {
        for append in prepared {
            if let Some(sender) = append.durable_ack.take() {
                let _ = sender.send(Err(error.completion_copy()));
            }
        }
    }

    /// Releases active reservations after a failed group stage.
    pub(super) fn release_active_ownership(
        ownership: &ScribeOwnership,
        bytes: usize,
        already_absorbed: bool,
    ) -> Result<(), ScribeError> {
        if already_absorbed {
            ownership.preflight_release_active(bytes)?;
            ownership.release_active(bytes)?;
        }
        Ok(())
    }

    /// Release active reservations after a failed group stage.
    ///
    /// # Errors
    ///
    /// Returns the first memory-ledger release error after attempting to settle
    /// every active durable slice.
    pub(super) fn release_active_reservations(
        ownership: &ScribeOwnership,
        durable: &[DurableSlice],
    ) -> Result<(), ScribeError> {
        let mut first_error = None;
        for slice in durable {
            if !slice.active_reserved {
                continue;
            }
            if let Err(error) =
                Self::release_active_ownership(ownership, slice.memtable_bytes, true)
            {
                tracing::error!(error = %error, "active cleanup failed; accounting is poisoned");
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Transfers one current slice from the admitted root into active ownership.
    ///
    /// Native callers invoke this only after COMMIT and SQL fencing, immediately
    /// before visibility. Materialized callers retain the historical pre-WAL
    /// transfer because their rows remain live throughout the durable sequence.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the root cannot supply the slice's exact
    /// child or the ownership ledger refuses transfer.
    pub(super) fn reserve_slice_active(
        ownership: &ScribeOwnership,
        append: &mut PreparedAppend,
        memtable_bytes: usize,
    ) -> Result<(), ScribeError> {
        let active_memory = append
            .memory
            .as_mut()
            .ok_or_else(|| ScribeError::Internal {
                detail: "prepared append lost its memory reservation".to_owned(),
            })?
            .split(memtable_bytes);
        let mut active_memory = match active_memory {
            Ok(value) => value,
            Err(error) => {
                return Err(Self::preserve_primary_after_active_cleanup(
                    ownership,
                    ScribeError::Internal {
                        detail: error.to_string(),
                    },
                    memtable_bytes,
                    false,
                ));
            }
        };
        if let Err(error) = active_memory.transfer_category(MemoryCategory::Active) {
            return Err(Self::preserve_primary_after_active_cleanup(
                ownership,
                error,
                memtable_bytes,
                false,
            ));
        }
        if let Err(error) = ownership.absorb_active(active_memory) {
            return Err(Self::preserve_primary_after_active_cleanup(
                ownership,
                error,
                memtable_bytes,
                false,
            ));
        }
        Ok(())
    }

    /// Preserves one primary group failure while containing an adjacent cleanup failure.
    ///
    /// Cleanup owns no later lifecycle mutation. A failed checked release has
    /// already poisoned the shared governor; this helper records it once and
    /// returns the original operation error so callers retain the actionable
    /// WAL, split, or insertion diagnosis.
    pub(super) fn preserve_primary_after_active_cleanup(
        ownership: &ScribeOwnership,
        primary: ScribeError,
        bytes: usize,
        already_absorbed: bool,
    ) -> ScribeError {
        if let Err(cleanup) = Self::release_active_ownership(ownership, bytes, already_absorbed) {
            tracing::error!(error = %cleanup, primary = %primary, "active cleanup failed after primary group error");
        }
        primary
    }

    /// Releases every still-owned absorbed slice while preserving one primary failure.
    #[cfg(test)]
    pub(super) fn preserve_primary_after_active_cleanups(
        &self,
        primary: ScribeError,
        bytes: impl IntoIterator<Item = usize>,
    ) -> ScribeError {
        let mut first_cleanup = None;
        for owned in bytes {
            if let Err(error) = Self::release_active_ownership(&self.memory_ownership, owned, true)
                && first_cleanup.is_none()
            {
                first_cleanup = Some(error);
            }
        }
        if let Some(cleanup) = first_cleanup {
            tracing::error!(error = %cleanup, primary = %primary, "active cleanup failed after primary group error");
        }
        primary
    }

    /// Arms the next retirement after both preflights but before any release mutation.
    #[cfg(test)]
    pub(super) fn arm_retirement_release_fault_for_test(&mut self) {
        self.fail_next_retirement_release = true;
    }
}

/// Classifies the one expected shard-group capacity boundary.
///
/// A full device refuses the append before WAL mutation, so the request fails
/// without ACK and a later retry can succeed once space returns. Every other
/// group failure remains an unexpected error.
pub(super) fn is_expected_wal_capacity(error: &ScribeError) -> bool {
    matches!(error, ScribeError::WalDiskFull)
}

/// Count one executed seal, labelled by the trigger that caused it (D84).
///
/// Emitted at the moment a writable bucket is actually frozen, once per frozen
/// bucket, so the `bifrost_scribe_seal_total{trigger}` counter reflects real
/// seals rather than seal *requests* — the coordinated pressure path broadcasts
/// one signal to every shard, but only the shards that hold a matching writable
/// bucket freeze, and only those increments are counted here. The `trigger`
/// label is closed to [`SealTriggerReason::as_label`]. Shutdown and
/// tenant-administrative seals pass no trigger and are intentionally not
/// counted, keeping the counter a pure size/age/pressure lifecycle signal.
pub(super) fn record_seal(trigger: SealTriggerReason) {
    metrics::counter!("bifrost_scribe_seal_total", "trigger" => trigger.as_label()).increment(1);
}

/// Count one flush and the members it froze, labelled by its trigger.
///
/// A flush is one lifecycle decision: a whole-shard rotation under the
/// threshold it crossed (`age`, `wal_encoded`, `wal_uncompressed`,
/// `memtable_json`, `memtable_arrow`), or one selective seal pass (`size`,
/// `age`, `pressure`). `bifrost_scribe_flush_total{trigger}` counts the
/// decisions that froze at least one member and
/// `bifrost_scribe_flush_members_total{trigger}` the members they froze, so
/// their ratio is members per flush. A pass that froze nothing is not a
/// flush. Neither counter carries tenant or table identity.
pub(super) fn record_flush(trigger: &'static str, members: usize) {
    if members == 0 {
        return;
    }
    metrics::counter!("bifrost_scribe_flush_total", "trigger" => trigger).increment(1);
    metrics::counter!("bifrost_scribe_flush_members_total", "trigger" => trigger)
        .increment(u64::try_from(members).unwrap_or(u64::MAX));
}

/// Count one seal-accounting failure so a stranded seal cannot be silent (D84).
///
/// [`ShardOwner::handle_pressure_signal`] keeps a failed pressure flush
/// non-fatal to the shard owner loop and still logs its WARN, but a swallowed
/// seal failure would otherwise be invisible to operators. This counter makes
/// the condition observable without a debugger — a stranded frozen generation
/// (D97) or any other seal-path failure increments it exactly once per failed
/// flush. It carries no tenant, table, or request identity: it records only
/// that a seal flush failed.
pub(super) fn record_seal_failure() {
    metrics::counter!("bifrost_scribe_seal_failed_total").increment(1);
}

/// Count one generation retirement and the immutable bytes it freed (D84).
///
/// Emitted once per generation that actually leaves retained state, so
/// `bifrost_scribe_retirements_total` tracks completed retirements and
/// `bifrost_scribe_retired_bytes_total` accumulates the immutable Arrow bytes
/// returned to the memory budget. Together they make the tail of the write
/// lifecycle — how fast committed generations are reclaimed — observable
/// without a debugger. Neither counter carries identity labels.
pub(super) fn record_retirement(freed_bytes: usize) {
    metrics::counter!("bifrost_scribe_retirements_total").increment(1);
    metrics::counter!("bifrost_scribe_retired_bytes_total")
        .increment(u64::try_from(freed_bytes).unwrap_or(u64::MAX));
}
