//! Authentication extractors for Wyrd HTTP handlers.

pub mod browser;
pub mod callback;
pub mod cli_login;
pub mod jwt_bearer;
pub mod metadata;
pub mod oauth;
pub mod revoke;
pub mod social;
pub mod source;

pub(crate) use wyrd_auth::card_scope;
pub use wyrd_auth::seed;
pub(crate) use wyrd_auth::{exchange_api_key, issue_api_key, pg_resolvers, refresh, roles};

// --------------------------------------------------------------------------
// Shared public-origin and error helpers used by multiple token-issuing paths.
// --------------------------------------------------------------------------

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, header};
use url::Url;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::TenantSlug;

use crate::http::error::WyrdErrorResponse;
use crate::state::AppState;

/// The deployment's configured public origin (`WYRD_PUBLIC_URL`), where
/// login redirects, callbacks and issuer metadata point and against which
/// browser mutations check `Origin` exactly.
///
/// It never comes from the request: `Host`, `X-Forwarded-Host`,
/// `X-Forwarded-Proto` and `Forwarded` cannot change it, so a request cannot
/// choose where a sign-in returns or which issuer a client trusts.
#[derive(Debug, Clone)]
pub struct PublicOrigin(
    /// The origin as a URL with an empty path.
    pub Url,
);

impl FromRequestParts<AppState> for PublicOrigin {
    /// Reading the configured origin cannot fail.
    type Rejection = std::convert::Infallible;

    /// Copy the origin boot validated into [`ServerAuth::public_origin`].
    ///
    /// [`ServerAuth::public_origin`]: crate::components::auth::ServerAuth::public_origin
    fn from_request_parts(
        _parts: &mut Parts,
        state: &AppState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(Ok(Self(state.auth.public_origin.clone())))
    }
}

/// Extract the tenant slug from the leftmost host label (e.g. `acme` in
/// `acme.wyrd.cloud`). Returns `None` for `localhost`-style hosts.
pub(crate) fn tenant_slug_from_host(headers: &HeaderMap) -> Option<TenantSlug> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let host = host.split(':').next().unwrap_or(host);
    let mut segments = host.split('.').filter(|segment| !segment.is_empty());
    let first = segments.next()?;
    let second = segments.next()?;
    if first == "localhost" || second == "localhost" {
        return None;
    }
    TenantSlug::new(first.to_owned()).ok()
}

pub(crate) fn invalid_token(message: &str) -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::InvalidToken {
        message: message.to_owned(),
        details: serde_json::json!({}),
    })
}

pub(crate) fn auth_not_configured() -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::Internal {
        message: "auth signing or verification handle is not configured".to_owned(),
        details: serde_json::json!({}),
    })
}
