//! Durable verification state for runtime tests and journeys.
//!
//! [`VerificationFixture`] seeds one tenant with the rows the verification
//! runtime consumes — the SYSTEM writer, active Service owners, Verifier
//! Cards, projected bindings, and queued executions — through the same
//! tenant queries registration and the queue writer use, and reads execution
//! state back.
//! It never executes or settles work; that is the runtime's job. Only
//! [`VerificationFixture::publish`] stands in for a worker, holding one
//! execution's lease and accepting publications through the hosted backend.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::Utc;

use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use serde_json::Value;
use sqlx::Error as SqlxError;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_verify::{EngineOutcome, PublishCall, StateError, StateRow, approval_id};
use vala_verify_eval::Checkpoints as _;
use wyrd_runtime::principal::{Principal, PrincipalId, PrincipalKind};
use wyrd_runtime::{AcceptedAuthority, Permission, PermissionSet};
use wyrd_server::AppState;
use wyrd_server_auth::Caller;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_server_bifrost::AuthorizedQueryRunner;
use wyrd_server_outbox::scribe_outbox::{ScribeOutbox, ScribeWrite};
use wyrd_server_registry::cards::resolve::ReactionResources;
use wyrd_server_registry::cards::service::declare_card;
use wyrd_server_verification::hosted::HostedLimits;
use wyrd_server_verification::hosted::publications::Publications;
use wyrd_server_verification::hosted::workspace::Workspace;
use wyrd_server_verification::inputs::InputResolver;
use wyrd_server_verification::results::{InputRecord, ResultPayloadBuilder, ResultRun};
use wyrd_server_verification::runner::EngineScript;
use wyrd_server_verification::state::{HostedRunState, accepted, recover};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, PermissionScope};
use wyrd_spec::card::drift::DriftMethod;
use wyrd_spec::card::operator::{NotifyChannel, Reaction};
use wyrd_spec::card::verifier::{Check, OWNER_OCCURRENCE_KEY, VerifierSpec};
use wyrd_spec::envelope::{Card, CardKind, SpecHash};
use wyrd_spec::ids::{
    ApprovalId, BindingId, CardUid, DestinationName, ExecutionId, FeatureName, SlotName,
};
use wyrd_spec::registry::{DeclarationOperationId, DeclareCardRequest};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, ExecutedRequirement, InputDeclaration, Producer, RequirementDetail,
    RequirementOutcome, RequirementResult, VerificationRequest,
};
use wyrd_spec::verification::state::{ApprovalOccurrence, ExecutionIdentity, ExecutionState};
use wyrd_spec::verification::{
    DriftReport, DriftVerdict, FeatureDriftReport, PublicationName, TaskId, VerificationVerdict,
};
use wyrd_sql::queries::cards::{
    NewCardRow, NewDeclarationOperation, get_card_by_uid, insert_card_row,
    insert_declaration_operation,
};
use wyrd_sql::queries::destinations::{StoredDestination, find_destinations, insert_destination};
use wyrd_sql::queries::drift_baselines::DriftBaselineQueue;
use wyrd_sql::queries::verification::{
    BindingActivation, NewBinding, NewDestinationReference, project_bindings,
    record_machine_authentication, reference_destinations,
};
use wyrd_sql::queries::verifier_executions::{
    ClaimedExecution, Submission, SubmissionOutcome, VerifierExecutionQueue,
};
use wyrd_sql::row_types::cards::CardStatus;
use wyrd_sql::{SqlError, TenantConn, WyrdPostgres};

mod grants;
mod lifecycle;

pub use grants::ExecutionGrants;
pub use lifecycle::{LOSING_SCORE, PublishedLifecycle, store_losing_outcome};

/// An outcome of `verdict` whose one `drift` requirement scored the `latency`
/// feature `score` against a threshold of one.
///
/// # Panics
/// Panics when a static feature name, task id, or check is invalid.
fn drift_outcome(verdict: VerificationVerdict, score: f64) -> ExecutedOutcome {
    let feature = FeatureName::new("latency").expect("feature name");
    let report = DriftReport {
        method: DriftMethod::Custom,
        features: [(
            feature.clone(),
            FeatureDriftReport {
                feature,
                score: Some(score),
                threshold: Some(1.0),
                verdict: DriftVerdict::Drift,
                evidence: None,
            },
        )]
        .into_iter()
        .collect(),
        verdict: DriftVerdict::Drift,
    };
    ExecutedOutcome {
        verdict,
        requirements: vec![ExecutedRequirement {
            result: RequirementResult {
                id: TaskId::new("drift").expect("task id"),
                step: None,
                item_index: None,
                iteration_index: None,
                statement: "The window does not drift.".to_owned(),
                outcome: RequirementOutcome::Failed,
                reason: "latency drifted".to_owned(),
                actual: None,
                citations: Vec::new(),
                rejected_citations: Vec::new(),
                data: None,
                detail: Some(RequirementDetail::Drift(report)),
            },
            check: serde_json::from_value::<Check>(serde_json::json!({
                "kind": "drift", "on": "inputs.samples", "method": "Custom",
                "signal": { "kind": "Metric", "name": "latency_ms" },
                "condition": { "kind": "Above", "limit": 250.0 }
            }))
            .expect("drift check decodes"),
            provenance: None,
            tool_calls: Vec::new(),
        }],
        steps: Vec::new(),
        evidence: BTreeMap::new(),
    }
}

/// A script whose next `runs` executions each return a failed outcome whose
/// one drift requirement scored `latency` as drifted.
#[must_use]
pub fn failing_script(runs: usize) -> EngineScript {
    let outcome = drift_outcome(VerificationVerdict::Failed, 3.0);
    let script = EngineScript::default();
    for _ in 0..runs {
        script.push(EngineOutcome::Completed(outcome.clone().into()));
    }
    script
}

/// Failure seeding or reading verification state.
#[derive(Debug, thiserror::Error)]
pub enum VerificationFixtureError {
    /// A tenant connection could not be opened or committed.
    #[error("tenant connection failed: {0}")]
    Connection(#[from] SqlError),
    /// A statement failed.
    #[error("verification fixture statement failed: {0}")]
    Query(#[from] SqlxError),
    /// A Card fixture or registry write failed.
    #[error("verification fixture card failed: {0}")]
    Card(String),
    /// The queue refused or replayed a submission the fixture expected to
    /// accept.
    #[error("submission was not accepted: {0}")]
    NotEnqueued(String),
    /// The execution has no settled scheduling row to remove.
    #[error("execution {0} has no settled scheduling row")]
    NotSettled(ExecutionId),
}

/// Content [`VerificationFixture::publish`] accepts under one name.
#[derive(Debug, Clone)]
pub enum Published {
    /// One bounded JSON value, `null` included.
    Json(Value),
    /// One regular file's bytes.
    File(Vec<u8>),
    /// A directory of regular files, by `/`-separated relative path.
    Directory(Vec<(String, Vec<u8>)>),
}

/// One execution's durable control-plane state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionRow {
    /// Stored status, such as `pending` or `completed`.
    pub status: String,
    /// Attempts charged so far.
    pub attempts: i32,
    /// Result the execution completed with.
    pub result_id: Option<Uuid>,
    /// Stored error code of a retried or failed attempt.
    pub error_code: Option<String>,
}

/// Seeds and reads verification state in one tenant.
#[derive(Clone)]
pub struct VerificationFixture {
    /// The server state whose declaration registers Verifiers.
    state: AppState,
    /// Wyrd Postgres owner; every statement runs in a tenant transaction it
    /// opens.
    postgres: WyrdPostgres,
    /// The server's Scribe outbox, which stages each submission's input
    /// record.
    outbox: Arc<ScribeOutbox>,
    /// The tenant under test.
    tenant: DataTenantId,
    /// The tenant's SYSTEM writer, whose ID Scribe stamps on every published
    /// result row.
    system_principal: Uuid,
    /// Registering principal recorded on seeded Cards and submissions.
    actor: Principal,
}

impl VerificationFixture {
    /// Provision `tenant` for verification: built-in roles and the SYSTEM
    /// writer every result publication mints its token for.
    ///
    /// Keeps the server `state`'s Wyrd Postgres owner, opening every later
    /// tenant transaction through it, and its Scribe outbox.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when provisioning fails.
    pub async fn provision(
        state: &AppState,
        tenant: DataTenantId,
    ) -> Result<Self, VerificationFixtureError> {
        let postgres = state.postgres.wyrd();
        let mut conn = postgres.tenant_conn(tenant).await?;
        wyrd_auth::seed::seed_builtin_roles_for_tenant(&mut conn, tenant)
            .await
            .map_err(|error| VerificationFixtureError::Card(error.to_string()))?;
        let system_principal = wyrd_sql::queries::auth::provision_system_principal(
            &mut conn,
            Attribution::unresolved(),
        )
        .await?;
        conn.commit().await?;
        Ok(Self {
            state: state.clone(),
            postgres: postgres.clone(),
            outbox: Arc::clone(state.bifrost.scribe_outbox()),
            tenant,
            system_principal,
            actor: Principal::new(
                PrincipalId::new(Uuid::now_v7()),
                PrincipalKind::User,
                tenant,
                PermissionSet::new(),
            ),
        })
    }

