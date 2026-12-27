//! `POST /v1/tenants/{tenantKey}/principals/{id}/revoke` — suspend a principal so it can mint no new token.

use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use std::fmt::Display;
use wyrd_runtime::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::RevokePrincipalRequest;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::vala::{AuditDetail, RevocationReason};

use crate::state::PlatformState;
use wyrd_auth::revoke::revoke_principal_in_conn;
use wyrd_server_auth::audit;
use wyrd_server_http::TenantKey;
use wyrd_server_http::{WyrdErrorResponse, internal_failure, path_rejection};
use wyrd_server_outbox::stage_cancelled;
use wyrd_sql::TenantConn;

/// Revoke one principal under the caller's tenant.
///
/// Revocation suspends the principal, so every tenant issuance path refuses its
/// next token; a token it already holds is refused once the change
/// propagates, within five seconds. Its unfinished Verifier executions are cancelled in the same commit.
///
/// Revocation is an administrative authorization boundary: the
/// `service_accounts:write` verdict is audited for both outcomes. Either
/// decision is staged on the process audit outbox as soon as it is reached,
/// before the suspension runs, and never delays or fails the request. An
/// authorized revoke that names no principal of that kind, or whose store
/// write fails, is still an authorization decision: its allowance is staged
/// regardless of the effect.
///
/// The request body is the contract, not decoration. Its `principal_kind`
/// selects the table the id is resolved in, and its `reason` is folded into
/// the audited decision, because the operator's justification is the one part
/// of a revocation that cannot be reconstructed afterwards. The reason is
/// screened by [`RevocationReason`] first, so a pasted credential is refused
/// rather than persisted.
///
/// # Errors
/// Returns [`WyrdError::PermissionDeniedRbac`] when the caller lacks
/// `service_accounts:write`, [`WyrdError::MissingRequiredField`] when the
/// reason is empty, oversized, or secret-like, [`WyrdError::PrincipalNotFound`]
/// when no principal of that kind exists in the tenant,
/// and an internal error when the revocation transaction cannot be acquired or
/// committed.
#[utoipa::path(
    post,
    path = "/principals/{id}/revoke",
    params(("id" = PrincipalId, Path, description = "Principal whose tokens stop working")),
    request_body = RevokePrincipalRequest,
    responses(
        (status = 200, description = "Principal suspended; it can mint no new token, tokens it \
          already holds lapse at expiry, and its unfinished Verifier executions are cancelled"),
        (status = 400, description = "A path identifier is not a valid UUID, or the revocation \
          reason is missing, oversized, or secret-like (WYRD_SPEC_400_VALIDATION, \
          WYRD_VALIDATION_400_MISSING_REQUIRED_FIELD)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Tenant principal administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such principal of that kind in the caller's tenant \
          (WYRD_AUTH_404_PRINCIPAL_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Principals"
)]
pub async fn revoke_principal(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    target_id: Result<Path<(TenantKey, PrincipalId)>, PathRejection>,
    Json(request): Json<RevokePrincipalRequest>,
) -> Result<(), WyrdErrorResponse> {
    let Path((_, target_id)) = target_id.map_err(|rejection| path_rejection(&rejection))?;
    let tenant = caller.principal.tenant_id;
    let reason = RevocationReason::new(request.reason).map_err(|error| {
        WyrdErrorResponse::from(WyrdError::MissingRequiredField {
            message: format!("revocation reason is not recordable: {error}"),
            details: serde_json::json!({ "field": "reason" }),
        })
    })?;

    let mut decision = audit::authorize_service_accounts_write(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        "revoke principals",
        "auth.principal.revoke",
        &format!("principal:{target_id}"),
    )
    .map_err(WyrdErrorResponse::from)?;
    decision.detail = Some(AuditDetail::PrincipalRevocation {
        principal_id: target_id,
        principal_kind: request.principal_kind,
        reason,
        delegation_chain: wyrd_runtime::audit_delegation_chain(&caller.delegation_chain),
    });
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, decision);

    let mut conn = acquire_conn(&state, tenant).await?;
    // A miss is an authorized decision with no effect, so the transaction
    // commits nothing; any other failure drops `conn` and rolls back.
    let outcome =
        revoke_principal_in_conn(&mut conn, target_id, request.principal_kind, tenant).await;
    if let Err(error) = &outcome
        && !matches!(error, WyrdError::PrincipalNotFound { .. })
    {
        return outcome.map(drop).map_err(WyrdErrorResponse::from);
    }
    let occurred_at = chrono::Utc::now();
    conn.commit().await.map_err(internal_error)?;
    let cancelled = outcome.map_err(WyrdErrorResponse::from)?;
    if !state.postgres.wyrd().selects_progress() {
        stage_cancelled(
            state.bifrost.scribe_outbox(),
            tenant,
            cancelled,
            occurred_at,
        );
    }
    Ok(())
}

async fn acquire_conn(
    state: &PlatformState,
    tenant: DataTenantId,
) -> Result<TenantConn<'_>, WyrdErrorResponse> {
    state
        .postgres
        .tenant_conn(tenant)
        .await
        .map_err(internal_error)
}

/// Refuse a revocation request with a stable message, logging the real cause.
///
/// Reuses the server's one internal-failure constructor so the source's
/// `Display` — a SQL error, a pool timeout — reaches the trace and never the
/// problem body.
fn internal_error(cause: impl Display) -> WyrdErrorResponse {
    WyrdErrorResponse::from(internal_failure("principal revocation failed", &cause))
}
