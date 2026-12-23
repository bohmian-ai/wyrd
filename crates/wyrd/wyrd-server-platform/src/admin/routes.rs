//! Tenant-admin CRUD for trusted OIDC issuers and workload bindings.
//!
//! These routes are the authoring control plane for the cloud-issuer trust
//! store: `POST/GET/DELETE /v1/tenants/{tenantKey}/admin/trusted-issuers` and
//! `/v1/tenants/{tenantKey}/admin/workload-bindings`. Every mutation is permission-gated
//! (`service_accounts:write`) and writes through a [`TenantConn`] on the
//! RLS-scoped tenant pool, so Postgres row-level security is the load-bearing
//! tenant boundary — no per-query tenant filtering.
//!
//! Create resolves OIDC discovery exactly once to fill `jwks_uri`, seals the
//! client secret through the deployment `[kms]` before insert, and never lets a
//! plaintext secret reach a column, log, or response (GET redacts it). Reads and
//! deletes never touch discovery.
//!
//! Every handler stages its `service_accounts:write` verdict exactly once on the
//! process audit outbox before its work, so the decision survives a conflict,
//! not-found, or failed write, and no handler waits for, or fails on, the audit
//! commit.

use serde::de::DeserializeOwned;
use serde_json::Value as JsonValue;
use sqlx::Error as SqlxError;
use std::fmt::Display;
use std::time::Duration;

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use secrecy::SecretString;
use serde::Deserialize;
use wyrd_auth_oidc::{
    ClaimMapping, ClaimPath, ClientAuth, RelyingPartyError, ScreenError, TrustedIssuer,
    WorkloadBinding,
};
use wyrd_spec::auth::{
    ClaimMappingPayload, ClientAuthKind, CreateTrustedIssuerRequest, CreateWorkloadBindingRequest,
    IssuerTokenPolicy, IssuerUrl, PrincipalId, ReplaceTrustedIssuerSecretRequest,
    TrustedIssuerPage, TrustedIssuerQuery, TrustedIssuerView, WorkloadBindingView,
    refuse_human_trusted_issuer,
};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::ids::CardUid;
use wyrd_sql::queries::auth::{
    TrustedIssuerWrite, delete_trusted_issuer, delete_workload_binding,
    delete_workload_bindings_for_issuer, insert_trusted_issuer, insert_workload_binding,
    swap_trusted_issuer_secret, trusted_issuer_by_url, trusted_issuer_page,
    workload_bindings_for_tenant,
};
use wyrd_sql::row_types::auth::{TrustedIssuerListRow, WorkloadBindingRow};
use wyrd_sql::{SqlError, TenantConn};

use crate::state::PlatformState;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_auth::pg_resolvers::{
    binding_write_from_binding, issuer_write_from_trusted, renew_trusted_issuer_secret,
    seal_trusted_issuer_replacement,
};
use wyrd_server_auth::Caller;
use wyrd_server_auth::audit;
use wyrd_server_foundation::DeploymentProfile;
use wyrd_server_http::DirectoryLimit;
use wyrd_server_http::{WyrdErrorResponse, internal_failure, query_rejection};

/// Default JWKS key-cache TTL when a create request omits `jwks_ttl_secs`.
const DEFAULT_JWKS_TTL: Duration = Duration::from_hours(1);

/// Build the tenant-admin CRUD routes for the `/v1` group.
pub fn admin_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(
            create_trusted_issuer,
            list_trusted_issuers,
            delete_trusted_issuer_route
        ))
        .routes(routes!(renew_trusted_issuer_encryption))
        .routes(routes!(replace_trusted_issuer_secret))
        .routes(routes!(
            create_workload_binding,
            list_workload_bindings,
            delete_workload_binding_route
        ))
        .with_state(state)
}

// --------------------------------------------------------------------------
// Wire-DTO conversions
//
// The request/response DTOs themselves live in `wyrd_spec::auth::admin`. The
// orphan rule forbids `impl From<wyrd_auth_oidc::_> for wyrd_spec::_` here
// (neither type is local to this crate), so every mapping to or from the
// domain and row types is a free function below.
// --------------------------------------------------------------------------

/// Build the domain [`ClaimMapping`] from its serde mirror; [`ClaimPath`] is
/// not directly (de)serializable.
fn claim_mapping_into_domain(payload: ClaimMappingPayload) -> ClaimMapping {
    ClaimMapping {
        subject: ClaimPath::new(payload.subject),
        email: payload.email.map(ClaimPath::new),
        groups: payload.groups.map(ClaimPath::new),
    }
}

fn principal_kind_policy(payload: IssuerTokenPolicy) -> IssuerTokenPolicy {
    payload
}

/// Build the domain [`ClientAuth`], requiring a secret for the secret-bearing
/// variants. A missing secret on `SecretBasic`/`SecretPost` is a client error.
fn request_client_auth(
    request: &CreateTrustedIssuerRequest,
) -> Result<ClientAuth, WyrdErrorResponse> {
    match request.client_auth {
        ClientAuthKind::SecretBasic => Ok(ClientAuth::SecretBasic(required_secret(request)?)),
        ClientAuthKind::SecretPost => Ok(ClientAuth::SecretPost(required_secret(request)?)),
        ClientAuthKind::PrivateKeyJwt => Ok(ClientAuth::PrivateKeyJwt),
        ClientAuthKind::Public => Ok(ClientAuth::Public),
    }
}

/// Extract a non-empty `client_secret` from the create request, or fail with a
/// `400` [`WyrdError::MissingRequiredField`]. Called only for the secret-bearing
/// client-auth variants (`SecretBasic`/`SecretPost`).
///
/// # Errors
/// Returns [`WyrdError::MissingRequiredField`] as a `400` when `client_secret`
/// is absent or empty.
fn required_secret(
    request: &CreateTrustedIssuerRequest,
) -> Result<SecretString, WyrdErrorResponse> {
    match request.client_secret.as_ref() {
        Some(secret) if !secret.expose().is_empty() => Ok(secret.clone().into_secret_string()),
        _ => Err(WyrdErrorResponse::from(WyrdError::MissingRequiredField {
            message: "client_secret is required for SecretBasic and SecretPost client auth"
                .to_owned(),
            details: serde_json::json!({ "field": "client_secret" }),
        })),
    }
}

/// Redacted issuer projection from a write row. Never carries the client secret.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a JSONB column this server just wrote
/// does not decode into its contract type — the response is typed, so a row
/// that cannot be projected is a server defect rather than a caller error.
fn trusted_issuer_view_from_write(
    write: &TrustedIssuerWrite,
) -> Result<TrustedIssuerView, WyrdErrorResponse> {
    Ok(TrustedIssuerView {
        issuer: write.issuer_url.clone(),
        jwks_uri: write.jwks_uri.clone(),
        expected_audience: write.expected_audience.clone(),
        client_id: write.client_id.clone(),
        client_auth: write.client_auth.clone(),
        principal_kind: write.principal_kind.clone(),
        jwks_ttl_secs: write.jwks_ttl_secs,
        claim_mapping: from_stored_json(&write.claim_mapping)?,
        group_role_map: from_stored_json(&write.group_role_map)?,
        default_roles: from_stored_json(&write.default_roles)?,
    })
}

/// Redacted issuer projection from a stored row.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a stored JSONB column does not decode
/// into its contract type.
fn trusted_issuer_view_from_row(
    row: TrustedIssuerListRow,
) -> Result<TrustedIssuerView, WyrdErrorResponse> {
    Ok(TrustedIssuerView {
        issuer: row.issuer_url,
        jwks_uri: row.jwks_uri,
        expected_audience: row.expected_audience,
        client_id: row.client_id,
        client_auth: row.client_auth,
        principal_kind: row.principal_kind,
        jwks_ttl_secs: row.jwks_ttl_secs,
        claim_mapping: from_stored_json(&row.claim_mapping)?,
        group_role_map: from_stored_json(&row.group_role_map)?,
        default_roles: from_stored_json(&row.default_roles)?,
    })
}

/// Decode one stored JSONB column into the concrete type the wire declares.
///
/// The admin views used to hand these columns back as raw `serde_json::Value`,
/// which made the published contract a lie: a caller could not tell a claim
/// mapping from a role list. Decoding here is what lets the response type name
/// the real shape.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the column does not match `T`. Nothing
/// about the stored value reaches the caller; a malformed row is this
/// deployment's problem, not the requester's.
fn from_stored_json<T: DeserializeOwned>(stored: &JsonValue) -> Result<T, WyrdErrorResponse> {
    serde_json::from_value(stored.clone()).map_err(internal_error)
}

/// Workload-binding projection from a stored row.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the stored default root is not a
/// Card UID.
fn workload_binding_view_from_row(
    row: WorkloadBindingRow,
) -> Result<WorkloadBindingView, WyrdErrorResponse> {
    Ok(WorkloadBindingView {
        issuer: row.issuer_url,
        subject: row.subject,
        audience: row.audience,
        principal_id: PrincipalId::new(row.principal_id),
        workload_uid: row
            .workload_uid
            .map(CardUid::from_uuid)
            .transpose()
            .map_err(internal_error)?,
    })
}

/// Query for deleting one issuer, with the cascade flag.
#[derive(Debug, Deserialize)]
struct DeleteIssuerQuery {
    issuer: String,
    #[serde(default)]
    cascade: bool,
}

/// Query addressing one trusted issuer by URL.
#[derive(Debug, Deserialize)]
struct IssuerQuery {
    issuer: String,
}

/// Query for addressing one workload binding by `(issuer, subject)`.
#[derive(Debug, Deserialize)]
struct BindingQuery {
    issuer: String,
    subject: String,
}

/// Optional exact-match filters for the workload-binding list. Both default to
/// `None`, which lists every binding for the caller's tenant.
#[derive(Debug, Default, Deserialize)]
struct BindingFilter {
    #[serde(default)]
    issuer: Option<String>,
    #[serde(default)]
    subject: Option<String>,
}

// --------------------------------------------------------------------------
// Handlers — trusted issuers
// --------------------------------------------------------------------------

