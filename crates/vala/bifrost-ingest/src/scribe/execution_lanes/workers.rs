use super::*;

/// Closed set of CPU work permitted after admission has returned.
#[derive(Debug)]
pub(crate) enum ScribePersistenceCpuOp {
    /// Encode one frozen generation into durable staged runs.
    StageMember(Box<StageMemberOp>),
    /// Merge one claim's staged runs into rolling sealed objects.
    AssembleClaim(Box<AssembleClaimOp>),
    /// Meter and prepare one target-size generation's direct claim on the
    /// persistence CPU lane before `form_direct`.
    PrepareDirectClaim(Box<PrepareDirectClaimOp>),
    /// Encode one target-size generation into its direct claim's objects.
    EncodeDirect(Box<EncodeDirectOp>),
    RestoreReplay {
        replayed: Box<ReplayedSealKey>,
    },
    /// Test-only stalled work proving a detached job retains its root owner.
    ///
    /// Boxed like every sibling so this test-only variant does not set the
    /// size of the operation every production submission moves through.
    #[cfg(test)]
    HoldMemory(Box<HoldMemoryOp>),
}

/// Move-only inputs for the test-only stalled-ownership persistence job.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct HoldMemoryOp {
    /// Root-backed bytes that must remain charged through job completion.
    pub(super) memory: crate::resources::ScribeMemoryLease,
    /// Deterministic signal emitted after the detached job owns the lease.
    pub(super) started: std::sync::mpsc::SyncSender<()>,
    /// Deterministic release gate controlled by the cancellation test.
    pub(super) release: std::sync::mpsc::Receiver<()>,
}

/// Move-only inputs for staging one frozen generation onto the staging volume.
///
/// Staging is the blocking half of the durable boundary the WAL retires
/// against, so it runs on the same bounded lane as Parquet encoding rather
/// than on a runtime thread: the rows are sorted, encoded, fsynced, and
/// preflighted before the operation returns.
#[derive(Debug)]
pub(crate) struct StageMemberOp {
    /// Frozen generation staged without retaining the shard actor.
    pub(crate) frozen: Box<FrozenMemtable>,
    /// Tenant-qualified physical table binding.
    pub(crate) binding: TenantTableBinding,
    /// Physical write recipe resolved before the lane was entered.
    pub(crate) recipe: crate::scribe::write_recipe::WriteRecipe,
    /// Shard, epoch, node, and WAL facts describing where the rows came from.
    pub(crate) origin: crate::scribe::member_stager::StagedMemberOrigin,
    /// Scribe capability charged for the batches the writer materializes.
    pub(crate) memory: crate::resources::ScribeResources,
    /// Pod-level owner of the staged namespace the runs are written into.
    pub(crate) staging: std::sync::Arc<crate::scribe::staging_runtime::ScribeStagingRuntime>,
}

/// Move-only inputs for merging one claim's staged runs into sealed objects.
///
/// The merge decodes one bounded batch per member at a time, which is CPU and
/// allocation bound rather than IO bound, so it belongs on the same lane as
/// encoding rather than on a runtime thread serving other shards.
#[derive(Debug)]
pub(crate) struct AssembleClaimOp {
    /// Claim whose members are being merged.
    pub(crate) claim: Box<crate::scribe::assembly::StagingClaim>,
    /// Runs gathered and re-validated for that claim.
    pub(crate) runs: Box<crate::scribe::claim_assembly::ClaimRuns>,
    /// Object storage the sealed objects stream into.
    pub(crate) remote: crate::scribe::parquet_writer::RemoteObjects,
    /// Scribe capability charged for the batches the writer materializes.
    pub(crate) memory: crate::resources::ScribeResources,
    /// Pod-level owner holding the schema and layout the claim merges under.
    pub(crate) staging: std::sync::Arc<crate::scribe::staging_runtime::ScribeStagingRuntime>,
}

/// Move-only inputs for preparing and canonically metering a direct claim on
/// the persistence CPU lane before `form_direct`.
#[derive(Debug)]
pub(crate) struct PrepareDirectClaimOp {
    /// Frozen generation metered without blocking an async runtime worker.
    pub(crate) frozen: Box<FrozenMemtable>,
    /// Tenant-qualified physical table binding.
    pub(crate) binding: TenantTableBinding,
    /// Physical write recipe resolved before the lane was entered.
    pub(crate) recipe: crate::scribe::write_recipe::WriteRecipe,
    /// Shard, epoch, node, and WAL facts describing where the rows came from.
    pub(crate) origin: crate::scribe::member_stager::StagedMemberOrigin,
    /// Scribe capability attached to the staging request.
    pub(crate) memory: crate::resources::ScribeResources,
    /// Pod-level owner of the staged lifecycle.
    pub(crate) staging: std::sync::Arc<crate::scribe::staging_runtime::ScribeStagingRuntime>,
}

/// Move-only inputs for encoding one target-size generation into the sealed
/// objects its direct claim publishes, without a local run.
#[derive(Debug)]
pub(crate) struct EncodeDirectOp {
    /// Frozen generation encoded without retaining the shard actor.
    pub(crate) frozen: Box<FrozenMemtable>,
    /// The direct claim the objects are sealed for.
    pub(crate) direct: Box<crate::scribe::staging_runtime::DirectClaim>,
    /// Object storage the sealed object streams into.
    pub(crate) remote: crate::scribe::parquet_writer::RemoteObjects,
    /// Scribe capability charged for the batches the writer materializes.
    pub(crate) memory: crate::resources::ScribeResources,
    /// Pod-level owner of the staged lifecycle.
    pub(crate) staging: std::sync::Arc<crate::scribe::staging_runtime::ScribeStagingRuntime>,
}

