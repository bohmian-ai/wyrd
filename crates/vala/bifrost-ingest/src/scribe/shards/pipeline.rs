use super::{
    AppendSliceId, Arc, BatchIdentity, CONVERSION_DEFERRED_TOTAL, ContentHasher, DateTime,
    Duration, GroupStages, HashMap, HashSet, Instant, KeyedSegments, OperatorPool, Ordering,
    PreparedAppend, PreparedSlice, RecordBatch, ScribeBatchCommit, ScribeError,
    ScribeIngressCpuPool, ScribeOwnership, ScribeWalIoOp, ScribeWalIoPool, ScribeWalIoResult,
    SealTriggerReason, ShardCommand, ShardItem, ShardOwner, Utc, VecDeque, VolumePart,
    VolumeVerdict, WalHandle, is_expected_wal_capacity, record_group_size, record_group_stage,
};

/// Holds one WAL-durable slice until memtable insertion completes.
pub(super) struct DurableSlice {
    /// Seal bucket receiving the rows.
    pub(super) seal_key: crate::scribe::seal_key::SealKey,
    /// Request correlation the terminal COMMIT record and SQL fence persist.
    pub(super) request_id: uuid::Uuid,
    /// Arrow rows awaiting memtable insertion.
    pub(super) rows: Option<arrow::record_batch::RecordBatch>,
    /// Active-memory bytes reserved for this slice.
    pub(super) memtable_bytes: usize,
    /// Variant layout of `rows`, pinned by the generation they enter; `None` is canonical.
    pub(super) layout: Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
    /// Whether active admission and ownership have already transferred.
    pub(super) active_reserved: bool,
    /// Batch identity used for retry deduplication.
    pub(super) batch_id: [u8; 16],
    /// Stable Arrow schema identity for logical retry comparison.
    pub(super) schema_fingerprint: [u8; 32],
    /// Stable Arrow data digest for logical retry comparison.
    pub(super) data_digest: crate::tables::identity::ContentDigest,
    /// Stable Arrow data length for logical retry comparison.
    pub(super) data_len: u32,
    /// WAL sequence number assigned to the durable append.
    pub(super) lsn: crate::scribe::wal::WalLsn,
    /// XXH3-128 digest of this exact WAL slice payload.
    pub(super) payload_digest: crate::tables::identity::ContentDigest,
    /// Exact WAL slice payload length.
    pub(super) payload_len: u32,
    /// Zero-based ordinal in the closed batch slice set.
    pub(super) slice_index: u32,
    /// Total slices in the closed batch slice set.
    pub(super) slice_count: u32,
    /// Whether this slice belongs to a batch whose COMMIT was already fsynced.
    pub(super) commit_already_synced: bool,
    /// Canonical usage computed once on the preparation CPU lane for this slice.
    pub(super) usage: Option<crate::usage::UsageSummary>,
    /// Append-time O(columns) ingress byte estimate for this slice before any
    /// memtable Variant shredding.
    pub(super) estimated_ingress_bytes: u64,
}

/// A WAL-synced slice whose Arrow rows have not yet reached the active
/// memtable. Successful insertion removes the entry, so this bounded index
/// only covers the fsync-success/memtable-failure retry window.
#[derive(Clone, Copy, Debug)]
pub(super) struct WalSliceState {
    /// WAL sequence number that can be reused without another append.
    pub(super) lsn: crate::scribe::wal::WalLsn,
    /// XXH3-128 digest of the exact durable slice payload.
    pub(super) payload_digest: crate::tables::identity::ContentDigest,
    /// Exact durable slice payload length.
    pub(super) payload_len: u32,
    /// Stable ordinal in the committed batch slice set.
    pub(super) slice_index: u32,
    /// Complete committed batch slice count.
    pub(super) slice_count: u32,
}

/// The two distinct digests one closed WAL slice set must produce.
///
/// A batch commits against two independent authorities that ask different
/// questions, so it carries two digests rather than one reused value. Deriving
/// both in one pass keeps them consistent with the same validated slice set.
pub(super) struct BatchCommitIdentity {
    /// Index in `GroupWalState::durable` of the batch's first slice.
    pub(super) first_index: usize,
    /// Validated cardinality of the closed slice set.
    pub(super) slice_count: u32,
    /// Digest over exact WAL payload bytes, carried by the v8 COMMIT record.
    ///
    /// This is a WAL integrity fact: it authorizes exactly the slices that were
    /// fsynced, so a substituted or reordered slice cannot be closed by a valid
    /// terminal record.
    pub(super) wal_digest: crate::tables::identity::ContentDigest,
    /// Digest over stable logical row identity, stored in the durable SQL fence.
    ///
    /// This is a client-visible idempotency fact: it must be reproducible by an
    /// honest retry of the same batch, so it binds only the rows and their
    /// schema and never the per-attempt managed columns or WAL coordinates.
    pub(super) logical_digest: crate::tables::identity::ContentDigest,
}

/// Most Variant conversions of one group that run on the ingress lane at once.
///
/// The oldest conversion in flight is required and is admitted exactly as a
/// lone conversion always was. Each further one is optional: it starts only
/// when the lane has a free slot and its append's root admits its
/// reservation, and otherwise waits for the oldest to finish and is retried
/// as required, so a busy lane or a tight root degrades to sequential
/// conversion instead of refusing the group.
pub(super) const CONVERSION_WINDOW: usize = 8;

/// One slice's Variant conversion, planned before any conversion of its group
/// starts.
pub(super) struct PlannedConversion {
    /// Index of the append whose root reserves for the conversion.
    pub(super) append: usize,
    /// Upper bound the root grows by while the conversion runs.
    pub(super) reserve: usize,
    /// Root bytes of the logical rows the converted rows replace.
    pub(super) replaces: usize,
    /// The conversion itself, run on the ingress lane as the append's tenant.
    ///
    /// It owns the only copy of the original rows, and the worker's lease
    /// carries their `replaces` charge, so they stay charged until they are
    /// dropped on the worker, even when the caller is cancelled.
    pub(super) job: Box<dyn FnOnce() -> Result<RecordBatch, ScribeError> + Send>,
}

