//! Verification control-plane operations shared by HTTP and MCP.
//!
//! [`VerificationControl`] is the one owner of evidence planning, direct
//! execution, background submission, execution status, and binding status.
//! Both transports hand it an authenticated [`Caller`] and typed input, so
//! authorization, audit, tenancy, idempotency, and error mapping have exactly
//! one implementation.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::Utc;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;
use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_verify::blocks::{DriftChecks, EngineError};
use wyrd_runtime::outbox::{OutboxFull, Reservation};
use wyrd_runtime::permission::{Action, Resource};
use wyrd_runtime::principal::PrincipalId;
use wyrd_runtime::{AcceptedAuthority, Permission};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::envelope::Spec;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, IdempotencyKey};
use wyrd_spec::reference::CardRef;
use wyrd_spec::vala::api::AuditOutcome;
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::ids::{SpanId, TraceId};
use wyrd_spec::verification::execution::{
    EnqueueVerificationResponse, EvidencePlanRequest, EvidencePlanResponse, EvidenceUpload,
    ExecutedOutcome, GithubDelivery, GithubDeliveryStatus, OutcomeDetails, VerificationDetails,
    VerificationExecutionState, VerificationRequest, VerificationResult,
};
use wyrd_spec::verification::report::{
    InspectionUnavailableReason, ReportSelection, ReviewInspection, select_report,
};
use wyrd_spec::verification::{
    VerificationBindingStatus, VerificationExecutionStatus, VerifierReadiness,
};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_sql::queries::cards::get_card_for_reconciliation;
use wyrd_sql::queries::verifier_executions::{
    Admission, Cause, EnqueueRefusal, Submission, SubmissionOutcome, VerifierExecutionQueue,
};

use crate::audit;
use crate::components::auth::{AuthenticatedPrincipal, Caller};
use crate::components::gateway::GatewayCallContext;
use crate::components::github::delivery::GithubDeliveries;
use crate::components::github::presentation::{inspect, retained_extraction};
use crate::components::storage::inventory::ObjectInventory;
use crate::components::storage::routes::storage_caller;
use crate::http::error::permission_deny_reason_to_wyrd;
use crate::http::middleware::edge_timeout::EdgeTimer;
use crate::http::middleware::metrics::RequestArrival;
use crate::query::scheduled::ScheduledQueryCaller;
use crate::scribe_outbox::{ScribeSink, ScribeWrite};
use crate::state::{AppState, registry_db_error};
use crate::verification::authority::SystemReadAuthority;
use crate::verification::cache::{Db, Target};
use crate::verification::hosted::blocks::{Execution, HostedBlocks};
use crate::verification::inputs::InputResolver;
use crate::verification::results::{
    InputRecord, ResultPayloadBuilder, ResultPayloadError, ResultRun,
};
use crate::verification::submissions::{AdmissionReply, Queued};
use crate::verification::telemetry::{ExecutionMode, ExecutionTelemetry, Phase};

mod approvals;
mod evidence;
mod feedback;
mod inspection;

pub(crate) use inspection::{InputDownload, Presented};

/// Audit operation of a binding status read.
const GET_BINDING: &str = "verification.binding.read";

/// Audit operation of an execution status read.
const GET_EXECUTION: &str = "verification.execution.read";

/// Audit operation of an execution details read.
const GET_EXECUTION_DETAILS: &str = "verification.execution.details.read";

/// Audit operation of an evidence upload plan.
const EVIDENCE: &str = "verification.evidence";

/// Audit operation of a deferred evidence publication.
const PUBLISH_EVIDENCE: &str = "verification.evidence.publish";

/// Audit operation of an approval decision.
const DECIDE_APPROVAL: &str = "verification.approval.decide";

/// The finding-feedback read operation name used for audit.
const READ_FEEDBACK: &str = "verification.feedback.read";

/// The finding-feedback save operation name used for audit.
const SAVE_FEEDBACK: &str = "verification.feedback.save";

/// Audit operation of a direct execution.
const EXECUTE: &str = "verification.execute";

/// Audit operation of a background submission.
const ENQUEUE: &str = "verification.enqueue";

/// Map an inputs or result encoding failure to its public error.
///
/// A Variant limit is the caller's oversized input; every other failure is
/// a server defect.
fn payload_error(error: &ResultPayloadError) -> WyrdError {
    match error {
        ResultPayloadError::Variant(_) => WyrdError::VerificationInputTooLarge {
            message: format!("the verification inputs cannot be recorded: {error}"),
            details: serde_json::json!({}),
        },
        _ => WyrdError::internal(format!(
            "the verification record cannot be encoded: {error}"
        )),
    }
}

/// Seconds a caller refused staging capacity waits before retrying.
const STAGING_RETRY_AFTER_SECONDS: u64 = 1;

/// Map a refused outbox reservation to the caller's retryable pressure.
///
/// The refusal admitted nothing, so the identical call may be retried whole.
pub(crate) fn staging_full(full: OutboxFull) -> WyrdError {
    tracing::warn!(
        outbox = full.outbox,
        admitted = full.admitted,
        limit = full.limit,
        "verification staging refused"
    );
    metrics::counter!("verification_staging_refused_total", "outbox" => full.outbox).increment(1);
    WyrdError::VerificationStagingFull {
        message: "this server has no verification staging capacity now".to_owned(),
        details: serde_json::json!({ "retry_after_seconds": STAGING_RETRY_AFTER_SECONDS }),
    }
}

/// The not-found refusal of an execution the caller's tenant does not
/// show: unknown, or, for details, without complete visible records.
fn execution_not_found(execution_id: ExecutionId) -> WyrdError {
    WyrdError::VerificationExecutionNotFound {
        message: "no verification execution with this ID in the caller's tenant".to_owned(),
        details: serde_json::json!({ "execution_id": execution_id }),
    }
}

/// Refuse an empty `deployment_environment` tag.
///
/// The tag is optional correlation context copied onto the accepted
/// execution and its result; it never selects, filters, or changes the
/// execution. An empty value is not a tag, so it is refused at admission
/// rather than stored. Pure: no IO.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` naming `deployment_environment` when the
/// request carries an empty value.
fn environment_tag(request: &VerificationRequest) -> Result<(), WyrdError> {
    if request.deployment_environment.as_deref() == Some("") {
        return Err(WyrdError::Validation {
            message: "deployment_environment must be non-empty or omitted".to_owned(),
            details: serde_json::json!({ "field": "deployment_environment" }),
        });
    }
    Ok(())
}

