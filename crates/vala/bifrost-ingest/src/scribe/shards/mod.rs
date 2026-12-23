//! Fixed pod-local Scribe shard mailboxes and tenant round-robin scheduling.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::sync::{mpsc, watch};
use vala_sql::{OperatorPool, ValaPostgres};
use wyrd_spec::ids::DataTenantId;

use crate::catalog::TableRef;
use crate::contracts::ScribeError;
use crate::resources::scribe_memory::MemoryCategory;
use crate::scribe::execution_lanes::{
    ScribeIngressCpuPool, ScribePersistenceCpuPool, ScribeWalCleanup, ScribeWalIoPool,
};
use crate::scribe::memory::ScribeOwnership;
use crate::scribe::memtable::{
    BucketMemorySnapshot, Memtable, MemtableStats, PressureCandidate, SealTriggerReason,
};
use crate::scribe::persistence::{PersistenceCompletion, PersistenceRuntime};
use crate::scribe::preprocess::{AppendSliceId, PreparedAppend};
use crate::scribe::routing::shard_for;
use crate::scribe::wal::{WalHandle, WalWriter};
use crate::stream_identity::StreamIdentity;

mod conversion;
mod group_commit;
mod group_pipeline;
mod replay;
mod scheduler;
mod sealing;
#[cfg(test)]
mod tests;
mod volume;

pub(crate) use replay::ReplayRetirement;
pub(crate) use scheduler::PressureSignal;
pub use scheduler::{
    BatchIdentity, MAX_GROUP_ITEMS, SHARD_COMMAND_CAPACITY, ScribeShard, ScribeShardSet, ShardItem,
    TenantTableRoundRobin,
};

use group_pipeline::{
    FencedGroup, GroupCommit, GroupPipeline, GroupSlot, GroupWalLane, GroupWalState,
    PlannedGroupWrite, ShardWake, WalSliceState, WalStageResult, WrittenGroup,
};
use replay::{ReplayChunkOwner, ShardRotationCohort};
use scheduler::MAILBOX_SERVICE_CHUNK;
use sealing::{KeyedSegments, PendingGenerationsByKey, RetainedGeneration, WalSegmentsByKey};
use volume::{VolumeSender, VolumeWriter};

