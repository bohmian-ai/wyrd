//! Verification control-plane operations shared by HTTP and MCP.
//!
//! [`VerificationControl`] is the one owner of evidence planning, direct
//! execution, background submission, execution status, and binding status.
//! Both transports hand it an authenticated [`Caller`] and typed input, so
//! authorization, audit, tenancy, idempotency, and error mapping have exactly
//! one implementation.

use std::collections::BTreeMap;
use std::sync::Arc;

use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use chrono::{DateTime, SubsecRound as _, Utc};
use tokio_util::sync::CancellationToken;
use vala_verify::DirectError;
use vala_verify_eval::Retained;
use vala_verify_history::HistoryKey;
use wyrd_runtime::outbox::OutboxFull;
use wyrd_runtime::permission::{Action, PermissionScope, Resource};
use wyrd_runtime::{AcceptedAuthority, Permission};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{CardPermissionScope, Sha256Hex};
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::envelope::Spec;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, IdempotencyKey};
use wyrd_spec::vala::api::AuditOutcome;
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::ids::{SpanId, TraceId};
use wyrd_spec::verification::execution::{
    EnqueueVerificationResponse, EvidencePlanRequest, EvidencePlanResponse, EvidenceUpload,
    OutcomeDetails, VerificationDetails, VerificationExecutionState, VerificationRequest,
    VerificationResult,
};
use wyrd_spec::verification::report::{
    InspectionUnavailableReason, ReportSelection, ReviewInspection, select_report,
};
use wyrd_spec::verification::state::ExecutionIdentity;
use wyrd_spec::verification::{
    OperatorDispatchState, VerificationBindingStatus, VerificationExecutionStatus,
    VerifierReadiness,
};
use wyrd_sql::queries::cards::get_card_for_reconciliation;
use wyrd_sql::queries::verifier_executions::{
    Admission, BindingStatus, Cause, EnqueueRefusal, Submission, SubmissionOutcome, SubmittedInput,
    VerifierExecutionQueue,
};

use crate::cache::{Db, Target};
use crate::domain_state::VerificationState;
use crate::github_delivery::{GithubDeliveries, undelivered};
use crate::groups::values::SourceReader;
use crate::history::{FrameOwner, HISTORY_TABLE};
use crate::hosted::blocks::HostedBlocks;
use crate::inputs::InputResolver;
use crate::published::EXECUTIONS_TABLE;
use crate::results::{InputRecord, ResultPayloadBuilder, ResultPayloadError, ResultRun};
use crate::submissions::{AdmissionReply, Queued};
use crate::telemetry::{ExecutionMode, ExecutionTelemetry};
use wyrd_server_auth::Caller;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_server_auth::audit;
use wyrd_server_auth::errors::permission_deny_reason_to_wyrd;
use wyrd_server_bifrost::AuthorizedQueryRunner;
use wyrd_server_foundation::registry_db_error;
use wyrd_server_github::presentation::{inspect, retained_extraction};
use wyrd_server_http::middleware::edge_timeout::EdgeTimer;
use wyrd_server_http::middleware::metrics::RequestArrival;
use wyrd_server_registry::storage::inventory::ObjectInventory;
use wyrd_server_registry::storage::routes::minting_storage_caller;

mod approvals;
mod direct;
mod evidence;
mod feedback;
mod inspection;

pub use direct::ScribeRecording;
pub(crate) use direct::{CAPACITY_WAIT, HostedEngine};
use inspection::Source;
pub(crate) use inspection::{InputDownload, Presented};

use direct::DirectCall;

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

/// Every public record table of an execution.
const RECORD_TABLES: [&str; 6] = [
    "execution_inputs",
    "results",
    "execution_outputs",
    "execution_events",
    "evidence",
    "approvals",
];

/// The two tables a selected history and its published ends are stored in.
const HISTORY_TABLES: [&str; 2] = [HISTORY_TABLE, EXECUTIONS_TABLE];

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

/// The instant an execution is admitted at, as PostgreSQL and Bifrost keep it.
pub(crate) fn admission_instant() -> DateTime<Utc> {
    Utc::now().trunc_subsecs(6)
}

