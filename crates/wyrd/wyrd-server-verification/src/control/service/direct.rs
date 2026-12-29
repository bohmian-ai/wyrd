//! The server's side of the process's one [`VerificationEngine`]: what it
//! resolves, authorizes, runs on and records to.
//!
//! The engine decides the order and the outcome; this module supplies the
//! target cache, RBAC, the ingress budget, the hosted blocks, and the Scribe
//! outbox it decides over. A [`DirectCall`] borrows one request for the
//! length of its execution, so the engine itself never holds a caller.

use std::sync::Arc;
use std::time::Duration;

use chrono::SubsecRound as _;
use tokio::sync::OwnedSemaphorePermit;
use tracing::Instrument as _;
use vala_verify::{
    DirectRecord, DirectTarget, ExecutionResources, VerificationEngine, VerificationRecording,
};
use vala_verify_eval::{DriftChecks, VerificationGraph};
use vala_verify_history::{Admission, HistoryKey};
use wyrd_runtime::Permission;
use wyrd_runtime::outbox::{LossReason, Reservation, count_lost};
use wyrd_runtime::resources::WorkloadManager;
use wyrd_server_auth::Caller;
use wyrd_server_http::middleware::edge_timeout::EdgeTimer;
use wyrd_server_outbox::{GatewayCallContext, ScribeOutbox, ScribeSink, ScribeTable, ScribeWrite};
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{ExecutionId, VerificationResultId};
use wyrd_spec::tenant_policy::BudgetedResource;
use wyrd_spec::verification::execution::VerificationRequest;
use wyrd_spec::verification::state::{ExecutionIdentity, TerminalSelection};

use super::{EXECUTE, VerificationControl, admission_instant, staging_full};
use crate::cache::Target;
use crate::history::DirectHistory;
use crate::hosted::blocks::{Execution, HostedBlocks, as_one_operation};
use crate::inputs::InputOrigin;
use crate::results::ResultRun;
use crate::submissions::SubmissionQueue;
use crate::telemetry::{ExecutionMode, ExecutionTelemetry, Phase};

/// How long a claim's record waits for outbox capacity in one reservation
/// before it waits again.
pub(crate) const CAPACITY_WAIT: Duration = Duration::from_mins(1);

/// The process's one verification engine over its resources `R`, Scribe
/// outbox and submission queue.
///
/// `R` is the hosted blocks where this process runs Verifiers. Any other
/// process has `()`, over which the engine submits queued work and cannot
/// execute.
pub(crate) type HostedEngine<R = Arc<HostedBlocks>> =
    VerificationEngine<R, ScribeRecording, SubmissionQueue>;

/// One direct request, borrowed for the length of its execution.
pub struct DirectCall<'a> {
    /// The control plane that resolves and authorizes the request.
    pub(super) control: &'a VerificationControl<'a>,
    /// The authenticated caller the execution runs as.
    pub(super) caller: &'a Caller,
    /// The HTTP edge timeout, handed off once the execution is admitted.
    pub(super) edge_timer: Option<&'a EdgeTimer>,
    /// The execution's profile.
    pub(super) telemetry: &'a ExecutionTelemetry,
}

/// One resolved direct target with the scope its Verifier is authorized at.
pub struct AuthorizedTarget {
    /// The cached target.
    target: Arc<Target>,
    /// The exact Verifier's scope, for `verifier:run` and for loading its
    /// Agent and Prompt definitions.
    scope: CardPermissionScope,
}

