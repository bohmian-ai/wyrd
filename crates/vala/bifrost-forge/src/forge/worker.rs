//! Bounded claim-driven execution for durable Forge tasks.
//!
//! The same owner runs in the embedded `all` topology and in dedicated worker
//! processes. A `PostgreSQL` task claim assigns compute and, because a table
//! admits one active task, is also that table's only publication fence;
//! [`ForgeLease`] carries the claim through the attempt.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
#[cfg(feature = "test-support")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::metrics::ForgeActiveTask;
use chrono::{DateTime, Utc};
use iceberg::spec::TableMetadata;
use iceberg::table::Table;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_sql::queries::forge_tasks::{ForgeClaimLimits, ForgeTasks};
use vala_sql::queries::oracle_reader_authority::{
    BifrostTableMaintenanceAuthority, CutTableRef, ExclusiveTableAuthority,
};
use vala_sql::row_types::forge_operations::ForgeOperationFamily;
use vala_sql::row_types::forge_operations::{ForgeClaimTable, ForgeExpirationAuthority};
use vala_sql::row_types::forge_tasks::{
    ExpiredCleanupCandidateRequest, ExpiredCleanupOutcome, ExpiredCleanupPayload,
    FORGE_TASK_PAYLOAD_VERSION, ForgeClaimStrategy, ForgeCleanupCandidate, ForgePreparedTaskClaim,
    ForgeTask, ForgeTaskClaim, ForgeTaskEvidence, ForgeTaskRowEvidence, ForgeTaskState,
    ForgeTaskStrategy, ForgeTaskTableIdentity, ForgeTaskTransition, MAINTENANCE_STRATEGIES,
    NewForgeTask, SnapshotWatermark, TaskProgressEffect,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{
    AuditDetail, ForgeIcebergRewritePhase, ForgeScribePromotionPhase, StoragePath,
};

use super::compact::ForgeGroupKey;
use super::error::{ForgeError, ForgeFailureClass};
use super::expire::{ExpiryTaskAuthority, ExpiryTerminal};
use super::identity::task_table_binding;
use super::leader::{ForgeCompactionDispatch, ForgeCompactionOutcome};
use super::lease::ForgeLease;
use super::metrics::{ForgeTaskResult, ForgeTelemetry};
use super::orphan_gc::{ExpiredCleanupExemption, GcEligibility, ObjectEvidence};
use super::path::catalog_path_to_object_key;
use super::scribe_promotion::{
    ForgePromotionCommit, ForgePromotionSettlement, PromotionPlanStatus, ScribePromotionPlan,
};
use super::{Forge, ForgeRoleReadiness};
use bifrost_storage::catalog::TenantTableBinding;
use bifrost_storage::catalog::compaction::ForgeCompactionType;
use bifrost_storage::catalog::layout::forge_data_root;

/// Parameter discriminator every durable small-file rewrite task carries.
///
/// The scheduler writes it and pre-effect validation requires it, so a durable
/// row whose parameters describe a different workflow cannot be executed as a
/// rewrite even if its strategy column says otherwise.
pub(super) const LIVE_REWRITE_PARAMETER_KIND: &str = "live_rewrite";

/// `RisingWave`'s compactor pull period.
pub const DEFAULT_PULL_INTERVAL: Duration = Duration::from_secs(5);

/// Everything one rewrite publication holds constant across its attempts.
///
/// The derivation, the commit, and the three audit transitions all read the
/// same identity, group, partition, policy, and deadline. Owning them here is
/// what keeps a retried attempt provably bound to the same operation as the
/// first one: nothing in the retry loop can recompute a deadline, re-derive a
/// partition, or open a second operation identity.
struct RewritePublication<'publication> {
    /// Durable task this publication is settling.
    claim: &'publication ForgeTaskClaim,
    /// Tenant-qualified table the publication commits against.
    binding: &'publication TenantTableBinding,
    /// Attempt-scoped identity every published snapshot and audit row carries.
    identity: super::publication::RewriteCommitIdentity,
    /// Audit group and time partition the transitions are recorded under.
    key: ForgeGroupKey,
    /// Partition spec the base table declared when the attempt started.
    partition_spec_id: i32,
    /// Target file size the table's own property declared.
    target_file_size_bytes: u64,
    /// Schema identity the plan was authorized against.
    planned_schema_id: i32,
    /// One commit budget, captured before the first attempt and never renewed.
    deadline: super::publication::RewritePublicationDeadline,
}