/// `POST /v1/tenants/{tenantKey}/admin/trusted-issuers` — register a trusted OIDC issuer for the
/// caller's tenant.
///
/// Gated on `service_accounts:write`. Resolves OIDC discovery once to fill
/// `jwks_uri`, seals any client secret through the deployment `[kms]` before
/// insert (fails closed if a secret is supplied without one), and writes
/// through the RLS `TenantConn`. Returns the redacted [`TrustedIssuerView`]
/// (never the secret).
///
/// Local request validation and discovery run before the transaction opens; the
/// Allowed row is staged as soon as the permission is decided, so the decision
/// is recorded whether or not the issuer row commits.
///
/// # Errors
///
/// Returns a `400` for a Human issuer (`HUMAN_CONNECTION_REQUIRED`, before any
/// authorization or IO), a missing secret, or a blocked issuer, the RBAC denial,
/// a `503` when
/// discovery, `[kms]`, or the store is unavailable, and a `409` for a
/// duplicate issuer.
#[utoipa::path(
    post,
    path = "/admin/trusted-issuers",
    request_body = CreateTrustedIssuerRequest,
    responses(
        (status = 200, description = "Issuer registered; the client secret is never returned",
         body = TrustedIssuerView),
        (status = 400, description = "The issuer URL is malformed, resolves to a blocked address, \
          or a required field is missing (WYRD_VALIDATION_400_MISSING_REQUIRED_FIELD); or the \
          issuer is `principal_kind = human`, which is configured through the tenant OIDC \
          connection API instead (WYRD_AUTH_400_HUMAN_CONNECTION_REQUIRED)",
         body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks service_accounts:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "The issuer is already registered for this tenant \
          (WYRD_AUTH_409_ADMIN_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "A tenant store write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "OIDC discovery, [kms], or the store is unavailable, or no \
          verifier is configured for the access token \
          (WYRD_AUTH_503_DISCOVERY_UNAVAILABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Admin"
)]
async fn create_trusted_issuer(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Json(request): Json<CreateTrustedIssuerRequest>,
) -> Result<Json<TrustedIssuerView>, WyrdErrorResponse> {
    refuse_human_trusted_issuer(request.principal_kind).map_err(WyrdErrorResponse::from)?;
    let client_auth = request_client_auth(&request)?;
    let decision = audit::authorize_service_accounts_write(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        "manage trusted issuers",
        "admin.trusted_issuer.create",
        &format!(
            "trusted_issuer:{}",
            normalize_issuer(request.issuer.as_str())
        ),
    )
    .map_err(WyrdErrorResponse::from)?;
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, decision);

    // The only network call on any admin path, and only at create: discovery
    // resolves jwks_uri. A runtime read must never re-discover.
    let jwks_uri = discover_jwks_uri(&request.issuer, state.settings.deployment_profile).await?;

    let trusted = TrustedIssuer {
        tenant_id: caller.principal.tenant_id,
        issuer: request.issuer.clone(),
        jwks_uri,
        expected_audience: request.expected_audience.clone(),
        client_id: request.client_id.clone(),
        client_auth,
        claim_mapping: claim_mapping_into_domain(request.claim_mapping.clone()),
        group_role_map: request.group_role_map.clone(),
        // Authentication alone grants nothing: no implicit viewer fallback.
        default_roles: request.default_roles.clone().unwrap_or_default(),
        principal_kind: principal_kind_policy(request.principal_kind),
        jwks_ttl: request
            .jwks_ttl_secs
            .map_or(DEFAULT_JWKS_TTL, Duration::from_secs),
    };

    // Seal before the insert's transaction opens. A secret-bearing issuer
    // with no `[kms]` fails closed here — plaintext never lands in a column.
    let write = issuer_write_from_trusted(&trusted, state.auth.kms.as_deref())
        .await
        .map_err(seal_error)?;

    let mut conn = acquire_conn(&state, &caller).await?;
    insert_trusted_issuer(&mut conn, &write)
        .await
        .map_err(|error| map_write_error(error, AdminWriteTarget::TrustedIssuer))?;
    conn.commit().await.map_err(sql_unavailable)?;

    Ok(Json(trusted_issuer_view_from_write(&write)?))
}

/// `GET /v1/tenants/{tenantKey}/admin/trusted-issuers` — list the caller tenant's trusted issuers as
/// redacted [`TrustedIssuerView`]s in issuer order: every issuer, or one page
/// when `limit` is given, optionally only those holding a client secret.
/// Gated on `service_accounts:write`; no discovery or secret ever leaves the
/// store, and the list never reads a sealed secret.
///
/// # Errors
/// Returns a `400` for a malformed query or a limit outside 1–200, a `401`
/// when the request carries no usable token, a `403` when the
/// caller lacks `service_accounts:write`, a `500` when the store read fails,
/// and a `503` when the store is unavailable or no
/// token verifier is configured.
#[utoipa::path(
    get,
    path = "/admin/trusted-issuers",
    params(TrustedIssuerQuery),
    responses(
        (status = 200, description = "The tenant's trusted issuers, or one page of them, \
          client secrets redacted", body = TrustedIssuerPage),
        (status = 400, description = "The query is malformed or its limit is outside 1-200 \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks service_accounts:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "The store is unavailable, or no verifier is configured \
          for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Admin"
)]
#[tracing::instrument(name = "admin.trusted_issuer.list", skip(state, caller, query))]
async fn list_trusted_issuers(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<TrustedIssuerQuery>, QueryRejection>,
) -> Result<Json<TrustedIssuerPage>, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    let limit = DirectoryLimit::new(query.limit)?;
    let decision = audit::authorize_service_accounts_write(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        "read trusted issuers",
        "admin.trusted_issuer.list",
        "trusted_issuers",
    )
    .map_err(WyrdErrorResponse::from)?;
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, decision);

    let mut conn = acquire_conn(&state, &caller).await?;
    let mut rows = trusted_issuer_page(
        &mut conn,
        query.after.as_deref(),
        query.secret_only.unwrap_or(false),
        limit.fetch(),
    )
    .await
    .map_err(sql_unavailable)?;
    conn.commit().await.map_err(sql_unavailable)?;

    let next = limit.page(&mut rows, |row| row.issuer_url.clone());
    let issuers = rows
        .into_iter()
        .map(trusted_issuer_view_from_row)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(TrustedIssuerPage { issuers, next }))
}

