//! Bounded immutable-generation persistence for Scribe.

#[cfg(any(test, feature = "test-support"))]
mod faults;
mod publication;
#[cfg(test)]
mod tests;
mod worker;

#[cfg(any(test, feature = "test-support"))]
pub use faults::PersistenceFaults;
pub(crate) use publication::VisibilityPublishGuard;
use publication::finish_visibility_publication;
pub use publication::{ScribePublicationOutcome, ScribePublicationReconciler, ScribeStageMover};
use worker::PersistenceWorker;
#[cfg(test)]
use worker::merge_lane_threads;

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arrow::datatypes::SchemaRef;
use num_traits::ToPrimitive;
use object_store::ObjectStore;
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, oneshot};
use vala_sql::{OperatorPool, ValaPostgres};

use crate::catalog::{TenantTableBinding, TenantTableKey};
use crate::contracts::ScribeError;
use crate::maintenance::StagingFilePublisher;
use crate::resources::ScribeResources;
#[cfg(any(test, feature = "test-support"))]
use crate::scribe::assembly::StagingBacklog;
use crate::scribe::execution_lanes::ScribePersistenceCpuPool;
use crate::scribe::memtable::{DurableEvidence, FrozenMemtable};
use crate::scribe::seal_key::SealKey;
#[cfg(any(test, feature = "test-support"))]
use crate::scribe::staging_runtime::PublishedClaimObservation;
use crate::scribe::staging_runtime::ScribeStagingRuntime;
use crate::scribe::wal::{ScribeAppendMeta, WalLsn, WalSegmentRef, WalWriter};
use crate::stream_identity::StreamIdentity;

/// Publishes the unlabeled persistence queue-depth gauge before workers accept jobs.
fn register_idle_persistence_queue() {
    metrics::gauge!("bifrost_scribe_persistence_queue_depth").set(0.0);
}

/// Names where one immutable generation's rows came from.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the shard lane does not fit the
/// staged member width.
fn staged_origin(
    generation: &ImmutableGeneration,
) -> Result<crate::scribe::member_stager::StagedMemberOrigin, ScribeError> {
    Ok(crate::scribe::member_stager::StagedMemberOrigin {
        node_id: generation.stream.node_id,
        writer_epoch: generation.stream.writer_epoch,
        shard: u16::try_from(generation.shard_id).map_err(|_| ScribeError::Internal {
            detail: "shard lane identity exceeds the staged member width".to_owned(),
        })?,
        generation: generation.generation_id.0,
        wal: crate::scribe::hot_stage::StagedLsnRange {
            min: generation.wal_lsn_min.as_u64(),
            max: generation.wal_lsn_max.as_u64(),
        },
    })
}

/// Closed `stage` label set of `bifrost_scribe_persist_stage_seconds`.
pub(crate) const PERSIST_STAGES: [&str; 9] = [
    "resolve_recipe",
    "stage_member",
    "encode",
    "sync_runs",
    "predecessor_wait",
    "register_member",
    "completion_send",
    "visibility_ack",
    "assemble_claim",
];

/// Sends one persistence completion to the owning shard's mailbox, recording
/// the `completion_send` stage, and returns whether the shard received it.
///
/// A completion the shard can no longer receive increments the
/// dropped-completion counter and warns, because that shard can no longer
/// retire the generation.
///
/// Only the completion waiter moves out of `job`; the caller keeps the rest of
/// the job, including its shard mailbox sender, alive across the visibility
/// acknowledgement that follows.
async fn send_persistence_completion(
    job: &mut PersistenceJob,
    completion: PersistenceCompletion,
    visibility_result_tx: oneshot::Sender<Result<(), String>>,
) -> bool {
    let generation_id = job.generation.generation_id.0;
    let send_started = std::time::Instant::now();
    let completion_delivered = job
        .completion_tx
        .send(crate::scribe::shards::ShardCommand::PersistenceComplete {
            completion: Box::new(completion),
            waiter: job.completion_waiter.take(),
            visibility_result: visibility_result_tx,
        })
        .await
        .is_ok();
    record_persist_stage("completion_send", send_started);
    if !completion_delivered {
        metrics::counter!("bifrost_scribe_persistence_completion_dropped_total").increment(1);
        tracing::warn!(
            generation_id,
            seal_key = %job.generation.seal_key,
            "persistence completion dropped: shard owner is gone"
        );
    }
    completion_delivered
}