impl RewritePublication<'_> {
    /// Builds the durable audit detail for one transition of this publication.
    ///
    /// Every field but the phase and the committed snapshot is fixed by the
    /// publication, so a Prepared row and the terminal row that settles it
    /// describe the same operation over the same objects — which is exactly
    /// what recovery compares them for.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when a catalog file path in the
    /// request is not a representable storage path.
    fn audit(
        &self,
        phase: ForgeIcebergRewritePhase,
        committed_snapshot_id: Option<i64>,
        request: &super::publication::RewriteCommitRequest,
    ) -> Result<AuditDetail, ForgeError> {
        Ok(AuditDetail::ForgeIcebergRewrite {
            operation_id: self.identity.operation_id,
            phase,
            group: self.identity.group.clone(),
            base_snapshot_id: request.base_snapshot_id,
            committed_snapshot_id,
            partition_spec_id: self.partition_spec_id,
            time_partition: self.key.partition.to_wire(),
            target_file_size_bytes: self.target_file_size_bytes,
            input_paths: ForgeWorker::rewrite_audit_paths(
                request
                    .removed_data_files
                    .iter()
                    .chain(&request.removed_delete_files),
            )?,
            output_paths: ForgeWorker::rewrite_audit_paths(request.added_data_files.iter())?,
        })
    }
}

/// Renders the durable operation name for one live-rewrite audit transition.
///
/// The family prefix and the phase suffix are the two halves the durable
/// `vala.forge_operation_state` row is keyed by, so composing them here keeps
/// every rewrite transition on one spelling.
fn rewrite_operation(phase: ForgeIcebergRewritePhase) -> String {
    format!(
        "{}.{}",
        ForgeOperationFamily::IcebergRewrite.operation_prefix(),
        match phase {
            ForgeIcebergRewritePhase::Prepared => "prepared",
            ForgeIcebergRewritePhase::Committed => "committed",
            ForgeIcebergRewritePhase::Recovered => "recovered",
            ForgeIcebergRewritePhase::Reset => "reset",
        }
    )
}

/// Maximum number of attempt-consuming failures before audited terminalization.
///
/// Promotion also bounds its operation-generation walk by it: each reset
/// generation ends one attempt, so a task never resets more generations than
/// it can attempt.
pub(super) const ATTEMPT_BOUND: u32 = 5;

/// Returns whether the next classified failure must terminalize at the worker boundary.
#[must_use]
pub(super) const fn failure_is_terminal(class: ForgeFailureClass, completed_attempts: u32) -> bool {
    matches!(
        class,
        ForgeFailureClass::DataRefusal
            | ForgeFailureClass::CapacityRefused
            | ForgeFailureClass::InternalInvariant
    ) || completed_attempts.saturating_add(1) >= ATTEMPT_BOUND
}

/// Exact external effect returned by strategy dispatch.
/// Borrowed authority and exact payload for one dispatched task attempt.
///
/// The attempt's publication fence and cancellation token both belong to the
/// worker's fenced execution, so dispatch borrows them together instead of
/// threading each through the strategy match.
struct ForgeDispatchRequest<'a> {
    /// Durable claim whose persisted plan is authoritative.
    claim: &'a ForgeTaskClaim,
    /// Attempt generation fencing this execution.
    attempt: Uuid,
    /// Tenant/table identity the claim must belong to.
    binding: &'a TenantTableBinding,
    /// Mutable publication fence retained through every external effect.
    lease: &'a mut ForgeLease,
    /// Loaded table at the attempt's observed snapshot.
    table: Table,
    /// Cancellation token this strategy observes before any committed effect.
    stop: &'a CancellationToken,
}

/// Validated snapshot-expiration intent encoded by one durable task plan.
///
/// Snapshot expiration is the only remaining plan-encoded maintenance effect,
/// so the intent carries one flag: whether this exact task owns a retention
/// pass, or was planned solely to reconcile an open live rewrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ForgeSnapshotExpiryIntent {
    /// Whether the task owns one snapshot-retention pass.
    snapshot_expiry_due: bool,
}

impl ForgeSnapshotExpiryIntent {
    /// Decodes the canonical snapshot-expiry plan.
    ///
    /// Canonical rows carry exactly the four fields the scheduler writes: the
    /// maintenance kind, its trigger commit count, and the two due flags. Any
    /// other shape is refused, because no other shape was ever produced and a
    /// fallback decoder would be an invented compatibility route.
    fn parse(strategy: &ForgeClaimStrategy, parameters: &Map<String, Value>) -> Option<Self> {
        if !matches!(
            strategy,
            ForgeClaimStrategy::Known(ForgeTaskStrategy::SnapshotExpiry)
        ) {
            return None;
        }
        if parameters.get("kind").and_then(Value::as_str) != Some("maintenance")
            || parameters
                .get("trigger_commit_count")
                .and_then(Value::as_u64)
                .is_none()
        {
            return None;
        }
        if parameters.len() != 4 {
            return None;
        }
        let snapshot_expiry_due = parameters.get("snapshot_expiry_due")?.as_bool()?;
        let reconciliation_due = parameters.get("reconciliation_due")?.as_bool()?;
        (snapshot_expiry_due || reconciliation_due).then_some(Self {
            snapshot_expiry_due,
        })
    }
}

/// Exact result one dispatched snapshot-expiration pass returns.
///
/// The pass reloads the table after its own commits so the completion path
/// derives evidence from current metadata. An expiration that decided its
/// terminal transition returns [`ForgeTerminal::Expiry`] instead.
struct ForgeSnapshotExpiryResult {
    /// Current table after the expiration's metadata commits.
    table: Table,
}

