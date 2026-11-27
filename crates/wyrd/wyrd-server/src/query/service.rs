//! Auth-bound adapters from Gate transports and typed plans into retained Oracle.

use vala_bifrost_redux::oracle::{AuthorizedQueryContext, OracleQueryStream, QueryIpcDecodeError};
use wyrd_runtime::{Action, Permission, PermissionDenyReason, PermissionVerdict, Resource};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{
    AuditOutcome, AuthMethod, BifrostQueryRequest, CancelRunningQueryResponse, RunningQuerySummary,
    ValidatePredicateRequest, ValidatePredicateResponse,
};
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::query_profile::{QueryExecutionProfile, QueryProfileHistoryEntry};

use crate::AppState;
use crate::audit;
use crate::components::auth::Caller;
use crate::http::error::permission_deny_reason_to_wyrd;
use crate::http::middleware::edge_timeout::EdgeTimer;

/// Authorization and audit owner for one authenticated query-plane operation.
///
/// Query authorization has two distinct stages and both belong here. Route
/// admission is deliberately coarse — a schema- or table-scoped grant cannot
/// satisfy an object-wide requirement, so an exact-global prerequisite would
/// reject every scoped principal before Oracle resolved which tables the SQL
/// touches. The authoritative object decision is taken inside Oracle against
/// the resolved scan set, and this owner records its denial. Lifecycle
/// operations, which name their target by request ID rather than by object,
/// take the exact decision here directly.
///
/// Every decision on either stage is staged on the process audit outbox before
/// the refusal is returned or the operation proceeds; no query-plane request
/// waits for, or fails on, the audit commit.
pub(crate) struct QueryAuthority<'a> {
    /// Shared server state containing authorization and durable audit staging.
    state: &'a AppState,
    /// Authenticated caller whose tenant and request spine own the audit row.
    caller: &'a Caller,
    /// Stable operation name for the public action being decided.
    operation: &'static str,
    /// Redacted resource, optionally qualified by target request ID.
    resource: String,
    /// Existing permission required by every public query-plane action.
    permission: Permission,
}

impl<'a> QueryAuthority<'a> {
    /// Binds one operation and redacted resource to the query-read permission.
    pub(crate) fn new(
        state: &'a AppState,
        caller: &'a Caller,
        operation: &'static str,
        resource: impl Into<String>,
    ) -> Self {
        Self {
            state,
            caller,
            operation,
            resource: resource.into(),
            permission: Permission::bifrost_query_read(),
        }
    }

    /// Binds one lifecycle operation to its authenticated caller and redacted target.
    fn lifecycle(
        state: &'a AppState,
        caller: &'a Caller,
        operation: &'static str,
        request_id: Option<&RequestId>,
    ) -> Self {
        let resource = request_id.map_or_else(
            || "vala.query.lifecycle".to_owned(),
            |request_id| format!("vala.query.lifecycle/{request_id}"),
        );
        Self::new(state, caller, operation, resource)
    }

    /// Admits a request that holds the Bifrost read capability under some
    /// scope, or reads retained executions of some Card, which reaches the
    /// managed verification tables filtered to those Cards' rows.
    ///
    /// This is admission, never authorization: it proves only that the caller
    /// operates the Bifrost read surface at all. A principal admitted here is
    /// still refused every table its grants do not name.
    ///
    /// # Errors
    ///
    /// Returns the stable authorization denial after staging it.
    fn admit_capability(&self) -> Result<(), WyrdError> {
        if self.caller.principal.effective_permissions.reads_bifrost() {
            return Ok(());
        }
        Err(self.deny(PermissionDenyReason::Rbac {
            required: Box::new(self.permission.clone()),
            principal: self.caller.principal.id,
        }))
    }

    /// Authorizes one exact permission and stages a denial.
    ///
    /// Successful authorization deliberately stages no read-decision row here:
    /// retained Oracle stages the immutable visibility decision after planning
    /// and before any query data is read.
    ///
    /// # Errors
    ///
    /// Returns the stable authorization denial after staging it.
    pub(crate) fn authorize(&self) -> Result<(), WyrdError> {
        match self
            .state
            .auth
            .permission_check
            .check(&self.caller.principal, &self.permission)
        {
            PermissionVerdict::Allow => Ok(()),
            PermissionVerdict::Deny { reason } => Err(self.deny(reason)),
        }
    }

