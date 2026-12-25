//! Tenant-scoped principal and credential administration.
//!
//! A tenant administrator manages its own tenant here: creating machine
//! principals for automation, granting them a narrower set of roles, and
//! issuing, listing, and revoking their credentials. Nothing on this surface
//! reaches the tenant directory or another tenant — it runs entirely inside the
//! authenticated caller's tenant, under row-level security.
//!
//! Credentials are separate from identity throughout. Issuing a second
//! credential and revoking the first is a rotation with no gap, and it never
//! touches the principal or its roles.
//!
//! Role assignments are subresources of the principal. Discovery and reads
//! keep the principal-administration permission; granting and revoking a
//! direct assignment requires tenant administration (`*`), so a credential
//! administrator cannot raise anyone's authority.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use secrecy::ExposeSecret;
use std::fmt::Display;
use uuid::Uuid;
use wyrd_auth::issue_api_key::WyrdApiKey;
use wyrd_runtime::Permission;
use wyrd_spec::auth::{
    AccountAuthentication, Attribution, CreateServicePrincipalRequest,
    CreateServicePrincipalResponse, CreateUserCredentialRequest, CredentialListQuery,
    CredentialListResponse, CredentialMetadata, IssuedCredential, PrincipalChoice,
    PrincipalChoicePage, PrincipalChoiceQuery, PrincipalId, PrincipalKindTag, PrincipalPage,
    PrincipalQuery, PrincipalStatus, PrincipalStatusCounts, PrincipalSummary, ScopedRoleAssignment,
    SecretBearer, SocialProvider, WorkloadFamily, WorkloadRestriction,
};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::vala::api::AuditOutcome;
use wyrd_sql::SqlError;
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::{
    ApiKeyMetadataRow, AssignablePrincipalRow, PrincipalFilter, SubjectColumns,
    count_assignable_principals, credential_belongs_to, first_identity_issuers, insert_api_key,
    insert_service_account, list_api_key_metadata, list_assignable_principals,
    list_principal_choices, principal_assignments, revoke_api_key, service_account_by_id,
    set_workload_restriction, user_by_id,
};

use super::accounts::{credential_page, is_principal_admin, is_self, mint_user_credential};
use crate::state::PlatformState;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_server_auth::Caller;
use wyrd_server_auth::audit;
use wyrd_server_auth::cookies::RecentHumanLogin;
use wyrd_server_http::TenantKey;
use wyrd_server_http::{WyrdErrorResponse, body_rejection, internal_failure, path_rejection};

/// Lifetime of a credential issued to tenant automation.
/// Lifetime of an automation principal's first credential.
const AUTOMATION_CREDENTIAL_LIFETIME: std::time::Duration = std::time::Duration::from_hours(2160);

/// Permission every operation on this surface requires; Role writes
/// additionally require tenant administration.
const REQUIRED_PERMISSION: &str = "service_accounts:write";

/// Page size of `GET /principals` when the caller names none.
const DEFAULT_PAGE_SIZE: u32 = 100;

/// Largest page `GET /principals` returns.
const MAX_PAGE_SIZE: u32 = 200;

/// Build the tenant principal-administration routes for the `/v1` group.
///
/// Mounts principal discovery and creation, credential issue/list/revoke,
/// whole-principal revocation (`POST /principals/{id}/revoke`), Role
/// assignment reads and writes, and workload-restriction replacement.
pub fn principals_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(crate::auth::revoke::revoke_principal))
        .routes(routes!(list_principals, create_service_principal))
        .routes(routes!(list_principal_choices_route))
        .routes(routes!(super::access::principal_access))
        .routes(routes!(super::access::list_access_roles))
        .routes(routes!(super::access::read_access_counts))
        .routes(routes!(
            super::access::put_access_role,
            super::access::delete_access_role
        ))
        .routes(routes!(
            super::access::list_access_bindings,
            super::access::create_access_binding
        ))
        .routes(routes!(super::access::delete_access_binding))
        .routes(routes!(
            super::access::list_access_groups,
            super::access::create_access_group
        ))
        .routes(routes!(super::access::delete_access_group))
        .routes(routes!(
            super::access::add_access_group_member,
            super::access::remove_access_group_member
        ))
        .routes(routes!(super::accounts::current_user))
        .routes(routes!(super::accounts::create_user))
        .routes(routes!(
            super::accounts::create_user_invitation,
            super::accounts::list_user_invitations
        ))
        .routes(routes!(super::accounts::revoke_user_invitation))
        .routes(routes!(super::accounts::resend_user_invitation))
        .routes(routes!(super::accounts::create_password_reset))
        .routes(routes!(list_credentials, issue_credential))
        .routes(routes!(revoke_credential))
        .routes(routes!(set_principal_workload_restriction))
        .with_state(state)
}

/// Refuse a caller that lacks tenant principal-management authority.
///
/// Delegates to the repository's existing gate rather than re-checking the
/// permission here, so this surface cannot drift from the one the principal
/// revoke route already enforces.
///
/// # Errors
/// Returns [`WyrdError::PermissionDeniedRbac`] when the permission is not held.
fn require_principal_admin(caller: &Caller, action: &str) -> Result<(), WyrdErrorResponse> {
    wyrd_auth::service_accounts::require_service_accounts_write(&caller.principal, action)
        .map_err(WyrdErrorResponse::from)
}

/// Authorize one operation on this surface and stage the decision.
///
/// The decision is staged on the process audit outbox as soon as it is made,
/// allowed and denied alike, and the tenant transaction the work runs in is
/// opened only when the caller may proceed.
///
/// # Errors
/// Returns [`WyrdError::PermissionDeniedRbac`] when the caller lacks the
/// permission, and an internal error when the connection cannot be opened.
pub(super) async fn authorize<'a>(
    state: &'a PlatformState,
    caller: &Caller,
    action: &str,
    operation: &str,
    resource: &str,
) -> Result<TenantConn<'a>, WyrdErrorResponse> {
    let verdict = require_principal_admin(caller, action);
    let outcome = if verdict.is_ok() {
        AuditOutcome::Allowed
    } else {
        AuditOutcome::Denied
    };
    state.bifrost.scribe_outbox().stage(
        caller.data_tenant_id,
        audit::audit_event(caller, operation, resource, REQUIRED_PERMISSION, outcome),
    );
    verdict?;
    tenant_conn(state, caller).await
}

