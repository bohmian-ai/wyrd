//! Platform-scope human identity routes.
//!
//! Configuring the deployment's one OIDC connection, registering the humans who
//! may sign in through it, and the login pair itself. Like the rest of the
//! platform plane these sit outside the `/v1` nest, and the two login routes are
//! anonymous by necessity: someone signing in has no session yet.
//!
//! Federated login is additive. Nothing here can take the global credential
//! away, so removing the connection or losing the provider leaves the
//! deployment administrable.

use axum::Extension;
use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value as JsonValue;
use std::sync::Arc;
use uuid::Uuid;
use wyrd_auth::passwords::{hash_password, new_password};
use wyrd_auth::pg_resolvers::{
    IssuerSealError, client_auth_label, renew_platform_client_secret, seal_platform_client_secret,
};
use wyrd_auth::platform_authz::{
    PLATFORM_ADMINS_RESOURCE, PLATFORM_CONNECTION_RESOURCE, PlatformAuthorization,
    PlatformAuthzError, platform_principal_resource,
};
use wyrd_auth::platform_login::{PlatformLogin, PlatformLoginError};
use wyrd_auth_oidc::ClientAuth;
use wyrd_runtime::Permission;
use wyrd_server_outbox::ScribeOutbox;
use wyrd_spec::auth::{
    ConfigurePlatformOidcRequest, IssuerUrl, LoginInitResponse, PlatformCallbackRequest,
    PlatformClientAuth, PlatformLoginRequest, PlatformOidcConnectionView,
    PlatformPrincipalListResponse, PlatformPrincipalQuery, PlatformPrincipalStatusFilter,
    PlatformPrincipalSummary, PrincipalId, PrincipalKindTag, RegisterPlatformAdminRequest,
    RegisterPlatformAdminResponse, SetPlatformPasswordRequest, SetPlatformPrincipalStatusRequest,
    TokenResponse,
};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::request_id::RequestId;
use wyrd_sql::queries::platform::console::set_platform_password_tx;
use wyrd_sql::queries::platform::identity::{
    delete_platform_oidc_connection, insert_platform_identity_tx, platform_oidc_connection,
    swap_platform_sealed_secret_tx, upsert_platform_oidc_connection,
};
use wyrd_sql::queries::platform::principals::{
    PlatformPrincipalFilter, StatusChange, insert_platform_principal_tx, list_platform_principals,
    set_platform_principal_status,
};
use wyrd_sql::{OperatorPool, SqlError, TenantConn};

use crate::platform::social::admit_sign_in;
use wyrd_server_auth::PlatformCaller;
use wyrd_server_http::RequestSource;
use wyrd_sql::queries::platform::principal_grants::set_platform_grant_tx;

use crate::state::PlatformState;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_server_http::{DirectoryLimit, directory_search};
use wyrd_server_http::{WyrdErrorResponse, internal_failure, path_rejection, query_rejection};

/// Claim mapping the platform connection uses.
///
/// Fixed rather than configurable: the platform plane matches a pre-registered
/// administrator on their email and pins the standard `sub`. There is no
/// group-to-role mapping here at all, because a platform principal's authority
/// comes from its grant and must never be assertable by a provider.
fn platform_claim_mapping() -> JsonValue {
    // Claim paths are stored as dotted strings, the shape the login resolver
    // decodes this row with. An array here parses as nothing at all.
    serde_json::json!({
        "subject": "sub",
        "email": "email",
        "groups": null,
    })
}

/// Build the authenticated platform identity routes.
pub fn platform_identity_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(
            read_connection,
            configure_connection,
            remove_connection
        ))
        .routes(routes!(renew_connection_encryption))
        .routes(routes!(register_admin, list_platform_admins))
        .routes(routes!(set_admin_status))
        .routes(routes!(set_admin_password))
        .with_state(state)
}

/// Build the anonymous platform login routes.
///
/// Separate from the authenticated router because a human signing in has no
/// platform session yet — requiring one would make federated login impossible
/// for exactly the people it exists for.
pub fn platform_login_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(begin_login))
        .routes(routes!(complete_login))
        .with_state(state)
}

/// Resolve the platform boundary, or report the plane unconfigured.
///
/// # Errors
/// Returns an internal error when no operator connection is configured.
pub(super) fn operator(state: &PlatformState) -> Result<OperatorPool, WyrdErrorResponse> {
    state.postgres.operator_pool().ok_or_else(|| {
        WyrdErrorResponse::from(WyrdError::Internal {
            message: "platform control plane is not configured".to_owned(),
            details: serde_json::json!({ "plane": "platform" }),
        })
    })
}

/// Authorize one platform identity operation and hand back its open decision.
///
/// The decision is already staged on the process audit outbox when this
/// returns, so the caller performs its mutation on the returned transaction
/// and commits once through [`commit_decision`]. A read-only caller commits it
/// immediately: there is no effect to perform.
///
/// The authorization handle owns the pool the transaction borrows from, so it
/// is returned alongside and must outlive the connection. `resource` is the
/// exact object the decision is about, recorded verbatim in the audit row.
///
/// # Errors
/// Returns a permission error when the grant does not cover `required`, and an
/// internal error when the transaction cannot be opened — in which case
/// nothing is performed.
pub(super) async fn authorize<'a>(
    authz: &'a PlatformAuthorization,
    caller: &PlatformCaller,
    required: &Permission,
    resource: &str,
) -> Result<TenantConn<'a>, WyrdErrorResponse> {
    authz
        .authorize(
            &caller.context,
            required,
            caller.request_id.as_str(),
            resource,
        )
        .await
        .map_err(|error| platform_authz_error(&error, required))
}

