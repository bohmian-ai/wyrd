//! Reserving a workspace for an invited first administrator.
//!
//! The browser-safe way an operator creates a workspace. The operator names a
//! key and an email address and receives a one-time enrollment link, never a
//! tenant credential or membership. The workspace becomes active when the
//! invited person enrolls through the ordinary tenant signup page.
//!
//! Every change here needs fresh proof from a browser session, because the
//! link it returns makes whoever holds it a workspace administrator.

use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use url::Url;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_auth::mail::InvitationMail;
use wyrd_auth::passwords::is_email_address;
use wyrd_server_http::{
    HttpPlatformCaller, PublicOrigin, WyrdErrorResponse, no_store, path_rejection,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{
    InvitationDelivery, OwnerInvitationView, ReplaceOwnerInvitationRequest, ReserveTenantRequest,
    ReservedTenant, SecretBearer,
};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::ids::TenantSlug;
use wyrd_sql::queries::auth::owner_invitations::OwnerInvitationRow;

use crate::platform::routes::{directory, not_configured, provision_error};
use crate::principals::accounts::enrollment_link;
use crate::state::PlatformState;

/// Longest workspace display name a reservation accepts, in characters.
const DISPLAY_NAME_MAX_CHARS: usize = 128;

/// Build the authenticated workspace reservation routes.
pub fn platform_reservations_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(reserve_tenant))
        .routes(routes!(replace_owner_invitation, revoke_owner_invitation))
        .with_state(state)
}