/// Open a transaction scoped to the caller's tenant.
///
/// Tenant identity comes from the verified principal, never the request, so no
/// caller can steer this at another tenant. Goes through `WyrdPostgres`, the
/// owner of pooled tenant connections, so these routes carry the same acquire
/// telemetry as every other tenant-plane handler.
///
/// # Errors
/// Returns an internal error when the connection cannot be opened.
pub async fn tenant_conn<'a>(
    state: &'a PlatformState,
    caller: &Caller,
) -> Result<TenantConn<'a>, WyrdErrorResponse> {
    wyrd_server_auth::principals::tenant_conn(&state.postgres, caller)
        .await
        .map_err(WyrdErrorResponse::from)
}

/// Refuse a principal id that names nothing in this caller's tenant, and
/// report whether the principal it names is active.
///
/// Row-level security already keeps a foreign principal's rows unreachable, but
/// unreachable is not the same as refused: without this, listing a foreign
/// principal answers with an empty page and issuing for one writes a credential
/// against an id the tenant does not own. Both surfaces route through here so
/// they give one answer, and it is the same non-enumerating `404` a genuinely
/// unknown id gets — a caller cannot tell the two apart, which is the point.
///
/// A suspended principal exists: its credentials stay listable, and the
/// returned flag is `false` so issuance can refuse it a new one.
///
/// Takes the caller's decision transaction by value. When the principal is
/// absent the allowance already appended to it still records an evaluated
/// permission, so the transaction commits that decision alone before the
/// refusal; when it exists the transaction is handed back for the operation.
///
/// # Errors
/// Returns [`WyrdError::PrincipalNotFound`] when neither a service-kind nor a
/// user principal with this id exists in the tenant, or an internal error when
/// a lookup or the decision commit fails. A failed lookup commits nothing.
async fn require_principal(
    mut conn: TenantConn<'_>,
    principal_id: Uuid,
) -> Result<(TenantConn<'_>, bool), WyrdError> {
    let status = match service_account_by_id(&mut conn, principal_id)
        .await
        .map_err(|error| WyrdError::from(internal(error)))?
    {
        Some(account) => Some(account.status),
        None => user_by_id(&mut conn, principal_id)
            .await
            .map_err(|error| WyrdError::from(internal(error)))?
            .map(|user| user.status),
    };
    if let Some(status) = status {
        return Ok((conn, status == "active"));
    }
    conn.commit()
        .await
        .map_err(|error| WyrdError::from(internal(error)))?;
    Err(WyrdError::PrincipalNotFound {
        message: "principal not found in this tenant".to_owned(),
        details: serde_json::json!({ "id": principal_id.to_string() }),
    })
}

/// Mint one API key for an existing principal inside the caller's transaction.
///
/// The shared tail of principal creation and credential issuance. The caller
/// has already established, in this same transaction, that the principal
/// exists in the tenant — creation by inserting it, issuance through
/// [`require_principal`] — so a credential is never written against an absent
/// or foreign id. Only the SHA-256 verifier is inserted; the plaintext is returned to the caller once and never stored.
///
/// The insert joins the caller's transaction rather than committing on its
/// own, so a later failure in the same request rolls the credential back with
/// everything else and leaves no orphan key.
///
/// # Errors
/// Returns an internal failure when hashing or the insert fails.
async fn mint_credential(
    conn: &mut TenantConn<'_>,
    principal_id: Uuid,
    attribution: Attribution,
) -> Result<IssuedCredential, WyrdErrorResponse> {
    let plaintext = WyrdApiKey::generate(conn.data_tenant_id());
    let key_hash = wyrd_auth_issue::hash_secret(plaintext.secret.expose_secret());
    let credential_id = Uuid::now_v7();
    insert_api_key(
        conn,
        credential_id,
        principal_id,
        &plaintext.prefix,
        &key_hash,
        attribution,
        Some(AUTOMATION_CREDENTIAL_LIFETIME),
    )
    .await
    .map_err(internal)?;

    Ok(IssuedCredential {
        id: credential_id,
        credential: SecretBearer::new(plaintext.secret.expose_secret().to_owned()),
    })
}