    /// Stages one authorization denial and returns what the caller sees.
    fn deny(&self, reason: PermissionDenyReason) -> WyrdError {
        self.stage(AuditOutcome::Denied);
        permission_deny_reason_to_wyrd(reason)
    }

    /// Stages the authoritative object denial Oracle already decided.
    ///
    /// The row carries only the caller, the operation, and the operation-only
    /// permission token. The refused table never enters the audit payload: the
    /// object identity stays inside Oracle, exactly as the raw SQL does.
    ///
    /// Returns the caller's original stable query-forbidden error unchanged.
    pub(crate) fn record_object_denial(&self, denial: WyrdError) -> WyrdError {
        self.stage(AuditOutcome::Denied);
        denial
    }

    /// Stages the allowed decision before the lifecycle owner is dispatched.
    ///
    /// A lifecycle operation has no later Oracle read decision to carry its
    /// `allowed` row, so the boundary stages it here, before dispatch. The row
    /// states only that the caller was permitted; whether the owner then
    /// succeeded is lifecycle state, not an authorization decision.
    fn record_admission(&self) {
        self.stage(AuditOutcome::Allowed);
    }

    /// Stages one decision row for this operation on the process audit outbox.
    fn stage(&self, outcome: AuditOutcome) {
        self.state.bifrost.scribe_outbox().stage(
            self.caller.data_tenant_id,
            audit::audit_event(
                self.caller,
                self.operation,
                &self.resource,
                &self.permission.to_string(),
                outcome,
            ),
        );
    }
}

/// Converts the authenticated server caller into Oracle's exact context.
///
/// The verified delegation chain and any SYSTEM executor travel with the
/// effective principal so both local and forwarded execution build the same
/// attributed read decision.
///
/// The system owner is never a token caller's tenant: its diagnostic spans
/// are read only through the platform telemetry routes, so a caller naming it
/// is refused here.
///
/// # Errors
///
/// Returns the tenant invariant error if the principal and extractor tenant
/// disagree or name the system owner.
pub(crate) fn oracle_context(caller: &Caller) -> Result<AuthorizedQueryContext, WyrdError> {
    if caller.data_tenant_id == wyrd_spec::DataTenantId::SYSTEM_OWNER {
        return Err(wyrd_spec::vala::error::BifrostError::QueryTenantInvariant.into());
    }
    AuthorizedQueryContext::try_new(
        caller.principal.clone(),
        caller.data_tenant_id,
        caller.request_id.clone(),
        None,
        AuthMethod::Jwt,
        Permission::bifrost_query_read(),
    )
    .map(|context| {
        context
            .with_delegation_chain(caller.delegation_chain.clone())
            .executed_by(caller.executed_by)
    })
    .map_err(Into::into)
}

/// Authorizes and dispatches a public SQL request through the stable local Gate.
///
/// Authorization always completes before the Gate inspects local Oracle
/// availability. The returned stream owns admission, cancellation, and cleanup
/// guards, so dropping it on transport cancellation stops query work.
///
/// An HTTP caller passes its [`EdgeTimer`]; it is handed off only after
/// capability admission, immediately before Gate dispatch synchronously reaches
/// the forwarder that captures the request's query deadline. Earlier work stays
/// bounded by the generic edge timeout. gRPC and MCP callers pass `None`.
///
/// # Errors
///
/// Returns authorization errors, Oracle role unavailable, or a stable
/// pre-stream Oracle query error.
pub async fn stream_query(
    state: AppState,
    caller: Caller,
    request: BifrostQueryRequest,
    edge_timer: Option<&EdgeTimer>,
) -> Result<OracleQueryStream, WyrdError> {
    stream_scoped_query(state, caller, request, edge_timer, None, None).await
}