/// A started conversion's completion: the converted rows and the lease the
/// worker owns until the job finishes, holding the conversion's reservation
/// and the original rows' charge.
pub(super) type ConversionResult = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<(RecordBatch, crate::resources::ScribeMemoryLease), ScribeError>,
            > + Send,
    >,
>;

/// One conversion on the ingress lane.
pub(super) struct RunningConversion {
    /// Position of the conversion in its group's plan.
    pub(super) index: usize,
    /// Index of the append whose root the conversion settles into.
    pub(super) append: usize,
    /// Bytes the conversion reserved.
    pub(super) reserve: usize,
    /// Root bytes of the logical rows the converted rows replace.
    pub(super) replaces: usize,
    /// The worker's result.
    pub(super) result: ConversionResult,
}

/// How starting one planned conversion ended.
pub(super) enum ConversionStart {
    /// The conversion runs on the lane.
    Started(RunningConversion),
    /// An optional conversion found no lane slot or root capacity; it is
    /// returned to wait for the oldest conversion.
    Deferred(PlannedConversion),
    /// A required conversion was refused; the group fails.
    Failed(ScribeError),
}

/// Runs one group's planned Variant conversions, at most
/// [`CONVERSION_WINDOW`] at once, and returns the converted rows and their
/// retained bytes in plan order.
///
/// Before a conversion starts, its append's root grows by the conversion's
/// upper bound, and that growth plus the original rows' charge is split into
/// a lease the job owns, so the original and converted rows never coexist
/// unaccounted. When the job finishes, the lease rejoins the root and the
/// root keeps exactly the converted rows' bytes in place of the originals.
/// Because the job owns the original rows and the lease that charges them, a
/// cancelled caller leaves both live until the job ends on the lane. The group stays all-or-nothing: after the first failure
/// no further conversion starts, every started one is awaited, and the
/// failure earliest in plan order is returned. Nothing here touches the WAL.
///
/// # Errors
///
/// Returns [`ScribeError::IngestBusy`] or a capacity refusal when a required
/// conversion cannot be admitted, the conversion's own error, and
/// [`ScribeError::Internal`] when a root is missing or its accounting does
/// not hold the replaced rows.
pub(super) async fn run_conversions(
    lane: &ScribeIngressCpuPool,
    prepared: &mut [PreparedAppend],
    planned: Vec<PlannedConversion>,
) -> Result<Vec<(RecordBatch, usize)>, ScribeError> {
    let mut converted = Vec::with_capacity(planned.len());
    let mut running = VecDeque::with_capacity(CONVERSION_WINDOW);
    let mut failure = None;
    for (index, mut conversion) in planned.into_iter().enumerate() {
        while failure.is_none() {
            if running.len() == CONVERSION_WINDOW {
                finish_oldest(prepared, &mut running, &mut converted, &mut failure).await;
                continue;
            }
            match start_conversion(lane, prepared, index, conversion, running.is_empty()) {
                ConversionStart::Started(started) => {
                    running.push_back(started);
                    break;
                }
                ConversionStart::Deferred(deferred) => {
                    record_conversion_deferred();
                    conversion = deferred;
                    finish_oldest(prepared, &mut running, &mut converted, &mut failure).await;
                }
                ConversionStart::Failed(error) => {
                    keep_earliest(&mut failure, index, error);
                    break;
                }
            }
        }
        if failure.is_some() {
            break;
        }
    }
    while !running.is_empty() {
        finish_oldest(prepared, &mut running, &mut converted, &mut failure).await;
    }
    failure.map_or(Ok(converted), |(_, error)| Err(error))
}

/// Starts one planned conversion on the lane, or defers or refuses it.
///
/// The lane slot is claimed before the root grows, so a deferred conversion
/// holds neither.
pub(super) fn start_conversion(
    lane: &ScribeIngressCpuPool,
    prepared: &mut [PreparedAppend],
    index: usize,
    conversion: PlannedConversion,
    required: bool,
) -> ConversionStart {
    let slot = if required {
        match lane.claim_slot() {
            Ok(slot) => slot,
            Err(error) => return ConversionStart::Failed(error),
        }
    } else {
        match lane.try_slot() {
            Some(slot) => slot,
            None => return ConversionStart::Deferred(conversion),
        }
    };
    let Some(append) = prepared.get_mut(conversion.append) else {
        return ConversionStart::Failed(missing_conversion_root());
    };
    let tenant = append.tenant;
    let Some(root) = append.memory.as_mut() else {
        return ConversionStart::Failed(missing_conversion_root());
    };
    let held = root.bytes();
    if let Err(error) = root.resize_ingress(held.saturating_add(conversion.reserve)) {
        return if required {
            ConversionStart::Failed(error)
        } else {
            ConversionStart::Deferred(conversion)
        };
    }
    let reservation = match root.split(conversion.reserve.saturating_add(conversion.replaces)) {
        Ok(reservation) => reservation,
        Err(error) => {
            if let Err(release) = root.resize_ingress(held) {
                tracing::error!(error = %release, "conversion reservation release failed");
            }
            return ConversionStart::Failed(ScribeError::Internal {
                detail: format!("split the conversion reservation: {error}"),
            });
        }
    };
    let PlannedConversion {
        append,
        reserve,
        replaces,
        job,
    } = conversion;
    let result = lane.spawn(slot, Some(tenant), move || {
        let started = Instant::now();
        let converted = job();
        record_group_stage("convert_job", started.elapsed());
        converted.map(|rows| (rows, reservation))
    });
    ConversionStart::Started(RunningConversion {
        index,
        append,
        reserve,
        replaces,
        result: Box::pin(result),
    })
}

/// Awaits the oldest running conversion and settles it into its root.
///
/// After a failure the converted rows and their reservation are dropped, so
/// the conversion only releases what it held.
pub(super) async fn finish_oldest(
    prepared: &mut [PreparedAppend],
    running: &mut VecDeque<RunningConversion>,
    converted: &mut Vec<(RecordBatch, usize)>,
    failure: &mut Option<(usize, ScribeError)>,
) {
    let Some(conversion) = running.pop_front() else {
        return;
    };
    let index = conversion.index;
    let settled = match conversion.result.await {
        Ok(_) if failure.is_some() => return,
        Ok((rows, reservation)) => settle_conversion(
            prepared,
            conversion.append,
            conversion.reserve,
            conversion.replaces,
            &rows,
            reservation,
        )
        .map(|retained| (rows, retained)),
        Err(error) => Err(error),
    };
    match settled {
        Ok(rows) => converted.push(rows),
        Err(error) => keep_earliest(failure, index, error),
    }
}