/// Create a stable Service account and issue its first credential.
///
/// A family `workload_restriction` makes the account that family's unique
/// scheduled runtime account and additionally requires tenant administration
/// (`*`), as do any requested assignments; each is checked and audited
/// before anything is written, so a refusal commits no account, binding or
/// credential.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized, a requested
/// role does not exist in the tenant, the family already has a runtime
/// account, or a write fails.
#[utoipa::path(
    post,
    path = "/principals",
    request_body = CreateServicePrincipalRequest,
    responses(
        (status = 200, description = "Principal created with its first credential, returned once",
         body = CreateServicePrincipalResponse),
        (status = 400, description = "The body is not a valid request, such as a family that \
          is not a Service, or a requested role name is invalid or does not exist in this \
          tenant (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Tenant principal administration required, and tenant \
          administration for a family restriction or any assignment \
          (WYRD_PERMISSION_403_DENIED_RBAC)",
         body = WyrdProblem),
        (status = 409, description = "The family already has a runtime account \
          (WYRD_AUTH_409_WORKLOAD_BINDING_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "A tenant store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Principals"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
async fn create_service_principal(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<CreateServicePrincipalRequest>, JsonRejection>,
) -> Result<Json<CreateServicePrincipalResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;

    let resource = format!("principal:{}", request.name);
    let family = request
        .workload_restriction
        .as_ref()
        .and_then(WorkloadRestriction::family);
    if family.is_some() {
        audit::authorize(
            &state.auth,
            state.bifrost.scribe_outbox(),
            &caller,
            &Permission::wildcard(),
            "auth.principal.workload_restriction.set",
            &resource,
        )?;
    }
    // Assignments are binding administration, never covered by the lesser
    // principal-administration permission, so a credential administrator
    // cannot mint a key for an account stronger than itself.
    if !request.assignments.is_empty() {
        audit::authorize(
            &state.auth,
            state.bifrost.scribe_outbox(),
            &caller,
            &Permission::wildcard(),
            "auth.binding.create",
            &resource,
        )?;
    }
    let mut conn = authorize(
        &state,
        &caller,
        "create tenant principals",
        "auth.principal.create",
        &resource,
    )
    .await?;

    // Every assignment is validated before anything is written. An invalid
    // one is a stable refusal of an evaluated permission, so the decision
    // commits alone and no tentative principal ever exists to roll back.
    if !request.assignments.is_empty()
        && let Err(error) =
            wyrd_auth::roles::validate_assignments(&mut conn, &request.assignments).await
    {
        conn.commit().await.map_err(internal)?;
        return Err(WyrdErrorResponse::from(error));
    }

    let principal_id = Uuid::now_v7();
    insert_service_account(
        &mut conn,
        principal_id,
        "service",
        family,
        &request.name,
        request.description.as_deref(),
        caller.attribution(),
    )
    .await
    .map_err(|error| restriction_write_error(error, family))?;

    if !request.assignments.is_empty() {
        let subject = SubjectColumns {
            service_account_id: Some(principal_id),
            ..SubjectColumns::default()
        };
        wyrd_auth::roles::bind_assignments(&mut conn, subject, &request.assignments).await?;
    }

    let issued = mint_credential(&mut conn, principal_id, caller.attribution()).await?;
    conn.commit().await.map_err(internal)?;

    Ok(Json(CreateServicePrincipalResponse {
        principal_id: wyrd_spec::auth::PrincipalId::new(principal_id),
        credential: issued.credential,
    }))
}

/// Issue an additional credential for an existing principal.
///
/// This is the first half of a rotation: the principal now holds two live
/// credentials, so the old one can be retired once the new one is verified.
///
/// A Service/Admin target takes no body. A User target requires a
/// [`CreateUserCredentialRequest`] naming the key, its permission ceiling and
/// lifetime: a User issuing for itself needs `personal_credentials:write` and
/// a password or provider browser session at most five minutes old, and
/// issuing for another User needs principal and tenant administration.
///
/// A suspended principal is refused a new credential; the ones it holds stay
/// listed and unusable.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized, the principal
/// is suspended, the body is
/// absent for a User or present for an account, the request is outside its
/// bounds, or a write fails.
#[utoipa::path(
    post,
    path = "/principals/{principal_id}/credentials",
    params(("principal_id" = Uuid, Path, description = "Principal to issue for")),
    request_body(content = Option<CreateUserCredentialRequest>,
      description = "Required for a User target and refused for any other"),
    responses(
        (status = 200, description = "Credential issued, plaintext returned once",
         body = IssuedCredential),
        (status = 400, description = "A path identifier is not a valid UUID, or the body is \
          absent for a User, present for an account, or outside its bounds \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Tenant principal administration, the self credential \
          capability, or a recent sign-in is required (WYRD_PERMISSION_403_DENIED_RBAC, \
          WYRD_AUTH_403_RECENT_LOGIN_REQUIRED)", body = WyrdProblem),
        (status = 404, description = "No such principal in the caller's tenant \
          (WYRD_AUTH_404_PRINCIPAL_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The principal is suspended (WYRD_SPEC_409_CONFLICT)",
         body = WyrdProblem),
        (status = 500, description = "A tenant store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Principals"
)]
#[tracing::instrument(level = "info", skip(state, caller, recent, body))]
async fn issue_credential(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    recent: Option<Extension<RecentHumanLogin>>,
    principal_id: Result<Path<(TenantKey, Uuid)>, PathRejection>,
    body: axum::body::Bytes,
) -> Result<axum::response::Response, WyrdErrorResponse> {
    let Path((_, principal_id)) = principal_id.map_err(|rejection| path_rejection(&rejection))?;
    let resource = format!("principal:{principal_id}");
    let own = is_self(&caller, principal_id);
    let conn = if own && !is_principal_admin(&caller) {
        audit::authorize(
            &state.auth,
            state.bifrost.scribe_outbox(),
            &caller,
            &Permission::personal_credentials_write(),
            "auth.credential.issue",
            &resource,
        )?;
        tenant_conn(&state, &caller).await?
    } else {
        authorize(
            &state,
            &caller,
            "issue tenant credentials",
            "auth.credential.issue",
            &resource,
        )
        .await?
    };
    let (mut conn, active) = require_principal(conn, principal_id).await?;
    if !active {
        conn.commit().await.map_err(internal)?;
        return Err(WyrdErrorResponse::from(WyrdError::Conflict {
            message: "the account is suspended and cannot be issued a credential".to_owned(),
            details: serde_json::json!({ "id": principal_id.to_string() }),
        }));
    }
    let user_target = user_by_id(&mut conn, principal_id)
        .await
        .map_err(internal)?
        .is_some();
    // The body is parsed only once the caller may reach this principal.
    let request = (!body.is_empty())
        .then(|| Json::<CreateUserCredentialRequest>::from_bytes(&body))
        .transpose()
        .map_err(|rejection| body_rejection(&rejection))?
        .map(|Json(request)| request);
    let issued = match (user_target, request) {
        (true, None) => {
            return Err(invalid(
                "a User credential needs a name, permission_ceiling and expires_in",
                serde_json::json!({ "field": "body" }),
            ));
        }
        (false, Some(_)) => {
            return Err(invalid(
                "only a User credential takes a request body",
                serde_json::json!({ "field": "body" }),
            ));
        }
        (true, Some(request)) => {
            if own && recent.is_none() {
                return Err(WyrdErrorResponse::from(WyrdError::RecentLoginRequired {
                    message: "sign in again within five minutes to create a personal key"
                        .to_owned(),
                    details: serde_json::json!({}),
                }));
            }
            if !own {
                audit::authorize(
                    &state.auth,
                    state.bifrost.scribe_outbox(),
                    &caller,
                    &Permission::wildcard(),
                    "auth.credential.issue",
                    &resource,
                )?;
            }
            mint_user_credential(&state, &mut conn, &caller, principal_id, request).await?
        }
        (false, None) => mint_credential(&mut conn, principal_id, caller.attribution()).await?,
    };
    conn.commit().await.map_err(internal)?;
    // The plaintext appears once, in this response; no cache may keep it.
    Ok(wyrd_server_http::no_store(StatusCode::OK, Json(issued)))
}

/// List a principal's credential metadata.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized or the read
/// fails.
#[utoipa::path(
    get,
    path = "/principals/{principal_id}/credentials",
    params(
        ("principal_id" = Uuid, Path, description = "Principal whose credentials to list"),
        CredentialListQuery
    ),
    responses(
        (status = 200, description = "Non-secret credential metadata, newest first",
         body = CredentialListResponse),
        (status = 400, description = "A path identifier is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Tenant principal administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such principal in the caller's tenant \
          (WYRD_AUTH_404_PRINCIPAL_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Principals"
)]
#[tracing::instrument(level = "info", skip(state, caller, query))]
async fn list_credentials(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    principal_id: Result<Path<(TenantKey, Uuid)>, PathRejection>,
    query: Result<Query<CredentialListQuery>, QueryRejection>,
) -> Result<Json<CredentialListResponse>, WyrdErrorResponse> {
    let Path((_, principal_id)) = principal_id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| {
        invalid(
            "credential query is malformed",
            serde_json::json!({ "query": rejection.body_text() }),
        )
    })?;
    list_credentials_for(&state, &caller, principal_id, &query)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

/// Read one principal's credential metadata.
///
/// The operation behind both the HTTP route and the MCP tool, so the two
/// surfaces cannot disagree about authorization, tenancy, or what a listing
/// contains. With no `limit` or `cursor` an administrator reads the complete
/// listing; either one selects one page. A User reading its own keys without
/// principal administration holds `personal_credentials:read` and must page.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized, a personal
/// listing is not paged, the page query is invalid, or the read fails.
pub async fn list_credentials_for(
    state: &PlatformState,
    caller: &Caller,
    principal_id: Uuid,
    query: &CredentialListQuery,
) -> Result<CredentialListResponse, WyrdError> {
    let resource = format!("principal:{principal_id}");
    let conn = if is_self(caller, principal_id) && !is_principal_admin(caller) {
        audit::authorize(
            &state.auth,
            state.bifrost.scribe_outbox(),
            caller,
            &Permission::personal_credentials_read(),
            "auth.credential.list",
            &resource,
        )?;
        if !query.is_paged() {
            return Err(WyrdError::Validation {
                message: "a personal credential listing pages: send limit (1-100) or cursor"
                    .to_owned(),
                details: serde_json::json!({ "field": "limit" }),
            });
        }
        tenant_conn(state, caller).await.map_err(WyrdError::from)?
    } else {
        authorize(
            state,
            caller,
            "list tenant credentials",
            "auth.credential.list",
            &resource,
        )
        .await
        .map_err(WyrdError::from)?
    };
    let (mut conn, _) = require_principal(conn, principal_id).await?;
    let listing = if query.is_paged() {
        credential_page(&mut conn, principal_id, query).await?
    } else {
        let rows = list_api_key_metadata(&mut conn, principal_id)
            .await
            .map_err(|error| WyrdError::from(internal(error)))?;
        CredentialListResponse {
            credentials: rows.into_iter().map(metadata).collect(),
            next_cursor: None,
        }
    };
    conn.commit()
        .await
        .map_err(|error| WyrdError::from(internal(error)))?;
    Ok(listing)
}

/// Revoke one credential, leaving the principal and its roles untouched.
///
/// Revocation retires the credential so it can mint no new token. Tenant
/// tokens are self-contained and short-lived, so a token the credential already
/// minted keeps authorizing until it expires — at most one access-token TTL —
/// while the principal's other credentials are unaffected and keep working.
///
/// The retirement and its audited authorization decision commit together.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized, the credential
/// is unknown in this tenant, or a write fails.
#[utoipa::path(
    delete,
    path = "/principals/{principal_id}/credentials/{credential_id}",
    params(
        ("principal_id" = Uuid, Path, description = "Principal that owns the credential"),
        ("credential_id" = Uuid, Path, description = "Credential to retire")
    ),
    responses(
        (status = 204, description = "Credential retired"),
        (status = 400, description = "A path identifier is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Tenant principal administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such principal in the caller's tenant, or it holds \
          no live credential of that id (WYRD_AUTH_404_PRINCIPAL_NOT_FOUND, \
          WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Principals"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
async fn revoke_credential(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    ids: Result<Path<(TenantKey, Uuid, Uuid)>, PathRejection>,
) -> Result<StatusCode, WyrdErrorResponse> {
    let Path((_, principal_id, credential_id)) =
        ids.map_err(|rejection| path_rejection(&rejection))?;
    revoke_credential_for(&state, &caller, principal_id, credential_id)
        .await
        .map(|()| axum::http::StatusCode::NO_CONTENT)
        .map_err(WyrdErrorResponse::from)
}

/// Retire one credential.
///
/// The operation behind both the HTTP route and the MCP tool. See the route
/// documentation above for what retirement does and does not stop.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized, the credential
/// is not found for that principal, or a write fails.
pub async fn revoke_credential_for(
    state: &PlatformState,
    caller: &Caller,
    principal_id: Uuid,
    credential_id: Uuid,
) -> Result<(), WyrdError> {
    let resource = format!("credential:{credential_id}");
    let mut conn = if is_self(caller, principal_id) && !is_principal_admin(caller) {
        audit::authorize(
            &state.auth,
            state.bifrost.scribe_outbox(),
            caller,
            &Permission::personal_credentials_write(),
            "auth.credential.revoke",
            &resource,
        )?;
        tenant_conn(state, caller).await.map_err(WyrdError::from)?
    } else {
        authorize(
            state,
            caller,
            "revoke tenant credentials",
            "auth.credential.revoke",
            &resource,
        )
        .await
        .map_err(WyrdError::from)?
    };

    // Scoped to the principal the path names, so a credential id alone cannot
    // revoke a credential belonging to some other principal. The refusal
    // commits, because a probe for someone else's credential is exactly the
    // attempt an operator needs to find in the audit log.
    let owned = credential_belongs_to(&mut conn, credential_id, principal_id)
        .await
        .map_err(|error| WyrdError::from(internal(error)))?;
    if !owned {
        conn.commit()
            .await
            .map_err(|error| WyrdError::from(internal(error)))?;
        return Err(WyrdError::from(not_found()));
    }

    // An already-retired credential renders as not found, so a replayed revoke
    // learns nothing a first call would not have told it.
    if !revoke_api_key(&mut conn, credential_id)
        .await
        .map_err(|error| WyrdError::from(internal(error)))?
    {
        conn.commit()
            .await
            .map_err(|error| WyrdError::from(internal(error)))?;
        return Err(WyrdError::from(not_found()));
    }

    conn.commit()
        .await
        .map_err(|error| WyrdError::from(internal(error)))?;

    Ok(())
}

/// The one refusal for a credential this principal does not have.
///
/// An unknown credential and an already-retired one render identically, so a
/// replay learns nothing a first call would not have told it.
fn not_found() -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::NotFound {
        message: "credential not found for this principal".to_owned(),
        details: serde_json::json!({}),
    })
}

/// Discover the tenant's assignable principals.
///
/// Lists users and Service and Agent principals that are not deleted, ordered
/// by id, with exact-match and Role filters and keyset paging, plus status
/// counts over every page the filters match. Each item carries its display
/// name, sign-in method and scoped Roles. The tenant administrator and the
/// internal `system` writer are never listed.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a malformed query, a page size
/// outside 1–200, or a non-assignable `kind`; the RBAC denial without
/// principal administration; and an internal error when the read fails.
#[utoipa::path(
    get,
    path = "/principals",
    params(PrincipalQuery),
    responses(
        (status = 200, description = "One page of assignable principals", body = PrincipalPage),
        (status = 400, description = "The query is malformed, its limit is outside 1-200, or \
          its kind is not user, service, or agent (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Tenant principal administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store read failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Principals"
)]
#[tracing::instrument(level = "info", skip(state, caller, query))]
async fn list_principals(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<PrincipalQuery>, QueryRejection>,
) -> Result<Json<PrincipalPage>, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| {
        invalid(
            "principal query is malformed",
            serde_json::json!({ "query": rejection.body_text() }),
        )
    })?;
    let limit = query.limit.unwrap_or(DEFAULT_PAGE_SIZE);
    if !(1..=MAX_PAGE_SIZE).contains(&limit) {
        return Err(invalid(
            "limit must be between 1 and 200",
            serde_json::json!({ "limit": limit }),
        ));
    }
    if let Some(kind) = query.kind
        && !matches!(kind, PrincipalKindTag::User | PrincipalKindTag::Service)
    {
        return Err(invalid(
            "kind must be user or service",
            serde_json::json!({ "kind": kind.as_str() }),
        ));
    }
    let mut conn = authorize(
        &state,
        &caller,
        "list tenant principals",
        "auth.principal.list",
        "principals",
    )
    .await?;
    let filter = PrincipalFilter {
        kind: query.kind.as_ref().map(PrincipalKindTag::as_str),
        email: query.email.as_deref(),
        name: query.name.as_deref(),
        role: query.role.as_deref(),
        after: query.after.map(|after| after.as_uuid()),
    };
    // One row past the page says whether another page exists.
    let mut rows = list_assignable_principals(&mut conn, filter, i64::from(limit) + 1)
        .await
        .map_err(internal)?;
    let counts = count_assignable_principals(&mut conn, filter)
        .await
        .map_err(internal)?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let principals = summaries(&state, &mut conn, rows).await?;
    conn.commit().await.map_err(internal)?;
    let next = if more {
        principals.last().map(|last| last.principal_id)
    } else {
        None
    };
    let count = |n: i64| u64::try_from(n).map_err(internal);
    Ok(Json(PrincipalPage {
        principals,
        next,
        counts: PrincipalStatusCounts {
            active: count(counts.active)?,
            suspended: count(counts.suspended)?,
        },
    }))
}