    /// This fixture with its registering actor holding exactly
    /// `permissions`, so a submission's accepted authority can read
    /// evidence such as traces.
    #[must_use]
    pub fn with_actor_permissions(mut self, permissions: PermissionSet) -> Self {
        self.actor.effective_permissions = permissions.into();
        self
    }

    /// Rebinds this fixture to a restarted server's live state, Postgres pool,
    /// and Scribe outbox while keeping its tenant and provisioned actors.
    #[must_use]
    pub fn with_state(mut self, state: &AppState) -> Self {
        self.state = state.clone();
        self.postgres = state.postgres.wyrd().clone();
        self.outbox = Arc::clone(state.bifrost.scribe_outbox());
        self
    }

    /// The tenant under test.
    #[must_use]
    pub const fn tenant(&self) -> DataTenantId {
        self.tenant
    }

    /// The ID of the tenant's SYSTEM writer provisioned by [`Self::provision`].
    #[must_use]
    pub const fn system_principal(&self) -> Uuid {
        self.system_principal
    }

    /// Register one active Service Card named `name` and seed its family's
    /// runtime account; returns the Card UID and that owner account.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when a write fails.
    pub async fn service(
        &self,
        name: &str,
    ) -> Result<(CardUid, PrincipalId), VerificationFixtureError> {
        self.release(name, "1.0.0").await
    }

    /// Register one active `version` of the Service Card named `name` and
    /// seed or reuse its family's runtime account, so releases of one family
    /// share that account; returns the Card UID and the account.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when a write fails.
    pub async fn release(
        &self,
        name: &str,
        version: &str,
    ) -> Result<(CardUid, PrincipalId), VerificationFixtureError> {
        self.release_with(name, version, &serde_json::json!({}))
            .await
    }

    /// Register one active `1.0.0` Service Card named `name` with `spec`, such
    /// as one whose `verified_by` and component bindings a test exercises,
    /// and seed or reuse its family's runtime account; returns the Card UID
    /// and that account.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when `spec` is not a Service spec
    /// or a write fails.
    pub async fn service_with(
        &self,
        name: &str,
        spec: &Value,
    ) -> Result<(CardUid, PrincipalId), VerificationFixtureError> {
        self.release_with(name, "1.0.0", spec).await
    }

    /// [`Self::release`] with an explicit Service `spec`, such as one whose
    /// components let several releases of one family tag the same subjects.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when `spec` is not a Service spec
    /// or a write fails.
    pub async fn release_with(
        &self,
        name: &str,
        version: &str,
        spec: &Value,
    ) -> Result<(CardUid, PrincipalId), VerificationFixtureError> {
        let card = card("Service", name, version, spec)?;
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let uid = self.insert(&mut conn, &card).await?;
        let principal = crate::server::family_account(
            &mut conn,
            &card.kind,
            &card.metadata.name,
            self.actor.id.as_uuid(),
        )
        .await
        .map_err(|error| VerificationFixtureError::Card(error.to_string()))?;
        conn.commit().await?;
        Ok((uid, PrincipalId::new(principal)))
    }

    /// Register one active Custom Drift Verifier Card named `name` whose
    /// `samples` slot reads the `latency_ms` metric, scored against a mean
    /// of 250 with a threshold of 10.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when a write fails.
    pub async fn drift_verifier(&self, name: &str) -> Result<CardUid, VerificationFixtureError> {
        self.custom_drift_verifier(name, "latency_ms", 250.0, 10.0)
            .await
    }

    /// Register one active Custom Drift Verifier named `name` whose profile
    /// scores the `metric` series mean against `baseline` with `threshold`.
    ///
    /// Unlike [`Self::drift_verifier`], the production Drift engine can
    /// score it.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when a write fails.
    pub async fn custom_drift_verifier(
        &self,
        name: &str,
        metric: &str,
        baseline: f64,
        threshold: f64,
    ) -> Result<CardUid, VerificationFixtureError> {
        self.verifier(
            name,
            &drift_spec(
                metric,
                serde_json::json!({
                    "method": "Custom",
                    "signal": { "kind": "Metric", "name": metric },
                    "condition": { "kind": "Statistical" },
                    "profile": {
                        "kind": "Custom",
                        "metric_name": metric,
                        "baseline_value": baseline,
                        "alert_threshold": threshold
                    }
                }),
            ),
        )
        .await
    }

    /// Register one active `1.0.0` Verifier Card named `name` with `spec`
    /// through the server's own declaration, so it is validated and stores
    /// every server-derived field, such as `queue_only`, exactly as a real
    /// registration does.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError::Card`] when the declaration refuses
    /// `spec` or names no Verifier outcome.
    pub async fn verifier(
        &self,
        name: &str,
        spec: &Value,
    ) -> Result<CardUid, VerificationFixtureError> {
        let failed = |error: String| VerificationFixtureError::Card(format!("{name}: {error}"));
        let request: DeclareCardRequest = serde_json::from_value(serde_json::json!({
            "submissions": [{
                "apiVersion": "wyrd/v1",
                "kind": "Verifier",
                "metadata": { "name": name, "version": "1.0.0" },
                "spec": spec,
            }],
        }))
        .map_err(|error| failed(error.to_string()))?;
        let principal = granted(&self.actor, Permission::card_write());
        let caller = Caller {
            data_tenant_id: self.tenant,
            principal,
            request_id: RequestId::now_v7(),
            delegation_chain: Vec::new(),
            executed_by: None,
        };
        let response = declare_card(
            self.state.registry(),
            &caller,
            &Uuid::now_v7().to_string(),
            request,
            ReactionResources::default(),
        )
        .await
        .map_err(|error| failed(error.to_string()))?;
        response
            .outcomes
            .into_iter()
            .find(|outcome| outcome.card_ref.kind == CardKind::Verifier)
            .and_then(|outcome| outcome.card_ref.uid)
            .ok_or_else(|| failed("the declaration named no Verifier".to_owned()))
    }

    /// Register one active `1.0.0` Card of `kind` named `name` with `spec`,
    /// such as an Agent a Service component references.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when `spec` is not a `kind` spec
    /// or a write fails.
    pub async fn declare(
        &self,
        kind: &str,
        name: &str,
        spec: &Value,
    ) -> Result<CardUid, VerificationFixtureError> {
        let card = card(kind, name, "1.0.0", spec)?;
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let uid = self.insert(&mut conn, &card).await?;
        conn.commit().await?;
        Ok(uid)
    }