/// Returns a finished conversion's reservation to its root and resizes the
/// root to hold the converted `rows`, whose retained bytes it returns, in
/// place of the `replaces` bytes of originals.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the root is missing, the reservation
/// cannot rejoin it, or it does not hold the replaced rows, and the root's
/// refusal when it cannot grow to the converted rows.
pub(super) fn settle_conversion(
    prepared: &mut [PreparedAppend],
    append: usize,
    reserve: usize,
    replaces: usize,
    rows: &RecordBatch,
    reservation: crate::resources::ScribeMemoryLease,
) -> Result<usize, ScribeError> {
    let root = prepared
        .get_mut(append)
        .and_then(|append| append.memory.as_mut())
        .ok_or_else(missing_conversion_root)?;
    root.merge(reservation)
        .map_err(|error| ScribeError::Internal {
            detail: format!("return the conversion reservation: {error}"),
        })?;
    let retained = crate::scribe::memory::retained_arrow_bytes(rows);
    let settled = root
        .bytes()
        .checked_sub(reserve)
        .and_then(|rest| rest.checked_sub(replaces))
        .and_then(|rest| rest.checked_add(retained))
        .ok_or_else(|| ScribeError::Internal {
            detail: "prepared append root does not hold its slice's rows".to_owned(),
        })?;
    root.resize_ingress(settled)?;
    Ok(retained)
}

/// The error for a conversion whose append no longer owns its root.
pub(super) fn missing_conversion_root() -> ScribeError {
    ScribeError::Internal {
        detail: "prepared append lost its memory reservation".to_owned(),
    }
}

/// Keeps the failure earliest in plan order.
pub(super) fn keep_earliest(
    failure: &mut Option<(usize, ScribeError)>,
    index: usize,
    error: ScribeError,
) {
    if failure.as_ref().is_none_or(|(kept, _)| index < *kept) {
        *failure = Some((index, error));
    }
}

/// Counts one optional conversion that waited for the oldest instead of
/// starting, when benchmarking.
pub(super) fn record_conversion_deferred() {
    if wyrd_benchmark::enabled() {
        metrics::counter!(CONVERSION_DEFERRED_TOTAL).increment(1);
    }
}

/// Intermediate state shared by the WAL write, sync, and insert stages.
pub(super) struct GroupWalState {
    /// Prepared appends whose ACKs wait for the group result.
    pub(super) prepared: Vec<PreparedAppend>,
    /// Slices with WAL records ready for synchronization or insertion.
    pub(super) durable: Vec<DurableSlice>,
    /// WAL segments the group's SLICE records touched, until the group's one
    /// sync takes them together with its COMMIT segments.
    pub(super) touched: HashMap<std::path::PathBuf, Arc<crate::scribe::wal::WalSegment>>,
    /// Rows accepted per original append batch.
    pub(super) rows_by_append: HashMap<[u8; 16], u64>,
    /// Batch identities the durable fence already committed from another attempt.
    ///
    /// Their WAL slices are durable but must never become visible a second
    /// time, so insertion releases them instead of inserting them and replay
    /// suppresses them on the same logical-identity rule.
    pub(super) spent_batch_ids: HashSet<[u8; 16]>,
    /// Spent batch identities whose fence names another accepting version.
    ///
    /// Their waiters learn that version instead of an acknowledgement, and
    /// the pod-wide index never records the version they were prepared at.
    pub(super) accepted_under: HashMap<[u8; 16], wyrd_spec::vala::ids::TableVersion>,
    /// Spent batch identities another batch's fence already holds with
    /// different rows.
    ///
    /// Their waiters learn [`ScribeError::BatchConflict`], their slices never
    /// become visible, and the pod-wide index never records them, so a retry
    /// is judged by the fence again.
    pub(super) conflicted: HashSet<[u8; 16]>,
    /// Batch identities at least one of whose slices this group made visible.
    ///
    /// A batch absent here was a replay: the fence spent it or the memtable
    /// already retained every slice, so its ACK reports no first commit.
    pub(super) inserted_batch_ids: HashSet<[u8; 16]>,
    /// Logical identity, slice count, and accepting table version of each
    /// batch whose fence this group committed or found spent, by index into
    /// `prepared`; recorded into the pod-wide index once the group's rows are
    /// visible. The version is captured at fence time because insertion
    /// moves the slices that carry it.
    pub(super) fenced: Vec<(
        usize,
        crate::tables::identity::ContentDigest,
        u32,
        wyrd_spec::vala::ids::TableVersion,
    )>,
}

/// Layout choices pinned per seal key by the groups dispatched since the
/// shard was last idle.
pub(super) type LayoutChoices = HashMap<
    crate::scribe::seal_key::SealKey,
    Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
>;

/// One committed batch's prepared index, identity, COMMIT segment header, and
/// COMMIT LSN, as its fence needs them.
pub(super) type GroupCommit = (
    usize,
    BatchCommitIdentity,
    crate::scribe::wal::SegmentHeader,
    crate::scribe::wal::WalLsn,
);

/// An owned stage of one dispatched group, polled by the shard coordinator.
///
/// The owner is polled only through `&mut`, so the mutex is never locked:
/// it only lets the owner stay `Sync` while it holds a `Send` future.
pub(super) type StageFuture<T> =
    std::sync::Mutex<std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>>;

/// One slice bound to its layout and any earlier synced attempt, in
/// submission order.
pub(super) struct BoundSlice {
    /// Index of the owning append in the group.
    pub(super) append: usize,
    /// The slice to stage.
    pub(super) slice: PreparedSlice,
    /// Layout the slice converts into, when its key has one.
    pub(super) layout: Option<Arc<crate::scribe::layout_cache::LearnedLayout>>,
    /// WAL record of an earlier attempt that synced this slice but did not
    /// insert it.
    pub(super) synced: Option<WalSliceState>,
}