/// `DELETE /v1/tenants/{tenantKey}/admin/trusted-issuers?issuer=&cascade=` — remove one issuer.
///
/// Gated on `service_accounts:write`. With `cascade=true` the referencing
/// workload bindings are deleted first so the FK `ON DELETE RESTRICT` does not
/// block the issuer delete; without it, a live binding fails the delete closed
/// (`409`). A missing issuer is a `404`. Returns `204 No Content`.
///
/// # Errors
/// Returns a `401` without a usable token, a `403` without
/// `service_accounts:write`, a `404` for an unknown issuer, a `409` when a live
/// binding still references it, a `500` when the delete fails, and
/// a `503` when the store is unavailable or no token verifier is configured.
#[utoipa::path(
    delete,
    path = "/admin/trusted-issuers",
    params(
        ("issuer" = String, Query, description = "Issuer URL to remove"),
        ("cascade" = Option<bool>, Query,
         description = "Remove the issuer's workload bindings first instead of failing closed")
    ),
    responses(
        (status = 204, description = "Issuer removed"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks service_accounts:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such issuer in this tenant \
          (WYRD_AUTH_404_ADMIN_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "Live workload bindings still reference the issuer and \
          cascade was not requested (WYRD_AUTH_409_ADMIN_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "A tenant store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "The store is unavailable, or no verifier is configured \
          for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Admin"
)]
async fn delete_trusted_issuer_route(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Query(query): Query<DeleteIssuerQuery>,
) -> Result<StatusCode, WyrdErrorResponse> {
    let issuer = normalize_issuer(&query.issuer);
    let decision = audit::authorize_service_accounts_write(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        "delete trusted issuers",
        "admin.trusted_issuer.delete",
        &format!("trusted_issuer:{issuer}"),
    )
    .map_err(WyrdErrorResponse::from)?;
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, decision);

    let mut conn = acquire_conn(&state, &caller).await?;

    // --cascade removes the referencing bindings first so the issuer delete is
    // not blocked by the FK ON DELETE RESTRICT. Without it, a live binding makes
    // the delete fail closed (23503 -> 409).
    if query.cascade {
        delete_workload_bindings_for_issuer(&mut conn, &issuer)
            .await
            .map_err(|error| map_write_error(error, AdminWriteTarget::WorkloadBinding))?;
    }

    let removed = delete_trusted_issuer(&mut conn, &issuer)
        .await
        .map_err(|error| map_write_error(error, AdminWriteTarget::TrustedIssuer))?;
    // "No such issuer" is a stable answer to an allowed request; the
    // transaction commits the no-op before the answer is returned.
    conn.commit().await.map_err(sql_unavailable)?;
    if removed == 0 {
        return Err(issuer_not_found(&issuer));
    }

    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/tenants/{tenantKey}/admin/trusted-issuers/renew-encryption?issuer=` — reseal a
/// trusted issuer's unchanged client secret under a fresh data key.
///
/// Gated on `service_accounts:write`. The envelope is read in one short
/// transaction, renewed with no transaction held, and swapped only if the row
/// still holds the bytes that were read, so a renewal never restores a
/// deleted issuer or overwrites a newer secret. Deleting the issuer is its
/// revocation; renewal never changes the secret the provider accepts.
///
/// # Errors
/// Returns a `401` without a usable token, a `403` without
/// `service_accounts:write`, a `404` for an unknown issuer, a `409` when the
/// issuer holds no client secret or changed during the renewal, and a `503`
/// when the store or the key service is unavailable.
#[utoipa::path(
    post,
    path = "/admin/trusted-issuers/renew-encryption",
    params(("issuer" = String, Query, description = "Issuer URL whose secret to renew")),
    responses(
        (status = 200, description = "Secret resealed; the issuer is unchanged",
         body = TrustedIssuerView),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks service_accounts:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such issuer in this tenant \
          (WYRD_AUTH_404_ADMIN_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The issuer holds no client secret, or was deleted or \
          reconfigured during the renewal (WYRD_AUTH_409_ADMIN_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The store or the key service is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Admin"
)]
#[tracing::instrument(
    level = "info",
    skip(state, caller, query),
    fields(operation = "admin.trusted_issuer.renew_encryption")
)]
async fn renew_trusted_issuer_encryption(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Query(query): Query<IssuerQuery>,
) -> Result<Json<TrustedIssuerView>, WyrdErrorResponse> {
    let issuer = normalize_issuer(&query.issuer);
    let decision = audit::authorize_service_accounts_write(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        "renew trusted issuer encryption",
        "admin.trusted_issuer.renew_encryption",
        &format!("trusted_issuer:{issuer}"),
    )
    .map_err(WyrdErrorResponse::from)?;
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, decision);

    let mut conn = acquire_conn(&state, &caller).await?;
    let row = trusted_issuer_by_url(&mut conn, &issuer)
        .await
        .map_err(sql_unavailable)?;
    conn.commit().await.map_err(sql_unavailable)?;
    let row = row.ok_or_else(|| issuer_not_found(&issuer))?;
    let observed = row
        .client_secret_enc
        .clone()
        .ok_or_else(|| issuer_conflict(&issuer, "the issuer holds no client secret"))?;
    let renewed = renew_trusted_issuer_secret(
        caller.data_tenant_id,
        &row,
        &observed,
        state.auth.kms.as_deref(),
    )
    .await
    .map_err(|_| {
        WyrdErrorResponse::from(WyrdError::ServiceUnavailable {
            message: "trusted issuer client secret protection is unavailable".to_owned(),
            details: serde_json::json!({ "reason": "kms_unavailable" }),
        })
    })?;

    let mut conn = acquire_conn(&state, &caller).await?;
    let swapped = swap_trusted_issuer_secret(&mut conn, &issuer, &observed, &renewed)
        .await
        .map_err(sql_unavailable)?;
    conn.commit().await.map_err(sql_unavailable)?;
    let row = swapped.ok_or_else(|| {
        issuer_conflict(&issuer, "the issuer changed during the encryption renewal")
    })?;
    trusted_issuer_view_from_row(row.into()).map(Json)
}

/// `PUT /v1/tenants/{tenantKey}/admin/trusted-issuers/client-secret?issuer=` — replace a
/// `SecretBasic` or `SecretPost` issuer's client secret in place.
///
/// Gated on `service_accounts:write`. The issuer row is read in one short
/// transaction, the supplied secret is sealed with no transaction held and
/// without opening the old envelope, and the new envelope is stored only if
/// the row still holds the envelope that was read. The issuer URL, client id,
/// method, and every workload binding are unchanged, so bound workloads keep
/// exchanging with no reconfiguration. A replacement racing a deletion or
/// another replacement loses with a conflict and restores nothing.
///
/// # Errors
/// Returns a `400` for an empty secret, a `401` without a usable token, a
/// `403` without `service_accounts:write`, a `404` for an unknown issuer, a
/// `409` when the issuer has no client secret or changed during the
/// replacement, and a `503` when the store or the key service is unavailable.
#[utoipa::path(
    put,
    path = "/admin/trusted-issuers/client-secret",
    params(("issuer" = String, Query, description = "Issuer URL whose secret to replace")),
    request_body = ReplaceTrustedIssuerSecretRequest,
    responses(
        (status = 200, description = "Secret replaced; it is never returned",
         body = TrustedIssuerView),
        (status = 400, description = "The client secret is empty \
          (WYRD_VALIDATION_400_MISSING_REQUIRED_FIELD)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks service_accounts:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such issuer in this tenant \
          (WYRD_AUTH_404_ADMIN_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The issuer authenticates without a client secret, or was \
          deleted or changed during the replacement (WYRD_AUTH_409_ADMIN_CONFLICT)",
         body = WyrdProblem),
        (status = 503, description = "The store is unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE), or the key service is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Admin"
)]
#[tracing::instrument(
    level = "info",
    skip(state, caller, query, request),
    fields(operation = "admin.trusted_issuer.replace_secret")
)]
async fn replace_trusted_issuer_secret(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Query(query): Query<IssuerQuery>,
    Json(request): Json<ReplaceTrustedIssuerSecretRequest>,
) -> Result<Json<TrustedIssuerView>, WyrdErrorResponse> {
    let issuer = normalize_issuer(&query.issuer);
    let decision = audit::authorize_service_accounts_write(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        "replace trusted issuer client secrets",
        "admin.trusted_issuer.replace_secret",
        &format!("trusted_issuer:{issuer}"),
    )
    .map_err(WyrdErrorResponse::from)?;
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, decision);
    let secret = request.client_secret.expose();
    if secret.is_empty() {
        return Err(WyrdErrorResponse::from(WyrdError::MissingRequiredField {
            message: "client_secret must not be empty".to_owned(),
            details: serde_json::json!({ "field": "client_secret" }),
        }));
    }

    let mut conn = acquire_conn(&state, &caller).await?;
    let row = trusted_issuer_by_url(&mut conn, &issuer)
        .await
        .map_err(sql_unavailable)?;
    conn.commit().await.map_err(sql_unavailable)?;
    let row = row.ok_or_else(|| issuer_not_found(&issuer))?;
    let observed = row.client_secret_enc.clone().ok_or_else(|| {
        issuer_conflict(&issuer, "the issuer authenticates without a client secret")
    })?;
    let sealed = seal_trusted_issuer_replacement(
        caller.data_tenant_id,
        &row,
        secret.as_bytes(),
        state.auth.kms.as_deref(),
    )
    .await
    .map_err(|_| {
        WyrdErrorResponse::from(WyrdError::ServiceUnavailable {
            message: "trusted issuer client secret protection is unavailable".to_owned(),
            details: serde_json::json!({ "reason": "kms_unavailable" }),
        })
    })?;

    let mut conn = acquire_conn(&state, &caller).await?;
    let swapped = swap_trusted_issuer_secret(&mut conn, &issuer, &observed, &sealed)
        .await
        .map_err(sql_unavailable)?;
    conn.commit().await.map_err(sql_unavailable)?;
    let row = swapped
        .ok_or_else(|| issuer_conflict(&issuer, "the issuer changed during the replacement"))?;
    trusted_issuer_view_from_row(row.into()).map(Json)
}

// --------------------------------------------------------------------------
// Handlers — workload bindings
// --------------------------------------------------------------------------

/// `POST /v1/tenants/{tenantKey}/admin/workload-bindings` — bind a workload identity
/// `(issuer, subject, audience)` to an active stable Service account and an
/// optional pinned default root.
///
/// Gated on `service_accounts:write`. The referenced issuer must already be
/// registered in this tenant; an FK violation maps to a `404` (create the issuer
/// first), as does a principal that is not an active Service account, and a
/// duplicate binding to a `409`. Writes through the RLS `TenantConn`.
///
/// # Errors
/// Returns a `401` without a usable token, a `403` without
/// `service_accounts:write`, a `404` when the issuer is not registered in this
/// tenant or the principal is not an active Service account, a `409` for a
/// duplicate binding, a `500` when the write fails, and a
/// `503` when the store is unavailable or no token verifier is configured.
#[utoipa::path(
    post,
    path = "/admin/workload-bindings",
    request_body = CreateWorkloadBindingRequest,
    responses(
        (status = 200, description = "Binding created", body = WorkloadBindingView),
        (status = 400, description = "A required field is missing or malformed \
          (WYRD_VALIDATION_400_MISSING_REQUIRED_FIELD)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks service_accounts:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "The named issuer is not trusted by this tenant \
          (WYRD_AUTH_404_ADMIN_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The binding already exists \
          (WYRD_AUTH_409_ADMIN_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "A tenant store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "The store is unavailable, or no verifier is configured \
          for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Admin"
)]
async fn create_workload_binding(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Json(request): Json<CreateWorkloadBindingRequest>,
) -> Result<Json<WorkloadBindingView>, WyrdErrorResponse> {
    let decision = audit::authorize_service_accounts_write(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        "manage workload bindings",
        "admin.workload_binding.create",
        &format!(
            "workload_binding:{}:{}",
            normalize_issuer(request.issuer.as_str()),
            request.subject
        ),
    )
    .map_err(WyrdErrorResponse::from)?;
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, decision);

    let binding = WorkloadBinding {
        tenant_id: caller.principal.tenant_id,
        issuer: request.issuer,
        subject: request.subject,
        audience: request.audience,
        principal_id: request.principal_id,
        workload_uid: request.workload_uid,
    };

    let mut conn = acquire_conn(&state, &caller).await?;
    let written = insert_workload_binding(&mut conn, &binding_write_from_binding(&binding))
        .await
        .map_err(|error| map_binding_write_error(error, &binding.issuer))?;
    if !written {
        return Err(WyrdErrorResponse::from(WyrdError::AdminNotFound {
            message: format!(
                "principal {} is not an active Service account in this tenant",
                binding.principal_id
            ),
            details: serde_json::json!({ "principal_id": binding.principal_id }),
        }));
    }
    conn.commit().await.map_err(sql_unavailable)?;

    Ok(Json(WorkloadBindingView {
        issuer: binding.issuer.as_str().to_owned(),
        subject: binding.subject,
        audience: binding.audience,
        principal_id: binding.principal_id,
        workload_uid: binding.workload_uid,
    }))
}

/// `GET /v1/tenants/{tenantKey}/admin/workload-bindings?issuer=&subject=` — list the caller tenant's
/// workload bindings, optionally filtered by exact issuer and/or subject. Gated
/// on `service_accounts:write`. The issuer filter is normalized to the stored
/// form so a trailing slash does not silently miss.
///
/// # Errors
/// Returns a `401` without a usable token, a `403` without
/// `service_accounts:write`, a `500` when the read fails, and a
/// `503` when the store is unavailable or no token verifier is configured.
#[utoipa::path(
    get,
    path = "/admin/workload-bindings",
    params(
        ("issuer" = Option<String>, Query, description = "Exact issuer to filter by"),
        ("subject" = Option<String>, Query, description = "Exact subject to filter by")
    ),
    responses(
        (status = 200, description = "The tenant's workload bindings",
         body = Vec<WorkloadBindingView>),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks service_accounts:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "The store is unavailable, or no verifier is configured \
          for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Admin"
)]
async fn list_workload_bindings(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Query(filter): Query<BindingFilter>,
) -> Result<Json<Vec<WorkloadBindingView>>, WyrdErrorResponse> {
    let decision = audit::authorize_service_accounts_write(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        "read workload bindings",
        "admin.workload_binding.list",
        "workload_bindings",
    )
    .map_err(WyrdErrorResponse::from)?;
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, decision);

    // Normalize the issuer filter to the stored form so a trailing slash does
    // not silently miss; the subject is matched verbatim.
    let issuer = filter.issuer.as_deref().map(normalize_issuer);
    let mut conn = acquire_conn(&state, &caller).await?;
    let rows =
        workload_bindings_for_tenant(&mut conn, issuer.as_deref(), filter.subject.as_deref())
            .await
            .map_err(sql_unavailable)?;
    conn.commit().await.map_err(sql_unavailable)?;

    let views = rows
        .into_iter()
        .map(workload_binding_view_from_row)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(views))
}

/// `DELETE /v1/tenants/{tenantKey}/admin/workload-bindings?issuer=&subject=` — remove one binding
/// addressed by `(issuer, subject)`. Gated on `service_accounts:write`. A missing
/// binding is a `404`. Returns `204 No Content`.
///
/// # Errors
/// Returns a `401` without a usable token, a `403` without
/// `service_accounts:write`, a `404` for an unknown binding, a `500` when the
/// delete fails, and a `503` when the store or the revocation
/// store is unavailable.
#[utoipa::path(
    delete,
    path = "/admin/workload-bindings",
    params(
        ("issuer" = String, Query, description = "Issuer of the binding to remove"),
        ("subject" = String, Query, description = "Subject of the binding to remove")
    ),
    responses(
        (status = 204, description = "Binding removed"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Caller lacks service_accounts:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such binding in this tenant \
          (WYRD_AUTH_404_ADMIN_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "The store is unavailable, or no verifier is configured \
          for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Admin"
)]
async fn delete_workload_binding_route(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Query(query): Query<BindingQuery>,
) -> Result<StatusCode, WyrdErrorResponse> {
    let issuer = normalize_issuer(&query.issuer);
    let decision = audit::authorize_service_accounts_write(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        "delete workload bindings",
        "admin.workload_binding.delete",
        &format!("workload_binding:{issuer}:{}", query.subject),
    )
    .map_err(WyrdErrorResponse::from)?;
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, decision);

    let mut conn = acquire_conn(&state, &caller).await?;
    let removed = delete_workload_binding(&mut conn, &issuer, &query.subject)
        .await
        .map_err(|error| map_write_error(error, AdminWriteTarget::WorkloadBinding))?;
    // An already-absent binding is a stable answer to an allowed request; the
    // transaction commits the no-op before the answer is returned.
    conn.commit().await.map_err(sql_unavailable)?;
    if removed == 0 {
        return Err(binding_not_found(&issuer, &query.subject));
    }

    Ok(StatusCode::NO_CONTENT)
}

// --------------------------------------------------------------------------
// Shared helpers
// --------------------------------------------------------------------------

/// Acquire an RLS [`TenantConn`] scoped to the caller's tenant, mapping an
/// acquisition failure to a `503`. Every admin handler mutates/reads through this
/// so Postgres row-level security is the load-bearing tenant boundary.
async fn acquire_conn<'a>(
    state: &'a PlatformState,
    caller: &Caller,
) -> Result<TenantConn<'a>, WyrdErrorResponse> {
    state
        .postgres
        .tenant_conn(caller.principal.tenant_id)
        .await
        .map_err(sql_unavailable)
}

/// Resolve the issuer's `jwks_uri` via OIDC discovery.
///
/// The issuer URL is already validated by [`IssuerUrl`]; a discovery failure is
/// a `503`. Only the discovery document is read
/// ([`ScreenedHttp::provider_metadata`](wyrd_auth_oidc::ScreenedHttp::provider_metadata));
/// the key set is fetched by the verifier when a token first needs it. The
/// read goes through the deployment's
/// [`ScreenedHttp`](wyrd_auth_oidc::ScreenedHttp), which owns the address
/// policy, the bounded resolution, the pinning, and the redirect refusal — the
/// same capability the login, token-exchange, and JWKS-refresh paths use, so
/// none of them can be the one that forgot.
///
/// # Errors
///
/// Returns a `MissingRequiredField` rejection when the issuer resolves to a
/// blocked address, and `DiscoveryUnavailable` when the host cannot be
/// resolved, the client cannot be built, or the discovery read fails or names
/// another issuer.
pub(crate) async fn discover_jwks_uri(
    issuer: &IssuerUrl,
    deployment_profile: DeploymentProfile,
) -> Result<url::Url, WyrdErrorResponse> {
    let metadata = deployment_profile
        .screened_http()
        .provider_metadata(issuer)
        .await
        .map_err(|error| discovery_error(issuer, error))?;
    Ok(metadata.jwks_uri().url().clone())
}

/// Project a failed discovery of `issuer` during issuer setup onto the admin
/// error catalog.
///
/// A screening refusal goes through [`screen_error`]; every other failure
/// (unreachable discovery or key set, an undecodable document, or one naming
/// another issuer) is logged with its cause and answered as
/// `DiscoveryUnavailable` naming only the issuer.
pub(crate) fn discovery_error(issuer: &IssuerUrl, error: RelyingPartyError) -> WyrdErrorResponse {
    match error {
        RelyingPartyError::Screened(error) => screen_error(error),
        error => {
            tracing::warn!(
                error = %error,
                issuer = issuer.as_str(),
                "OIDC discovery failed for issuer setup"
            );
            WyrdErrorResponse::from(WyrdError::DiscoveryUnavailable {
                message: "OIDC discovery failed for issuer".to_owned(),
                details: serde_json::json!({ "issuer": issuer.as_str() }),
            })
        }
    }
}

/// Project a screening refusal onto the admin error catalog.
///
/// A blocked address is the administrator's issuer being wrong and says so; a
/// resolution or client failure is transient infrastructure and is a `503`.
fn screen_error(error: ScreenError) -> WyrdErrorResponse {
    match error {
        ScreenError::Blocked => WyrdErrorResponse::from(WyrdError::MissingRequiredField {
            message: "issuer resolves to a blocked address range".to_owned(),
            details: serde_json::json!({ "field": "issuer" }),
        }),
        ScreenError::Unresolved | ScreenError::Client => {
            WyrdErrorResponse::from(WyrdError::DiscoveryUnavailable {
                message: "issuer could not be reached".to_owned(),
                details: serde_json::json!({ "field": "issuer" }),
            })
        }
    }
}

/// Normalize a query-supplied issuer to match the stored form (trailing slash
/// trimmed, as [`IssuerUrl::new`] does on the create path).
fn normalize_issuer(value: &str) -> String {
    value.trim_end_matches('/').to_owned()
}

/// Map a write-path SQLx error to an admin response.
///
/// A unique violation (duplicate create) and an FK violation (deleting an issuer
/// that still has live bindings, `ON DELETE RESTRICT`) are both `409` conflicts.
/// Anything else is a backend-unavailable `503`.
///
/// `target` names the administrative object in the caller's own vocabulary.
/// The physical constraint that fired is traced server-side and never returned:
/// it is an internal schema identifier, and putting it on the wire would both
/// disclose the schema to any authenticated tenant and make a physical rename a
/// change to the public contract.
///
/// The binding-insert path does not use this mapper: there an FK violation means
/// the referenced issuer is missing, which is a `404`, not a conflict. See
/// [`map_binding_write_error`].
fn map_write_error(error: SqlxError, target: AdminWriteTarget) -> WyrdErrorResponse {
    match SqlError::from(error) {
        SqlError::UniqueViolation { constraint } => {
            trace_conflict(&constraint, target, "duplicate");
            target.duplicate()
        }
        SqlError::FkViolation { constraint } => {
            trace_conflict(&constraint, target, "referenced");
            target.still_referenced()
        }
        other => sql_unavailable(other),
    }
}

/// The administrative object an admin write was acting on.
///
/// Conflict text is derived from this rather than from PostgreSQL so that the
/// public contract is owned by the route and stays stable across physical
/// schema changes.
#[derive(Clone, Copy, Debug)]
enum AdminWriteTarget {
    /// A tenant's trusted issuer registration.
    TrustedIssuer,
    /// A workload identity bound to a server-owned card.
    WorkloadBinding,
}

impl AdminWriteTarget {
    /// The stable wire spelling used in conflict details and traces.
    fn as_str(self) -> &'static str {
        match self {
            Self::TrustedIssuer => "trusted_issuer",
            Self::WorkloadBinding => "workload_binding",
        }
    }

    /// `409` for a create that collides with an existing row.
    fn duplicate(self) -> WyrdErrorResponse {
        let message = match self {
            Self::TrustedIssuer => "a trusted issuer with this issuer URL already exists",
            Self::WorkloadBinding => {
                "a workload binding for this issuer, subject, and audience already exists"
            }
        };
        WyrdErrorResponse::from(WyrdError::AdminConflict {
            message: message.to_owned(),
            details: serde_json::json!({ "target": self.as_str(), "reason": "duplicate" }),
        })
    }

    /// `409` for a delete blocked by rows that still reference this one.
    fn still_referenced(self) -> WyrdErrorResponse {
        let message = match self {
            Self::TrustedIssuer => {
                "this trusted issuer still has workload bindings; remove them or retry with \
                 cascade"
            }
            Self::WorkloadBinding => "this workload binding is still referenced",
        };
        WyrdErrorResponse::from(WyrdError::AdminConflict {
            message: message.to_owned(),
            details: serde_json::json!({ "target": self.as_str(), "reason": "referenced" }),
        })
    }
}

/// Record the physical constraint that produced a public conflict.
///
/// The operator needs the constraint name to diagnose an unexpected conflict;
/// the caller must not have it. This is the only place it goes.
fn trace_conflict(constraint: &str, target: AdminWriteTarget, reason: &'static str) {
    tracing::warn!(
        constraint = %constraint,
        target = target.as_str(),
        reason,
        "admin write conflicted"
    );
}

/// Map a workload-binding insert error to an admin response.
///
/// The two shared composite-FK constraints (`auth_workload_bindings` →
/// `auth_trusted_issuers`) report the same constraint name whether they fire on
/// a binding insert or on a blocked issuer delete, so the constraint name cannot
/// distinguish them; the call site can. On insert the only reachable FK
/// violation is a reference to a trusted issuer that is not registered in this
/// tenant (the `platform.tenants` FK is unreachable under the RLS `WITH CHECK`),
/// so it maps to a `404` [`WyrdError::AdminNotFound`] rather than a conflict. A
/// unique violation is still a duplicate-binding `409`.
fn map_binding_write_error(error: sqlx::Error, issuer: &IssuerUrl) -> WyrdErrorResponse {
    match SqlError::from(error) {
        SqlError::FkViolation { .. } => WyrdErrorResponse::from(WyrdError::AdminNotFound {
            message: format!(
                "trusted issuer {} is not registered in this tenant; create it first",
                issuer.as_str()
            ),
            details: serde_json::json!({ "issuer": issuer.as_str() }),
        }),
        SqlError::UniqueViolation { constraint } => {
            trace_conflict(&constraint, AdminWriteTarget::WorkloadBinding, "duplicate");
            AdminWriteTarget::WorkloadBinding.duplicate()
        }
        other => sql_unavailable(other),
    }
}

/// Map a client-secret sealing failure to an admin response. A missing
/// `[kms]` or an unavailable key service is a fail-closed `503` (never
/// persist plaintext); a serialize failure is a `500`.
fn seal_error(error: wyrd_auth::pg_resolvers::IssuerSealError) -> WyrdErrorResponse {
    use wyrd_auth::pg_resolvers::IssuerSealError;
    match error {
        IssuerSealError::KmsMissing => WyrdErrorResponse::from(WyrdError::DiscoveryUnavailable {
            message: "a client secret was supplied but no [kms] is configured; \
                      refusing to store a plaintext secret"
                .to_owned(),
            details: serde_json::json!({ "reason": "kms_unconfigured" }),
        }),
        IssuerSealError::Encrypt => WyrdErrorResponse::from(WyrdError::DiscoveryUnavailable {
            message: "the client secret could not be sealed; retry once [kms] is restored"
                .to_owned(),
            details: serde_json::json!({ "reason": "kms_unavailable" }),
        }),
        IssuerSealError::Serialize(_) => internal_error(error),
    }
}

/// `404` for a delete that matched no issuer in the caller's tenant.
fn issuer_not_found(issuer: &str) -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::AdminNotFound {
        message: format!("trusted issuer {issuer} not found in tenant"),
        details: serde_json::json!({ "issuer": issuer }),
    })
}

/// `409` for a trusted issuer whose stored secret cannot be renewed or
/// replaced.
fn issuer_conflict(issuer: &str, message: &str) -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::AdminConflict {
        message: message.to_owned(),
        details: serde_json::json!({ "issuer": issuer }),
    })
}

/// `404` for a delete that matched no binding for `(issuer, subject)` in the
/// caller's tenant.
fn binding_not_found(issuer: &str, subject: &str) -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::AdminNotFound {
        message: format!(
            "workload binding for issuer {issuer} subject {subject} not found in tenant"
        ),
        details: serde_json::json!({ "issuer": issuer, "subject": subject }),
    })
}

/// Map any backing-store failure to a fail-closed `503` and log the cause. Admin
/// paths never surface the raw SQL error to the client.
fn sql_unavailable(error: impl std::fmt::Display) -> WyrdErrorResponse {
    tracing::warn!(error = %error, "admin db unavailable");
    WyrdErrorResponse::from(WyrdError::AuthVerifyUnavailable {
        message: "auth backend unavailable".to_owned(),
        details: serde_json::json!({}),
    })
}

/// Map an unexpected server-side failure (serialization, encryption internals)
/// to a `500`.
fn internal_error(cause: impl Display) -> WyrdErrorResponse {
    WyrdErrorResponse::from(internal_failure("admin request failed", &cause))
}

#[cfg(test)]
mod pg_tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::Json;
    use axum::extract::{Query, State};
    use axum::http::StatusCode;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use wyrd_auth_oidc::{
        ClaimMapping, ClaimPath, ClientAuth, IssuerConfigResolver, TrustedIssuer,
    };
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_runtime::{
        Permission, PermissionCheck, PermissionDenyReason, PermissionSet, PermissionVerdict,
        Principal, PrincipalId, PrincipalKind,
    };
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::IssuerTokenPolicy;
    use wyrd_spec::auth::{IssuerUrl, SecretBearer};
    use wyrd_storage::{LocalSigner, StorageHandle};

    use secrecy::ExposeSecret;
    use wyrd_sql::queries::auth::{trusted_issuer_by_url, upsert_trusted_issuer};

    use super::*;
    use wyrd_auth::pg_resolvers::{PgIssuerResolver, issuer_write_from_trusted};
    use wyrd_server_auth::Caller;
    use wyrd_server_outbox::recording::RecordingScribe;
    use wyrd_spec::request_id::RequestId;

    const SECRET: &str = "super-secret";
    const SEEDED_ISSUER: &str = "https://idp.example.com/realms/wyrd";

    /// Deterministic single-key `[kms]` facade shared by the admin route tests.
    fn kms() -> Arc<wyrd_kms::WyrdKms> {
        crate::state::test_support::seeded_kms(7, &[])
    }

    fn test_state(fixture: &PgFixture) -> PlatformState {
        test_state_with(fixture, kms())
    }

    /// [`test_state`] sealing through `kms` instead of the seeded facade.
    fn test_state_with(fixture: &PgFixture, kms: Arc<wyrd_kms::WyrdKms>) -> PlatformState {
        let postgres = Arc::new(wyrd_server_foundation::ServerPostgres::from_parts(
            fixture.wyrd_postgres().clone(),
            fixture.vala_postgres().clone(),
        ));
        let dir = tempfile::tempdir().expect("admin storage tempdir");
        let storage_root = dir.keep().join("admin-storage");
        std::fs::create_dir_all(&storage_root).expect("storage root creates");
        let signer = LocalSigner::new(storage_root).expect("local signer creates");
        let mut owners = crate::state::test_support::test_owners(
            postgres,
            Arc::new(StorageHandle::new(signer)),
            crate::state::test_support::test_catalog(),
        );
        owners.auth.auth_mut_for_test().kms = Some(kms);
        crate::state::PlatformState::from_owners_for_test(owners)
    }

    fn principal_with(tenant: DataTenantId, perms: PermissionSet) -> Caller {
        Caller {
            data_tenant_id: tenant,
            principal: Principal::new(
                PrincipalId::new(uuid::Uuid::nil()),
                PrincipalKind::User,
                tenant,
                perms,
            ),
            request_id: RequestId::now_v7(),
            // Nondelegated fixture caller: no verified `act` chain exists.
            delegation_chain: Vec::new(),
            executed_by: None,
        }
    }

    fn writer(tenant: DataTenantId) -> Caller {
        principal_with(
            tenant,
            PermissionSet::from_iter([Permission::service_accounts_write()]),
        )
    }

    fn reader(tenant: DataTenantId) -> Caller {
        principal_with(tenant, PermissionSet::new())
    }

    /// Start a wiremock IdP that answers OIDC discovery while its key set is
    /// unavailable, returning the issuer URL. Workload issuer creation reads
    /// only the discovery document, so it must not need the keys.
    async fn discovery_server() -> (MockServer, IssuerUrl) {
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
                "id_token_signing_alg_values_supported": ["RS256", "EdDSA"],
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let issuer_url = IssuerUrl::new(&issuer).expect("loopback http issuer is valid");
        (server, issuer_url)
    }

    fn create_issuer_request(
        issuer: IssuerUrl,
        secret: Option<&str>,
    ) -> CreateTrustedIssuerRequest {
        CreateTrustedIssuerRequest {
            issuer,
            expected_audience: "wyrd-api".to_owned(),
            client_id: "wyrd-client".to_owned(),
            client_auth: ClientAuthKind::SecretPost,
            client_secret: secret.map(|raw| SecretBearer::new(raw.to_owned())),
            claim_mapping: ClaimMappingPayload {
                subject: "sub".to_owned(),
                email: Some("email".to_owned()),
                groups: Some("realm_access.roles".to_owned()),
            },
            group_role_map: HashMap::new(),
            default_roles: Some(vec!["viewer".to_owned()]),
            principal_kind: IssuerTokenPolicy::Workload,
            jwks_ttl_secs: None,
        }
    }

    /// Seed one active unrestricted Service account a binding may target.
    ///
    /// # Panics
    /// Panics when the insert or commit fails.
    async fn seed_service_account(fixture: &PgFixture, tenant: DataTenantId) -> PrincipalId {
        let id = uuid::Uuid::now_v7();
        let mut conn = fixture
            .tenant_conn_for(tenant)
            .await
            .expect("tenant conn opens");
        wyrd_sql::queries::auth::insert_service_account(
            &mut conn,
            id,
            "service",
            None,
            "bound-service",
            None,
            wyrd_spec::auth::Attribution::unresolved(),
        )
        .await
        .expect("service account inserts");
        conn.commit().await.expect("service account commits");
        PrincipalId::new(id)
    }

    /// Seed a no-secret issuer directly so binding tests can FK-reference it
    /// without standing up discovery.
    async fn seed_issuer(fixture: &PgFixture, tenant: DataTenantId) {
        let trusted = TrustedIssuer {
            tenant_id: tenant,
            issuer: IssuerUrl::new(SEEDED_ISSUER).expect("issuer is valid"),
            jwks_uri: format!("{SEEDED_ISSUER}/jwks").parse().expect("jwks uri"),
            expected_audience: "wyrd-api".to_owned(),
            client_id: "wyrd-client".to_owned(),
            client_auth: ClientAuth::PrivateKeyJwt,
            claim_mapping: ClaimMapping {
                subject: ClaimPath::new("sub"),
                email: None,
                groups: None,
            },
            group_role_map: HashMap::new(),
            default_roles: Vec::new(),
            principal_kind: IssuerTokenPolicy::Workload,
            jwks_ttl: Duration::from_hours(1),
        };
        let write = issuer_write_from_trusted(&trusted, None)
            .await
            .expect("issuer encodes");
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        upsert_trusted_issuer(&mut conn, &write)
            .await
            .expect("issuer upsert");
        conn.commit().await.expect("issuer seed commits");
    }

    /// A Human issuer is refused with `HUMAN_CONNECTION_REQUIRED` before
    /// authorization, discovery, or any write: human trust lives only in the
    /// tenant connection API.
    #[tokio::test]
    async fn create_refuses_human_issuer_before_io() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = test_state(&fixture);
        let mut request = create_issuer_request(
            IssuerUrl::new(SEEDED_ISSUER).expect("issuer is valid"),
            None,
        );
        request.principal_kind = IssuerTokenPolicy::Human;

        let error = create_trusted_issuer(
            State(state),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(request),
        )
        .await
        .expect_err("a Human issuer must be refused");

        assert!(matches!(error.0, WyrdError::HumanConnectionRequired { .. }));
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        let row = trusted_issuer_by_url(&mut conn, SEEDED_ISSUER)
            .await
            .expect("query succeeds");
        conn.commit().await.expect("commit");
        assert!(row.is_none(), "a refused Human issuer must not be stored");
    }

    #[tokio::test]
    async fn create_denied_without_service_accounts_write() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = test_state(&fixture);
        // No discovery server: the RBAC gate must short-circuit before any
        // network call or DB write.
        let issuer = IssuerUrl::new(SEEDED_ISSUER).expect("issuer is valid");

        let error = create_trusted_issuer(
            State(state.clone()),
            wyrd_server_http::HttpCaller(reader(tenant)),
            Json(create_issuer_request(issuer, Some(SECRET))),
        )
        .await
        .expect_err("a principal without service_accounts:write must be denied");

        assert!(matches!(error.0, WyrdError::PermissionDeniedRbac { .. }));
        settle_audit(&state).await;
    }

    #[tokio::test]
    async fn create_blocks_private_issuer_in_production() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = test_state(&fixture).with_owners_for_test(|owners| {
            owners.settings.deployment_profile = DeploymentProfile::Production;
        });
        // The SSRF guard must reject a loopback issuer under the Production
        // profile before any network call — no discovery server is stood up.
        let issuer = IssuerUrl::new("http://127.0.0.1:9/").expect("loopback issuer parses");

        let error = create_trusted_issuer(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(create_issuer_request(issuer, Some(SECRET))),
        )
        .await
        .expect_err("Production must block a private/loopback issuer");

        assert!(matches!(
            &error.0,
            WyrdError::MissingRequiredField { message, .. }
                if message.contains("blocked address range")
        ));
        settle_audit(&state).await;
    }

    #[tokio::test]
    async fn create_blocks_metadata_endpoint_in_development() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        // Default (non-production) profile: the private/loopback block does not
        // apply, but the cloud metadata endpoint is blocked in every profile and
        // must be rejected before any network call.
        let state = test_state(&fixture);
        // `https` because `IssuerUrl` allows `http` only for loopback; the guard
        // rejects the metadata address before any connection is attempted.
        let issuer = IssuerUrl::new("https://169.254.169.254/").expect("metadata issuer parses");

        let error = create_trusted_issuer(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(create_issuer_request(issuer, Some(SECRET))),
        )
        .await
        .expect_err("the metadata endpoint must be blocked in every profile");

        assert!(matches!(
            &error.0,
            WyrdError::MissingRequiredField { message, .. }
                if message.contains("blocked address range")
        ));
        settle_audit(&state).await;
    }

    #[tokio::test]
    async fn create_persists_sealed_secret_and_get_redacts() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = test_state(&fixture);
        let (server, issuer) = discovery_server().await;

        let view = create_trusted_issuer(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(create_issuer_request(issuer.clone(), Some(SECRET))),
        )
        .await
        .expect("create succeeds while the key set is unavailable")
        .0;
        assert_eq!(view.issuer, issuer.as_str());
        assert!(view.jwks_uri.ends_with("/jwks"));
        let key_set_requests = server
            .received_requests()
            .await
            .expect("requests are recorded")
            .iter()
            .filter(|request| request.url.path() == "/jwks")
            .count();
        assert_eq!(key_set_requests, 0, "creation never fetches keys");

        // The create response is structurally redacted: no secret field anywhere.
        let body = serde_json::to_value(&view).expect("view serializes");
        assert!(
            !body.to_string().contains(SECRET),
            "create response must not echo the plaintext secret"
        );

        // The stored column holds ciphertext, never the plaintext bytes.
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        let row = trusted_issuer_by_url(&mut conn, issuer.as_str())
            .await
            .expect("query succeeds")
            .expect("issuer row exists");
        conn.commit().await.expect("commit");
        let enc = row.client_secret_enc.expect("secret is stored");
        assert!(!enc.is_empty(), "ciphertext must be present");
        assert_ne!(
            enc,
            SECRET.as_bytes(),
            "plaintext must never land in the column"
        );

        // The `[kms]` facade round-trips: the resolver opens back to the original.
        let resolver = PgIssuerResolver::new(fixture.wyrd_postgres().clone(), Some(kms()));
        let resolved = resolver
            .trusted_issuers(&tenant)
            .await
            .expect("resolve succeeds");
        assert_eq!(resolved.len(), 1);
        match &resolved[0].client_auth {
            ClientAuth::SecretPost(secret) => assert_eq!(secret.expose_secret(), SECRET),
            other => panic!("expected SecretPost, got {other:?}"),
        }

        // LIST returns the redacted view.
        let listed = list_trusted_issuers(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Ok(Query(TrustedIssuerQuery::default())),
        )
        .await
        .expect("list succeeds")
        .0;
        assert_eq!(listed.next, None);
        let listed = listed.issuers;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].issuer, issuer.as_str());
        let listed_body = serde_json::to_value(&listed).expect("views serialize");
        assert!(
            !listed_body.to_string().contains(SECRET),
            "list response must not echo the plaintext secret"
        );
        settle_audit(&state).await;
    }

    /// Renewing a trusted issuer's encryption reseals its unchanged client
    /// secret under a fresh data key: the issuer and its redacted view are
    /// unchanged and the resolver still opens the same secret. A caller
    /// without `service_accounts:write` is refused, another tenant and a
    /// deleted issuer get not-found, and renewal never restores a deletion.
    ///
    /// # Panics
    /// Panics when a renewal outcome, stored envelope, or resolved secret
    /// differs from the above.
    #[tokio::test]
    async fn renewing_issuer_encryption_keeps_the_secret_and_respects_deletion() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (state, scribe) =
            crate::state::test_support::attach_recording_scribe(test_state(&fixture));
        let (_server, issuer) = discovery_server().await;
        let created = create_trusted_issuer(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(create_issuer_request(issuer.clone(), Some(SECRET))),
        )
        .await
        .expect("create succeeds")
        .0;
        let stored = || async {
            let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
            let row = trusted_issuer_by_url(&mut conn, issuer.as_str())
                .await
                .expect("query succeeds");
            conn.commit().await.expect("commit");
            row.and_then(|row| row.client_secret_enc)
        };
        let before = stored().await.expect("secret is stored");
        let query = || {
            Query(IssuerQuery {
                issuer: issuer.as_str().to_owned(),
            })
        };

        let renewed = renew_trusted_issuer_encryption(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            query(),
        )
        .await
        .expect("renewal succeeds")
        .0;
        assert_eq!(
            serde_json::to_value(&renewed).expect("view"),
            serde_json::to_value(&created).expect("view"),
            "the issuer is unchanged and its view redacted"
        );
        assert_ne!(
            stored().await.expect("secret is stored"),
            before,
            "the secret is resealed under a fresh data key"
        );
        let resolved = PgIssuerResolver::new(fixture.wyrd_postgres().clone(), Some(kms()))
            .trusted_issuers(&tenant)
            .await
            .expect("resolve succeeds");
        match &resolved[0].client_auth {
            ClientAuth::SecretPost(secret) => assert_eq!(secret.expose_secret(), SECRET),
            other => panic!("expected SecretPost, got {other:?}"),
        }

        let denied = renew_trusted_issuer_encryption(
            State(state.clone()),
            wyrd_server_http::HttpCaller(reader(tenant)),
            query(),
        )
        .await
        .expect_err("a reader is refused");
        assert_eq!(denied.0.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
        let foreign = fixture
            .seed_additional_tenant("issuer-renewal-foreign")
            .await
            .expect("second tenant seeds");
        let hidden = renew_trusted_issuer_encryption(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(foreign)),
            query(),
        )
        .await
        .expect_err("another tenant cannot see the issuer");
        assert_eq!(hidden.0.code(), "WYRD_AUTH_404_ADMIN_NOT_FOUND");

        delete_trusted_issuer_route(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Query(DeleteIssuerQuery {
                issuer: issuer.as_str().to_owned(),
                cascade: false,
            }),
        )
        .await
        .expect("delete succeeds");
        let gone = renew_trusted_issuer_encryption(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            query(),
        )
        .await
        .expect_err("a deleted issuer has nothing to renew");
        assert_eq!(gone.0.code(), "WYRD_AUTH_404_ADMIN_NOT_FOUND");
        assert_eq!(stored().await, None, "renewal never restores a deletion");
        assert_eq!(
            decision_rows(&state, &scribe, "admin.trusted_issuer.renew_encryption").await,
            vec![("allowed".to_owned(), 3), ("denied".to_owned(), 1)]
        );
    }

    /// A trusted issuer's renewal through a remote key service fails closed on
    /// an outage with the stored envelope unchanged, and a renewal racing the
    /// issuer's deletion loses with a conflict: the deletion stands and no row
    /// is restored.
    ///
    /// # Panics
    /// Panics when the outage writes, the race does not conflict, or the
    /// deleted issuer reappears.
    #[tokio::test]
    async fn issuer_renewal_survives_outage_and_loses_to_deletion() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let transit =
            wyrd_dev_fixtures::kms::TransitFixture::start_delayed(Duration::from_millis(300)).await;
        let state = test_state_with(
            &fixture,
            Arc::new(
                wyrd_kms::WyrdKms::new(&transit.config("issuer", &[]), false)
                    .expect("transit facade"),
            ),
        );
        let (_server, issuer) = discovery_server().await;
        let _created = create_trusted_issuer(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(create_issuer_request(issuer.clone(), Some(SECRET))),
        )
        .await
        .expect("create succeeds");
        let stored = || async {
            let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
            let row = trusted_issuer_by_url(&mut conn, issuer.as_str())
                .await
                .expect("query succeeds");
            conn.commit().await.expect("commit");
            row.and_then(|row| row.client_secret_enc)
        };
        let before = stored().await.expect("secret is stored");
        let query = || {
            Query(IssuerQuery {
                issuer: issuer.as_str().to_owned(),
            })
        };

        transit.set_available(false);
        let outage = renew_trusted_issuer_encryption(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            query(),
        )
        .await
        .expect_err("a key outage refuses");
        transit.set_available(true);
        assert_eq!(outage.0.code(), "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
        assert_eq!(
            stored().await,
            Some(before),
            "a refused renewal writes nothing"
        );

        let encrypts = transit.requests("encrypt").await;
        let renewal = renew_trusted_issuer_encryption(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            query(),
        );
        let delete = async {
            while transit.requests("encrypt").await <= encrypts {
                tokio::task::yield_now().await;
            }
            delete_trusted_issuer_route(
                State(state.clone()),
                wyrd_server_http::HttpCaller(writer(tenant)),
                Query(DeleteIssuerQuery {
                    issuer: issuer.as_str().to_owned(),
                    cascade: false,
                }),
            )
            .await
        };
        let (lost, deleted) = tokio::join!(renewal, delete);
        assert_eq!(deleted.expect("delete succeeds"), StatusCode::NO_CONTENT);
        assert_eq!(
            lost.expect_err("the renewal loses to the deletion")
                .0
                .code(),
            "WYRD_AUTH_409_ADMIN_CONFLICT"
        );
        assert_eq!(stored().await, None, "the deletion stands");
        settle_audit(&state).await;
    }

    /// Replacing a bound trusted issuer's client secret stores the supplied
    /// secret in place: the issuer view and its workload binding are
    /// unchanged and the resolver opens the new secret, even when the old
    /// envelope can no longer be opened. An empty secret, a reader, a key
    /// outage, and an issuer without a client secret change nothing, and a
    /// replacement racing the issuer's deletion loses with a conflict and
    /// restores nothing. Every authorized replacement stages one allowance.
    ///
    /// # Panics
    /// Panics when a replacement outcome, stored envelope, binding, resolved
    /// secret, or recorded decision differs from the above.
    #[tokio::test]
    async fn replacing_issuer_secret_keeps_its_bindings_and_loses_to_deletion() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let transit =
            wyrd_dev_fixtures::kms::TransitFixture::start_delayed(Duration::from_millis(300)).await;
        let keys = Arc::new(
            wyrd_kms::WyrdKms::new(&transit.config("issuer", &[]), false).expect("transit facade"),
        );
        let (state, scribe) = crate::state::test_support::attach_recording_scribe(test_state_with(
            &fixture,
            Arc::clone(&keys),
        ));
        let (_server, issuer) = discovery_server().await;
        let created = create_trusted_issuer(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(create_issuer_request(issuer.clone(), Some(SECRET))),
        )
        .await
        .expect("create succeeds")
        .0;
        let subject = "system:serviceaccount:default/bound";
        let account = seed_service_account(&fixture, tenant).await;
        let _binding = create_workload_binding(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(CreateWorkloadBindingRequest {
                issuer: issuer.clone(),
                subject: subject.to_owned(),
                audience: None,
                principal_id: account,
                workload_uid: None,
            }),
        )
        .await
        .expect("binding create succeeds");
        let stored = || async {
            let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
            let row = trusted_issuer_by_url(&mut conn, issuer.as_str())
                .await
                .expect("query succeeds");
            conn.commit().await.expect("commit");
            row.and_then(|row| row.client_secret_enc)
        };
        let resolved_secret = || async {
            let resolved =
                PgIssuerResolver::new(fixture.wyrd_postgres().clone(), Some(Arc::clone(&keys)))
                    .trusted_issuers(&tenant)
                    .await
                    .expect("resolve succeeds");
            match &resolved[0].client_auth {
                ClientAuth::SecretPost(secret) => secret.expose_secret().to_owned(),
                other => panic!("expected SecretPost, got {other:?}"),
            }
        };
        let bound_subjects = || async {
            list_workload_bindings(
                State(state.clone()),
                wyrd_server_http::HttpCaller(writer(tenant)),
                Query(BindingFilter {
                    issuer: Some(issuer.as_str().to_owned()),
                    subject: None,
                }),
            )
            .await
            .expect("binding list succeeds")
            .0
            .into_iter()
            .map(|binding| binding.subject)
            .collect::<Vec<_>>()
        };
        let query = || {
            Query(IssuerQuery {
                issuer: issuer.as_str().to_owned(),
            })
        };
        let replacement = |secret: &str| {
            Json(ReplaceTrustedIssuerSecretRequest {
                client_secret: SecretBearer::new(secret.to_owned()),
            })
        };
        let before = stored().await.expect("secret is stored");

        let replaced = replace_trusted_issuer_secret(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            query(),
            replacement("replacement-secret"),
        )
        .await
        .expect("replacement succeeds")
        .0;
        assert_eq!(
            serde_json::to_value(&replaced).expect("view"),
            serde_json::to_value(&created).expect("view"),
            "the issuer keeps its identity and its view stays redacted"
        );
        assert_ne!(stored().await.expect("secret is stored"), before);
        assert_eq!(resolved_secret().await, "replacement-secret");
        assert_eq!(bound_subjects().await, vec![subject.to_owned()]);

        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        sqlx::query(
            "UPDATE wyrd.auth_trusted_issuers SET client_secret_enc = '\\x00'::bytea \
             WHERE issuer_url = $1",
        )
        .bind(issuer.as_str())
        .execute(&mut **conn.transaction())
        .await
        .expect("envelope corrupts");
        conn.commit().await.expect("corruption commits");
        let _replaced = replace_trusted_issuer_secret(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            query(),
            replacement("after-corruption"),
        )
        .await
        .expect("replacement never opens the old envelope");
        assert_eq!(resolved_secret().await, "after-corruption");
        let current = stored().await;

        let empty = replace_trusted_issuer_secret(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            query(),
            replacement(""),
        )
        .await
        .expect_err("an empty secret is refused");
        assert_eq!(empty.0.code(), "WYRD_VALIDATION_400_MISSING_REQUIRED_FIELD");
        let denied = replace_trusted_issuer_secret(
            State(state.clone()),
            wyrd_server_http::HttpCaller(reader(tenant)),
            query(),
            replacement("unauthorized"),
        )
        .await
        .expect_err("a reader is refused");
        assert_eq!(denied.0.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
        transit.set_available(false);
        let outage = replace_trusted_issuer_secret(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            query(),
            replacement("during-outage"),
        )
        .await
        .expect_err("a key outage refuses");
        transit.set_available(true);
        assert_eq!(outage.0.code(), "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
        assert_eq!(
            stored().await,
            current,
            "a refused replacement writes nothing"
        );
        seed_issuer(&fixture, tenant).await;
        let keyless = replace_trusted_issuer_secret(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Query(IssuerQuery {
                issuer: SEEDED_ISSUER.to_owned(),
            }),
            replacement("no-secret-method"),
        )
        .await
        .expect_err("an issuer without a client secret has nothing to replace");
        assert_eq!(keyless.0.code(), "WYRD_AUTH_409_ADMIN_CONFLICT");

        let encrypts = transit.requests("encrypt").await;
        let racing = replace_trusted_issuer_secret(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            query(),
            replacement("loses-the-race"),
        );
        let delete = async {
            while transit.requests("encrypt").await <= encrypts {
                tokio::task::yield_now().await;
            }
            delete_trusted_issuer_route(
                State(state.clone()),
                wyrd_server_http::HttpCaller(writer(tenant)),
                Query(DeleteIssuerQuery {
                    issuer: issuer.as_str().to_owned(),
                    cascade: true,
                }),
            )
            .await
        };
        let (lost, deleted) = tokio::join!(racing, delete);
        assert_eq!(deleted.expect("delete succeeds"), StatusCode::NO_CONTENT);
        assert_safe_conflict(&lost.expect_err("the replacement loses to the deletion"));
        assert_eq!(stored().await, None, "the deletion stands");
        let gone = replace_trusted_issuer_secret(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            query(),
            replacement("after-deletion"),
        )
        .await
        .expect_err("a deleted issuer has nothing to replace");
        assert_eq!(gone.0.code(), "WYRD_AUTH_404_ADMIN_NOT_FOUND");
        assert_eq!(
            decision_rows(&state, &scribe, "admin.trusted_issuer.replace_secret").await,
            vec![("allowed".to_owned(), 7), ("denied".to_owned(), 1)]
        );
    }

    /// Every physical identifier an administrative conflict must never
    /// disclose.
    ///
    /// PostgreSQL derives constraint names from table names, so the two table
    /// names cover `*_pkey` and the composite `*_fkey` alike. A response that
    /// carried one would both hand an authenticated tenant the schema and make
    /// a physical rename a change to the public contract.
    const PHYSICAL_NAMES: [&str; 3] = [
        "auth_trusted_issuers",
        "auth_workload_bindings",
        "constraint",
    ];

    /// Assert a conflict keeps its stable code and leaks no physical name.
    ///
    /// # Panics
    ///
    /// Panics when the error is not an [`WyrdError::AdminConflict`], when it
    /// does not carry `WYRD_AUTH_409_ADMIN_CONFLICT`, or when its rendered
    /// message or details contain a physical identifier.
    fn assert_safe_conflict(error: &WyrdErrorResponse) {
        let WyrdError::AdminConflict { message, details } = &error.0 else {
            panic!("expected a 409 admin conflict, got {:?}", error.0);
        };
        assert_eq!(
            error.0.code(),
            "WYRD_AUTH_409_ADMIN_CONFLICT",
            "a conflict keeps its stable code"
        );
        let rendered = format!("{message} {details}").to_lowercase();
        for name in PHYSICAL_NAMES {
            assert!(
                !rendered.contains(name),
                "a public conflict disclosed the physical name {name}: {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn duplicate_create_conflicts() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (state, scribe) =
            crate::state::test_support::attach_recording_scribe(test_state(&fixture));
        let (_server, issuer) = discovery_server().await;

        let _ = create_trusted_issuer(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(create_issuer_request(issuer.clone(), Some(SECRET))),
        )
        .await
        .expect("first create succeeds");

        let error = create_trusted_issuer(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(create_issuer_request(issuer, Some(SECRET))),
        )
        .await
        .expect_err("a duplicate issuer must conflict");

        assert_safe_conflict(&error);
        assert_eq!(
            decision_rows(&state, &scribe, "admin.trusted_issuer.create").await,
            vec![("allowed".to_owned(), 2)],
            "each permitted create records its decision, whatever the write did"
        );
        settle_audit(&state).await;
    }

    #[tokio::test]
    async fn list_is_empty_and_delete_missing_issuer_is_not_found() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (state, scribe) =
            crate::state::test_support::attach_recording_scribe(test_state(&fixture));

        // An empty tenant lists no issuers — absence is an empty Vec, not a 404.
        let listed = list_trusted_issuers(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Ok(Query(TrustedIssuerQuery::default())),
        )
        .await
        .expect("list succeeds on an empty tenant")
        .0;
        assert!(listed.issuers.is_empty());

        let delete_err = delete_trusted_issuer_route(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Query(DeleteIssuerQuery {
                issuer: SEEDED_ISSUER.to_owned(),
                cascade: false,
            }),
        )
        .await
        .expect_err("missing issuer delete is not found");
        assert!(matches!(delete_err.0, WyrdError::AdminNotFound { .. }));
        assert_eq!(
            decision_rows(&state, &scribe, "admin.trusted_issuer.delete").await,
            vec![("allowed".to_owned(), 1)],
            "a delete that removed nothing still records the decision it evaluated"
        );
        settle_audit(&state).await;
    }

    /// Deleting a trusted issuer that a live workload binding references
    /// conflicts without leaking internals, and the cascade delete removes the
    /// binding and then the issuer.
    ///
    /// # Panics
    /// Panics when seeding or the binding create fails, the plain delete does
    /// not return a safe conflict, or the cascade delete does not return
    /// `204 No Content`.
    #[tokio::test]
    async fn delete_issuer_with_live_binding_conflicts_then_cascades() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = test_state(&fixture);
        seed_issuer(&fixture, tenant).await;
        let issuer = IssuerUrl::new(SEEDED_ISSUER).expect("issuer is valid");
        let account = seed_service_account(&fixture, tenant).await;

        let _ = create_workload_binding(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(CreateWorkloadBindingRequest {
                issuer: issuer.clone(),
                subject: "system:serviceaccount:default/sa".to_owned(),
                audience: None,
                principal_id: account,
                workload_uid: None,
            }),
        )
        .await
        .expect("binding create succeeds");

        // A live binding makes the issuer delete fail closed (FK RESTRICT -> 409).
        let conflict = delete_trusted_issuer_route(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Query(DeleteIssuerQuery {
                issuer: SEEDED_ISSUER.to_owned(),
                cascade: false,
            }),
        )
        .await
        .expect_err("delete blocked by a live binding must conflict");
        assert_safe_conflict(&conflict);

        // --cascade removes the binding first, then the issuer.
        let status = delete_trusted_issuer_route(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Query(DeleteIssuerQuery {
                issuer: SEEDED_ISSUER.to_owned(),
                cascade: true,
            }),
        )
        .await
        .expect("cascade delete succeeds");
        assert_eq!(status, StatusCode::NO_CONTENT);
        settle_audit(&state).await;
    }

    /// A workload binding round-trips through create, duplicate conflict,
    /// issuer-filtered list, and delete, while a binding to an unknown
    /// principal and a second delete are both not found.
    ///
    /// # Panics
    /// Panics when seeding fails or any create, conflict, list, or delete step
    /// returns a result other than the one the round trip pins.
    #[tokio::test]
    async fn workload_binding_crud_round_trip() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = test_state(&fixture);
        seed_issuer(&fixture, tenant).await;
        let issuer = IssuerUrl::new(SEEDED_ISSUER).expect("issuer is valid");
        let subject = "system:serviceaccount:default/sa";
        let account = seed_service_account(&fixture, tenant).await;

        let make_request = || CreateWorkloadBindingRequest {
            issuer: issuer.clone(),
            subject: subject.to_owned(),
            audience: Some("wyrd-workload".to_owned()),
            principal_id: account,
            workload_uid: None,
        };

        // A binding to anything but an active Service account is not found.
        let stray = create_workload_binding(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(CreateWorkloadBindingRequest {
                principal_id: PrincipalId::new(uuid::Uuid::now_v7()),
                ..make_request()
            }),
        )
        .await
        .expect_err("a binding to an unknown principal must be not-found");
        assert!(matches!(stray.0, WyrdError::AdminNotFound { .. }));

        let created = create_workload_binding(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(make_request()),
        )
        .await
        .expect("binding create succeeds")
        .0;
        assert_eq!(created.subject, subject);
        assert_eq!(created.principal_id, account);
        assert_eq!(created.workload_uid, None);

        // Duplicate (issuer, subject) conflicts.
        let conflict = create_workload_binding(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(make_request()),
        )
        .await
        .expect_err("duplicate binding must conflict");
        assert_safe_conflict(&conflict);

        // LIST with the issuer filter resolves the binding.
        let listed = list_workload_bindings(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Query(BindingFilter {
                issuer: Some(SEEDED_ISSUER.to_owned()),
                subject: None,
            }),
        )
        .await
        .expect("binding list succeeds")
        .0;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].subject, subject);

        // DELETE removes it; a second delete is not found.
        let status = delete_workload_binding_route(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Query(BindingQuery {
                issuer: SEEDED_ISSUER.to_owned(),
                subject: subject.to_owned(),
            }),
        )
        .await
        .expect("binding delete succeeds");
        assert_eq!(status, StatusCode::NO_CONTENT);

        let missing = delete_workload_binding_route(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Query(BindingQuery {
                issuer: SEEDED_ISSUER.to_owned(),
                subject: subject.to_owned(),
            }),
        )
        .await
        .expect_err("deleting an absent binding is not found");
        assert!(matches!(missing.0, WyrdError::AdminNotFound { .. }));
        settle_audit(&state).await;
    }

    /// Creating a binding whose issuer was never seeded is not found (the FK
    /// has no target), and the permitted create still records its allowed
    /// decision.
    ///
    /// # Panics
    /// Panics when seeding fails, the create does not fail with
    /// `AdminNotFound`, or the create decision is not audited exactly once as
    /// allowed.
    #[tokio::test]
    async fn create_binding_for_unknown_issuer_is_not_found() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (state, scribe) =
            crate::state::test_support::attach_recording_scribe(test_state(&fixture));
        // Deliberately do NOT seed the issuer: the binding's composite FK to
        // auth_trusted_issuers has no target row.
        let issuer = IssuerUrl::new(SEEDED_ISSUER).expect("issuer is valid");
        let account = seed_service_account(&fixture, tenant).await;

        let error = create_workload_binding(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(CreateWorkloadBindingRequest {
                issuer,
                subject: "system:serviceaccount:default/sa".to_owned(),
                audience: None,
                principal_id: account,
                workload_uid: None,
            }),
        )
        .await
        .expect_err("binding create against a missing issuer must be not-found");
        // The FK violation is a missing referenced issuer (404), not a conflict.
        assert!(matches!(error.0, WyrdError::AdminNotFound { .. }));
        assert_eq!(
            decision_rows(&state, &scribe, "admin.workload_binding.create").await,
            vec![("allowed".to_owned(), 1)],
            "the permitted create records its decision though the binding never landed"
        );
        settle_audit(&state).await;
    }

    /// Seed issuer `url` authenticating with `client_auth`; a stand-in
    /// envelope seals a secret, because listing never opens one.
    async fn seed_listed_issuer(fixture: &PgFixture, url: &str, client_auth: ClientAuth) {
        let envelope = (!matches!(client_auth, ClientAuth::PrivateKeyJwt)).then(|| vec![7_u8; 64]);
        let trusted = TrustedIssuer {
            tenant_id: fixture.data_tenant_id(),
            issuer: IssuerUrl::new(url).expect("issuer is valid"),
            jwks_uri: format!("{url}/jwks").parse().expect("jwks uri"),
            expected_audience: "wyrd-api".to_owned(),
            client_id: "wyrd-client".to_owned(),
            client_auth,
            claim_mapping: ClaimMapping {
                subject: ClaimPath::new("sub"),
                email: None,
                groups: None,
            },
            group_role_map: HashMap::new(),
            default_roles: Vec::new(),
            principal_kind: IssuerTokenPolicy::Workload,
            jwks_ttl: Duration::from_hours(1),
        };
        let write = wyrd_auth::pg_resolvers::issuer_write_with_envelope(&trusted, envelope)
            .expect("issuer encodes");
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        upsert_trusted_issuer(&mut conn, &write)
            .await
            .expect("issuer upsert");
        conn.commit().await.expect("issuer seed commits");
    }

    /// List issuers with `query`, with the issuer reads it ran.
    async fn issuer_page(
        state: &PlatformState,
        tenant: DataTenantId,
        query: TrustedIssuerQuery,
    ) -> (Result<TrustedIssuerPage, WyrdError>, usize) {
        let (result, log) =
            crate::state::test_support::StatementLog::capture(list_trusted_issuers(
                State(state.clone()),
                wyrd_server_http::HttpCaller(writer(tenant)),
                Ok(Query(query)),
            ))
            .await;
        let reads = log.naming(&["wyrd.auth_trusted_issuers"]).len();
        (
            result.map(|Json(page)| page).map_err(|error| error.0),
            reads,
        )
    }

    /// Without a limit the list returns every issuer of the tenant; with one,
    /// each page is one redacted issuer read whether one or 60 issuers exist,
    /// `secret_only` keeps only secret-authenticated issuers, continuation
    /// reaches every issuer once in URL order, and an out-of-range page size
    /// is refused before any read.
    #[tokio::test]
    async fn issuer_pages_are_one_redacted_read_at_any_size() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = test_state(&fixture);
        let secret_only = |after: Option<String>| TrustedIssuerQuery {
            limit: Some(20),
            after,
            secret_only: Some(true),
        };

        seed_listed_issuer(
            &fixture,
            "https://idp-00.example.com",
            ClientAuth::SecretPost(SECRET.into()),
        )
        .await;
        let (small, reads) = issuer_page(&state, tenant, secret_only(None)).await;
        let small = small.expect("small page");
        assert_eq!(reads, 1, "one issuer read");
        assert_eq!(small.issuers.len(), 1);
        assert_eq!(small.next, None);

        let mut secret = vec!["https://idp-00.example.com".to_owned()];
        for index in 1..60 {
            let url = format!("https://idp-{index:02}.example.com");
            if index % 3 == 0 {
                seed_listed_issuer(&fixture, &url, ClientAuth::PrivateKeyJwt).await;
            } else {
                seed_listed_issuer(&fixture, &url, ClientAuth::SecretBasic(SECRET.into())).await;
                secret.push(url);
            }
        }

        let mut seen = Vec::new();
        let mut after = None;
        loop {
            let (page, reads) = issuer_page(&state, tenant, secret_only(after)).await;
            let page = page.expect("secret page");
            assert_eq!(reads, 1, "one issuer read per page");
            assert!(page.issuers.len() <= 20);
            let body = serde_json::to_string(&page).expect("page serializes");
            assert!(!body.contains(SECRET), "no secret leaves the list");
            seen.extend(page.issuers.into_iter().map(|view| view.issuer));
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        assert_eq!(seen, secret, "every secret issuer once, in URL order");

        let (every, reads) = issuer_page(&state, tenant, TrustedIssuerQuery::default()).await;
        let every = every.expect("complete list");
        assert_eq!(reads, 1);
        assert_eq!(every.issuers.len(), 60, "no limit lists every issuer");
        assert_eq!(every.next, None);

        for limit in [0, 201] {
            let query = TrustedIssuerQuery {
                limit: Some(limit),
                ..TrustedIssuerQuery::default()
            };
            let (refused, reads) = issuer_page(&state, tenant, query).await;
            assert!(matches!(refused, Err(WyrdError::Validation { .. })));
            assert_eq!(reads, 0, "refused before any read");
        }
        settle_audit(&state).await;
    }

    /// Checker that denies every permission, standing in for a configured
    /// `PermissionCheck` that disagrees with the principal's effective set.
    #[derive(Debug)]
    struct DenyAllCheck;

    impl PermissionCheck for DenyAllCheck {
        /// Deny `permission` for `principal` regardless of its grants.
        fn check(&self, principal: &Principal, permission: &Permission) -> PermissionVerdict {
            PermissionVerdict::Deny {
                reason: PermissionDenyReason::Rbac {
                    required: Box::new(permission.clone()),
                    principal: principal.id,
                },
            }
        }
    }

    /// Waits until every decision `state` staged has committed or been counted
    /// lost.
    ///
    /// Decisions are staged before their effect, so a commit can still be opening
    /// its connection when the test's last request returns. A test settles before
    /// its fixture drops the database: a commit stranded mid-login holds up every
    /// `DROP DATABASE` in the cluster until Postgres times the login out.
    ///
    /// # Panics
    ///
    /// Panics when the outbox does not settle within thirty seconds.
    async fn settle_audit(state: &PlatformState) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        assert_eq!(
            state.bifrost.scribe_outbox().settle(deadline).await,
            0,
            "audit settles"
        );
    }

    /// Return the recorded `(outcome, count)` decision rows for `operation`,
    /// ordered by outcome.
    ///
    /// Settles `state`'s audit outbox first, so every decision it staged has
    /// reached `scribe`.
    ///
    /// # Panics
    ///
    /// Panics when the outbox does not settle.
    async fn decision_rows(
        state: &PlatformState,
        scribe: &RecordingScribe,
        operation: &str,
    ) -> Vec<(String, i64)> {
        settle_audit(state).await;
        let mut counts = std::collections::BTreeMap::<String, i64>::new();
        for decision in scribe.audit_decisions() {
            if decision.operation == operation {
                *counts.entry(decision.outcome).or_default() += 1;
            }
        }
        counts.into_iter().collect()
    }

    /// Authentication alone grants nothing: an issuer created without
    /// `default_roles` stores no role, exactly as an explicit empty list does.
    ///
    /// The request is decoded from JSON so the omission is the wire's, not a
    /// Rust default.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot start or any assertion fails.
    #[tokio::test]
    async fn omitted_default_roles_grant_nothing_like_an_explicit_empty_list() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = test_state(&fixture);
        let mut created = Vec::new();
        // Each IdP outlives the loop so the second never reuses the first's
        // port, and with it the first issuer's URL.
        let mut idps = Vec::new();
        for roles in [None, Some(serde_json::json!([]))] {
            let (idp, issuer) = discovery_server().await;
            idps.push(idp);
            let mut body =
                serde_json::to_value(create_issuer_request(issuer, Some(SECRET))).expect("encodes");
            match roles {
                Some(roles) => body["default_roles"] = roles,
                None => {
                    body.as_object_mut()
                        .expect("request is an object")
                        .remove("default_roles");
                }
            }
            let request = serde_json::from_value(body).expect("decodes");
            let Json(view) = create_trusted_issuer(
                State(state.clone()),
                wyrd_server_http::HttpCaller(writer(tenant)),
                Json(request),
            )
            .await
            .expect("issuer creates");
            created.push(view.default_roles);
        }

        assert_eq!(created, [Vec::<String>::new(), Vec::new()]);
    }

    /// A binding create that cannot open its tenant connection still stages
    /// its allowance.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot start, the create does not fail, or the
    /// allowance is not staged exactly once.
    #[tokio::test]
    async fn a_binding_create_without_a_connection_stages_its_allowance() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (state, scribe) =
            crate::state::test_support::attach_recording_scribe(test_state(&fixture));
        let unreachable = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(2))
            .connect_lazy_with(
                sqlx::postgres::PgConnectOptions::new()
                    .host("127.0.0.1")
                    .port(1),
            );
        let state = state.with_owners_for_test(|owners| {
            owners.postgres = Arc::new(wyrd_server_foundation::ServerPostgres::from_parts(
                wyrd_sql::WyrdPostgres::from_pools(unreachable, None),
                fixture.vala_postgres().clone(),
            ));
            owners.auth = owners
                .auth
                .rebound_for_test(&owners.postgres, owners.bifrost.scribe_outbox());
        });

        let _ = create_workload_binding(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(CreateWorkloadBindingRequest {
                issuer: IssuerUrl::new(SEEDED_ISSUER).expect("issuer is valid"),
                subject: "system:serviceaccount:default/sa".to_owned(),
                audience: None,
                principal_id: PrincipalId::new(uuid::Uuid::now_v7()),
                workload_uid: None,
            }),
        )
        .await
        .expect_err("a create without a tenant connection is refused");
        assert_eq!(
            decision_rows(&state, &scribe, "admin.workload_binding.create").await,
            vec![("allowed".to_owned(), 1)],
            "the allowance is staged before the connection is acquired"
        );
    }

    /// A revocation that finds no principal commits its one allowed decision.
    ///
    /// Principal revocation shares this module's `service_accounts:write` gate.
    /// The caller was permitted to ask, so the miss commits exactly that one
    /// allowed decision with no effect, and the caller still sees a `404`.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot start or any assertion fails.
    #[tokio::test]
    async fn a_revocation_that_finds_nothing_records_one_allowance() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (state, scribe) =
            crate::state::test_support::attach_recording_scribe(test_state(&fixture));

        let error = crate::auth::revoke::revoke_principal(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Ok(axum::extract::Path((
                serde::de::IgnoredAny,
                PrincipalId::new(uuid::Uuid::new_v4()),
            ))),
            Json(wyrd_spec::auth::RevokePrincipalRequest {
                principal_kind: wyrd_spec::auth::PrincipalKindTag::Service,
                reason: "key rotation".to_owned(),
            }),
        )
        .await
        .expect_err("revoking an absent principal is not found");
        assert!(matches!(error.0, WyrdError::PrincipalNotFound { .. }));
        assert_eq!(
            decision_rows(&state, &scribe, "auth.principal.revoke").await,
            vec![("allowed".to_owned(), 1)],
            "a revocation that changed nothing commits exactly its allowed decision"
        );
        settle_audit(&state).await;
    }

    /// A discovery failure refuses the create but keeps its allowance.
    ///
    /// The permission is decided before discovery, the one outbound call on
    /// any admin path, so the allowed decision is staged before that call can
    /// fail the request. The audit log then shows the permitted attempt, and
    /// no issuer exists.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot start or any assertion fails.
    #[tokio::test]
    async fn a_failed_discovery_keeps_its_allowance_and_creates_no_issuer() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (state, scribe) =
            crate::state::test_support::attach_recording_scribe(test_state(&fixture));
        // No discovery document is mounted, so discovery fails after the verdict.
        let server = MockServer::start().await;
        let issuer = IssuerUrl::new(server.uri()).expect("loopback http issuer is valid");

        let error = create_trusted_issuer(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(create_issuer_request(issuer.clone(), Some(SECRET))),
        )
        .await
        .expect_err("discovery failure refuses the create");
        assert!(matches!(error.0, WyrdError::DiscoveryUnavailable { .. }));

        assert_eq!(
            decision_rows(&state, &scribe, "admin.trusted_issuer.create").await,
            vec![("allowed".to_owned(), 1)],
            "the allowance is staged before discovery"
        );
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        let row = trusted_issuer_by_url(&mut conn, issuer.as_str())
            .await
            .expect("query succeeds");
        conn.commit().await.expect("commit");
        assert!(row.is_none(), "a failed discovery creates no issuer");
        settle_audit(&state).await;
    }

    /// The configured checker's denial governs the response, the effect, and the
    /// single audit row even when the principal holds `service_accounts:write`.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot start or any assertion fails.
    #[tokio::test]
    async fn configured_checker_denial_governs_workload_binding_create() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (state, scribe) = crate::state::test_support::attach_recording_scribe(
            test_state(&fixture).with_owners_for_test(|owners| {
                owners.auth.auth_mut_for_test().permission_check = Arc::new(DenyAllCheck);
            }),
        );
        seed_issuer(&fixture, tenant).await;

        let error = create_workload_binding(
            State(state.clone()),
            wyrd_server_http::HttpCaller(writer(tenant)),
            Json(CreateWorkloadBindingRequest {
                issuer: IssuerUrl::new(SEEDED_ISSUER).expect("issuer is valid"),
                subject: "system:serviceaccount:default/sa".to_owned(),
                audience: None,
                principal_id: PrincipalId::new(uuid::Uuid::now_v7()),
                workload_uid: None,
            }),
        )
        .await
        .expect_err("the configured checker denies the write");
        assert!(matches!(
            &error.0,
            WyrdError::PermissionDeniedRbac { message, .. }
                if message == "service_accounts:write permission required to manage workload bindings"
        ));

        assert_eq!(
            decision_rows(&state, &scribe, "admin.workload_binding.create").await,
            vec![("denied".to_owned(), 1)]
        );
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        let bindings = workload_bindings_for_tenant(&mut conn, None, None)
            .await
            .expect("binding list reads");
        conn.commit().await.expect("commit");
        assert!(bindings.is_empty(), "a denied write creates no binding");
        settle_audit(&state).await;
    }
}
