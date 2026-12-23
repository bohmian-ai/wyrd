//! Tenant human OIDC connection administration: `/v1/tenants/{tenantKey}/identity/oidc/*`.
//!
//! Thin HTTP adapters over [`HumanConnections`], the one owner of a tenant's
//! human login trust. The tenant is always the bearer's tenant; no route takes
//! a tenant identifier. Every route requires `identity_connections:write`, and
//! its verdict is staged on the process audit outbox before any provider IO or
//! store read: a denial is staged and refused, and the allowed decision is
//! staged before the state change it authorizes. A refused caller
//! therefore sees neither connection metadata nor secrets, and no secret ever
//! appears in a response, error, log, or audit row.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;
use wyrd_auth::connections::HumanConnections;
use wyrd_runtime::Permission;
use wyrd_spec::auth::{
    ConnectionActivate, ConnectionInput, ConnectionTestRequest, ConnectionTestResponse,
    ConnectionTester, HumanConnectionView, HumanConnectionsResponse, LoginPolicyChange,
    LoginPolicyView,
};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::vala::api::AuditEvent;

use crate::state::PlatformState;
use wyrd_server_auth::Caller;
use wyrd_server_auth::audit;
use wyrd_server_auth::cookies::RecentHumanLogin;
use wyrd_server_http::TenantKey;
use wyrd_server_http::WyrdErrorResponse;
use wyrd_server_http::{PublicOrigin, auth_not_configured};

/// Audit resource naming the caller tenant's connection slot.
const RESOURCE: &str = "identity:oidc_connection";

/// Audit resource naming the caller tenant's login policy.
const POLICY_RESOURCE: &str = "identity:login_policy";

/// Build the tenant connection administration routes for the `/v1` group.
pub fn identity_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(list_connections))
        .routes(routes!(put_candidate))
        .routes(routes!(test_candidate))
        .routes(routes!(activate_candidate))
        .routes(routes!(deactivate_active))
        .routes(routes!(remove_connection))
        .routes(routes!(renew_connection_encryption))
        .routes(routes!(read_login_policy, change_login_policy))
        .with_state(state)
}

/// The deployment's connection owner, built once at boot.
///
/// # Errors
/// Returns `AUTH_NOT_CONFIGURED` when the server was assembled without auth.
fn connections(state: &PlatformState) -> Result<&HumanConnections, WyrdErrorResponse> {
    state
        .auth
        .human_connections
        .as_ref()
        .ok_or_else(auth_not_configured)
}

/// Evaluate `identity_connections:write` for `operation`, recording a denial.
///
/// # Errors
/// Returns the RBAC denial (already staged for audit).
fn decide(
    state: &PlatformState,
    caller: &Caller,
    operation: &str,
) -> Result<AuditEvent, WyrdErrorResponse> {
    audit::authorize_recording_denial(
        &state.auth,
        state.bifrost.scribe_outbox(),
        caller,
        &Permission::identity_connections_write(),
        operation,
        RESOURCE,
    )
    .map_err(WyrdErrorResponse::from)
}

/// Evaluate `identity_connections:write` for a login-policy `operation`,
/// recording a denial.
///
/// # Errors
/// Returns the RBAC denial (already staged for audit).
fn decide_policy(
    state: &PlatformState,
    caller: &Caller,
    operation: &str,
) -> Result<AuditEvent, WyrdErrorResponse> {
    audit::authorize_recording_denial(
        &state.auth,
        state.bifrost.scribe_outbox(),
        caller,
        &Permission::identity_connections_write(),
        operation,
        POLICY_RESOURCE,
    )
    .map_err(WyrdErrorResponse::from)
}

/// Stage an allowed decision on the audit outbox and return `refusal`.
///
/// Used when a request is refused after authorization but before any tenant
/// transaction exists (an invalid body), so the allowance is still recorded.
///
/// # Errors
/// Always returns `refusal`.
fn refuse_after_decision<T>(
    state: &PlatformState,
    caller: &Caller,
    decision: AuditEvent,
    refusal: WyrdError,
) -> Result<T, WyrdErrorResponse> {
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, decision);
    Err(WyrdErrorResponse::from(refusal))
}