/// One group's WAL write as planned on the coordinator: owned input for its
/// WAL stage.
pub(super) struct PlannedGroupWrite {
    /// When planning started, for the prepare stage metric.
    pub(super) started: Instant,
    /// The group's appends in submission order.
    pub(super) prepared: Vec<PreparedAppend>,
    /// Exact slice metadata capacity of the group.
    pub(super) durable_capacity: usize,
    /// Rows of batches already retained, by batch id.
    pub(super) rows_by_append: HashMap<[u8; 16], u64>,
    /// Slices to stage, in submission order.
    pub(super) bound: Vec<BoundSlice>,
    /// Conversions to run before staging.
    pub(super) planned: Vec<PlannedConversion>,
    /// Index in `bound` of each planned conversion's slice.
    pub(super) planned_slices: Vec<usize>,
}

/// The shared lanes one group's WAL stage owns clones of.
#[derive(Clone)]
pub(super) struct GroupWalLane {
    /// Ordered WAL IO lane.
    pub(super) wal_io: ScribeWalIoPool,
    /// The shard's WAL.
    pub(super) wal: WalHandle,
    /// Bounded CPU lane for Variant conversion.
    pub(super) ingress_cpu: ScribeIngressCpuPool,
    /// Memory governor charged for the group's active rows.
    pub(super) ownership: ScribeOwnership,
}

/// What the volume writer hands back once a group's WAL stage finished.
pub(super) struct WrittenGroup {
    /// Every segment the group wrote, under each seal key that must retain it.
    pub(super) segments: KeyedSegments,
    /// The stage's outcome.
    pub(super) result: WalStageResult,
}

/// Outcome of one WAL stage.
pub(super) enum WalStageResult {
    /// The group failed before any WAL record: its waiters already have the
    /// error and its reservations are released.
    Refused(ScribeError),
    /// The SLICE records were written, but writing the COMMIT records or the
    /// volume group's sync failed.
    Unsynced {
        /// The written group.
        state: Box<GroupWalState>,
        /// The COMMIT write or sync failure.
        error: ScribeError,
    },
    /// The group is durable and the volume writer holds it for its fence;
    /// the receiver yields the verdict.
    Durable(tokio::sync::oneshot::Receiver<VolumeVerdict>),
}

/// What a finished fence stage hands back to the coordinator.
pub(super) struct FencedGroup {
    /// The fenced group.
    pub(super) state: Box<GroupWalState>,
    /// The group's stage timers.
    pub(super) stages: GroupStages,
    /// The fence outcome.
    pub(super) result: Result<(), ScribeError>,
}

/// The stage one dispatched group is in.
pub(super) enum GroupStage {
    /// The volume writer is writing and syncing it.
    Writing(StageFuture<WrittenGroup>),
    /// Durable; the volume writer fences it once older volume groups settle.
    Fencing(StageFuture<VolumeVerdict>),
    /// Held for restart recovery after the shard failed closed.
    Retained {
        /// The group, kept with its charges and waiters until restart.
        _charged: Box<GroupWalState>,
    },
}

/// Coordinator bookkeeping for one dispatched group.
pub(super) struct GroupMeta {
    /// Batch identities the group owns until it settles.
    pub(super) identities: Vec<BatchIdentity>,
    /// Admitted requests the group still counts in the drain count.
    pub(super) requests: usize,
    /// When the group was dispatched.
    pub(super) cycle: Instant,
    /// The volume's next LSN when the group was dispatched: no append it
    /// makes has a lower one.
    pub(super) wal_floor: crate::scribe::wal::WalLsn,
}

/// One group occupying a pipeline slot.
pub(super) struct DispatchedGroup {
    /// Coordinator bookkeeping.
    pub(super) meta: GroupMeta,
    /// Current stage.
    pub(super) stage: GroupStage,
}

/// The two pipeline slots.
#[derive(Clone, Copy)]
pub(super) enum GroupSlot {
    /// The oldest dispatched group, the only one that fences or publishes.
    Older,
    /// The group dispatched after it.
    Newer,
}

/// A completed stage, taken from its slot.
pub(super) enum StageDone {
    /// A WAL stage finished.
    Written(WrittenGroup),
    /// The volume writer decided a durable group.
    Fenced(VolumeVerdict),
}

/// What woke the shard coordinator.
pub(super) enum ShardWake {
    /// A dispatched group's stage completed.
    Stage(GroupSlot, GroupMeta, StageDone),
    /// A mailbox command arrived, or the mailbox closed.
    Command(Option<ShardCommand>),
    /// The pressure signal changed (`true`) or its sender closed (`false`).
    Pressure(bool),
    /// The collecting group's deadline passed.
    Collected,
}

/// Requests at which a group collected beside a dispatched group stops
/// waiting for arrivals.
pub(super) const COLLECTION_TARGET: usize = 32;

/// Longest a group collected beside a dispatched group waits for arrivals,
/// measured from its first collected request.
pub(super) const COLLECTION_WAIT: Duration = Duration::from_millis(1);

/// Times the group the free slot collects while another group is dispatched.
///
/// An idle shard dispatches at once. Beside a dispatched group, a group
/// below [`COLLECTION_TARGET`] eligible requests waits for arrivals until
/// [`COLLECTION_WAIT`] after its first eligible request; later arrivals never
/// move that deadline. Requests a dispatched group's identity holds back are
/// not eligible. The target only ends waiting: the dispatched group still
/// drains every ready eligible request up to [`MAX_GROUP_ITEMS`]. The
/// deadline clears only when the group dispatches.
#[derive(Debug, Default)]
pub(super) struct GroupCollection {
    /// When the collecting group dispatches regardless of its size.
    pub(super) deadline: Option<tokio::time::Instant>,
}

impl GroupCollection {
    /// Reports whether the collected group of `eligible` requests dispatches
    /// now, starting its deadline at its first eligible request.
    pub(super) fn due(
        &mut self,
        eligible: usize,
        overlapping: bool,
        now: tokio::time::Instant,
    ) -> bool {
        if eligible == 0 {
            return false;
        }
        let deadline = *self.deadline.get_or_insert(now + COLLECTION_WAIT);
        let due = !overlapping || eligible >= COLLECTION_TARGET || now >= deadline;
        if due {
            self.deadline = None;
        }
        due
    }

    /// The collecting group's deadline, when it has one.
    pub(super) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.deadline
    }
}