/// Refuse a Verifier that only queued execution may run, before any step.
///
/// `verify` applies this once its target is read on a direct cache miss and
/// before it is cached for direct use or the engine is built: a direct
/// request is never converted to a queued one and never runs part of its
/// graph. It only reads [`VerifierSpec::queue_only`], which registration
/// derives as the single queued-only decision. A direct cache hit skips this
/// rule entirely. Pure: no IO.
///
/// # Errors
/// Returns [`WyrdError::VerificationInputUnsupported`] for a queued-only
/// Verifier.
fn direct_eligibility(verifier: &CardUid, spec: &VerifierSpec) -> Result<(), WyrdError> {
    if spec.queue_only {
        return Err(queue_only_refusal(verifier));
    }
    Ok(())
}

/// The refusal of a direct request for a queued-only Verifier.
fn queue_only_refusal(verifier: &CardUid) -> WyrdError {
    WyrdError::VerificationInputUnsupported {
        message: "this Verifier runs only as queued work; submit it instead of verifying now"
            .to_owned(),
        details: serde_json::json!({ "verifier_card_uid": verifier }),
    }
}

/// Owner of the Verification control plane for one request.
///
/// Borrows the process [`AppState`] for its tenant connections, permission
/// checker, hosted blocks, storage, and outboxes. It holds no connection of
/// its own: each read opens one tenant transaction under forced RLS, so
/// another tenant's bindings and executions are indistinguishable from
/// absent ones. Direct execution and submission write nothing to Postgres.
pub(crate) struct VerificationControl<'a> {
    /// Server state providing tenant connections, authorization, and audit.
    state: &'a AppState,
    /// Durable execution queue read for status.
    queue: VerifierExecutionQueue,
}

impl<'a> VerificationControl<'a> {
    /// Build the control plane over this process's state.
    pub(crate) fn new(state: &'a AppState) -> Self {
        Self {
            state,
            queue: VerifierExecutionQueue::default(),
        }
    }

    /// Read one binding's identities, activity gate, readiness, and cursor.
    ///
    /// Authorizes and audits `cards:read` standalone, then reads under the
    /// caller's tenant.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without `cards:read`,
    /// [`WyrdError::VerificationBindingNotFound`] when the tenant has no such
    /// binding, and a registry unavailability error when the read fails.
    pub(crate) async fn get_binding(
        &self,
        caller: &Caller,
        binding_id: BindingId,
    ) -> Result<VerificationBindingStatus, WyrdError> {
        let resource = format!("verification.binding:{binding_id}");
        audit::authorize(
            self.state,
            caller,
            &Permission::card_read(),
            GET_BINDING,
            &resource,
        )?;
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let status = self
            .queue
            .binding_status(&mut conn, binding_id)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        status.ok_or_else(|| WyrdError::VerificationBindingNotFound {
            message: "no verification binding with this ID in the caller's tenant".to_owned(),
            details: serde_json::json!({ "binding_id": binding_id }),
        })
    }

    /// Read one execution's status, dispatches, and compact result once
    /// visible.
    ///
    /// Reads the execution as [`Self::retained`](VerificationControl::retained)
    /// does, for direct and queued work alike and whether or not its queue
    /// row remains, authorizing `verifier:read` on its exact Verifier. A
    /// direct execution reads as completed once its published result is
    /// visible, with that result. A queued execution's status, error, and
    /// result come from the accepted state: a selected
    /// outcome is read back from its result records under the result
    /// identity the state selected, with the Verifier and subject the state
    /// recorded, so a deleted Card or a removed queue row changes nothing; a
    /// recorded failure answers its status and error. A selected outcome
    /// answers the queue's status until its queue row commits completion
    /// with the dispatches; otherwise only unfinished work answers the
    /// queue's status. Dispatches and a group execution's source
    /// selection are read from the queue row and the input record. Once the
    /// queue row is gone, a `pull_request` execution's PR source, generation
    /// and members are read from its input record, so its recorded GitHub
    /// delivery is still read for its accepted revision. A result
    /// Scribe has not yet published leaves `result` absent, so the caller
    /// polls again. The result is the compact decision: its stored checks
    /// are skipped, never decoded or compiled.
    ///
    /// # Errors
    /// The errors of [`Self::retained`](VerificationControl::retained), the
    /// query error when a record read fails, and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when an execution with no
    /// queue row has no visible input record.
    pub(crate) async fn get_execution(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
    ) -> Result<VerificationExecutionState, WyrdError> {
        let retained = self
            .retained(caller, execution_id, GET_EXECUTION, Action::Read)
            .await?;
        let records = InputResolver::new(&retained.query, None);
        let identity = retained.identity();
        let mut state = match &retained.queued {
            Some(queued) => queued.state.clone(),
            None => VerificationExecutionState {
                execution_id,
                status: VerificationExecutionStatus::Running,
                error: None,
                result: None,
                dispatches: Vec::new(),
                group_id: identity.and_then(|identity| identity.group_id.clone()),
                owner_card_uid: identity.and_then(|identity| identity.owner_card_uid.clone()),
                group: None,
                pull_request: None,
                waiting: std::collections::BTreeSet::new(),
                approvals: Vec::new(),
                input_waits: Vec::new(),
                github_delivery: None,
            },
        };
        state.status = retained.status();
        state.waiting = retained.waiting();
        state.approvals = retained.approvals();
        state.input_waits = retained.input_waits();
        let grouped = state.group_id.is_some() && state.owner_card_uid.is_some();
        let queue_free = retained.queued.is_none() && retained.direct.is_none();
        let record = if grouped || queue_free {
            records.record(execution_id).await?
        } else {
            None
        };
        if queue_free {
            // With no queue row, the input record Scribe acknowledged before
            // queueing is the one retained source of the PR association.
            let record = record
                .as_ref()
                .ok_or(BifrostError::QueryVisibilityUnavailable)?;
            state.pull_request = record.pull_request()?;
        }
        if state.pull_request.is_some() {
            let recorded = GithubDeliveries::new(self.state, caller.data_tenant_id)
                .recorded(&records, execution_id, retained.revision, state.status)
                .await?;
            state.github_delivery = Some(recorded.unwrap_or(GithubDelivery {
                status: GithubDeliveryStatus::Pending,
                reason: None,
                problems: Vec::new(),
            }));
        }
        if let Some(failure) = &retained.state.failure {
            state.error = Some(failure.error.clone());
        } else if let Some((_, error)) = &retained.settled {
            state.error.clone_from(error);
        }
        if grouped {
            state.group = match &record {
                Some(record) => record.group()?.map(|selector| selector.snapshot()),
                None => None,
            };
        }
        let (Some(result_id), Some(identity)) = (retained.result_id(), identity) else {
            return Ok(state);
        };
        state.result =
            records
                .result(result_id)
                .await?
                .map(|(run_id, outcome)| VerificationResult {
                    execution_id,
                    run_id,
                    verifier: identity.verifier.clone(),
                    subject: identity.subject.clone(),
                    outcome,
                    deployment_environment: identity.deployment_environment.clone(),
                });
        if let Some(result) = &mut state.result {
            crate::components::cards::requirements::restore_statements(
                self.state,
                caller,
                result.outcome.requirements.iter_mut().collect(),
            )
            .await?;
        }
        Ok(state)
    }

