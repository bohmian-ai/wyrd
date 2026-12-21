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
use vala_verify::blocks::Checkpoints as _;
use wyrd_runtime::principal::{Principal, PrincipalId, PrincipalKind};
use wyrd_runtime::{AcceptedAuthority, Permission, PermissionSet};
use wyrd_server::components::auth::Caller;
use wyrd_server::query::scheduled::ScheduledQueryCaller;
use wyrd_server::scribe_outbox::{ScribeOutbox, ScribeWrite};
use wyrd_server::verification::authority::SystemReadAuthority;
use wyrd_server::verification::hosted::HostedLimits;
use wyrd_server::verification::hosted::publications::{Publications, PublishCall};
use wyrd_server::verification::hosted::workspace::Workspace;
use wyrd_server::verification::inputs::InputResolver;
use wyrd_server::verification::results::{InputRecord, ResultPayloadBuilder, ResultRun};
use wyrd_server::verification::state::{RunState, StateError, StateRow};
use wyrd_server::{AppState, declare_card};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::card::verifier::{OWNER_OCCURRENCE_KEY, VerifierSpec};
use wyrd_spec::envelope::{Card, CardKind};
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, SlotName};
use wyrd_spec::registry::{DeclarationOperationId, DeclareCardRequest};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::verification::execution::{InputDeclaration, Producer, VerificationRequest};
use wyrd_spec::verification::state::{ExecutionIdentity, ExecutionState};
use wyrd_spec::verification::{PublicationName, TaskId};
use wyrd_sql::queries::cards::{
    NewCardRow, NewDeclarationOperation, get_card_by_uid, insert_card_row,
    insert_declaration_operation,
};
use wyrd_sql::queries::drift_baselines::DriftBaselineQueue;
use wyrd_sql::queries::verification::{
    BindingActivation, FrozenTarget, NewBinding, project_bindings, record_machine_authentication,
};
use wyrd_sql::queries::verifier_executions::{
    ClaimedExecution, Submission, SubmissionOutcome, VerifierExecutionQueue,
};
use wyrd_sql::row_types::cards::CardStatus;
use wyrd_sql::{SqlError, TenantConn, WyrdPostgres};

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
        let response = declare_card(&self.state, &caller, &Uuid::now_v7().to_string(), request)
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

    /// Register one Operator Card named `name` with `spec` directly, skipping
    /// registration's connection-authority check; runtime tests use it for
    /// connection-less HTTP Operators.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when `spec` is not an Operator
    /// spec or a write fails.
    pub async fn operator(
        &self,
        name: &str,
        spec: &Value,
    ) -> Result<CardUid, VerificationFixtureError> {
        let card = card("Operator", name, "1.0.0", spec)?;
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let uid = self.insert(&mut conn, &card).await?;
        conn.commit().await?;
        Ok(uid)
    }

    /// Project one scheduled binding of `verifier` owned by the Service
    /// `owner` and verifying `subject`, dispatching `operators` on failure.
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
        operators: Vec<FrozenTarget>,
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
                trigger: FrozenTarget::Digest("sha256:trigger".to_owned()),
                operators,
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
                run.begin(&producer).await.map_err(|e| refused(&e))?;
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
        let backend = Publications::new(state, &caller, &run, limits);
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
        let accepted = RunState::accepted(execution, &InputResolver::new(&query, None))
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
    ) -> Result<(ClaimedExecution, Result<RunState, StateError>), VerificationFixtureError> {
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
        let run = RunState::recover(
            state,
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
    ) -> Result<ScheduledQueryCaller, VerificationFixtureError> {
        let tables = ["execution_inputs", "execution_outputs", "execution_events"]
            .map(|name| TableRef::new(BifrostNamespace::Verification, name));
        let read = SystemReadAuthority::resolve(
            state,
            self.tenant,
            Some(PrincipalId::new(self.system_principal)),
            &tables,
        )
        .await
        .map_err(|error| VerificationFixtureError::Card(format!("{error:?}")))?;
        Ok(ScheduledQueryCaller::new(
            state.clone(),
            read.into_context(),
            CancellationToken::new(),
        ))
    }

    /// Every execution of this tenant, oldest first.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the executions cannot be read.
    pub async fn executions(&self) -> Result<Vec<ExecutionId>, VerificationFixtureError> {
        let mut conn = self.postgres.tenant_conn(self.tenant).await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT execution_id FROM wyrd.verifier_executions ORDER BY created_at, execution_id",
        )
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

/// Returns the shared `recipient`, `purpose`, and `destination` JSON Schema
/// input slots for the `card_authoring` finance-release story.
#[must_use]
pub fn card_authoring_release_input_schemas() -> [(&'static str, Value); 3] {
    [
        (
            "recipient",
            serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["email", "authorized", "permitted_purposes"],
                "properties": {
                    "email": {"type": "string"},
                    "authorized": {"type": "boolean"},
                    "permitted_purposes": {"type": "array", "items": {"type": "string"}},
                },
            }),
        ),
        ("purpose", serde_json::json!({"type": "string"})),
        (
            "destination",
            serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["url", "encrypted", "restricted_access", "public_sharing"],
                "properties": {
                    "url": {"type": "string"},
                    "encrypted": {"type": "boolean"},
                    "restricted_access": {"type": "boolean"},
                    "public_sharing": {"type": "boolean"},
                },
            }),
        ),
    ]
}

/// Returns the shared `report` JSON Schema for the `card_authoring`
/// finance-release story.
#[must_use]
pub fn card_authoring_report_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["text"],
        "properties": {"text": {"type": "string"}},
    })
}