/// The shard's bounded two-group write pipeline.
///
/// At most two groups are dispatched to the volume writer, which writes,
/// syncs, and fences them together with other shards' groups. The shard
/// dispatches its younger group only once its older group is durable, and
/// only the older group publishes, so groups settle in dispatch order.
/// Control commands that mutate the generation wait in `deferred` until no
/// group is dispatched.
#[derive(Default)]
pub(super) struct GroupPipeline {
    /// The oldest dispatched group.
    pub(super) older: Option<DispatchedGroup>,
    /// The group dispatched after `older`.
    pub(super) newer: Option<DispatchedGroup>,
    /// Control commands waiting for the dispatched groups to settle.
    pub(super) deferred: VecDeque<ShardCommand>,
    /// Layouts the dispatched groups chose.
    pub(super) layouts: LayoutChoices,
    /// Timing of the group the free slot collects.
    pub(super) collection: GroupCollection,
}

impl GroupPipeline {
    /// Whether no group is dispatched.
    pub(super) fn is_idle(&self) -> bool {
        self.older.is_none() && self.newer.is_none()
    }

    /// Whether any dispatched group has a stage running.
    pub(super) fn is_running(&self) -> bool {
        [&self.older, &self.newer]
            .into_iter()
            .flatten()
            .any(|group| matches!(group.stage, GroupStage::Writing(_) | GroupStage::Fencing(_)))
    }

    /// Whether a dispatched group's WAL stage is running.
    pub(super) fn is_writing(&self) -> bool {
        [&self.older, &self.newer]
            .into_iter()
            .flatten()
            .any(|group| matches!(group.stage, GroupStage::Writing(_)))
    }

    /// Batch identities the dispatched groups own, which the other slot must
    /// not collect.
    pub(super) fn held_identities(&self) -> HashSet<BatchIdentity> {
        [&self.older, &self.newer]
            .into_iter()
            .flatten()
            .flat_map(|group| group.meta.identities.iter().cloned())
            .collect()
    }

    /// Takes a dispatched group whose running stage has already completed,
    /// oldest first, without waiting for a stage that has not.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: an unfinished stage stays in its slot.
    pub(super) async fn ready_stage(&mut self) -> Option<(GroupSlot, GroupMeta, StageDone)> {
        tokio::select! {
            biased;
            (meta, done) = Self::stage_done(&mut self.older) => Some((GroupSlot::Older, meta, done)),
            (meta, done) = Self::stage_done(&mut self.newer) => Some((GroupSlot::Newer, meta, done)),
            () = std::future::ready(()) => None,
        }
    }

    /// Puts a group back into the slot it was taken from.
    pub(super) fn place(&mut self, slot: GroupSlot, group: DispatchedGroup) {
        match slot {
            GroupSlot::Older => self.older = Some(group),
            GroupSlot::Newer => self.newer = Some(group),
        }
    }

    /// Waits for the running stage in `slot` and takes the group from the
    /// slot once it completes. Pending forever when the slot runs nothing.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: the stage stays in its slot until it completes.
    pub(super) async fn stage_done(slot: &mut Option<DispatchedGroup>) -> (GroupMeta, StageDone) {
        std::future::poll_fn(|context| {
            let done = match slot.as_mut().map(|group| &mut group.stage) {
                Some(GroupStage::Writing(stage)) => stage
                    .get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                    .poll(context)
                    .map(StageDone::Written),
                Some(GroupStage::Fencing(stage)) => stage
                    .get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                    .poll(context)
                    .map(StageDone::Fenced),
                _ => std::task::Poll::Pending,
            };
            done.map(|done| {
                let group = slot.take().expect("a polled stage occupies its slot");
                (group.meta, done)
            })
        })
        .await
    }
}

/// Owns one WAL/SQL-committed group until every retained batch is query-visible.
///
/// The owner is deliberately move-only: a failed insertion keeps the same
/// materialized batches, active child leases, and ACK waiters together for a
/// serial retry or coordinated replay after readiness is poisoned.
pub(super) struct PostCommitInsertOwner {
    /// Complete committed group awaiting memtable visibility.
    pub(super) state: GroupWalState,
}

impl PostCommitInsertOwner {
    /// Takes exclusive ownership immediately after the durable control fence.
    pub(super) fn new(state: GroupWalState) -> Self {
        Self { state }
    }

    /// Returns the retained group for fail-stop recovery ownership.
    pub(super) fn into_state(self) -> GroupWalState {
        self.state
    }
}

impl ShardOwner {
    /// Writes, syncs, fences, inserts, and ACKs one group on an idle owner.
    ///
    /// Tests drive one group through the pipeline the run loop uses, with no
    /// second group dispatched, until it settles: the one-group composition
    /// of [`Self::dispatch_group`] and [`Self::advance_pipeline`]. The
    /// group's requests count as accepted work exactly as runtime admission
    /// would count them.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when WAL write/sync, fencing, or memtable
    /// insertion fails; prepared ACK waiters receive the same completion
    /// error and reservations are released before the error returns, unless
    /// the group is retained for retry or restart.
    #[cfg(test)]
    pub(super) async fn process_group(
        &mut self,
        group: Vec<PreparedAppend>,
    ) -> Result<(), ScribeError> {
        self.pending.fetch_add(group.len(), Ordering::AcqRel);
        self.dispatch_group(group)?;
        let mut result = Ok(());
        while self.pipeline.is_running() {
            if let Some(settled) = self.advance_pipeline().await {
                result = settled;
            }
        }
        result
    }

    /// Prepares one collected group and starts its WAL stage in a free slot.
    ///
    /// With no group dispatched the owner first re-drives a retained
    /// insertion and rotates the generation when the group would cross a
    /// writer threshold; a dispatch beside an older group happens only when
    /// its caller proved no rotation is due. Each append's write profile is
    /// charged its shard wait here.
    ///
    /// # Errors
    ///
    /// Returns the retry, rotation, sizing, or preparation error; the group's
    /// accepted requests are released before it returns.
    pub(super) fn dispatch_group(&mut self, group: Vec<PreparedAppend>) -> Result<(), ScribeError> {
        let requests = group.len();
        let dispatched = self.start_group(group);
        if dispatched.is_err() {
            self.release_requests(requests);
        }
        dispatched
    }