/// One command accepted by a fixed shard owner.
#[derive(Debug)]
pub(crate) enum ShardCommand {
    Append(Box<PreparedAppend>),
    FlushExpired {
        now: std::time::Instant,
    },
    /// Retire committed generations and acknowledge completion.
    ///
    /// Retirement is immediate: any `ImmutableState::Committed` generation is
    /// retired on this pass. Unlike [`ShardCommand::FlushExpired`], the
    /// `response` fires after the pass's physical WAL retirements finish, so
    /// a caller that must observe settled ownership has a definite boundary
    /// to await. The owner itself does not wait for them.
    RetireCommitted {
        /// Completes after the owner handles the retirement pass.
        response: tokio::sync::oneshot::Sender<Result<(), ScribeError>>,
    },
    PersistenceComplete {
        /// Durable persistence result awaiting shard-owned visibility publication.
        completion: Box<PersistenceCompletion>,
        /// Existing caller completion channel preserved independently of telemetry.
        waiter: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
        /// Private result returned after the shard completes its visibility transition.
        visibility_result: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    Replay {
        /// Complete synchronous replay handoff for one recorded shard lane.
        chunk: Box<crate::scribe::replay::ReplayChunk>,
        /// Settlement returned before the WAL scanner advances.
        response: tokio::sync::oneshot::Sender<
            Result<crate::scribe::replay::ReplayChunkResponse, ScribeError>,
        >,
    },
    /// Re-drive one replay generation after persistence queue progress.
    RetryReplayPersistence {
        /// Seal key whose FIFO front was unable to enter the bounded queue.
        seal_key: Box<crate::scribe::seal_key::SealKey>,
        /// Exact generation protected against stale retry notifications.
        generation_id: u64,
        /// Queue progress or terminal runtime-close result.
        progress: Result<(), ScribeError>,
    },
    FlushAll {
        response: tokio::sync::oneshot::Sender<Result<usize, ScribeError>>,
    },
    Shutdown,
}

/// Owns the mutable state machine for exactly one fixed Scribe shard.
///
/// The owner contains both the shard's dependencies and its scheduler, WAL
/// indexes, pending generations, retained generations, and lifecycle signals.
/// Keeping these values together makes FIFO, replay, memory release, and
/// shutdown transitions occur only at the shard boundary.
struct ShardOwner {
    /// Stable pod-local shard number used for routing and diagnostics.
    pub(super) id: usize,
    /// Bounded command mailbox consumed in FIFO order.
    pub(super) receiver: mpsc::Receiver<ShardCommand>,
    /// Coalescing memory/WAL pressure mailbox for this shard.
    pub(super) pressure_receiver: watch::Receiver<Option<PressureSignal>>,
    /// Tenant-fair scheduler for admitted prepared appends.
    pub(super) scheduler: TenantTableRoundRobin<PreparedAppend>,
    /// Whether this owner has received its shutdown command.
    pub(super) shutting_down: bool,
    /// WAL segments currently associated with writable seal keys.
    pub(super) wal_segments: WalSegmentsByKey,
    /// WAL-synced slices awaiting memtable insertion retry.
    pub(super) synced_not_inserted: HashMap<AppendSliceId, WalSliceState>,
    /// Per-key immutable generations waiting for ordered persistence.
    pub(super) pending_generations: PendingGenerationsByKey,
    /// Whole-shard automatic rotations that solely own closed WAL retirement.
    pub(super) rotation_cohorts: VecDeque<ShardRotationCohort>,
    /// Retained WAL bytes the volume may hold before this shard flushes its
    /// keys pinning the oldest segment.
    pub(super) wal_retained_bytes: u64,
    /// Pod-wide frozen bytes awaiting staging or upload past which a key
    /// selected by its size target or by memory pressure stays writable.
    pub(super) freeze_limit_bytes: usize,
    /// At most one synchronous replay chunk advanced one generation at a time.
    pub(super) replay_chunk: Option<ReplayChunkOwner>,
    /// Seal keys whose `flush_keys` attempt failed after the freeze but before
    /// the accounting move, leaving a stranded pending frozen generation
    /// (state A).
    ///
    /// Such a key is invisible to every writable-bucket enumeration (its bucket
    /// is gone) and to `pending_generations` (it was never queued), so a guard
    /// change alone could never re-drive it. `flush_keys` unions this set into
    /// its worked key list on entry, so every lifecycle signal that reaches
    /// `flush_keys` — age tick, pressure, explicit flush — retries the stranded
    /// seal even when the signal's own selection is empty. A key is removed on
    /// the attempt that completes it (or that finds nothing left to complete).
    pub(super) seal_retry: HashSet<crate::scribe::seal_key::SealKey>,
    /// Published generations retained until grace-ordered WAL retirement.
    pub(super) retained_generations: HashMap<u64, RetainedGeneration>,
    /// The oldest group, retained after unresolved SQL COMMIT ambiguity.
    ///
    /// Only the oldest dispatched group fences or inserts, so at most one
    /// group holds this slot. Once it is populated the shared governor is
    /// poisoned and the owner stops dispatching and fencing, so this group,
    /// any younger group retained in the pipeline, and already-admitted
    /// scheduler entries remain the complete bounded ambiguity set until
    /// process restart.
    pub(super) retained_commit_ambiguity: Option<GroupWalState>,
    /// The bounded two-group write pipeline.
    pub(super) pipeline: GroupPipeline,
    /// The volume writer this shard's groups are written, synced, and fenced
    /// through.
    pub(super) volume: VolumeSender,
    /// This shard's memtable. Only this task writes it; live reads share it
    /// through [`ScribeShardRuntime::snapshot`] under the memtable's own locks.
    pub(super) memtable: Arc<Memtable>,
    /// Bounded CPU lane for replay and persistence preparation.
    pub(super) persistence_cpu: ScribePersistenceCpuPool,
    /// Admitted request-path CPU lane that shreds rows into a generation's layout before WAL.
    pub(super) ingress_cpu: ScribeIngressCpuPool,
    /// Process-local learned Variant layouts a new generation pins when it opens.
    pub(super) variant_layouts: Arc<crate::scribe::layout_cache::VariantLayoutCache>,
    /// Bounded WAL IO lane for append, sync, manifest, and retirement work.
    pub(super) wal_io: ScribeWalIoPool,
    /// Optional immutable-generation persistence runtime.
    pub(super) persistence: Option<Arc<PersistenceRuntime>>,
    /// Tenant-scoped Vala SQL pool used by WAL replay.
    pub(super) control_postgres: Option<Arc<ValaPostgres>>,
    /// Operator session that fences this shard's groups; absent in WAL-only
    /// tests, where a group is accepted on its synced WAL alone.
    pub(super) fence_operator: Option<OperatorPool>,
    /// Completion sender routed back to this owner's command mailbox.
    pub(super) completion_tx: mpsc::Sender<ShardCommand>,
    /// Typed WAL stream identity for generations and replay.
    pub(super) stream: StreamIdentity,
    /// WAL handle for this fixed shard.
    pub(super) wal_handle: WalHandle,
    /// This shard's background WAL close and retirement backlog.
    pub(super) cleanup: ScribeWalCleanup,
    /// Shared active/immutable memory ledger.
    pub(super) memory_ownership: ScribeOwnership,
    /// Snapshot published for synchronous inspection callers.
    pub(super) snapshot: Arc<Mutex<ShardMemtableSnapshot>>,
    /// Pod-global count of accepted appends not yet completed.
    pub(super) pending: Arc<AtomicUsize>,
    /// Notification used by runtime drains to await accepted work.
    pub(super) drained: Arc<Notify>,
    /// Pod-wide index this owner records its own committed, visible batches into.
    pub(super) committed: Arc<crate::scribe::committed_batches::CommittedBatches>,
    /// One-shot retirement release fault used only by deterministic owner tests.
    #[cfg(test)]
    pub(super) fail_next_retirement_release: bool,
    /// The isolated test owner's volume writer task, which a crash test
    /// aborts together with the owner.
    #[cfg(test)]
    pub(super) volume_task: Option<tokio::task::JoinHandle<()>>,
    /// Pauses each group preparation until a test releases it: the sender
    /// reports that preparation was reached, then preparation takes one
    /// permit. Deterministic coordinator-ordering tests only.
    #[cfg(test)]
    pub(super) preparation_hold: Option<(
        tokio::sync::mpsc::UnboundedSender<()>,
        Arc<tokio::sync::Semaphore>,
    )>,
}

/// Last owner-published state used by synchronous inspection surfaces.
#[derive(Debug, Clone, Default)]
pub(crate) struct ShardMemtableSnapshot {
    /// Aggregate writable, immutable, and pending-generation counters.
    pub(crate) stats: MemtableStats,
    /// Per-bucket memory totals used by inspection and pressure accounting.
    pub(crate) bucket_memory: Vec<BucketMemorySnapshot>,
    /// Writable buckets eligible for global pressure selection.
    pub(crate) pressure_candidates: Vec<PressureCandidate>,
}

/// The live fixed-shard Scribe runtime.
#[derive(Debug)]
pub(crate) struct ScribeShardRuntime {
    /// Fixed owner mailboxes used for internal and admitted commands.
    senders: Vec<ScribeShard<ShardCommand>>,
    /// Each owner's memtable, in shard order, read directly by live reads.
    memtables: Vec<Arc<Memtable>>,
    /// Coalescing pressure channels paired with the fixed owners.
    pressure_senders: Vec<watch::Sender<Option<PressureSignal>>>,
    /// Last snapshots published by the fixed owners.
    snapshots: Vec<Arc<Mutex<ShardMemtableSnapshot>>>,
    /// Retained owner tasks that graceful shutdown joins or abort shutdown cancels.
    tasks: tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Abort handles used by the synchronous finalizer without acquiring the
    /// async join registry. Keeping these handles separate ensures a caller
    /// that has already exhausted its deadline can still cancel every owner
    /// even when graceful shutdown currently holds `tasks`.
    abort_handles: Mutex<Vec<tokio::task::AbortHandle>>,
    /// Accepted append commands that have not completed.
    pending: Arc<AtomicUsize>,
    /// Notification used to wake a drain when accepted work completes.
    drained: Arc<Notify>,
    /// Whether external shard admission has closed.
    closed: AtomicBool,
    /// Batches this pod's owners committed and made visible, consulted by the ingress
    /// to answer an honest retry without re-entering a shard.
    committed: Arc<crate::scribe::committed_batches::CommittedBatches>,
    /// Owner acknowledgements received through the graceful flush path.
    #[cfg(any(test, feature = "test-support"))]
    shutdown_flush_completions: AtomicUsize,
}

/// Configuration supplied to [`ScribeShardRuntime::start`].
///
/// All shard owners are started with this configuration. Committed generations
/// retire immediately at the first lifecycle sweep after their SQL commit; there
/// is no configurable grace period.
pub(crate) struct ScribeShardStartConfig {
    /// Validated independent geometry every shard rotation limit derives from.
    pub(crate) geometry: crate::scribe::geometry::ScribeGeometry,
    /// Active-generation max age consulted by the age seal predicate.
    ///
    /// Threaded from [`crate::scribe::ScribePressureConfig::seal_max_age`] into
    /// each owner's memtable the same way the size limit is, so the age trigger
    /// uses the configured seconds-scale value (D83 default 600 s).
    pub(crate) seal_max_age: std::time::Duration,
    /// Shared WAL writer used to create shard handles.
    pub(crate) wal: Arc<WalWriter>,
    /// Bounded CPU lane for replay and persistence preparation.
    pub(crate) persistence_cpu: ScribePersistenceCpuPool,
    /// Admitted request-path CPU lane that shreds rows into a generation's layout.
    pub(crate) ingress_cpu: ScribeIngressCpuPool,
    /// Process-local learned Variant layouts new generations pin.
    pub(crate) variant_layouts: Arc<crate::scribe::layout_cache::VariantLayoutCache>,
    /// Bounded WAL IO lane for append and retirement operations.
    pub(crate) wal_io: ScribeWalIoPool,
    /// Optional immutable-generation persistence runtime.
    pub(crate) persistence: Option<Arc<PersistenceRuntime>>,
    /// Tenant-scoped SQL owner used by WAL replay.
    pub(crate) control_postgres: Option<Arc<ValaPostgres>>,
    /// Operator session that fences each WAL group's batches across its
    /// tenants in one transaction; absent in WAL-only tests.
    pub(crate) fence_operator: Option<OperatorPool>,
    /// Typed pod stream identity.
    pub(crate) stream: StreamIdentity,
    /// Shared active/immutable memory ledger.
    pub(crate) memory_ownership: ScribeOwnership,
    /// Frozen bytes awaiting staging or upload past which a size or pressure
    /// freeze defers ([`crate::scribe::admission::AdmissionConfig::immutable_limit_bytes`]).
    pub(crate) freeze_limit_bytes: usize,
    /// Pod-wide registry every owner's memtable registers its generations in.
    pub(crate) hot_sources: Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>,
}

/// Retains one task the shard runtime started, registering its abort handle
/// before its join handle so an abort reaches every retained task.
///
/// # Panics
///
/// Panics when the abort-handle registry is poisoned at startup.
fn retain_started_task(
    tasks: &mut Vec<tokio::task::JoinHandle<()>>,
    abort_handles: &Mutex<Vec<tokio::task::AbortHandle>>,
    task: tokio::task::JoinHandle<()>,
) {
    abort_handles
        .lock()
        .expect("Scribe shard abort-handle registry must not be poisoned at startup")
        .push(task.abort_handle());
    tasks.push(task);
}

impl ScribeShardRuntime {
    /// Returns every shard's memtable for one coherent live capture.
    ///
    /// A capture reads the memtables directly instead of asking the shard
    /// owners, so a query never waits behind an owner's queued writes. An
    /// owner inserts rows before it acknowledges them, so every acknowledged
    /// row is visible to a capture taken after the acknowledgement.
    ///
    /// # Errors
    /// Returns [`ScribeError::IngressClosed`] when the runtime has shut down.
    pub(crate) fn memtables(&self) -> Result<&[Arc<Memtable>], ScribeError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ScribeError::IngressClosed);
        }
        Ok(&self.memtables)
    }

    /// Closes shard admission before any potentially stalled graceful wait.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Aborts every retained shard owner that remains after graceful cleanup.
    ///
    /// This operation never awaits and does not depend on the async join
    /// registry lock. Graceful shutdown may still be joining owners when the
    /// process deadline expires; the retained abort handles therefore provide
    /// a bounded, observable cancellation path instead of silently leaving an
    /// owner alive after `try_lock` contention.
    pub(crate) fn abort_retained(&self) -> usize {
        let handles = match self.abort_handles.lock() {
            Ok(mut handles) => std::mem::take(&mut *handles),
            Err(poisoned) => {
                tracing::error!("Scribe shard abort-handle registry is poisoned");
                std::mem::take(&mut *poisoned.into_inner())
            }
        };
        let mut aborted = 0;
        for handle in handles {
            if !handle.is_finished() {
                handle.abort();
                aborted += 1;
            }
        }
        metrics::counter!("bifrost_scribe_shard_abort_total").increment(aborted as u64);
        aborted
    }

    /// Releases completed join handles when the async registry is available.
    ///
    /// This is bookkeeping only: owner cancellation is already guaranteed by
    /// [`Self::abort_retained`]'s lock-independent abort handles. Contention
    /// leaves the handles retained for their eventual owner drop and never
    /// delays the caller's deadline-expiry path.
    pub(crate) fn clear_retained_join_handles(&self) {
        if let Ok(mut tasks) = self.tasks.try_lock() {
            tasks.clear();
        }
    }

    /// Takes every retained owner's join handle, so a test can await the
    /// owners' termination after aborting them.
    #[cfg(test)]
    pub(crate) async fn take_owners_for_test(&self) -> Vec<tokio::task::JoinHandle<()>> {
        std::mem::take(&mut *self.tasks.lock().await)
    }

    /// Retains one never-completing owner and returns its abort probe.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn install_shutdown_stall_for_test(&self) -> tokio::task::AbortHandle {
        let task = tokio::spawn(std::future::pending::<()>());
        let abort = task.abort_handle();
        self.abort_handles
            .lock()
            .expect("Scribe shard abort-handle registry must not be poisoned")
            .push(abort.clone());
        self.tasks.lock().await.push(task);
        abort
    }
    /// Starts one shard owner and bounded command mailbox per configured shard.
    ///
    /// # Panics
    ///
    /// Panics if a shard cannot obtain its WAL handle; that is a construction
    /// invariant because geometry validation bounds the shard count by what
    /// the WAL can name.
    pub(crate) fn start(config: ScribeShardStartConfig, runtime: &Handle) -> Arc<Self> {
        let wal_retained_bytes = config.geometry.wal_retained_bytes();
        let key_target_bytes =
            usize::try_from(config.geometry.staging_target_file_size_bytes()).unwrap_or(usize::MAX);
        let shard_count = config.geometry.shard_count();
        let mut set = ScribeShardSet::<ShardCommand>::new(shard_count);
        let receivers = set.take_receivers().unwrap_or_default();
        let senders: Vec<ScribeShard<ShardCommand>> =
            (0..shard_count).map(|id| set.shard(id)).collect();
        let pending = Arc::new(AtomicUsize::new(0));
        let drained = Arc::new(Notify::new());
        let committed = Arc::new(crate::scribe::committed_batches::CommittedBatches::default());
        let mut tasks = Vec::with_capacity(shard_count + 1);
        let mut memtables = Vec::with_capacity(shard_count);
        let abort_handles = Mutex::new(Vec::with_capacity(shard_count + 1));
        let pressure_channels = (0..shard_count)
            .map(|_| watch::channel(None))
            .collect::<Vec<_>>();
        let pressure_senders = pressure_channels
            .iter()
            .map(|(sender, _)| sender.clone())
            .collect::<Vec<_>>();
        let snapshots = (0..shard_count)
            .map(|_| Arc::new(Mutex::new(ShardMemtableSnapshot::default())))
            .collect::<Vec<_>>();
        let (volume, volume_writer) = VolumeWriter::new();
        for (id, receiver) in receivers.into_iter().enumerate() {
            let wal_handle = config.wal.handle_for_shard(id).unwrap_or_else(|error| {
                panic!("fixed shard WAL handle must be constructible: {error}")
            });
            let (_, pressure_receiver) = &pressure_channels[id];
            let memtable = Arc::new(
                Memtable::new_with_config(key_target_bytes, config.seal_max_age)
                    .with_hot_sources(id, Arc::clone(&config.hot_sources)),
            );
            memtables.push(Arc::clone(&memtable));
            let owner = ShardOwner {
                id,
                receiver,
                pressure_receiver: pressure_receiver.clone(),
                scheduler: TenantTableRoundRobin::default(),
                shutting_down: false,
                wal_segments: WalSegmentsByKey::new(),
                synced_not_inserted: HashMap::new(),
                pending_generations: PendingGenerationsByKey::new(),
                rotation_cohorts: VecDeque::new(),
                wal_retained_bytes,
                freeze_limit_bytes: config.freeze_limit_bytes,
                replay_chunk: None,
                seal_retry: HashSet::new(),
                retained_generations: HashMap::new(),
                retained_commit_ambiguity: None,
                pipeline: GroupPipeline::default(),
                volume: volume.clone(),
                memtable: Arc::clone(&memtable),
                persistence_cpu: config.persistence_cpu.clone(),
                ingress_cpu: config.ingress_cpu.clone(),
                variant_layouts: Arc::clone(&config.variant_layouts),
                wal_io: config.wal_io.clone(),
                persistence: config.persistence.clone(),
                control_postgres: config.control_postgres.clone(),
                fence_operator: config.fence_operator.clone(),
                completion_tx: senders[id].sender.clone(),
                stream: config.stream,
                cleanup: ScribeWalCleanup::new(config.wal_io.clone(), wal_handle.clone()),
                wal_handle,
                memory_ownership: config.memory_ownership.clone(),
                snapshot: Arc::clone(&snapshots[id]),
                pending: Arc::clone(&pending),
                drained: Arc::clone(&drained),
                committed: Arc::clone(&committed),
                #[cfg(test)]
                fail_next_retirement_release: false,
                #[cfg(test)]
                volume_task: None,
                #[cfg(test)]
                preparation_hold: None,
            };
            retain_started_task(&mut tasks, &abort_handles, runtime.spawn(owner.run()));
        }
        drop(volume);
        // Listed last: it exits once every owner dropped its sender, so a
        // graceful join reaches it after the owners.
        retain_started_task(
            &mut tasks,
            &abort_handles,
            runtime.spawn(volume_writer.run()),
        );
        Arc::new(Self {
            senders,
            memtables,
            pressure_senders,
            snapshots,
            tasks: tokio::sync::Mutex::new(tasks),
            abort_handles,
            pending,
            drained,
            closed: AtomicBool::new(false),
            committed,
            #[cfg(any(test, feature = "test-support"))]
            shutdown_flush_completions: AtomicUsize::new(0),
        })
    }

    /// Returns the shard lane that owns one tenant/table in this runtime's
    /// topology.
    ///
    /// Admission attributes memory to this lane and [`Self::try_send`]
    /// dispatches to it, so both read the one running shard count.
    #[must_use]
    pub(crate) fn lane_for(&self, tenant: DataTenantId, table: &TableRef) -> usize {
        shard_for(tenant, table, self.senders.len())
    }

    /// Returns the number of running shard owners.
    #[must_use]
    pub(crate) fn shard_count(&self) -> usize {
        self.senders.len()
    }

    /// This pod's committed-batch mirror, shared with receipt cleanup.
    pub(crate) fn committed(&self) -> Arc<crate::scribe::committed_batches::CommittedBatches> {
        Arc::clone(&self.committed)
    }

    /// Rows of `append` when it is an honest retry of a batch some owner
    /// already fenced and made visible, so the ingress can acknowledge it with
    /// no first commit instead of queueing it behind fresh writes.
    ///
    /// The batch must match the recorded tenant, batch id, table, accepting
    /// table version, logical slice-set digest, and slice count. Anything else returns `None` and the
    /// append takes the shard path, whose durable fence decides it; a fresh
    /// batch costs one map probe and no digest.
    pub(crate) fn committed_duplicate_rows(&self, append: &PreparedAppend) -> Option<u64> {
        if !self.committed.knows(append.tenant, append.batch_id) {
            return None;
        }
        let (logical_digest, slice_count, rows) = append.logical_identity()?;
        let batch = crate::scribe::committed_batches::CommittedBatch {
            table_fqn: append.table.fqn(),
            table_version: append.table_version()?,
            logical_digest,
            slice_count,
        };
        self.committed
            .contains(append.tenant, append.batch_id, &batch)
            .then_some(rows)
    }

    /// Table version the pod-wide index recorded for `(tenant, batch_id)`
    /// in `table_fqn`, so a request that states no version is prepared under
    /// the one that accepted it.
    pub(crate) fn committed_version(
        &self,
        tenant: DataTenantId,
        batch_id: uuid::Uuid,
        table_fqn: &str,
    ) -> Option<wyrd_spec::vala::ids::TableVersion> {
        self.committed.version(tenant, batch_id, table_fqn)
    }

    /// Enqueue a prepared request onto its deterministic shard.
    ///
    /// The shard is selected by [`Self::lane_for`] so that
    /// distinct batch ids for one (tenant, table) spread across lanes while a
    /// client retry (same `batch_id`) lands on the lane holding its dedup state.
    ///
    /// # Errors
    /// Returns [`ScribeError::IngressClosed`] when the runtime has shut down, or
    /// [`ScribeError::IngestBusy`] when the target shard mailbox is full.
    pub(crate) fn try_send(&self, mut append: PreparedAppend) -> Result<(), ScribeError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ScribeError::IngressClosed);
        }
        let shard = self.lane_for(append.tenant, &append.table);
        let table_name = append.table.fqn();
        if let Some(memory) = append.memory.as_mut() {
            memory.transfer_category(MemoryCategory::Queued)?;
        }
        self.pending.fetch_add(1, Ordering::AcqRel);
        let result = self.senders[shard].try_send(ShardCommand::Append(Box::new(append)));
        if let Err(error) = result {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            self.drained.notify_waiters();
            return Err(match error {
                mpsc::error::TrySendError::Full(ShardCommand::Append(_)) => {
                    ScribeError::IngestBusy { table: table_name }
                }
                mpsc::error::TrySendError::Closed(_) | mpsc::error::TrySendError::Full(_) => {
                    ScribeError::IngressClosed
                }
            });
        }
        Ok(())
    }

    /// Queue one age/pressure flush request per fixed shard owner.
    pub(crate) fn request_expired_flush(&self, now: std::time::Instant) {
        for sender in &self.senders {
            let _ = sender.try_send(ShardCommand::FlushExpired { now });
        }
    }

    /// Run one committed-generation retirement pass across every shard.
    ///
    /// Unlike [`ShardSet::request_expired_flush`], which coalesces a
    /// best-effort age signal, this waits until every owner has completed its
    /// pass. `Scribe::flush_staged` uses it to release the Arrow copies of the
    /// generations it just published rather than leaving them owned until the
    /// next age tick.
    ///
    /// Retirement is immediate: all `ImmutableState::Committed` generations are
    /// retired on this call.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngressClosed`] when an owner has stopped, or an
    /// owner-reported retirement error when one shard cannot process the pass.
    pub(crate) async fn retire_committed(&self) -> Result<(), ScribeError> {
        for sender in &self.senders {
            let (response, result) = tokio::sync::oneshot::channel();
            sender
                .sender
                .send(ShardCommand::RetireCommitted { response })
                .await
                .map_err(|_| ScribeError::IngressClosed)?;
            result.await.map_err(|_| ScribeError::Internal {
                detail: "shard dropped retirement response".to_owned(),
            })??;
        }
        Ok(())
    }

    /// Fan out a pressure-flush signal to every shard owner.
    ///
    /// After a shard-count change, replay can leave a seal key with buckets on
    /// more than one lane, so the pressure signal is broadcast to all
    /// shards. Each shard flushes from its own locally-held bucket set; shards
    /// with no bucket for a given key no-op (existing empty-bucket skip in
    /// `flush_keys`).
    pub(crate) fn request_pressure_flush(&self, keys: &[crate::scribe::seal_key::SealKey]) {
        if keys.is_empty() {
            return;
        }
        for sender in &self.pressure_senders {
            sender.send_replace(Some(PressureSignal {
                keys: keys.to_owned(),
            }));
        }
    }

    /// Flush every active bucket through its owning shard.
    ///
    /// Shards flush one after another. Returns the writable rows the shards
    /// froze, summed across shards.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a shard mailbox is closed or a shard
    /// cannot freeze its writable generations.
    pub(crate) async fn flush_all(&self) -> Result<usize, ScribeError> {
        let mut rows = 0;
        for sender in &self.senders {
            let (response, result) = tokio::sync::oneshot::channel();
            sender
                .sender
                .send(ShardCommand::FlushAll { response })
                .await
                .map_err(|_| ScribeError::IngressClosed)?;
            rows += result.await.map_err(|_| ScribeError::Internal {
                detail: "shard dropped shutdown flush response".to_owned(),
            })??;
            #[cfg(any(test, feature = "test-support"))]
            self.shutdown_flush_completions
                .fetch_add(1, Ordering::AcqRel);
        }
        Ok(rows)
    }

    /// Wait until all accepted shard commands have completed.
    pub(crate) async fn drain(&self) {
        loop {
            let notified = self.drained.notified();
            if self.pending.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Return the number of accepted append commands not yet completed.
    #[must_use]
    pub(crate) fn pending_items(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    /// Read owner-published state without touching any generation map.
    pub(crate) fn memtable_snapshots(&self) -> Result<Vec<ShardMemtableSnapshot>, ScribeError> {
        self.snapshots
            .iter()
            .map(|snapshot| {
                snapshot
                    .lock()
                    .map(|snapshot| snapshot.clone())
                    .map_err(|_| ScribeError::Internal {
                        detail: "shard inspection snapshot lock poisoned".to_owned(),
                    })
            })
            .collect()
    }

    /// Clone the fixed owner channels for synchronous WAL-lane replay routing.
    pub(crate) fn replay_senders(&self) -> Vec<mpsc::Sender<ShardCommand>> {
        self.senders
            .iter()
            .map(|sender| sender.sender.clone())
            .collect()
    }

    /// Drains accepted commands and joins shard owners until `deadline`.
    ///
    /// [`Self::close`] must run first. Cancellation or deadline expiry may
    /// leave partial graceful progress; [`Self::abort_retained`] remains the
    /// mandatory finalizer and ensures no Tokio owner survives shutdown.
    pub(crate) async fn shutdown(&self, deadline: std::time::Instant) {
        self.drain().await;
        for sender in &self.senders {
            let _ = sender.try_send(ShardCommand::Shutdown);
        }
        let Ok(mut tasks) =
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), self.tasks.lock())
                .await
        else {
            return;
        };
        for mut task in tasks.drain(..) {
            if tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
    }
}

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
    async fn poisoned_step(&mut self, detached: bool) -> std::ops::ControlFlow<()> {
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
    async fn service_idle(&mut self) {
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
    fn shutdown_settled(&self) -> bool {
        self.shutting_down
            && self.scheduler.is_empty()
            && self.pending.load(Ordering::Acquire) == 0
            && self.pipeline.is_idle()
            && self.pipeline.deferred.is_empty()
    }

    /// Applies one run-loop wake and returns whether it detached the owner
    /// from its mailbox and pressure channel.
    async fn apply_wake(&mut self, wake: ShardWake) -> bool {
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
    async fn settle_next(&mut self) {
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
}

/// Classifies the one expected shard-group capacity boundary.
///
/// A full device refuses the append before WAL mutation, so the request fails
/// without ACK and a later retry can succeed once space returns. Every other
/// group failure remains an unexpected error.
fn is_expected_wal_capacity(error: &ScribeError) -> bool {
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
fn record_seal(trigger: SealTriggerReason) {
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
fn record_flush(trigger: &'static str, members: usize) {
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
fn record_seal_failure() {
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
fn record_retirement(freed_bytes: usize) {
    metrics::counter!("bifrost_scribe_retirements_total").increment(1);
    metrics::counter!("bifrost_scribe_retired_bytes_total")
        .increment(u64::try_from(freed_bytes).unwrap_or(u64::MAX));
}