/// Ids and labels of the tenant's assignable principals, for a choice list.
///
/// One statement per page: no Roles, identities or status counts. With
/// `ids`, the page holds exactly those of the listed principals that are
/// assignable, so a screen resolves the principals it already references in
/// one batch.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a malformed query, a page size
/// outside 1–200, or more than 200 or malformed `ids`; the RBAC denial
/// without principal administration; and an internal error when the read
/// fails.
#[utoipa::path(
    get,
    path = "/principals/choices",
    params(PrincipalChoiceQuery),
    responses(
        (status = 200, description = "One page of principal choices", body = PrincipalChoicePage),
        (status = 400, description = "The query is malformed, its limit is outside 1-200, or \
          ids holds more than 200 or a malformed id (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Tenant principal administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store read failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Principals"
)]
#[tracing::instrument(level = "info", skip(state, caller, query))]
async fn list_principal_choices_route(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<PrincipalChoiceQuery>, QueryRejection>,
) -> Result<Json<PrincipalChoicePage>, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| {
        invalid(
            "principal choice query is malformed",
            serde_json::json!({ "query": rejection.body_text() }),
        )
    })?;
    let limit = query.limit.unwrap_or(DEFAULT_PAGE_SIZE);
    if !(1..=MAX_PAGE_SIZE).contains(&limit) {
        return Err(invalid(
            "limit must be between 1 and 200",
            serde_json::json!({ "limit": limit }),
        ));
    }
    let ids = query
        .ids
        .as_deref()
        .map(|ids| {
            ids.split(',')
                .map(|id| id.trim().parse::<Uuid>())
                .collect::<Result<Vec<_>, _>>()
                .ok()
                .filter(|ids| ids.len() <= MAX_PAGE_SIZE as usize)
                .ok_or_else(|| {
                    invalid(
                        "ids must be at most 200 comma-separated principal ids",
                        serde_json::json!({ "ids": ids }),
                    )
                })
        })
        .transpose()?;
    let mut conn = authorize(
        &state,
        &caller,
        "list tenant principal choices",
        "auth.principal.choices",
        "principals",
    )
    .await?;
    let after = if ids.is_some() {
        None
    } else {
        query.after.map(|after| after.as_uuid())
    };
    // One row past the page says whether another page exists.
    let mut rows = list_principal_choices(&mut conn, ids.as_deref(), after, i64::from(limit) + 1)
        .await
        .map_err(internal)?;
    conn.commit().await.map_err(internal)?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let choices: Vec<PrincipalChoice> = rows
        .into_iter()
        .map(|row| {
            Ok(PrincipalChoice {
                principal_id: PrincipalId::new(row.id),
                kind: assignable_kind(&row.kind)?,
                label: row.label,
            })
        })
        .collect::<Result<_, WyrdErrorResponse>>()?;
    let next = if more {
        choices.last().map(|last| last.principal_id)
    } else {
        None
    };
    Ok(Json(PrincipalChoicePage { choices, next }))
}