/// Results produced by [`ScribePersistenceCpuPool`].
#[derive(Debug)]
pub(crate) enum ScribePersistenceCpuResult {
    ReplayRestored(Box<FrozenMemtable>),
    MemberStaged(Box<crate::scribe::member_stager::StagedRuns>),
    ClaimAssembled(Box<crate::scribe::claim_assembly::AssembledClaim>),
    DirectClaimPrepared(Box<crate::scribe::staging_runtime::DirectClaim>),
    DirectEncoded(Box<crate::scribe::parquet_writer::BoundedParquetArtifactSet>),
}

/// Executes one persistence operation after it has moved onto a Rayon worker.
///
/// Keeping dispatch inside the detached worker preserves ownership of root
/// memory for native and OTLP production even when the async submitter is
/// cancelled.
///
/// # Errors
///
/// Returns the stable preprocessing, projection, encoding, replay, or
/// test-synchronization error produced by the selected operation.
/// Runs one Scribe CPU job on its Rayon worker, on a shared process CPU lane
/// as `tenant`'s Bifrost work when the pool has joined the lanes.
///
/// The job begins its own non-cancellable operation: Scribe keeps its own
/// queue bounds and byte admission, and acknowledged durable work must not
/// be a pressure victim. Request-path jobs pass their frame's tenant;
/// persistence jobs mix tenants and pass `None`.
pub(super) fn on_lane<T>(
    workloads: Option<&WorkloadManager>,
    tenant: Option<DataTenantId>,
    job: impl FnOnce() -> T,
) -> T {
    let Some(workloads) = workloads else {
        return job();
    };
    let operation = workloads.begin(Workload::Bifrost, tenant, None);
    workloads.lanes().run_blocking(operation.context(), job)
}

pub(super) fn execute_persistence_operation(
    operation: ScribePersistenceCpuOp,
) -> Result<ScribePersistenceCpuResult, ScribeError> {
    match operation {
        ScribePersistenceCpuOp::StageMember(operation) => stage_member(*operation),
        ScribePersistenceCpuOp::AssembleClaim(operation) => assemble_claim(*operation),
        ScribePersistenceCpuOp::PrepareDirectClaim(operation) => {
            let PrepareDirectClaimOp {
                frozen,
                binding,
                recipe,
                origin,
                memory,
                staging,
            } = *operation;
            let context = crate::scribe::staging_runtime::ClaimContext {
                schema: std::sync::Arc::clone(&frozen.schema),
                layout: (*recipe.layout).clone(),
                sort_order_id: recipe.sort_order_id,
                binding: binding.clone(),
            };
            staging
                .direct_claim(
                    &crate::scribe::member_stager::StageMemberRequest {
                        frozen: &frozen,
                        binding: &binding,
                        layout: &recipe.layout,
                        origin,
                        memory,
                        ready_at: chrono::Utc::now(),
                    },
                    context,
                )
                .map(|direct| ScribePersistenceCpuResult::DirectClaimPrepared(Box::new(direct)))
        }
        ScribePersistenceCpuOp::EncodeDirect(operation) => {
            let EncodeDirectOp {
                frozen,
                direct,
                remote,
                memory,
                staging,
            } = *operation;
            staging
                .encode_direct(
                    &direct,
                    &frozen,
                    crate::scribe::parquet_writer::ArtifactDestination::Remote(&remote),
                    memory,
                )
                .map(|artifacts| ScribePersistenceCpuResult::DirectEncoded(Box::new(artifacts)))
        }
        ScribePersistenceCpuOp::RestoreReplay { replayed } => {
            let frozen = crate::scribe::memtable::Memtable::decode_replayed(&replayed)?;
            Ok(ScribePersistenceCpuResult::ReplayRestored(Box::new(frozen)))
        }
        #[cfg(test)]
        ScribePersistenceCpuOp::HoldMemory(held) => {
            let HoldMemoryOp {
                memory,
                started,
                release,
            } = *held;
            started.send(()).map_err(|error| ScribeError::Internal {
                detail: format!("stalled ownership test could not signal start: {error}"),
            })?;
            release.recv().map_err(|error| ScribeError::Internal {
                detail: format!("stalled ownership test release failed: {error}"),
            })?;
            drop(memory);
            Err(ScribeError::Internal {
                detail: "stalled ownership test completed".to_owned(),
            })
        }
    }
}

/// Encodes one frozen generation into durable staged runs.
///
/// The context the runs are recorded under is the one they are encoded with,
/// so a later merge of this member cannot pick up a schema or sort order the
/// rows were not written against.
///
/// # Errors
///
/// Returns the staging failure when the member directory, encoding, fsync,
/// preflight, or durable byte admission refuses the member.
pub(super) fn stage_member(
    operation: StageMemberOp,
) -> Result<ScribePersistenceCpuResult, ScribeError> {
    let StageMemberOp {
        frozen,
        binding,
        recipe,
        origin,
        memory,
        staging,
    } = operation;
    let context = crate::scribe::staging_runtime::ClaimContext {
        schema: std::sync::Arc::clone(&frozen.schema),
        layout: (*recipe.layout).clone(),
        sort_order_id: recipe.sort_order_id,
        binding: binding.clone(),
    };
    staging
        .encode_member(
            crate::scribe::member_stager::StageMemberRequest {
                frozen: &frozen,
                binding: &binding,
                layout: &recipe.layout,
                origin,
                memory,
                ready_at: chrono::Utc::now(),
            },
            context,
        )
        .map(|staged| ScribePersistenceCpuResult::MemberStaged(Box::new(staged)))
}

/// Merges one claim's staged runs into rolling sealed objects.
///
/// # Errors
///
/// Returns the assembly failure when a run cannot be decoded, the writer
/// refuses a batch, or the merge writes a different number of rows than the
/// claim's members promised.
pub(super) fn assemble_claim(
    operation: AssembleClaimOp,
) -> Result<ScribePersistenceCpuResult, ScribeError> {
    let AssembleClaimOp {
        claim,
        runs,
        remote,
        memory,
        staging,
    } = operation;
    staging
        .assemble(
            &claim,
            crate::scribe::staging_runtime::AssembleRequest {
                runs: &runs,
                destination: crate::scribe::parquet_writer::ArtifactDestination::Remote(&remote),
                memory,
            },
        )
        .map(|assembled| ScribePersistenceCpuResult::ClaimAssembled(Box::new(assembled)))
}