    /// Register one PSI or SPC Verifier named `name` with `spec` whose first
    /// drift requirement's baseline is already `ready` with the serialized
    /// `fitted` profile.
    ///
    /// Registers a stand-in baseline Data Card, then drives the baseline row
    /// through its real pending, claim, and complete transitions, so readiness
    /// is exactly what a fitter would leave without running one.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError::Card`] when `spec` has no drift
    /// requirement, another baseline is claimed first, or the completion is
    /// stale, or a write error.
    pub async fn fitted_verifier(
        &self,
        name: &str,
        spec: &Value,
        fitted: &Value,
    ) -> Result<CardUid, VerificationFixtureError> {
        let requirement = serde_json::from_value::<VerifierSpec>(spec.clone())
            .map_err(|error| VerificationFixtureError::Card(error.to_string()))?
            .drift_checks()
            .next()
            .map(|(requirement, _)| requirement.clone())
            .ok_or_else(|| VerificationFixtureError::Card(format!("{name} has no drift check")))?;
        let data = card(
            "Data",
            &format!("{name}-baseline"),
            "1.0.0",
            &serde_json::json!({
                "interface": { "kind": "Pandas",
                               "meta": { "framework_version": "2.2.2", "compression": "Snappy" } },
                "schema": { "columns": [{ "name": "value", "dtype": "float64" }] },
                "stats": { "byte_count": 1, "sha256": "0".repeat(64) }
            }),
        )?;
        let queue = DriftBaselineQueue::default();
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let data = self.insert(&mut conn, &data).await?;
        conn.commit().await?;
        let verifier = self.verifier(name, spec).await?;
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        queue
            .insert_pending(&mut conn, &verifier, &requirement, &data)
            .await?;
        conn.commit().await?;
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let claimed = queue
            .claim(&mut conn, chrono::Duration::minutes(1))
            .await?
            .filter(|claimed| claimed.lease.verifier_uid == verifier)
            .ok_or_else(|| {
                VerificationFixtureError::Card(format!("baseline of {verifier} was not claimed"))
            })?;
        queue.complete(&mut conn, &claimed.lease, fitted).await?;
        conn.commit().await?;
        Ok(verifier)
    }

    /// Store the active notification destination `name` sending `channel`.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when `name` or `channel` is
    /// malformed, `name` is taken, `channel` names a connection the tenant
    /// does not have, or a write fails.
    pub async fn destination(
        &self,
        name: &str,
        channel: &Value,
    ) -> Result<StoredDestination, VerificationFixtureError> {
        let failed = |error: String| VerificationFixtureError::Card(format!("{name}: {error}"));
        let destination = DestinationName::new(name).map_err(|error| failed(error.to_string()))?;
        let channel: NotifyChannel =
            serde_json::from_value(channel.clone()).map_err(|error| failed(error.to_string()))?;
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let stored = insert_destination(
            &mut conn,
            &destination,
            &channel,
            Attribution::direct(self.actor.id),
        )
        .await?
        .ok_or_else(|| failed("the destination exists".to_owned()))?;
        conn.commit().await?;
        Ok(stored)
    }

    /// The runtime account of the Service family `name`, holding the
    /// built-in `workload` role as a deployed Service's account does; seeded
    /// on first use.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when `name` is malformed or a
    /// write fails.
    pub async fn runtime_account(
        &self,
        name: &str,
    ) -> Result<PrincipalId, VerificationFixtureError> {
        let failed = |error: String| VerificationFixtureError::Card(format!("{name}: {error}"));
        let family =
            wyrd_spec::ids::CardName::new(name).map_err(|error| failed(error.to_string()))?;
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let account = crate::server::family_account(
            &mut conn,
            &CardKind::Service,
            &family,
            self.actor.id.as_uuid(),
        )
        .await
        .map_err(|error| failed(error.to_string()))?;
        crate::server::bind_role(
            &mut conn,
            account,
            crate::server::PrincipalTable::ServiceAccount,
            "workload",
            &PermissionScope::All,
        )
        .await
        .map_err(|error| failed(error.to_string()))?;
        conn.commit().await?;
        Ok(PrincipalId::new(account))
    }

    /// Register the Service `name` with a due daily binding of the Verifier
    /// `drift@1.0.0`, whose UID is `verifier`, that sends `reactions` on
    /// failure, and activate its runtime account; returns the Service.
    ///
    /// Skips registration's reaction checks, so a test can bind what a
    /// declaration refuses.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when a reaction is malformed or
    /// names no stored destination, or a write fails.
    pub async fn reacting_service(
        &self,
        name: &str,
        verifier: &CardUid,
        reactions: &[Value],
    ) -> Result<CardUid, VerificationFixtureError> {
        let failed = |error: String| VerificationFixtureError::Card(format!("{name}: {error}"));
        let (owner, _) = self
            .service_with(
                name,
                &serde_json::json!({ "verified_by": [{
                    "verifier": { "kind": "Verifier", "name": "drift", "version": "1.0.0" },
                    "runs_on": { "kind": "schedule", "cron": "0 2 * * *" },
                    "on_failure": reactions,
                }] }),
            )
            .await?;
        let mut digests = Vec::new();
        let mut references = Vec::new();
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        for reaction in reactions {
            let reaction: Reaction = serde_json::from_value(reaction.clone())
                .map_err(|error| failed(error.to_string()))?;
            let digest = SpecHash::of(&reaction)
                .map_err(|error| failed(error.to_string()))?
                .to_string();
            if let Reaction::Destination(named) = &reaction {
                let stored = find_destinations(&mut conn, &[named.destination.as_str()]).await?;
                references.push(NewDestinationReference {
                    reaction_digest: digest.clone(),
                    destination_id: stored
                        .first()
                        .ok_or_else(|| failed(format!("no destination {}", named.destination)))?
                        .destination_id,
                    message: named.message.clone(),
                });
            }
            digests.push(digest);
        }
        reference_destinations(&mut conn, &owner, &references).await?;
        conn.commit().await?;
        let binding = self
            .bind_schedule(&owner, &owner, verifier, "0 2 * * *", digests)
            .await?;
        self.activate(self.runtime_account(name).await?, &owner)
            .await?;
        self.make_binding_due(binding).await?;
        Ok(owner)
    }

    /// Project one scheduled binding of `verifier` owned by the Service
    /// `owner` and verifying `subject`, sending the reactions of these digests
    /// on failure.
    ///
    /// A `subject` equal to `owner` is an owner-level binding keyed by
    /// [`OWNER_OCCURRENCE_KEY`]; any other subject is a component binding keyed
    /// by the `component` alias, so owner and subject identities stay distinct
    /// through the binding, its executions, and their results.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the projection fails or
    /// projects no binding.
    pub async fn bind_schedule(
        &self,
        owner: &CardUid,
        subject: &CardUid,
        verifier: &CardUid,
        cron: &str,
        reactions: Vec<String>,
    ) -> Result<BindingId, VerificationFixtureError> {
        let occurrence = if subject == owner {
            OWNER_OCCURRENCE_KEY
        } else {
            "component"
        };
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let bindings = project_bindings(
            &mut conn,
            owner,
            &CardKind::Service,
            &[NewBinding {
                subject_occurrence_key: occurrence.to_owned(),
                card_uid: subject.clone(),
                verifier_card_uid: verifier.clone(),
                trigger_digest: "sha256:trigger".to_owned(),
                reactions,
                activation: BindingActivation::Schedule {
                    cron: cron.to_owned(),
                    tz: None,
                },
            }],
        )
        .await?;
        conn.commit().await?;
        bindings
            .first()
            .copied()
            .ok_or_else(|| VerificationFixtureError::Card("no binding projected".to_owned()))
    }