/// Replace one Service account's workload restriction.
///
/// Requires tenant administration (`*`). Setting the stored value again is an
/// idempotent success; acquiring a family another live account holds changes
/// nothing. Roles, credentials, and the principal id are untouched, no token is
/// issued, and a new family association needs fresh runtime activity by this
/// account before it schedules anything.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a malformed id or a User target, the
/// RBAC denial without tenant administration, the non-enumerating not-found
/// error for a principal that is not assignable in this tenant,
/// [`WyrdError::WorkloadBindingConflict`] when another account holds the
/// family, and an internal error when the store fails.
#[utoipa::path(
    put,
    path = "/principals/{principal_id}/workload-restriction",
    params(("principal_id" = Uuid, Path, description = "Service account to restrict")),
    request_body = WorkloadRestriction,
    responses(
        (status = 200, description = "The account carries exactly this restriction",
         body = PrincipalSummary),
        (status = 400, description = "The id is not a valid UUID or names a User, or the \
          body is not a restriction, such as a family that is not a Service \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Tenant administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No assignable principal with this id in the caller's \
          tenant (WYRD_AUTH_404_PRINCIPAL_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "Another account is the family's runtime account \
          (WYRD_AUTH_409_WORKLOAD_BINDING_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "A tenant store read or write failed \
          (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token (\
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Principals"
)]
#[tracing::instrument(level = "info", skip(state, caller, restriction))]
async fn set_principal_workload_restriction(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    target: Result<Path<(TenantKey, Uuid)>, PathRejection>,
    restriction: Result<Json<WorkloadRestriction>, JsonRejection>,
) -> Result<Json<PrincipalSummary>, WyrdErrorResponse> {
    let Path((_, principal_id)) = target.map_err(|rejection| path_rejection(&rejection))?;
    let Json(restriction) = restriction.map_err(|rejection| body_rejection(&rejection))?;
    set_workload_restriction_for(&state, &caller, principal_id, &restriction)
        .await
        .map(Json)
        .map_err(WyrdErrorResponse::from)
}