    /// Read what one completed execution ran and how it judged.
    ///
    /// The same authority, tenancy, and selected result as
    /// [`get_execution`](Self::get_execution), audited as its own read: the
    /// retained records decode in their authored form, so no Prompt is
    /// compiled, rendered, or executed and nothing is rejudged.
    ///
    /// # Errors
    /// The errors of [`Self::retained`](VerificationControl::retained), the
    /// query error when a record read fails, and
    /// [`WyrdError::VerificationExecutionNotFound`] unless complete details
    /// are visible: an execution without a selected result, or one whose
    /// records are not yet or no longer readable.
    pub(crate) async fn get_execution_details(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
    ) -> Result<VerificationDetails, WyrdError> {
        let retained = self
            .retained(caller, execution_id, GET_EXECUTION_DETAILS, Action::Read)
            .await?;
        let records = InputResolver::new(&retained.query, None);
        let (Some(result_id), Some(identity)) = (retained.result_id(), retained.identity()) else {
            return Err(execution_not_found(execution_id));
        };
        let (run_id, mut outcome) = records
            .result::<OutcomeDetails>(result_id)
            .await?
            .ok_or_else(|| execution_not_found(execution_id))?;
        crate::components::cards::requirements::restore_statements(
            self.state,
            caller,
            outcome
                .requirements
                .iter_mut()
                .map(|item| &mut item.result)
                .collect(),
        )
        .await?;
        Ok(VerificationDetails {
            execution_id,
            run_id,
            verifier: identity.verifier.clone(),
            subject: identity.subject.clone(),
            deployment_environment: identity.deployment_environment.clone(),
            review: Some(
                self.inspect_review(caller, &identity.verifier, &outcome)
                    .await,
            ),
            outcome,
        })
    }

    /// The code review report `outcome`'s final steps hold, selected
    /// against the executed Verifier's own declarations, and where its
    /// extraction retains each finding anchor; unavailable when the
    /// definition is, as [`Self::select_review`] reads it.
    async fn inspect_review(
        &self,
        caller: &Caller,
        verifier: &CardRef,
        outcome: &OutcomeDetails,
    ) -> ReviewInspection {
        let Some(selection) = self.select_review(caller, verifier, outcome).await else {
            return ReviewInspection::Unavailable {
                reason: InspectionUnavailableReason::DefinitionUnavailable,
            };
        };
        ReviewInspection::of(&selection, |report| {
            let extraction = retained_extraction(&outcome.steps);
            inspect(
                report,
                extraction
                    .as_ref()
                    .map(|(step, extraction)| (*step, extraction)),
            )
        })
    }