/// Bounded persistence CPU lane for day splitting and WAL serialization.
#[derive(Debug, Clone)]
pub struct ScribePersistenceCpuPool {
    pub(super) pool: Arc<rayon::ThreadPool>,
    pub(super) permits: Arc<Semaphore>,
    pub(super) depth: Arc<AtomicUsize>,
    pub(super) active: Arc<AtomicUsize>,
    pub(super) panics: Arc<AtomicU64>,
    pub(super) completed: Arc<AtomicU64>,
    pub(super) failed: Arc<AtomicU64>,
    pub(super) saturation_events: Arc<AtomicU64>,
    pub(super) drained: Arc<Notify>,
    pub(super) capacity: usize,
    /// The process workload manager whose CPU lanes every job runs on, once
    /// the pool joins them at Scribe build.
    pub(super) workloads: Option<WorkloadManager>,
}

impl ScribePersistenceCpuPool {
    /// Runs every later job on the process CPU lanes as Bifrost work.
    pub(crate) fn join_lanes(&mut self, workloads: &WorkloadManager) {
        self.workloads = Some(workloads.clone());
    }

    /// Closes admission to the persistence CPU lane without waiting for active Rayon work.
    pub(crate) fn close(&self) {
        self.permits.close();
    }
    /// Builds a persistence CPU lane with the fixed test queue bound.
    ///
    /// Production boot always states its own bound through
    /// [`Self::try_new_with_capacity`]; only bounded tests want a default.
    ///
    /// # Panics
    ///
    /// Panics if the fixed Rayon pool cannot be constructed.
    #[cfg(test)]
    pub(crate) fn new(worker_count: usize) -> Self {
        Self::new_with_capacity(worker_count, 64)
    }

    /// Build the fixed persistence CPU lane with an explicit queue bound.
    ///
    /// # Panics
    ///
    /// Panics if the fixed Rayon pool cannot be constructed.
    pub fn new_with_capacity(worker_count: usize, capacity: usize) -> Self {
        Self::try_new_with_capacity(worker_count, capacity)
            .expect("Scribe persistence Rayon pool must be constructible")
    }

    /// Fallible pool builder used by server boot.
    pub fn try_new_with_capacity(
        worker_count: usize,
        capacity: usize,
    ) -> Result<Self, rayon::ThreadPoolBuildError> {
        let capacity = capacity.max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(worker_count.max(1))
            .thread_name(|index| format!("wyrd-scribe-persistence-cpu-{index}"))
            .build()?;
        register_lane_gauges("persistence");
        Ok(Self {
            pool: Arc::new(pool),
            permits: Arc::new(Semaphore::new(capacity)),
            depth: Arc::new(AtomicUsize::new(0)),
            active: Arc::new(AtomicUsize::new(0)),
            panics: Arc::new(AtomicU64::new(0)),
            completed: Arc::new(AtomicU64::new(0)),
            failed: Arc::new(AtomicU64::new(0)),
            saturation_events: Arc::new(AtomicU64::new(0)),
            drained: Arc::new(Notify::new()),
            capacity,
            workloads: None,
        })
    }

    /// Returns how many Rayon threads run this lane's work.
    #[must_use]
    pub fn thread_count(&self) -> usize {
        self.pool.current_num_threads()
    }

    /// Acquires one application-level persistence lane permit.
    ///
    /// A saturated lane waits on the bounded semaphore and records one
    /// saturation event; a closed lane refuses the operation.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the persistence lane is closed.
    pub(super) async fn acquire_permit(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, ScribeError> {
        match Arc::clone(&self.permits).try_acquire_owned() {
            Ok(permit) => Ok(permit),
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                self.saturation_events.fetch_add(1, Ordering::Relaxed);
                Arc::clone(&self.permits)
                    .acquire_owned()
                    .await
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("persistence CPU lane closed: {error}"),
                    })
            }
            Err(tokio::sync::TryAcquireError::Closed) => Err(ScribeError::Internal {
                detail: "persistence CPU lane closed".to_owned(),
            }),
        }
    }

    /// Runs one persistence CPU operation on the fixed Rayon pool.
    ///
    /// The operation and every root-backed owner it contains move into the
    /// detached worker. Dropping the async waiter therefore cannot release
    /// admitted memory before the worker exits.
    ///
    /// # Errors
    ///
    /// Returns the operation error, a stable panic refusal, or an internal
    /// error when the worker drops its result channel.
    pub(crate) async fn submit(
        &self,
        operation: ScribePersistenceCpuOp,
    ) -> Result<ScribePersistenceCpuResult, ScribeError> {
        let permit = self.acquire_permit().await?;
        let depth = Arc::clone(&self.depth);
        let drained = Arc::clone(&self.drained);
        let panics = Arc::clone(&self.panics);
        let completed = Arc::clone(&self.completed);
        let failed = Arc::clone(&self.failed);
        let (sender, receiver) = oneshot::channel();
        depth.fetch_add(1, Ordering::AcqRel);
        record_lane_enqueued("persistence");
        let active = Arc::clone(&self.active);
        let workloads = self.workloads.clone();
        self.pool.spawn_fifo(move || {
            let started = std::time::Instant::now();
            active.fetch_add(1, Ordering::AcqRel);
            record_lane_started("persistence");
            let result = catch_unwind(AssertUnwindSafe(|| {
                on_lane(workloads.as_ref(), None, || {
                    execute_persistence_operation(operation)
                })
            }));
            depth.fetch_sub(1, Ordering::AcqRel);
            active.fetch_sub(1, Ordering::AcqRel);
            record_lane_finished("persistence");
            drained.notify_waiters();
            drop(permit);
            let result = result.unwrap_or_else(|_| {
                panics.fetch_add(1, Ordering::Relaxed);
                Err(ScribeError::Internal {
                    detail: "Scribe persistence CPU worker panicked".to_owned(),
                })
            });
            if result.is_ok() {
                completed.fetch_add(1, Ordering::Relaxed);
            } else {
                failed.fetch_add(1, Ordering::Relaxed);
            }
            record_lane_job("persistence", result.is_ok(), started.elapsed());
            let _ = sender.send(result);
        });
        receiver.await.map_err(|_| ScribeError::Internal {
            detail: "Scribe persistence CPU worker dropped its result".to_owned(),
        })?
    }

    pub(crate) fn snapshot(&self) -> crate::scribe::telemetry::ExecutorSnapshot {
        crate::scribe::telemetry::ExecutorSnapshot {
            depth: self.depth.load(Ordering::Acquire),
            capacity: self.capacity,
            saturation_events: self.saturation_events.load(Ordering::Relaxed),
            completed: self.completed.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            panicked: self.panics.load(Ordering::Relaxed),
        }
    }

    /// Wait until every job submitted to this lane has reached a terminal.
    ///
    /// Shutdown uses this to establish that no worker thread is still touching
    /// WAL state, resource leases, or lane metrics before the owning Scribe
    /// releases them. Delegates to [`wait_lane_drained`], which registers for
    /// the drain edge before sampling the counter so an already-idle lane
    /// cannot be missed.
    pub(crate) async fn drain(&self) {
        wait_lane_drained(&self.depth, &self.drained).await;
    }

    #[cfg(test)]
    pub(super) fn worker_name(&self) -> String {
        self.pool.install(|| {
            std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_owned()
        })
    }
}