/// Map a refused outbox reservation to the producer's retryable pressure.
///
/// The refusal admitted nothing, so the identical call may be retried whole
/// and a scheduled or group source stays due.
pub fn staging_full(full: OutboxFull) -> WyrdError {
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
/// Borrows the process [`VerificationState`] for its tenant connections, permission
/// checker, hosted blocks, storage, and outboxes. It holds no connection of
/// its own: each read opens one tenant transaction under forced RLS, so
/// another tenant's bindings and executions are indistinguishable from
/// absent ones. Direct execution and submission write nothing to Postgres.
pub struct VerificationControl<'a> {
    /// Server state providing tenant connections, authorization, and audit.
    state: &'a VerificationState,
    /// Durable execution queue read for status.
    queue: VerifierExecutionQueue,
}

impl<'a> VerificationControl<'a> {
    /// Build the control plane over this process's state.
    pub fn new(state: &'a VerificationState) -> Self {
        Self {
            state,
            queue: VerifierExecutionQueue::default(),
        }
    }

    /// Read one binding's identities, activity gate, readiness, and cursor.
    ///
    /// The definition needs `cards:read` on the exact owner Card version, and
    /// naming the latest execution separately needs `executions:read` on the
    /// Card that execution verified: without it `last_execution_id` is absent,
    /// as if the binding had never run. Both scopes come from the registered
    /// rows, never from the caller, and each decision is audited.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without any `cards:read`
    /// grant, before anything is read;
    /// [`WyrdError::VerificationBindingNotFound`] when the tenant has no such
    /// binding or the caller may not read its owner Card, which look the same;
    /// and a registry unavailability error when the read fails.
    pub async fn get_binding(
        &self,
        caller: &Caller,
        binding_id: BindingId,
    ) -> Result<VerificationBindingStatus, WyrdError> {
        let resource = format!("verification.binding:{binding_id}");
        let not_found = || WyrdError::VerificationBindingNotFound {
            message: "no verification binding with this ID in the caller's tenant".to_owned(),
            details: serde_json::json!({ "binding_id": binding_id }),
        };
        let authorize = |required: &Permission| {
            audit::authorize(
                &self.state.auth,
                self.state.bifrost.scribe_outbox(),
                caller,
                required,
                GET_BINDING,
                &resource,
            )
        };
        self.require_operation(
            caller,
            Resource::Cards,
            Action::Read,
            GET_BINDING,
            &resource,
        )?;
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let found = self
            .queue
            .binding_status(&mut conn, binding_id)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let BindingStatus {
            mut status,
            owner_scope,
            last_execution_scope,
        } = found.ok_or_else(not_found)?;
        authorize(&Permission::card_read().at(PermissionScope::Card(owner_scope)))
            .map_err(|_| not_found())?;
        let named = last_execution_scope
            .is_some_and(|parent| authorize(&Permission::executions_read(parent)).is_ok());
        if !named {
            status.last_execution_id = None;
        }
        Ok(status)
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
    pub async fn get_execution(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
    ) -> Result<VerificationExecutionState, WyrdError> {
        self.get_execution_pinned(caller, execution_id, None).await
    }

    /// Read one execution's status, dispatches, and compact result once
    /// visible, optionally pinning `requested_result_id` against Bifrost's
    /// retained selection (never substituting a newer or abandoned result).
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationExecutionNotFound`] when the execution
    /// does not exist or `requested_result_id` does not match its selected
    /// result, plus authorization and query errors.
    pub async fn get_execution_pinned(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        requested_result_id: Option<&str>,
    ) -> Result<VerificationExecutionState, WyrdError> {
        let retained = self
            .retained(caller, execution_id, GET_EXECUTION, Action::Read)
            .await?;
        let records = InputResolver::new(&retained.query, None);
        let identity = retained.identity();
        let summary = retained.summary.clone().unwrap_or_default();
        let selected_result_id = retained.result_id();
        if let Some(requested) = requested_result_id {
            match selected_result_id {
                Some(actual) if actual.to_string() == requested => {}
                _ => return Err(execution_not_found(execution_id)),
            }
        }
        let mut state = match &retained.queued {
            Some(queued) => queued.state.clone(),
            None => VerificationExecutionState {
                execution_id,
                result_id: None,
                verifier_card_uid: summary.verifier,
                status: VerificationExecutionStatus::Running,
                error: None,
                result: None,
                dispatches: Vec::new(),
                group_id: identity
                    .and_then(|identity| identity.group_id.clone())
                    .or(summary.group_id),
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
        if retained.dispatched() {
            state.dispatches = self.dispatches(caller, execution_id).await?;
        }
        let grouped = state.group_id.is_some() && state.owner_card_uid.is_some();
        let queue_free = retained.queued.is_none() && retained.direct.is_none();
        let recorded = matches!(retained.source, Source::Records);
        if let Source::History {
            admission: Some(admission),
            ..
        } = &retained.source
        {
            match &admission.source {
                Some(vala_verify_history::Source::PullRequest(pins)) => {
                    state.pull_request = Some(pins.clone());
                }
                Some(vala_verify_history::Source::Group(selector)) => {
                    state.group = Some(selector.snapshot());
                }
                _ => {}
            }
        }
        let record = if recorded && (grouped || queue_free) {
            records.record(execution_id).await?
        } else {
            None
        };
        if recorded && queue_free {
            // With no queue row, the input record Scribe acknowledged before
            // queueing is the one retained source of the PR association.
            let record = record
                .as_ref()
                .ok_or(BifrostError::QueryVisibilityUnavailable)?;
            state.pull_request = record.pull_request()?;
        }
        if let Source::History { delivery, .. } = &retained.source {
            state.github_delivery.clone_from(delivery);
        } else if state.pull_request.is_some() {
            let recorded = GithubDeliveries::new(self.state, caller.data_tenant_id)
                .recorded(&records, execution_id, retained.revision, state.status)
                .await?;
            state.github_delivery = Some(recorded.unwrap_or_else(undelivered));
        }
        if let Some(failure) = &retained.state.failure {
            state.error = Some(failure.error.clone());
        } else if let Some((_, error)) = &retained.settled {
            state.error.clone_from(error);
        }
        if recorded && grouped {
            state.group = match &record {
                Some(record) => record.group()?.map(|selector| selector.snapshot()),
                None => None,
            };
        }
        if let Some(identity) = identity {
            state.verifier_card_uid = identity.verifier.uid.clone();
        }
        let (Some(result_id), Some(identity)) = (selected_result_id, identity) else {
            return Ok(state);
        };
        state.result_id = Some(result_id.to_string());
        state.result = retained
            .outcome()
            .await?
            .map(|(run_id, outcome)| VerificationResult {
                execution_id,
                run_id,
                verifier: identity.verifier.clone(),
                subject: identity.subject.clone(),
                outcome,
                deployment_environment: identity.deployment_environment.clone(),
            });
        Ok(state)
    }

    /// The Operator dispatches of `execution_id`, read by themselves: an
    /// execution's own records do not hold their delivery.
    ///
    /// # Errors
    /// Returns a registry error when the read fails.
    async fn dispatches(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
    ) -> Result<Vec<OperatorDispatchState>, WyrdError> {
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let dispatches = self
            .queue
            .execution_dispatches(&mut conn, execution_id)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        Ok(dispatches)
    }

    /// Read what one completed execution ran and how it judged.
    ///
    /// The same authority, tenancy, and selected result as
    /// [`get_execution`](Self::get_execution), audited as its own read: the
    /// retained records decode in their authored form, so no Prompt is
    /// compiled, rendered, or executed and nothing is rejudged. The details
    /// carry the memory they occupy, which a caller holds until it encoded
    /// them.
    ///
    /// # Errors
    /// The errors of [`Self::retained`](VerificationControl::retained), the
    /// query error when a record read fails,
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a source of a
    /// group's pinned selection cannot be read whole now, and
    /// [`WyrdError::VerificationExecutionNotFound`] unless complete details
    /// are visible: an execution without a selected result, or one whose
    /// records are not yet or no longer readable.
    pub async fn get_execution_details(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
    ) -> Result<Retained<VerificationDetails>, WyrdError> {
        self.get_execution_details_pinned(caller, execution_id, None)
            .await
    }

    /// Read completed details for `execution_id`, verifying any pinned
    /// `requested_result_id` against Bifrost's retained selection.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationExecutionNotFound`] when the pinned
    /// `requested_result_id` does not match the selected result, plus the
    /// errors of [`Self::get_execution_details`].
    pub async fn get_execution_details_pinned(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        requested_result_id: Option<&str>,
    ) -> Result<Retained<VerificationDetails>, WyrdError> {
        let retained = self
            .retained(caller, execution_id, GET_EXECUTION_DETAILS, Action::Read)
            .await?;
        let (Some(result_id), Some(identity)) = (retained.result_id(), retained.identity()) else {
            return Err(execution_not_found(execution_id));
        };
        if let Some(requested) = requested_result_id
            && result_id.to_string() != requested
        {
            return Err(execution_not_found(execution_id));
        }
        // Declared before what it pays for, so that is gone first.
        let mut memory = self.state.resources.memory().empty_charge();
        let mut lists = BTreeMap::new();
        if let Some(selector) = retained.selection() {
            let tenant = caller.data_tenant_id;
            let query = self.records(tenant, Some(caller), &HISTORY_TABLES).await?;
            let slots = SourceReader::new(&query, tenant, memory.ledger())
                .resolve(selector)
                .await?;
            memory.merge(slots.memory);
            lists = slots.lists;
        }
        retained.charge_outcome(&mut memory)?;
        let (run_id, mut outcome) = retained
            .outcome::<OutcomeDetails>()
            .await?
            .ok_or_else(|| execution_not_found(execution_id))?;
        // A declared input wins over a slot the engine added.
        outcome.evidence.append(&mut lists);
        let details = VerificationDetails {
            execution_id,
            run_id,
            verifier: identity.verifier.clone(),
            subject: identity.subject.clone(),
            deployment_environment: identity.deployment_environment.clone(),
            review: Some(self.inspect_review(caller, identity, &outcome).await),
            outcome,
        };
        Ok(Retained {
            value: details,
            memory: Some(memory),
        })
    }