impl ExecutionResources<DirectCall<'_>> for Arc<HostedBlocks> {
    type Target = AuthorizedTarget;
    type Permit = OwnedSemaphorePermit;

    /// The Deployment `verify_timeout`.
    fn direct_timeout(&self) -> Duration {
        self.limits().verify_timeout
    }

    /// Admit the caller's workspace against its tenant policy; only a cold
    /// policy waits, on its shared read.
    ///
    /// # Errors
    /// Returns the refusal of a workspace whose policy refuses all new work,
    /// or its policy read's unavailability.
    fn admit_tenant(
        &self,
        call: &DirectCall<'_>,
    ) -> impl Future<Output = Result<(), WyrdError>> + Send {
        call.telemetry.phase(
            Phase::Admit,
            call.control.state.admit(call.caller.data_tenant_id, &[]),
        )
    }

    /// Resolve the target through the direct target cache: a warm hit is
    /// memory only, and concurrent misses share one statement.
    ///
    /// # Errors
    /// The errors of [`VerificationControl::resolve`].
    async fn resolve(
        &self,
        call: &DirectCall<'_>,
        request: &VerificationRequest,
    ) -> Result<AuthorizedTarget, WyrdError> {
        let target = call
            .telemetry
            .phase(
                Phase::Load,
                call.control
                    .resolve(call.caller, request)
                    .instrument(tracing::debug_span!("verification.load")),
            )
            .await?;
        let scope = CardPermissionScope::exact(&target.verifier, request.verifier_card_uid.clone());
        Ok(AuthorizedTarget { target, scope })
    }

    /// The cached target's exact references and spec.
    fn target(target: &AuthorizedTarget) -> DirectTarget<'_> {
        DirectTarget {
            verifier: &target.target.verifier,
            spec: &target.target.spec,
            subject: &target.target.subject,
        }
    }

    /// Evaluate `verifier:run` at the exact Verifier, or anywhere for a
    /// target that did not resolve, and stage the one audited decision.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] when RBAC refuses it.
    fn authorize(
        &self,
        call: &DirectCall<'_>,
        request: &VerificationRequest,
        execution_id: ExecutionId,
        target: Option<&AuthorizedTarget>,
    ) -> Result<(), WyrdError> {
        let resource = format!(
            "verifier:{}/subject:{}/execution:{execution_id}",
            request.verifier_card_uid, request.card_uid
        );
        call.telemetry.time(Phase::Admit, || {
            let required = target.map_or_else(Permission::verifier_run_any, |target| {
                Permission::verifier_run(target.scope.clone())
            });
            call.control
                .authorize_verifier(call.caller, required, EXECUTE, &resource)
        })
    }

    /// Admit the inputs and result rows to the tenant's Bifrost ingress
    /// budget; only a cold policy waits, on its shared read.
    ///
    /// # Errors
    /// Returns the budget refusal, or its policy read's unavailability.
    fn admit_ingress(
        &self,
        call: &DirectCall<'_>,
    ) -> impl Future<Output = Result<(), WyrdError>> + Send {
        call.control.state.admit(
            call.caller.data_tenant_id,
            &[BudgetedResource::BifrostIngress],
        )
    }

    /// Take one direct execution permit, then hand the edge timeout off to
    /// the execution's own deadline.
    ///
    /// # Errors
    /// Returns [`WyrdError::ServiceUnavailable`] when every permit is taken.
    fn admit_capacity(&self, call: &DirectCall<'_>) -> Result<OwnedSemaphorePermit, WyrdError> {
        let permit = self
            .admit_direct()
            .ok_or_else(|| WyrdError::ServiceUnavailable {
                message: "every direct verification execution slot is in use".to_owned(),
                details: serde_json::json!({ "reason": "direct_executions" }),
            })?;
        if let Some(edge_timer) = call.edge_timer {
            edge_timer.hand_off();
        }
        Ok(permit)
    }

    /// Build the graph as the caller, executed by the tenant's SYSTEM
    /// principal; see [`HostedBlocks::engine`].
    ///
    /// # Errors
    /// Returns an internal error when the tenant has no active SYSTEM
    /// principal.
    fn bind(
        &self,
        call: &DirectCall<'_>,
        request: &VerificationRequest,
        target: &AuthorizedTarget,
    ) -> Result<VerificationGraph, WyrdError> {
        let caller = call.caller;
        let system = target.target.system_principal.ok_or_else(|| {
            WyrdError::internal("the tenant has no active SYSTEM principal to execute the Verifier")
        })?;
        let executor = caller.clone().executed_by_system(system);
        let owner = wyrd_runtime::owning_root(&caller.principal, &caller.delegation_chain);
        Ok(call.telemetry.time(Phase::Setup, || {
            self.engine(
                call.control.state,
                Execution {
                    caller: &executor,
                    verifier: &target.scope,
                    routes: &request.execution_route_overrides,
                    subject: GatewayCallContext {
                        workload_card_uid: owner.cloned(),
                        subject_card_uid: Some(request.card_uid.clone()),
                        run_id: request.run_id.clone(),
                        deployment_environment: request.deployment_environment.clone(),
                    },
                    defer_unlanded_traces: false,
                    drift: DriftChecks::default(),
                    clock: call.telemetry.clock(),
                    envelopes: call.telemetry.envelopes(),
                    execution: None,
                    mode: ExecutionMode::Direct,
                    pull_request: None,
                },
            )
        }))
    }

    /// Drive `future` as one Verification operation of the tenant, timed as
    /// the execution's engine phase.
    fn scope<F, T>(&self, call: &DirectCall<'_>, future: F) -> impl Future<Output = T> + Send
    where
        F: Future<Output = T> + Send,
        T: Send,
    {
        let tenant = call.caller.data_tenant_id;
        call.telemetry
            .phase(
                Phase::Engine,
                as_one_operation(call.control.state, tenant, future),
            )
            .instrument(tracing::debug_span!("verification.engine"))
    }
}

/// Records direct executions and the histories of queued ones as Bifrost rows
/// on the process Scribe outbox.
pub struct ScribeRecording {
    /// The process outbox, which delivers, retries and accounts for every
    /// staged row.
    pub(crate) outbox: Arc<ScribeOutbox>,
    /// The process workloads whose memory ledger every history is charged to.
    pub(crate) workloads: WorkloadManager,
}

impl ScribeRecording {
    /// Recording on `outbox`, charging `workloads`' memory ledger.
    #[must_use]
    pub const fn new(outbox: Arc<ScribeOutbox>, workloads: WorkloadManager) -> Self {
        Self { outbox, workloads }
    }