    /// Starts one group's WAL stage; see [`Self::dispatch_group`].
    ///
    /// # Errors
    ///
    /// Returns the retry, sizing, or preparation error.
    pub(super) fn start_group(&mut self, group: Vec<PreparedAppend>) -> Result<(), ScribeError> {
        let cycle = Instant::now();
        for append in &group {
            append.profile.shard_wait.add_elapsed(append.prepared_at);
        }
        record_group_size("requests", group.len());
        if self.pipeline.is_idle() {
            self.retry_retained_post_commit()?;
            self.pipeline.layouts.clear();
        }
        let requests = group.len();
        let identities = group
            .iter()
            .map(|append| (append.tenant(), append.table().clone(), append.batch_id()))
            .collect();
        let mut layouts = std::mem::take(&mut self.pipeline.layouts);
        let planned = self.plan_group_write(group, &mut layouts);
        self.pipeline.layouts = layouts;
        let wal_floor = self.wal_handle.next_lsn();
        let lane = GroupWalLane {
            wal_io: self.wal_io.clone(),
            wal: self.wal_handle.clone(),
            ingress_cpu: self.ingress_cpu.clone(),
            ownership: self.memory_ownership.clone(),
        };
        let (written, outcome) = tokio::sync::oneshot::channel();
        self.volume.submit(VolumePart {
            lane,
            plan: planned?,
            fences: self.fence_operator.clone(),
            written,
        });
        let stage = GroupStage::Writing(std::sync::Mutex::new(Box::pin(async move {
            outcome.await.unwrap_or_else(|_| WrittenGroup {
                segments: Vec::new(),
                result: WalStageResult::Refused(ScribeError::IngressClosed),
            })
        })));
        let group = DispatchedGroup {
            meta: GroupMeta {
                identities,
                requests,
                cycle,
                wal_floor,
            },
            stage,
        };
        if self.pipeline.older.is_none() {
            self.pipeline.older = Some(group);
        } else {
            debug_assert!(
                self.pipeline.newer.is_none(),
                "a shard dispatches two groups at most"
            );
            self.pipeline.newer = Some(group);
        }
        Ok(())
    }

    /// Reports whether a dispatch barrier holds the next group: a waiting
    /// lifecycle command, an unhandled pressure signal, a running WAL stage,
    /// a full pipeline, or a rotation waiting for dispatched groups to settle.
    ///
    /// Every barrier lifts only after a dispatched stage completes, which
    /// wakes the run loop on its own.
    pub(super) fn dispatch_held(&self) -> bool {
        !self.pipeline.deferred.is_empty()
            || self.pressure_receiver.has_changed().unwrap_or(false)
            || self.pipeline.is_writing()
            || self.pipeline.newer.is_some()
    }

    /// The collecting group's deadline, while a dispatch could act on it.
    ///
    /// A barrier keeps an expired deadline from dispatching, so arming it
    /// would wake the run loop at once on every pass until the barrier lifts.
    /// The stage completion that lifts the barrier wakes the loop instead.
    pub(super) fn collection_wake(&self) -> Option<tokio::time::Instant> {
        self.pipeline
            .collection
            .deadline()
            .filter(|_| !self.dispatch_held())
    }

    /// Dispatches the next collected group when the pipeline allows one.
    ///
    /// Returns whether the owner changed state; see [`Self::due_group`].
    #[cfg(test)]
    pub(super) fn dispatch_next(&mut self) -> bool {
        self.due_group()
            .is_some_and(|held| self.dispatch_due(&held))
    }

    /// Returns the identities the next group must skip once a group is due.
    ///
    /// A group is due only while no group writes the WAL, a slot is free, no
    /// lifecycle barrier waits for the dispatched groups to settle, and the
    /// collection policy closes the group.
    pub(super) fn due_group(&mut self) -> Option<HashSet<BatchIdentity>> {
        if self.dispatch_held() {
            return None;
        }
        let overlapping = !self.pipeline.is_idle();
        let held = self.pipeline.held_identities();
        self.pipeline
            .collection
            .due(
                self.scheduler.eligible(&held, COLLECTION_TARGET),
                overlapping,
                tokio::time::Instant::now(),
            )
            .then_some(held)
    }

    /// Pops and dispatches the due group, skipping `held` identities.
    ///
    /// Returns whether a group dispatched.
    pub(super) fn dispatch_due(&mut self, held: &HashSet<BatchIdentity>) -> bool {
        let group = self.scheduler.pop_group(held);
        self.scheduler.record_closed(&group);
        if group.is_empty() {
            return false;
        }
        self.dispatch_logged(group);
        true
    }

    /// Waits on the test's preparation hold, when one is installed.
    #[cfg(test)]
    pub(super) async fn hold_preparation_for_test(&self) {
        if let Some((reached, release)) = &self.preparation_hold {
            let _ = reached.send(());
            release
                .acquire()
                .await
                .expect("the preparation hold stays open")
                .forget();
        }
    }

    /// Dispatches one group and reports a refused dispatch.
    pub(super) fn dispatch_logged(&mut self, group: Vec<PreparedAppend>) {
        if let Err(error) = self.dispatch_group(group) {
            self.log_group_failure(&error);
        }
    }

    /// Logs one failed group and republishes inspection.
    pub(super) fn log_group_failure(&self, error: &ScribeError) {
        if is_expected_wal_capacity(error) {
            tracing::warn!(error = %error, shard = self.id, "Scribe shard reached its WAL capacity");
        } else {
            tracing::error!(error = %error, shard = self.id, "Scribe shard group failed");
        }
        self.publish_snapshot();
    }

    /// Releases one settled or retained group's requests from the drain count.
    pub(super) fn release_requests(&self, requests: usize) {
        self.pending.fetch_sub(requests, Ordering::AcqRel);
        self.drained.notify_waiters();
    }

    /// Waits for the next running stage of a dispatched group and applies it.
    ///
    /// Returns the result of a group that settled or was retained.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: an unfinished stage stays in its slot.
    pub(super) async fn advance_pipeline(&mut self) -> Option<Result<(), ScribeError>> {
        let (slot, meta, done) = tokio::select! {
            biased;
            (meta, done) = GroupPipeline::stage_done(&mut self.pipeline.older) => (GroupSlot::Older, meta, done),
            (meta, done) = GroupPipeline::stage_done(&mut self.pipeline.newer) => (GroupSlot::Newer, meta, done),
        };
        self.finish_stage(slot, meta, done)
    }