/// Replace one Service account's workload restriction.
///
/// The operation behind both the HTTP route and the MCP tool. See the route
/// documentation above for authorization, idempotency, and conflict.
///
/// # Errors
/// Returns the errors documented on the route.
pub async fn set_workload_restriction_for(
    state: &PlatformState,
    caller: &Caller,
    principal_id: Uuid,
    restriction: &WorkloadRestriction,
) -> Result<PrincipalSummary, WyrdError> {
    async {
        audit::authorize(
            &state.auth,
            state.bifrost.scribe_outbox(),
            caller,
            &Permission::wildcard(),
            "auth.principal.workload_restriction.set",
            &format!("principal:{principal_id}"),
        )?;
        let mut conn = tenant_conn(state, caller).await?;
        let (_, kind) = require_assignable(&mut conn, principal_id).await?;
        if kind != PrincipalKindTag::Service {
            return Err(invalid(
                "only a Service account carries a workload restriction",
                serde_json::json!({ "principal_id": principal_id.to_string() }),
            ));
        }
        let family = restriction.family();
        set_workload_restriction(&mut conn, principal_id, family)
            .await
            .map_err(|error| restriction_write_error(error, family))?;
        let (row, _) = require_assignable(&mut conn, principal_id).await?;
        let summary = summaries(state, &mut conn, vec![row])
            .await?
            .pop()
            .ok_or_else(|| internal("the restricted account was not summarized"))?;
        conn.commit().await.map_err(internal)?;
        Ok(summary)
    }
    .await
    .map_err(WyrdError::from)
}

/// Map an account write that may acquire `family` onto its stable refusal.
///
/// A unique violation of the one-account-per-family index is
/// [`WyrdError::WorkloadBindingConflict`]; every other failure is internal.
fn restriction_write_error(
    error: sqlx::Error,
    family: Option<&WorkloadFamily>,
) -> WyrdErrorResponse {
    match SqlError::from(error) {
        SqlError::UniqueViolation { constraint }
            if constraint == "auth_service_accounts_one_family" =>
        {
            WyrdErrorResponse::from(WyrdError::WorkloadBindingConflict {
                message: "another Service account is this family's runtime account".to_owned(),
                details: serde_json::json!({ "workload_family": family }),
            })
        }
        other => internal(other),
    }
}

/// Resolve an assignable principal in the caller's tenant and its kind.
///
/// Unknown, deleted, foreign-tenant, tenant-administrator, and `system` ids
/// all answer with the same non-enumerating not-found error.
///
/// # Errors
/// Returns [`WyrdError::PrincipalNotFound`] when no assignable principal has
/// this id, and an internal error when the lookup fails.
pub async fn require_assignable(
    conn: &mut TenantConn<'_>,
    principal_id: Uuid,
) -> Result<(AssignablePrincipalRow, PrincipalKindTag), WyrdErrorResponse> {
    wyrd_server_auth::principals::require_assignable(conn, principal_id)
        .await
        .map_err(WyrdErrorResponse::from)
}

/// Project directory rows onto their wire summaries, reading the Roles of
/// every row and the sign-in issuer of every User row in one statement each;
/// no statement runs for an empty page.
///
/// # Errors
/// Returns an internal error when a read fails or for a stored kind, status,
/// restriction or scope the directory cannot produce.
pub(super) async fn summaries(
    state: &PlatformState,
    conn: &mut TenantConn<'_>,
    rows: Vec<AssignablePrincipalRow>,
) -> Result<Vec<PrincipalSummary>, WyrdErrorResponse> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let users: Vec<Uuid> = rows
        .iter()
        .filter(|row| row.kind == "user")
        .map(|row| row.id)
        .collect();
    let assignments = principal_assignments(conn, &ids).await.map_err(internal)?;
    let issuers = if users.is_empty() {
        Vec::new()
    } else {
        first_identity_issuers(conn, &users)
            .await
            .map_err(internal)?
    };
    rows.into_iter()
        .map(|row| {
            let kind = assignable_kind(&row.kind)?;
            let (workload_restriction, authentication) = if kind == PrincipalKindTag::Service {
                (Some(row.workload_family().map_err(internal)?.into()), None)
            } else {
                let issuer = issuers
                    .iter()
                    .find(|(user, _)| *user == row.id)
                    .map(|(_, issuer)| issuer.as_str());
                (
                    None,
                    Some(account_authentication(state, row.name.as_deref(), issuer)),
                )
            };
            let roles = assignments
                .iter()
                .filter(|assignment| assignment.principal_id == row.id)
                .map(|assignment| {
                    Ok(ScopedRoleAssignment {
                        role: assignment.role.clone(),
                        scope: serde_json::from_value(assignment.scope.clone())
                            .map_err(internal)?,
                    })
                })
                .collect::<Result<_, WyrdErrorResponse>>()?;
            Ok(PrincipalSummary {
                principal_id: PrincipalId::new(row.id),
                kind,
                status: principal_status(&row.status)?,
                email: row.email,
                name: row.name,
                display_name: row.display_name,
                authentication,
                roles,
                workload_restriction,
            })
        })
        .collect()
}