/// [`stream_query`] restricted to one exact Service population and range.
///
/// `population`, resolved by the caller from a Service Card the caller may
/// read, and `range`, a chart's resolved range, ride on the Oracle context
/// so every scan is restricted before joins and aggregation; `None` for both
/// is exactly [`stream_query`].
///
/// # Errors
///
/// Every error of [`stream_query`], and
/// `WYRD_VALA_400_QUERY_POPULATION_UNSUPPORTED` when a scanned table cannot
/// be restricted to the population.
pub async fn stream_scoped_query(
    state: AppState,
    caller: Caller,
    request: BifrostQueryRequest,
    edge_timer: Option<&EdgeTimer>,
    population: Option<wyrd_spec::analytics::ResolvedPopulation>,
    range: Option<wyrd_spec::analytics::ResolvedRange>,
) -> Result<OracleQueryStream, WyrdError> {
    let authority = QueryAuthority::new(&state, &caller, "vala.query.sync", "vala.query");
    authority.admit_capability()?;
    let context = oracle_context(&caller)?
        .scoped_to(population)
        .bounded_to(range);
    if let Some(edge_timer) = edge_timer {
        edge_timer.hand_off();
    }
    match state.bifrost.query_sql(context, request).await {
        Ok(stream) => revalidated(&state, caller, stream).await,
        // Oracle took the authoritative object decision against its resolved
        // scan set. The tenant and principal are verified here, so the refusal
        // is recorded on the same audited boundary as a coarse route denial.
        Err(denial @ wyrd_spec::vala::error::BifrostError::QueryForbidden) => {
            Err(authority.record_object_denial(denial.into()))
        }
        Err(other) => Err(other.into()),
    }
}

/// The history recorder Oracle finishes every requested profile through:
/// it stages the compact document on the process Scribe outbox for the
/// query's tenant and returns, so recording never delays or fails a query.
/// A document that cannot be staged is logged and counted as a lost write.
pub(crate) fn query_profile_recorder(
    outbox: std::sync::Arc<crate::scribe_outbox::ScribeOutbox>,
) -> vala_bifrost_redux::oracle::QueryProfileRecorder {
    std::sync::Arc::new(move |tenant, attribution, profile| {
        let row = vala_bifrost_redux::tables::audit::stage_query_profile(
            profile,
            attribution,
            chrono::Utc::now(),
        )
        .inspect_err(|error| {
            tracing::error!(%error, request_id = %profile.request_id, "an executed query profile cannot be staged");
        })
        .ok();
        outbox.stage(tenant, crate::scribe_outbox::ScribeWrite::QueryProfile(row));
    })
}

/// Binds an admitted stream to the authority its request was authorized
/// under, so each later frame is released only while that authority is still
/// usable and unchanged. Work run under accepted authority keeps its frozen
/// limit and is not rebound to live grants.
///
/// # Errors
///
/// [`WyrdError::AuthorizationUnavailable`] or
/// [`WyrdError::PermissionUnauthenticated`] when the caller's authority is
/// already unusable or changed.
async fn revalidated(
    state: &AppState,
    caller: Caller,
    mut stream: OracleQueryStream,
) -> Result<OracleQueryStream, WyrdError> {
    if caller.executed_by.is_some() {
        return Ok(stream);
    }
    let mut authority = wyrd_auth::authority::StreamAuthority::admit(
        std::sync::Arc::clone(&state.auth.authority),
        state.postgres.wyrd().clone(),
        caller.principal,
        caller.delegation_chain,
    )
    .await?;
    let mut frames = stream.frames;
    stream.frames = Box::pin(async_stream::stream! {
        use futures_util::StreamExt as _;
        while let Some(frame) = frames.next().await {
            if let Err(error) = authority.revalidate().await {
                tracing::info!(%error, "query stream stopped: caller authority lost");
                yield Err(match error {
                    WyrdError::AuthorizationUnavailable { .. } => {
                        wyrd_spec::vala::error::BifrostError::QueryVisibilityUnavailable
                    }
                    _ => wyrd_spec::vala::error::BifrostError::QueryForbidden,
                });
                return;
            }
            yield frame;
        }
    });
    Ok(stream)
}