    /// Applies one completed stage on the coordinator.
    ///
    /// A finished WAL stage registers every segment it wrote, then either
    /// waits in its slot for the volume writer's fence verdict or settles as
    /// refused. A fenced group settles and reports back to the volume writer,
    /// which then lets the next volume group fence; a group the volume
    /// writer could not fence stays retained. The younger group moves into a
    /// freed oldest slot. Returns the result of a group that settled or was
    /// retained.
    pub(super) fn finish_stage(
        &mut self,
        slot: GroupSlot,
        meta: GroupMeta,
        done: StageDone,
    ) -> Option<Result<(), ScribeError>> {
        let result = match done {
            StageDone::Written(WrittenGroup { segments, result }) => {
                for (seal_key, segment) in segments {
                    self.wal_segments
                        .entry(seal_key)
                        .or_default()
                        .entry(segment.path().to_path_buf())
                        .or_insert(segment);
                }
                match result {
                    WalStageResult::Refused(error) => {
                        self.release_requests(meta.requests);
                        Some(Err(error))
                    }
                    WalStageResult::Unsynced { mut state, error } => {
                        if self.memory_ownership.is_poisoned() {
                            self.retain_group(slot, meta, state);
                        } else {
                            self.refuse_group(&mut state, &error);
                            self.release_requests(meta.requests);
                        }
                        Some(Err(error))
                    }
                    WalStageResult::Durable(verdict) => {
                        let stage =
                            GroupStage::Fencing(std::sync::Mutex::new(Box::pin(async move {
                                verdict.await.unwrap_or(VolumeVerdict::Lost)
                            })));
                        self.pipeline.place(slot, DispatchedGroup { meta, stage });
                        None
                    }
                }
            }
            StageDone::Fenced(VolumeVerdict::Fenced { fenced, settled }) => {
                let result = if self.retry_retained_post_commit().is_err() {
                    self.retain_group(slot, meta, fenced.state);
                    Err(ScribeError::Internal {
                        detail: "the shard failed closed before this fenced group could insert"
                            .to_owned(),
                    })
                } else {
                    let result = self.complete_fenced_group(meta.cycle, fenced);
                    self.release_requests(meta.requests);
                    result
                };
                let _ = settled.send(());
                Some(result)
            }
            StageDone::Fenced(VolumeVerdict::Unfenced { state }) => {
                self.retain_group(slot, meta, state);
                Some(Err(ScribeError::Internal {
                    detail: "the shard failed closed before this durable group could fence"
                        .to_owned(),
                }))
            }
            StageDone::Fenced(VolumeVerdict::Lost) => {
                self.release_requests(meta.requests);
                Some(Err(ScribeError::IngressClosed))
            }
        };
        if self.pipeline.older.is_none() {
            self.pipeline.older = self.pipeline.newer.take();
        }
        if self.pipeline.is_idle() {
            self.pipeline.layouts.clear();
        }
        result
    }

    /// Keeps one group charged in `slot` for restart recovery after the
    /// shard failed closed: its requests leave the drain count and its
    /// waiters are not answered.
    pub(super) fn retain_group(
        &mut self,
        slot: GroupSlot,
        mut meta: GroupMeta,
        state: Box<GroupWalState>,
    ) {
        self.release_requests(std::mem::take(&mut meta.requests));
        self.pipeline.place(
            slot,
            DispatchedGroup {
                meta,
                stage: GroupStage::Retained { _charged: state },
            },
        );
    }

    /// Refuses one failed group: releases its active reservations and sends
    /// every remaining waiter the failure.
    pub(super) fn refuse_group(&self, state: &mut GroupWalState, error: &ScribeError) {
        if let Err(cleanup_error) =
            Self::release_active_reservations(&self.memory_ownership, &state.durable)
        {
            tracing::error!(error = %cleanup_error, "active cleanup failed after batch commit error");
        }
        Self::notify_prepared_error(&mut state.prepared, error);
    }

    /// Settles the oldest group once its fences resolve.
    ///
    /// Success inserts the accepted rows, records them in the committed
    /// mirror, and publishes inspection before any ACK. A failure after
    /// readiness was poisoned retains the group for restart; any other
    /// failure refuses it.
    ///
    /// # Errors
    ///
    /// Returns the fence or insertion failure.
    pub(super) fn complete_fenced_group(
        &mut self,
        cycle: Instant,
        fenced: FencedGroup,
    ) -> Result<(), ScribeError> {
        let FencedGroup {
            mut state,
            stages,
            result,
        } = fenced;
        if let Err(error) = result {
            if self.memory_ownership.is_poisoned() {
                debug_assert!(
                    self.retained_commit_ambiguity.is_none(),
                    "only the oldest shard group may hold COMMIT ambiguity"
                );
                self.retained_commit_ambiguity = Some(*state);
                return Err(error);
            }
            self.refuse_group(&mut state, &error);
            return Err(error);
        }
        for slice in &state.durable {
            self.synced_not_inserted.insert(
                AppendSliceId {
                    batch_id: uuid::Uuid::from_bytes(slice.batch_id),
                    seal_key: slice.seal_key.clone(),
                    slice_index: slice.slice_index,
                },
                WalSliceState {
                    lsn: slice.lsn,
                    payload_digest: slice.payload_digest,
                    payload_len: slice.payload_len,
                    slice_index: slice.slice_index,
                    slice_count: slice.slice_count,
                },
            );
        }
        let mut post_commit = PostCommitInsertOwner::new(*state);
        #[cfg(any(test, feature = "test-support"))]
        if self.wal_handle.take_post_sync_failure_for_test() {
            tracing::warn!(
                "injected post-COMMIT insertion failure retained the owner for serial retry"
            );
            let error = ScribeError::Internal {
                detail: "injected post-sync WAL failure".to_owned(),
            };
            debug_assert!(self.retained_commit_ambiguity.is_none());
            let held = post_commit
                .state
                .durable
                .iter()
                .map(|slice| AppendSliceId {
                    batch_id: uuid::Uuid::from_bytes(slice.batch_id),
                    seal_key: slice.seal_key.clone(),
                    slice_index: slice.slice_index,
                })
                .collect();
            self.retained_commit_ambiguity = Some(post_commit.into_state());
            self.wal_handle.hold_post_sync_for_test(held);
            return Err(error);
        }
        let insert = stages.insert.timer();
        let inserted = self.insert_committed_group(&mut post_commit.state);
        insert.done();
        let touched_keys = match inserted {
            Ok(keys) => keys,
            Err(error) => {
                self.memory_ownership.poison();
                debug_assert!(self.retained_commit_ambiguity.is_none());
                self.retained_commit_ambiguity = Some(post_commit.into_state());
                return Err(error);
            }
        };
        let state = post_commit.into_state();
        let publishing = Instant::now();
        self.record_committed(&state);
        // Inspection readers observe the rows before any writer sees its ACK.
        self.publish_snapshot();
        record_group_stage("publish", publishing.elapsed());
        if wyrd_benchmark::enabled() {
            stages.record_group();
        }
        let acknowledging = Instant::now();
        Self::acknowledge_visible(state, &stages);
        record_group_stage("ack", acknowledging.elapsed());
        record_group_stage("cycle", cycle.elapsed());
        self.flush_keys_at_target(touched_keys);
        Ok(())
    }