/// Exact file and byte volume one committed Forge effect moved.
///
/// Reported only once the durable settlement for that effect commits, so no
/// counter claims throughput the durable record does not hold.
#[derive(Debug, Clone, Copy)]
struct ForgeCommittedVolume {
    /// Logical input files the effect consumed.
    input_files: u64,
    /// Logical input bytes the effect consumed.
    input_bytes: u64,
    /// Published output files the effect produced.
    output_files: u64,
    /// Published output bytes the effect produced.
    output_bytes: u64,
}

impl ForgeCommittedVolume {
    /// Adds another committed effect's volume to this one.
    ///
    /// Saturating because a counter that wrapped would report less throughput
    /// than the durable record holds, and one attempt's plans are summed before
    /// anything is emitted.
    fn saturating_add(self, other: Self) -> Self {
        Self {
            input_files: self.input_files.saturating_add(other.input_files),
            input_bytes: self.input_bytes.saturating_add(other.input_bytes),
            output_files: self.output_files.saturating_add(other.output_files),
            output_bytes: self.output_bytes.saturating_add(other.output_bytes),
        }
    }
}

/// One committed publication and the exact volume its commit measured.
///
/// Boxed into its dispatch variant because the loaded table dominates every
/// other outcome's size, and an inline copy would make each dispatch result as
/// large as its largest arm.
struct ForgeCommittedPublication {
    /// Table as it stands after the publication's own commit.
    table: Table,
    /// Exact file and byte volume, when the committing owner measured it.
    volume: Option<ForgeCommittedVolume>,
}

/// The three things every plan of one rewrite attempt publishes against.
///
/// They are grouped because they are attempt-scoped, not plan-scoped: the
/// managed rewrite owns the one execution context, observer, and cancellation
/// token every plan runner shares; the table is the single metadata read every
/// plan's publication derives its geometry from; and the planning evidence is
/// the one selection the whole attempt was admitted on. Passing them
/// individually alongside the per-plan arguments would obscure exactly that
/// split.
struct ForgeRewriteAttempt {
    /// Managed core seam this attempt's plans execute through.
    ///
    /// Owned behind an `Arc` rather than borrowed because every plan runs on
    /// the worker's compaction executor, outside the frame that planned it.
    rewrite: Arc<super::managed::ForgeManagedRewrite>,
    /// Table as planning read it, used for geometry and publication authority.
    table: Table,
    /// Planning evidence every plan of this attempt records under its operation.
    evidence: super::managed::ForgeRewriteEvidence,
    /// Geometry planning resolved once; every plan executes, publishes, and
    /// audits under its file target.
    policy: super::managed::policy::ForgeTablePolicy,
    /// One absolute publication budget every plan of this attempt shares.
    ///
    /// Attempt-scoped, not plan-scoped: the budget bounds how long this claim
    /// may keep asking the catalog to accept work planned against one table
    /// read, and a per-plan budget would let an attempt with many plans keep
    /// submitting for a multiple of the configured window. A plan that finds
    /// the budget spent refuses before it prepares anything, which is ordinary
    /// planning debt the next attempt replans.
    deadline: super::publication::RewritePublicationDeadline,
}

/// One claimed ownership episode's observation frame.
///
/// Held from the moment a claim is taken until its single passive observation,
/// so an attempt that suspends on the worker-wide plan queue keeps the same
/// span, gauge, and claim-time instant an inline one would.
struct OpenClaim {
    /// The durable claim this episode owns.
    claim: ForgeTaskClaim,
    /// Claim-time instant every attempt-duration metric measures from.
    started: Instant,
    /// Active-task gauge guard, dropped when the episode is observed.
    active: Option<ForgeActiveTask>,
    /// Execution span every phase of this episode records into.
    span: tracing::Span,
}

/// One admitted compaction attempt suspended on the worker-wide plan queue.
///
/// Everything the attempt still needs to settle lives here: its observation
/// frame, its fence, its fenced tokens and heartbeat, the managed context its
/// plans publish through, and the per-plan results collected so far. Holding it
/// beside the queue rather than inside a call frame is what lets one worker
/// keep several attempts in flight against one parallelism budget.
struct ForgeAttemptState {
    /// Observation frame this attempt closes when its last plan drains.
    open: OpenClaim,
    /// Durable attempt generation this episode writes under.
    attempt: Uuid,
    /// Tenant-scoped table this attempt publishes to.
    binding: TenantTableBinding,
    /// Validated execution stage, used by failure settlement.
    stage: ForgeExecutionStage,
    /// Table fence every plan of this attempt publishes under.
    lease: ForgeLease,
    /// Cancellation seams and heartbeat this attempt opened.
    fenced: FencedAttempt,
    /// Managed context and publication budget every plan shares.
    shared: Arc<ForgeRewriteAttempt>,
    /// Plans the queue refused, with the reason, in offer order.
    refusals: Vec<(usize, super::managed::queue::ForgePushResult)>,
    /// Per-plan results collected in completion order.
    outcomes: Vec<(usize, Result<ForgeDispatchResult, ForgeError>)>,
    /// Plans admitted to the queue that have not started yet.
    queued: usize,
    /// Plans started on the executor that have not been joined yet.
    running: usize,
}