/// Record the elapsed seconds for one persistence stage (D84).
///
/// The end-to-end `bifrost_scribe_persistence_publication_seconds` histogram
/// measures closed-to-published latency but cannot say which stage dominates.
/// `bifrost_scribe_persist_stage_seconds{stage}` splits it under the closed
/// [`PERSIST_STAGES`] set. A generation's staging job records, in order:
/// `resolve_recipe` (the `PostgreSQL` write-recipe read), `stage_member` (the
/// persistence CPU lane round trip, including its queue wait), whose
/// `encode` (sort and Parquet encode) and `sync_runs` (run and directory
/// fsyncs plus the decode preflight) run inside it, `predecessor_wait` (the
/// wait for the seal key's previous in-flight generation to publish its
/// staged record, see [`StagingOrder`]), `register_member` (the staged record
/// publication), then `completion_send` (the shard mailbox send) and `visibility_ack` (the wait
/// for the shard to apply the completion). `assemble_claim` times merging a
/// claim's members into publication output. Each is recorded only after its
/// stage completes successfully, so a stage that errors and returns early
/// contributes no sample. The label carries no tenant, table, or object-path
/// identity.
///
/// # Panics
///
/// Debug builds panic when `stage` is outside [`PERSIST_STAGES`], so a new
/// stage cannot reach the metric without joining the closed label set.
pub(crate) fn record_persist_stage(stage: &'static str, started: std::time::Instant) {
    debug_assert!(
        PERSIST_STAGES.contains(&stage),
        "unregistered persist stage {stage}"
    );
    metrics::histogram!("bifrost_scribe_persist_stage_seconds", "stage" => stage)
        .record(started.elapsed().as_secs_f64());
}

/// Counts one staged member's raw and Parquet-encoded bytes after a durable encode.
///
/// Increments `bifrost_scribe_persistence_raw_bytes_total` by the frozen
/// bucket's uncompressed Arrow bytes and
/// `bifrost_scribe_persistence_encoded_bytes_total` by the staged runs' encoded
/// bytes, so `rate(raw) / rate(encoded)` is the staging compression ratio.
fn record_staged_bytes(staged: &crate::scribe::member_stager::StagedRuns) {
    metrics::counter!("bifrost_scribe_persistence_raw_bytes_total").increment(staged.raw_bytes());
    metrics::counter!("bifrost_scribe_persistence_encoded_bytes_total")
        .increment(staged.staged_bytes());
}

/// Stable identity for one detached generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GenerationId(pub u64);

/// Immutable state transferred from a shard owner to persistence.
#[derive(Debug)]
pub struct ImmutableGeneration {
    /// Logical tenant/table owning the generation.
    pub table_key: TenantTableKey,
    /// Event-day partition represented by the generation.
    pub seal_key: SealKey,
    /// Local generation identity.
    pub generation_id: GenerationId,
    /// WAL stream identity used for file-list and manifest publication.
    pub stream: StreamIdentity,
    /// Pod-local shard lane that owns this generation.
    ///
    /// Used for approximate memory-accounting attribution. The originating
    /// shard is the lane that froze the writable bucket.
    pub shard_id: usize,
    /// Inclusive minimum WAL LSN.
    pub wal_lsn_min: WalLsn,
    /// Inclusive maximum WAL LSN.
    pub wal_lsn_max: WalLsn,
    /// WAL segments retained until publication and grace expiry.
    pub wal_segments: Vec<WalSegmentRef>,
    /// WAL handle retained for grace-ordered segment retirement.
    pub wal: crate::scribe::wal::WalHandle,
    /// Original Arrow batches, shared by tail and persistence readers.
    pub rows: Arc<[arrow::record_batch::RecordBatch]>,
    /// Arrow schema shared by the original append batches.
    pub schema: SchemaRef,
    /// WAL-derived append metadata paired with the batches.
    pub append_metas: Vec<ScribeAppendMeta>,
    /// Number of rows in the generation.
    pub row_count: usize,
    /// Estimated Arrow bytes retained by the generation.
    pub arrow_bytes: usize,
    /// Shared charge of the frozen generation whose buffers `rows` holds.
    ///
    /// Conversion from that generation clones this `Arc` instead of creating
    /// an owner, so retirement keeps the bytes charged while persistence or a
    /// staging snapshot still holds the rows.
    pub(crate) charge: Arc<crate::scribe::memory::RetainedArrowCharge>,
    /// Replay-only committed identity retained through publication.
    pub(crate) replay_identity: Mutex<Option<crate::scribe::memory::ReplayIdentityOwnership>>,
    /// Monotonic active-generation open time.
    pub opened_at: std::time::Instant,
    /// Monotonic detach time.
    pub closed_at: std::time::Instant,
}

impl ImmutableGeneration {
    /// Detach a frozen memtable snapshot into a persistence payload.
    ///
    /// The payload shares the frozen generation's Arrow buffers and its
    /// retained charge, so persistence counts as one more holder of the same
    /// root-backed bytes rather than an uncharged copy.
    #[must_use]
    pub fn from_frozen(
        frozen: &FrozenMemtable,
        table_key: TenantTableKey,
        stream: StreamIdentity,
        wal_segments: Vec<WalSegmentRef>,
        wal: crate::scribe::wal::WalHandle,
    ) -> Self {
        let wal_lsn_min = frozen
            .metas
            .iter()
            .map(|meta| meta.wal_lsn_min)
            .min()
            .unwrap_or(WalLsn::ZERO);
        let wal_lsn_max = frozen
            .metas
            .iter()
            .map(|meta| meta.wal_lsn_max)
            .max()
            .unwrap_or(WalLsn::ZERO);
        Self {
            table_key,
            seal_key: frozen.seal_key.clone(),
            generation_id: GenerationId(frozen.seal_id),
            stream,
            shard_id: frozen.shard_id,
            wal_lsn_min,
            wal_lsn_max,
            wal_segments,
            wal,
            rows: Arc::clone(&frozen.batches),
            schema: frozen.schema.clone(),
            append_metas: frozen.metas.clone(),
            row_count: frozen.row_count(),
            arrow_bytes: frozen.arrow_bytes,
            charge: Arc::clone(&frozen.charge),
            replay_identity: Mutex::new(None),
            opened_at: frozen.opened_at,
            closed_at: frozen.closed_at,
        }
    }