/// Decide one platform identity operation without opening its transaction.
///
/// For a write that waits on a remote service, such as the key service, before
/// it stores anything: the decision is staged on the process audit outbox, and
/// the owner opens its own short transaction after the wait.
///
/// # Errors
/// Returns a permission error when the grant does not cover `required`.
pub(super) fn decide(
    authz: &PlatformAuthorization,
    caller: &PlatformCaller,
    required: &Permission,
    resource: &str,
) -> Result<(), WyrdErrorResponse> {
    authz
        .decide(
            &caller.context,
            required,
            caller.request_id.as_str(),
            resource,
        )
        .map_err(|error| platform_authz_error(&error, required))
}

/// Commit whatever the caller wrote on an authorized transaction.
///
/// # Errors
/// Returns an internal error when the commit fails, in which case the effect
/// is not durable; the decision was staged separately and is still recorded.
pub(super) async fn commit_decision(decision: TenantConn<'_>) -> Result<(), WyrdErrorResponse> {
    decision.commit().await.map_err(|error| {
        WyrdErrorResponse::from(internal_failure(
            "platform authorization could not be committed",
            &error,
        ))
    })
}

/// Authorize a read and release its transaction immediately.
///
/// A read has no effect to commit, so holding the transaction open across it
/// would buy nothing. The decision is staged on `audit`, the
/// process audit outbox.
///
/// # Errors
/// Returns a permission error when the grant does not cover `required`, and an
/// internal error when the transaction cannot be opened or committed.
pub(super) async fn authorize_read(
    pool: &OperatorPool,
    audit: &Arc<ScribeOutbox>,
    caller: &PlatformCaller,
    required: &Permission,
    resource: &str,
) -> Result<(), WyrdErrorResponse> {
    let authz = PlatformAuthorization::new(pool.clone(), Arc::clone(audit) as _);
    let decision = authorize(&authz, caller, required, resource).await?;
    commit_decision(decision).await
}