/// Closed set of filesystem work permitted on the WAL IO lane.
#[derive(Debug)]
pub(crate) enum ScribeWalIoOp {
    /// Writes one group's ingress slices, in order, in one WAL IO operation
    /// while retaining every root owner whose payloads it holds.
    WriteIngressSlices {
        /// Fixed shard WAL handle receiving the prepared slices.
        wal: WalHandle,
        /// Move-only current IPC payloads and framing facts, in WAL order.
        appends: Vec<PreparedWalAppend>,
        /// Root leases retained until the detached WAL writes return.
        memory: Vec<crate::resources::ScribeMemoryLease>,
    },
    /// Writes one group's prepared records, in order, in one WAL IO operation.
    WritePrepared {
        /// Fixed shard WAL handle receiving the records.
        wal: WalHandle,
        /// Prepared records in WAL order.
        appends: Vec<PreparedWalAppend>,
    },
    SyncWal {
        wal: WalHandle,
        segments: Vec<Arc<WalSegment>>,
    },
    /// Replays one recovery inventory while pinning the current segment in the
    /// existing WAL owner; an error or cancellation retains unread source bytes.
    ReplayDirectoryStream {
        path: PathBuf,
        /// Existing WAL writer whose retirement references pin the segment being read.
        wal: Arc<crate::scribe::wal::WalWriter>,
        /// Replacement actor stream whose lower same-node epochs are eligible.
        recovery_stream: StreamIdentity,
        shard_senders: Vec<mpsc::Sender<crate::scribe::shards::ShardCommand>>,
        memory: ScribeResources,
        /// Cooperative shutdown flag checked between replay records and settlements.
        cancelled: Arc<AtomicBool>,
        /// Acknowledgement fences that let a shard chain end at a bad record
        /// in its unacknowledged tail; `None` fails every bad record closed.
        fences: Option<crate::scribe::replay::ReplayFences>,
    },
    RetireWal {
        wal: WalHandle,
        /// Segments to release, each with the bound below which the shard's
        /// appends to it are retired.
        segments: Vec<(WalSegmentRef, crate::scribe::wal::WalLsn)>,
    },
}

/// Results produced by [`ScribeWalIoPool`].
#[derive(Debug)]
pub(crate) enum ScribeWalIoResult {
    /// Every ingress slice of one group was accepted by its WAL owner.
    IngressSlicesWritten {
        /// WAL append identities, in the submitted order.
        results: Vec<WalAppendResult>,
        /// Root leases returned after detached WAL work completed.
        memory: Vec<crate::resources::ScribeMemoryLease>,
    },
    /// Every prepared record of one operation was written, in submitted order.
    WalWritten {
        /// WAL append identities, in the submitted order.
        results: Vec<WalAppendResult>,
    },
    WalSynced,
    Completed,
    /// Reports a fully settled in-worker replay after each manifest was durably
    /// advanced before generation retirement and all safe reader pins closed.
    ReplayStreamCompleted {
        /// Number of restored immutable generations.
        restored: usize,
        /// Maximum completed retirements awaiting settlement at one time.
        retirement_high_water: usize,
    },
}

/// One shard's coalescing WAL cleanup backlog.
///
/// The shard owner hands off physical retirement here and never waits for
/// it. At most one batch per shard runs at a time;
/// everything handed off while it runs merges into the next batch, so a slow
/// disk grows one batch's segment list instead of the number of waiting
/// tasks. Retirement segments are concatenated, never deduplicated: each one
/// releases one WAL reference. A failed batch is not re-queued, because
/// releasing its references again would double-count them; the WAL keeps
/// failed deletions deferred and retries them on its next pass.
#[derive(Debug, Clone)]
pub(crate) struct ScribeWalCleanup {
    pub(super) lane: ScribeWalIoPool,
    pub(super) wal: WalHandle,
    pub(super) backlog: Arc<std::sync::Mutex<WalCleanupBacklog>>,
}

/// Work handed to a [`ScribeWalCleanup`] and not yet taken by a batch.
#[derive(Debug, Default)]
pub(super) struct WalCleanupBacklog {
    /// WAL references to release, one per entry, each with its append bound.
    pub(super) retire: Vec<(WalSegmentRef, crate::scribe::wal::WalLsn)>,
    /// Callers answered once the batch holding their request finishes.
    pub(super) waiters: Vec<oneshot::Sender<Result<(), ScribeError>>>,
    /// Whether a batch task is running; it drains the backlog before exiting.
    pub(super) running: bool,
}