    /// Rebuilds the frozen generation staging encodes from this payload.
    ///
    /// The snapshot shares the payload's buffers and retained charge, so it
    /// keeps the generation's bytes charged for as long as staging holds it,
    /// even after every payload `Arc` has dropped.
    pub(crate) fn frozen_snapshot(&self) -> FrozenMemtable {
        FrozenMemtable {
            seal_id: self.generation_id.0,
            shard_id: self.shard_id,
            seal_key: self.seal_key.clone(),
            schema: self.schema.clone(),
            batches: Arc::clone(&self.rows),
            // Staging writes the rows; it never prunes them.
            statistics: Arc::default(),
            metas: self.append_metas.clone(),
            opened_at: self.opened_at,
            closed_at: self.closed_at,
            arrow_bytes: self.arrow_bytes,
            charge: Arc::clone(&self.charge),
        }
    }
}

/// Completion sent through the owning shard command queue.
#[derive(Debug)]
pub(crate) struct PersistenceCompletion {
    /// Generation identity reconciled by the owning shard.
    pub(crate) generation_id: GenerationId,
    /// What holds the generation's rows durably once persistence succeeded.
    ///
    /// Usually a staged member, which is what the owning shard retires
    /// against: the member's rows survive and are servable without the WAL
    /// behind them long before the claim that publishes them is due. A
    /// target-size generation is published directly instead.
    pub(crate) durable: Option<DurableEvidence>,
    /// WAL segments retained until shard retirement.
    pub(crate) wal_segments: Vec<WalSegmentRef>,
    /// Arrow bytes released after the generation becomes retireable.
    pub(crate) arrow_bytes: usize,
    /// Replay identity returned after the persistence attempt settles.
    pub(crate) replay_identity: Option<crate::scribe::memory::ReplayIdentityOwnership>,
    /// Persistence detail when one durable stage failed.
    pub(crate) error: Option<String>,
}

/// One immutable generation submitted to the bounded persistence queue.
#[derive(Debug)]
pub(crate) struct PersistenceJob {
    /// Immutable generation sent to a persistence worker.
    pub(crate) generation: Arc<ImmutableGeneration>,
    /// Tenant/table binding used for object and SQL publication.
    pub(crate) binding: TenantTableBinding,
    /// Owning shard mailbox for completion reconciliation.
    pub(crate) completion_tx: mpsc::Sender<crate::scribe::shards::ShardCommand>,
    /// Optional caller waiter for explicit post-commit completion.
    pub(crate) completion_waiter: Option<oneshot::Sender<Result<(), String>>>,
    /// Position of this generation in its seal key's pipelined staging order.
    pub(crate) order: StagingOrder,
}

/// Orders one seal key's concurrently staged generations at their staged record.
///
/// A shard lane submits several generations of one seal key at once so their
/// encodes and fsyncs overlap. Their staged records still land in generation
/// order: a staged record's WAL range becomes a replay watermark covering
/// every LSN at or below it (see [`crate::scribe::manifest`]), so a later
/// generation registering first would let crash replay skip the acknowledged
/// rows of an earlier one still staging.
///
/// The submitting shard creates one link per submission. The worker awaits
/// `predecessor` before publishing its staged record and fires `successor`
/// after its staged record is published. A failed generation drops `successor` unfired,
/// which fails every later in-flight generation of the key; the shard
/// resubmits them in order. Jobs leave the persistence queue in submission
/// order and a link only points at an earlier submission, so a worker waits
/// only on a job another worker already holds and the chain cannot deadlock.
#[derive(Debug, Default)]
pub(crate) struct StagingOrder {
    /// Fires when the previous in-flight generation of the key has published
    /// its staged record; `None` when no earlier generation of the key is in
    /// flight.
    pub(crate) predecessor: Option<oneshot::Receiver<()>>,
    /// Fired after this generation's staged record; dropped on failure.
    pub(crate) successor: Option<oneshot::Sender<()>>,
}

/// Server-provisioned persistence dependencies.
pub struct ScribePersistenceConfig {
    /// Tenant-scoped Vala Postgres pool owner.
    pub postgres: Arc<ValaPostgres>,
    /// Operator capability used for membership-fenced durable publication.
    pub operator_pool: Option<OperatorPool>,
    /// Maximum queued immutable generations.
    pub queue_items: usize,
    /// Number of asynchronous persistence workers.
    pub workers: usize,
    /// Concrete test-tier fault points; production uses the default no-fault value.
    #[cfg(any(test, feature = "test-support"))]
    pub faults: PersistenceFaults,
}

impl std::fmt::Debug for ScribePersistenceConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScribePersistenceConfig")
            .field("queue_items", &self.queue_items)
            .field("workers", &self.workers)
            .finish_non_exhaustive()
    }
}