/// Reopens the executed profile of `request_id` from query history.
///
/// The retained document is read under the tenant's SYSTEM principal; the
/// original SQL is never executed again. The caller must have created the
/// query or hold `audit:read` history authority, and must currently hold
/// every source permission the query relied on: each table, the Cards whose
/// verification rows it read, and captured payload read. A label such as
/// tenant administrator grants nothing beyond those permissions, and a
/// revoked source permission denies the reopen on either path. The decision
/// is audited like any query-plane decision.
///
/// # Errors
///
/// Returns the stable capability denial,
/// `WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND` when no profile is retained
/// inside the deployment's retention window,
/// `WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN` when the caller may not reopen
/// it, and `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when history cannot
/// be read.
pub async fn get_query_profile(
    state: &AppState,
    caller: &Caller,
    request_id: RequestId,
) -> Result<QueryProfileHistoryEntry, WyrdError> {
    let authority = QueryAuthority::new(
        state,
        caller,
        "vala.query.profile.get",
        format!("vala.query.profile/{request_id}"),
    );
    authority.admit_capability()?;
    let (entry, creator) = retained_profile(state, caller.data_tenant_id, &request_id)
        .await?
        .ok_or(BifrostError::QueryProfileNotFound)?;
    let held = &caller.principal.effective_permissions;
    let history =
        creator == caller.principal.id.to_string() || held.contains(&Permission::audit_read());
    let sources = entry
        .profile
        .source_permissions
        .iter()
        .all(|required| held.contains(required));
    if !(history && sources) {
        tracing::info!(%request_id, history, sources, "query profile reopen refused");
        return Err(authority.record_object_denial(BifrostError::QueryProfileForbidden.into()));
    }
    authority.record_admission();
    Ok(entry)
}

