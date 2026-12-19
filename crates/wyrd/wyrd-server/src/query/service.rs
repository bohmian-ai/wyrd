//! Auth-bound adapters from Gate transports and typed plans into retained Oracle.

use bifrost_oracle::oracle::{AuthorizedQueryContext, OracleQueryStream, QueryIpcDecodeError};
use wyrd_runtime::{Action, Permission, PermissionDenyReason, PermissionVerdict, Resource};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{
    AuditOutcome, AuthMethod, BifrostQueryRequest, CancelRunningQueryResponse, RunningQuerySummary,
    ValidatePredicateRequest, ValidatePredicateResponse,
};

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
/// attributed read decision. When the inbound request continued a caller's W3C
/// trace, its `trace_id` travels on the context as well.
///
/// # Errors
///
/// Returns the tenant invariant error if the principal and extractor tenant
/// disagree.
pub(crate) fn oracle_context(caller: &Caller) -> Result<AuthorizedQueryContext, WyrdError> {
    oracle_context_with_trace(caller, None)
}

/// Converts the authenticated server caller into Oracle's exact context,
/// preferring the active continued span's `trace_id` and falling back to an
/// explicit inbound `traceparent` `trace_id` when supplied.
///
/// # Errors
///
/// Returns the tenant invariant error if the principal and extractor tenant
/// disagree.
fn oracle_context_with_trace(
    caller: &Caller,
    fallback_trace_id: Option<String>,
) -> Result<AuthorizedQueryContext, WyrdError> {
    let trace_id = wyrd_telemetry::continued_context()
        .map(|context| context.trace_id)
        .or(fallback_trace_id);
    AuthorizedQueryContext::try_new(
        caller.principal.clone(),
        caller.data_tenant_id,
        caller.request_id.clone(),
        trace_id,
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

/// One-shot test fault claimed immediately after authority verification succeeds
/// so [`revalidated_http`] never drains a stream whose real owner must stay
/// live for a stall, truncation, or passive probe capture.
#[cfg(feature = "test-support")]
pub(crate) struct ClaimedQueryFault {
    /// Claimed one-shot fault or passive probe capture.
    pub(crate) fault: crate::state::QueryStreamFault,
    /// Lifecycle state paired with [`crate::state::QueryStreamFault::StallAfterSchema`].
    pub(crate) stall: Option<std::sync::Arc<crate::state::QueryStreamStall>>,
    /// Observer paired with [`crate::state::QueryStreamFault::CaptureProbe`].
    pub(crate) capture: Option<std::sync::Arc<crate::state::QueryStreamProbeCapture>>,
}

/// Atomically claims any armed test-tier query stream fault and its paired state.
#[cfg(feature = "test-support")]
fn claim_query_fault(state: &AppState) -> Option<ClaimedQueryFault> {
    let controller = state.test_hooks.query_stream_fault.as_ref()?;
    let armed = controller.claim_with_state()?;
    Some(ClaimedQueryFault {
        fault: armed.fault,
        stall: armed.stall,
        capture: armed.capture,
    })
}

/// Query output shaped for the HTTP response builder.
///
/// When every frame of a short query has already settled by the time
/// [`revalidated_http`] finishes and no test-tier fault or probe capture is
/// armed, carrying the frames directly lets the HTTP route encode them into one
/// `Content-Length` body without boxing an intermediate stream or allocating an
/// `async_stream` state machine.
pub(crate) enum HttpQueryStream {
    /// Every frame of the stream settled with `Ok` after authority was
    /// verified; the underlying Oracle stream has been drained.
    Settled {
        /// Stable schema fingerprint for `x-wyrd-schema-fingerprint`.
        schema_fingerprint: String,
        /// Query deadline for `x-wyrd-query-deadline-ms`.
        deadline_ms: i64,
        /// Settled frames in wire order.
        frames: Vec<wyrd_spec::vala::api::QueryStreamFrame>,
    },
    /// Stream still has pending frames, carries a late error, carries a claimed
    /// test-tier fault/capture, or bypassed eager settling.
    Streaming {
        /// Real admitted or forwarded Oracle stream owner.
        stream: OracleQueryStream,
        /// Atomically claimed one-shot fault paired with `stream`.
        #[cfg(feature = "test-support")]
        fault: Option<ClaimedQueryFault>,
    },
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
    let stream = dispatch_query(&state, &caller, request, edge_timer, None).await?;
    revalidated(&state, caller, stream).await
}

/// Authorizes and dispatches a public SQL request for the HTTP transport,
/// returning already-settled short queries without boxing an intermediate
/// stream.
///
/// Shares the exact admission, `EdgeTimer` handoff, object-denial audit, and
/// authority revalidation path as [`stream_query`].
///
/// # Errors
///
/// Returns authorization errors, Oracle role unavailable, or a stable
/// pre-stream Oracle query error.
pub(crate) async fn stream_query_http(
    state: AppState,
    caller: Caller,
    request: BifrostQueryRequest,
    edge_timer: Option<&EdgeTimer>,
    fallback_trace_id: Option<String>,
) -> Result<HttpQueryStream, WyrdError> {
    let stream = dispatch_query(&state, &caller, request, edge_timer, fallback_trace_id).await?;
    revalidated_http(&state, caller, stream).await
}

/// Shared capability admission, `EdgeTimer` handoff, and Gate dispatch for
/// [`stream_query`] and [`stream_query_http`].
///
/// # Errors
///
/// Returns authorization errors, Oracle role unavailable, or a stable
/// pre-stream Oracle query error.
async fn dispatch_query(
    state: &AppState,
    caller: &Caller,
    request: BifrostQueryRequest,
    edge_timer: Option<&EdgeTimer>,
    fallback_trace_id: Option<String>,
) -> Result<OracleQueryStream, WyrdError> {
    let authority = QueryAuthority::new(state, caller, "vala.query.sync", "vala.query");
    authority.admit_capability()?;
    let context = oracle_context_with_trace(caller, fallback_trace_id)?;
    if let Some(edge_timer) = edge_timer {
        edge_timer.hand_off();
    }
    match state.bifrost.query_sql(context, request).await {
        Ok(stream) => Ok(stream),
        // Oracle took the authoritative object decision against its resolved
        // scan set. The tenant and principal are verified here, so the refusal
        // is recorded on the same audited boundary as a coarse route denial.
        Err(denial @ wyrd_spec::vala::error::BifrostError::QueryForbidden) => {
            Err(authority.record_object_denial(denial.into()))
        }
        Err(other) => Err(other.into()),
    }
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
    let (admitted, admitted_epoch, confirmed_at) = state
        .auth
        .authority
        .verify_current(state.postgres.wyrd(), &caller.principal)
        .await?;
    let mut frames = stream.frames;
    // When a single-batch or metadata-only query has already settled (typically
    // Schema + Batch + Terminal + None), drain those ready frames without
    // allocating an `async_stream::stream!` state machine. Authority was just
    // verified by `verify_current` above.
    let (mut settled, settled_complete) = drain_settled_frames(&mut frames).await;
    if settled_complete {
        stream.frames = if settled.len() == 1 {
            Box::pin(futures_util::stream::once(std::future::ready(
                settled.remove(0),
            )))
        } else {
            Box::pin(futures_util::stream::iter(settled))
        };
        return Ok(stream);
    }
    let authority = wyrd_auth::authority::StreamAuthority::from_admitted(
        std::sync::Arc::clone(&state.auth.authority),
        state.postgres.wyrd().clone(),
        caller.principal,
        caller.delegation_chain,
        admitted,
        admitted_epoch,
        confirmed_at,
    );
    stream.frames = wrap_revalidated_stream(authority, settled, frames);
    Ok(stream)
}

/// HTTP counterpart of [`revalidated`] that returns [`HttpQueryStream::Settled`]
/// when every frame is already ready and `Ok`, avoiding an intermediate boxed
/// stream and `StreamAuthority` clone.
///
/// # Errors
///
/// [`WyrdError::AuthorizationUnavailable`] or
/// [`WyrdError::PermissionUnauthenticated`] when the caller's authority is
/// already unusable or changed.
async fn revalidated_http(
    state: &AppState,
    caller: Caller,
    mut stream: OracleQueryStream,
) -> Result<HttpQueryStream, WyrdError> {
    if caller.executed_by.is_some() {
        return Ok(HttpQueryStream::Streaming {
            stream,
            #[cfg(feature = "test-support")]
            fault: claim_query_fault(state),
        });
    }
    let (admitted, admitted_epoch, confirmed_at) = state
        .auth
        .authority
        .verify_current(state.postgres.wyrd(), &caller.principal)
        .await?;
    #[cfg(feature = "test-support")]
    let fault = claim_query_fault(state);
    #[cfg(feature = "test-support")]
    let skip_settle = fault.is_some();
    #[cfg(not(feature = "test-support"))]
    let skip_settle = false;
    let (settled, settled_complete) = if skip_settle {
        (Vec::new(), false)
    } else {
        drain_settled_frames(&mut stream.frames).await
    };
    if settled_complete {
        if settled.iter().all(Result::is_ok) {
            let frames = settled.into_iter().filter_map(Result::ok).collect();
            return Ok(HttpQueryStream::Settled {
                schema_fingerprint: stream.schema_fingerprint,
                deadline_ms: stream.deadline_ms,
                frames,
            });
        }
        stream.frames = Box::pin(futures_util::stream::iter(settled));
        return Ok(HttpQueryStream::Streaming {
            stream,
            #[cfg(feature = "test-support")]
            fault,
        });
    }
    let authority = wyrd_auth::authority::StreamAuthority::from_admitted(
        std::sync::Arc::clone(&state.auth.authority),
        state.postgres.wyrd().clone(),
        caller.principal,
        caller.delegation_chain,
        admitted,
        admitted_epoch,
        confirmed_at,
    );
    let frames = stream.frames;
    stream.frames = wrap_revalidated_stream(authority, settled, frames);
    Ok(HttpQueryStream::Streaming {
        stream,
        #[cfg(feature = "test-support")]
        fault,
    })
}

/// Polls up to four immediately ready frames from `frames` without blocking.
///
/// Returns `(settled, true)` when the stream reached `Poll::Ready(None)`
/// within that budget, or `(settled, false)` when more frames remain pending.
async fn drain_settled_frames(
    frames: &mut std::pin::Pin<Box<bifrost_oracle::oracle::OracleFrameStream>>,
) -> (
    Vec<Result<wyrd_spec::vala::api::QueryStreamFrame, wyrd_spec::vala::error::BifrostError>>,
    bool,
) {
    let mut settled = Vec::with_capacity(3);
    loop {
        let next = futures_util::future::poll_fn(|cx| {
            std::task::Poll::Ready(frames.as_mut().poll_next(cx))
        })
        .await;
        match next {
            std::task::Poll::Ready(Some(frame)) => {
                settled.push(frame);
                if settled.len() >= 4 {
                    return (settled, false);
                }
            }
            std::task::Poll::Ready(None) => return (settled, true),
            std::task::Poll::Pending => return (settled, false),
        }
    }
}

/// Wraps a non-settled stream so every yielded frame revalidates `authority`.
fn wrap_revalidated_stream(
    mut authority: wyrd_auth::authority::StreamAuthority,
    settled: Vec<
        Result<wyrd_spec::vala::api::QueryStreamFrame, wyrd_spec::vala::error::BifrostError>,
    >,
    mut frames: std::pin::Pin<Box<bifrost_oracle::oracle::OracleFrameStream>>,
) -> std::pin::Pin<Box<bifrost_oracle::oracle::OracleFrameStream>> {
    Box::pin(async_stream::stream! {
        use futures_util::StreamExt as _;
        for frame in settled {
            if !authority.revalidate_fast()
                && let Err(error) = authority.revalidate().await
            {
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
        while let Some(frame) = frames.next().await {
            if !authority.revalidate_fast()
                && let Err(error) = authority.revalidate().await
            {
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
    })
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
    use bifrost_oracle::catalog::TableRef;
    use bifrost_oracle::tables::{CallsTable, DomainTable, managed_columns};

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

    /// Proves [`revalidated`] bypasses per-frame authority wrapping for a
    /// settled single-batch stream while enforcing revocation, pending streams,
    /// multi-batch streams, errors, and drop/cancellation ownership.
    #[test]
    fn s10_revalidated_bypasses_settled_single_batch_and_enforces_pending_revoked_and_multibatch() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use futures_util::StreamExt as _;
        use tokio::sync::Notify;
        use wyrd_spec::vala::api::{
            QueryBatchFrame, QueryClass, QuerySchemaFrame, QueryStreamFrame, QueryTerminalFrame,
            QueryTerminalOutcome,
        };
        use wyrd_spec::vala::error::BifrostError;

        struct DropGuard(Arc<AtomicBool>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let make_schema = || {
            Ok(QueryStreamFrame::Schema(QuerySchemaFrame {
                schema_fingerprint: "fp-s10".to_owned(),
                arrow_ipc_schema: vec![1, 2, 3],
            }))
        };
        let make_batch = |byte: u8| {
            Ok(QueryStreamFrame::Batch(QueryBatchFrame {
                arrow_ipc_batch: vec![byte],
            }))
        };
        let make_terminal = |rows: u64| {
            Ok(QueryStreamFrame::Terminal(QueryTerminalFrame {
                outcome: QueryTerminalOutcome::Success,
                row_count: rows,
                warnings: Vec::new(),
                source_completion: Vec::new(),
                error: None,
                arrow_ipc_eos: Vec::new(),
                query_class: QueryClass::Analytical,
            }))
        };

        wyrd_runtime::runtime().block_on(async {
            let state = state_without_oracle().await;
            let tenant = wyrd_spec::DataTenantId::new(uuid::Uuid::now_v7()).expect("v7 tenant id");
            let caller = Caller {
                data_tenant_id: tenant,
                principal: Principal::new(
                    PrincipalId::new(uuid::Uuid::now_v7()),
                    PrincipalKind::User,
                    tenant,
                    PermissionSet::from_iter([
                        Permission::personal_credentials_read(),
                        Permission::personal_credentials_write(),
                    ]),
                ),
                request_id: RequestId::now_v7(),
                delegation_chain: Vec::new(),
                executed_by: None,
            };

            // 1. Already-revoked caller fails at admission before polling frames.
            crate::test_support::admit_accounts(&state, tenant, &[], &[]);
            let polled = Arc::new(AtomicBool::new(false));
            let polled_probe = Arc::clone(&polled);
            let unpolled = OracleQueryStream::test_new(
                "fp-s10".to_owned(),
                Box::pin(async_stream::stream! {
                    polled_probe.store(true, Ordering::SeqCst);
                    yield make_schema();
                }),
                tokio_util::sync::CancellationToken::new(),
            );
            let denied = revalidated(&state, caller.clone(), unpolled)
                .await
                .expect_err("revoked caller must fail StreamAuthority::admit");
            assert_eq!(denied.status(), 401);
            assert!(
                !polled.load(Ordering::SeqCst),
                "revoked caller must not poll any frame"
            );

            // 2. Settled single-batch stream (Schema + Batch + Terminal + None)
            //    drains under the admitted authority and bypasses per-frame
            //    authority revalidation once settled.
            crate::test_support::admit_accounts(&state, tenant, &[caller.principal.id], &[]);
            let settled_stream = OracleQueryStream::test_new(
                "fp-s10".to_owned(),
                Box::pin(futures_util::stream::iter(vec![
                    make_schema(),
                    make_batch(42),
                    make_terminal(1),
                ])),
                tokio_util::sync::CancellationToken::new(),
            );
            let out = revalidated(&state, caller.clone(), settled_stream)
                .await
                .expect("admitted settled single-batch stream succeeds");
            // Revoke after `revalidated` returns: the settled bypass already
            // drained and finalized the single-batch stream without wrapping it
            // in the per-frame authority loop.
            crate::test_support::admit_accounts(&state, tenant, &[], &[]);
            let frames: Vec<_> = out.frames.collect().await;
            assert_eq!(frames.len(), 3);
            assert!(matches!(frames[0], Ok(QueryStreamFrame::Schema(_))));
            assert!(matches!(frames[1], Ok(QueryStreamFrame::Batch(_))));
            assert!(matches!(frames[2], Ok(QueryStreamFrame::Terminal(_))));

            // 3. Settled error frame preserves the exact error without wrapping.
            crate::test_support::admit_accounts(&state, tenant, &[caller.principal.id], &[]);
            let err_stream = OracleQueryStream::test_new(
                "fp-s10".to_owned(),
                Box::pin(futures_util::stream::iter(vec![Err(
                    BifrostError::QueryExecutionFailed,
                )])),
                tokio_util::sync::CancellationToken::new(),
            );
            let out = revalidated(&state, caller.clone(), err_stream)
                .await
                .expect("admitted error stream opens");
            let frames: Vec<_> = out.frames.collect().await;
            assert_eq!(frames.len(), 1);
            assert!(matches!(frames[0], Err(BifrostError::QueryExecutionFailed)));

            // 4. Multi-batch ready stream (>= 4 frames) does NOT take the
            //    settled bypass and enforces authority revalidation per frame.
            crate::test_support::admit_accounts(&state, tenant, &[caller.principal.id], &[]);
            let multibatch = OracleQueryStream::test_new(
                "fp-s10".to_owned(),
                Box::pin(futures_util::stream::iter(vec![
                    make_schema(),
                    make_batch(1),
                    make_batch(2),
                    make_terminal(2),
                ])),
                tokio_util::sync::CancellationToken::new(),
            );
            let out = revalidated(&state, caller.clone(), multibatch)
                .await
                .expect("admitted multi-batch stream opens");
            crate::test_support::admit_accounts(&state, tenant, &[], &[]);
            let frames: Vec<_> = out.frames.collect().await;
            assert_eq!(frames.len(), 1);
            assert!(
                matches!(frames[0], Err(BifrostError::QueryForbidden)),
                "multi-batch stream must enforce authority revocation: {frames:?}"
            );

            // 5. Pending stream retains per-frame authority checks and drop
            //    ownership when cancelled.
            crate::test_support::admit_accounts(&state, tenant, &[caller.principal.id], &[]);
            let gate = Arc::new(Notify::new());
            let gate_wait = Arc::clone(&gate);
            let dropped = Arc::new(AtomicBool::new(false));
            let dropped_flag = Arc::clone(&dropped);
            let pending = OracleQueryStream::test_new(
                "fp-s10".to_owned(),
                Box::pin(async_stream::stream! {
                    let _guard = DropGuard(dropped_flag);
                    yield make_schema();
                    gate_wait.notified().await;
                    yield make_batch(9);
                    yield make_terminal(1);
                }),
                tokio_util::sync::CancellationToken::new(),
            );
            let mut out = revalidated(&state, caller.clone(), pending)
                .await
                .expect("admitted pending stream opens");
            assert!(matches!(
                out.frames.next().await,
                Some(Ok(QueryStreamFrame::Schema(_)))
            ));
            // Drop while pending: inner stream guard must settle immediately.
            drop(out);
            assert!(
                dropped.load(Ordering::SeqCst),
                "dropping pending revalidated stream must drop inner stream"
            );

            // 6. Pending stream revoked before second batch stops with QueryForbidden.
            crate::test_support::admit_accounts(&state, tenant, &[caller.principal.id], &[]);
            let gate2 = Arc::new(Notify::new());
            let gate2_wait = Arc::clone(&gate2);
            let pending2 = OracleQueryStream::test_new(
                "fp-s10".to_owned(),
                Box::pin(async_stream::stream! {
                    yield make_schema();
                    gate2_wait.notified().await;
                    yield make_batch(7);
                    yield make_terminal(1);
                }),
                tokio_util::sync::CancellationToken::new(),
            );
            let mut out2 = revalidated(&state, caller, pending2)
                .await
                .expect("admitted pending stream opens");
            assert!(matches!(
                out2.frames.next().await,
                Some(Ok(QueryStreamFrame::Schema(_)))
            ));
            crate::test_support::admit_accounts(&state, tenant, &[], &[]);
            gate2.notify_one();
            let after_revoke = out2.frames.next().await;
            assert!(
                matches!(after_revoke, Some(Err(BifrostError::QueryForbidden))),
                "pending stream must stop with QueryForbidden after revocation: {after_revoke:?}"
            );
        });
    }

    /// Builds a three-frame ready stream payload for HTTP revalidation tests.
    fn ready_http_frames()
    -> Vec<Result<wyrd_spec::vala::api::QueryStreamFrame, wyrd_spec::vala::error::BifrostError>>
    {
        use wyrd_spec::vala::api::{
            QueryBatchFrame, QueryClass, QuerySchemaFrame, QueryStreamFrame, QueryTerminalFrame,
            QueryTerminalOutcome,
        };
        vec![
            Ok(QueryStreamFrame::Schema(QuerySchemaFrame {
                schema_fingerprint: "fp-http".to_owned(),
                arrow_ipc_schema: vec![1, 2, 3],
            })),
            Ok(QueryStreamFrame::Batch(QueryBatchFrame {
                arrow_ipc_batch: vec![4],
            })),
            Ok(QueryStreamFrame::Terminal(QueryTerminalFrame {
                outcome: QueryTerminalOutcome::Success,
                row_count: 1,
                warnings: Vec::new(),
                source_completion: Vec::new(),
                error: None,
                arrow_ipc_eos: Vec::new(),
                query_class: QueryClass::Interactive,
            })),
        ]
    }

    /// Proves [`revalidated_http`] never reads a resource probe when no fault is
    /// armed (matching forwarded streams) and skips eager settling when a
    /// test-tier fault is armed so the real stream owner stays live.
    ///
    /// # Panics
    ///
    /// Panics if `revalidated_http` panics on a probe-less stream, drains a
    /// stalled stream early, or fails to claim the paired fault state.
    #[test]
    fn revalidated_http_handles_probeless_streams_and_defers_faulted_settling() {
        wyrd_runtime::runtime().block_on(async {
            let state = state_without_oracle().await;
            let tenant = wyrd_spec::DataTenantId::new(uuid::Uuid::now_v7()).expect("v7 tenant id");
            let caller = Caller {
                data_tenant_id: tenant,
                principal: Principal::new(
                    PrincipalId::new(uuid::Uuid::now_v7()),
                    PrincipalKind::User,
                    tenant,
                    PermissionSet::from_iter([
                        Permission::personal_credentials_read(),
                        Permission::personal_credentials_write(),
                    ]),
                ),
                request_id: RequestId::now_v7(),
                delegation_chain: Vec::new(),
                executed_by: None,
            };
            crate::test_support::admit_accounts(&state, tenant, &[caller.principal.id], &[]);

            let probeless = OracleQueryStream::test_new(
                "fp-http".to_owned(),
                Box::pin(futures_util::stream::iter(ready_http_frames())),
                tokio_util::sync::CancellationToken::new(),
            );
            let settled = revalidated_http(&state, caller.clone(), probeless)
                .await
                .expect("probe-less stream must not fail or panic without an armed fault");
            assert!(
                matches!(settled, HttpQueryStream::Settled { frames, .. } if frames.len() == 3),
                "unfaulted ready stream should coalesce into Settled"
            );

            #[cfg(feature = "test-support")]
            {
                use std::sync::Arc;
                use std::sync::atomic::{AtomicBool, Ordering};

                let mut owners = crate::test_support::test_owners(
                    crate::test_support::test_server_postgres(),
                    crate::test_support::test_storage(),
                    crate::test_support::test_catalog().await,
                );
                let controller = crate::state::QueryStreamFaultController::default();
                let _armed_stall = controller.stall_next_after_schema();
                owners.test_hooks.query_stream_fault = Some(controller.clone());
                let fault_state = AppState::from_owners_for_test(owners);
                crate::test_support::admit_accounts(
                    &fault_state,
                    tenant,
                    &[caller.principal.id],
                    &[],
                );

                let polled = Arc::new(AtomicBool::new(false));
                let polled_flag = Arc::clone(&polled);
                let frames = ready_http_frames();
                let guarded = OracleQueryStream::test_new(
                    "fp-http".to_owned(),
                    Box::pin(async_stream::stream! {
                        polled_flag.store(true, Ordering::SeqCst);
                        for frame in frames {
                            yield frame;
                        }
                    }),
                    tokio_util::sync::CancellationToken::new(),
                );
                let out = revalidated_http(&fault_state, caller, guarded)
                    .await
                    .expect("faulted stream must open without draining");
                assert!(
                    matches!(
                        out,
                        HttpQueryStream::Streaming {
                            fault: Some(ClaimedQueryFault {
                                fault: crate::state::QueryStreamFault::StallAfterSchema,
                                stall: Some(_),
                                capture: None,
                            }),
                            ..
                        }
                    ),
                    "armed stall must be claimed and returned with Streaming"
                );
                assert!(
                    controller.claim().is_none(),
                    "one-shot fault must already be consumed"
                );
                assert!(
                    !polled.load(Ordering::SeqCst),
                    "faulted stream must not be drained before the stall runs"
                );
            }
        });
    }
}