impl ForgeAttemptState {
    /// Returns whether every admitted plan of this attempt has been joined.
    fn drained(&self) -> bool {
        self.queued == 0 && self.running == 0
    }
}

/// The worker's compaction admission state: one FIFO, one map, one channel.
///
/// The three are one owner because they describe one fact together — which of
/// this worker's plans are waiting, which are running, and which attempt each
/// belongs to — and separating them would let the parallelism budget disagree
/// with what is actually in flight.
///
/// An attempt leaves `attempts` the moment it drains, whatever it proved: a
/// worker holds no attempt it is not currently running plans for. An attempt
/// that drained without proving what its own operation did is released to
/// durable recovery rather than parked here, so this map never becomes a
/// second, in-memory record of unresolved durable work.
struct ForgeAttemptPool {
    /// Worker-wide FIFO holding every attempt's unstarted plans in offer order.
    queue: super::managed::queue::ForgeCompactionQueue,
    /// Suspended attempts, keyed by the task each plan belongs to.
    attempts: HashMap<Uuid, ForgeAttemptState>,
    /// Sender every spawned runner sends its one keyed completion through.
    completion_tx: tokio::sync::mpsc::UnboundedSender<ForgePlanCompletion>,
    /// The worker's single completion receiver, polled by its one event loop.
    completion_rx: tokio::sync::mpsc::UnboundedReceiver<ForgePlanCompletion>,
}

impl ForgeAttemptPool {
    /// Builds an empty pool bounded by one worker's configured budgets.
    fn new(config: &ForgeWorkerConfig) -> Self {
        let (completion_tx, completion_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            queue: super::managed::queue::ForgeCompactionQueue::new(
                config.max_task_parallelism,
                config.pending_task_parallelism,
            ),
            attempts: HashMap::new(),
            completion_tx,
            completion_rx,
        }
    }

    /// Returns whether this worker has no suspended attempt left to settle.
    fn is_idle(&self) -> bool {
        self.attempts.is_empty()
    }

    /// Returns whether any attempt still has a plan waiting or running.
    fn has_plans_in_flight(&self) -> bool {
        self.attempts.values().any(|state| !state.drained())
    }

    /// Offers one attempt's planner-ordered plans and suspends it on the queue.
    ///
    /// The offer happens here rather than in the attempt's own frame because
    /// the budget the plans compete for belongs to the worker, not the attempt.
    ///
    /// Returns the attempt unchanged when the queue admitted none of its plans:
    /// nothing will ever complete for it, so it must settle now rather than
    /// wait for a plan that was never started.
    fn admit(
        &mut self,
        worker: &ForgeWorker,
        mut state: ForgeAttemptState,
        plans: Vec<super::managed::ForgePlannedRewrite>,
    ) -> Option<ForgeAttemptState> {
        let task_id = state.open.claim.task_id;
        let planned = plans.len();
        // One concrete runner is built per plan before the plan is offered, so
        // the queue owns the thing that will execute rather than a description
        // of it, and popping is what hands execution its owner.
        let admissions = plans
            .into_iter()
            .map(|plan| {
                (
                    super::managed::queue::ForgePlanAdmission {
                        task_id,
                        plan_index: plan.plan_index,
                        required_parallelism: plan.required_parallelism,
                    },
                    Some(ForgeCompactionPlanRunner::new(worker, &state, plan)),
                )
            })
            .collect::<Vec<_>>();
        let before = self.queue.waiting_plan_count();
        state.refusals = ForgeWorker::offer_planned_rewrites(&mut self.queue, admissions);
        state.queued = self.queue.waiting_plan_count() - before;
        tracing::debug!(
            task_id = %task_id,
            planned,
            queued = state.queued,
            waiting_parallelism = self.queue.waiting_parallelism_sum(),
            refused = state.refusals.len(),
            "Forge admitted one attempt's compaction plans"
        );
        if state.queued == 0 {
            return Some(state);
        }
        self.attempts.insert(task_id, state);
        None
    }
}

/// One compaction attempt whose plans still have to enter the worker pool.
struct AdmittedRewrite {
    /// Durable attempt generation this episode writes under.
    attempt: Uuid,
    /// Tenant-scoped table this attempt publishes to.
    binding: TenantTableBinding,
    /// Validated execution stage, used by failure settlement.
    stage: ForgeExecutionStage,
    /// Table fence every plan of this attempt publishes under.
    lease: ForgeLease,
    /// Cancellation seams and heartbeat this attempt opened.
    fenced: FencedAttempt,
    /// Managed context and publication budget every plan shares.
    shared: Arc<ForgeRewriteAttempt>,
    /// Planner-ordered plans still to be offered to the queue.
    plans: Vec<super::managed::ForgePlannedRewrite>,
}