impl WalCleanupBacklog {
    /// Whether no work or waiter is left for a batch.
    pub(super) fn is_empty(&self) -> bool {
        self.retire.is_empty() && self.waiters.is_empty()
    }
}

impl ScribeWalCleanup {
    /// Creates the cleanup backlog for one shard's WAL handle.
    pub(crate) fn new(lane: ScribeWalIoPool, wal: WalHandle) -> Self {
        Self {
            lane,
            wal,
            backlog: Arc::default(),
        }
    }

    /// Releases one WAL reference per segment in the background, and the
    /// shard's append claims below `below`.
    pub(crate) fn retire(&self, segments: Vec<WalSegmentRef>, below: crate::scribe::wal::WalLsn) {
        if segments.is_empty() {
            return;
        }
        self.enqueue(|backlog| {
            backlog
                .retire
                .extend(segments.into_iter().map(|segment| (segment, below)));
        });
    }

    /// Answers `response` once every cleanup handed off before this call has
    /// finished. Failed cleanup is logged and left deferred in the WAL, so
    /// the answer marks the boundary, not the outcome.
    pub(crate) fn answer_when_finished(&self, response: oneshot::Sender<Result<(), ScribeError>>) {
        self.enqueue(|backlog| backlog.waiters.push(response));
    }

    /// Returns a receiver answered as [`Self::answer_when_finished`] does.
    #[cfg(test)]
    pub(crate) fn finished(&self) -> oneshot::Receiver<Result<(), ScribeError>> {
        let (sender, receiver) = oneshot::channel();
        self.answer_when_finished(sender);
        receiver
    }

    /// Locks the backlog. It holds only plain lists that no panic can leave
    /// half-updated, so a poisoned lock still guards valid state.
    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, WalCleanupBacklog> {
        self.backlog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Adds work and starts a batch task unless one is already running.
    pub(super) fn enqueue(&self, add: impl FnOnce(&mut WalCleanupBacklog)) {
        let mut backlog = self.lock();
        add(&mut backlog);
        if std::mem::replace(&mut backlog.running, true) {
            return;
        }
        drop(backlog);
        let cleanup = self.clone();
        self.lane
            .spawn_background(async move { cleanup.run().await });
    }

    /// Runs batches until the backlog is empty, then clears `running` under
    /// the same lock, so a later hand-off starts a new task.
    pub(super) async fn run(&self) {
        loop {
            let batch = {
                let mut backlog = self.lock();
                if backlog.is_empty() {
                    backlog.running = false;
                    return;
                }
                let batch = std::mem::take(&mut *backlog);
                backlog.running = true;
                batch
            };
            if !batch.retire.is_empty() {
                self.lane
                    .run_background(ScribeWalIoOp::RetireWal {
                        wal: self.wal.clone(),
                        segments: batch.retire,
                    })
                    .await;
            }
            for waiter in batch.waiters {
                let _ = waiter.send(Ok(()));
            }
        }
    }
}

/// Bounded filesystem lane for WAL append, sync, replay support, and retirement.
#[derive(Debug, Clone)]
pub struct ScribeWalIoPool {
    /// Rayon executor dedicated to bounded WAL filesystem operations.
    pub(super) pool: Arc<rayon::ThreadPool>,
    /// Queue permits bounding active and waiting WAL operations.
    pub(super) permits: Arc<Semaphore>,
    /// Current queued and active operation count.
    pub(super) depth: Arc<AtomicUsize>,
    /// Current operations executing on Rayon workers.
    pub(super) active: Arc<AtomicUsize>,
    /// Worker panics converted into typed failures.
    pub(super) panics: Arc<AtomicU64>,
    /// Successfully completed WAL operations.
    pub(super) completed: Arc<AtomicU64>,
    /// WAL operations that returned a typed failure.
    pub(super) failed: Arc<AtomicU64>,
    /// Times admission encountered a full WAL queue.
    pub(super) saturation_events: Arc<AtomicU64>,
    /// Notification used by bounded drain waiters.
    pub(super) drained: Arc<Notify>,
    /// Bounds running background cleanup to the pool's extra threads, so
    /// retirement never holds a configured worker that appends and syncs need.
    pub(super) background_permits: Arc<Semaphore>,
    /// Background jobs spawned and not yet terminal, including those still
    /// waiting for a background permit; drain waits for them too.
    pub(super) background: Arc<AtomicUsize>,
    /// Deterministic synchronization delay used by approved test harnesses.
    pub(super) sync_delay: std::time::Duration,
    /// Maximum admitted WAL operations.
    pub(super) capacity: usize,
    /// Retire operations submitted through the production lane in unit tests.
    #[cfg(test)]
    pub(super) retire_submissions: Arc<AtomicU64>,
    /// Sync operations submitted through the production lane in unit tests.
    #[cfg(test)]
    pub(super) sync_submissions: Arc<AtomicU64>,
    /// Record write operations submitted through the production lane in unit tests.
    #[cfg(test)]
    pub(super) write_submissions: Arc<AtomicU64>,
    /// One armed hold on the next operation of one kind: the worker reports
    /// the completed operation and keeps its result until the holder
    /// releases it.
    #[cfg(test)]
    pub(super) sync_hold: Arc<std::sync::Mutex<Option<(WalHoldKind, WalSyncHold)>>>,
}

/// The WAL operation kind a test hold catches.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalHoldKind {
    /// [`ScribeWalIoOp::SyncWal`].
    Sync,
    /// [`ScribeWalIoOp::RetireWal`].
    Retire,
}