/// Reserve a workspace key and invite its first administrator.
///
/// The workspace stays `provisioning` until the invited person enrolls through
/// the returned link, which activates it once. The link is emailed after the
/// reservation commits when a mail relay is configured, and always returned so
/// the operator can hand it over. Repeating the request finds the key taken;
/// replace the invitation instead.
///
/// # Errors
/// Returns a stable Wyrd error when the caller lacks fresh proof or is
/// unauthorized, the name or email is unusable, the key is taken, the platform
/// plane is unconfigured, or initialization fails.
#[utoipa::path(
    post,
    path = "/platform/tenants/reservations",
    request_body = ReserveTenantRequest,
    responses(
        (status = 201, description = "Workspace reserved; its first administrator's link is \
          shown once", body = ReservedTenant),
        (status = 400, description = "The display name or email is unusable \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Tenant creation or fresh proof required \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_AUTH_403_RECENT_LOGIN_REQUIRED)", body = WyrdProblem),
        (status = 409, description = "Slug already in use (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller, origin, request))]
async fn reserve_tenant(
    State(state): State<PlatformState>,
    HttpPlatformCaller(caller): HttpPlatformCaller,
    PublicOrigin(origin): PublicOrigin,
    Json(request): Json<ReserveTenantRequest>,
) -> Result<Response, WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let display_name = request.display_name.trim();
    if display_name.is_empty() || display_name.chars().count() > DISPLAY_NAME_MAX_CHARS {
        return Err(WyrdErrorResponse::from(WyrdError::Validation {
            message: format!("display_name must be 1 to {DISPLAY_NAME_MAX_CHARS} characters"),
            details: serde_json::json!({ "field": "display_name" }),
        }));
    }
    let recipient = owner_email(&request.owner_email)?;
    let provisioning = directory(&state)?;
    let claim = provisioning
        .claim(&caller, &request.slug, display_name)
        .await
        .map_err(provision_error)?;
    // As in headless creation, the acquisition result is handed on so the
    // owner can retire the row its claim already committed.
    let conn = state.postgres.tenant_conn(claim.tenant_id).await;
    let (invitation, code) = provisioning
        .reserve(&caller, claim, recipient, conn)
        .await
        .map_err(provision_error)?;
    let reserved = deliver(
        &state,
        &origin,
        claim.tenant_id,
        request.slug,
        invitation,
        &code,
    )
    .await?;
    Ok(no_store(StatusCode::CREATED, Json(reserved)))
}

/// Replace the link of a reserved workspace's first-administrator invitation.
///
/// The previous link stops working and the new one lives twenty-four hours.
/// Naming another address invites that person instead. This is also how a
/// refused email is resent and an expired link renewed.
///
/// # Errors
/// Returns a stable Wyrd error when the caller lacks fresh proof or is
/// unauthorized, the email is unusable, the workspace is unknown or not
/// waiting for its first administrator, or the write fails.
#[utoipa::path(
    post,
    path = "/platform/tenants/{tenant_id}/owner-invitation",
    params(("tenant_id" = DataTenantId, Path, description = "Reserved tenant")),
    request_body = ReplaceOwnerInvitationRequest,
    responses(
        (status = 200, description = "Invitation replaced; the new link is shown once",
         body = ReservedTenant),
        (status = 400, description = "A path identifier is not a valid UUID, or the email is \
          unusable (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Tenant creation or fresh proof required \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_AUTH_403_RECENT_LOGIN_REQUIRED)", body = WyrdProblem),
        (status = 409, description = "The workspace is not waiting for its first administrator \
          (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller, origin, request))]
async fn replace_owner_invitation(
    State(state): State<PlatformState>,
    HttpPlatformCaller(caller): HttpPlatformCaller,
    PublicOrigin(origin): PublicOrigin,
    tenant_id: Result<Path<DataTenantId>, PathRejection>,
    Json(request): Json<ReplaceOwnerInvitationRequest>,
) -> Result<Response, WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let Path(tenant_id) = tenant_id.map_err(|rejection| path_rejection(&rejection))?;
    let recipient = request
        .owner_email
        .as_deref()
        .map(owner_email)
        .transpose()?;
    let (invitation, code) = directory(&state)?
        .replace_owner_invitation(&caller, tenant_id, recipient)
        .await
        .map_err(provision_error)?;
    let (slug, _) = state
        .postgres
        .wyrd()
        .tenant_directory_entry(tenant_id)
        .await
        .ok()
        .flatten()
        .ok_or_else(not_configured)?;
    let reserved = deliver(&state, &origin, tenant_id, slug, invitation, &code).await?;
    Ok(no_store(StatusCode::OK, Json(reserved)))
}

/// Revoke a reserved workspace's first-administrator invitation.
///
/// Its link stops working, the workspace is marked failed, and its key can be
/// reserved again. An accepted invitation cannot be revoked: suspend the
/// workspace instead.
///
/// # Errors
/// Returns a stable Wyrd error when the caller lacks fresh proof or is
/// unauthorized, the workspace is not waiting for its first administrator, or
/// the write fails.
#[utoipa::path(
    delete,
    path = "/platform/tenants/{tenant_id}/owner-invitation",
    params(("tenant_id" = DataTenantId, Path, description = "Reserved tenant")),
    responses(
        (status = 204, description = "Invitation revoked and the workspace key released"),
        (status = 400, description = "A path identifier is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Tenant creation or fresh proof required \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_AUTH_403_RECENT_LOGIN_REQUIRED)", body = WyrdProblem),
        (status = 409, description = "The workspace is not waiting for its first administrator \
          (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "A platform store read or write failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
async fn revoke_owner_invitation(
    State(state): State<PlatformState>,
    HttpPlatformCaller(caller): HttpPlatformCaller,
    tenant_id: Result<Path<DataTenantId>, PathRejection>,
) -> Result<StatusCode, WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let Path(tenant_id) = tenant_id.map_err(|rejection| path_rejection(&rejection))?;
    directory(&state)?
        .revoke_owner_invitation(&caller, tenant_id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(provision_error)
}

/// The trimmed first-administrator address of a request.
///
/// # Errors
/// Returns [`WyrdError::Validation`] when it is not an email address.
fn owner_email(raw: &str) -> Result<&str, WyrdError> {
    let address = raw.trim();
    if is_email_address(address) {
        return Ok(address);
    }
    Err(WyrdError::Validation {
        message: "owner_email is not an email address".to_owned(),
        details: serde_json::json!({ "field": "owner_email" }),
    })
}

/// Email the committed `invitation`'s link when a relay is configured, record
/// the outcome, and answer the reservation with the link.
///
/// Runs after the reservation commits, so no transaction waits on SMTP and a
/// refused message leaves a usable link.
///
/// # Errors
/// Returns `WYRD_SPEC_500_INTERNAL` when the trusted origin cannot form a URL.
async fn deliver(
    state: &PlatformState,
    origin: &Url,
    tenant_id: DataTenantId,
    slug: TenantSlug,
    invitation: OwnerInvitationRow,
    code: &SecretBearer,
) -> Result<ReservedTenant, WyrdErrorResponse> {
    let link = enrollment_link(origin, &slug, code)?;
    let mut delivery = InvitationDelivery::NotEmailed;
    if let Some(mail) = state.auth.application_mail.as_ref() {
        let outcomes = mail
            .send_invitations(
                slug.as_str(),
                &[InvitationMail {
                    recipient: &invitation.recipient,
                    link: link.expose(),
                    expires_at: invitation.expires_at,
                }],
            )
            .await;
        delivery = outcomes.first().copied().unwrap_or(delivery);
    }
    if delivery != InvitationDelivery::NotEmailed {
        directory(state)?
            .record_owner_delivery(tenant_id, code, delivery)
            .await;
    }
    Ok(ReservedTenant {
        id: tenant_id,
        slug,
        invitation: OwnerInvitationView {
            recipient: invitation.recipient,
            delivery,
            created_at: invitation.created_at,
            expires_at: invitation.expires_at,
        },
        invitation_link: link,
    })
}
