//! RFC 8414 authorization server metadata at
//! `/.well-known/oauth-authorization-server`.
//!
//! The metadata describes the token, device authorization, and revocation
//! endpoints on the deployment's public origin ([`PublicOrigin`]), whatever
//! host or forwarding headers a request names. Browser sign-in is not an OAuth client flow: it
//! uses Wyrd's own browser-session operations under `/auth/browser`, so no
//! authorization endpoint or response type is advertised.

use axum::Json;
use axum::extract::State;
use wyrd_spec::auth::{AbsoluteUrl, AuthorizationServerMetadata};
use wyrd_spec::error::{WyrdError, WyrdProblem};

use crate::auth::oauth::GRANT_TYPES;
use crate::state::PlatformState;
use wyrd_server_http::WyrdErrorResponse;
use wyrd_server_http::{PublicOrigin, auth_not_configured};

/// `GET /.well-known/oauth-authorization-server` — RFC 8414 §3 metadata,
/// with every endpoint on the deployment's public origin.
///
/// # Errors
/// Returns problem JSON when auth is not configured.
#[utoipa::path(
    get,
    path = "/.well-known/oauth-authorization-server",
    responses(
        (status = 200, description = "Authorization server metadata",
          body = AuthorizationServerMetadata),
        (status = 500, description = "Auth is not configured (WYRD_SPEC_500_INTERNAL)",
          body = WyrdProblem)
    ),
    security(()),
    tag = "Auth"
)]
pub async fn metadata(
    State(state): State<PlatformState>,
    PublicOrigin(origin): PublicOrigin,
) -> Result<Json<AuthorizationServerMetadata>, WyrdErrorResponse> {
    state
        .auth
        .human_connections
        .as_ref()
        .ok_or_else(auth_not_configured)?;
    let origin = origin.origin().ascii_serialization();
    let url = |path: &str| {
        AbsoluteUrl::new(format!("{origin}{path}")).map_err(|error| {
            WyrdErrorResponse::from(WyrdError::Internal {
                message: format!("the public origin does not form an endpoint URL: {error}"),
                details: serde_json::json!({}),
            })
        })
    };
    let strings = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect();
    let auth_methods = strings(&["none"]);
    Ok(Json(AuthorizationServerMetadata {
        issuer: url("")?,
        token_endpoint: url("/auth/token")?,
        device_authorization_endpoint: url("/auth/device_authorization")?,
        revocation_endpoint: url("/auth/revoke")?,
        response_types_supported: Vec::new(),
        grant_types_supported: strings(&GRANT_TYPES),
        token_endpoint_auth_methods_supported: Vec::clone(&auth_methods),
        revocation_endpoint_auth_methods_supported: auth_methods,
    }))
}