    /// The writes keeping `record`, the direct execution `run` of `caller`,
    /// as its history and published lifecycle: its input, then its outcome
    /// with the lifecycle selecting it.
    ///
    /// Both share the execution's start as their admission instant, so every
    /// row of one execution falls in one UTC day. The outcome gets a new
    /// result identity and ends now.
    ///
    /// # Errors
    /// Returns why a record cannot be encoded; nothing is staged then.
    fn history(
        &self,
        caller: &Caller,
        run: ResultRun<'_>,
        record: DirectRecord<'_>,
    ) -> Result<[ScribeWrite; 2], String> {
        let request = record.request;
        let started_at = record.started_at.trunc_subsecs(6);
        let ended_at = admission_instant();
        let history = DirectHistory::new(
            HistoryKey {
                tenant: caller.data_tenant_id,
                execution: record.execution_id,
                admission_at: started_at,
            },
            &Admission {
                identity: ExecutionIdentity {
                    verifier: record.target.verifier.clone(),
                    subject: record.target.subject.clone(),
                    deployment_environment: request.deployment_environment.clone(),
                    group_id: request.group_id.clone(),
                    owner_card_uid: run.owner_card_uid.cloned(),
                },
                inputs: request.inputs.clone(),
                routes: request.execution_route_overrides.clone(),
                source: None,
            },
            &TerminalSelection {
                result_id: VerificationResultId::new_v7(),
                started_at,
                ended_at,
                outcome: record.outcome.clone(),
            },
            self.workloads.memory(),
        )
        .map_err(|error| error.to_string())?;
        let summary = run
            .lifecycle(
                history.lifecycle(),
                InputOrigin::Direct,
                started_at,
                ended_at,
            )
            .map_err(|error| error.to_string())?;
        let [input, mut outcome] = history
            .rows(&request.card_uid)
            .map_err(|error| error.to_string())?;
        outcome.push((ScribeTable::Executions, summary));
        let attribution = caller.attribution();
        Ok([input, outcome].map(|rows| ScribeWrite::Direct { rows, attribution }))
    }
}

impl VerificationRecording for ScribeRecording {
    type Call<'a> = DirectCall<'a>;
    type Reservation = Reservation<ScribeSink>;
    type InputReservation = Reservation<ScribeSink>;
    type CheckpointReservation = Reservation<ScribeSink>;

    /// Reserve the input and outcome records together, without waiting.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`], reserving nothing,
    /// when the outbox lacks the items or bytes.
    fn reserve(&self, call: &DirectCall<'_>) -> Result<Reservation<ScribeSink>, WyrdError> {
        call.telemetry.time(Phase::Admit, || {
            self.outbox.reserve(2).map_err(staging_full)
        })
    }

    /// Stage the execution's own history and published lifecycle on the
    /// reserved slots.
    ///
    /// Its rows name the subject as `subject_card_uid` and the exact Verifier
    /// as `verifier_card_uid`, are attributed to the caller, carry the
    /// caller's application Run, group, and authenticated owner Service, and
    /// have no binding or Trigger. The verdict is already decided, so a
    /// record that cannot be encoded is logged, counted lost and not
    /// recorded.
    fn record(
        &self,
        call: &DirectCall<'_>,
        reservation: Reservation<ScribeSink>,
        record: DirectRecord<'_>,
    ) {
        let DirectRecord {
            execution_id,
            request,
            target,
            ..
        } = record;
        let caller = call.caller;
        call.telemetry.time(Phase::Stage, || {
            let verifier_version = target.verifier.version.to_string();
            let subject = CardPermissionScope::exact(target.subject, request.card_uid.clone());
            let run = ResultRun {
                run_id: request.run_id.as_ref(),
                verifier_uid: &request.verifier_card_uid,
                verifier_version: &verifier_version,
                card_uid: &request.card_uid,
                subject: Some(&subject),
                owner_card_uid: wyrd_runtime::owning_root(
                    &caller.principal,
                    &caller.delegation_chain,
                ),
                group_id: request.group_id.as_ref(),
                deployment_environment: request.deployment_environment.as_deref(),
                binding_id: None,
                trigger: None,
                window: None,
            };
            match self.history(caller, run, record) {
                Ok(writes) => {
                    for write in writes {
                        reservation.stage(caller.data_tenant_id, write);
                    }
                }
                Err(error) => {
                    count_lost::<ScribeSink>(2, LossReason::Rejected);
                    tracing::warn!(%execution_id, %error, "the direct result cannot be encoded; it is not recorded");
                }
            }
        });
    }

    /// Reserve the input's first frame.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when the outbox lacks
    /// the item or bytes.
    fn reserve_input(&self) -> Result<Reservation<ScribeSink>, WyrdError> {
        self.outbox.reserve(1).map_err(staging_full)
    }

    /// Reserve one outbox slot, waiting again whenever a bounded wait finds
    /// the outbox still full.
    async fn reserve_checkpoint(&self) -> Reservation<ScribeSink> {
        loop {
            let deadline = std::time::Instant::now() + CAPACITY_WAIT;
            if let Ok(slot) = self.outbox.reserve_until(1, deadline).await {
                return slot;
            }
        }
    }
}