/// One attempt this owner durably settled as a healthy worker outcome.
///
/// `result` comes from the transaction that settled the attempt, never from a
/// Rust `Ok` alone. It is `None` only where this owner committed nothing it
/// can name — a benign no-match release or a post-effect retention — and the
/// episode then observes the durable row instead.
struct ForgeSettledAttempt {
    /// Whether the requested strategy effect settled.
    effect: bool,
    /// Durable result the settling transaction committed, when known.
    result: Option<ForgeTaskResult>,
    /// Execution failure this attempt durably settled, if it failed; only the
    /// test observer reads it, because the settled result already records it.
    #[cfg(feature = "test-support")]
    failure: Option<ForgeError>,
}

impl ForgeSettledAttempt {
    /// Describes an attempt whose own transaction committed `result`.
    const fn committed(effect: bool, result: ForgeTaskResult) -> Self {
        Self {
            effect,
            result: Some(result),
            #[cfg(feature = "test-support")]
            failure: None,
        }
    }
}

/// What starting one claimed attempt produced.
enum AttemptStart {
    /// The attempt settled inside its own frame.
    ///
    /// Carries the durably settled outcome: whether an effect landed, the
    /// committed result, and any execution failure settled as healthy.
    Settled(ForgeSettledAttempt),
    /// The attempt planned compaction work the worker pool must admit.
    Planned(Box<AdmittedRewrite>),
}

/// What opening one attempt's fenced frame produced for its caller.
enum OpenedFrame {
    /// The attempt ran to a committed outcome inside this frame.
    Complete(ForgeSettledAttempt),
    /// The attempt's compaction plans must be admitted to the worker pool.
    Planned(
        Arc<ForgeRewriteAttempt>,
        Vec<super::managed::ForgePlannedRewrite>,
        FencedAttempt,
    ),
}

/// What planning one compaction attempt selected.
enum RewriteAdmission {
    /// Planning selected nothing, so the table is already compact; carries the
    /// audited no-op success the settlement seam commits.
    Compact(ForgeTerminal),
    /// Plans to admit, with the managed context every one of them shares.
    Planned(
        Arc<ForgeRewriteAttempt>,
        Vec<super::managed::ForgePlannedRewrite>,
    ),
}

/// What opening one claim episode produced.
enum ClaimStep {
    /// The episode settled and observed itself inside its own frame.
    Closed(Result<bool, ForgeError>),
    /// The episode's plans entered the worker-wide pool; settlement waits.
    Admitted,
}

/// The fenced frame an attempt holds between opening and settlement.
///
/// Kept as one value so an attempt that suspends across the worker-wide plan
/// queue carries its cancellation seams and heartbeat forward intact instead of
/// threading four fields through the resumption path.
struct FencedAttempt {
    /// Shutdown-sensitive token every non-maintenance dispatch observes.
    ///
    /// Cancelling it is also how settlement drains a post-effect attempt.
    operation_stop: CancellationToken,
    /// Authority-loss token the heartbeat cancels; shutdown never reaches it.
    authority_stop: CancellationToken,
    /// The claim heartbeat keeping this attempt's ownership provable.
    heartbeat: tokio::task::JoinHandle<Result<(), ForgeError>>,
    /// Whether this strategy observes authority loss instead of shutdown.
    maintenance_recovery: bool,
}

impl FencedAttempt {
    /// Returns the token this frame's dispatch must observe.
    ///
    /// Maintenance completes through a graceful shutdown and stops only on
    /// genuine authority loss; every other strategy drains cooperatively.
    fn dispatch_stop(&self) -> &CancellationToken {
        if self.maintenance_recovery {
            &self.authority_stop
        } else {
            &self.operation_stop
        }
    }
}

/// What opening an attempt's fenced frame produced.
enum FencedStart {
    /// The base moved past this plan, so the claim was cancelled as superseded.
    Superseded,
    /// A prior attempt's commit was proven from retained evidence.
    ///
    /// Boxed because committed evidence is far larger than the other variants.
    Recovered(Box<ForgeTaskEvidence>, FencedAttempt),
    /// The frame is open and this attempt's strategy must still be dispatched.
    Open(Table, FencedAttempt),
}

enum ForgeDispatchResult {
    /// Ordinary publication whose evidence is not yet Prepared.
    ///
    /// The volume is present only when the committing owner measured exact
    /// file and byte counts for this effect.
    Committed(Box<ForgeCommittedPublication>),
    /// One snapshot-expiration pass with its exact post-expiry candidates.
    SnapshotExpiry(Box<ForgeSnapshotExpiryResult>),
    /// A fully drained expired-cleanup candidate set with its final evidence.
    Cleaned(Box<ForgeTaskEvidence>),
    /// One submitted commit whose acceptance this attempt could not learn.
    ///
    /// Not a failure and not a success: the operation is open, its outputs may
    /// already be live, and only proof about this exact operation can close it.
    /// The owner therefore releases the attempt rather than settling the task,
    /// leaving the durable row for the table-wide reconciliation owner.
    AcceptanceUnknown(Box<ForgeUnknownAcceptance>),
    /// A dispatch that decided its task's terminal transition itself.
    ///
    /// A bounded orphan-cleanup pass decides a cursor checkpoint plus a
    /// non-consuming release or the terminal success exhaustion earns, and a
    /// manifest rewrite decides its success once its catalog commit lands. The
    /// settlement seam commits the decision after the claim heartbeat stops.
    Terminal(ForgeTerminal),
}