impl ScribePersistenceConfig {
    /// Construct bounded persistence configuration.
    #[must_use]
    pub fn new(postgres: Arc<ValaPostgres>, queue_items: usize, workers: usize) -> Self {
        Self {
            postgres,
            operator_pool: None,
            queue_items: queue_items.max(1),
            workers: workers.max(1),
            #[cfg(any(test, feature = "test-support"))]
            faults: PersistenceFaults::default(),
        }
    }

    /// Installs the audited operator capability required by production publication.
    #[must_use]
    pub fn with_operator_pool(mut self, operator_pool: OperatorPool) -> Self {
        self.operator_pool = Some(operator_pool);
        self
    }

    /// Install concrete test-tier fault points for this persistence runtime.
    #[must_use]
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_test_faults(mut self, faults: PersistenceFaults) -> Self {
        self.faults = faults;
        self
    }
}

/// Shared dependencies every persistence worker needs to publish a claim.
///
/// Built once when the persistence runtime starts and handed to each worker,
/// so workers share one object store, WAL writer, CPU lane, fenced actor stream, memory budget, and hot-source registry rather
/// than constructing their own.
pub(crate) struct PersistenceRuntimeContext {
    /// Bifrost object store shared by persistence workers.
    pub(crate) operator: Arc<dyn ObjectStore>,
    /// WAL writer used for manifest location and recovery identity.
    pub(crate) wal: Arc<WalWriter>,
    /// Bounded CPU lane used to encode immutable generations.
    pub(crate) persistence_cpu: ScribePersistenceCpuPool,
    /// Replacement actor stream whose current membership fence authorizes publication.
    pub(crate) actor_stream: StreamIdentity,
    /// Scribe child budget used for per-job workspace reservations.
    pub(crate) memory: ScribeResources,
    /// Optional local wake-up publisher used after confirmed file-list commits.
    pub(crate) staging_file_publisher: Option<StagingFilePublisher>,
    /// Validated geometry fixing the hot-object target and member dwell.
    pub(crate) geometry: crate::scribe::geometry::ScribeGeometry,
    /// Pod-wide registry the staging runtime moves generation authority in.
    pub(crate) hot_sources: Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>,
    /// Catalog holding the retained revisions staged members are written
    /// under; absent only where every table stays at its initial revision.
    pub(crate) catalog: Option<Arc<crate::catalog::BifrostCatalog>>,
    /// The Scribe's advisory Variant layouts its staging runtime refreshes.
    pub(crate) variant_layouts: Arc<crate::scribe::layout_cache::VariantLayoutCache>,
    /// Deterministic fault points used only by test-tier persistence paths.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) faults: PersistenceFaults,
}

/// Bounded persistence queue and worker set.
#[derive(Clone)]
pub struct PersistenceRuntime {
    sender: Arc<Mutex<Option<mpsc::Sender<Box<PersistenceJob>>>>>,
    queued: Arc<AtomicUsize>,
    queued_bytes: Arc<AtomicUsize>,
    drained: Arc<Notify>,
    /// Retained worker handles aborted when the process deadline ends graceful persistence.
    tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// Lock-independent abort handles for every spawned persistence worker.
    abort_handles: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
    /// Operator-backed owner for caller-commit ambiguity reconciliation.
    reconciler: Option<ScribePublicationReconciler>,
    /// WAL-root stage owner used for pre-readiness publication recovery.
    recovery_wal: Option<Arc<WalWriter>>,
    /// Durable object store used for pre-readiness upload convergence.
    recovery_operator: Option<Arc<dyn ObjectStore>>,
    /// Root owner charged before allocating recovery transfer buffers.
    recovery_memory: Option<ScribeResources>,
    /// The shared worker retained so drain can publish residue after the queue empties.
    ///
    /// `None` only for the workerless test constructors, which have no staged
    /// members to settle.
    worker: Option<Arc<PersistenceWorker>>,
}

/// Reason a non-blocking persistence submission retained ownership of its job.
#[derive(Debug)]
pub(crate) enum PersistenceSubmitError {
    /// The bounded queue is temporarily full and worker progress can make room.
    Full(Box<PersistenceJob>),
    /// The persistence runtime no longer accepts jobs.
    Closed(Box<PersistenceJob>),
}