#[cfg(test)]
impl WalHoldKind {
    /// Reports whether `operation` is of this kind.
    pub(super) fn matches(self, operation: &ScribeWalIoOp) -> bool {
        matches!(
            (self, operation),
            (Self::Sync, ScribeWalIoOp::SyncWal { .. })
                | (Self::Retire, ScribeWalIoOp::RetireWal { .. })
        )
    }
}

/// A test hold placed on one WAL operation after it completes.
#[cfg(test)]
#[derive(Debug)]
pub(super) struct WalSyncHold {
    /// Fired by the worker once the held sync has completed.
    pub(super) reached: oneshot::Sender<()>,
    /// Ends the hold; a dropped sender also releases it.
    pub(super) release: std::sync::mpsc::Receiver<()>,
}

impl ScribeWalIoPool {
    /// Closes admission to the WAL IO lane without waiting for active Rayon work.
    pub(crate) fn close(&self) {
        self.permits.close();
    }
    /// Build the fixed WAL IO lane.
    #[cfg(test)]
    pub(crate) fn new(worker_count: usize) -> Self {
        Self::new_with_capacity(worker_count, WAL_IO_QUEUE_ITEMS)
    }

    /// Build the fixed WAL IO lane with an explicit queue bound.
    ///
    /// # Panics
    ///
    /// Panics if the fixed Rayon pool cannot be constructed.
    pub fn new_with_capacity(worker_count: usize, capacity: usize) -> Self {
        Self::try_new_with_capacity(worker_count, capacity)
            .expect("Scribe WAL IO Rayon pool must be constructible")
    }

    /// Fallible pool builder used by server boot.
    pub fn try_new_with_capacity(
        worker_count: usize,
        capacity: usize,
    ) -> Result<Self, rayon::ThreadPoolBuildError> {
        Self::try_new_with_capacity_and_delay(worker_count, capacity, std::time::Duration::ZERO)
    }

    /// Build the WAL lane with a deterministic sync delay for benchmark and
    /// failure-injection harnesses. Production boot passes zero delay.
    pub fn try_new_with_capacity_and_delay(
        worker_count: usize,
        capacity: usize,
        sync_delay: std::time::Duration,
    ) -> Result<Self, rayon::ThreadPoolBuildError> {
        let capacity = capacity.max(1);
        let worker_count = worker_count.max(1);
        let background_slots = (worker_count / 2).max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(worker_count + background_slots)
            .thread_name(|index| format!("wyrd-scribe-wal-io-{index}"))
            .build()?;
        register_lane_gauges("wal_io");
        Ok(Self {
            pool: Arc::new(pool),
            permits: Arc::new(Semaphore::new(capacity)),
            depth: Arc::new(AtomicUsize::new(0)),
            active: Arc::new(AtomicUsize::new(0)),
            panics: Arc::new(AtomicU64::new(0)),
            completed: Arc::new(AtomicU64::new(0)),
            failed: Arc::new(AtomicU64::new(0)),
            saturation_events: Arc::new(AtomicU64::new(0)),
            drained: Arc::new(Notify::new()),
            background_permits: Arc::new(Semaphore::new(background_slots)),
            background: Arc::new(AtomicUsize::new(0)),
            sync_delay,
            capacity,
            #[cfg(test)]
            retire_submissions: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            sync_submissions: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            write_submissions: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            sync_hold: Arc::default(),
        })
    }