/// `GET /v1/tenants/{tenantKey}/identity/oidc/connections` — the caller tenant's Active and
/// Candidate connections, redacted, plus the callback URL to register.
///
/// # Errors
/// Returns `403` without `identity_connections:write`, and `503` when the store is
/// unavailable.
#[utoipa::path(
    get,
    path = "/identity/oidc/connections",
    responses(
        (status = 200, description = "Redacted Active and Candidate connections; secrets are \
          never returned", body = HumanConnectionsResponse),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks identity_connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A stored row did not decode (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "The store is unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Identity"
)]
#[tracing::instrument(skip_all, fields(operation = "identity.oidc.connections.list"))]
async fn list_connections(
    State(state): State<PlatformState>,
    PublicOrigin(origin): PublicOrigin,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<Json<HumanConnectionsResponse>, WyrdErrorResponse> {
    let decision = decide(&state, &caller, "identity.oidc.connections.list")?;
    connections(&state)?
        .list(caller.data_tenant_id, &decision, &origin)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

/// `PUT /v1/tenants/{tenantKey}/identity/oidc/candidate` — create the tenant's candidate, or
/// replace it at the next revision.
///
/// This is also the rotation path for a secret or group-role map, including
/// when the issuer is unchanged. Replacing a candidate clears its test stamp.
/// The body is read as raw bytes, bounded by the router's default request
/// body limit, and is only decoded by [`ConnectionInput::from_slice`] after
/// the caller is authorized, so a refused caller never learns whether its
/// body was valid.
///
/// # Errors
/// Returns `400` for invalid input or an unsupported
/// client authentication method, `403` without `identity_connections:write`,
/// `409` for a stale `expected_revision`, and `503` when the store is
/// unavailable.
#[utoipa::path(
    put,
    path = "/identity/oidc/candidate",
    request_body = ConnectionInput,
    responses(
        (status = 200, description = "Candidate staged; the secret is never returned",
         body = HumanConnectionView),
        (status = 400, description = "Invalid input \
          (WYRD_SPEC_400_VALIDATION), or an unsupported client authentication method \
          (WYRD_AUTH_400_UNSUPPORTED_CLIENT_AUTH)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks identity_connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "expected_revision does not match the current candidate \
          (WYRD_AUTH_409_CONNECTION_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "An unexpected server failure (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "The store is unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Identity"
)]
#[tracing::instrument(skip_all, fields(operation = "identity.oidc.candidate.put"))]
async fn put_candidate(
    State(state): State<PlatformState>,
    PublicOrigin(origin): PublicOrigin,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Bytes,
) -> Result<Json<HumanConnectionView>, WyrdErrorResponse> {
    let decision = decide(&state, &caller, "identity.oidc.candidate.put")?;
    let owner = connections(&state)?;
    let staged = match ConnectionInput::from_slice(&body) {
        Ok(input) => owner.stage(caller.data_tenant_id, input).await,
        Err(refusal) => Err(refusal),
    };
    let staged = match staged {
        Ok(staged) => staged,
        Err(refusal) => return refuse_after_decision(&state, &caller, decision, refusal),
    };
    owner
        .put_candidate(caller.data_tenant_id, staged, &decision, &origin)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

/// `POST /v1/tenants/{tenantKey}/identity/oidc/candidate/test` — check the candidate at
/// `expected_revision` against its provider and begin a real test sign-in.
///
/// The allowed decision is committed before the screened provider IO starts.
/// Discovery must name the candidate's exact issuer and its JWKS must hold a
/// usable key; the response then carries the provider authorization URL of one
/// authorization-code login (PKCE, state, nonce) bound to this candidate
/// revision and this caller. Completing that sign-in at the provider returns
/// through the common `/auth/callback`, which redeems the code and verifies the
/// ID token exactly as a login, re-checks the caller's
/// `identity_connections:write` as `identity.oidc.candidate.tested`, and marks
/// only this revision tested for fifteen minutes. The test issues no session,
/// credential, or User.
///
/// # Errors
/// Returns `400` when no `[kms]` is configured, `403`
/// without `identity_connections:write`, `409` for a stale revision
/// (`CONNECTION_CONFLICT`) or a failed check (`CONNECTION_NOT_TESTED`), and
/// `503` when the provider is refused by address screening or unavailable, the
/// store is unavailable.
#[utoipa::path(
    post,
    path = "/identity/oidc/candidate/test",
    request_body = ConnectionTestRequest,
    responses(
        (status = 200, description = "The provider checks passed; complete the sign-in at \
          authorization_url to mark this candidate revision tested", body = ConnectionTestResponse),
        (status = 400, description = "No [kms] is configured \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks identity_connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "No candidate at expected_revision \
          (WYRD_AUTH_409_CONNECTION_CONFLICT), or a check failed; details.reason is \
          issuer_mismatch or jwks_unusable (WYRD_AUTH_409_CONNECTION_NOT_TESTED)",
         body = WyrdProblem),
        (status = 500, description = "An unexpected server failure (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "The provider is refused by address screening or \
          unavailable, or the store is unavailable \
          (WYRD_AUTH_503_DISCOVERY_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Identity"
)]
#[tracing::instrument(skip_all, fields(operation = "identity.oidc.candidate.test"))]
async fn test_candidate(
    State(state): State<PlatformState>,
    PublicOrigin(origin): PublicOrigin,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Json(request): Json<ConnectionTestRequest>,
) -> Result<Json<ConnectionTestResponse>, WyrdErrorResponse> {
    let decision = decide(&state, &caller, "identity.oidc.candidate.test")?;
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, decision);
    let tester = ConnectionTester {
        principal_id: caller.principal.id,
        principal_kind: caller.principal.kind.tag(),
    };
    connections(&state)?
        .begin_test(
            caller.data_tenant_id,
            request.expected_revision,
            tester,
            &origin,
        )
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

/// `POST /v1/tenants/{tenantKey}/identity/oidc/candidate/activate` — make the freshly tested
/// candidate the tenant's Active connection, retiring the previous one in the
/// same transaction.
///
/// Requires the candidate's current test stamp and a recovery API key of a
/// headless principal of this tenant holding `identity_connections:write`.
/// The key is verified and discarded; it is never stored, logged, or audited.
///
/// # Errors
/// Returns `403` without `identity_connections:write`, `409` for a stale
/// revision or invalid recovery key (`CONNECTION_CONFLICT`) or a missing or
/// expired test (`CONNECTION_NOT_TESTED`), and `503` when the store is
/// unavailable.
#[utoipa::path(
    post,
    path = "/identity/oidc/candidate/activate",
    request_body = ConnectionActivate,
    responses(
        (status = 200, description = "The candidate is now the Active connection",
         body = HumanConnectionView),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks identity_connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "Stale revision or invalid recovery key \
          (WYRD_AUTH_409_CONNECTION_CONFLICT), or no unexpired test for this revision \
          (WYRD_AUTH_409_CONNECTION_NOT_TESTED)", body = WyrdProblem),
        (status = 500, description = "An unexpected server failure (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "The store is unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Identity"
)]
#[tracing::instrument(skip_all, fields(operation = "identity.oidc.candidate.activate"))]
async fn activate_candidate(
    State(state): State<PlatformState>,
    PublicOrigin(origin): PublicOrigin,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Json(request): Json<ConnectionActivate>,
) -> Result<Json<HumanConnectionView>, WyrdErrorResponse> {
    let decision = decide(&state, &caller, "identity.oidc.candidate.activate")?;
    connections(&state)?
        .activate(caller.data_tenant_id, request, &decision, &origin)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

/// `POST /v1/tenants/{tenantKey}/identity/oidc/active/deactivate` — retire the Active connection;
/// human login through it stops immediately on every replica.
///
/// # Errors
/// Returns `403` without `identity_connections:write`, `404` when no Active
/// connection exists, and `503` when the store is unavailable.
#[utoipa::path(
    post,
    path = "/identity/oidc/active/deactivate",
    responses(
        (status = 204, description = "The Active connection was retired"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks identity_connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No Active connection exists \
          (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "An unexpected server failure (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "The store is unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Identity"
)]
#[tracing::instrument(skip_all, fields(operation = "identity.oidc.active.deactivate"))]
async fn deactivate_active(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<StatusCode, WyrdErrorResponse> {
    let decision = decide(&state, &caller, "identity.oidc.active.deactivate")?;
    connections(&state)?
        .deactivate(caller.data_tenant_id, &decision)
        .await
        .map(|_| StatusCode::NO_CONTENT)
        .map_err(WyrdErrorResponse::from)
}

/// `DELETE /v1/tenants/{tenantKey}/identity/oidc/connections/{id}` — tombstone one connection: it
/// stops trusting logins, its secret is wiped, and its id is kept for history.
///
/// # Errors
/// Returns `403` without `identity_connections:write`, `404` when this tenant
/// has no live connection with `id`, and `503` when the store is
/// unavailable.
#[utoipa::path(
    delete,
    path = "/identity/oidc/connections/{id}",
    params(("id" = Uuid, Path, description = "Connection id")),
    responses(
        (status = 204, description = "The connection was tombstoned"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks identity_connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No live connection with this id in the caller tenant \
          (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "An unexpected server failure (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "The store is unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Identity"
)]
#[tracing::instrument(skip_all, fields(operation = "identity.oidc.connection.remove"))]
async fn remove_connection(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, id)): Path<(TenantKey, Uuid)>,
) -> Result<StatusCode, WyrdErrorResponse> {
    let decision = decide(&state, &caller, "identity.oidc.connection.remove")?;
    connections(&state)?
        .remove(caller.data_tenant_id, id, &decision)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(WyrdErrorResponse::from)
}

/// `POST /v1/tenants/{tenantKey}/identity/oidc/connections/{id}/renew-encryption` — reseal one
/// Active or Candidate connection's unchanged client secret under a fresh
/// data key.
///
/// The connection keeps its id, revision, and test stamp, so login and its
/// sessions continue with no reconfiguration. Replacing the secret itself is
/// a new candidate that is tested and activated.
///
/// # Errors
/// Returns `403` without `identity_connections:write`, `404` when this tenant
/// has no Active or Candidate connection with `id`, `409` when it holds no
/// client secret or changed during the renewal, and `503` when `[kms]` or the
/// store is unavailable.
#[utoipa::path(
    post,
    path = "/identity/oidc/connections/{id}/renew-encryption",
    params(("id" = Uuid, Path, description = "Connection id")),
    responses(
        (status = 200, description = "The secret was resealed; it is never returned",
         body = HumanConnectionView),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks identity_connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No Active or Candidate connection with this id in the \
          caller tenant (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The connection holds no client secret or changed during \
          the renewal (WYRD_AUTH_409_CONNECTION_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "An unexpected server failure (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "Stored-secret encryption or the store is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Identity"
)]
#[tracing::instrument(
    skip_all,
    fields(operation = "identity.oidc.connection.renew_encryption")
)]
async fn renew_connection_encryption(
    State(state): State<PlatformState>,
    PublicOrigin(origin): PublicOrigin,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, id)): Path<(TenantKey, Uuid)>,
) -> Result<Json<HumanConnectionView>, WyrdErrorResponse> {
    let decision = decide(&state, &caller, "identity.oidc.connection.renew_encryption")?;
    let owner = connections(&state)?;
    let staged = match owner.stage_renewal(caller.data_tenant_id, id).await {
        Ok(staged) => staged,
        Err(refusal) => return refuse_after_decision(&state, &caller, decision, refusal),
    };
    owner
        .renew_encryption(caller.data_tenant_id, staged, &decision, &origin)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

/// `GET /v1/tenants/{tenantKey}/identity/login-policy` — whether the caller tenant requires
/// company SSO, its Active company connection and readiness, and how many
/// active Users have no identity at that connection.
///
/// # Errors
/// Returns `403` without `identity_connections:write`, and `503` when the
/// store is unavailable.
#[utoipa::path(
    get,
    path = "/identity/login-policy",
    responses(
        (status = 200, description = "The login policy and its account warning; the warning \
          is a count and names no User", body = LoginPolicyView),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks identity_connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A stored row did not decode (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "The store is unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Identity"
)]
#[tracing::instrument(skip_all, fields(operation = "identity.login_policy.read"))]
async fn read_login_policy(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<Json<LoginPolicyView>, WyrdErrorResponse> {
    let decision = decide_policy(&state, &caller, "identity.login_policy.read")?;
    connections(&state)?
        .login_policy(caller.data_tenant_id, &decision)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

/// `PUT /v1/tenants/{tenantKey}/identity/login-policy` — require company SSO, or stop
/// requiring it, at the revisions the administrator confirmed.
///
/// Only a browser session created by a company sign-in through the current
/// Active connection within the last five minutes proves the change; a
/// bearer token, API key, recovery session, password or social session does
/// not. Either change ends every password and social credential of the
/// tenant; stopping the requirement revives none of them.
///
/// # Errors
/// Returns `403` without `identity_connections:write` or without fresh
/// company sign-in proof, `409` when the policy or connection changed since
/// it was read or no usable Active connection exists, and `503` when the
/// store is unavailable.
#[utoipa::path(
    put,
    path = "/identity/login-policy",
    request_body = LoginPolicyChange,
    responses(
        (status = 200, description = "The policy as changed", body = LoginPolicyView),
        (status = 400, description = "Invalid body (WYRD_SPEC_400_VALIDATION)",
         body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks identity_connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC), or did not sign in through the current company \
          connection within five minutes (WYRD_AUTH_403_RECENT_LOGIN_REQUIRED)",
         body = WyrdProblem),
        (status = 409, description = "The policy or Active connection changed since it was \
          read, or no usable Active connection exists; reload and confirm again \
          (WYRD_AUTH_409_CONNECTION_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "An unexpected server failure (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem),
        (status = 503, description = "The store is unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Identity"
)]
#[tracing::instrument(skip_all, fields(operation = "identity.login_policy.change"))]
async fn change_login_policy(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    recent: Option<Extension<RecentHumanLogin>>,
    body: Bytes,
) -> Result<Json<LoginPolicyView>, WyrdErrorResponse> {
    let decision = decide_policy(&state, &caller, "identity.login_policy.change")?;
    let owner = connections(&state)?;
    let change = match serde_json::from_slice::<LoginPolicyChange>(&body) {
        Ok(change) => change,
        Err(error) => {
            return refuse_after_decision(
                &state,
                &caller,
                decision,
                WyrdError::Validation {
                    message: format!("invalid login policy change: {error}"),
                    details: serde_json::json!({}),
                },
            );
        }
    };
    let proof = recent.and_then(|Extension(RecentHumanLogin(anchor))| anchor);
    owner
        .set_login_policy(caller.data_tenant_id, change, proof, &decision)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

#[cfg(test)]
mod pg_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use url::Url;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use wyrd_auth_oidc::ScreenedHttp;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_runtime::{
        PermissionCheck, PermissionDenyReason, PermissionSet, PermissionVerdict, Principal,
        PrincipalId, PrincipalKind,
    };
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{LoginInitiation, PrincipalKindTag, Sha256Hex};
    use wyrd_spec::request_id::RequestId;
    use wyrd_sql::queries::auth::{consume_login_state, human_connection_in_state};
    use wyrd_storage::{LocalSigner, StorageHandle};

    use super::*;
    use crate::state::test_support::{test_app_state, test_catalog};
    use wyrd_server_auth::ServerAuth;
    use wyrd_server_foundation::ServerPostgres;
    use wyrd_server_outbox::recording::RecordingScribe;

    /// Public x coordinate of the Ed25519 key the mock provider publishes.
    const ED_X: &str = "WhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ-DZ8Vw";

    /// Origin the test requests arrive at; a sign-in returns to its
    /// `/auth/callback`.
    const PUBLIC_ORIGIN: &str = "https://wyrd.test";

    /// [`PUBLIC_ORIGIN`] parsed, as the request-origin extractor yields it.
    ///
    /// # Panics
    /// Panics when the constant is not a URL.
    fn origin() -> Arc<Url> {
        Arc::new(Url::parse(PUBLIC_ORIGIN).expect("origin parses"))
    }

    /// A permission check that allows its first `allowed` evaluations and
    /// denies every later one.
    #[derive(Debug)]
    struct AllowFirst {
        /// Evaluations still allowed; each check consumes one.
        allowed: AtomicUsize,
        /// Evaluations performed so far.
        evaluations: AtomicUsize,
    }

    impl PermissionCheck for AllowFirst {
        /// Allow while the budget lasts, then deny as an RBAC refusal.
        fn check(&self, principal: &Principal, permission: &Permission) -> PermissionVerdict {
            self.evaluations.fetch_add(1, Ordering::SeqCst);
            let budget = self
                .allowed
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                });
            if budget.is_ok() {
                return PermissionVerdict::Allow;
            }
            PermissionVerdict::Deny {
                reason: PermissionDenyReason::Rbac {
                    required: Box::new(permission.clone()),
                    principal: principal.id,
                },
            }
        }
    }

    /// Start a mock provider that passes the checks a test begins with:
    /// discovery naming its own issuer and a usable JWKS.
    async fn passing_provider() -> MockServer {
        let server = MockServer::start().await;
        let issuer = server.uri();
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": issuer,
                "authorization_endpoint": format!("{issuer}/authorize"),
                "token_endpoint": format!("{issuer}/token"),
                "jwks_uri": format!("{issuer}/jwks"),
                "response_types_supported": ["code"],
                "subject_types_supported": ["public"],
                "id_token_signing_alg_values_supported": ["EdDSA"],
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "keys": [{ "kty": "OKP", "crv": "Ed25519", "kid": "k1", "x": ED_X }]
            })))
            .mount(&server)
            .await;
        server
    }

    /// Build handler state whose connection owner holds a `[kms]` facade,
    /// may reach loopback providers, whose permission check is `check`, and
    /// whose audit decisions land in `scribe`.
    fn test_state(
        fixture: &PgFixture,
        check: Arc<AllowFirst>,
        scribe: &Arc<RecordingScribe>,
    ) -> PlatformState {
        let postgres = Arc::new(ServerPostgres::from_parts(
            fixture.wyrd_postgres().clone(),
            fixture.vala_postgres().clone(),
        ));
        let root = tempfile::tempdir()
            .expect("identity storage tempdir")
            .keep()
            .join("identity-storage");
        std::fs::create_dir_all(&root).expect("storage root creates");
        let signer = LocalSigner::new(root).expect("local signer creates");
        let state = crate::state::test_support::record_scribe(
            scribe,
            test_app_state(
                postgres,
                Arc::new(StorageHandle::new(signer)),
                test_catalog(),
            ),
        );
        let audit = Arc::clone(state.bifrost.scribe_outbox());
        state
            .with_owners_for_test(|owners| {
                *owners.auth.auth_mut_for_test() = ServerAuth {
                    human_connections: Some(HumanConnections::new(
                        fixture.wyrd_postgres().clone(),
                        Some(crate::state::test_support::seeded_kms(7, &[])),
                        ScreenedHttp::allowing_internal(),
                        audit,
                    )),
                    ..ServerAuth::default()
                }
            })
            .with_owners_for_test(|owners| {
                owners.auth.auth_mut_for_test().permission_check = check;
            })
    }

    /// A caller of `tenant`; the injected check, not its grants, decides.
    fn caller(tenant: DataTenantId) -> Caller {
        Caller {
            data_tenant_id: tenant,
            principal: Principal::new(
                PrincipalId::new(Uuid::nil()),
                PrincipalKind::User,
                tenant,
                PermissionSet::from_iter([Permission::identity_connections_write()]),
            ),
            request_id: RequestId::now_v7(),
            delegation_chain: Vec::new(),
            executed_by: None,
        }
    }

    /// Raw candidate PUT bytes for `issuer` using client-auth `method`.
    fn candidate_body(issuer: &str, method: &str) -> Bytes {
        Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "issuer": issuer,
                "client_id": "wyrd-human",
                "client_auth": method,
                "claim_mapping": { "subject": "sub" },
            }))
            .expect("candidate body encodes"),
        )
    }

    /// Stage a public candidate for the mock provider at revision 1.
    ///
    /// # Panics
    /// Panics when the candidate cannot be staged.
    async fn stage_candidate(state: &PlatformState, tenant: DataTenantId, provider: &MockServer) {
        let input = ConnectionInput::from_slice(&candidate_body(&provider.uri(), "Public"))
            .expect("candidate input is valid");
        let owner = connections(state).expect("owner configured");
        let staged = owner.stage(tenant, input).await.expect("candidate stages");
        let decision = audit::audit_event(
            &caller(tenant),
            "identity.oidc.candidate.put",
            RESOURCE,
            &Permission::identity_connections_write().to_string(),
            wyrd_spec::vala::api::AuditOutcome::Allowed,
        );
        owner
            .put_candidate(tenant, staged, &decision, &origin())
            .await
            .expect("candidate is staged");
    }

    /// Count recorded `(outcome)` decisions for `operation`, ordered by
    /// outcome, once everything `state` staged has reached `scribe`.
    ///
    /// # Panics
    /// Panics when the outbox does not settle.
    async fn decisions(
        state: &PlatformState,
        scribe: &RecordingScribe,
        operation: &str,
    ) -> Vec<(String, i64)> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        assert_eq!(
            state.bifrost.scribe_outbox().settle(deadline).await,
            0,
            "audit settles"
        );
        let mut counts = std::collections::BTreeMap::<String, i64>::new();
        for decision in scribe.audit_decisions() {
            if decision.operation == operation {
                *counts.entry(decision.outcome).or_default() += 1;
            }
        }
        counts.into_iter().collect()
    }

    /// The candidate's `(tested_revision, tested_until is set)` stamp.
    ///
    /// # Panics
    /// Panics when the candidate cannot be read or is missing.
    async fn stamp(fixture: &PgFixture) -> (Option<i64>, bool) {
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        let row = human_connection_in_state(&mut conn, "Candidate")
            .await
            .expect("candidate reads")
            .expect("candidate exists");
        conn.commit().await.expect("commit");
        (row.tested_revision, row.tested_until.is_some())
    }

    /// Beginning a test records one allowed decision and returns an
    /// authorization URL for the candidate's client and the deployment
    /// callback carrying state, nonce, and an S256 PKCE challenge. Its state
    /// is stored bound to this caller and the exact candidate revision, while
    /// the candidate itself stays untested until the sign-in completes.
    ///
    /// # Panics
    /// Panics when the test is refused, the URL or stored state differs, or
    /// the candidate is stamped.
    #[tokio::test]
    async fn beginning_a_test_binds_one_sign_in_to_the_caller_and_revision() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let provider = passing_provider().await;
        let check = Arc::new(AllowFirst {
            allowed: AtomicUsize::new(usize::MAX),
            evaluations: AtomicUsize::new(0),
        });
        let scribe = Arc::new(RecordingScribe::default());
        let state = test_state(&fixture, Arc::clone(&check), &scribe);
        stage_candidate(&state, tenant, &provider).await;

        let Json(begun) = test_candidate(
            State(state.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(tenant)),
            Json(ConnectionTestRequest {
                expected_revision: 1,
            }),
        )
        .await
        .expect("the candidate passes its provider checks");

        let url = Url::parse(begun.authorization_url.as_str()).expect("authorization url parses");
        assert_eq!(url.path(), "/authorize");
        let query: std::collections::HashMap<String, String> =
            url.query_pairs().into_owned().collect();
        assert_eq!(query["client_id"], "wyrd-human");
        assert_eq!(
            query["redirect_uri"],
            format!("{PUBLIC_ORIGIN}/auth/callback")
        );
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["code_challenge_method"], "S256");
        assert!(!query["nonce"].is_empty());
        let state_hash = Sha256Hex::digest(query["state"].as_bytes());
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        let pending = consume_login_state(&mut conn, &state_hash)
            .await
            .expect("login state reads")
            .expect("the test state is pending");
        conn.commit().await.expect("commit");
        assert_eq!(pending.connection.connection_revision, 1);
        assert_eq!(pending.issuer, provider.uri());
        assert_eq!(
            pending.initiation,
            LoginInitiation::ConnectionTest(ConnectionTester {
                principal_id: PrincipalId::new(Uuid::nil()),
                principal_kind: PrincipalKindTag::User,
            })
        );
        assert_eq!(check.evaluations.load(Ordering::SeqCst), 1);
        assert_eq!(
            decisions(&state, &scribe, "identity.oidc.candidate.test").await,
            vec![("allowed".to_owned(), 1)]
        );
        assert_eq!(stamp(&fixture).await, (None, false));
    }

    /// The candidate PUT decides authorization before it interprets the raw
    /// body: an unauthorized caller sending garbage gets an audited `403`, not
    /// a validation error; an authorized caller gets `VALIDATION` for bytes
    /// that are not JSON, `UNSUPPORTED_CLIENT_AUTH` for `PrivateKeyJwt`, and a
    /// staged candidate for a valid body.
    ///
    /// # Panics
    /// Panics when any response or recorded decision differs from the above.
    #[tokio::test]
    async fn put_candidate_authorizes_before_decoding_its_body() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let scribe = Arc::new(RecordingScribe::default());
        let denied = test_state(
            &fixture,
            Arc::new(AllowFirst {
                allowed: AtomicUsize::new(0),
                evaluations: AtomicUsize::new(0),
            }),
            &scribe,
        );
        let refused = put_candidate(
            State(denied.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(tenant)),
            Bytes::from_static(b"{not json"),
        )
        .await
        .expect_err("an unauthorized caller is refused");
        assert_eq!(refused.0.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
        assert_eq!(
            decisions(&denied, &scribe, "identity.oidc.candidate.put").await,
            vec![("denied".to_owned(), 1)]
        );

        let state = test_state(
            &fixture,
            Arc::new(AllowFirst {
                allowed: AtomicUsize::new(usize::MAX),
                evaluations: AtomicUsize::new(0),
            }),
            &scribe,
        );
        let malformed = put_candidate(
            State(state.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(tenant)),
            Bytes::from_static(b"{not json"),
        )
        .await
        .expect_err("malformed input is refused");
        assert_eq!(malformed.0.code(), "WYRD_SPEC_400_VALIDATION");

        let unsupported = put_candidate(
            State(state.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(tenant)),
            candidate_body("https://idp.example.com", "PrivateKeyJwt"),
        )
        .await
        .expect_err("PrivateKeyJwt is refused");
        assert_eq!(
            unsupported.0.code(),
            "WYRD_AUTH_400_UNSUPPORTED_CLIENT_AUTH"
        );

        let Json(staged) = put_candidate(
            State(state.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(tenant)),
            candidate_body("https://idp.example.com", "Public"),
        )
        .await
        .expect("a valid body stages");
        assert_eq!(staged.revision, 1);
        assert_eq!(
            decisions(&state, &scribe, "identity.oidc.candidate.put").await,
            vec![("allowed".to_owned(), 3), ("denied".to_owned(), 1)]
        );
    }

    /// Renewing a connection's stored client secret reseals the unchanged
    /// secret under a fresh data key and keeps the connection's id,
    /// revision, test stamp, and Active binding, so login keeps working with
    /// no reconfiguration. A renewal racing a deactivation loses with a
    /// conflict and never re-enables the connection; a retired connection,
    /// another tenant's caller, and an unauthorized caller are refused, and a
    /// key outage changes nothing.
    ///
    /// # Panics
    /// Panics when a renewal outcome, stored row, opened secret, or recorded
    /// decision differs from the above.
    #[tokio::test]
    async fn renewing_a_connection_secret_keeps_its_revision_and_login() {
        use secrecy::ExposeSecret as _;
        use wyrd_auth_oidc::ClientAuth;
        use wyrd_sql::queries::auth::{
            promote_tested_human_candidate, stamp_human_candidate_tested,
        };
        const SECRET: &str = "human-client-secret-unchanged";

        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let provider = passing_provider().await;
        let transit = wyrd_dev_fixtures::kms::TransitFixture::start_delayed(
            std::time::Duration::from_millis(300),
        )
        .await;
        let kms = Arc::new(
            wyrd_kms::WyrdKms::new(&transit.config("human", &[]), false).expect("transit facade"),
        );
        let scribe = Arc::new(RecordingScribe::default());
        let allow = || {
            Arc::new(AllowFirst {
                allowed: AtomicUsize::new(usize::MAX),
                evaluations: AtomicUsize::new(0),
            })
        };
        let with_transit = |state: PlatformState| {
            let audit = Arc::clone(state.bifrost.scribe_outbox());
            state.with_owners_for_test(|owners| {
                owners.auth.auth_mut_for_test().human_connections = Some(HumanConnections::new(
                    fixture.wyrd_postgres().clone(),
                    Some(Arc::clone(&kms)),
                    ScreenedHttp::allowing_internal(),
                    audit,
                ));
            })
        };
        let state = with_transit(test_state(&fixture, allow(), &scribe));
        let owner = connections(&state).expect("owner configured");
        let body = serde_json::json!({
            "issuer": provider.uri(),
            "client_id": "wyrd-human",
            "client_auth": "SecretBasic",
            "client_secret": SECRET,
            "claim_mapping": { "subject": "sub" },
        });
        let input = ConnectionInput::from_slice(&serde_json::to_vec(&body).expect("body"))
            .expect("candidate input is valid");
        let staged = owner.stage(tenant, input).await.expect("candidate stages");
        let decision = audit::audit_event(
            &caller(tenant),
            "identity.oidc.candidate.put",
            RESOURCE,
            &Permission::identity_connections_write().to_string(),
            wyrd_spec::vala::api::AuditOutcome::Allowed,
        );
        let candidate = owner
            .put_candidate(tenant, staged, &decision, &origin())
            .await
            .expect("candidate is staged");
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        stamp_human_candidate_tested(
            &mut conn,
            candidate.id,
            1,
            &format!("{}/jwks", provider.uri()),
            std::time::Duration::from_secs(600),
        )
        .await
        .expect("stamp")
        .expect("candidate stamped");
        promote_tested_human_candidate(&mut conn, 1)
            .await
            .expect("promote")
            .expect("candidate promoted");
        conn.commit().await.expect("commit");
        let active_row = || async {
            let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
            let row = human_connection_in_state(&mut conn, "Active")
                .await
                .expect("active reads");
            conn.commit().await.expect("commit");
            row
        };
        let before = active_row().await.expect("active exists");

        let Json(renewed) = renew_connection_encryption(
            State(state.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(tenant)),
            Path((serde::de::IgnoredAny, candidate.id)),
        )
        .await
        .expect("renewal");
        assert_eq!(
            (
                renewed.id,
                renewed.revision,
                renewed.state,
                renewed.tested_revision
            ),
            (
                candidate.id,
                1,
                wyrd_spec::auth::HumanConnectionState::Active,
                Some(1)
            ),
            "renewal keeps the connection's identity, revision, and stamp"
        );
        let after = active_row().await.expect("still active");
        assert_eq!(after.revision, before.revision);
        assert_ne!(
            after.client_secret_enc, before.client_secret_enc,
            "the secret is resealed under a fresh data key"
        );
        let active = owner
            .active_connection(tenant)
            .await
            .expect("active opens")
            .expect("active exists");
        assert_eq!(active.binding.connection_revision, before.revision);
        let ClientAuth::SecretBasic(opened) = &active.trusted.client_auth else {
            panic!("the connection still authenticates with its secret");
        };
        assert_eq!(
            opened.expose_secret(),
            SECRET,
            "login uses the unchanged secret"
        );

        let foreign = fixture
            .seed_additional_tenant("human-renewal-foreign")
            .await
            .expect("second tenant seeds");
        let refused = renew_connection_encryption(
            State(state.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(foreign)),
            Path((serde::de::IgnoredAny, candidate.id)),
        )
        .await
        .expect_err("another tenant cannot see the connection");
        assert_eq!(refused.0.code(), "WYRD_SPEC_404_NOT_FOUND");

        transit.set_available(false);
        let outage = renew_connection_encryption(
            State(state.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(tenant)),
            Path((serde::de::IgnoredAny, candidate.id)),
        )
        .await
        .expect_err("a key outage refuses");
        transit.set_available(true);
        assert_eq!(outage.0.code(), "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
        assert_eq!(
            active_row().await.expect("active").client_secret_enc,
            after.client_secret_enc,
            "a refused renewal writes nothing"
        );

        let encrypts = transit.requests("encrypt").await;
        let renewal = renew_connection_encryption(
            State(state.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(tenant)),
            Path((serde::de::IgnoredAny, candidate.id)),
        );
        let deactivate = async {
            while transit.requests("encrypt").await <= encrypts {
                tokio::task::yield_now().await;
            }
            deactivate_active(
                State(state.clone()),
                wyrd_server_http::HttpCaller(caller(tenant)),
            )
            .await
        };
        let (lost, retired) = tokio::join!(renewal, deactivate);
        assert_eq!(retired.expect("deactivation"), StatusCode::NO_CONTENT);
        assert_eq!(
            lost.expect_err("the renewal loses to the deactivation")
                .0
                .code(),
            "WYRD_AUTH_409_CONNECTION_CONFLICT"
        );
        assert!(
            owner
                .active_connection(tenant)
                .await
                .expect("reads")
                .is_none(),
            "renewal never re-enables a retired connection"
        );
        let retired = renew_connection_encryption(
            State(state.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(tenant)),
            Path((serde::de::IgnoredAny, candidate.id)),
        )
        .await
        .expect_err("a retired connection holds nothing to renew");
        assert_eq!(retired.0.code(), "WYRD_SPEC_404_NOT_FOUND");

        let restaged = owner
            .stage(
                tenant,
                ConnectionInput::from_slice(&serde_json::to_vec(&body).expect("body"))
                    .expect("candidate input is valid"),
            )
            .await
            .expect("second candidate stages");
        let second = owner
            .put_candidate(tenant, restaged, &decision, &origin())
            .await
            .expect("second candidate is staged");
        let candidate_secret = || async {
            let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
            let row = human_connection_in_state(&mut conn, "Candidate")
                .await
                .expect("candidate reads")
                .expect("candidate exists");
            conn.commit().await.expect("commit");
            row.client_secret_enc
        };
        let sealed = candidate_secret().await;
        let (cut_pool, _) = fixture
            .fresh_runtime_handles()
            .await
            .expect("separate pools connect");
        let cut_off = test_state(&fixture, allow(), &scribe);
        let audit = Arc::clone(cut_off.bifrost.scribe_outbox());
        let cut_off = cut_off.with_owners_for_test(|owners| {
            owners.auth.auth_mut_for_test().human_connections = Some(HumanConnections::new(
                cut_pool.clone(),
                Some(Arc::clone(&kms)),
                ScreenedHttp::allowing_internal(),
                audit,
            ));
        });
        let encrypts = transit.requests("encrypt").await;
        let renewal = renew_connection_encryption(
            State(cut_off.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(tenant)),
            Path((serde::de::IgnoredAny, second.id)),
        );
        let cut = async {
            while transit.requests("encrypt").await <= encrypts {
                tokio::task::yield_now().await;
            }
            cut_pool.app_pool().close().await;
        };
        let (failed, ()) = tokio::join!(renewal, cut);
        assert_eq!(
            failed
                .expect_err("a store failure after the reseal refuses")
                .0
                .code(),
            "WYRD_AUTH_503_VERIFY_UNAVAILABLE"
        );
        assert_eq!(
            candidate_secret().await,
            sealed,
            "a renewal that cannot store writes nothing"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        assert_eq!(
            cut_off.bifrost.scribe_outbox().settle(deadline).await,
            0,
            "audit settles"
        );

        let denied = with_transit(test_state(
            &fixture,
            Arc::new(AllowFirst {
                allowed: AtomicUsize::new(0),
                evaluations: AtomicUsize::new(0),
            }),
            &scribe,
        ));
        let refused = renew_connection_encryption(
            State(denied.clone()),
            PublicOrigin(origin()),
            wyrd_server_http::HttpCaller(caller(tenant)),
            Path((serde::de::IgnoredAny, candidate.id)),
        )
        .await
        .expect_err("an unauthorized caller is refused");
        assert_eq!(refused.0.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
        assert_eq!(
            decisions(
                &denied,
                &scribe,
                "identity.oidc.connection.renew_encryption"
            )
            .await,
            vec![("allowed".to_owned(), 6), ("denied".to_owned(), 1)],
            "each authorized renewal stages one allowance, even when its store fails \
             after the reseal"
        );
    }
}
