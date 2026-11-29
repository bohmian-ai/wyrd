//! The volume WAL writer: the one two-slot group pipeline every shard on a
//! data volume submits its planned groups to.
//!
//! A shard collects and plans a group, then submits it here as one part. The
//! writer merges every part waiting when its producer is free into one volume
//! group: each part's SLICE and COMMIT records are written, one sync covers
//! them all, and one fence transaction commits every tenant's batch fences
//! across the parts. Each shard then inserts, publishes, and acknowledges its own
//! part and reports it settled. Only the oldest volume group fences, and the
//! next one fences only after every part of the older group settled, so a
//! post-fence insertion failure stops later fencing.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::future::join_all;
use tokio::sync::{mpsc, oneshot};
use vala_sql::OperatorPool;

use super::{
    FencedGroup, GroupCommit, GroupWalLane, GroupWalState, PlannedGroupWrite, ShardOwner,
    WalStageResult, WrittenGroup,
};
use crate::scribe::profile::GroupStages;
use crate::scribe::wal::WalSegment;

/// One shard's planned group, submitted to the volume writer.
pub(super) struct VolumePart {
    /// The shard's WAL lanes, which its records are written through.
    pub(super) lane: GroupWalLane,
    /// The planned group.
    pub(super) plan: PlannedGroupWrite,
    /// The operator session that fences the part, absent in WAL-only tests.
    pub(super) fences: Option<OperatorPool>,
    /// Receives the part's WAL outcome.
    pub(super) written: oneshot::Sender<WrittenGroup>,
}

/// The volume writer's decision for one durable part.
pub(super) enum VolumeVerdict {
    /// The part's fences resolved; `settled` is sent once the shard has
    /// inserted, published, and acknowledged it, or retained it.
    Fenced {
        /// The fenced part.
        fenced: FencedGroup,
        /// Reports the part settled, releasing the next volume group's fence.
        settled: oneshot::Sender<()>,
    },
    /// Readiness was poisoned before the part could fence: the shard keeps
    /// it charged for restart recovery.
    Unfenced {
        /// The durable, unfenced part.
        state: Box<GroupWalState>,
    },
    /// The volume writer stopped while holding the part; its waiters are
    /// dropped unanswered and restart replays its durable records.
    Lost,
}

/// A shard's handle to its volume writer.
#[derive(Clone, Debug)]
pub(super) struct VolumeSender {
    /// Parts waiting for the writer. Unbounded because each shard has at most
    /// one part waiting: it submits its next group only after the previous
    /// one is durable.
    parts: mpsc::UnboundedSender<VolumePart>,
}

impl VolumeSender {
    /// Submits one part. A stopped writer drops the part, which answers its
    /// `written` receiver with a closed channel.
    pub(super) fn submit(&self, part: VolumePart) {
        let _ = self.parts.send(part);
    }
}

/// A durable part waiting for, or running, its volume group's fence.
struct DurablePart {
    /// The written group.
    state: Box<GroupWalState>,
    /// The group's batch commits, for its fence.
    commits: Vec<GroupCommit>,
    /// The group's stage timers.
    stages: GroupStages,
    /// The shard's lanes; the memory governor says whether fencing may run.
    lane: GroupWalLane,
    /// The operator session that fences the part.
    fences: Option<OperatorPool>,
    /// Receives the part's verdict.
    verdict: oneshot::Sender<VolumeVerdict>,
}

/// A running stage of one volume group, polled only by the writer task.
type VolumeFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The stage one volume group is in.
enum VolumeStage {
    /// Its parts' WAL writes and the one sync are running.
    Writing(VolumeFuture<Vec<DurablePart>>),
    /// Durable and waiting for the older group to settle before fencing.
    Synced(Vec<DurablePart>),
    /// Its fences are running, then its parts settle.
    Fencing(VolumeFuture<()>),
}

/// The volume's bounded two-group write pipeline.
///
/// At most two volume groups are dispatched. One WAL stage runs at a time,
/// and only the older group fences, so groups settle in dispatch order.
pub(super) struct VolumeWriter {
    /// Parts submitted by every shard on the volume.
    parts: mpsc::UnboundedReceiver<VolumePart>,
    /// Parts waiting for a free slot and an idle producer.
    queued: Vec<VolumePart>,
    /// The oldest dispatched group, the only one that fences.
    older: Option<VolumeStage>,
    /// The group dispatched after `older`.
    newer: Option<VolumeStage>,
}