    /// Record a qualifying machine authentication of `owner` at `root`, which
    /// activates the root's bindings and arms their schedule cursors at
    /// database time.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the write fails.
    pub async fn activate(
        &self,
        owner: PrincipalId,
        root: &CardUid,
    ) -> Result<(), VerificationFixtureError> {
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        record_machine_authentication(&mut conn, owner, root).await?;
        conn.commit().await?;
        Ok(())
    }

    /// Bring one execution's live deadline to database statement time,
    /// leaving an absent deadline absent.
    ///
    /// An execution's lease and retry deadlines belong to PostgreSQL, so a
    /// test whose subject is expiry arranges the database row it exercises
    /// instead of moving any process clock. Whichever of the two deadlines
    /// the execution actually holds becomes immediately due; the other stays
    /// null.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the update fails.
    pub async fn expire_deadlines(
        &self,
        execution: ExecutionId,
    ) -> Result<(), VerificationFixtureError> {
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        sqlx::query(
            "UPDATE wyrd.verifier_executions \
                SET lease_expires_at = CASE WHEN lease_expires_at IS NULL \
                                            THEN NULL ELSE statement_timestamp() END, \
                    next_attempt_at = CASE WHEN next_attempt_at IS NULL \
                                           THEN NULL ELSE statement_timestamp() END \
              WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .execute(&mut **conn.transaction())
        .await?;
        conn.commit().await?;
        Ok(())
    }

    /// Bring a still-`retrying` execution's retry deadline to database
    /// statement time, leaving one in any other status untouched.
    ///
    /// The status guard sits in the same `UPDATE`, so a poller acting on a
    /// stale snapshot cannot expire the fresh lease of an execution a live runtime
    /// has just reclaimed; [`Self::expire_deadlines`] is for tests whose
    /// subject is the lease itself.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the update fails.
    pub async fn make_retry_due(
        &self,
        execution: ExecutionId,
    ) -> Result<(), VerificationFixtureError> {
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        sqlx::query(
            "UPDATE wyrd.verifier_executions SET next_attempt_at = statement_timestamp() \
              WHERE execution_id = $1 AND status = 'retrying'",
        )
        .bind(execution.as_uuid())
        .execute(&mut **conn.transaction())
        .await?;
        conn.commit().await?;
        Ok(())
    }

    /// Bring one armed schedule cursor to now.
    ///
    /// Dueness is PostgreSQL's decision, so the scheduler claims the
    /// occurrence once PostgreSQL's clock is 30 seconds past the cursor and
    /// callers poll for the execution for longer than that. The cursor is also
    /// the occurrence's exclusive window end, and observations carry
    /// producer-owned `created_at` stamped by this process's clock, which may
    /// run ahead of the database's. The cursor is therefore the later of
    /// `statement_timestamp()` and this process's `now`, so the window holds
    /// every observation the test already wrote whatever the clock skew.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the update fails.
    pub async fn make_binding_due(
        &self,
        binding: BindingId,
    ) -> Result<(), VerificationFixtureError> {
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        sqlx::query(
            "UPDATE wyrd.verification_bindings \
                SET next_run_at = GREATEST(statement_timestamp(), $2) WHERE binding_id = $1",
        )
        .bind(binding.as_uuid())
        .bind(chrono::Utc::now())
        .execute(&mut **conn.transaction())
        .await?;
        conn.commit().await?;
        Ok(())
    }

    /// Remove settled `execution`'s scheduling row, standing in for cleanup
    /// of terminal coordination state, so inspection must read the execution
    /// from its retained Bifrost records alone.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError::NotSettled`] when the execution has
    /// no completed, errored, cancelled or timed-out row, or a connection or
    /// statement error.
    pub async fn remove_settled_execution_row(
        &self,
        execution: ExecutionId,
    ) -> Result<(), VerificationFixtureError> {
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let deleted = sqlx::query(
            "DELETE FROM wyrd.verifier_executions WHERE execution_id = $1 \
                AND status IN ('completed', 'errored', 'cancelled', 'timed_out')",
        )
        .bind(execution.as_uuid())
        .execute(&mut **conn.transaction())
        .await?
        .rows_affected();
        conn.commit().await?;
        if deleted == 0 {
            return Err(VerificationFixtureError::NotSettled(execution));
        }
        Ok(())
    }

    /// Rewrite `verifier`'s ready fitted profile without its `format`, as a
    /// profile fitted before the current PSI/SPC semantics is stored.
    ///
    /// Stands in for a Verifier version fitted under earlier semantics, which
    /// the engine must refuse rather than rescore; nothing else changes.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError::Card`] when `verifier` has no ready
    /// fitted profile, or a connection or statement error.
    pub async fn retire_fitted_format(
        &self,
        verifier: &CardUid,
    ) -> Result<(), VerificationFixtureError> {
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let updated = sqlx::query(
            "UPDATE wyrd.drift_baselines \
                SET fitted = (SELECT jsonb_object_agg(key, value - 'format') \
                                FROM jsonb_each(fitted)) \
              WHERE verifier_uid = $1 AND state = 'ready'",
        )
        .bind(verifier.as_uuid())
        .execute(&mut **conn.transaction())
        .await?
        .rows_affected();
        conn.commit().await?;
        if updated == 1 {
            Ok(())
        } else {
            Err(VerificationFixtureError::Card(format!(
                "verifier {verifier} has no ready fitted profile"
            )))
        }
    }

    /// Accept one caller submission of `verifier` about `subject` over
    /// `inputs` into the queue, as the batched writer would once Scribe
    /// acknowledged its inputs, due at database statement time. Its input
    /// record is staged on the server's Scribe outbox first; a runner that
    /// claims it before the record is visible defers it.
    ///
    /// The submission runs under the fixture actor's authority.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError::NotEnqueued`] when the queue does
    /// not accept it as new, or a connection or statement error.
    pub async fn submit(
        &self,
        verifier: &CardUid,
        subject: &CardUid,
        inputs: BTreeMap<SlotName, InputDeclaration>,
    ) -> Result<ExecutionId, VerificationFixtureError> {
        let submission = Submission::new(
            self.tenant,
            AcceptedAuthority::new(&self.actor, &[])
                .map_err(|e| VerificationFixtureError::Card(e.to_string()))?,
            VerificationRequest {
                verifier_card_uid: verifier.clone(),
                card_uid: subject.clone(),
                run_id: None,
                group_id: None,
                inputs,
                execution_route_overrides: BTreeMap::new(),
                deployment_environment: None,
            },
            None,
            None,
        )
        .map_err(|error| VerificationFixtureError::NotEnqueued(error.to_string()))?;
        let now = Utc::now();
        let row = ResultPayloadBuilder::new(
            ResultRun {
                execution_id: submission.execution_id,
                run_id: None,
                verifier_version: "",
                card_uid: subject,
                subject: None,
                owner_card_uid: None,
                group_id: None,
                deployment_environment: None,
                binding_id: None,
                trigger: None,
                window: None,
            },
            verifier,
            now,
            now,
        )
        .inputs(InputRecord::Submitted(&submission))
        .map_err(|error| VerificationFixtureError::NotEnqueued(error.to_string()))?;
        self.outbox.stage(
            self.tenant,
            ScribeWrite::ExecutionInputs {
                row,
                attribution: Attribution::new(self.actor.id, self.actor.id),
                queued: None,
            },
        );
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let outcomes = VerifierExecutionQueue::default()
            .accept_submissions(
                &mut conn,
                std::slice::from_ref(&submission),
                &HashMap::new(),
            )
            .await?;
        conn.commit().await?;
        match outcomes.outcome.as_slice() {
            [SubmissionOutcome::Accepted] => Ok(submission.execution_id),
            other => Err(VerificationFixtureError::NotEnqueued(format!("{other:?}"))),
        }
    }

    /// Claim the tenant's next due execution as a worker would, begin
    /// attempt 1 of each named step in first-use order in its Bifrost state,
    /// and accept each `(step, name, content)` through the hosted publication
    /// backend of `state`, leaving the execution leased and unfinished. It
    /// returns once an accepted revision holds every publication, so readers
    /// of the accepted state see them.
    ///
    /// Only for a server running no verification runtime, which would race
    /// for the claim.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError::NotEnqueued`] when nothing is
    /// claimable, [`VerificationFixtureError::Card`] when a name, workspace
    /// write, or publication is refused or never persists, or a connection
    /// or statement error.
    pub async fn publish(
        &self,
        state: &AppState,
        publications: &[(&str, &str, Published)],
    ) -> Result<ExecutionId, VerificationFixtureError> {
        let refused =
            |error: &dyn std::fmt::Debug| VerificationFixtureError::Card(format!("{error:?}"));
        let (claimed, run) = self.claim_state(state).await?;
        let run = run.map_err(|e| refused(&e))?;
        let mut steps: Vec<&str> = Vec::new();
        for (step, ..) in publications {
            if !steps.contains(step) {
                let producer = Producer {
                    step_id: TaskId::new(*step).map_err(|e| refused(&e))?,
                    item_index: None,
                    iteration_index: None,
                    attempt: 1,
                };
                run.begin(&producer).map_err(|e| refused(&e))?;
                steps.push(step);
            }
        }
        // The accepted authority of a running execution holds `verifier:run`
        // on exactly its Verifier, which File publications are decided on.
        let scope = {
            let mut conn = self.postgres.tenant_conn(self.tenant).await?;
            let scopes = wyrd_sql::queries::cards::card_scopes(
                &mut conn,
                std::slice::from_ref(&claimed.verifier_card_uid),
            )
            .await
            .map_err(|e| refused(&e))?;
            conn.commit().await?;
            scopes
                .get(&claimed.verifier_card_uid)
                .cloned()
                .ok_or_else(|| {
                    VerificationFixtureError::Card(
                        "the claimed Verifier has no registered Card".to_owned(),
                    )
                })?
        };
        let principal = granted(&self.actor, Permission::verifier_run(scope));
        let caller = Caller {
            data_tenant_id: self.tenant,
            principal,
            request_id: RequestId::now_v7(),
            delegation_chain: Vec::new(),
            executed_by: None,
        };
        let limits = HostedLimits::default();
        let backend = Publications::new(state.verification_state(), &caller, &run, limits);
        let workspace =
            Arc::new(Workspace::materialize(Vec::new(), limits, None).map_err(|e| refused(&e))?);
        for (at, (step, name, content)) in publications.iter().enumerate() {
            let call = PublishCall {
                id: format!("fixture-{at}"),
                producer: Producer {
                    step_id: TaskId::new(*step).map_err(|e| refused(&e))?,
                    item_index: None,
                    iteration_index: None,
                    attempt: 1,
                },
                name: PublicationName::new(*name).map_err(|e| refused(&e))?,
            };
            let root = workspace.work_dir().join(name);
            match content {
                Published::Json(value) => {
                    backend
                        .json(&call, value.clone())
                        .map_err(|e| refused(&e))?;
                    continue;
                }
                Published::File(bytes) => std::fs::write(&root, bytes).map_err(|e| refused(&e))?,
                Published::Directory(files) => {
                    for (path, bytes) in files {
                        let file = root.join(path);
                        if let Some(parent) = file.parent() {
                            std::fs::create_dir_all(parent).map_err(|e| refused(&e))?;
                        }
                        std::fs::write(file, bytes).map_err(|e| refused(&e))?;
                    }
                }
            }
            backend
                .path(
                    &call,
                    &workspace,
                    &format!("/work/{name}"),
                    &tokio_util::task::TaskTracker::new(),
                )
                .await
                .map_err(|e| refused(&e))?;
        }
        run.persisted().await.map_err(|e| refused(&e))?;
        Ok(claimed.lease.execution_id)
    }

    /// Claim the tenant's next due execution and record one pending approval
    /// occurrence, `invocation_count` distinct invocation records (spanning
    /// multiple 200-row pages), and two file publications sharing the same
    /// `(step_id, name)` at distinct `(item, iteration, attempt)` coordinates.
    ///
    /// Returns `(execution_id, approval_id)` once the accepted state revision
    /// is durable in Bifrost. Only for servers running no verification runtime.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when claiming, recording,
    /// publishing, or persisting the execution state fails.
    pub async fn seed_board_execution_evidence(
        &self,
        state: &AppState,
        invocation_count: u32,
        approval_step: &str,
        approval_message: &str,
        publications: &[(Producer, &str, Vec<u8>)],
    ) -> Result<(ExecutionId, ApprovalId), VerificationFixtureError> {
        let refused =
            |error: &dyn std::fmt::Debug| VerificationFixtureError::Card(format!("{error:?}"));
        let (claimed, run) = self.claim_state(state).await?;
        let run = run.map_err(|e| refused(&e))?;

        let batch_step = TaskId::new("batch").map_err(|e| refused(&e))?;
        for attempt in 1..=invocation_count {
            run.begin(&Producer {
                step_id: batch_step.clone(),
                item_index: None,
                iteration_index: None,
                attempt,
            })
            .map_err(|e| refused(&e))?;
        }

        let scope = {
            let mut conn = self.postgres.tenant_conn(self.tenant).await?;
            let scopes = wyrd_sql::queries::cards::card_scopes(
                &mut conn,
                std::slice::from_ref(&claimed.verifier_card_uid),
            )
            .await
            .map_err(|e| refused(&e))?;
            conn.commit().await?;
            scopes
                .get(&claimed.verifier_card_uid)
                .cloned()
                .ok_or_else(|| {
                    VerificationFixtureError::Card(
                        "the claimed Verifier has no registered Card".to_owned(),
                    )
                })?
        };
        let principal = granted(&self.actor, Permission::verifier_run(scope));
        let caller = Caller {
            data_tenant_id: self.tenant,
            principal,
            request_id: RequestId::now_v7(),
            delegation_chain: Vec::new(),
            executed_by: None,
        };
        let limits = HostedLimits::default();
        let backend = Publications::new(state.verification_state(), &caller, &run, limits);
        let workspace =
            Arc::new(Workspace::materialize(Vec::new(), limits, None).map_err(|e| refused(&e))?);
        for (at, (producer, name, bytes)) in publications.iter().enumerate() {
            run.begin(producer).map_err(|e| refused(&e))?;
            let call = PublishCall {
                id: format!("board-pub-{at}"),
                producer: producer.clone(),
                name: PublicationName::new(*name).map_err(|e| refused(&e))?,
            };
            let local_name = format!("pub-{at}-{name}");
            let file_path = workspace.work_dir().join(&local_name);
            std::fs::write(&file_path, bytes).map_err(|e| refused(&e))?;
            backend
                .path(
                    &call,
                    &workspace,
                    &format!("/work/{local_name}"),
                    &tokio_util::task::TaskTracker::new(),
                )
                .await
                .map_err(|e| refused(&e))?;
        }

        let occurrence = ApprovalOccurrence {
            step: TaskId::new(approval_step).map_err(|e| refused(&e))?,
            item: None,
            iteration: None,
            message: approval_message.to_owned(),
        };
        run.reached(&occurrence).map_err(|e| refused(&e))?;
        run.persisted().await.map_err(|e| refused(&e))?;
        let aid = approval_id(claimed.lease.execution_id, &occurrence);
        Ok((claimed.lease.execution_id, aid))
    }

    /// Seed the four runner-only pieces of board UI evidence in this tenant:
    ///
    /// 1. `group`: a completed group execution (`origin = 'group'`) whose
    ///    `members` slot records one completed member (`result_id: Some`) and
    ///    one absent member (`result_id: None`) whose execution completes
    ///    after the snapshot cutoff.
    /// 2. `report`: a completed review execution whose Verifier declares both
    ///    a failed `decoy` step emitting a decoy `code_review` envelope and a
    ///    succeeded `review` (`foreach: { count: 2 }`) step whose item `1`
    ///    holds the authoritative `code_review` report and finding.
    /// 3. `publications`: a leased execution publishing one JSON value and one
    ///    directory containing a text entry at `(item = 0, iter = 0, attempt = 1)`.
    /// 4. `expired`: an execution terminated as `timed_out` without a verdict.
    ///
    /// Returns the JSON payload matching `tests/support/board.ts::RunnerEvidence`.
    /// Callers must flush Bifrost after calling this method.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when registering Cards, staging
    /// Bifrost rows, publishing artifacts, or terminating the timed-out row fails.
    pub async fn seed_board_runner_evidence(
        &self,
        state: &AppState,
        subject: &CardUid,
        verifier: &CardUid,
    ) -> Result<Value, VerificationFixtureError> {
        use std::sync::Mutex;
        use wyrd_server_verification::inputs::{
            GroupSelector, SelectionRange, SlotSelection, SourceRef,
        };
        use wyrd_spec::card::verifier::SourceText;
        use wyrd_spec::ids::VerificationResultId;
        use wyrd_spec::verification::execution::{ExecutedOutcome, StepResult, StepStatus};
        use wyrd_spec::verification::{VerificationError, VerificationVerdict};
        use wyrd_sql::queries::verifier_executions::TerminalStatus;

        let refused =
            |error: &dyn std::fmt::Debug| VerificationFixtureError::Card(format!("{error:?}"));
        let subject_scope = {
            let mut conn = self.postgres.tenant_conn(self.tenant).await?;
            let scopes =
                wyrd_sql::queries::cards::card_scopes(&mut conn, std::slice::from_ref(subject))
                    .await
                    .map_err(|e| refused(&e))?;
            conn.commit().await?;
            scopes.get(subject).cloned().ok_or_else(|| {
                VerificationFixtureError::Card(format!("subject {subject} has no Card scope"))
            })?
        };
        let stage_input = |execution_id: ExecutionId,
                           verifier_uid: &CardUid,
                           at: chrono::DateTime<Utc>,
                           record: InputRecord<'_>|
         -> Result<(), VerificationFixtureError> {
            let row = ResultPayloadBuilder::new(
                ResultRun {
                    execution_id,
                    run_id: None,
                    verifier_version: "1.0.0",
                    card_uid: subject,
                    subject: Some(&subject_scope),
                    owner_card_uid: Some(subject),
                    group_id: None,
                    deployment_environment: Some("prod"),
                    binding_id: None,
                    trigger: None,
                    window: None,
                },
                verifier_uid,
                at,
                at,
            )
            .inputs(record)
            .map_err(|e| refused(&e))?;
            if !self.outbox.stage(
                self.tenant,
                ScribeWrite::ExecutionInputs {
                    row,
                    attribution: Attribution::new(self.actor.id, self.actor.id),
                    queued: None,
                },
            ) {
                return Err(VerificationFixtureError::Card(
                    "scribe outbox refused execution_inputs row".to_owned(),
                ));
            }
            Ok(())
        };
        let stage_result = |execution_id: ExecutionId,
                            verifier_uid: &CardUid,
                            result_id: VerificationResultId,
                            at: chrono::DateTime<Utc>,
                            outcome: &ExecutedOutcome|
         -> Result<(), VerificationFixtureError> {
            let payload = ResultPayloadBuilder::new(
                ResultRun {
                    execution_id,
                    run_id: None,
                    verifier_version: "1.0.0",
                    card_uid: subject,
                    subject: Some(&subject_scope),
                    owner_card_uid: Some(subject),
                    group_id: None,
                    deployment_environment: Some("prod"),
                    binding_id: None,
                    trigger: None,
                    window: None,
                },
                verifier_uid,
                at,
                at,
            )
            .build_as(result_id, outcome)
            .map_err(|e| refused(&e))?;
            if !self.outbox.stage(
                self.tenant,
                ScribeWrite::Result {
                    payload,
                    attribution: Attribution::new(self.actor.id, self.actor.id),
                    acked: Mutex::new(None),
                },
            ) {
                return Err(VerificationFixtureError::Card(
                    "scribe outbox refused verification result".to_owned(),
                ));
            }
            Ok(())
        };

        let now = Utc::now();
        let before_cutoff = now - chrono::Duration::seconds(30);
        let after_cutoff = now - chrono::Duration::seconds(5);
        let direct = BTreeMap::new();
        let passed_outcome = ExecutedOutcome {
            verdict: VerificationVerdict::Passed,
            requirements: Vec::new(),
            steps: Vec::new(),
            evidence: BTreeMap::new(),
        };

        // 1. Group snapshot: one recorded member and one absent member that completes later.
        let recorded_exec_id = ExecutionId::new_v7();
        let recorded_result_id = VerificationResultId::new_v7();
        let absent_exec_id = ExecutionId::new_v7();
        let absent_result_id = VerificationResultId::new_v7();
        let group_exec_id = ExecutionId::new_v7();
        let group_result_id = VerificationResultId::new_v7();
        stage_input(
            recorded_exec_id,
            verifier,
            before_cutoff,
            InputRecord::Direct(&direct),
        )?;
        stage_result(
            recorded_exec_id,
            verifier,
            recorded_result_id,
            before_cutoff,
            &passed_outcome,
        )?;
        stage_input(
            absent_exec_id,
            verifier,
            before_cutoff,
            InputRecord::Direct(&direct),
        )?;
        let members_slot = SlotName::new("members").map_err(|e| refused(&e))?;
        let slot_ref: SourceText =
            serde_json::from_value(serde_json::json!("inputs.members")).map_err(|e| refused(&e))?;
        let selector = GroupSelector {
            range: SelectionRange {
                start: now - chrono::Duration::hours(1),
                end: now - chrono::Duration::seconds(15),
            },
            slots: BTreeMap::from([(
                members_slot,
                SlotSelection {
                    reference: slot_ref,
                    executions: vec![
                        SourceRef {
                            execution_id: recorded_exec_id,
                            result_id: Some(recorded_result_id),
                        },
                        SourceRef {
                            execution_id: absent_exec_id,
                            result_id: None,
                        },
                    ],
                },
            )]),
        };
        stage_input(
            group_exec_id,
            verifier,
            now - chrono::Duration::seconds(15),
            InputRecord::Group(&selector),
        )?;
        stage_result(
            group_exec_id,
            verifier,
            group_result_id,
            now - chrono::Duration::seconds(15),
            &passed_outcome,
        )?;
        // Absent member completes AFTER the group cutoff.
        stage_result(
            absent_exec_id,
            verifier,
            absent_result_id,
            after_cutoff,
            &passed_outcome,
        )?;

        // 2. Review report: failed decoy step + succeeded fanout step selecting item 1.
        let review_verifier = self
            .verifier(
                "board-review-verifier",
                &serde_json::json!({
                    "steps": [
                        {
                            "id": "decoy",
                            "action": { "kind": "approval", "message": "Decoy branch" }
                        },
                        {
                            "id": "review",
                            "foreach": { "count": 2 },
                            "action": { "kind": "approval", "message": "Review item" }
                        }
                    ]
                }),
            )
            .await?;
        let finding_id = "F-1";
        let finding_title = "Authoritative review finding";
        let decoy_finding_title = "Decoy failed-step finding";
        let decoy_report = serde_json::json!({
            "format": "code_review",
            "version": 1,
            "summary": "Decoy failed step summary.",
            "coverage": { "complete": true, "limitations": [] },
            "findings": [{
                "id": "D-1",
                "severity": "medium",
                "confidence": "medium",
                "title": decoy_finding_title,
                "explanation": "Emitted by a failed step that select_report ignores.",
                "locations": [],
                "evidence": [],
                "remediation": null
            }]
        });
        let authoritative_report = serde_json::json!({
            "format": "code_review",
            "version": 1,
            "summary": "Authoritative fanout review summary.",
            "coverage": { "complete": true, "limitations": [] },
            "findings": [{
                "id": finding_id,
                "severity": "high",
                "confidence": "high",
                "title": finding_title,
                "explanation": "Authoritative finding from review[1].",
                "locations": [],
                "evidence": [],
                "remediation": null
            }]
        });
        let report_exec_id = ExecutionId::new_v7();
        let report_result_id = VerificationResultId::new_v7();
        let report_outcome = ExecutedOutcome {
            verdict: VerificationVerdict::Failed,
            requirements: Vec::new(),
            steps: vec![
                StepResult {
                    id: TaskId::new("decoy").map_err(|e| refused(&e))?,
                    status: StepStatus::Failed,
                    output: Some(decoy_report),
                    attempts: 1,
                    duration_ms: 12,
                    reason: Some("decoy step failed".to_owned()),
                    provenance: None,
                    tool_calls: Vec::new(),
                },
                StepResult {
                    id: TaskId::new("review").map_err(|e| refused(&e))?,
                    status: StepStatus::Succeeded,
                    output: Some(serde_json::json!([null, authoritative_report])),
                    attempts: 1,
                    duration_ms: 25,
                    reason: None,
                    provenance: None,
                    tool_calls: Vec::new(),
                },
            ],
            evidence: BTreeMap::new(),
        };
        stage_input(
            report_exec_id,
            &review_verifier,
            after_cutoff,
            InputRecord::Direct(&direct),
        )?;
        stage_result(
            report_exec_id,
            &review_verifier,
            report_result_id,
            after_cutoff,
            &report_outcome,
        )?;

        // 3. Publications: JSON value + directory entry at (item = 0, iter = 0, attempt = 1).
        self.submit(verifier, subject, BTreeMap::new()).await?;
        let (pub_claimed, pub_run) = self.claim_state(state).await?;
        let pub_run = pub_run.map_err(|e| refused(&e))?;
        let pub_producer = Producer {
            step_id: TaskId::new("bundle").map_err(|e| refused(&e))?,
            item_index: Some(0),
            iteration_index: Some(0),
            attempt: 1,
        };
        pub_run.begin(&pub_producer).map_err(|e| refused(&e))?;
        let verifier_scope = {
            let mut conn = self.postgres.tenant_conn(self.tenant).await?;
            let scopes = wyrd_sql::queries::cards::card_scopes(
                &mut conn,
                std::slice::from_ref(&pub_claimed.verifier_card_uid),
            )
            .await
            .map_err(|e| refused(&e))?;
            conn.commit().await?;
            scopes
                .get(&pub_claimed.verifier_card_uid)
                .cloned()
                .ok_or_else(|| {
                    VerificationFixtureError::Card(
                        "publications Verifier has no Card scope".to_owned(),
                    )
                })?
        };
        let pub_caller = Caller {
            data_tenant_id: self.tenant,
            principal: granted(&self.actor, Permission::verifier_run(verifier_scope)),
            request_id: RequestId::now_v7(),
            delegation_chain: Vec::new(),
            executed_by: None,
        };
        let limits = HostedLimits::default();
        let backend = Publications::new(state.verification_state(), &pub_caller, &pub_run, limits);
        let workspace =
            Arc::new(Workspace::materialize(Vec::new(), limits, None).map_err(|e| refused(&e))?);
        let json_value = serde_json::json!({ "status": "ok", "checks": 3 });
        backend
            .json(
                &PublishCall {
                    id: "board-runner-json".to_owned(),
                    producer: pub_producer.clone(),
                    name: PublicationName::new("summary").map_err(|e| refused(&e))?,
                },
                json_value.clone(),
            )
            .map_err(|e| refused(&e))?;
        let dir_rel_path = "notes/detail.txt";
        let dir_text = "Directory entry exact bytes\n";
        let dir_file = workspace.work_dir().join("bundle").join(dir_rel_path);
        if let Some(parent) = dir_file.parent() {
            std::fs::create_dir_all(parent).map_err(|e| refused(&e))?;
        }
        std::fs::write(&dir_file, dir_text.as_bytes()).map_err(|e| refused(&e))?;
        backend
            .path(
                &PublishCall {
                    id: "board-runner-dir".to_owned(),
                    producer: pub_producer,
                    name: PublicationName::new("bundle").map_err(|e| refused(&e))?,
                },
                &workspace,
                "/work/bundle",
                &tokio_util::task::TaskTracker::new(),
            )
            .await
            .map_err(|e| refused(&e))?;
        pub_run.persisted().await.map_err(|e| refused(&e))?;
        let pub_exec_id = pub_claimed.lease.execution_id;

        // 4. Expired execution: timed out without a verdict via the queue owner.
        self.submit(verifier, subject, BTreeMap::new()).await?;
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let expired_claimed = VerifierExecutionQueue::default()
            .claim(
                &mut conn,
                chrono::Duration::minutes(30),
                chrono::Duration::minutes(30),
                1,
            )
            .await?
            .pop()
            .ok_or_else(|| {
                VerificationFixtureError::NotEnqueued("expired execution not claimable".to_owned())
            })?;
        let expired_exec_id = expired_claimed.lease.execution_id;
        VerifierExecutionQueue::default()
            .terminate(
                &mut conn,
                expired_claimed.lease,
                TerminalStatus::TimedOut,
                &VerificationError {
                    code: "WYRD_VERIFY_504_TIMEOUT".to_owned(),
                    message: "Execution exceeded its verification deadline.".to_owned(),
                },
            )
            .await?;
        conn.commit().await?;

        Ok(serde_json::json!({
            "group": {
                "executionId": group_exec_id.to_string(),
                "slot": "members",
                "recordedExecutionId": recorded_exec_id.to_string(),
                "recordedResultId": recorded_result_id.to_string(),
                "absentExecutionId": absent_exec_id.to_string(),
            },
            "report": {
                "executionId": report_exec_id.to_string(),
                "sourceStep": "review",
                "sourceItem": 1,
                "findingId": finding_id,
                "findingTitle": finding_title,
                "decoyFindingTitle": decoy_finding_title,
            },
            "publications": {
                "executionId": pub_exec_id.to_string(),
                "json": {
                    "step": "bundle",
                    "name": "summary",
                    "attempt": 1,
                    "value": json_value,
                },
                "directory": {
                    "step": "bundle",
                    "name": "bundle",
                    "attempt": 1,
                    "path": dir_rel_path,
                    "text": dir_text,
                },
            },
            "expired": {
                "executionId": expired_exec_id.to_string(),
            },
        }))
    }

    /// Read one execution's durable state.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the execution cannot be read.
    pub async fn execution(
        &self,
        execution: ExecutionId,
    ) -> Result<ExecutionRow, VerificationFixtureError> {
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let (status, attempts, result_id, error_code) = sqlx::query_as(
            "SELECT status, attempts, result_id, error->>'code' \
             FROM wyrd.verifier_executions WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await?;
        Ok(ExecutionRow {
            status,
            attempts,
            result_id,
            error_code,
        })
    }

    /// The accepted Bifrost state of `execution`, read as the tenant's
    /// SYSTEM principal through `state`; `None` when no revision was ever
    /// accepted.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the read authority does not
    /// resolve or the accepted revision is unreadable.
    pub async fn execution_state(
        &self,
        state: &AppState,
        execution: ExecutionId,
    ) -> Result<Option<ExecutionState>, VerificationFixtureError> {
        let query = self.system_query(state).await?;
        let accepted = accepted(execution, &InputResolver::new(&query, None))
            .await
            .map_err(|error| VerificationFixtureError::Card(format!("{error:?}")))?;
        Ok((accepted.0 > 0).then_some(accepted.1))
    }

    /// Claim the tenant's next due execution as a worker would, then
    /// recover its accepted Bifrost state as the tenant's SYSTEM principal.
    /// The returned state's lease is never lost, so its revisions retry
    /// until Scribe accepts them.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when nothing is claimable or the
    /// claim or read authority fails; a state that cannot be recovered is the
    /// inner [`StateError`].
    pub async fn claim_state(
        &self,
        state: &AppState,
    ) -> Result<(ClaimedExecution, Result<HostedRunState, StateError>), VerificationFixtureError>
    {
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let claimed = VerifierExecutionQueue::default()
            .claim(
                &mut conn,
                chrono::Duration::minutes(30),
                chrono::Duration::minutes(30),
                1,
            )
            .await?
            .pop()
            .ok_or_else(|| {
                VerificationFixtureError::NotEnqueued("nothing is claimable".to_owned())
            })?;
        let mut exact = async |uid| {
            get_card_by_uid(&mut conn, uid)
                .await
                .map(|card| wyrd_spec::reference::CardRef {
                    kind: card.kind,
                    name: card.name,
                    version: card.version,
                    uid: Some(card.card_uid),
                })
                .map_err(|error| VerificationFixtureError::Card(error.to_string()))
        };
        let verifier = exact(&claimed.verifier_card_uid).await?;
        let subject = exact(&claimed.card_uid).await?;
        conn.commit().await?;
        let query = self.system_query(state).await?;
        let run = recover(
            state.verification_state(),
            Arc::clone(state.bifrost.scribe_outbox()),
            self.tenant,
            StateRow {
                execution_id: claimed.lease.execution_id,
                verifier_uid: claimed.verifier_card_uid.clone(),
                card_uid: claimed.card_uid.clone(),
                owner_card_uid: claimed.owner_card_uid.clone(),
                run_id: None,
                deployment_environment: claimed.deployment_environment.clone(),
                attribution: claimed.attribution,
                identity: ExecutionIdentity {
                    verifier,
                    subject,
                    deployment_environment: claimed.deployment_environment.clone(),
                    group_id: claimed.group_id.clone(),
                    owner_card_uid: claimed.owner_card_uid.clone(),
                },
            },
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            CancellationToken::new(),
            &InputResolver::new(&query, None),
        )
        .await;
        Ok((claimed, run))
    }

    /// Expire `execution`'s lease on the database clock, so the next claim
    /// takes it over.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the update fails.
    pub async fn expire_lease(
        &self,
        execution: ExecutionId,
    ) -> Result<(), VerificationFixtureError> {
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        sqlx::query(
            "UPDATE wyrd.verifier_executions SET lease_expires_at = statement_timestamp() \
             WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .execute(&mut **conn.transaction())
        .await?;
        conn.commit().await?;
        Ok(())
    }

    /// A query caller reading the tenant's execution records as its SYSTEM
    /// principal.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the read authority does not
    /// resolve.
    async fn system_query(
        &self,
        state: &AppState,
    ) -> Result<AuthorizedQueryRunner, VerificationFixtureError> {
        let tables = ["execution_inputs", "execution_outputs", "execution_events"]
            .map(|name| TableRef::new(BifrostNamespace::Verification, name));
        let read = SystemReadAuthority::resolve(
            &state.bifrost,
            &state.postgres,
            self.tenant,
            Some(PrincipalId::new(self.system_principal)),
            &tables,
        )
        .await
        .map_err(|error| VerificationFixtureError::Card(format!("{error:?}")))?;
        Ok(AuthorizedQueryRunner::new(
            Arc::clone(&state.bifrost),
            read.into_context(),
            CancellationToken::new(),
        ))
    }

    /// Every execution of this tenant in the queue its server serves, oldest
    /// first.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the executions cannot be read.
    pub async fn executions(&self) -> Result<Vec<ExecutionId>, VerificationFixtureError> {
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(if self.postgres.selects_progress() {
            "SELECT execution_id FROM wyrd.verification_queue ORDER BY created_at, execution_id"
        } else {
            "SELECT execution_id FROM wyrd.verifier_executions ORDER BY created_at, execution_id"
        })
        .fetch_all(&mut **conn.transaction())
        .await?;
        ids.into_iter()
            .map(|id| {
                ExecutionId::new(id)
                    .map_err(|error| VerificationFixtureError::Card(error.to_string()))
            })
            .collect()
    }

    /// Insert `card` as an active registered row and return its UID.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when a registry write fails.
    async fn insert(
        &self,
        conn: &mut TenantConn<'_>,
        card: &Card,
    ) -> Result<CardUid, VerificationFixtureError> {
        let operation_id = DeclarationOperationId::new(Uuid::now_v7());
        let key = Uuid::now_v7().to_string();
        insert_declaration_operation(
            conn,
            NewDeclarationOperation {
                operation_id,
                attribution: Attribution::direct(self.actor.id),
                idempotency_key: &key,
                request_hash: "request-hash",
            },
        )
        .await
        .map_err(|error| VerificationFixtureError::Card(error.to_string()))?;
        let card_uid = CardUid::from_uuid(Uuid::now_v7())
            .map_err(|error| VerificationFixtureError::Card(error.to_string()))?;
        let uid = insert_card_row(
            conn,
            NewCardRow {
                card,
                card_uid,
                attribution: Attribution::direct(self.actor.id),
                operation_id,
                status: CardStatus::Pending,
                spec_hash: "spec-hash",
                artifact_hash: None,
                reconcile_delay: std::time::Duration::ZERO,
            },
        )
        .await
        .map_err(|error| VerificationFixtureError::Card(error.to_string()))?
        .card_uid;
        sqlx::query("UPDATE wyrd.cards SET status = 'active' WHERE card_uid = $1")
            .bind(uid.as_uuid())
            .execute(&mut **conn.transaction())
            .await?;
        Ok(uid)
    }
}

/// Build one `kind` Card named `name` at `version` with `spec`.
///
/// # Errors
/// Returns [`VerificationFixtureError::Card`] when the fixture JSON does not
/// deserialize as a Card.
fn card(
    kind: &str,
    name: &str,
    version: &str,
    spec: &Value,
) -> Result<Card, VerificationFixtureError> {
    serde_json::from_value(serde_json::json!({
        "apiVersion": "wyrd/v1",
        "kind": kind,
        "metadata": { "name": name, "version": version },
        "spec": spec,
        "relationships": { "outbound": [], "inbound": [] }
    }))
    .map_err(|error| VerificationFixtureError::Card(error.to_string()))
}

/// A building-block Verifier spec whose one requirement is the drift check
/// `drift` over a `samples` slot measuring `metric`.
fn drift_spec(metric: &str, drift: Value) -> Value {
    let mut check = serde_json::json!({ "kind": "drift", "on": "inputs.samples" });
    if let (Some(check), Value::Object(drift)) = (check.as_object_mut(), drift) {
        check.extend(drift);
    }
    serde_json::json!({
        "inputs": { "samples": { "type": "samples", "features": [metric] } },
        "requirements": [{ "id": "drift", "statement": "The window does not drift.", "check": check }]
    })
}

/// `principal` with `permission` added to its current grants.
fn granted(principal: &Principal, permission: Permission) -> Principal {
    let mut grants = principal.effective_permissions.grants().clone();
    grants.insert(permission);
    let mut principal = principal.clone();
    principal.effective_permissions = grants.into();
    principal
}

pub use wyrd_dev_fixtures::authoring::{
    card_authoring_release_input_schemas, card_authoring_report_schema,
};
