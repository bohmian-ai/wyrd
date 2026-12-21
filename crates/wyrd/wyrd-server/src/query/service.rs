//! Auth-bound adapters from Gate transports and typed plans into retained Oracle.

use bifrost_oracle::oracle::{AuthorizedQueryContext, OracleQueryStream, QueryIpcDecodeError};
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
/// attributed read decision. When the inbound request continued a caller's W3C
/// trace, its `trace_id` travels on the context as well.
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
    oracle_context_with_trace(caller, None)
}

/// Converts the authenticated server caller into Oracle's exact context,
/// preferring the active continued span's `trace_id` and falling back to an
/// explicit inbound `traceparent` `trace_id` when supplied.
///
/// The system owner is never a token caller's tenant: its diagnostic spans
/// are read only through the platform telemetry routes, so a caller naming it
/// is refused here.
///
/// # Errors
///
/// Returns the tenant invariant error if the principal and extractor tenant
/// disagree or name the system owner.
fn oracle_context_with_trace(
    caller: &Caller,
    fallback_trace_id: Option<String>,
) -> Result<AuthorizedQueryContext, WyrdError> {
    if caller.data_tenant_id == wyrd_spec::DataTenantId::SYSTEM_OWNER {
        return Err(wyrd_spec::vala::error::BifrostError::QueryTenantInvariant.into());
    }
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
    stream_scoped_query(state, caller, request, edge_timer, None).await
}

/// [`stream_query`] restricted to one exact Service population.
///
/// `population`, resolved by the caller from a Service Card the caller may
/// read, rides on the Oracle context so every scan is restricted before
/// joins and aggregation; `None` is exactly [`stream_query`].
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
) -> Result<OracleQueryStream, WyrdError> {
    let authority = QueryAuthority::new(&state, &caller, "vala.query.sync", "vala.query");
    authority.admit_capability()?;
    let stream_authority = if state.bifrost.gate().has_query_dispatch() {
        admit_stream_authority(&state, &caller).await?
    } else {
        None
    };
    let stream = dispatch_admitted_query(
        &state, &caller, &authority, request, edge_timer, population, None,
    )
    .await?;
    revalidated_with_authority(stream_authority, stream).await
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
    let authority = QueryAuthority::new(&state, &caller, "vala.query.sync", "vala.query");
    authority.admit_capability()?;
    let stream_authority = if state.bifrost.gate().has_query_dispatch() {
        admit_stream_authority(&state, &caller).await?
    } else {
        None
    };
    let stream = dispatch_admitted_query(
        &state,
        &caller,
        &authority,
        request,
        edge_timer,
        None,
        fallback_trace_id,
    )
    .await?;
    revalidated_http_with_authority(&state, stream_authority, stream).await
}

/// Admits the caller's live [`StreamAuthority`] before Gate dispatch so any
/// subject, delegation-actor, or credential change occurring during dispatch is
/// detected before protected output is released.
///
/// Work executed by SYSTEM (`caller.executed_by.is_some()`) keeps its frozen
/// accepted authority and returns `Ok(None)`.
///
/// # Errors
///
/// [`WyrdError::AuthorizationUnavailable`] or
/// [`WyrdError::PermissionUnauthenticated`] when the caller's authority is
/// unusable or no longer matches current authority.
async fn admit_stream_authority(
    state: &AppState,
    caller: &Caller,
) -> Result<Option<wyrd_auth::authority::StreamAuthority>, WyrdError> {
    if caller.executed_by.is_some() {
        return Ok(None);
    }
    let admitted = wyrd_auth::authority::StreamAuthority::admit(
        std::sync::Arc::clone(&state.auth.authority),
        state.postgres.wyrd().clone(),
        caller.principal.clone(),
        caller.delegation_chain.clone(),
    )
    .await?;
    Ok(Some(admitted))
}