impl VolumeWriter {
    /// Creates a writer and the sender shards submit through.
    pub(super) fn new() -> (VolumeSender, Self) {
        let (sender, parts) = mpsc::unbounded_channel();
        (
            VolumeSender { parts: sender },
            Self {
                parts,
                queued: Vec::new(),
                older: None,
                newer: None,
            },
        )
    }

    /// Runs the pipeline until every shard's sender is dropped and every
    /// submitted part settled.
    ///
    /// # Cancellation
    ///
    /// Cancellation drops dispatched parts after a possible WAL or fence side
    /// effect; their waiters stay unanswered and restart replay owns them.
    pub(super) async fn run(mut self) {
        let mut open = true;
        loop {
            self.advance();
            if !open && self.queued.is_empty() && self.older.is_none() {
                return;
            }
            tokio::select! {
                biased;
                () = Self::stage_ready(&mut self.older) => self.shift(),
                () = Self::stage_ready(&mut self.newer) => self.shift(),
                part = self.parts.recv(), if open => match part {
                    Some(part) => self.queued.push(part),
                    None => open = false,
                },
            }
        }
    }

    /// Starts every stage the pipeline allows: the oldest durable group's
    /// fence, then one WAL stage for every waiting part when a slot is free
    /// and no WAL stage runs.
    fn advance(&mut self) {
        while let Some(VolumeStage::Synced(_)) = &self.older {
            let Some(VolumeStage::Synced(parts)) = self.older.take() else {
                unreachable!("the older slot holds a synced group");
            };
            if parts.iter().any(|part| part.lane.ownership.is_poisoned()) {
                for part in parts {
                    let _ = part
                        .verdict
                        .send(VolumeVerdict::Unfenced { state: part.state });
                }
                self.older = self.newer.take();
                continue;
            }
            self.older = Some(VolumeStage::Fencing(Box::pin(Self::fence(parts))));
        }
        while let Ok(part) = self.parts.try_recv() {
            self.queued.push(part);
        }
        let writing = [&self.older, &self.newer]
            .into_iter()
            .any(|slot| matches!(slot, Some(VolumeStage::Writing(_))));
        if writing || self.queued.is_empty() || self.newer.is_some() {
            return;
        }
        let stage = VolumeStage::Writing(Box::pin(Self::write(std::mem::take(&mut self.queued))));
        if self.older.is_none() {
            self.older = Some(stage);
        } else {
            self.newer = Some(stage);
        }
    }

    /// Moves the younger group into a freed oldest slot.
    fn shift(&mut self) {
        if self.older.is_none() {
            self.older = self.newer.take();
        }
    }

    /// Waits for the running stage in `slot`, leaving its output in the
    /// slot: a finished WAL stage becomes a synced group, or frees the slot
    /// when none of its parts is durable; a finished fence frees the slot.
    /// Pending forever when the slot runs nothing.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: an unfinished stage stays in its slot.
    async fn stage_ready(slot: &mut Option<VolumeStage>) {
        std::future::poll_fn(|context| match slot {
            Some(VolumeStage::Writing(stage)) => stage.as_mut().poll(context).map(|parts| {
                *slot = (!parts.is_empty()).then_some(VolumeStage::Synced(parts));
            }),
            Some(VolumeStage::Fencing(stage)) => stage.as_mut().poll(context).map(|()| {
                *slot = None;
            }),
            Some(VolumeStage::Synced(_)) | None => std::task::Poll::Pending,
        })
        .await;
    }

