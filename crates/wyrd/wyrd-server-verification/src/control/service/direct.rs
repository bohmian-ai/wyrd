//! The server's side of direct execution: what the process's one
//! [`VerificationEngine`] resolves, authorizes, runs on and records to.
//!
//! The engine decides the order and the outcome; this module supplies the
//! target cache, RBAC, the ingress budget, the hosted blocks, and the Scribe
//! outbox it decides over. A [`DirectCall`] borrows one request for the
//! length of its execution, so the engine itself never holds a caller.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::sync::OwnedSemaphorePermit;
use tracing::Instrument as _;
use vala_verify::blocks::{DriftChecks, VerificationGraph};
use vala_verify::{
    DirectRecord, DirectTarget, ExecutionResources, VerificationEngine, VerificationRecording,
};
use wyrd_runtime::Permission;
use wyrd_runtime::outbox::Reservation;
use wyrd_server_auth::Caller;
use wyrd_server_http::middleware::edge_timeout::EdgeTimer;
use wyrd_server_outbox::{GatewayCallContext, ScribeOutbox, ScribeSink, ScribeWrite};
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::tenant_policy::BudgetedResource;
use wyrd_spec::verification::execution::VerificationRequest;

use super::{EXECUTE, VerificationControl, staging_full};
use crate::cache::Target;
use crate::hosted::blocks::{Execution, HostedBlocks, as_one_operation};
use crate::results::{InputRecord, ResultPayloadBuilder, ResultRun};
use crate::telemetry::{ExecutionMode, ExecutionTelemetry, Phase};

/// The process's one verification engine over its hosted blocks and Scribe
/// outbox.
pub(crate) type HostedEngine = VerificationEngine<Arc<HostedBlocks>, ScribeRecording>;

/// One direct request, borrowed for the length of its execution.
pub(crate) struct DirectCall<'a> {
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
pub(crate) struct AuthorizedTarget {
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
                    drift: DriftChecks::new(None, BTreeMap::new(), BTreeMap::new()),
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

/// Records direct executions as Bifrost rows on the process Scribe outbox.
pub(crate) struct ScribeRecording {
    /// The process outbox, which delivers, retries and accounts for every
    /// staged row.
    outbox: Arc<ScribeOutbox>,
}

impl ScribeRecording {
    /// Recording on `outbox`.
    pub(crate) const fn new(outbox: Arc<ScribeOutbox>) -> Self {
        Self { outbox }
    }
}

impl VerificationRecording<DirectCall<'_>> for ScribeRecording {
    type Reservation = Reservation<ScribeSink>;

    /// Reserve the inputs and result rows together, without waiting.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`], reserving nothing,
    /// when the outbox lacks the items or bytes.
    fn reserve(&self, call: &DirectCall<'_>) -> Result<Reservation<ScribeSink>, WyrdError> {
        call.telemetry.time(Phase::Admit, || {
            self.outbox.reserve(2).map_err(staging_full)
        })
    }

    /// Stage the inputs and result rows on the reserved slots.
    ///
    /// The payload mints its own result identity, spans `started_at` to now,
    /// and correlates with the execution through its ID. Its rows name the
    /// subject as `subject_card_uid` and the exact Verifier as
    /// `verifier_card_uid`, are attributed to the caller, carry the caller's
    /// application Run, group, and authenticated owner Service, and have no
    /// binding or Trigger. The inputs row never queues work. The verdict is
    /// already decided, so an unbuildable payload is logged and not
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
            outcome,
            started_at,
        } = record;
        let caller = call.caller;
        call.telemetry.time(Phase::Stage, || {
            let verifier_version = target.verifier.version.to_string();
            let subject = CardPermissionScope::exact(target.subject, request.card_uid.clone());
            let builder = ResultPayloadBuilder::new(
                ResultRun {
                    execution_id,
                    run_id: request.run_id.as_ref(),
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
                },
                &request.verifier_card_uid,
                started_at,
                Utc::now(),
            );
            let built = builder
                .inputs(InputRecord::Direct(&request.inputs))
                .and_then(|row| Ok((row, builder.build(outcome)?)));
            match built {
                Ok((row, payload)) => {
                    reservation.stage(
                        caller.data_tenant_id,
                        ScribeWrite::ExecutionInputs {
                            row,
                            attribution: caller.attribution(),
                            queued: None,
                        },
                    );
                    reservation.stage(
                        caller.data_tenant_id,
                        ScribeWrite::Result {
                            payload,
                            attribution: caller.attribution(),
                            acked: std::sync::Mutex::new(None),
                        },
                    );
                }
                Err(error) => {
                    tracing::warn!(%execution_id, %error, "the direct result cannot be encoded; it is not recorded");
                }
            }
        });
    }
}