    /// The code review report `outcome`'s final steps hold, selected
    /// against the executed Verifier's own declarations, and where its
    /// extraction retains each finding anchor; unavailable when the
    /// definition is, as [`Self::select_review`] reads it.
    async fn inspect_review(
        &self,
        caller: &Caller,
        identity: &ExecutionIdentity,
        outcome: &OutcomeDetails,
    ) -> ReviewInspection {
        let Some(selection) = self.select_review(caller, identity, outcome).await else {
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
        ExecutionIdentity {
            verifier, subject, ..
        }: &ExecutionIdentity,
        outcome: &OutcomeDetails,
    ) -> Option<ReportSelection> {
        let uid = verifier.uid.as_ref()?;
        let definition = async {
            // A warm target is memory only. One that no longer resolves, as
            // when a Card was deleted, still has its retained definition.
            if let Some(subject) = subject.uid.as_ref()
                && let Ok(target) = self
                    .state
                    .verification
                    .verifier_cards()
                    .resolve(
                        Db::Pool(self.state.postgres.wyrd()),
                        caller.data_tenant_id,
                        uid,
                        subject,
                    )
                    .await
                    .map_err(registry_db_error)?
            {
                return Ok(Some(Arc::clone(&target.spec)));
            }
            let mut conn = self
                .state
                .registry_tenant_conn(caller.data_tenant_id)
                .await?;
            let row = get_card_for_reconciliation(&mut conn, uid).await?;
            conn.commit().await.map_err(registry_db_error)?;
            Ok::<_, WyrdError>(match row.spec {
                Spec::Verifier(spec) => Some(Arc::new(spec)),
                _ => None,
            })
        };
        match definition.await {
            Ok(definition) => definition.map(|spec| select_report(&spec, &outcome.steps)),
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
    pub async fn evidence(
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
        let inventory = ObjectInventory::new(self.state.registry());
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
                &minting_storage_caller(self.state.registry(), caller).await?,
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
    /// refused because only its schedule judges a window. A workspace whose
    /// policy refuses all new work is refused before either lookup, whatever the
    /// target. The engine runs
    /// the hosted blocks as the caller, executed by the tenant SYSTEM
    /// principal, under one deadline: the Deployment `verify_timeout` after
    /// the request's `arrival`, bounding the target lookup, every capacity
    /// wait, and the engine alike. Permission blocks;
    /// audit does not: the single allow or deny decision is staged on
    /// [`VerificationState::scribe_outbox`]. The pinned inputs (never queueing work)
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
    pub async fn execute(
        &self,
        caller: &Caller,
        request: VerificationRequest,
        edge_timer: Option<&EdgeTimer>,
        arrival: Option<RequestArrival>,
    ) -> Result<VerificationResult, WyrdError> {
        self.state.settings.role.require_direct(EXECUTE)?;
        let arrived = arrival.map_or_else(std::time::Instant::now, RequestArrival::instant);
        let telemetry = ExecutionTelemetry::start(ExecutionMode::Direct, Some(arrived));
        let call = DirectCall {
            control: self,
            caller,
            edge_timer,
            telemetry: &telemetry,
        };
        let admitted = match self.state.verification.engine() {
            None => Err(DirectError::Unavailable(Self::unavailable())),
            Some(engine) => environment_tag(&request)
                .map(|()| engine)
                .map_err(DirectError::Refused),
        };
        let result = match admitted {
            Ok(engine) => engine.execute(&call, request, arrived.into()).await,
            Err(error) => Err(error),
        };
        let label = result
            .as_ref()
            .map_or_else(DirectError::outcome, |_| "completed");
        tracing::Span::current().record("outcome", label);
        telemetry.finish(label, label != "completed");
        result.map_err(WyrdError::from)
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
    pub async fn enqueue(
        &self,
        caller: &Caller,
        request: VerificationRequest,
        key: Option<&IdempotencyKey>,
    ) -> Result<EnqueueVerificationResponse, WyrdError> {
        self.state.settings.role.require_queued(ENQUEUE)?;
        if !self.state.bifrost.scribe_outbox().sink().reaches_scribe() {
            return Err(Self::unavailable());
        }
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
        let execution_id = submission.execution_id;
        let (reply, admitted) = AdmissionReply::channel();
        if self.state.postgres.wyrd().selects_progress() {
            match target {
                Ok(target) => self.submit_selected(caller, &target, submission, reply)?,
                Err(refusal) => self.submit_refused(caller, refusal, submission, reply)?,
            }
        } else {
            self.submit_recorded(caller, subject.as_ref(), submission, reply)?;
        }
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

    /// Stage `submission`'s values as the first revision of its execution's
    /// history, pinned to the exact `target` it resolved to, and admit it with
    /// that revision selected.
    ///
    /// The history is the one store of the values; the handoff carries only
    /// the submission's coordination identity. Its admission instant is fixed
    /// here, before anything is staged.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationInputTooLarge`] when the values cannot
    /// be recorded, or leave no room for what the Verifier records, and
    /// [`WyrdError::VerificationStagingFull`] when an outbox has no slot.
    fn submit_selected(
        &self,
        caller: &Caller,
        target: &Target,
        mut submission: Submission,
        reply: AdmissionReply,
    ) -> Result<(), WyrdError> {
        let capacity = self.state.verification.reserve_submission()?;
        let request = &mut submission.request;
        let input = vala_verify_history::Admission {
            identity: ExecutionIdentity {
                verifier: target.verifier.clone(),
                subject: target.subject.clone(),
                deployment_environment: request.deployment_environment.clone(),
                group_id: request.group_id.clone(),
                owner_card_uid: wyrd_runtime::owning_root(
                    &caller.principal,
                    &caller.delegation_chain,
                )
                .cloned(),
            },
            inputs: std::mem::take(&mut request.inputs),
            routes: std::mem::take(&mut request.execution_route_overrides),
            source: Some(vala_verify_history::Source::Submission(Box::new(
                vala_verify_history::Submitted {
                    idempotency_key: submission.key.as_ref().map(|key| key.key.clone()),
                    request_sha256: submission
                        .key
                        .as_ref()
                        .map(|key| Sha256Hex::from(key.request_sha256)),
                    authority: submission.authority.clone(),
                },
            ))),
        };
        let key = HistoryKey {
            tenant: caller.data_tenant_id,
            execution: submission.execution_id,
            admission_at: admission_instant(),
        };
        let owner = FrameOwner::of_input(
            submission.request.card_uid.clone(),
            caller.attribution(),
            &input,
        );
        self.state.verification.submit_history(
            capacity,
            key,
            &owner,
            &target.spec,
            &input,
            Queued {
                admission: Admission::Submitted(submission),
                claim: None,
                reply: Some(reply),
            },
        )
    }

    /// Settle `submission`, whose target `refusal` refused, on the queue: with
    /// no exact Verifier and subject its history cannot start, so its values
    /// are recorded nowhere.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when an outbox has no
    /// slot.
    fn submit_refused(
        &self,
        caller: &Caller,
        refusal: EnqueueRefusal,
        mut submission: Submission,
        reply: AdmissionReply,
    ) -> Result<(), WyrdError> {
        let capacity = self.state.verification.reserve_submission()?;
        std::mem::take(&mut submission.request.inputs);
        std::mem::take(&mut submission.request.execution_route_overrides);
        submission.input = Some(SubmittedInput::Refused {
            refusal,
            admission_at: admission_instant(),
        });
        self.state.verification.submit_refused(
            capacity,
            caller.data_tenant_id,
            Queued {
                admission: Admission::Submitted(submission),
                claim: None,
                reply: Some(reply),
            },
        );
        Ok(())
    }

    /// Stage `submission`'s values as its execution's inputs row, naming
    /// `subject` when its Card resolved, and admit it. The row is encoded
    /// before any slot is reserved, so an input that cannot be recorded is
    /// refused as such however full the outbox is.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationInputTooLarge`] for inputs past a
    /// Variant limit, an internal error when the row cannot be encoded, and
    /// [`WyrdError::VerificationStagingFull`] when an outbox has no slot.
    fn submit_recorded(
        &self,
        caller: &Caller,
        subject: Option<&CardPermissionScope>,
        submission: Submission,
        reply: AdmissionReply,
    ) -> Result<(), WyrdError> {
        let now = Utc::now();
        let row = ResultPayloadBuilder::new(
            ResultRun {
                execution_id: submission.execution_id,
                run_id: submission.request.run_id.as_ref(),
                // The inputs row records no Verifier version.
                verifier_version: "",
                card_uid: &submission.request.card_uid,
                subject,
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
        let capacity = self.state.verification.reserve_submission()?;
        self.state.verification.submit(
            capacity,
            caller.data_tenant_id,
            row,
            Queued {
                admission: Admission::Submitted(submission),
                claim: None,
                reply: Some(reply),
            },
        );
        Ok(())
    }

    /// Resolve a direct execution's target through
    /// [`VerifierCardCache::resolve_direct`](crate::cache::VerifierCardCache::resolve_direct).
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
        wyrd_server_auth::audit::authorize_evidence(
            self.state.bifrost.scribe_outbox(),
            caller,
            operation,
            resource,
        )
    }

    /// The reader of an execution's records: `tenant`'s SYSTEM principal
    /// granted only `tables` of `bifrost.verification`, serving `caller` when
    /// one reads, or no one for background delivery.
    ///
    /// With the principal and the tables' identities cached this reads
    /// nothing. A table the tenant has not registered is never cached, so a
    /// read asks only for the tables it needs.
    ///
    /// # Errors
    /// Returns a registry error when the SYSTEM principal cannot be read, and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the read authority
    /// cannot be built.
    pub(super) async fn records(
        &self,
        tenant: DataTenantId,
        caller: Option<&Caller>,
        tables: &[&'static str],
    ) -> Result<AuthorizedQueryRunner, WyrdError> {
        let system = self
            .state
            .verification
            .verifier_cards()
            .system(self.state.postgres.wyrd(), tenant)
            .await?;
        let tables: Vec<_> = tables
            .iter()
            .map(|name| TableRef::new(BifrostNamespace::Verification, *name))
            .collect();
        let mut read = SystemReadAuthority::resolve(
            &self.state.bifrost,
            &self.state.postgres,
            tenant,
            system,
            &tables,
        )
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
        Ok(AuthorizedQueryRunner::new(
            Arc::clone(&self.state.bifrost),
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