    /// Writes every part's SLICE and COMMIT records, then makes them durable
    /// with one sync, and returns the durable parts.
    ///
    /// A part refused before or during its writes, or whose sync failed, is
    /// answered here with its WAL outcome; a durable part is answered with
    /// the receiver of its later verdict.
    async fn write(parts: Vec<VolumePart>) -> Vec<DurablePart> {
        let written: Vec<WrittenPart> = join_all(parts.into_iter().map(Self::write_part))
            .await
            .into_iter()
            .flatten()
            .collect();
        let Some(first) = written.first() else {
            return Vec::new();
        };
        let lane = first.lane.clone();
        let mut touched = HashMap::<std::path::PathBuf, Arc<WalSegment>>::new();
        for part in &written {
            touched.extend(
                part.touched
                    .iter()
                    .map(|(path, segment)| (path.clone(), Arc::clone(segment))),
            );
        }
        let syncing = std::time::Instant::now();
        let synced = ShardOwner::sync_group(&lane, &touched).await;
        for part in &written {
            part.stages.sync.add_elapsed(syncing);
        }
        let mut durable = Vec::with_capacity(written.len());
        for part in written {
            let result = match &synced {
                Ok(()) => {
                    let (verdict, receiver) = oneshot::channel();
                    durable.push(DurablePart {
                        state: part.state,
                        commits: part.commits,
                        stages: part.stages,
                        lane: part.lane,
                        fences: part.fences,
                        verdict,
                    });
                    WalStageResult::Durable(receiver)
                }
                Err(error) => WalStageResult::Unsynced {
                    state: part.state,
                    error: error.completion_copy(),
                },
            };
            let _ = part.written.send(WrittenGroup {
                segments: part.segments,
                result,
            });
        }
        durable
    }

    /// Writes one part's SLICE and COMMIT records without syncing them.
    ///
    /// Returns `None` once the part was answered with a failure.
    async fn write_part(part: VolumePart) -> Option<WrittenPart> {
        let VolumePart {
            lane,
            plan,
            fences,
            written,
        } = part;
        let stages = GroupStages::default();
        let mut segments = Vec::new();
        let write = stages.write.timer();
        let state = ShardOwner::write_slices(&lane, plan, &mut segments).await;
        write.done();
        let mut state = match state {
            Ok(state) => Box::new(state),
            Err(error) => {
                let _ = written.send(WrittenGroup {
                    segments,
                    result: WalStageResult::Refused(error),
                });
                return None;
            }
        };
        match ShardOwner::write_commits(&lane, &mut state, &stages, &mut segments).await {
            Ok((commits, touched)) => Some(WrittenPart {
                lane,
                fences,
                written,
                stages,
                state,
                commits,
                touched,
                segments,
            }),
            Err(error) => {
                let _ = written.send(WrittenGroup {
                    segments,
                    result: WalStageResult::Unsynced { state, error },
                });
                None
            }
        }
    }

    /// Commits every tenant's fences across the durable parts in one
    /// transaction, answers each
    /// part with its verdict, and waits for every part to settle.
    async fn fence(mut parts: Vec<DurablePart>) {
        let fences = parts.iter().find_map(|part| part.fences.clone());
        let ownership = parts[0].lane.ownership.clone();
        let fencing = std::time::Instant::now();
        let mut commits = Vec::new();
        for (index, part) in parts.iter_mut().enumerate() {
            commits.extend(
                std::mem::take(&mut part.commits)
                    .into_iter()
                    .map(|commit| (index, commit)),
            );
        }
        let mut states = parts
            .iter_mut()
            .map(|part| &mut *part.state)
            .collect::<Vec<_>>();
        let result =
            ShardOwner::fence_group(fences.as_ref(), &ownership, &mut states, commits).await;
        drop(states);
        for part in &parts {
            part.stages.fence.add_elapsed(fencing);
        }
        let mut settled = Vec::with_capacity(parts.len());
        for part in parts {
            let (settle, receiver) = oneshot::channel();
            let result = match &result {
                Ok(()) => Ok(()),
                Err(error) => Err(error.completion_copy()),
            };
            let fenced = FencedGroup {
                state: part.state,
                stages: part.stages,
                result,
            };
            let _ = part.verdict.send(VolumeVerdict::Fenced {
                fenced,
                settled: settle,
            });
            settled.push(receiver);
        }
        join_all(settled).await;
    }
}

/// One part whose records are written and wait for the volume group's sync.
struct WrittenPart {
    /// The shard's lanes.
    lane: GroupWalLane,
    /// The operator session that fences the part.
    fences: Option<OperatorPool>,
    /// Receives the part's WAL outcome.
    written: oneshot::Sender<WrittenGroup>,
    /// The part's stage timers.
    stages: GroupStages,
    /// The written group.
    state: Box<GroupWalState>,
    /// The part's batch commits, for its fence.
    commits: Vec<GroupCommit>,
    /// Segments the part's records touched, which the sync must cover.
    touched: HashMap<std::path::PathBuf, Arc<WalSegment>>,
    /// Every segment the part wrote, under each seal key that must retain it.
    segments: super::KeyedSegments,
}