/// The terminal task transition a strategy decided and left uncommitted.
///
/// The task claim is the table's only authority, and the attempt's heartbeat
/// renews it for as long as the strategy runs. No strategy therefore releases
/// the claim itself: each returns the transition it decided, and
/// [`ForgeWorker::commit_terminal`] commits it once the heartbeat has stopped.
/// That leaves exactly one release point per attempt, so a renewal can never
/// observe a claim its own attempt already released.
#[derive(Debug)]
enum ForgeTerminal {
    /// Compaction planning selected nothing: the audited no-op success.
    NoOpAcknowledged {
        /// Current snapshot the acknowledgement records.
        snapshot_id: i64,
        /// Commits since the table's first snapshot.
        commit_count: u64,
    },
    /// A committed manifest rewrite's audited success.
    ManifestRewritten,
    /// A partition expiry's success, which also announces the table's cut
    /// change so warm readers drop the removed files.
    PartitionsExpired,
    /// A bounded orphan pass: checkpoint its frontier, then release for retry.
    OrphanPassBounded {
        /// Registered table the cleanup authority is bound to.
        table: ForgeClaimTable,
        /// Last completely processed key, when the pass processed any.
        frontier: Option<String>,
    },
    /// An exhausted orphan scan's terminal success.
    OrphanScanComplete {
        /// Registered table the cleanup authority is bound to.
        table: ForgeClaimTable,
    },
    /// A snapshot expiration's settlement or reset.
    Expiry(ExpiryTerminal),
}

/// What one plan knows about an operation it could not prove the fate of.
///
/// The exact UUID names the durable `Prepared` row a later owner's table-wide
/// reconciliation pass will classify, and the typed error is the failure this
/// plan returned with. Both are diagnostic here: this worker settles nothing
/// from them, it releases the attempt so the durable row decides.
struct ForgeUnknownAcceptance {
    /// Prepared operation whose acceptance is unknown.
    operation_id: Uuid,
    /// Original typed failure this plan returned with.
    error: ForgeError,
}

/// Durable task state accompanying exact committed evidence.
enum ForgeExecutionEvidenceState {
    /// A normal strategy execution returned evidence while its task is Running.
    Fresh,
    /// An accepted external commit was discovered while its task is Running.
    RecoveredCommit,
    /// Maintenance already persisted the task's Prepared evidence transaction.
    Prepared,
    /// The dispatch decided the task's terminal transition, which the
    /// settlement seam commits instead of its ordinary success.
    Terminal(ForgeTerminal),
}

/// Exact durable ownership required to advance a Prepared cleanup cursor.
/// Durable position an expired-cleanup drain restarts from.
///
/// A fresh dispatch starts at zero with nothing prepared. A takeover starts at
/// the durable frontier, and `prepared` records whether that frontier's
/// candidate already committed a preparation whose external result is unproven
/// — in which case the drain must settle that candidate rather than prepare it
/// a second time.
#[derive(Debug, Clone, Copy, Default)]
struct CleanupResume {
    /// Candidates already durably settled as advanced.
    frontier: u32,
    /// Whether the candidate at `frontier` is already prepared.
    prepared: bool,
}

struct CleanupAttempt<'a> {
    /// Durable task identity.
    task_id: Uuid,
    /// Tenant transaction boundary.
    tenant: DataTenantId,
    /// Attempt generation retained across takeover.
    attempt: Uuid,
    /// Physical table binding used for path validation.
    binding: &'a TenantTableBinding,
}

/// Readiness and stop bookkeeping owned by one running worker's event loop.
///
/// A worker no longer has sibling slots, so this holds only the two handles the
/// loop's own fatal path must reach: the role readiness it must retract and the
/// child token that stops any in-flight compaction runner it spawned.
#[derive(Clone)]
struct ForgeWorkerLoopHandles {
    /// Existing role handle; the loop is the only readiness decider.
    readiness: ForgeRoleReadiness,
    /// Child token cancelling admitted runners without touching process shutdown.
    stop: CancellationToken,
}

/// Fixed process-local bounds for one Forge worker.
///
/// One worker runs exactly one event loop and one compaction-admission queue.
/// Local execution concurrency is therefore not an executor count: it is the
/// parallelism budget the queue admits plans against, resolved once from the
/// immutable node resource plan. Memory is charged by each running plan's
/// governed `DataFusion` pool, never by the queue.
#[derive(Debug, Clone, Copy)]
pub struct ForgeWorkerConfig {
    /// Maximum active tasks one tenant may hold concurrently (the D78 fairness
    /// bound, `max_active_per_tenant` in the fair claim).
    ///
    /// This bounds durable claims only. It is deliberately independent of local
    /// execution parallelism, because one claimed compaction task fans out into
    /// as many concurrent plan runners as the queue admits.
    pub per_tenant_active_cap: usize,
    /// Maximum parallelism summed across concurrently running plans.
    pub max_task_parallelism: u32,
    /// Maximum parallelism summed across waiting plans.
    ///
    /// Must be at least [`Self::max_task_parallelism`], otherwise the queue
    /// could not hold one maximally parallel plan.
    pub pending_task_parallelism: u32,
    /// Minimum time between two compaction pulls from the leader.
    ///
    /// `RisingWave`'s compactor polls every five seconds; each pull completes
    /// (is acknowledged) before the next is sent.
    pub pull_interval: Duration,
}