/// Dispatches an already-admitted query through Gate after `EdgeTimer` handoff.
///
/// # Errors
///
/// Returns authorization errors, Oracle role unavailable, or a stable
/// pre-stream Oracle query error.
async fn dispatch_admitted_query(
    state: &AppState,
    caller: &Caller,
    authority: &QueryAuthority<'_>,
    request: BifrostQueryRequest,
    edge_timer: Option<&EdgeTimer>,
    population: Option<wyrd_spec::analytics::ResolvedPopulation>,
    fallback_trace_id: Option<String>,
) -> Result<OracleQueryStream, WyrdError> {
    let context = oracle_context_with_trace(caller, fallback_trace_id)?.scoped_to(population);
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

/// The history recorder Oracle finishes every requested profile through:
/// it stages the compact document on the process Scribe outbox for the
/// query's tenant and returns, so recording never delays or fails a query.
/// A document that cannot be staged is logged and counted as a lost write.
pub(crate) fn query_profile_recorder(
    outbox: std::sync::Arc<crate::scribe_outbox::ScribeOutbox>,
) -> bifrost_oracle::oracle::QueryProfileRecorder {
    std::sync::Arc::new(move |tenant, attribution, profile| {
        let row = bifrost_oracle::tables::audit::stage_query_profile(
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

/// Revalidates `stream_authority` after dispatch and wraps every yielded frame
/// so independently consumed outputs (gRPC, MCP, and Rust stream consumers)
/// always check current authority before release.
///
/// # Errors
///
/// [`WyrdError::AuthorizationUnavailable`] or
/// [`WyrdError::PermissionUnauthenticated`] when the caller's authority changed
/// or became unusable during dispatch.
async fn revalidated_with_authority(
    stream_authority: Option<wyrd_auth::authority::StreamAuthority>,
    mut stream: OracleQueryStream,
) -> Result<OracleQueryStream, WyrdError> {
    let Some(mut authority) = stream_authority else {
        return Ok(stream);
    };
    if !authority.revalidate_fast() {
        authority.revalidate().await?;
    }
    let frames = stream.frames;
    stream.frames = wrap_revalidated_stream(authority, Vec::new(), frames);
    Ok(stream)
}

/// Admits and wraps `stream` with per-frame authority revalidation.
///
/// # Errors
///
/// [`WyrdError::AuthorizationUnavailable`] or
/// [`WyrdError::PermissionUnauthenticated`] when the caller's authority is
/// already unusable or changed.
#[cfg(test)]
async fn revalidated(
    state: &AppState,
    caller: Caller,
    stream: OracleQueryStream,
) -> Result<OracleQueryStream, WyrdError> {
    let stream_authority = admit_stream_authority(state, &caller).await?;
    revalidated_with_authority(stream_authority, stream).await
}

/// HTTP counterpart of [`revalidated_with_authority`] that returns
/// [`HttpQueryStream::Settled`] only when every frame is already ready and
/// `Ok` and `stream_authority` still revalidates immediately before atomic
/// response assembly.
///
/// Any pending stream, error frame, or armed test fault stays wrapped in
/// [`wrap_revalidated_stream`] so every released frame revalidates authority.
///
/// # Errors
///
/// [`WyrdError::AuthorizationUnavailable`] or
/// [`WyrdError::PermissionUnauthenticated`] when the caller's authority is
/// unusable or changed during dispatch.
async fn revalidated_http_with_authority(
    state: &AppState,
    stream_authority: Option<wyrd_auth::authority::StreamAuthority>,
    mut stream: OracleQueryStream,
) -> Result<HttpQueryStream, WyrdError> {
    #[cfg(not(feature = "test-support"))]
    let _ = state;
    let Some(mut authority) = stream_authority else {
        return Ok(HttpQueryStream::Streaming {
            stream,
            #[cfg(feature = "test-support")]
            fault: claim_query_fault(state),
        });
    };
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
    if !authority.revalidate_fast() {
        authority.revalidate().await?;
    }
    if settled_complete && settled.iter().all(Result::is_ok) {
        let frames = settled.into_iter().filter_map(Result::ok).collect();
        return Ok(HttpQueryStream::Settled {
            schema_fingerprint: stream.schema_fingerprint,
            deadline_ms: stream.deadline_ms,
            frames,
        });
    }
    let frames = stream.frames;
    stream.frames = wrap_revalidated_stream(authority, settled, frames);
    Ok(HttpQueryStream::Streaming {
        stream,
        #[cfg(feature = "test-support")]
        fault,
    })
}

/// Admits and shapes `stream` for the HTTP response builder.
///
/// # Errors
///
/// [`WyrdError::AuthorizationUnavailable`] or
/// [`WyrdError::PermissionUnauthenticated`] when the caller's authority is
/// already unusable or changed.
#[cfg(test)]
async fn revalidated_http(
    state: &AppState,
    caller: Caller,
    stream: OracleQueryStream,
) -> Result<HttpQueryStream, WyrdError> {
    let stream_authority = admit_stream_authority(state, &caller).await?;
    revalidated_http_with_authority(state, stream_authority, stream).await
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
    use bifrost_oracle::catalog::TableRef;
    use bifrost_oracle::namespaces::BifrostNamespace;
    use bifrost_oracle::tables::DomainTable as _;
    use bifrost_oracle::tables::QueryProfilesTable;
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

/// Maps an Arrow IPC decode failure from Oracle's stream into a typed server
/// [`WyrdError::Internal`] error.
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
                profile: None,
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

            // 2. Ready single-batch stream (Schema + Batch + Terminal + None)
            //    succeeds while authority stays unchanged, and stops protected
            //    delivery immediately when authority is revoked before frames
            //    are consumed.
            crate::test_support::admit_accounts(&state, tenant, &[caller.principal.id], &[]);
            let unchanged_stream = OracleQueryStream::test_new(
                "fp-s10".to_owned(),
                Box::pin(futures_util::stream::iter(vec![
                    make_schema(),
                    make_batch(42),
                    make_terminal(1),
                ])),
                tokio_util::sync::CancellationToken::new(),
            );
            let out = revalidated(&state, caller.clone(), unchanged_stream)
                .await
                .expect("admitted ready single-batch stream opens");
            let frames: Vec<_> = out.frames.collect().await;
            assert_eq!(frames.len(), 3);
            assert!(matches!(frames[0], Ok(QueryStreamFrame::Schema(_))));
            assert!(matches!(frames[1], Ok(QueryStreamFrame::Batch(_))));
            assert!(matches!(frames[2], Ok(QueryStreamFrame::Terminal(_))));

            // Revoking authority after `revalidated` returns must prevent the
            // independently consumed ready frames from being emitted.
            let revoked_ready_stream = OracleQueryStream::test_new(
                "fp-s10".to_owned(),
                Box::pin(futures_util::stream::iter(vec![
                    make_schema(),
                    make_batch(42),
                    make_terminal(1),
                ])),
                tokio_util::sync::CancellationToken::new(),
            );
            let out = revalidated(&state, caller.clone(), revoked_ready_stream)
                .await
                .expect("admitted ready single-batch stream opens");
            crate::test_support::admit_accounts(&state, tenant, &[], &[]);
            let frames: Vec<_> = out.frames.collect().await;
            assert_eq!(frames.len(), 1);
            assert!(
                matches!(frames[0], Err(BifrostError::QueryForbidden)),
                "ready single-batch stream must stop delivery after revocation: {frames:?}"
            );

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
                profile: None,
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

    /// Proves real `stream_query` and `stream_query_http` bind admission before
    /// Gate dispatch, rejecting an actor-only grant change or credential-ceiling
    /// change that occurs while dispatch is actually suspended, while allowing
    /// an unrelated account update and unchanged delegated authority.
    ///
    /// # Panics
    ///
    /// Panics if actor/credential drift is emitted or unrelated updates break
    /// delivery.
    #[test]
    fn delegated_dispatch_rejects_actor_or_credential_change_and_allows_unrelated_update() {
        use std::sync::Arc;

        use bifrost_oracle::oracle::{AuthorizedQueryContext, OracleQueryDispatch};
        use futures_util::StreamExt as _;
        use sqlx::types::Json;
        use tokio::sync::Notify;
        use wyrd_auth::authority::TenantAuthority;
        use wyrd_auth_verify::{TokenVerifier, VerifiedToken, WyrdAuthVerifySettings};
        use wyrd_runtime::{DelegationStep, PrincipalRef};
        use wyrd_sql::queries::auth::{
            AuthorityApiKey, AuthorityBinding, AuthorityServiceAccount, AuthorityState,
        };

        /// Gate dispatcher that signals arrival inside `dispatch_sql` and waits
        /// for a release signal before yielding a ready stream.
        struct HoldingDispatch {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl OracleQueryDispatch for HoldingDispatch {
            async fn dispatch_sql(
                &self,
                _context: AuthorizedQueryContext,
                _request: BifrostQueryRequest,
            ) -> Result<OracleQueryStream, BifrostError> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(OracleQueryStream::test_new(
                    "fp-held".to_owned(),
                    Box::pin(futures_util::stream::iter(ready_http_frames())),
                    tokio_util::sync::CancellationToken::new(),
                ))
            }
        }

        wyrd_runtime::runtime().block_on(async {
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let dispatch = Arc::new(HoldingDispatch {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            });
            let verifier = Arc::new(TokenVerifier::new(
                crate::test_support::shell_decoding_keys(),
                "wyrd",
                WyrdAuthVerifySettings::default(),
            ));
            let bifrost = crate::state::Bifrost::test_shell_with_query_dispatch(
                verifier,
                crate::test_support::test_catalog().await,
                dispatch,
            );
            let owners = crate::test_support::shell_owners(
                crate::test_support::test_server_postgres(),
                crate::test_support::test_storage(),
                bifrost,
            );
            let state = AppState::from_owners_for_test(owners);
            let tenant = wyrd_spec::DataTenantId::new(uuid::Uuid::now_v7()).expect("v7 tenant id");
            let subject = uuid::Uuid::now_v7();
            let actor = uuid::Uuid::now_v7();
            let bystander = uuid::Uuid::now_v7();
            let key_id = uuid::Uuid::now_v7();

            let compile_state = |revision: i64,
                                 actor_resource: &str,
                                 key_ceiling: Option<&str>,
                                 include_bystander: bool| {
                let tenant_scope = serde_json::to_value(wyrd_runtime::PermissionScope::All)
                    .expect("scope serializes");
                let mut users = vec![subject];
                let mut bindings = vec![
                    AuthorityBinding {
                        role: "subject".to_owned(),
                        operations: serde_json::json!([{"resource": "bifrost_query", "action": "read"}]),
                        scope: tenant_scope.clone(),
                        user_id: Some(subject),
                        service_account_id: None,
                        group_id: None,
                    },
                    AuthorityBinding {
                        role: "actor".to_owned(),
                        operations: serde_json::json!([{"resource": actor_resource, "action": "read"}]),
                        scope: tenant_scope.clone(),
                        user_id: None,
                        service_account_id: Some(actor),
                        group_id: None,
                    },
                ];
                if include_bystander {
                    users.push(bystander);
                    bindings.push(AuthorityBinding {
                        role: "bystander".to_owned(),
                        operations: serde_json::json!([{"resource": "cards", "action": "read"}]),
                        scope: tenant_scope,
                        user_id: Some(bystander),
                        service_account_id: None,
                        group_id: None,
                    });
                }
                TenantAuthority::compile(AuthorityState {
                    revision,
                    bindings: Json(bindings),
                    memberships: Json(Vec::new()),
                    users: Json(users),
                    service_accounts: Json(vec![AuthorityServiceAccount {
                        id: actor,
                        principal_kind: "service".to_owned(),
                        restriction_kind: None,
                        restriction_name: None,
                    }]),
                    api_keys: Json(vec![AuthorityApiKey {
                        id: key_id,
                        permission_ceiling: key_ceiling.map(|p| vec![p.to_owned()]),
                    }]),
                })
                .expect("authority compiles")
            };

            let query_perm = wyrd_runtime::Permission::bifrost_query_read().to_string();
            let card_perm = wyrd_runtime::Permission::card_read().to_string();
            let req = BifrostQueryRequest {
                params: Vec::new(),
                sql: "SELECT 1".to_owned(),
                deadline_ms: Some(1_000),
                profile: false,
                row_limit: None,
            };

            let s1 = state
                .auth
                .authority
                .install(
                    tenant,
                    state.auth.authority.generation(),
                    compile_state(1, "bifrost_query", Some(&query_perm), false),
                )
                .expect("s1 installs");

            let chain = vec![DelegationStep {
                principal: PrincipalRef {
                    id: PrincipalId::new(actor),
                    kind: PrincipalKind::Service,
                    workload_uid: None,
                    credential_id: None,
                },
            }];
            let verified = VerifiedToken {
                principal: Principal::new(
                    PrincipalId::new(subject),
                    PrincipalKind::User,
                    tenant,
                    PermissionSet::default(),
                )
                .with_credential_id(Some(key_id)),
                permission_ceiling: None,
                delegation_chain: chain.clone(),
                exp: chrono::Utc::now() + chrono::Duration::minutes(5),
                iat: chrono::Utc::now(),
            };
            let caller = Caller {
                data_tenant_id: tenant,
                principal: s1.authorize(&verified).expect("delegated caller authorizes"),
                request_id: RequestId::now_v7(),
                delegation_chain: chain,
                executed_by: None,
            };

            // 1. Unchanged delegated authority succeeds across real suspended dispatch.
            let task = tokio::spawn(stream_query(state.clone(), caller.clone(), req.clone(), None));
            entered.notified().await;
            release.notify_one();
            let out = task
                .await
                .expect("task joins")
                .expect("unchanged delegated stream releases");
            assert_eq!(out.frames.collect::<Vec<_>>().await.len(), 3);

            // 2. Unrelated account update while dispatch is held still succeeds.
            let task = tokio::spawn(stream_query(state.clone(), caller.clone(), req.clone(), None));
            entered.notified().await;
            state.auth.authority.install(
                tenant,
                state.auth.authority.generation(),
                compile_state(2, "bifrost_query", Some(&query_perm), true),
            );
            release.notify_one();
            let out = task
                .await
                .expect("task joins")
                .expect("unrelated account update must not abort delegated stream");
            assert_eq!(out.frames.collect::<Vec<_>>().await.len(), 3);

            // 3. Actor-only grant change while dispatch is suspended is refused
            //    before protected output on both stream_query and stream_query_http.
            let task = tokio::spawn(stream_query(state.clone(), caller.clone(), req.clone(), None));
            entered.notified().await;
            state.auth.authority.install(
                tenant,
                state.auth.authority.generation(),
                compile_state(3, "cards", Some(&query_perm), true),
            );
            release.notify_one();
            let err = task
                .await
                .expect("task joins")
                .expect_err("actor-only change during dispatch must refuse stream");
            assert_eq!(err.status(), 401);

            state.auth.authority.install(
                tenant,
                state.auth.authority.generation(),
                compile_state(4, "bifrost_query", Some(&query_perm), true),
            );
            let http_task = tokio::spawn(stream_query_http(
                state.clone(),
                caller.clone(),
                req.clone(),
                None,
                None,
            ));
            entered.notified().await;
            state.auth.authority.install(
                tenant,
                state.auth.authority.generation(),
                compile_state(5, "cards", Some(&query_perm), true),
            );
            release.notify_one();
            let http_err = http_task
                .await
                .expect("task joins")
                .err()
                .expect("actor-only change during HTTP dispatch must refuse response");
            assert_eq!(http_err.status(), 401);

            // 4. Restore actor and verify credential-ceiling change while
            //    dispatch is suspended is also refused.
            state.auth.authority.install(
                tenant,
                state.auth.authority.generation(),
                compile_state(6, "bifrost_query", Some(&query_perm), true),
            );
            let cred_task =
                tokio::spawn(stream_query(state.clone(), caller.clone(), req, None));
            entered.notified().await;
            state.auth.authority.install(
                tenant,
                state.auth.authority.generation(),
                compile_state(7, "bifrost_query", Some(&card_perm), true),
            );
            release.notify_one();
            let cred_err = cred_task
                .await
                .expect("task joins")
                .expect_err("credential ceiling change during dispatch must refuse stream");
            assert_eq!(cred_err.status(), 401);
        });
    }
}