    /// The code review report `outcome`'s final steps hold, selected
    /// against the executed Verifier's own declarations, without placing
    /// any anchor; `None` when the definition cannot be read.
    ///
    /// The Verifier is read by its trusted executed identity with no
    /// permission check of its own: the caller already reads the execution,
    /// and the definition only says which steps fan out; nothing of it is
    /// returned. A definition that cannot be read makes the selection
    /// unavailable rather than failing the read.
    async fn select_review(
        &self,
        caller: &Caller,
        verifier: &CardRef,
        outcome: &OutcomeDetails,
    ) -> Option<ReportSelection> {
        let uid = verifier.uid.as_ref()?;
        let read = async {
            let mut conn = self
                .state
                .registry_tenant_conn(caller.data_tenant_id)
                .await?;
            let row = get_card_for_reconciliation(&mut conn, uid).await?;
            conn.commit().await.map_err(registry_db_error)?;
            Ok::<_, WyrdError>(row.spec)
        };
        match read.await {
            Ok(Spec::Verifier(spec)) => Some(select_report(&spec, &outcome.steps)),
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(%error, "the executed Verifier definition is unreadable");
                None
            }
        }
    }

    /// Plan uploads of the caller's evidence files that are not completed
    /// File uploads.
    ///
    /// Admits and audits any `verifier:run` grant, refuses a file or request
    /// larger than the Deployment limits, and opens one shared storage upload
    /// session for each digest the tenant's inventory holds no completed File
    /// upload of that size for. A Card file of identical content does not
    /// qualify. The bytes go straight to tenant storage through the shared
    /// lifecycle, whose completion records the File in the inventory.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without any `verifier:run` grant,
    /// [`WyrdError::VerificationInputTooLarge`] past a limit,
    /// [`WyrdError::ServiceUnavailable`] when this process hosts no Verifier
    /// blocks, `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the
    /// inventory cannot be read now, and the storage error when an upload
    /// cannot be initialized.
    ///
    /// # Cancellation
    /// Sessions are opened one file at a time and each commits as it opens,
    /// so a later failure or cancellation leaves the earlier sessions open
    /// without returning them; the storage sweeper reclaims them on expiry.
    /// A retry opens new, independent sessions and never revokes them.
    pub(crate) async fn evidence(
        &self,
        caller: &Caller,
        request: &EvidencePlanRequest,
    ) -> Result<EvidencePlanResponse, WyrdError> {
        let limits = *self.blocks()?.limits();
        self.authorize_evidence(caller, EVIDENCE, "verification.evidence")?;
        let total: u64 = request.files.iter().map(|file| file.size_bytes).sum();
        if let Some(file) = request
            .files
            .iter()
            .find(|file| file.size_bytes > limits.file_max_bytes)
        {
            return Err(WyrdError::VerificationInputTooLarge {
                message: format!(
                    "evidence files may be at most {} bytes",
                    limits.file_max_bytes
                ),
                details: serde_json::json!({ "sha256": file.sha256, "max_bytes": limits.file_max_bytes }),
            });
        }
        if total > limits.files_max_bytes {
            return Err(WyrdError::VerificationInputTooLarge {
                message: format!(
                    "one request's evidence may be at most {} bytes",
                    limits.files_max_bytes
                ),
                details: serde_json::json!({ "max_bytes": limits.files_max_bytes }),
            });
        }
        let inventory = ObjectInventory::new(self.state);
        let mut uploads = Vec::new();
        for file in &request.files {
            if inventory
                .file_object(caller.data_tenant_id, &file.sha256, file.size_bytes)
                .await?
                .is_some()
            {
                continue;
            }
            if uploads.is_empty() {
                self.state
                    .admit(
                        caller.data_tenant_id,
                        &[wyrd_spec::tenant_policy::BudgetedResource::ObjectStorage],
                    )
                    .await?;
            }
            let init = wyrd_storage::service::file_upload_init(
                &self.state.storage,
                self.state.postgres.wyrd(),
                &storage_caller(caller),
                &file.sha256,
                file.size_bytes,
            )
            .await?;
            uploads.push(EvidenceUpload {
                sha256: file.sha256,
                upload_id: init.upload_id,
                plan: init.plan,
            });
        }
        Ok(EvidencePlanResponse { uploads })
    }

    /// Execute one exact Verifier over supplied evidence and return its
    /// result.
    ///
    /// Evaluates `verifier:run` on the requested Verifier UID, then resolves
    /// both Cards in the caller's tenant; an unknown, inactive, or
    /// foreign-tenant Card is not found, and a Window (drift) Verifier is
    /// refused because only its schedule judges a window. The engine runs
    /// the hosted blocks as the caller, executed by the tenant SYSTEM
    /// principal, under one deadline: the Deployment `verify_timeout` after
    /// the request's `arrival`, bounding the target lookup, every capacity
    /// wait, and the engine alike. Permission blocks;
    /// audit does not: the single allow or deny decision is staged on
    /// [`AppState::scribe_outbox`]. The pinned inputs (never queueing work)
    /// and the result are staged there too; nothing is written to Postgres
    /// and no Operator fires. Dropping the future cancels the execution. An
    /// HTTP caller passes its [`EdgeTimer`], handed off once the target is
    /// resolved so the deadline, not the generic edge timeout, governs the
    /// engine; MCP passes `None`. The execution's profile starts at the HTTP
    /// `arrival` (or now, for MCP) and is emitted once under the outcome
    /// label after the result is staged, so its overhead covers admission,
    /// load, engine bookkeeping, and staging less the Verifier blocks.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationWrongTarget`] on a target that does
    /// not run direct work, [`WyrdError::PermissionDeniedRbac`] without
    /// `verifier:run` on the Verifier,
    /// [`WyrdError::VerificationTargetNotFound`] for an
    /// unknown, inactive, or non-Verifier target, and
    /// [`WyrdError::VerificationInputUnsupported`] for a Window Verifier, each
    /// only to a caller holding `verifier:run` somewhere (any other caller is
    /// refused with [`WyrdError::PermissionDeniedRbac`]),
    /// [`WyrdError::VerificationInputInvalid`] for evidence that does not
    /// conform to the Verifier's input slots,
    /// [`WyrdError::VerificationInputTooLarge`] for evidence past a slot or
    /// combined input-file limit,
    /// [`WyrdError::VerificationExecutionTimedOut`] past the deadline, also
    /// when a capacity wait is what reached it,
    /// [`WyrdError::ServiceUnavailable`] when this process hosts no Verifier
    /// blocks, every direct execution slot is in use, a block is refused its
    /// direct lane's capacity (a Python worker or a workspace), or evidence
    /// metadata cannot be read now, a registry unavailability error when a read fails, the Verifier's planning
    /// refusal, and [`WyrdError::VerificationStagingFull`] when the Scribe
    /// outbox cannot reserve the inputs and result slots, before anything
    /// is staged or the engine runs.
    #[tracing::instrument(
        name = "verification.execute",
        skip_all,
        fields(execution_id, mode = "direct", outcome)
    )]
    pub(crate) async fn execute(
        &self,
        caller: &Caller,
        authenticated: &AuthenticatedPrincipal,
        request: VerificationRequest,
        edge_timer: Option<&EdgeTimer>,
        arrival: Option<RequestArrival>,
    ) -> Result<VerificationResult, WyrdError> {
        self.state.settings.role.require_direct(EXECUTE)?;
        let arrived = arrival.map_or_else(std::time::Instant::now, RequestArrival::instant);
        let telemetry = ExecutionTelemetry::start(ExecutionMode::Direct, Some(arrived));
        let (label, result) = self
            .run_direct(
                caller,
                authenticated,
                request,
                edge_timer,
                &telemetry,
                tokio::time::Instant::from_std(arrived),
            )
            .await;
        tracing::Span::current().record("outcome", label);
        telemetry.finish(label, label != "completed");
        result
    }

    /// The body of [`execute`](Self::execute), timed by `telemetry`: admit,
    /// load, run the engine, and stage, all within `verify_timeout` of
    /// `arrived`. Returns the outcome label the
    /// profile is emitted under beside the result; a request refused before
    /// the engine ran is `refused`, or `unavailable` when this process hosts
    /// no Verifier blocks.
    ///
    /// # Errors
    /// The returned result carries every refusal [`execute`](Self::execute)
    /// documents: subject admission and staging capacity before the target
    /// loads, then target, environment, engine, deadline, and staging
    /// failures, each paired with its outcome label.
    async fn run_direct(
        &self,
        caller: &Caller,
        authenticated: &AuthenticatedPrincipal,
        mut request: VerificationRequest,
        edge_timer: Option<&EdgeTimer>,
        telemetry: &ExecutionTelemetry,
        arrived: tokio::time::Instant,
    ) -> (&'static str, Result<VerificationResult, WyrdError>) {
        let blocks = match self.blocks() {
            Ok(blocks) => blocks,
            Err(error) => return ("unavailable", Err(error)),
        };
        let timeout = blocks.limits().verify_timeout;
        let deadline = arrived + timeout;
        let timed_out = || {
            (
                "timed_out",
                Err(WyrdError::VerificationExecutionTimedOut {
                    message: "the Verifier exceeded the direct execution deadline".to_owned(),
                    details: serde_json::json!({ "deadline_seconds": timeout.as_secs() }),
                }),
            )
        };
        let execution_id = ExecutionId::new_v7();
        tracing::Span::current().record("execution_id", tracing::field::display(execution_id));
        let resource = format!(
            "verifier:{}/subject:{}/execution:{execution_id}",
            request.verifier_card_uid, request.card_uid
        );
        if let Err(error) = environment_tag(&request) {
            return ("refused", Err(error));
        }
        // The exact Verifier's family scopes `verifier:run`, so the target
        // resolves first: a warm hit is memory only, a miss one statement.
        let target = match tokio::time::timeout_at(
            deadline,
            telemetry.phase(
                Phase::Load,
                self.resolve(caller, &request)
                    .instrument(tracing::debug_span!("verification.load")),
            ),
        )
        .await
        {
            Ok(Ok(target)) => target,
            // As enqueue does, a target that does not resolve reveals its
            // reason only to a caller holding run authority somewhere; any
            // other caller is refused exactly as at a registered target.
            Ok(Err(error)) => {
                let admitted = self.authorize_verifier(
                    caller,
                    Permission::verifier_run_any(),
                    EXECUTE,
                    &resource,
                );
                return ("refused", Err(admitted.err().unwrap_or(error)));
            }
            Err(_) => return timed_out(),
        };
        let verifier_scope =
            CardPermissionScope::exact(&target.verifier, request.verifier_card_uid.clone());
        let admitted = telemetry.time(Phase::Admit, || {
            self.authorize_verifier(
                caller,
                Permission::verifier_run(verifier_scope.clone()),
                EXECUTE,
                &resource,
            )?;
            // The inputs and result rows, reserved before any work is done.
            self.state
                .bifrost
                .scribe_outbox()
                .reserve(2)
                .map_err(staging_full)
        });
        let staged = match admitted {
            Ok(staged) => staged,
            Err(error) => return ("refused", Err(error)),
        };
        // Results and pinned inputs are Bifrost rows staged on the outbox.
        // A cold policy read spends the same arrival deadline.
        match tokio::time::timeout_at(
            deadline,
            self.state.admit(
                caller.data_tenant_id,
                &[wyrd_spec::tenant_policy::BudgetedResource::BifrostIngress],
            ),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return ("refused", Err(error)),
            Err(_) => return timed_out(),
        }
        let Some(_admitted) = blocks.admit_direct() else {
            return (
                "unavailable",
                Err(WyrdError::ServiceUnavailable {
                    message: "every direct verification execution slot is in use".to_owned(),
                    details: serde_json::json!({ "reason": "direct_executions" }),
                }),
            );
        };
        if let Some(edge_timer) = edge_timer {
            edge_timer.hand_off();
        }
        let Some(system) = target.system_principal else {
            return (
                "errored",
                Err(WyrdError::internal(
                    "the tenant has no active SYSTEM principal to execute the Verifier",
                )),
            );
        };
        let compiled = match tokio::time::timeout_at(
            deadline,
            crate::components::cards::requirements::compile_for_execution(
                self.state,
                caller,
                &target.spec,
            ),
        )
        .await
        {
            Ok(Ok(compiled)) => compiled,
            Ok(Err(error)) => return ("refused", Err(error)),
            Err(_) => return timed_out(),
        };
        let execution_spec = compiled.as_ref().map_or_else(
            || Arc::clone(&target.spec),
            |compiled| Arc::new(compiled.spec.clone()),
        );
        let executor = caller.clone().executed_by_system(system);
        let started_at = Utc::now();
        // The Verifier's own `limits.timeout_seconds` only lowers the
        // deadline fixed at arrival.
        let deadline = target
            .spec
            .limits
            .as_ref()
            .and_then(|limits| limits.timeout_seconds)
            .map(|seconds| std::time::Duration::from_secs(u64::from(seconds)))
            .map_or(deadline, |limit| deadline.min(arrived + limit));
        let owner = wyrd_runtime::owning_root(&caller.principal, &caller.delegation_chain);
        let engine = telemetry.time(Phase::Setup, || {
            blocks.engine(
                self.state,
                Execution {
                    suppress_gateway_payload: compiled.is_some(),
                    caller: &executor,
                    verifier: &verifier_scope,
                    routes: &request.execution_route_overrides,
                    subject: GatewayCallContext {
                        workload_card_uid: owner.cloned(),
                        subject_card_uid: Some(request.card_uid.clone()),
                        run_id: request.run_id.clone(),
                        deployment_environment: request.deployment_environment.clone(),
                    },
                    defer_unlanded_traces: false,
                    drift: DriftChecks::new(None, BTreeMap::new(), BTreeMap::new()),
                    clock: telemetry.clock(),
                    envelopes: telemetry.envelopes(),
                    execution: None,
                    mode: ExecutionMode::Direct,
                    pull_request: None,
                },
            )
        });
        let ran = telemetry
            .phase(
                Phase::Engine,
                crate::verification::hosted::blocks::as_one_operation(
                    self.state,
                    caller.data_tenant_id,
                    None,
                    engine.run(
                        execution_spec,
                        std::mem::take(&mut request.inputs),
                        deadline,
                    ),
                ),
            )
            .instrument(tracing::debug_span!("verification.engine"))
            .await;
        let retained = match ran {
            Ok(outcome) => outcome,
            Err(EngineError::DeadlineExceeded) => return timed_out(),
            // A capacity wait bounded by the deadline that ends with it is
            // the deadline's expiry, not a refusal the caller should retry.
            Err(EngineError::Busy(_)) if tokio::time::Instant::now() >= deadline => {
                return timed_out();
            }
            Err(EngineError::Plan(error)) => return ("errored", Err(error)),
            Err(EngineError::Busy(reason)) => {
                return (
                    "unavailable",
                    Err(WyrdError::ServiceUnavailable {
                        message: "the verification runtime has no capacity for this Verifier now"
                            .to_owned(),
                        details: serde_json::json!({ "reason": reason }),
                    }),
                );
            }
            Err(EngineError::InputInvalid(reason)) => {
                return (
                    "refused",
                    Err(WyrdError::VerificationInputInvalid {
                        message: reason.clone(),
                        details: serde_json::json!({ "reason": reason }),
                    }),
                );
            }
            Err(EngineError::InputTooLarge(reason)) => {
                return (
                    "refused",
                    Err(WyrdError::VerificationInputTooLarge {
                        message: reason.clone(),
                        details: serde_json::json!({ "reason": reason }),
                    }),
                );
            }
            Err(EngineError::DefinitionUnavailable(reason)) => {
                return ("errored", Err(WyrdError::registry_card_not_found(reason)));
            }
            Err(EngineError::EvidenceUnavailable(reason)) => {
                return (
                    "unavailable",
                    Err(WyrdError::ServiceUnavailable {
                        message: "the verification evidence cannot be admitted now".to_owned(),
                        details: serde_json::json!({ "reason": reason }),
                    }),
                );
            }
            Err(error) => return ("errored", Err(WyrdError::internal(error.to_string()))),
        };
        // Keep the step buffers admitted through staging and compaction.
        let mut outcome = retained.value;
        if let Err(error) = crate::components::cards::requirements::attach_lineage(
            &mut outcome,
            compiled.as_ref(),
            &target.verifier,
            Some(&target.subject),
            execution_id,
            &request.execution_route_overrides,
        ) {
            return ("errored", Err(error));
        }
        if let Some(compiled) = &compiled {
            // The engine may have waited on hosted work. Refresh the token's
            // authority and verify the exact sources before releasing data.
            let recheck = async {
                let principal = self
                    .state
                    .auth
                    .authority
                    .authorize(
                        self.state.postgres.wyrd(),
                        &authenticated.clone().into_verified(),
                    )
                    .await?;
                let current = Caller {
                    principal,
                    ..caller.clone()
                };
                self.authorize_verifier(
                    &current,
                    Permission::verifier_run(verifier_scope.clone()),
                    EXECUTE,
                    &resource,
                )?;
                crate::components::cards::requirements::authorize_compiled_requirements(
                    self.state, &current, compiled,
                )
                .await
            };
            match tokio::time::timeout_at(deadline, recheck).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return ("refused", Err(error)),
                Err(_) => return timed_out(),
            }
        }
        // The engine returned the one evidence copy it ran on. The caller's
        // declarations become the input record; the slots the engine added,
        // which no Verifier declares, stay with the outcome, whose output
        // record keeps each one's exact original. The compact result
        // carries no evidence.
        let (declared, added) = std::mem::take(&mut outcome.evidence)
            .into_iter()
            .partition(|(slot, _)| target.spec.inputs.contains_key(slot));
        (request.inputs, outcome.evidence) = (declared, added);
        telemetry.time(Phase::Stage, || {
            Self::stage_direct(
                &staged,
                caller,
                execution_id,
                &request,
                &target,
                &outcome,
                started_at,
            );
        });
        if let Some(compiled) = &compiled {
            // Match the retained public projection before returning a direct
            // result. Native values remain in the staged execution above.
            crate::components::cards::requirements::redact_output(&mut outcome);
            let statements = compiled
                .lineage
                .iter()
                .map(|source| ((&source.id, source.step.as_ref()), &source.rule.statement))
                .collect::<std::collections::HashMap<_, _>>();
            for item in &mut outcome.requirements {
                if let Some(statement) =
                    statements.get(&(&item.result.id, item.result.step.as_ref()))
                {
                    item.result.statement.clone_from(statement);
                }
            }
        }
        (
            "completed",
            Ok(VerificationResult {
                execution_id,
                run_id: request.run_id.clone(),
                verifier: target.verifier.clone(),
                subject: target.subject.clone(),
                outcome: outcome.compact(),
                deployment_environment: request.deployment_environment.clone(),
            }),
        )
    }

    /// Stage one background execution and return its identity.
    ///
    /// Evaluates `verifier:run` on the requested Verifier UID, assigns the
    /// execution ID (derived from `key` and the canonical request when keyed,
    /// so identical retries share it), and stages the pinned inputs marked
    /// `queue_execution` on the Scribe outbox with the [`Submission`]. Once
    /// Scribe acknowledges the inputs, the submission is queued through the
    /// batched writer, which decides replay, conflict, and refusal. This
    /// returns only after that writer commits, so an acknowledged execution
    /// is recoverable: a matching retry under the same key returns the
    /// original execution. The handler itself reads and writes no Postgres.
    /// The execution runs as the caller, never as a binding owner. The
    /// request's span and the caller's own sampled flag become the
    /// execution's [`Cause`], which its attempts link to.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationWrongTarget`] on a target that does
    /// not run queued work, [`WyrdError::PermissionDeniedRbac`] without
    /// `verifier:run` on the Verifier, [`WyrdError::VerificationInputTooLarge`]
    /// for inputs past a Variant limit, `WYRD_SPEC_400_VALIDATION` for an empty
    /// `deployment_environment`, [`WyrdError::ServiceUnavailable`] when this
    /// process hosts no Verifier queue or the submission was lost before its
    /// admission committed, [`WyrdError::RegistryIdempotencyConflict`] when
    /// the key already names a different request, and
    /// [`WyrdError::VerificationStagingFull`] when the submission or Scribe
    /// outbox cannot reserve its slot, before any input is staged.
    pub(crate) async fn enqueue(
        &self,
        caller: &Caller,
        request: VerificationRequest,
        key: Option<&IdempotencyKey>,
    ) -> Result<EnqueueVerificationResponse, WyrdError> {
        self.state.settings.role.require_queued(ENQUEUE)?;
        let submissions = self
            .state
            .bifrost
            .scribe_outbox()
            .sink()
            .reaches_scribe()
            .then_some(self.state.verification.submissions())
            .ok_or_else(Self::unavailable)?;
        let resource = format!(
            "verifier:{}/subject:{}",
            request.verifier_card_uid, request.card_uid
        );
        // The exact Verifier's family scopes `verifier:run`; a warm target is
        // memory only. A target that does not resolve is refused by
        // acceptance with its own reason, so only an operation-level grant is
        // required to learn it.
        let target = self
            .state
            .verification
            .verifier_cards()
            .resolve(
                Db::Pool(self.state.postgres.wyrd()),
                caller.data_tenant_id,
                &request.verifier_card_uid,
                &request.card_uid,
            )
            .await
            .map_err(registry_db_error)?;
        let subject = target
            .as_ref()
            .ok()
            .map(|target| CardPermissionScope::exact(&target.subject, request.card_uid.clone()));
        let required = match &target {
            Ok(target) => Permission::verifier_run(CardPermissionScope::exact(
                &target.verifier,
                request.verifier_card_uid.clone(),
            )),
            Err(_) => Permission::verifier_run_any(),
        };
        self.authorize_verifier(caller, required, ENQUEUE, &resource)?;
        environment_tag(&request)?;
        if let Ok(target) = &target {
            // Validate the complete pinned selection before persisting any input.
            // The worker repeats this check against the authority it executes as.
            crate::components::cards::requirements::compile_for_execution(
                self.state,
                caller,
                &target.spec,
            )
            .await?;
        }
        self.state
            .admit(
                caller.data_tenant_id,
                &[wyrd_spec::tenant_policy::BudgetedResource::BifrostIngress],
            )
            .await?;
        let cause = wyrd_telemetry::current_context().and_then(|context| {
            Some(Cause {
                trace_id: TraceId::from_hex(&context.trace_id).ok()?,
                span_id: SpanId::from_hex(&context.span_id).ok()?,
                sampled: wyrd_telemetry::caller_sampled(),
            })
        });
        let submission = Submission::new(
            caller.data_tenant_id,
            AcceptedAuthority::new(&caller.principal, &caller.delegation_chain)?,
            request,
            cause,
            key.map(|key| key.as_str().to_owned()),
        )
        .map_err(|error| {
            WyrdError::internal(format!("the request cannot be canonicalized: {error}"))
        })?;
        let now = Utc::now();
        let row = ResultPayloadBuilder::new(
            ResultRun {
                execution_id: submission.execution_id,
                run_id: submission.request.run_id.as_ref(),
                // The inputs row records no Verifier version.
                verifier_version: "",
                card_uid: &submission.request.card_uid,
                subject: subject.as_ref(),
                owner_card_uid: wyrd_runtime::owning_root(
                    &caller.principal,
                    &caller.delegation_chain,
                ),
                group_id: submission.request.group_id.as_ref(),
                deployment_environment: submission.request.deployment_environment.as_deref(),
                binding_id: None,
                trigger: None,
                window: None,
            },
            &submission.request.verifier_card_uid,
            now,
            now,
        )
        .inputs(InputRecord::Submitted(&submission))
        .map_err(|error| payload_error(&error))?;
        // The staged row is the one store of the submission's values; the
        // acknowledged handoff carries only its coordination identity.
        let mut submission = submission;
        std::mem::take(&mut submission.request.inputs);
        std::mem::take(&mut submission.request.execution_route_overrides);
        let queued = submissions.reserve(1).map_err(staging_full)?;
        let staged = self
            .state
            .bifrost
            .scribe_outbox()
            .reserve(1)
            .map_err(staging_full)?;
        let execution_id = submission.execution_id;
        let (reply, admitted) = AdmissionReply::channel();
        staged.stage(
            caller.data_tenant_id,
            ScribeWrite::ExecutionInputs {
                row,
                attribution: caller.attribution(),
                queued: Some((
                    queued,
                    Box::new(Queued {
                        admission: Admission::Submitted(submission),
                        claim: None,
                        reply: Some(reply),
                    }),
                )),
            },
        );
        match admitted.await {
            Ok(SubmissionOutcome::Accepted | SubmissionOutcome::Refused(_)) => {
                Ok(EnqueueVerificationResponse { execution_id })
            }
            Ok(SubmissionOutcome::Replayed(original)) => Ok(EnqueueVerificationResponse {
                execution_id: original,
            }),
            Ok(SubmissionOutcome::Conflict { original }) => {
                Err(WyrdError::RegistryIdempotencyConflict {
                    message: "this Idempotency-Key already names a different verification request"
                        .to_owned(),
                    details: serde_json::json!({ "execution_id": original }),
                })
            }
            Err(_lost) => Err(WyrdError::ServiceUnavailable {
                message: "the submission was not admitted; retry with the same Idempotency-Key"
                    .to_owned(),
                details: serde_json::json!({ "retry_after_seconds": STAGING_RETRY_AFTER_SECONDS }),
            }),
        }
    }

    /// Stage a completed direct execution's inputs and result on the Scribe
    /// outbox.
    ///
    /// Both rows are staged on the slots `staged` reserved before the
    /// execution ran. The payload mints its own result identity, spans
    /// `started_at` to now, and correlates with the execution through
    /// `execution_id`. Its rows name the subject
    /// as `subject_card_uid` and the exact Verifier as `verifier_card_uid`, are
    /// attributed to the caller, carry the caller's application Run, group,
    /// and authenticated owner Service, and have no binding or Trigger. The inputs row never queues work. The
    /// verdict is already decided, so an unbuildable payload is logged and
    /// not recorded.
    fn stage_direct(
        staged: &Reservation<ScribeSink>,
        caller: &Caller,
        execution_id: ExecutionId,
        request: &VerificationRequest,
        target: &Target,
        outcome: &ExecutedOutcome,
        started_at: chrono::DateTime<Utc>,
    ) {
        let verifier_version = target.verifier.version.to_string();
        let subject = CardPermissionScope::exact(&target.subject, request.card_uid.clone());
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
                staged.stage(
                    caller.data_tenant_id,
                    ScribeWrite::ExecutionInputs {
                        row,
                        attribution: caller.attribution(),
                        queued: None,
                    },
                );
                staged.stage(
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
    }

    /// Resolve a direct execution's target through
    /// [`VerifierCardCache::resolve_direct`](crate::verification::cache::VerifierCardCache::resolve_direct).
    ///
    /// A direct hit costs no IO and no eligibility check: only a target
    /// [`direct_eligibility`] admitted on its miss is cached for direct use.
    /// A miss reads both Cards, the Verifier's readiness, and the tenant
    /// SYSTEM principal in one autocommit statement that binds the caller's
    /// tenant for RLS, so a Card of another tenant is invisible. A Verifier
    /// whose baseline is not ready judges a scheduled window, so it is
    /// registered queued-only and refused the same way.
    ///
    /// # Errors
    /// Returns a registry error when the read fails,
    /// [`WyrdError::VerificationInputUnsupported`] for a queued-only Verifier, and
    /// [`WyrdError::VerificationTargetNotFound`] for any other refused target.
    async fn resolve(
        &self,
        caller: &Caller,
        request: &VerificationRequest,
    ) -> Result<Arc<Target>, WyrdError> {
        let verifier = &request.verifier_card_uid;
        self.state
            .verification
            .verifier_cards()
            .resolve_direct(
                self.state.postgres.wyrd(),
                caller.data_tenant_id,
                verifier,
                &request.card_uid,
                |resolved| match resolved {
                    Ok(target) => direct_eligibility(verifier, &target.spec).map(|()| target),
                    Err(EnqueueRefusal::NotReady(VerifierReadiness::BaselineNotReady)) => {
                        Err(queue_only_refusal(verifier))
                    }
                    Err(_) => Err(WyrdError::VerificationTargetNotFound {
                        message:
                            "no active Verifier and subject Card with these UIDs in the caller's tenant"
                                .to_owned(),
                        details: serde_json::json!({
                            "verifier_card_uid": request.verifier_card_uid,
                            "card_uid": request.card_uid,
                        }),
                    }),
                },
            )
            .await
            .map_err(registry_db_error)?
    }

    /// The process's hosted Verifier blocks.
    ///
    /// # Errors
    /// Returns [`WyrdError::ServiceUnavailable`] when this process composed
    /// none.
    fn blocks(&self) -> Result<&HostedBlocks, WyrdError> {
        self.state
            .verification
            .blocks()
            .map(Arc::as_ref)
            .ok_or_else(Self::unavailable)
    }

    /// The refusal of a process that hosts no verification runtime.
    fn unavailable() -> WyrdError {
        WyrdError::ServiceUnavailable {
            message: "this server process does not host Verifier execution".to_owned(),
            details: serde_json::json!({}),
        }
    }

    /// Evaluate `required`, `verifier:run` at one exact Verifier scope, for
    /// `operation` and stage the single allow or deny decision without
    /// waiting for its commit.
    ///
    /// Direct and queued work admit, and deferred evidence publishes, through
    /// here, before anything is reserved or staged. The decision is RBAC
    /// alone: a request's Card scope attributes what it writes and never
    /// authorizes it.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] when RBAC refuses the
    /// Verifier.
    fn authorize_verifier(
        &self,
        caller: &Caller,
        required: Permission,
        operation: &str,
        resource: &str,
    ) -> Result<(), WyrdError> {
        let decision = self
            .state
            .auth
            .permission_check
            .check(&caller.principal, &required)
            .into_result()
            .map_err(permission_deny_reason_to_wyrd);
        let outcome = if decision.is_ok() {
            AuditOutcome::Allowed
        } else {
            AuditOutcome::Denied
        };
        self.state.bifrost.scribe_outbox().stage(
            caller.data_tenant_id,
            audit::audit_event(caller, operation, resource, &required.to_string(), outcome),
        );
        decision
    }

    /// Admit evidence staging for `operation` on `resource` and stage the
    /// single allow or deny decision without waiting for its commit.
    ///
    /// Staging selects no Verifier and cannot execute one, so any
    /// `verifier:run` grant admits it, including one scoped to a single
    /// Verifier UID. Planning and every shared storage operation on a File
    /// upload session are admitted this way. The exact Verifier is
    /// authorized later by [`Self::authorize_verifier`] when execute or enqueue
    /// names it.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] when the caller holds no
    /// `verifier:run` grant of any scope.
    pub(crate) fn authorize_evidence(
        &self,
        caller: &Caller,
        operation: &str,
        resource: &str,
    ) -> Result<(), WyrdError> {
        let required = Permission::verifier_run_any();
        let allowed = caller
            .principal
            .effective_permissions
            .covers_operation(&Resource::Verifier, &Action::Run);
        let outcome = if allowed {
            AuditOutcome::Allowed
        } else {
            AuditOutcome::Denied
        };
        self.state.bifrost.scribe_outbox().stage(
            caller.data_tenant_id,
            audit::audit_event(caller, operation, resource, &required.to_string(), outcome),
        );
        if allowed {
            Ok(())
        } else {
            Err(WyrdError::PermissionDeniedRbac {
                message: format!(
                    "principal {} lacks any verifier:run grant",
                    caller.principal.id
                ),
                details: serde_json::json!({ "required": required, "principal": caller.principal.id.to_string() }),
            })
        }
    }

    /// The record reader of an execution read: `tenant`'s SYSTEM principal
    /// granted only `bifrost.verification.execution_inputs`, `results`,
    /// `execution_outputs`, `execution_events`, `evidence`, and `approvals`,
    /// serving `caller` when one reads, or no one for background delivery.
    ///
    /// # Errors
    /// Returns a registry error when the SYSTEM principal cannot be read, and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the read authority
    /// cannot be built.
    pub(super) async fn records(
        &self,
        conn: &mut TenantConn<'_>,
        tenant: DataTenantId,
        caller: Option<&Caller>,
    ) -> Result<ScheduledQueryCaller, WyrdError> {
        let system = system_principal_id(conn)
            .await
            .map_err(registry_db_error)?
            .map(PrincipalId::new);
        let tables = [
            "execution_inputs",
            "results",
            "execution_outputs",
            "execution_events",
            "evidence",
            "approvals",
        ]
        .map(|name| TableRef::new(BifrostNamespace::Verification, name));
        let mut read = SystemReadAuthority::resolve(self.state, tenant, system, &tables)
            .await
            .map_err(|error| {
                tracing::warn!(%error, "the execution record reader is unavailable");
                WyrdError::from(BifrostError::QueryVisibilityUnavailable)
            })?;
        if let Some(caller) = caller {
            read = read.serving(&AcceptedAuthority::new(
                &caller.principal,
                &caller.delegation_chain,
            )?);
        }
        Ok(ScheduledQueryCaller::new(
            self.state.clone(),
            read.into_context(),
            CancellationToken::new(),
        ))
    }
}