/// Install or replace the deployment's platform OIDC connection.
///
/// Before anything is stored, the issuer is discovered in full, provider
/// metadata and its advertised key set, through the process-owned platform
/// login's relying party; the discovered `jwks_uri` is persisted and the fresh
/// provider replaces this process's cached one.
///
/// # Errors
/// Returns a `400` when the issuer URL is malformed, resolves to a blocked
/// address, or the client secret cannot be sealed;
/// `503 WYRD_AUTH_503_DISCOVERY_UNAVAILABLE` when the issuer cannot be
/// reached, its discovery document or key set is unavailable or undecodable,
/// or the document names another issuer; and a stable Wyrd error when the
/// caller is unauthorized or the write fails.
#[utoipa::path(
    put,
    path = "/platform/oidc/connection",
    request_body = ConfigurePlatformOidcRequest,
    responses(
        (status = 200, description = "Connection installed; the JWKS endpoint comes from discovery",
         body = PlatformOidcConnectionView),
        (status = 400, description = "Issuer URL malformed or resolving to a blocked address, or a \
          client secret that cannot be sealed (WYRD_SPEC_400_VALIDATION, \
          WYRD_VALIDATION_400_MISSING_REQUIRED_FIELD)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Platform identity administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "The issuer could not be reached, or its discovery document \
          or key set is unavailable, undecodable, or names another issuer \
          (WYRD_AUTH_503_DISCOVERY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
async fn configure_connection(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    Json(request): Json<ConfigurePlatformOidcRequest>,
) -> Result<Json<PlatformOidcConnectionView>, WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let pool = operator(&state)?;
    // The handle must outlive the transaction it lends out.
    let authz =
        PlatformAuthorization::new(pool.clone(), Arc::clone(state.bifrost.scribe_outbox()) as _);
    let required = Permission::platform_identity_write();
    // Discovery and sealing wait on remote services, so the decision is made
    // first and the operation's transaction opens only after both.
    authz
        .decide(
            &caller.context,
            &required,
            caller.request_id.as_str(),
            PLATFORM_CONNECTION_RESOURCE,
        )
        .map_err(|error| platform_authz_error(&error, &required))?;

    let client_auth = match request.client_auth {
        PlatformClientAuth::SecretBasic { secret } => {
            ClientAuth::SecretBasic(secret.into_secret_string())
        }
        PlatformClientAuth::SecretPost { secret } => {
            ClientAuth::SecretPost(secret.into_secret_string())
        }
        PlatformClientAuth::Public => ClientAuth::Public,
    };
    // Discovery (metadata, then the advertised key set) is the only network
    // traffic on this path, and it is screened against the deployment's
    // blocked address ranges and pinned against DNS rebinding by the same
    // transport the tenant login path uses. Taking a
    // caller-supplied JWKS URL instead would make this route an SSRF primitive:
    // the anonymous login route drives outbound fetches to whatever is stored.
    // The parser's message names the URL library, so the caller is told which
    // field to correct and nothing about what parsed it.
    let issuer = IssuerUrl::new(request.issuer_url).map_err(|error| {
        tracing::warn!(cause = %error, "platform issuer URL rejected");
        WyrdErrorResponse::from(WyrdError::Validation {
            message: "issuer is not a valid issuer URL".to_owned(),
            details: serde_json::json!({ "field": "issuer_url" }),
        })
    })?;
    // Full discovery through the process-owned relying party: the provider
    // and its key set must load as login will load them, and the fresh entry
    // replaces any cached one before the new row commits, so this process's
    // next begin and callback use it.
    let provider = login_service(&state)?
        .relying_party()
        .discover(&issuer)
        .await
        .map_err(|error| crate::admin::routes::discovery_error(&issuer, error))?;
    let jwks_uri = provider.jwks_uri().url().clone();

    let sealed = seal_platform_client_secret(
        issuer.as_str(),
        &request.client_id,
        &client_auth,
        state.auth.kms.as_deref(),
    )
    .await
    .map_err(|error| {
        // A secret-bearing connection with no `[kms]` fails closed rather
        // than being stored in the clear. The sealing failure names the key
        // service, so it stays server-side.
        tracing::error!(cause = %error, "platform client secret could not be sealed");
        WyrdErrorResponse::from(match error {
            IssuerSealError::KmsMissing => WyrdError::Validation {
                message: "platform client secret could not be sealed: no [kms] is configured"
                    .to_owned(),
                details: serde_json::json!({ "reason": "kms_unconfigured" }),
            },
            IssuerSealError::Encrypt | IssuerSealError::Serialize(_) => {
                WyrdError::ServiceUnavailable {
                    message: "platform client secret could not be sealed".to_owned(),
                    details: serde_json::json!({ "reason": "kms_unavailable" }),
                }
            }
        })
    })?;
    let mut decision = authz
        .begin()
        .await
        .map_err(|error| platform_authz_error(&error, &required))?;

    // The parsed issuer, not the request text, is what gets stored: login
    // reparses the stored row into an `IssuerUrl` and pins the identity by that
    // normalized string, so persisting `https://idp.example/` verbatim while
    // searching for `https://idp.example` would make first login impossible.
    upsert_platform_oidc_connection(
        &mut decision,
        issuer.as_str(),
        jwks_uri.as_str(),
        &request.client_id,
        client_auth_label(&client_auth),
        &platform_claim_mapping(),
        request.jwks_ttl_secs,
        sealed.as_deref(),
    )
    .await
    .map_err(store_error)?;
    commit_decision(decision).await?;

    Ok(Json(PlatformOidcConnectionView {
        issuer_url: issuer.as_str().to_owned(),
        jwks_uri: jwks_uri.to_string(),
        client_id: request.client_id,
        client_auth: client_auth_label(&client_auth).to_owned(),
        jwks_ttl_secs: request.jwks_ttl_secs,
    }))
}

/// Read the configured connection, with its secret omitted.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized, no connection
/// is configured, or the read fails.
#[utoipa::path(
    get,
    path = "/platform/oidc/connection",
    responses(
        (status = 200, description = "The configured connection, never its provider secret",
         body = PlatformOidcConnectionView),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Platform identity administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No connection configured (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
async fn read_connection(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
) -> Result<Json<PlatformOidcConnectionView>, WyrdErrorResponse> {
    let pool = operator(&state)?;
    authorize_read(
        &pool,
        state.bifrost.scribe_outbox(),
        &caller,
        &Permission::platform_identity_read(),
        PLATFORM_CONNECTION_RESOURCE,
    )
    .await?;

    let row = platform_oidc_connection(&pool)
        .await
        .map_err(store_error)?
        .ok_or_else(|| {
            WyrdErrorResponse::from(WyrdError::NotFound {
                message: "no platform OIDC connection is configured".to_owned(),
                details: serde_json::json!({}),
            })
        })?;

    // The sealed secret is read from the row and deliberately not projected.
    Ok(Json(PlatformOidcConnectionView {
        issuer_url: row.issuer_url,
        jwks_uri: row.jwks_uri,
        client_id: row.client_id,
        client_auth: row.client_auth,
        jwks_ttl_secs: row.jwks_ttl_secs,
    }))
}

/// Reseal the platform connection's unchanged client secret under a fresh
/// data key.
///
/// The secret the provider accepts is unchanged, so sign-in keeps working
/// with no reconfiguration. The envelope is read and renewed before the
/// operation's transaction opens, and swapped only if the row still holds the
/// bytes that were read: a renewal never restores a removed connection or
/// overwrites a reconfigured one.
///
/// # Errors
/// Returns a `404` when no connection is configured, a `409` when it holds no
/// client secret or changed during the renewal, a `503` when the key service
/// is unavailable, and a stable Wyrd error when the caller is a browser session
/// or is unauthorized, or the write fails.
#[utoipa::path(
    post,
    path = "/platform/oidc/connection/renew-encryption",
    responses(
        (status = 200, description = "Secret resealed; the connection is unchanged",
         body = PlatformOidcConnectionView),
        (status = 401, description = "No valid platform credential \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "The grant does not cover platform identity writes \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No platform OIDC connection is configured \
          (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The connection holds no client secret, or was removed or \
          reconfigured during the renewal (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The key service is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem),
    ),
    tag = "Platform"
)]
#[tracing::instrument(
    level = "info",
    skip(state, caller),
    fields(operation = "platform.oidc_connection.renew_encryption")
)]
async fn renew_connection_encryption(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
) -> Result<Json<PlatformOidcConnectionView>, WyrdErrorResponse> {
    caller.require_headless()?;
    let pool = operator(&state)?;
    // The handle must outlive the transaction it lends out.
    let authz =
        PlatformAuthorization::new(pool.clone(), Arc::clone(state.bifrost.scribe_outbox()) as _);
    let required = Permission::platform_identity_write();
    // Renewal waits on the key service, so the decision is made first and the
    // operation's transaction opens only after it.
    authz
        .decide(
            &caller.context,
            &required,
            caller.request_id.as_str(),
            PLATFORM_CONNECTION_RESOURCE,
        )
        .map_err(|error| platform_authz_error(&error, &required))?;

    let row = platform_oidc_connection(&pool)
        .await
        .map_err(store_error)?
        .ok_or_else(|| {
            WyrdErrorResponse::from(WyrdError::NotFound {
                message: "no platform OIDC connection is configured".to_owned(),
                details: serde_json::json!({}),
            })
        })?;
    let conflict = |message: &str| {
        WyrdErrorResponse::from(WyrdError::Conflict {
            message: message.to_owned(),
            details: serde_json::json!({}),
        })
    };
    let observed = row
        .client_secret_enc
        .as_deref()
        .ok_or_else(|| conflict("the platform connection holds no client secret"))?;
    let renewed = renew_platform_client_secret(&row, observed, state.auth.kms.as_deref())
        .await
        .map_err(|error| {
            tracing::error!(cause = %error, "platform client secret could not be renewed");
            WyrdErrorResponse::from(WyrdError::ServiceUnavailable {
                message: "platform client secret protection is unavailable".to_owned(),
                details: serde_json::json!({ "reason": "kms_unavailable" }),
            })
        })?;

    let mut decision = authz
        .begin()
        .await
        .map_err(|error| platform_authz_error(&error, &required))?;
    let swapped = swap_platform_sealed_secret_tx(&mut decision, observed, &renewed)
        .await
        .map_err(store_error)?;
    commit_decision(decision).await?;
    if !swapped {
        return Err(conflict(
            "the platform connection changed during the encryption renewal",
        ));
    }
    Ok(Json(PlatformOidcConnectionView {
        issuer_url: row.issuer_url,
        jwks_uri: row.jwks_uri,
        client_id: row.client_id,
        client_auth: row.client_auth,
        jwks_ttl_secs: row.jwks_ttl_secs,
    }))
}

/// Remove the platform OIDC connection.
///
/// Platform principals and their grants are untouched. Federated login stops
/// working; the global credential does not, which is the whole reason removal
/// is safe to expose.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized or the delete
/// fails.
#[utoipa::path(
    delete,
    path = "/platform/oidc/connection",
    responses(
        (status = 204, description = "Connection removed; the global credential still administers"),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Platform identity administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No connection configured (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
async fn remove_connection(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
) -> Result<StatusCode, WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let pool = operator(&state)?;
    // The handle must outlive the transaction it lends out.
    let authz =
        PlatformAuthorization::new(pool.clone(), Arc::clone(state.bifrost.scribe_outbox()) as _);
    let mut decision = authorize(
        &authz,
        &caller,
        &Permission::platform_identity_write(),
        PLATFORM_CONNECTION_RESOURCE,
    )
    .await?;

    let removed = delete_platform_oidc_connection(&mut decision)
        .await
        .map_err(store_error)?;
    // Permission was evaluated and allowed either way. "There was nothing to
    // remove" is a stable answer to an authorized request, not a failure, so
    // the decision stays durable rather than being rolled back with it.
    commit_decision(decision).await?;
    if removed {
        Ok(axum::http::StatusCode::NO_CONTENT)
    } else {
        Err(WyrdErrorResponse::from(WyrdError::NotFound {
            message: "no platform OIDC connection is configured".to_owned(),
            details: serde_json::json!({}),
        }))
    }
}

/// Pre-register a human platform administrator.
///
/// The human signs in through the platform OIDC connection, matched by
/// `match_claim` and pinned to their subject on first login, or with the
/// platform-user `password`. Only a caller who already holds platform
/// authority reaches here, which is what stops a login from manufacturing
/// platform authority.
///
/// The principal, its sign-in method and the ordinary administrator grant
/// commit together, so a refusal or failure leaves nothing behind and the name
/// free. The password is checked and derived before any permission is
/// evaluated.
///
/// # Errors
/// Returns a stable Wyrd error when the caller lacks fresh proof or is
/// unauthorized, the password fails policy, no connection is configured for a
/// matching claim, the name or claim is already registered, or a write fails.
#[utoipa::path(
    post,
    path = "/platform/admins",
    request_body = RegisterPlatformAdminRequest,
    responses(
        (status = 200, description = "Administrator registered, awaiting first login",
         body = RegisterPlatformAdminResponse),
        (status = 400, description = "The password fails policy, or a matching claim is given \
          while no platform OIDC connection is configured (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Platform identity administration or fresh proof required \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_AUTH_403_RECENT_LOGIN_REQUIRED)", body = WyrdProblem),
        (status = 409, description = "Name or matching claim already registered \
          (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
async fn register_admin(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    Json(request): Json<RegisterPlatformAdminRequest>,
) -> Result<Json<RegisterPlatformAdminResponse>, WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let verifier = match request.password {
        Some(password) => {
            let password = new_password(&password.into_secret_string(), "password")?;
            Some(hash_password(password).await?)
        }
        None => None,
    };
    let pool = operator(&state)?;

    // The allowance, the principal, and its identity commit together. Splitting
    // them would let a failed identity write orphan a platform principal that
    // can never sign in and — because the name is unique — permanently consume
    // the name an operator would retry with.
    //
    // The handle must outlive the transaction it lends out.
    let authz =
        PlatformAuthorization::new(pool.clone(), Arc::clone(state.bifrost.scribe_outbox()) as _);
    // The id is minted before the decision so the record names the principal
    // this request creates. Nothing has adopted an existing row here — unlike
    // tenant provisioning — so the minted id is the one that is written.
    let principal_id = Uuid::now_v7();
    let mut decision = authorize(
        &authz,
        &caller,
        &Permission::platform_identity_write(),
        &platform_principal_resource(principal_id),
    )
    .await?;

    // A matching claim registers against the connection, so registering one
    // with no connection would create a principal that could never sign in
    // that way. That refusal is a stable outcome of an evaluated permission,
    // so the decision commits alone before it; a failed read commits nothing.
    // Without a claim the principal signs in with a platform-user password
    // and needs no connection.
    let connection = match &request.match_claim {
        Some(claim) => {
            let Some(connection) = platform_oidc_connection(&pool).await.map_err(store_error)?
            else {
                commit_decision(decision).await?;
                return Err(WyrdErrorResponse::from(WyrdError::Validation {
                    message: "configure the platform OIDC connection before registering an \
                              administrator by matching claim"
                        .to_owned(),
                    details: serde_json::json!({}),
                }));
            };
            Some((connection, claim))
        }
        None => None,
    };

    insert_platform_principal_tx(
        &mut decision,
        principal_id,
        PrincipalKindTag::User,
        &request.name,
    )
    .await
    .map_err(taken_or_store)?;
    if let Some((connection, claim)) = connection {
        insert_platform_identity_tx(&mut decision, principal_id, &connection.issuer_url, claim)
            .await
            .map_err(taken_or_store)?;
    }
    if let Some(verifier) = verifier {
        set_platform_password_tx(&mut decision, principal_id, &verifier)
            .await
            .map_err(store_error)?;
    }

    // Authority comes with registration, in the same transaction. A registered
    // human with no grant can complete federated login and then call nothing:
    // an absent grant denies every platform operation, so splitting this out
    // would ship an administrator who is not one.
    let grant = serde_json::to_value(platform_administrator_grant().iter().collect::<Vec<_>>())
        .expect("permission set serializes to JSON");
    set_platform_grant_tx(&mut decision, principal_id, &grant)
        .await
        .map_err(store_error)?;

    commit_decision(decision).await?;

    Ok(Json(RegisterPlatformAdminResponse {
        principal_id: PrincipalId::new(principal_id),
    }))
}

/// List platform principals newest first, including the ones no longer
/// permitted to act: every principal, or one page when `limit` is given, and
/// deleted ones only unless `include_deleted=false`.
///
/// A suspended administrator is shown rather than hidden: an operator auditing
/// who can administer the deployment needs to see that a revoked one really is
/// revoked. Nothing secret appears — a principal has no credential material to
/// leak, and its pinned subject is not one.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized or the read
/// fails.
#[utoipa::path(
    get,
    path = "/platform/admins",
    params(PlatformPrincipalQuery),
    responses(
        (status = 200, description = "Platform principals, or one page of them, including suspended ones",
         body = PlatformPrincipalListResponse),
        (status = 400, description = "The query is malformed or its limit is outside 1-200 \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Platform identity administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(
    name = "platform.admin.list",
    level = "info",
    skip(state, caller, query)
)]
async fn list_platform_admins(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    query: Result<Query<PlatformPrincipalQuery>, QueryRejection>,
) -> Result<Json<PlatformPrincipalListResponse>, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    let limit = DirectoryLimit::new(query.limit)?;
    let search = directory_search(query.q.as_deref())?;
    let pool = operator(&state)?;
    authorize_read(
        &pool,
        state.bifrost.scribe_outbox(),
        &caller,
        &Permission::platform_identity_read(),
        PLATFORM_ADMINS_RESOURCE,
    )
    .await?;

    let mut rows = list_platform_principals(
        &pool,
        query.after.map(|id| id.as_uuid()),
        limit.fetch(),
        PlatformPrincipalFilter {
            include_deleted: query.include_deleted.unwrap_or(true),
            search,
            status: query.status.map(PlatformPrincipalStatusFilter::as_str),
        },
    )
    .await
    .map_err(store_error)?;
    let next = limit.page(&mut rows, |row| PrincipalId::new(row.id));
    Ok(Json(PlatformPrincipalListResponse {
        next,
        principals: rows
            .into_iter()
            .map(|row| PlatformPrincipalSummary {
                principal_id: PrincipalId::new(row.id),
                principal_kind: row.principal_kind,
                name: row.name,
                status: row.status,
                match_claim: row.match_claim,
                subject: row.subject,
                has_password: row.has_password,
            })
            .collect(),
    }))
}

/// Suspend or restore a platform principal.
///
/// This is what makes the active-status check every platform request already
/// performs a live guard: without it nothing in the deployment could stop a
/// platform principal from acting, and a federated administrator whose identity
/// was pinned in error would be unremovable without direct database access.
///
/// Suspending the last active principal is refused. A deployment with no
/// principal that can authenticate cannot be recovered through any served
/// surface, and locking an operator out of their own control plane is not an
/// outcome a single request should be able to reach.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized, the status is
/// not a lifecycle value, the principal is unknown, the change would leave no
/// active principal, or the write fails.
#[utoipa::path(
    put,
    path = "/platform/admins/{principal_id}/status",
    params(("principal_id" = Uuid, Path, description = "Platform principal to change")),
    request_body = SetPlatformPrincipalStatusRequest,
    responses(
        (status = 204, description = "Status changed"),
        (status = 400, description = "A path identifier is not a valid UUID, or status is \
          neither active nor suspended (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Platform identity administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "Platform principal not found (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "Would leave the deployment with no active principal \
          (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
async fn set_admin_status(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    principal_id: Result<Path<Uuid>, PathRejection>,
    Json(request): Json<SetPlatformPrincipalStatusRequest>,
) -> Result<StatusCode, WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let Path(principal_id) = principal_id.map_err(|rejection| path_rejection(&rejection))?;
    // A malformed status is refused before any permission is evaluated, so the
    // request never opens a decision it would then have to discard.
    if !matches!(request.status.as_str(), "active" | "suspended") {
        return Err(WyrdErrorResponse::from(WyrdError::Validation {
            message: "status must be active or suspended".to_owned(),
            details: serde_json::json!({ "status": request.status }),
        }));
    }

    let pool = operator(&state)?;
    // The handle must outlive the transaction it lends out.
    let authz =
        PlatformAuthorization::new(pool.clone(), Arc::clone(state.bifrost.scribe_outbox()) as _);
    let mut decision = authorize(
        &authz,
        &caller,
        &Permission::platform_identity_write(),
        &platform_principal_resource(principal_id),
    )
    .await?;

    // The guard and the write are one serialized operator transaction, so two
    // administrators suspending each other at once cannot both be told a
    // survivor remains.
    let grant = serde_json::to_value(platform_administrator_grant().iter().collect::<Vec<_>>())
        .expect("permission set serializes to JSON");
    let change =
        set_platform_principal_status(&mut decision, principal_id, &request.status, &grant)
            .await
            .map_err(store_error)?;
    // Each outcome here is a stable administrative answer reached after the
    // permission was evaluated and allowed, so the decision commits in every
    // one of them. Only a store failure above rolls back, taking its attempted
    // effect with it.
    commit_decision(decision).await?;
    match change {
        StatusChange::Changed | StatusChange::Unchanged => Ok(axum::http::StatusCode::NO_CONTENT),
        StatusChange::NotFound => Err(WyrdErrorResponse::from(WyrdError::NotFound {
            message: "platform principal not found".to_owned(),
            details: serde_json::json!({}),
        })),
        StatusChange::WouldStrandDeployment => Err(WyrdErrorResponse::from(WyrdError::Conflict {
            message:
                "suspending this administrator would leave the deployment with no way                           in"
                    .to_owned(),
            details: serde_json::json!({ "principal_id": principal_id.to_string() }),
        })),
    }
}

/// Set or replace platform `user` `principal_id`'s platform-user password.
///
/// The password is checked against the local-password policy and derived
/// before any permission is evaluated, so a refused password opens no
/// decision. Replacing it advances the password revision, which ends every
/// platform browser session the previous password created at its next
/// request on any replica.
///
/// # Errors
/// Returns a stable Wyrd error when the password fails policy, the caller is
/// unauthorized or lacks fresh proof, the principal is not a platform
/// `user`, or a write fails.
#[utoipa::path(
    put,
    path = "/platform/admins/{principal_id}/password",
    params(("principal_id" = Uuid, Path, description = "Platform user to change")),
    request_body = SetPlatformPasswordRequest,
    responses(
        (status = 204, description = "Password set; sessions from an earlier password end"),
        (status = 400, description = "A path identifier is not a valid UUID, or the password \
          fails policy (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Platform identity administration or fresh proof required \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_AUTH_403_RECENT_LOGIN_REQUIRED)", body = WyrdProblem),
        (status = 404, description = "Platform user not found (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
async fn set_admin_password(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    principal_id: Result<Path<Uuid>, PathRejection>,
    Json(request): Json<SetPlatformPasswordRequest>,
) -> Result<StatusCode, WyrdErrorResponse> {
    let Path(principal_id) = principal_id.map_err(|rejection| path_rejection(&rejection))?;
    caller.require_recent_proof()?;
    let password = new_password(&request.password.into_secret_string(), "password")?;
    let verifier = hash_password(password).await?;

    let pool = operator(&state)?;
    // The handle must outlive the transaction it lends out.
    let authz =
        PlatformAuthorization::new(pool.clone(), Arc::clone(state.bifrost.scribe_outbox()) as _);
    let mut decision = authorize(
        &authz,
        &caller,
        &Permission::platform_identity_write(),
        &platform_principal_resource(principal_id),
    )
    .await?;
    let revision = set_platform_password_tx(&mut decision, principal_id, &verifier)
        .await
        .map_err(store_error)?;
    commit_decision(decision).await?;
    match revision {
        Some(_) => Ok(StatusCode::NO_CONTENT),
        None => Err(WyrdErrorResponse::from(WyrdError::NotFound {
            message: "platform user not found".to_owned(),
            details: serde_json::json!({}),
        })),
    }
}

/// The process-owned platform login service, built once at boot.
///
/// # Errors
/// Returns an internal error when the platform plane or the signing key is not
/// configured, so no platform login owner was built.
pub(super) fn login_service(state: &PlatformState) -> Result<&PlatformLogin, WyrdErrorResponse> {
    state.auth.platform_login.as_ref().ok_or_else(|| {
        WyrdErrorResponse::from(WyrdError::Internal {
            message: "platform federated login is not configured".to_owned(),
            details: serde_json::json!({ "plane": "platform" }),
        })
    })
}

/// Begin a platform federated login.
///
/// The start is first counted in its source's sign-in window, so a refused
/// start records no login state.
///
/// # Errors
/// Returns a stable Wyrd error when the source's sign-in window is exhausted
/// or the start cannot be admitted, federated login is not configured, the
/// provider cannot be reached, or the login state cannot be persisted.
#[utoipa::path(
    post,
    path = "/auth/platform/login",
    request_body = PlatformLoginRequest,
    responses(
        (status = 200, description = "Provider authorization URL and opaque state",
         body = LoginInitResponse),
        (status = 404, description = "Federated login is not configured (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 429, description = "Too many sign-in starts from this source \
          (WYRD_AUTH_429_SIGN_IN_ATTEMPTS)", body = WyrdProblem,
          headers(("Retry-After" = u64, description = "Seconds until the window ends"))),
        (status = 503, description = "Identity provider unavailable, or the start cannot be \
          admitted (WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    // No session exists yet at this operation, so it clears the document-wide
    // requirement instead of inheriting it.
    security(()),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, request))]
async fn begin_login(
    State(state): State<PlatformState>,
    RequestSource(source): RequestSource,
    Json(request): Json<PlatformLoginRequest>,
) -> Result<Json<LoginInitResponse>, WyrdErrorResponse> {
    admit_sign_in(&state, source).await?;
    login_service(&state)?
        .begin(request.redirect_uri)
        .await
        .map(Json)
        .map_err(login_error)
}

/// Complete a platform federated login and return a platform session.
///
/// # Errors
/// Returns a stable Wyrd error when the state is missing or replayed, the
/// provider cannot be reached, or the identity is not accepted.
#[utoipa::path(
    post,
    path = "/auth/platform/callback",
    request_body = PlatformCallbackRequest,
    responses(
        (status = 200, description = "Platform session for the resolved administrator",
         body = TokenResponse),
        (status = 401, description = "Identity not accepted, indistinguishably for every cause \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 503, description = "Identity provider unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    // No session exists yet at this operation, so it clears the document-wide
    // requirement instead of inheriting it.
    security(()),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, request))]
async fn complete_login(
    State(state): State<PlatformState>,
    request_id: Option<Extension<RequestId>>,
    Json(request): Json<PlatformCallbackRequest>,
) -> Result<Json<TokenResponse>, WyrdErrorResponse> {
    let fallback_request_id: String;
    let req_id = if let Some(axum::Extension(id)) = request_id.as_ref() {
        id.as_str()
    } else {
        fallback_request_id = uuid::Uuid::new_v4().to_string();
        &fallback_request_id
    };
    let token = login_service(&state)?
        .complete(
            SecretString::from(request.code),
            &request.state,
            request.iss.as_deref(),
            req_id,
        )
        .await
        .map_err(login_error)?;

    Ok(Json(crate::platform::routes::platform_session_response(
        token.expose_secret(),
    )))
}

/// Project a platform authorization failure onto the public catalog.
pub(super) fn platform_authz_error(
    error: &PlatformAuthzError,
    required: &Permission,
) -> WyrdErrorResponse {
    match error {
        PlatformAuthzError::Denied { .. } => {
            WyrdErrorResponse::from(WyrdError::PermissionDeniedRbac {
                message: "not authorized to perform this platform operation".to_owned(),
                details: serde_json::json!({ "permission": required.to_string() }),
            })
        }
        PlatformAuthzError::Transaction(error) => {
            WyrdErrorResponse::from(internal_failure("platform authorization failed", &error))
        }
    }
}

/// Project a login failure onto the public catalog.
///
/// Every identity rejection collapses to one unauthenticated error, so a caller
/// learns whether it got in and never whether a subject is registered.
pub(super) fn login_error(error: PlatformLoginError) -> WyrdErrorResponse {
    match error {
        PlatformLoginError::NotConfigured => WyrdErrorResponse::from(WyrdError::NotFound {
            message: "platform federated login is not configured".to_owned(),
            details: serde_json::json!({}),
        }),
        PlatformLoginError::NotAccepted | PlatformLoginError::InvalidState => {
            WyrdErrorResponse::from(WyrdError::Unauthenticated {
                message: "federated identity was not accepted".to_owned(),
                details: serde_json::json!({ "plane": "platform" }),
            })
        }
        PlatformLoginError::EndpointRefused(error) => WyrdErrorResponse::from(*error),
        PlatformLoginError::ProviderUnavailable(_) | PlatformLoginError::ConnectionUnusable => {
            WyrdErrorResponse::from(WyrdError::AuthVerifyUnavailable {
                message: "identity provider unavailable".to_owned(),
                details: serde_json::json!({ "retry_after_seconds": 1 }),
            })
        }
        PlatformLoginError::Store(error) => {
            WyrdErrorResponse::from(internal_failure("platform login failed", &error))
        }
        PlatformLoginError::Session(reason) => WyrdErrorResponse::from(internal_failure(
            "platform session could not be issued",
            &reason,
        )),
    }
}

/// Distinguish an already-registered name or claim from a store failure.
fn taken_or_store(error: SqlError) -> WyrdErrorResponse {
    match error {
        SqlError::UniqueViolation { .. } => WyrdErrorResponse::from(WyrdError::Conflict {
            message: "that name or matching claim is already registered".to_owned(),
            details: serde_json::json!({}),
        }),
        other => store_error(other),
    }
}

/// Project a platform store failure onto the public catalog.
fn store_error(error: SqlError) -> WyrdErrorResponse {
    WyrdErrorResponse::from(internal_failure("platform identity store failed", &error))
}

/// The permissions granted to a registered human platform administrator.
///
/// It leaves out tenant administrator recovery and platform credential
/// administration, which [`platform_root_grant`] keeps for the deployment
/// root, so no ordinary administrator can recover a tenant or mint a
/// credential that could.
#[must_use]
pub fn platform_administrator_grant() -> wyrd_runtime::permission::PermissionSet {
    let mut grant = wyrd_runtime::permission::PermissionSet::new();
    grant.insert(wyrd_runtime::Permission::tenant_create());
    grant.insert(wyrd_runtime::Permission::tenant_read());
    grant.insert(wyrd_runtime::Permission::tenant_suspend());
    grant.insert(wyrd_runtime::Permission::platform_identity_read());
    grant.insert(wyrd_runtime::Permission::platform_identity_write());
    grant.insert(wyrd_runtime::Permission::platform_credential_read());
    grant.insert(wyrd_runtime::Permission::platform_telemetry_read());
    grant
}

/// The permissions granted to the deployment's administrative root: the
/// ordinary administrator grant plus the emergency powers used only headless.
#[must_use]
pub fn platform_root_grant() -> wyrd_runtime::permission::PermissionSet {
    let mut grant = platform_administrator_grant();
    grant.insert(wyrd_runtime::Permission::tenant_recover_admin());
    grant.insert(wyrd_runtime::Permission::platform_credential_write());
    grant
}

/// Postgres-backed proofs for the bounded platform administrator directory.
#[cfg(test)]
mod pg_tests {
    use axum::Json;
    use axum::extract::{Query, State};
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_runtime::Permission;
    use wyrd_spec::auth::{
        PlatformPrincipalListResponse, PlatformPrincipalQuery, PlatformPrincipalStatusFilter,
        PrincipalId,
    };
    use wyrd_spec::error::WyrdError;

    use super::list_platform_admins;
    use crate::state::PlatformState;
    use crate::state::test_support::{StatementLog, fixture_state, platform_caller};

    /// Insert `count` platform users, every third one deleted.
    ///
    /// # Panics
    /// Panics when the insert fails.
    async fn seed(fixture: &PgFixture, count: i32) {
        let superuser = fixture.superuser_pool().expect("superuser pool");
        sqlx::query(
            "INSERT INTO platform.principals (id, principal_kind, name, status)
             SELECT gen_random_uuid(), 'user', format('admin-%s', gen_random_uuid()),
                    CASE WHEN g % 3 = 0 THEN 'deleted' ELSE 'active' END
               FROM generate_series(1, $1) AS g",
        )
        .bind(count)
        .execute(&superuser)
        .await
        .expect("principals seed");
    }

    /// One administrator request and the statements naming
    /// `platform.principals`.
    async fn page(
        state: &PlatformState,
        permissions: &[Permission],
        query: PlatformPrincipalQuery,
    ) -> (Result<PlatformPrincipalListResponse, WyrdError>, usize) {
        let (result, log) = StatementLog::capture(list_platform_admins(
            State(state.clone()),
            wyrd_server_http::HttpPlatformCaller(platform_caller(permissions.iter().cloned())),
            Ok(Query(query)),
        ))
        .await;
        let reads = log.naming(&["platform.principals"]).len();
        (
            result.map(|Json(page)| page).map_err(|error| error.0),
            reads,
        )
    }

    /// An administrator page is one principal read whether it shows one
    /// administrator or fifty; a live-only page never shows a deleted
    /// principal; continuation reaches every live administrator once; no
    /// page size still answers the complete list, deleted included, that the
    /// client and CLI rely on; and a refused page size or caller reads
    /// nothing.
    #[tokio::test]
    async fn administrator_pages_are_one_read_at_any_size() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let state = fixture_state(&fixture);
        let read = [Permission::platform_identity_read()];
        let live = |limit: u32, after: Option<PrincipalId>| PlatformPrincipalQuery {
            limit: Some(limit),
            after,
            include_deleted: Some(false),
            ..PlatformPrincipalQuery::default()
        };

        seed(&fixture, 1).await;
        let (one, reads) = page(&state, &read, live(1, None)).await;
        assert_eq!(
            (one.expect("one-administrator page").principals.len(), reads),
            (1, 1)
        );

        seed(&fixture, 150).await;
        let (all, reads) = page(&state, &read, PlatformPrincipalQuery::default()).await;
        let all = all.expect("complete list");
        assert_eq!((all.next, reads), (None, 1));
        assert!(all.principals.iter().any(|row| row.status == "deleted"));

        let (first, reads) = page(&state, &read, live(50, None)).await;
        let first = first.expect("first page");
        assert_eq!((first.principals.len(), reads), (50, 1));
        let (rest, reads) = page(&state, &read, live(200, first.next)).await;
        let rest = rest.expect("last page");
        assert_eq!((rest.next, reads), (None, 1));
        let paged: Vec<PrincipalId> = first
            .principals
            .iter()
            .chain(&rest.principals)
            .map(|row| row.principal_id)
            .collect();
        let expected: Vec<PrincipalId> = all
            .principals
            .iter()
            .filter(|row| row.status != "deleted")
            .map(|row| row.principal_id)
            .collect();
        assert_eq!(paged, expected);

        // Filters apply before the page is cut and cost no further read: the
        // one match is found however far down the directory it sits.
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let last = expected.last().expect("a live administrator").as_uuid();
        sqlx::query(
            "UPDATE platform.principals SET name = 'Zoë Search', status = 'suspended'
              WHERE id = $1",
        )
        .bind(last)
        .execute(&superuser)
        .await
        .expect("administrator renamed");
        let filtered = |q: Option<&str>, status| PlatformPrincipalQuery {
            limit: Some(1),
            q: q.map(str::to_owned),
            status,
            ..PlatformPrincipalQuery::default()
        };
        for query in [
            filtered(Some(" zoë s "), None),
            filtered(None, Some(PlatformPrincipalStatusFilter::Suspended)),
        ] {
            let (found, reads) = page(&state, &read, query).await;
            let found = found.expect("filtered page");
            assert_eq!((found.next, reads), (None, 1));
            assert_eq!(found.principals[0].principal_id.as_uuid(), last);
        }
        let (none, reads) = page(
            &state,
            &read,
            filtered(Some("zoë"), Some(PlatformPrincipalStatusFilter::Active)),
        )
        .await;
        assert_eq!((none.expect("empty page").principals.len(), reads), (0, 1));

        for limit in [0, 201] {
            let (refused, reads) = page(&state, &read, live(limit, None)).await;
            assert!(
                matches!(refused, Err(WyrdError::Validation { .. })),
                "{refused:?}"
            );
            assert_eq!(reads, 0);
        }
        let (denied, reads) = page(&state, &[], live(20, None)).await;
        assert!(
            matches!(denied, Err(WyrdError::PermissionDeniedRbac { .. })),
            "{denied:?}"
        );
        assert_eq!(reads, 0);
    }
}