/// One admitted rewrite attempt's publication evidence, keyed by its identities.
///
/// Compiled only under `test-support`. The evidence itself is the immutable set
/// managed execution produced; the three identities are the ones the published
/// snapshot carries in its `forge.task_id`, `forge.attempt_id`, and
/// `forge.operation_id` properties, which is what lets a journey correlate a
/// landed snapshot to the exact attempt that derived it.
#[cfg(feature = "test-support")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeRewriteEvidenceRecord {
    /// Durable task the attempt was claimed for.
    pub task_id: Uuid,
    /// Attempt identity the evidence was produced under.
    pub attempt_id: Uuid,
    /// Operation identity publication will Prepare under.
    pub operation_id: Uuid,
    /// Exact planning evidence the attempt produced.
    pub evidence: crate::forge::managed::ForgeRewriteEvidence,
}

#[cfg(feature = "test-support")]
mod observer;
#[cfg(feature = "test-support")]
pub use observer::{ForgeLifecycleEvent, ForgeWorkerCompletionObserver};
impl Default for ForgeWorkerConfig {
    /// Uses one executor and a matching single-task per-tenant cap so embedded
    /// deployments share dedicated semantics.
    fn default() -> Self {
        Self {
            per_tenant_active_cap: 1,
            max_task_parallelism: 3,
            pending_task_parallelism: 12,
            pull_interval: DEFAULT_PULL_INTERVAL,
        }
    }
}

impl ForgeWorkerConfig {
    /// Validates the fixed worker bounds before the event loop starts.
    ///
    /// # Errors
    ///
    /// Returns invalid configuration when the per-tenant active cap is zero (no
    /// task would ever be claimable), when running parallelism is zero, or when the
    /// waiting budget cannot hold one maximally parallel plan.
    pub fn validate(self) -> Result<Self, ForgeError> {
        if self.per_tenant_active_cap == 0 {
            return Err(ForgeError::InvalidConfig {
                detail: "Forge per-tenant active cap must be positive".to_owned(),
            });
        }
        if self.max_task_parallelism == 0 {
            return Err(ForgeError::InvalidConfig {
                detail: "Forge compaction running parallelism must be positive".to_owned(),
            });
        }
        if self.pull_interval.is_zero() {
            return Err(ForgeError::InvalidConfig {
                detail: "Forge compaction pull interval must be positive".to_owned(),
            });
        }
        if self.pending_task_parallelism < self.max_task_parallelism {
            return Err(ForgeError::InvalidConfig {
                detail: format!(
                    "Forge waiting parallelism {} cannot hold one maximally parallel plan of {}",
                    self.pending_task_parallelism, self.max_task_parallelism
                ),
            });
        }
        Ok(self)
    }
}

/// Join set of one worker's in-flight plan runners.
///
/// Each entry reports the durable task it belongs to, its planner ordinal, and
/// the plan's own publication result, because the worker admits plans from
/// several tasks at once and they complete in whatever order their objects and
/// commits allow.
/// One finished plan's exact queue key and the result it returned.
///
/// This is the only thing a spawned runner ever sends back. It carries the key
/// rather than the attempt so the event loop can release exactly the
/// reservation that plan held before it stores the outcome, which is what makes
/// a double release detectable rather than silently double-crediting a budget.
struct ForgePlanCompletion {
    /// Exact `(task_id, plan_index)` reservation this completion releases.
    key: super::managed::queue::ForgePlanKey,
    /// The plan's own typed publication result.
    outcome: Result<ForgeDispatchResult, ForgeError>,
}

/// Fenced execution state awaiting durable failure settlement.
struct ClaimExecutionOutcome<'task> {
    /// Durable task claim being settled.
    task: &'task ForgeTaskClaim,
    /// Exact claim attempt identity.
    attempt: Uuid,
    /// Closed metric stage derived from the validated payload.
    stage: ForgeExecutionStage,
    /// Fenced execution result: the outcome the attempt committed, or the
    /// execution failure still to be settled.
    result: Result<ForgeSettledAttempt, ForgeError>,
}

/// Reports whether a Prepared reconciliation outcome must stop the worker's slot.
///
/// Every reconciliation failure is slot-fatal except
/// [`ForgeError::CleanupRetained`]: that outcome left the exact prepared
/// cleanup identity intact by design, so the slot keeps running and the same
/// prepared-task route replays the candidate on a later pass.
fn reconciliation_is_fatal<T>(result: &Result<T, ForgeError>) -> bool {
    matches!(result, Err(error) if !matches!(error, ForgeError::CleanupRetained { .. }))
}

