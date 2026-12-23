//! Browser session cookie names, parsing, same-origin checks, and session
//! service constructors.
//!
//! Auth owns the cookie names, parsing, origin checks, and session verification
//! handles shared by middleware, extractors, root OpenAPI, and platform
//! sign-in routes. HTTP sign-in/provisioning handlers live in the platform
//! owner.

use std::sync::Arc;

use http::{HeaderMap, HeaderValue, header};
use secrecy::{ExposeSecret, SecretString};
use url::Url;
use wyrd_auth::browser_sessions::{BROWSER_SESSION_TTL, BrowserSessions};
use wyrd_auth::platform_sessions::PlatformSessions;
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_outbox::ScribeOutbox;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::TenantSlug;
use wyrd_sql::row_types::auth::HumanLoginAnchor;

use crate::errors::auth_not_configured;
use crate::state::ServerAuth;

/// The public origin of a deployment that sets no `WYRD_PUBLIC_URL`: the
/// local development listener.
pub const DEFAULT_PUBLIC_URL: &str = "http://localhost:8080";

/// Prefix of every tenant browser-session cookie name; the rest is the
/// tenant's route key.
pub const SESSION_COOKIE_PREFIX: &str = "wyrd_session_";

/// Name of the platform console's session cookie, distinct from every
/// tenant `wyrd_session_*` cookie.
pub const PLATFORM_SESSION_COOKIE: &str = "wyrd_platform_session";

/// Path the tenant OIDC login-binding cookie is scoped to.
pub const LOGIN_COOKIE_PATH: &str = "/auth/callback";

/// Marker extension indicating the request was authenticated through a
/// browser session cookie rather than an explicit bearer token.
#[derive(Debug, Clone, Copy)]
pub struct BrowserAuthenticated;

/// Validated `?tenant=<key>` selector extracted once by the authentication
/// layer for cookie-authenticated `GET /v1/access/permissions` requests.
#[derive(Debug, Clone)]
pub struct CatalogTenantSelector(
    /// The validated tenant slug from `?tenant=`.
    pub TenantSlug,
);

/// Request extension marking recent human sign-in proof: the request was
/// authenticated by a password or provider browser session created at most
/// five minutes ago. Bearer, API-key and recovery-session requests never
/// carry it. It holds the session's login anchor, `None` for a social
/// session, so a handler can require proof through one exact connection.
#[derive(Debug, Clone, Copy)]
pub struct RecentHumanLogin(
    /// The session's login anchor, or `None` for a social session.
    pub Option<HumanLoginAnchor>,
);

/// Reports whether `origin` names this host: `localhost` or a loopback IP.
///
/// A loopback origin is local development, where a browser cookie may omit
/// `Secure` and plaintext listeners may bind any address.
#[must_use]
pub fn is_loopback_origin(origin: &Url) -> bool {
    match origin.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Every cookie (name, value) pair a request presents, split per RFC 6265
/// §5.4 across every `Cookie` header, in presentation order.
pub fn cookie_pairs(headers: &HeaderMap) -> impl Iterator<Item = (&str, &str)> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .map(|(name, value)| (name.trim(), value.trim()))
}

/// The value of the platform session cookie a request presents, if any.
#[must_use]
pub fn platform_cookie(headers: &HeaderMap) -> Option<&str> {
    cookie_pairs(headers)
        .find_map(|(name, value)| (name == PLATFORM_SESSION_COOKIE).then_some(value))
        .filter(|value| !value.is_empty())
}

/// Every `wyrd_session_*` cookie a request presents, as (tenant route key
/// label, value) pairs in presentation order.
///
/// Cookies are split per RFC 6265 §5.4 across every `Cookie` header; a pair
/// whose label is not a valid route key is still returned, with no label, so
/// a caller counting sessions cannot be confused into ignoring it.
#[must_use]
pub fn session_cookies(headers: &HeaderMap) -> Vec<(Option<TenantSlug>, String)> {
    cookie_pairs(headers)
        .filter_map(|(name, value)| {
            let label = name.trim().strip_prefix(SESSION_COOKIE_PREFIX)?;
            Some((
                TenantSlug::new(label.to_owned()).ok(),
                value.trim().to_owned(),
            ))
        })
        .collect()
}