impl std::fmt::Debug for PersistenceRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PersistenceRuntime")
            .field("queued", &self.queued.load(Ordering::Acquire))
            .field("queued_bytes", &self.queued_bytes.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl PersistenceRuntime {
    /// Build a persistence runtime with empty queues and no workers for tests.
    ///
    /// Mirrors the finalizer-only `tests::test_runtime` but is reachable from
    /// sibling scribe modules, so a seal-path test can construct a shard owner
    /// with `persistence: Some(..)` — required to exercise the binding-resolve
    /// and WAL retention prep steps — without a Postgres or object-store
    /// dependency. The receiver is dropped immediately, so `try_submit` finds a
    /// closed queue and `submit_front` leaves the generation queued under the
    /// existing full-queue retry semantics, which is exactly the state-B
    /// condition these tests assert.
    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        let (sender, _receiver) = mpsc::channel(1);
        Self {
            sender: Arc::new(Mutex::new(Some(sender))),
            queued: Arc::new(AtomicUsize::new(0)),
            queued_bytes: Arc::new(AtomicUsize::new(0)),
            drained: Arc::new(Notify::new()),
            tasks: Arc::new(Mutex::new(Vec::new())),
            abort_handles: Arc::new(Mutex::new(Vec::new())),
            reconciler: None,
            recovery_wal: None,
            recovery_operator: None,
            recovery_memory: None,
            worker: None,
        }
    }

    /// Builds a workerless queue of `capacity` slots so shard tests can
    /// observe submissions and force backpressure.
    #[cfg(test)]
    pub(crate) fn bounded_for_test(capacity: usize) -> (Self, mpsc::Receiver<Box<PersistenceJob>>) {
        let (sender, receiver) = mpsc::channel(capacity);
        let runtime = Self {
            sender: Arc::new(Mutex::new(Some(sender))),
            queued: Arc::new(AtomicUsize::new(0)),
            queued_bytes: Arc::new(AtomicUsize::new(0)),
            drained: Arc::new(Notify::new()),
            tasks: Arc::new(Mutex::new(Vec::new())),
            abort_handles: Arc::new(Mutex::new(Vec::new())),
            reconciler: None,
            recovery_wal: None,
            recovery_operator: None,
            recovery_memory: None,
            worker: None,
        };
        (runtime, receiver)
    }

    /// Accounts one workerless test job as completed and wakes capacity waiters.
    #[cfg(test)]
    pub(crate) fn complete_for_test(&self, arrow_bytes: usize) {
        self.queued.fetch_sub(1, Ordering::AcqRel);
        self.queued_bytes.fetch_sub(arrow_bytes, Ordering::AcqRel);
        self.drained.notify_waiters();
    }

    /// Builds the pod's staged-member lifecycle owner, when it can exist.
    ///
    /// Returns `None` when this pod was provisioned without a durable staging
    /// volume or without the operator capability the fenced publication
    /// transaction requires. Both are startup provisioning facts, not runtime
    /// conditions, so refusing here keeps a worker from discovering halfway
    /// through a generation that it cannot make its rows durable.
    ///
    /// The claim budget is the worker count because a worker drives at most one
    /// claim at a time: a budget above that would hand out claims nothing is
    /// free to merge, and a budget below it would idle a worker that has work.
    fn build_staging(
        context: &PersistenceRuntimeContext,
        operator_pool: Option<&OperatorPool>,
        workers: usize,
    ) -> Option<Arc<ScribeStagingRuntime>> {
        let stage_root = context.memory.stage_root()?.to_path_buf();
        let operator_pool = operator_pool?.clone();
        let config = crate::scribe::assembly::StagingAssemblerConfig::new(
            context.geometry.staging_target_file_size_bytes(),
            context.geometry.generation_max_age(),
            workers.max(1),
        )
        .ok()?;
        let stage = Arc::new(
            crate::scribe::hot_stage::ScribeHotStage::new(stage_root)
                .with_wal_root(context.wal.base_dir().to_path_buf()),
        );
        let publisher = crate::scribe::claim_publication::ClaimPublisher::new(
            Arc::clone(&stage),
            ScribeStageMover::new(context.wal.base_dir(), Arc::clone(&context.operator)),
            ScribePublicationReconciler::new(
                operator_pool,
                context.actor_stream,
                #[cfg(any(test, feature = "test-support"))]
                context.faults.clone(),
            ),
        );
        Some(Arc::new(
            ScribeStagingRuntime::new(stage, publisher, config)
                .with_hot_sources(Arc::clone(&context.hot_sources))
                .with_catalog(context.catalog.clone())
                .with_variant_layouts(Arc::clone(&context.variant_layouts)),
        ))
    }

    /// Spawns one bounded persistence queue consumer.
    fn spawn_persistence_worker(
        runtime: &Handle,
        receiver: Arc<tokio::sync::Mutex<mpsc::Receiver<Box<PersistenceJob>>>>,
        worker: Arc<PersistenceWorker>,
        state: Arc<Self>,
    ) -> tokio::task::JoinHandle<()> {
        runtime.spawn(async move {
            loop {
                let job = receiver.lock().await.recv().await;
                let Some(job) = job else { break };
                let queued_bytes = job.generation.arrow_bytes;
                worker.process_job(*job).await;
                state.queued.fetch_sub(1, Ordering::AcqRel);
                state.queued_bytes.fetch_sub(queued_bytes, Ordering::AcqRel);
                metrics::gauge!("bifrost_scribe_persistence_queue_depth").set(
                    state
                        .queued
                        .load(Ordering::Acquire)
                        .to_f64()
                        .unwrap_or(f64::MAX),
                );
                state.drained.notify_waiters();
            }
        })
    }

    /// Start bounded persistence workers on the Scribe coordination runtime.
    #[must_use]
    pub(crate) fn start(
        config: ScribePersistenceConfig,
        context: PersistenceRuntimeContext,
        runtime: &Handle,
    ) -> Arc<Self> {
        let (sender, receiver) = mpsc::channel::<Box<PersistenceJob>>(config.queue_items);
        register_idle_persistence_queue();
        let reconciler = config.operator_pool.as_ref().map(|pool| {
            ScribePublicationReconciler::new(
                pool.clone(),
                context.actor_stream,
                #[cfg(any(test, feature = "test-support"))]
                config.faults.clone(),
            )
        });
        let recovery_wal = Arc::clone(&context.wal);
        let recovery_operator = Arc::clone(&context.operator);
        let recovery_memory = context.memory.clone();
        let failures = Arc::new(Mutex::new(Vec::new()));
        let receiver = Arc::new(tokio::sync::Mutex::new(receiver));
        let staging = Self::build_staging(&context, config.operator_pool.as_ref(), config.workers);
        let worker = Arc::new(PersistenceWorker::new(
            config.operator_pool,
            Arc::clone(&failures),
            context,
            (staging, config.workers),
        ));
        let runtime_state = Arc::new(Self {
            sender: Arc::new(Mutex::new(Some(sender))),
            queued: Arc::new(AtomicUsize::new(0)),
            queued_bytes: Arc::new(AtomicUsize::new(0)),
            drained: Arc::new(Notify::new()),
            tasks: Arc::new(Mutex::new(Vec::new())),
            abort_handles: Arc::new(Mutex::new(Vec::new())),
            reconciler,
            recovery_wal: Some(recovery_wal),
            recovery_operator: Some(recovery_operator),
            recovery_memory: Some(recovery_memory),
            worker: Some(Arc::clone(&worker)),
        });
        let mut tasks = Vec::with_capacity(config.workers);
        for _ in 0..config.workers {
            let receiver = Arc::clone(&receiver);
            let worker = Arc::clone(&worker);
            let state = Arc::clone(&runtime_state);
            let task = Self::spawn_persistence_worker(runtime, receiver, worker, state);
            let abort_handle = task.abort_handle();
            match runtime_state.abort_handles.lock() {
                Ok(mut handles) => handles.push(abort_handle),
                Err(poisoned) => {
                    tracing::error!(
                        "Scribe persistence abort-handle registry poisoned during startup"
                    );
                    poisoned.into_inner().push(abort_handle);
                }
            }
            tasks.push(task);
        }
        match runtime_state.tasks.lock() {
            Ok(mut retained) => *retained = tasks,
            Err(poisoned) => {
                tracing::error!("Scribe persistence join registry poisoned during startup");
                *poisoned.into_inner() = tasks;
            }
        }
        runtime_state
    }

    /// Try to enqueue a job without waiting in the shard owner.
    pub(crate) fn try_submit(&self, job: PersistenceJob) -> Result<(), PersistenceSubmitError> {
        let sender = match self.sender.lock() {
            Ok(sender) => sender.clone(),
            Err(_) => return Err(PersistenceSubmitError::Closed(Box::new(job))),
        };
        let Some(sender) = sender else {
            return Err(PersistenceSubmitError::Closed(Box::new(job)));
        };
        let queued_bytes = job.generation.arrow_bytes;
        self.queued.fetch_add(1, Ordering::AcqRel);
        self.queued_bytes.fetch_add(queued_bytes, Ordering::AcqRel);
        match sender.try_send(Box::new(job)) {
            Ok(()) => {
                metrics::gauge!("bifrost_scribe_persistence_queue_depth").set(
                    self.queued
                        .load(Ordering::Acquire)
                        .to_f64()
                        .unwrap_or(f64::MAX),
                );
                Ok(())
            }
            Err(error) => {
                self.queued.fetch_sub(1, Ordering::AcqRel);
                self.queued_bytes.fetch_sub(queued_bytes, Ordering::AcqRel);
                metrics::counter!("bifrost_scribe_persistence_queue_rejections_total").increment(1);
                super::record_scribe_rejection("queue");
                Err(match error {
                    mpsc::error::TrySendError::Full(job) => PersistenceSubmitError::Full(job),
                    mpsc::error::TrySendError::Closed(job) => PersistenceSubmitError::Closed(job),
                })
            }
        }
    }

    /// Waits until a persistence worker completes queued work or the runtime closes.
    ///
    /// Registering the notification before inspecting queue state prevents a
    /// completion between those operations from stranding a replay retry.
    /// Cancellation drops only this waiter; queued jobs and worker ownership
    /// remain in the runtime.
    ///
    /// # Errors
    ///
    /// Returns an internal Scribe error when the persistence queue is closed.
    pub(crate) async fn wait_for_submission_progress(&self) -> Result<(), ScribeError> {
        let notified = self.drained.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let queue_open = self
            .sender
            .lock()
            .map_err(|_| ScribeError::Internal {
                detail: "Scribe persistence sender lock poisoned".to_owned(),
            })?
            .as_ref()
            .is_some_and(|sender| !sender.is_closed());
        if !queue_open {
            return Err(ScribeError::Internal {
                detail: "Scribe persistence queue closed during replay".to_owned(),
            });
        }
        if self.queued.load(Ordering::Acquire) != 0 {
            notified.await;
        }
        let queue_open = self
            .sender
            .lock()
            .map_err(|_| ScribeError::Internal {
                detail: "Scribe persistence sender lock poisoned".to_owned(),
            })?
            .as_ref()
            .is_some_and(|sender| !sender.is_closed());
        if !queue_open {
            return Err(ScribeError::Internal {
                detail: "Scribe persistence queue closed during replay".to_owned(),
            });
        }
        Ok(())
    }

    /// Stops accepting persistence jobs without awaiting worker progress.
    ///
    /// Already accepted jobs remain owned by retained worker handles until
    /// graceful drain completes or [`Self::abort_retained`] cancels them. All
    /// capacity waiters are awakened so they observe the closed queue.
    pub(crate) fn close(&self) {
        if let Ok(mut sender) = self.sender.lock() {
            sender.take();
        }
        self.drained.notify_waiters();
    }

    /// The pod's staging runtime, or `None` when this runtime has no worker
    /// or was provisioned without staging.
    pub(crate) fn staging_runtime(&self) -> Option<Arc<ScribeStagingRuntime>> {
        self.worker
            .as_ref()
            .and_then(|worker| worker.staging.clone())
    }

    /// Waits for queued persistence jobs after [`Self::close`] has run.
    ///
    /// Dropping this future leaves worker ownership in the runtime so the
    /// caller can still invoke [`Self::abort_retained`] at its deadline.
    pub(crate) async fn drain(&self) {
        loop {
            let notified = self.drained.notified();
            if self.queued.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Settles every staged member that no future arrival will complete.
    ///
    /// Call this after [`Self::drain`], when every accepted generation is
    /// already durable on the staging volume: the sweep publishes the ready
    /// members that target and dwell would otherwise keep waiting for. A pod
    /// without staged members, or one provisioned without staging at all,
    /// publishes nothing and reports zero.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a residue claim cannot be taken, merged, or
    /// published. Members that did not publish stay durable and staged, and the
    /// WAL stays authoritative for their rows.
    ///
    /// # Cancellation
    ///
    /// Dropping this future stops the sweep between claims. Published claims
    /// stay published and the rest stay staged for the next sweep or restart.
    pub(crate) async fn publish_residue(
        &self,
        cause: crate::scribe::assembly::ClaimCause,
    ) -> Result<usize, ScribeError> {
        let Some(worker) = &self.worker else {
            return Ok(0);
        };
        if worker.staging.is_none() {
            return Ok(0);
        }
        worker.publish_residue(cause).await
    }

    /// Publishes every staged claim that target or dwell has made due.
    ///
    /// This is the only path that publishes target and dwell claims. The
    /// server's lifecycle scanner calls it on its tick, so target publication
    /// waits at most one tick and dwell is a wall-clock bound that holds
    /// without new data. A pod without a persistence worker or a
    /// staging volume publishes nothing and reports zero.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a due claim cannot be gathered, admitted,
    /// merged, or published. The claim stays outstanding and its members stay
    /// durable, so a later tick or startup recovery retries it.
    ///
    /// # Cancellation
    ///
    /// Dropping this future stops between claims or leaves one claim in
    /// flight; its uploaded objects and publication manifest converge on retry
    /// and its rows stay authoritative in the WAL.
    pub(crate) async fn publish_due(&self) -> Result<usize, ScribeError> {
        let Some(worker) = &self.worker else {
            return Ok(0);
        };
        if worker.staging.is_none() {
            return Ok(0);
        }
        worker.publish_due_claims().await
    }

    /// Publishes only the staged residue belonging to one physical partition.
    ///
    /// Returns zero when the pod has no persistence worker or no staging
    /// volume, which is the same condition under which it can publish nothing
    /// at all.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the selected key's residue claim or its
    /// fenced publication is refused; the key stays staged and its WAL stays
    /// authoritative.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn publish_partition_for_test(
        &self,
        partition: crate::catalog::layout::TimePartition,
    ) -> Result<usize, ScribeError> {
        let Some(worker) = &self.worker else {
            return Ok(0);
        };
        if worker.staging.is_none() {
            return Ok(0);
        }
        worker.publish_partition_residue(partition).await
    }

    /// Returns every claim this pod's staging runtime has published.
    ///
    /// Empty when the pod has no persistence worker or no staging volume, which
    /// is the same condition under which it can publish nothing at all.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn published_claims_for_test(&self) -> Vec<PublishedClaimObservation> {
        self.worker
            .as_ref()
            .and_then(|worker| worker.staging.as_ref())
            .map(|staging| staging.published_claims_for_test())
            .unwrap_or_default()
    }

    /// Returns this pod's staged backlog read from the staging owner, for one
    /// logical table or, when `table_name` is `None`, for the whole pod.
    ///
    /// Default when the pod has no persistence worker or no staging volume.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the staging assembler lock is
    /// poisoned.
    #[cfg(any(test, feature = "test-support"))]
    pub fn staging_backlog_for_test(
        &self,
        table_name: Option<&str>,
    ) -> Result<StagingBacklog, ScribeError> {
        self.worker
            .as_ref()
            .and_then(|worker| worker.staging.as_ref())
            .map_or(Ok(StagingBacklog::default()), |staging| {
                staging.backlog(table_name)
            })
    }

    /// Aborts every retained persistence worker without touching the async join registry.
    ///
    /// The abort-handle registry is drained before cancellation so repeated
    /// finalizer calls are idempotent and cannot double-count a worker.
    /// Closing submissions first releases every capacity waiter even when an
    /// aborted worker cannot decrement the retained queue counters.
    /// Poisoned registry state is recovered because shutdown must remain
    /// fail-closed after a panic in an unrelated join-registry owner.
    pub(crate) fn abort_retained(&self) -> usize {
        self.close();
        let handles = match self.abort_handles.lock() {
            Ok(mut handles) => std::mem::take(&mut *handles),
            Err(poisoned) => {
                tracing::error!("Scribe persistence abort-handle registry is poisoned");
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
        metrics::counter!("bifrost_scribe_persistence_worker_abort_total")
            .increment(aborted as u64);
        aborted
    }

    /// Drops retained join handles when the synchronous registry is available.
    ///
    /// This bookkeeping never controls cancellation; a contended join registry
    /// is left for its current owner while [`Self::abort_retained`] remains
    /// lock-independent.
    pub(crate) fn clear_retained_join_handles(&self) {
        match self.tasks.try_lock() {
            Ok(mut tasks) => tasks.clear(),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                tracing::error!("Scribe persistence join registry is poisoned");
                poisoned.into_inner().clear();
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                tracing::debug!("Scribe persistence join registry remained contended");
            }
        }
    }

    /// Current queued/in-flight persistence jobs.
    #[must_use]
    pub fn queue_depth(&self) -> usize {
        self.queued.load(Ordering::Acquire)
    }

    /// Current Arrow bytes retained by queued or executing persistence jobs.
    #[must_use]
    pub fn queue_bytes(&self) -> usize {
        self.queued_bytes.load(Ordering::Acquire)
    }

    /// Rebuilds the staged ready and claim indexes from the durable volume.
    ///
    /// Runs before admission opens, so the members that survived the previous
    /// process are owned again before any new one is staged over them. A pod
    /// without staging restores nothing and reports zero. It runs after
    /// [`Self::recover_staged_publications`], whose `reconciled` publications
    /// settle the direct claims they belong to.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the pod has staging but no
    /// control pool to re-resolve write recipes with, and propagates the
    /// staged namespace's fail-closed recovery refusals unchanged. Startup
    /// stops rather than opening admission over evidence it cannot vouch for.
    pub(crate) async fn restore_staging(
        &self,
        reconciled: &HashSet<String>,
    ) -> Result<usize, ScribeError> {
        let Some(worker) = &self.worker else {
            return Ok(0);
        };
        let Some(staging) = &worker.staging else {
            return Ok(0);
        };
        let pool = worker
            .operator_pool
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "Scribe staged recovery has no control pool for write recipes".to_owned(),
            })?;
        staging.restore(pool, reconciled).await
    }

    /// Reconciles durable staged publications before WAL replay opens readiness
    /// and returns the identity of every publication it committed.
    ///
    /// # Errors
    ///
    /// Returns an internal error when runtime recovery dependencies are absent
    /// or any manifest/upload/fenced publication/cleanup step fails closed.
    pub(crate) async fn recover_staged_publications(&self) -> Result<HashSet<String>, ScribeError> {
        let wal = self
            .recovery_wal
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "Scribe staged recovery has no WAL owner".to_owned(),
            })?;
        let operator = self
            .recovery_operator
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "Scribe staged recovery has no object store".to_owned(),
            })?;
        let reconciler = self
            .reconciler
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "Scribe staged recovery has no fenced reconciler".to_owned(),
            })?;
        let memory = self
            .recovery_memory
            .as_ref()
            .ok_or_else(|| ScribeError::Internal {
                detail: "Scribe staged recovery has no root memory owner".to_owned(),
            })?;
        ScribeStageMover::new(wal.base_dir(), Arc::clone(operator))
            .recover_publications(reconciler, memory)
            .await
    }

    /// Raises the hot-source registry's reported publication revisions to
    /// every one this node committed in an earlier process.
    ///
    /// Runs before WAL replay opens readiness, so no capture that omits a
    /// restored `Published` generation reports a revision older than the
    /// commit that published it.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the revisions cannot be read.
    pub(crate) async fn restore_publication_revisions(&self) -> Result<(), ScribeError> {
        let Some(staging) = self
            .worker
            .as_ref()
            .and_then(|worker| worker.staging.as_ref())
        else {
            return Ok(());
        };
        staging.restore_publication_revisions().await
    }

    /// Resumes every durable claimed or publishing claim before readiness.
    ///
    /// Publication-manifest recovery runs first, so this driver either replays
    /// the exact already-committed file-list set or continues the same claim
    /// from its staged members, through the same resume the live tick uses
    /// (see [`PersistenceWorker::resume_claim`]). It never derives a
    /// replacement claim identity.
    ///
    /// # Errors
    ///
    /// Returns the first production publication failure. The durable claim and
    /// its staged members remain retained for the next startup attempt.
    pub(crate) async fn resume_staging_claims(&self) -> Result<usize, ScribeError> {
        let Some(worker) = &self.worker else {
            return Ok(0);
        };
        let Some(staging) = &worker.staging else {
            return Ok(0);
        };
        let mut resumed = 0_usize;
        for claim in staging.retryable_claims()? {
            worker.resume_claim(staging, &claim).await?;
            resumed = resumed
                .checked_add(1)
                .ok_or_else(|| ScribeError::Internal {
                    detail: "resumed Scribe claim count overflow".to_owned(),
                })?;
        }
        Ok(resumed)
    }
}