    pub(crate) async fn submit(
        &self,
        operation: ScribeWalIoOp,
    ) -> Result<ScribeWalIoResult, ScribeError> {
        #[cfg(test)]
        if matches!(&operation, ScribeWalIoOp::RetireWal { .. }) {
            self.retire_submissions.fetch_add(1, Ordering::AcqRel);
        }
        #[cfg(test)]
        if matches!(&operation, ScribeWalIoOp::SyncWal { .. }) {
            self.sync_submissions.fetch_add(1, Ordering::AcqRel);
        }
        #[cfg(test)]
        if matches!(
            &operation,
            ScribeWalIoOp::WriteIngressSlices { .. } | ScribeWalIoOp::WritePrepared { .. }
        ) {
            self.write_submissions.fetch_add(1, Ordering::AcqRel);
        }
        let permit = match self.permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                self.saturation_events.fetch_add(1, Ordering::Relaxed);
                self.permits
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("WAL IO lane closed: {error}"),
                    })?
            }
            Err(tokio::sync::TryAcquireError::Closed) => {
                return Err(ScribeError::Internal {
                    detail: "WAL IO lane closed".to_owned(),
                });
            }
        };
        let depth = Arc::clone(&self.depth);
        let drained = Arc::clone(&self.drained);
        let panics = Arc::clone(&self.panics);
        let completed = Arc::clone(&self.completed);
        let failed = Arc::clone(&self.failed);
        let delay = self.sync_delay;
        let (sender, receiver) = oneshot::channel();
        #[cfg(test)]
        let hold = {
            let mut armed = self
                .sync_hold
                .lock()
                .expect("WAL sync hold lock must not be poisoned");
            armed
                .as_ref()
                .is_some_and(|(kind, _)| kind.matches(&operation))
                .then(|| armed.take().map(|(_, hold)| hold))
                .flatten()
        };
        depth.fetch_add(1, Ordering::AcqRel);
        record_lane_enqueued("wal_io");
        let active = Arc::clone(&self.active);
        let queued = std::time::Instant::now();
        self.pool.spawn_fifo(move || {
            record_lane_wait("wal_io", queued);
            let started = std::time::Instant::now();
            active.fetch_add(1, Ordering::AcqRel);
            record_lane_started("wal_io");
            let result = catch_unwind(AssertUnwindSafe(|| execute_wal_io(operation, delay)));
            #[cfg(test)]
            if let Some(hold) = hold {
                let _ = hold.reached.send(());
                let _ = hold.release.recv();
            }
            depth.fetch_sub(1, Ordering::AcqRel);
            active.fetch_sub(1, Ordering::AcqRel);
            record_lane_finished("wal_io");
            drained.notify_waiters();
            drop(permit);
            let result = result.unwrap_or_else(|_| {
                panics.fetch_add(1, Ordering::Relaxed);
                Err(ScribeError::Internal {
                    detail: "Scribe WAL IO worker panicked".to_owned(),
                })
            });
            if result.is_ok() {
                completed.fetch_add(1, Ordering::Relaxed);
            } else {
                failed.fetch_add(1, Ordering::Relaxed);
            }
            record_lane_job("wal_io", result.is_ok(), started.elapsed());
            let _ = sender.send(result);
        });
        receiver.await.map_err(|_| ScribeError::Internal {
            detail: "Scribe WAL IO worker dropped its result".to_owned(),
        })?
    }

    pub(crate) fn snapshot(&self) -> crate::scribe::telemetry::ExecutorSnapshot {
        crate::scribe::telemetry::ExecutorSnapshot {
            depth: self.depth.load(Ordering::Acquire),
            capacity: self.capacity,
            saturation_events: self.saturation_events.load(Ordering::Relaxed),
            completed: self.completed.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            panicked: self.panics.load(Ordering::Relaxed),
        }
    }

    /// Wait until every job submitted to this lane has reached a terminal.
    ///
    /// Shutdown uses this to establish that no worker thread is still touching
    /// WAL state, resource leases, or lane metrics before the owning Scribe
    /// releases them. Delegates to [`wait_lane_drained`], which registers for
    /// the drain edge before sampling the counter so an already-idle lane
    /// cannot be missed. Background jobs count from the moment they are
    /// spawned, so one still waiting for its permit is not missed either.
    pub(crate) async fn drain(&self) {
        wait_lane_drained(&self.background, &self.drained).await;
        wait_lane_drained(&self.depth, &self.drained).await;
    }

    /// Runs `work` as a detached background task that [`Self::drain`]
    /// waits for from the moment it is spawned.
    pub(super) fn spawn_background(
        &self,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.background.fetch_add(1, Ordering::AcqRel);
        let lane = self.clone();
        tokio::spawn(async move {
            work.await;
            lane.background.fetch_sub(1, Ordering::AcqRel);
            lane.drained.notify_waiters();
        });
    }

    /// Runs one cleanup operation under a background permit.
    ///
    /// The pool has one extra thread per permit, so the configured workers
    /// stay free for appends and syncs. A failure is logged, not returned:
    /// cleanup results change no owner state, and the WAL keeps a failed
    /// deletion deferred for its next pass.
    pub(super) async fn run_background(&self, operation: ScribeWalIoOp) {
        let result = match Arc::clone(&self.background_permits).acquire_owned().await {
            Ok(_permit) => self.submit(operation).await,
            Err(error) => Err(ScribeError::Internal {
                detail: format!("WAL background permits closed: {error}"),
            }),
        };
        if let Err(error) = result {
            tracing::warn!(error = %error, "background WAL cleanup failed; the WAL keeps it deferred for the next retirement pass");
        }
    }

    #[cfg(test)]
    pub(super) fn worker_name(&self) -> String {
        self.pool.install(|| {
            std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_owned()
        })
    }

    /// Returns retirement submissions observed at the production WAL lane boundary.
    #[cfg(test)]
    pub(crate) fn retire_submissions_for_test(&self) -> u64 {
        self.retire_submissions.load(Ordering::Acquire)
    }

    /// Returns sync submissions observed at the production WAL lane boundary.
    #[cfg(test)]
    pub(crate) fn sync_submissions_for_test(&self) -> u64 {
        self.sync_submissions.load(Ordering::Acquire)
    }

    /// Returns record write submissions observed at the production WAL lane boundary.
    #[cfg(test)]
    pub(crate) fn write_submissions_for_test(&self) -> u64 {
        self.write_submissions.load(Ordering::Acquire)
    }

    /// Holds the next submitted sync after it is durable.
    ///
    /// The returned receiver fires once that sync has completed on its worker;
    /// the worker keeps the result from its submitter until the returned
    /// sender sends or is dropped, so a test can observe a durable group while
    /// its IO completion is still outstanding.
    ///
    /// # Panics
    ///
    /// Panics if the hold lock is poisoned.
    #[cfg(test)]
    pub(crate) fn hold_next_sync_for_test(
        &self,
    ) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        self.hold_next_for_test(WalHoldKind::Sync)
    }

    /// Holds the next submitted operation of `kind` after it completes; see
    /// [`Self::hold_next_sync_for_test`].
    ///
    /// # Panics
    ///
    /// Panics if the hold lock is poisoned.
    #[cfg(test)]
    pub(crate) fn hold_next_for_test(
        &self,
        kind: WalHoldKind,
    ) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, reached_rx) = oneshot::channel();
        let (release_tx, release) = std::sync::mpsc::channel();
        *self
            .sync_hold
            .lock()
            .expect("WAL sync hold lock must not be poisoned") =
            Some((kind, WalSyncHold { reached, release }));
        (reached_rx, release_tx)
    }
}

/// Executes one detached WAL operation while retaining its admitted owners.
///
/// # Errors
///
/// Returns the WAL append, synchronization, or retirement error produced by
/// the selected operation.
pub(super) fn execute_wal_io(
    operation: ScribeWalIoOp,
    delay: std::time::Duration,
) -> Result<ScribeWalIoResult, ScribeError> {
    match operation {
        ScribeWalIoOp::WriteIngressSlices {
            wal,
            appends,
            memory,
        } => {
            let results = appends
                .into_iter()
                .map(|append| wal.append_prepared(append))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ScribeWalIoResult::IngressSlicesWritten { results, memory })
        }
        ScribeWalIoOp::WritePrepared { wal, appends } => {
            let results = appends
                .into_iter()
                .map(|append| wal.append_prepared(append))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ScribeWalIoResult::WalWritten { results })
        }
        ScribeWalIoOp::SyncWal { wal, segments } => {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            wal.sync_segments(&segments)?;
            Ok(ScribeWalIoResult::WalSynced)
        }
        ScribeWalIoOp::ReplayDirectoryStream {
            path,
            wal,
            recovery_stream,
            shard_senders,
            memory,
            cancelled,
            fences,
        } => execute_replay_directory_stream(
            &path,
            wal.as_ref(),
            recovery_stream,
            &shard_senders,
            &memory,
            &cancelled,
            fences.as_ref(),
        ),
        ScribeWalIoOp::RetireWal { wal, segments } => {
            wal.retire_segments_below(&segments)?;
            Ok(ScribeWalIoResult::Completed)
        }
    }
}