/// Decode an assignable principal's stored status label.
///
/// # Errors
/// Returns an internal error for a status the directory query cannot produce.
pub(super) fn principal_status(status: &str) -> Result<PrincipalStatus, WyrdErrorResponse> {
    match status {
        "active" => Ok(PrincipalStatus::Active),
        "suspended" => Ok(PrincipalStatus::Suspended),
        other => Err(internal(format!("unexpected principal status {other:?}"))),
    }
}

/// How a User signs in: its local password when it has a username, else the
/// social provider whose issuer its linked identity names, else company SSO.
///
/// Read from stored credentials only, never from an email address.
pub(super) fn account_authentication(
    state: &PlatformState,
    username: Option<&str>,
    identity_issuer: Option<&str>,
) -> AccountAuthentication {
    if username.is_some() {
        return AccountAuthentication::Password;
    }
    let provider = identity_issuer.and_then(|issuer| {
        state
            .auth
            .social_sign_in
            .as_ref()?
            .provider_for_issuer(issuer)
    });
    match provider {
        Some(SocialProvider::Google) => AccountAuthentication::Google,
        Some(SocialProvider::Github) => AccountAuthentication::Github,
        None => AccountAuthentication::Sso,
    }
}

/// Decode an assignable principal's stored kind label.
///
/// # Errors
/// Returns an internal error for a label the directory query cannot produce.
fn assignable_kind(kind: &str) -> Result<PrincipalKindTag, WyrdErrorResponse> {
    wyrd_server_auth::principals::assignable_kind(kind).map_err(WyrdErrorResponse::from)
}

/// The validation refusal for a malformed request on this surface.
pub(super) fn invalid(message: &str, details: serde_json::Value) -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::Validation {
        message: message.to_owned(),
        details,
    })
}

/// Project a stored credential row onto its non-secret wire metadata.
pub(crate) fn metadata(row: ApiKeyMetadataRow) -> CredentialMetadata {
    CredentialMetadata {
        id: row.id,
        prefix: row.prefix,
        created_at: row.created_at.to_rfc3339(),
        expires_at: row.expires_at.map(|at| at.to_rfc3339()),
        revoked_at: row.revoked_at.map(|at| at.to_rfc3339()),
        last_used_at: row.last_used_at.map(|at| at.to_rfc3339()),
        name: row.name,
        permission_ceiling: row.permission_ceiling.map(|ceiling| ceiling.0),
    }
}

/// Map any internal failure onto the stable catalog without leaking detail.
pub(super) fn internal(error: impl Display) -> WyrdErrorResponse {
    WyrdErrorResponse::from(internal_failure(
        "tenant principal administration failed",
        &error,
    ))
}

/// Postgres-backed statement budgets of the principal directory and choice
/// list.
#[cfg(test)]
pub(super) mod pg_tests {
    use std::sync::Arc;

    use axum::Json;
    use axum::extract::{Query, State};
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_runtime::{Permission, PermissionSet, Principal, PrincipalId, PrincipalKind};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{
        Attribution, PermissionScope, PrincipalChoiceQuery, PrincipalKindTag, PrincipalQuery,
        RoleSource,
    };
    use wyrd_spec::request_id::RequestId;
    use wyrd_sql::queries::auth::{
        SubjectColumns, insert_group, insert_group_membership, insert_role, insert_role_binding,
        insert_service_account, insert_user, insert_user_identity,
        suspend_service_account_principal,
    };
    use wyrd_storage::{LocalSigner, StorageHandle};

    use super::{list_principal_choices_route, list_principals};
    use crate::state::PlatformState;
    use crate::state::test_support::StatementLog;
    use wyrd_server_auth::Caller;

    /// Server state over `fixture`'s Postgres.
    pub(in crate::principals) async fn state(fixture: &PgFixture) -> PlatformState {
        let root = tempfile::tempdir()
            .expect("storage tempdir")
            .keep()
            .join("principal-storage");
        std::fs::create_dir_all(&root).expect("storage root creates");
        crate::state::test_support::test_app_state(
            Arc::new(wyrd_server_foundation::ServerPostgres::from_parts(
                fixture.wyrd_postgres().clone(),
                fixture.vala_postgres().clone(),
            )),
            Arc::new(StorageHandle::new(
                LocalSigner::new(root).expect("local signer creates"),
            )),
            crate::state::test_support::test_catalog(),
        )
    }

    /// A caller in `tenant` that administers principals.
    pub(in crate::principals) fn administrator(tenant: DataTenantId) -> Caller {
        Caller {
            data_tenant_id: tenant,
            principal: Principal::new(
                PrincipalId::new(Uuid::now_v7()),
                PrincipalKind::User,
                tenant,
                PermissionSet::from_iter([Permission::service_accounts_write()]),
            ),
            request_id: RequestId::now_v7(),
            delegation_chain: Vec::new(),
            executed_by: None,
        }
    }