/// Select the single browser-session cookie matching `tenant`, ignoring
/// unrelated workspace cookies.
///
/// Cookie names are filtered before any opaque session value is resolved.
///
/// # Errors
/// Returns [`WyrdError::Validation`] with reason `browser_session_ambiguous`
/// when more than one cookie carries `tenant`'s name.
pub fn select_session_cookie(
    headers: &HeaderMap,
    tenant: &TenantSlug,
) -> Result<Option<String>, WyrdError> {
    let mut matches = session_cookies(headers)
        .into_iter()
        .filter_map(|(label, value)| (label.as_ref() == Some(tenant)).then_some(value));
    match (matches.next(), matches.next()) {
        (None, _) => Ok(None),
        (Some(value), None) => Ok(Some(value)),
        (Some(_), Some(_)) => Err(WyrdError::Validation {
            message: "send exactly one browser-session cookie for this workspace".to_owned(),
            details: serde_json::json!({ "reason": "browser_session_ambiguous" }),
        }),
    }
}

/// Refuse a cookie-authenticated mutation unless its `Origin` header equals
/// the deployment's public origin exactly.
///
/// # Errors
/// Returns `WYRD_AUTH_403_ORIGIN_REFUSED` when `Origin` is absent, not
/// UTF-8, `null`, or any other origin.
pub fn require_same_origin(headers: &HeaderMap, origin: &Url) -> Result<(), WyrdError> {
    let expected = origin.origin().ascii_serialization();
    match headers.get(header::ORIGIN).map(HeaderValue::to_str) {
        Some(Ok(presented)) if presented == expected => Ok(()),
        _ => Err(WyrdError::OriginRefused {
            message: "the request's Origin is not this Wyrd deployment's origin".to_owned(),
            details: serde_json::json!({}),
        }),
    }
}

/// `Set-Cookie` for a browser cookie on `origin`: host-only, HttpOnly,
/// SameSite=Lax on `path`, Secure except for plain HTTP to a loopback host
/// (the local development exception), living `max_age_seconds`.
///
/// # Panics
/// Never: every component is a header-safe ASCII token by construction.
#[must_use]
pub fn cookie_header(
    origin: &Url,
    name: &str,
    value: &str,
    path: &str,
    max_age_seconds: u64,
) -> HeaderValue {
    let loopback_http = origin.scheme() == "http" && is_loopback_origin(origin);
    let secure = if loopback_http { "" } else { "; Secure" };
    HeaderValue::from_str(&format!(
        "{name}={value}; Path={path}; Max-Age={max_age_seconds}; HttpOnly; SameSite=Lax{secure}"
    ))
    .expect("invariant: cookie components are header-safe ASCII")
}

/// `Set-Cookie` that installs a tenant's new session cookie.
#[must_use]
pub fn set_session_cookie(origin: &Url, tenant: &TenantSlug, cookie: &SecretString) -> HeaderValue {
    cookie_header(
        origin,
        &format!("{SESSION_COOKIE_PREFIX}{tenant}"),
        cookie.expose_secret(),
        "/",
        BROWSER_SESSION_TTL.as_secs(),
    )
}

/// `Set-Cookie` that removes the session cookie under `label`.
#[must_use]
pub fn clear_session_cookie(origin: &Url, label: &str) -> HeaderValue {
    cookie_header(
        origin,
        &format!("{SESSION_COOKIE_PREFIX}{label}"),
        "",
        "/",
        0,
    )
}

/// Build the tenant browser-session owner over `auth` and `outbox`.
///
/// # Errors
/// Returns `WYRD_SPEC_500_INTERNAL` when no signing key or human-connection
/// owner is configured.
pub fn browser_sessions(
    auth: &ServerAuth,
    outbox: &Arc<ScribeOutbox>,
) -> Result<BrowserSessions, WyrdError> {
    let issuer = auth.tenant_issuer(outbox).ok_or_else(auth_not_configured)?;
    let connections = auth
        .human_connections
        .clone()
        .ok_or_else(auth_not_configured)?;
    Ok(BrowserSessions::new(issuer, connections))
}

/// Build the platform session owner over `postgres`, `auth`, and `outbox`.
///
/// # Errors
/// Returns `WYRD_SPEC_500_INTERNAL` when the platform plane or the signing
/// key is not configured.
pub fn platform_sessions(
    postgres: &ServerPostgres,
    auth: &ServerAuth,
    outbox: &Arc<ScribeOutbox>,
) -> Result<PlatformSessions, WyrdError> {
    let pool = postgres.operator_pool().ok_or_else(auth_not_configured)?;
    let key = auth.issuing_key.clone().ok_or_else(auth_not_configured)?;
    Ok(PlatformSessions::new(pool, key, Arc::clone(outbox) as _))
}