/// Classifies whether prepared evidence represents progress beyond its base.
fn prepared_effect_progressed(evidence: &ForgeTaskEvidence, base_snapshot_id: i64) -> bool {
    evidence.committed_snapshot_id != Some(base_snapshot_id) || evidence.deleted_candidate_count > 0
}

/// Claim-driven Forge executor shared by embedded and dedicated topologies.
#[derive(Clone)]
pub struct ForgeWorker {
    /// Complete Forge dependency owner used by every execution slot.
    forge: Arc<Forge>,
    /// Durable lifecycle query owner.
    tasks: ForgeTasks,
    /// Stable worker process identity used by every claim in this pool.
    owner: Uuid,
    /// Fixed process-local concurrency.
    config: ForgeWorkerConfig,
    /// Optional observer that receives only completed supervised executions.
    #[cfg(feature = "test-support")]
    completion_observer: Option<ForgeWorkerCompletionObserver>,
    /// Readiness and stop bookkeeping, present only while the event loop runs.
    loop_handles: Option<ForgeWorkerLoopHandles>,
    /// Executor admitted compaction runners are spawned on.
    ///
    /// `None` on a direct fixture or an embedded deployment with no dedicated
    /// executor, in which case runners share the ambient server runtime. Only
    /// a [`tokio::runtime::Handle`] ever reaches this worker; the `Runtime`
    /// itself is owned by the server composition that outlives supervision.
    compaction_runtime: Option<tokio::runtime::Handle>,
    /// Leader dispatches this worker accepted, by task, awaiting their report.
    dispatched: Arc<Mutex<HashMap<Uuid, ForgeCompactionDispatch>>>,
}

mod compaction_runner;
mod execution;
mod rewrite;
pub(crate) use compaction_runner::ForgeCompactionPlanRunner;
mod maintenance;
use maintenance::{
    ForgeWorkerReadinessGuard, idle_poll_interrupted, publish_worker_readiness,
    task_progress_effect,
};
#[cfg(test)]
mod tests;

/// Closed execution-stage inventory one validated Forge payload routes to.
///
/// The stage names which owner runs the claim and appears in that attempt's
/// structured trace. It is protocol detail, not a public metric label: the
/// public catalog partitions work by durable `task_type` instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForgeExecutionStage {
    /// Promote already-published Scribe hot objects into the table unchanged.
    ScribePromotion,
    /// Replace one current-snapshot group.
    IcebergRewrite,
    /// Reconcile and expire old snapshots.
    SnapshotExpiry,
    /// Delete the exact objects one committed expiration made unreachable.
    ExpiredCleanup,
    /// Reconcile and remove proven orphan objects.
    OrphanGc,
    /// Merge fragmented data manifests without changing table data.
    ManifestRewrite,
    /// Remove whole expired time-partition files from the live snapshot.
    PartitionExpiry,
}

/// Reports the exact volume one accepted small-file rewrite moved.
///
/// The counts come from the same cross-checked descriptor lists the commit
/// submitted and the snapshot properties record, so a later recovery reading
/// those properties reports the identical numbers.
fn rewrite_volume(request: &super::publication::RewriteCommitRequest) -> ForgeCommittedVolume {
    ForgeCommittedVolume {
        input_files: request.removed_data_files.len() as u64,
        input_bytes: request
            .removed_data_files
            .iter()
            .map(iceberg::spec::DataFile::file_size_in_bytes)
            .sum(),
        output_files: request.added_data_files.len() as u64,
        output_bytes: request
            .added_data_files
            .iter()
            .map(iceberg::spec::DataFile::file_size_in_bytes)
            .sum(),
    }
}

/// Maps one durable `(state, failure_class)` pair onto its public result.
///
/// `Prepared` is the uncertainty handoff: work was externally accepted and its
/// evidence is retained for recovery. A refusal is separated from an ordinary
/// retry or terminal failure by the durable class, because an operator paging
/// on failures needs capacity and data refusals to read differently. States a
/// worker never settles into produce no observation at all.
pub(super) fn durable_task_result(
    observation: (ForgeTaskState, Option<ForgeFailureClass>),
) -> Option<ForgeTaskResult> {
    let (state, class) = observation;
    match state {
        ForgeTaskState::Succeeded => Some(ForgeTaskResult::Succeeded),
        ForgeTaskState::Cancelled => Some(ForgeTaskResult::Cancelled),
        ForgeTaskState::Prepared => Some(ForgeTaskResult::Uncertain),
        ForgeTaskState::Retryable => Some(match class {
            Some(ForgeFailureClass::CapacityRefused) => ForgeTaskResult::Refused,
            _ => ForgeTaskResult::Retry,
        }),
        ForgeTaskState::Failed => Some(match class {
            Some(ForgeFailureClass::DataRefusal | ForgeFailureClass::CapacityRefused) => {
                ForgeTaskResult::Refused
            }
            _ => ForgeTaskResult::Failed,
        }),
        ForgeTaskState::Ready | ForgeTaskState::Claimed | ForgeTaskState::Running => None,
    }
}