/// Replays one bounded WAL inventory and synchronously settles each shard handoff.
///
/// Cancellation is checked before every new shard send. Once sent, the response
/// is awaited before cancellation may terminate recovery, preserving one owner
/// and deterministic settlement.
///
/// # Errors
///
/// Returns [`ScribeError`] for discovery, admission, corruption, cancellation,
/// channel closure, shard restoration failure, or a failed fence lookup.
pub(super) fn execute_replay_directory_stream(
    path: &Path,
    wal: &crate::scribe::wal::WalWriter,
    recovery_stream: StreamIdentity,
    shard_senders: &[mpsc::Sender<crate::scribe::shards::ShardCommand>],
    memory: &ScribeResources,
    cancelled: &AtomicBool,
    fences: Option<&crate::scribe::replay::ReplayFences>,
) -> Result<ScribeWalIoResult, ScribeError> {
    let mut restored = 0_usize;
    let lookup = |stream, shard| fences.map_or(Ok(None), |fences| fences.newest(stream, shard));
    let mut retirement_settlement = ReplayRetirementSettlement::new(path);
    crate::scribe::replay::replay_wal_directory_stream_accounted(
        path,
        Some(recovery_stream),
        Some(memory),
        Some(wal),
        Some(cancelled),
        fences.map(|_| &lookup as crate::scribe::wal::FenceLookup<'_>),
        |chunk| {
            if cancelled.load(Ordering::Acquire) {
                return Err(ScribeError::Internal {
                    detail: "WAL replay cancelled".to_owned(),
                });
            }
            let shard = chunk
                .states
                .values()
                .next()
                .map(|state| usize::from(state.shard_id))
                .ok_or_else(|| ScribeError::Internal {
                    detail: "replay chunk omitted reconstructed state".to_owned(),
                })?;
            if chunk
                .states
                .values()
                .any(|state| usize::from(state.shard_id) != shard)
            {
                return Err(ScribeError::Internal {
                    detail: "replay chunk crossed recorded shard lanes".to_owned(),
                });
            }
            let state_count = chunk.states.len();
            let (response, receiver) = tokio::sync::oneshot::channel();
            // A lane recorded under an earlier shard count maps onto the
            // running one; the owner retains the replayed segments by path.
            shard_senders[shard % shard_senders.len()]
                .blocking_send(crate::scribe::shards::ShardCommand::Replay {
                    chunk: Box::new(chunk),
                    response,
                })
                .map_err(|_| ScribeError::Internal {
                    detail: "replay owner dropped its command channel".to_owned(),
                })?;
            let outcome = receiver
                .blocking_recv()
                .map_err(|_| ScribeError::Internal {
                    detail: "replay owner dropped its completion response".to_owned(),
                })??;
            let recorded_shard = u8::try_from(shard).map_err(|_| ScribeError::Internal {
                detail: "replay chunk recorded shard exceeds the WAL header width".to_owned(),
            })?;
            for retirement in &outcome.retirements {
                retirement_settlement.settle(retirement, recorded_shard)?;
            }
            restored = restored.saturating_add(state_count);
            Ok(crate::scribe::replay::ReplayChunkSettlement {
                identity_memory: outcome.identity_memory,
            })
        },
    )?;
    Ok(ScribeWalIoResult::ReplayStreamCompleted {
        restored,
        retirement_high_water: retirement_settlement.high_water(),
    })
}

/// Settles one completed replay publication before accepting another response.
pub(super) struct ReplayRetirementSettlement<'a> {
    /// Root containing the recovered stream manifests.
    pub(super) wal_dir: &'a Path,
    /// Completed retirements currently awaiting durable settlement.
    pub(super) pending: usize,
    /// Maximum pending count observed during this replay operation.
    pub(super) high_water: usize,
}

impl<'a> ReplayRetirementSettlement<'a> {
    /// Creates an empty settlement owner for one WAL root.
    #[must_use]
    pub(super) const fn new(wal_dir: &'a Path) -> Self {
        Self {
            wal_dir,
            pending: 0,
            high_water: 0,
        }
    }

    /// Durably advances one replay watermark before releasing its generation references.
    ///
    /// The watermark lands in the manifest of `recorded_shard`, the lane whose
    /// WAL segments held the replayed records, so it never covers another
    /// lane's records. The replay reader pins its current segment
    /// independently, so releasing a completed generation cannot unlink a
    /// segment that still has unread records.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when manifest publication or WAL retirement fails.
    pub(super) fn settle(
        &mut self,
        retirement: &crate::scribe::shards::ReplayRetirement,
        recorded_shard: u8,
    ) -> Result<(), ScribeError> {
        self.pending = self.pending.saturating_add(1);
        self.high_water = self.high_water.max(self.pending);
        let manifest_path = crate::scribe::replay::shard_manifest_path(
            self.wal_dir,
            retirement.stream,
            recorded_shard,
        );
        let result = crate::scribe::manifest::advance(
            &manifest_path,
            retirement.stream,
            [(retirement.seal_key.clone(), retirement.sealed_lsn)],
        )
        .and_then(|()| retirement.wal.retire_segments(&retirement.segments));
        self.pending = self.pending.saturating_sub(1);
        result
    }

    /// Returns the maximum number of completed retirements retained simultaneously.
    #[must_use]
    pub(super) const fn high_water(&self) -> usize {
        self.high_water
    }
}