    /// Freezes each of `touched` whose own writable bytes reached the hot
    /// object target, after the group that grew it acknowledged.
    ///
    /// A key flushes alone on its own target: every other key of the shard
    /// stays writable. A failed flush leaves the key in `seal_retry` for the
    /// next lifecycle signal, and is logged rather than failing a group that
    /// already acknowledged.
    pub(super) fn flush_keys_at_target(
        &mut self,
        touched: HashSet<crate::scribe::seal_key::SealKey>,
    ) {
        let mut targets = Vec::new();
        for key in touched {
            match self.memtable.should_seal_reason(&key) {
                Ok(Some(SealTriggerReason::Size)) => targets.push(key),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(shard_id = self.id, error = %error, "Scribe key target check failed");
                }
            }
        }
        if targets.is_empty() {
            return;
        }
        if let Err(error) = self.flush_keys(targets, Some(SealTriggerReason::Size)) {
            tracing::warn!(shard_id = self.id, error = %error, "Scribe key target flush failed");
        }
    }

    /// Records the written group's slices, rows, logical bytes, and WAL
    /// payload bytes as [`record_group_size`] observations, while the slices
    /// still hold their rows: insertion takes them.
    pub(super) fn record_group_sizes(durable: &[DurableSlice]) {
        let total = |measure: fn(&DurableSlice) -> usize| durable.iter().map(measure).sum();
        record_group_size("slices", durable.len());
        record_group_size(
            "rows",
            total(|slice| {
                slice
                    .rows
                    .as_ref()
                    .map_or(0, arrow::record_batch::RecordBatch::num_rows)
            }),
        );
        record_group_size("logical_bytes", total(|slice| slice.data_len as usize));
        record_group_size("wal_bytes", total(|slice| slice.payload_len as usize));
    }

    /// Records every batch this group committed into the pod-wide index, once
    /// its rows are query-visible, so a later honest retry is answered at
    /// ingress.
    ///
    /// Only acceptances this group made are recorded. A spent batch, whose
    /// fence another attempt already holds (already committed, accepted under
    /// another version, or conflicted), is skipped: its receipt may belong to
    /// another pod, whose cleaner forgets only its own index, so recording it
    /// here could acknowledge the identity after that receipt is deleted. An
    /// entry this pod recorded earlier is left as it is.
    ///
    /// Only the successful path records: a group that failed after its sync
    /// stays retained for serial retry and records nothing until it settles.
    pub(super) fn record_committed(&self, state: &GroupWalState) {
        for &(index, logical_digest, slice_count, table_version) in &state.fenced {
            let append = &state.prepared[index];
            if state.spent_batch_ids.contains(append.batch_id.as_bytes()) {
                continue;
            }
            self.committed.record(
                append.tenant,
                append.batch_id,
                crate::scribe::committed_batches::CommittedBatch {
                    table_fqn: append.table.fqn(),
                    table_version,
                    logical_digest,
                    slice_count,
                },
            );
        }
    }

    /// Completes every waiter of a group whose rows are now query-visible.
    ///
    /// Each ACK carries the rows its batch accounted for and whether this group
    /// inserted that batch; a replay suppressed by the fence or the memtable
    /// identity reports no first commit. Each append's write profile is
    /// charged the group's `stages` first. Reservations drop with each append.
    pub(super) fn acknowledge_visible(state: GroupWalState, stages: &GroupStages) {
        for append in state.prepared {
            append.profile.group.add(stages);
            if let Some(sender) = append.durable_ack {
                let batch_id = append.batch_id.as_bytes();
                let rows = state.rows_by_append.get(batch_id).copied().unwrap_or(0);
                let _ = sender.send(Ok(crate::scribe::preprocess::DurableCompletion {
                    rows,
                    first_commit: state.inserted_batch_ids.contains(batch_id),
                    accepted_under: None,
                    sent: std::time::Instant::now(),
                }));
            }
            drop(append.reservation);
        }
    }

    /// Re-drives the sole WAL/SQL-committed insertion owner before new work.
    ///
    /// The retained material and Active children stay charged after an
    /// ambiguous post-COMMIT response. The next serialized shard turn inserts
    /// those exact Arrow batches first; only then may a duplicate retry observe
    /// the memtable identity and converge without another row.
    ///
    /// # Errors
    ///
    /// Returns the insertion error after restoring the complete owner and
    /// poisoning readiness. No new group mutates WAL while this owner remains.
    pub(super) fn retry_retained_post_commit(&mut self) -> Result<(), ScribeError> {
        let Some(mut state) = self.retained_commit_ambiguity.take() else {
            return Ok(());
        };
        let stages = GroupStages::default();
        let insert = stages.insert.timer();
        let inserted = self.insert_committed_group(&mut state);
        insert.done();
        if let Err(error) = inserted {
            self.memory_ownership.poison();
            self.retained_commit_ambiguity = Some(state);
            return Err(error);
        }
        self.publish_snapshot();
        Self::acknowledge_visible(state, &stages);
        Ok(())
    }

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
}