/// The newest retained profile of `request_id` in `tenant` recorded inside
/// the deployment's retention window, with its creator's principal id.
///
/// # Errors
///
/// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the SYSTEM
/// read authority is unavailable or a stored row is malformed, and the
/// read's own error when it fails.
async fn retained_profile(
    state: &AppState,
    tenant: wyrd_spec::DataTenantId,
    request_id: &RequestId,
) -> Result<Option<(QueryProfileHistoryEntry, String)>, WyrdError> {
    use arrow::array::{Array as _, AsArray as _};
    use arrow::datatypes::TimestampMicrosecondType;
    use vala_bifrost_redux::catalog::TableRef;
    use vala_bifrost_redux::namespaces::BifrostNamespace;
    use vala_bifrost_redux::tables::DomainTable as _;
    use vala_bifrost_redux::tables::QueryProfilesTable;
    use wyrd_spec::vala::api::QueryParam;
    use wyrd_spec::vala::managed_columns::{SUB_PRINCIPAL_ID, WYRD_REQUEST_ID};

    let unavailable = |error: &dyn std::fmt::Display| {
        tracing::warn!(%error, "query profile history cannot be read");
        WyrdError::from(BifrostError::QueryVisibilityUnavailable)
    };
    let mut conn = state.registry_tenant_conn(tenant).await?;
    let system = wyrd_sql::queries::auth::service_accounts::system_principal_id(&mut conn)
        .await
        .map_err(|error| unavailable(&error))?;
    conn.commit().await.map_err(|error| unavailable(&error))?;
    let table = [TableRef::new(
        BifrostNamespace::Audit,
        QueryProfilesTable::NAME,
    )];
    let read = crate::verification::authority::SystemReadAuthority::resolve(
        state,
        tenant,
        system.map(wyrd_runtime::principal::PrincipalId::new),
        &table,
    )
    .await
    .map_err(|error| unavailable(&error))?;
    let retention = state.settings.query_profile_retention;
    #[cfg(feature = "test-support")]
    let retention = state
        .test_hooks
        .query_stream_fault
        .as_ref()
        .and_then(crate::state::QueryStreamFaultController::profile_retention)
        .unwrap_or(retention);
    let since = chrono::Utc::now()
        - chrono::Duration::from_std(retention).unwrap_or(chrono::TimeDelta::MAX);
    let mut rows = Vec::new();
    let caller = crate::query::scheduled::ScheduledQueryCaller::new(
        state.clone(),
        read.into_context(),
        tokio_util::sync::CancellationToken::new(),
    );
    let run = caller.run_with(
        BifrostQueryRequest {
            sql: format!(
                "SELECT profile_json, recorded_at, {SUB_PRINCIPAL_ID} \
                 FROM bifrost.system.query_profiles \
                 WHERE {WYRD_REQUEST_ID} = $1 AND recorded_at >= to_timestamp_micros($2) \
                 ORDER BY recorded_at DESC LIMIT 1"
            ),
            params: vec![
                QueryParam::String(request_id.as_str().to_owned()),
                QueryParam::Int(since.timestamp_micros()),
            ],
            deadline_ms: None,
            profile: false,
            row_limit: None,
        },
        |batch| {
            rows.push(batch);
            Ok(())
        },
    );
    match run.await {
        Err(error) if error.code() == crate::verification::inputs::TABLE_NOT_FOUND => {
            return Ok(None);
        }
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let Some(batch) = rows.iter().find(|batch| batch.num_rows() > 0) else {
        return Ok(None);
    };
    let text = |name: &str| {
        batch
            .column_by_name(name)
            .and_then(|column| column.as_string_opt::<i32>())
            .filter(|column| !column.is_null(0))
            .map(|column| column.value(0))
            .ok_or_else(|| unavailable(&name))
    };
    let profile = serde_json::from_str::<QueryExecutionProfile>(text("profile_json")?)
        .map_err(|error| unavailable(&error))?;
    profile.validate().map_err(|error| unavailable(&error))?;
    let recorded_at = batch
        .column_by_name("recorded_at")
        .and_then(|column| column.as_primitive_opt::<TimestampMicrosecondType>())
        .and_then(|column| chrono::DateTime::from_timestamp_micros(column.value(0)))
        .ok_or_else(|| unavailable(&"recorded_at"))?;
    let creator = text(SUB_PRINCIPAL_ID)?.to_owned();
    Ok(Some((
        QueryProfileHistoryEntry {
            recorded_at,
            profile,
        },
        creator,
    )))
}

/// Lists active queries visible to the authenticated tenant.
///
/// Cancelling this future abandons the pending distributed lookup; no query
/// lifecycle is changed.
///
/// # Errors
///
/// Returns stable authorization, role-availability, or owner-control errors.
pub async fn list_running_queries(
    state: &AppState,
    caller: &Caller,
) -> Result<Vec<RunningQuerySummary>, WyrdError> {
    let audit = QueryAuthority::lifecycle(state, caller, "vala.query.running.list", None);
    audit.authorize()?;
    audit.record_admission();
    match state.bifrost.query_controls() {
        Some(controls) => controls.list(caller.data_tenant_id).await,
        None => Err(wyrd_spec::vala::error::BifrostError::OracleRoleUnavailable.into()),
    }
}

/// Returns one active query visible to the authenticated tenant.
///
/// Cancelling this future abandons the pending distributed lookup; no query
/// lifecycle is changed.
///
/// # Errors
///
/// Returns stable authorization, role-availability, not-found, or conflict errors.
pub async fn get_running_query(
    state: &AppState,
    caller: &Caller,
    request_id: RequestId,
) -> Result<RunningQuerySummary, WyrdError> {
    let audit =
        QueryAuthority::lifecycle(state, caller, "vala.query.running.get", Some(&request_id));
    audit.authorize()?;
    audit.record_admission();
    match state.bifrost.query_controls() {
        Some(controls) => controls.get(caller.data_tenant_id, request_id).await,
        None => Err(wyrd_spec::vala::error::BifrostError::OracleRoleUnavailable.into()),
    }
}

/// Requests idempotent cancellation of one active query for the authenticated tenant.
///
/// Once any exact owner accepts cancellation, cancelling this future does not
/// reverse the owner-side transition.
///
/// # Errors
///
/// Returns stable authorization, role-availability, not-found, or conflict errors.
pub async fn cancel_running_query(
    state: &AppState,
    caller: &Caller,
    request_id: RequestId,
) -> Result<CancelRunningQueryResponse, WyrdError> {
    let audit = QueryAuthority::lifecycle(
        state,
        caller,
        "vala.query.running.cancel",
        Some(&request_id),
    );
    audit.authorize()?;
    audit.record_admission();
    match state.bifrost.query_controls() {
        Some(controls) => controls
            .cancel(caller.data_tenant_id, request_id)
            .await
            .map(|cancelled| CancelRunningQueryResponse {
                request_id: cancelled.request_id,
                cancellation_started: cancelled.cancellation_started,
            }),
        None => Err(wyrd_spec::vala::error::BifrostError::OracleRoleUnavailable.into()),
    }
}

/// Validates one optional `WHERE` predicate over a Bifrost table and returns it normalized.
///
/// Authorization precedes schema disclosure: the caller must hold the Bifrost
/// read capability and then the read grant on this exact table, the same
/// decision Oracle takes for a query; only after both does the table's schema
/// decide which columns the predicate may name. The payload columns of
/// `bifrost.gateway.calls` additionally need the payload-read grant. The
/// grammar itself is [`crate::query::floor::normalize_predicate`]. Nothing is
/// executed; every later query using the predicate is still authorized.
///
/// # Errors
///
/// Returns the stable authorization or query-forbidden denial (both staged
/// on the audit outbox), a validation error for an unknown namespace, the
/// catalog's not-found error for a table absent from the caller's tenant, or
/// [`wyrd_spec::vala::error::BifrostError::QueryInvalidSql`] for a predicate
/// outside the permitted grammar or columns.
pub async fn validate_predicate(
    state: &AppState,
    caller: &Caller,
    request: ValidatePredicateRequest,
) -> Result<ValidatePredicateResponse, WyrdError> {
    use vala_bifrost_redux::catalog::TableRef;
    use vala_bifrost_redux::tables::{CallsTable, DomainTable, managed_columns};

    let audit = QueryAuthority::new(state, caller, "vala.query.validate_predicate", "vala.query");
    audit.admit_capability()?;
    let catalog = state
        .bifrost
        .catalog()
        .ok_or(wyrd_spec::vala::error::BifrostError::ScribeRoleUnavailable)?;
    let table = TableRef::new(
        crate::bifrost::convert::namespace_from_wire(&request.namespace)?,
        request.name,
    );
    let uid = catalog
        .table_uid(&table, caller.data_tenant_id)
        .await
        .map_err(|error| WyrdError::from(error.into_public()))?;
    let granted = |permission: &Permission| {
        state
            .auth
            .permission_check
            .check(&caller.principal, permission)
            == PermissionVerdict::Allow
    };
    if !granted(&Permission {
        resource: Resource::BifrostQuery,
        action: Action::Read,
        scope: table.permission_scope(&uid),
    }) {
        return Err(
            audit.record_object_denial(wyrd_spec::vala::error::BifrostError::QueryForbidden.into())
        );
    }
    audit.record_admission();
    let description = catalog
        .describe_table(&table, caller.data_tenant_id)
        .await
        .map_err(|error| WyrdError::from(error.into_public()))?;
    let payload = table.fqn() == format!("bifrost.{}.{}", CallsTable::NAMESPACE, CallsTable::NAME)
        && !granted(&Permission::gateway_payload_read());
    let expression = crate::query::floor::normalize_predicate(&request.expression, |name| {
        if payload && CallsTable::SENSITIVE_PAYLOAD_COLUMNS.contains(&name) {
            return false;
        }
        managed_columns::is_managed_column(name)
            || description
                .user_fields
                .iter()
                .chain(&description.correlation_fields)
                .any(|field| field.name == name)
    })?;
    Ok(ValidatePredicateResponse { expression })
}

/// operators.
pub(crate) fn arrow_decode_error(error: QueryIpcDecodeError) -> WyrdError {
    WyrdError::Internal {
        message: "failed to decode Oracle Arrow batch".to_owned(),
        details: serde_json::json!({ "detail": error.to_string() }),
    }
}
/// Rebuilds the catalog error a failed query terminal carries.
///
/// The terminal holds the same problem the server returns before a stream
/// starts, so typed adapters rebuild it through the client's reconstruction;
/// a terminal with no problem is a generic execution failure.
pub(crate) fn terminal_error(problem: Option<&WyrdProblem>) -> WyrdError {
    problem.map_or_else(
        || wyrd_spec::vala::error::BifrostError::QueryExecutionFailed.into(),
        wyrd_client::error::from_problem,
    )
}
#[cfg(test)]
mod tests {
    use std::path::Path;
    use wyrd_runtime::permission::PermissionSet;
    use wyrd_runtime::{Principal, PrincipalKind};
    use wyrd_spec::auth::PrincipalId;
    use wyrd_spec::request_id::RequestId;

    use super::*;

    /// Builds one caller with the requested effective permissions.
    ///
    /// # Panics
    ///
    /// Panics when the shared fixture tenant cannot be resolved.
    fn caller_with(permissions: impl IntoIterator<Item = Permission>) -> Caller {
        let tenant = crate::test_support::test_tenant();
        Caller {
            data_tenant_id: tenant,
            principal: Principal::new(
                PrincipalId::new(uuid::Uuid::now_v7()),
                PrincipalKind::User,
                tenant,
                PermissionSet::from_iter(permissions),
            ),
            request_id: RequestId::now_v7(),
            // Nondelegated fixture caller: no verified `act` chain exists.
            delegation_chain: Vec::new(),
            executed_by: None,
        }
    }

    /// Builds application state with real authz audit SQL and no local Oracle role.
    ///
    /// # Panics
    ///
    /// Panics when shared Postgres, storage, or catalog fixtures cannot start.
    async fn state_without_oracle() -> AppState {
        crate::test_support::test_app_state(
            crate::test_support::test_server_postgres(),
            crate::test_support::test_storage(),
            crate::test_support::test_catalog().await,
        )
    }

    /// Proves authorization and its denial audit run before local role lookup.
    ///
    /// The allowed caller reaches typed role-unavailable without a Gate, while
    /// the denied caller receives RBAC denial only after the real staging append
    /// succeeds. Neither path can start Oracle planning or source IO.
    #[test]
    fn bifrost_query_authz_precedes_oracle_role_lookup() {
        wyrd_runtime::runtime().block_on(async {
            let state = state_without_oracle().await;
            let request = BifrostQueryRequest {
                params: Vec::new(),
                sql: "SELECT 1".to_owned(),
                deadline_ms: Some(1_000),
                profile: false,
                row_limit: None,
            };
            let allowed = stream_query(
                state.clone(),
                caller_with([Permission::bifrost_query_read()]),
                request.clone(),
                None,
            )
            .await
            .expect_err("absent Oracle must fail before stream");
            assert_eq!(allowed.status(), 503);

            let denied = stream_query(state, caller_with([]), request, None)
                .await
                .expect_err("under-privileged caller must be denied");
            assert_eq!(
                denied.status(),
                403,
                "authz denial must win over local role availability"
            );
        });
    }

    /// Proves production server query adapters cannot regress to legacy engines or collection.
    #[test]
    fn production_query_paths_have_no_legacy_escape_hatches() {
        let own_source = include_str!("service.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("query service has a production section");
        for (path, complete_source) in [
            ("query/service.rs", own_source),
            ("query/routes.rs", include_str!("routes.rs")),
        ] {
            let source = complete_source
                .split("#[cfg(test)]")
                .next()
                .expect("query adapter has a production section");
            for forbidden in ["application/vnd.apache.arrow.stream", ".collect().await"] {
                assert!(
                    !source.contains(forbidden),
                    "{path} retains forbidden query escape hatch {forbidden}"
                );
            }
        }
    }

    /// Proves the removed async-job SQL owner and initial migration stay absent.
    #[test]
    fn async_query_job_persistence_is_absent() {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        for relative in [
            "crates/vala/vala-sql/migrations/20260801000001_olap_query_jobs.sql",
            "crates/vala/vala-sql/src/queries/olap_query_jobs.rs",
            "crates/vala/vala-sql/src/row_types/olap_query_jobs.rs",
            "crates/vala/vala-sql/tests/pg_olap_query_jobs.rs",
        ] {
            assert!(
                !repository.join(relative).exists(),
                "removed async query-job owner returned: {relative}"
            );
        }
    }
}