    /// Proves every choices page, and a batch of referenced ids, costs one
    /// directory statement with more than one page of principals, a
    /// suspended account and a tenant neighbor present.
    #[tokio::test]
    async fn principal_choices_cost_one_statement_per_page() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let neighbor = fixture
            .seed_additional_tenant("principal-choices-neighbor")
            .await
            .expect("neighbor tenant");
        let mut ids = Vec::new();
        for (owner, count) in [(tenant, 205), (neighbor, 3)] {
            let mut conn = fixture.tenant_conn_for(owner).await.expect("tenant conn");
            for index in 0..count {
                let id = Uuid::now_v7();
                insert_service_account(
                    &mut conn,
                    id,
                    "service",
                    None,
                    &format!("choice-{index:03}"),
                    None,
                    Attribution::direct(wyrd_spec::auth::PrincipalId::new(Uuid::nil())),
                )
                .await
                .expect("service inserts");
                if owner == tenant {
                    ids.push(id);
                }
            }
            conn.commit().await.expect("fixture commits");
        }
        let suspended = ids[3];
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        assert!(
            suspend_service_account_principal(&mut conn, suspended)
                .await
                .expect("suspends")
        );
        conn.commit().await.expect("suspension commits");
        let state = state(&fixture).await;
        let caller = administrator(tenant);
        let directory = ["wyrd.auth_users", "wyrd.auth_service_accounts"];
        let page = |query: PrincipalChoiceQuery| {
            list_principal_choices_route(
                State(state.clone()),
                wyrd_server_http::HttpCaller(caller.clone()),
                Ok(Query(query)),
            )
        };

        let (first, log) = StatementLog::capture(page(PrincipalChoiceQuery {
            limit: Some(200),
            ..PrincipalChoiceQuery::default()
        }))
        .await;
        let Json(first) = first.expect("first page");
        assert_eq!(log.naming(&directory).len(), 1, "{:?}", log.0);
        assert_eq!(first.choices.len(), 200);
        let suspended_id = wyrd_spec::auth::PrincipalId::new(suspended);
        assert!(
            first.choices.iter().any(|c| c.principal_id == suspended_id),
            "a suspended account a policy may still name is a choice"
        );

        let (second, log) = StatementLog::capture(page(PrincipalChoiceQuery {
            limit: Some(200),
            after: first.next,
            ..PrincipalChoiceQuery::default()
        }))
        .await;
        let Json(second) = second.expect("second page");
        assert_eq!(log.naming(&directory).len(), 1, "{:?}", log.0);
        assert_eq!(second.choices.len(), 5, "205 tenant accounts, no neighbor");
        assert!(second.next.is_none());

        let beyond = ids[204];
        let (batch, log) = StatementLog::capture(page(PrincipalChoiceQuery {
            ids: Some(format!("{beyond},{}", ids[0])),
            ..PrincipalChoiceQuery::default()
        }))
        .await;
        let Json(batch) = batch.expect("id batch");
        assert_eq!(log.naming(&directory).len(), 1, "{:?}", log.0);
        let labels: Vec<&str> = batch.choices.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, ["choice-000", "choice-204"]);
    }

    /// A directory page costs four data reads, scalar rows, status counts,
    /// Roles of the displayed accounts and issuers of the displayed Users,
    /// whether it shows one account or fifty, and still reports direct and
    /// Group-derived Roles, a linked issuer and the filtered counts.
    #[tokio::test]
    async fn directory_pages_cost_four_reads_at_any_size() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = state(&fixture).await;
        let caller = administrator(tenant);
        let directory = |query: PrincipalQuery| {
            StatementLog::capture(list_principals(
                State(state.clone()),
                wyrd_server_http::HttpCaller(caller.clone()),
                Ok(Query(query)),
            ))
        };
        let reads = |log: &StatementLog| {
            log.naming(&["wyrd.auth_"])
                .into_iter()
                .filter(|text| {
                    let text = text.trim_start().to_ascii_uppercase();
                    text.starts_with("SELECT") || text.starts_with("WITH")
                })
                .count()
        };
        let users = |count: usize| PrincipalQuery {
            kind: Some(PrincipalKindTag::User),
            limit: Some(u32::try_from(count).expect("small page")),
            ..PrincipalQuery::default()
        };

        let first = Uuid::now_v7();
        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        insert_user(&mut conn, first, Some("first@directory.test"), "oidc", None)
            .await
            .expect("user inserts");
        insert_user_identity(&mut conn, "https://idp.directory.test", "first", first)
            .await
            .expect("identity links");
        let viewer = Uuid::now_v7();
        insert_role(
            &mut conn,
            viewer,
            &wyrd_runtime::RoleRef::new("directory_viewer").expect("role name is valid"),
            &serde_json::json!([{ "resource": "cards", "action": "read" }]),
            false,
        )
        .await
        .expect("role inserts");
        let group = Uuid::now_v7();
        insert_group(&mut conn, group, "directory-readers")
            .await
            .expect("group inserts");
        let member = SubjectColumns {
            user_id: Some(first),
            ..SubjectColumns::default()
        };
        insert_group_membership(&mut conn, group, member)
            .await
            .expect("member joins");
        insert_role_binding(
            &mut conn,
            Uuid::now_v7(),
            viewer,
            SubjectColumns {
                group_id: Some(group),
                ..SubjectColumns::default()
            },
            &PermissionScope::All,
            RoleSource::Direct,
        )
        .await
        .expect("group binding inserts");
        conn.commit().await.expect("commits");

        let (one, log) = directory(users(1)).await;
        let Json(one) = one.expect("one-row page");
        assert_eq!(reads(&log), 4, "{:?}", log.0);
        assert_eq!(one.principals.len(), 1);
        assert_eq!(
            one.principals[0].roles.len(),
            1,
            "Group-derived Role listed"
        );
        assert_eq!(one.counts.active, 1);

        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        for index in 0..60 {
            let id = Uuid::now_v7();
            insert_user(
                &mut conn,
                id,
                Some(&format!("u{index}@directory.test")),
                "oidc",
                None,
            )
            .await
            .expect("user inserts");
            insert_role_binding(
                &mut conn,
                Uuid::now_v7(),
                viewer,
                SubjectColumns {
                    user_id: Some(id),
                    ..SubjectColumns::default()
                },
                &PermissionScope::All,
                RoleSource::Direct,
            )
            .await
            .expect("binding inserts");
        }
        conn.commit().await.expect("commits");

        let (fifty, log) = directory(users(50)).await;
        let Json(fifty) = fifty.expect("fifty-row page");
        assert_eq!(reads(&log), 4, "{:?}", log.0);
        assert_eq!(fifty.principals.len(), 50);
        assert!(fifty.next.is_some());
        assert_eq!(fifty.counts.active, 61, "counts span every page");
        assert!(
            fifty
                .principals
                .iter()
                .all(|principal| principal.roles.len() == 1),
            "each displayed account carries its Role"
        );
    }
}