/// The direct-eligibility rule, apart from any resolution or engine.
#[cfg(test)]
mod tests {
    use serde_json::json;
    use wyrd_spec::card::verifier::VerifierSpec;
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::ids::CardUid;

    use super::direct_eligibility;

    /// A Verifier registration marked `queue_only` is refused; an unmarked
    /// one is eligible.
    ///
    /// # Panics
    /// Panics when the spec does not parse or the rule decides either wrongly.
    #[test]
    fn direct_eligibility_refuses_only_queued_only_verifiers() {
        let verifier = CardUid::from_uuid(uuid::Uuid::now_v7()).expect("a v7 UUID is a Card UID");
        let ordinary: VerifierSpec = serde_json::from_value(json!({
            "inputs": { "question": { "type": "json" } },
            "requirements": [{ "id": "r", "statement": "s",
                               "check": { "kind": "assert", "path": "inputs.question",
                                          "operator": "is_not_null" } }],
        }))
        .expect("the spec parses");
        let marked = VerifierSpec {
            queue_only: true,
            ..ordinary.clone()
        };

        assert!(matches!(
            direct_eligibility(&verifier, &marked),
            Err(WyrdError::VerificationInputUnsupported { .. })
        ));
        assert!(direct_eligibility(&verifier, &ordinary).is_ok());
    }
}
