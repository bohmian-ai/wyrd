//! Two-slot shard group pipeline state machine, post-commit insertion, and active memory accounting.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::contracts::ScribeError;
use crate::resources::scribe_memory::MemoryCategory;
use crate::scribe::execution_lanes::{ScribeIngressCpuPool, ScribeWalIoPool};
use crate::scribe::memory::ScribeOwnership;
use crate::scribe::memtable::SealTriggerReason;
use crate::scribe::preprocess::{AppendSliceId, PreparedAppend, PreparedSlice};
use crate::scribe::profile::{GroupStages, record_group_size, record_group_stage};
use crate::scribe::wal::WalHandle;

use super::conversion::PlannedConversion;
use super::scheduler::{BatchIdentity, ShardItem};
use super::sealing::KeyedSegments;
use super::volume::{VolumePart, VolumeVerdict};
use super::{ShardCommand, ShardOwner, is_expected_wal_capacity};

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
    cycle: Instant,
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
    deadline: Option<tokio::time::Instant>,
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
    layouts: LayoutChoices,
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
    state: GroupWalState,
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
    fn discard_already_committed_slice(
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
    fn insert_committed_slice(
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
            .insert_with_layout(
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
}
