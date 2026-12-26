//! Rust-owned opaque browser sessions.
//!
//! A browser session is a random identifier carried only in a host-only
//! HttpOnly cookie as `{tenant}.{secret}`. The tenant prefix only routes the
//! lookup; the SHA-256 of the whole value under tenant RLS is the authority,
//! so a cookie cannot name another tenant's row. [`BrowserSessions`] creates
//! sessions from a completed provider sign-in (the common callback) or password
//! sign-in/signup, resolves one on every
//! request ([`BrowserSessions::resolve`]) by re-checking the exact human
//! connection revision or password/social anchor and re-resolving the
//! principal's current authority, and revokes one at logout
//! ([`BrowserSessions::logout`]). Sessions end twelve absolute hours after
//! creation and never slide. No API key, provider token, access token or
//! refresh token is ever stored or returned.

use std::time::Duration;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use rand::RngCore as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;
use url::Url;
use wyrd_auth_verify::VerifiedToken;
use wyrd_runtime::{Action, PermissionSet, Resource};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{
    AbsoluteUrl, Attribution, BrowserCredential, BrowserSessionView, LoginInitiation, Sha256Hex,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::TenantSlug;
use wyrd_spec::vala::api::AuditOutcome;
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::{
    BrowserSessionAuthority, LiveBrowserSession, human_connection_is_active,
    insert_browser_session, live_browser_session, local_username, revoke_browser_session,
};
use wyrd_sql::row_types::auth::HumanLoginAnchor;

use crate::audit::{LOGIN_OPERATION, principal_event};
use crate::connections::HumanConnections;
use crate::error::store_error;
use crate::issuance::{IssuanceError, TenantGrant, TenantTokenIssuer, VerifiedSignIn};

/// Absolute lifetime of a browser session; it never slides.
pub const BROWSER_SESSION_TTL: Duration = Duration::from_hours(12);

/// A browser session resolved for one request.
#[derive(Debug, Clone)]
pub struct BrowserSession {
    /// The principal's current authority, as a bearer token for the same
    /// principal and credential would verify.
    pub verified: VerifiedToken,
    /// How the session was created.
    pub credential: BrowserCredential,
    /// The session's absolute expiry.
    pub expires_at: DateTime<Utc>,
    /// Whether this is recent human sign-in proof: a password or provider
    /// session created in the last five minutes. A recovery session never is.
    pub recent: bool,
    /// The human authentication the session was created through: a local
    /// password revision or a provider connection revision. `None` for a
    /// recovery session, which is never human sign-in proof.
    pub anchor: Option<HumanLoginAnchor>,
    /// Whether the workspace is being deleted, which leaves the session only
    /// the recovery routes.
    pub deleting: bool,
}

/// A session just created, with the cookie value returned exactly once.
pub struct CreatedBrowserSession {
    /// The cookie value `{tenant}.{secret}`; only its SHA-256 is stored.
    pub cookie: SecretString,
    /// The new session, resolved.
    pub session: BrowserSession,
}

impl std::fmt::Debug for CreatedBrowserSession {
    /// Formats the resolved session and omits the cookie value, so logging a
    /// created session never discloses the only copy of its secret.
    ///
    /// # Errors
    /// Returns the formatter's own error when writing to it fails.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreatedBrowserSession")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

/// A provider sign-in begun for one browser.
pub struct BegunBrowserLogin {
    /// The provider authorization URL to send the browser to.
    pub authorization_url: AbsoluteUrl,
    /// The login-transaction binding the browser must present at the
    /// callback; only its SHA-256 is stored.
    pub binding: SecretString,
}

impl std::fmt::Debug for BegunBrowserLogin {
    /// Formats the provider authorization URL and omits the login-transaction
    /// binding, which only the browser may hold.
    ///
    /// # Errors
    /// Returns the formatter's own error when writing to it fails.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BegunBrowserLogin")
            .field("authorization_url", &self.authorization_url)
            .finish_non_exhaustive()
    }
}

/// The browser-session owner over the tenant issuer and the human-connection
/// owner's store.
#[derive(Clone)]
pub struct BrowserSessions {
    /// Resolves the principal's current authority on every request.
    pub(crate) issuer: TenantTokenIssuer,
    /// Begins provider logins and supplies the runtime store.
    pub(crate) connections: HumanConnections,
}

impl std::fmt::Debug for BrowserSessions {
    /// Formats only the type name; the issuer's signing key and the store
    /// handles it composes are never written.
    ///
    /// # Errors
    /// Returns the formatter's own error when writing to it fails.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserSessions").finish_non_exhaustive()
    }
}

impl BrowserSessions {
    /// Build the owner over the tenant issuer and human-connection owner.
    #[must_use]
    pub fn new(issuer: TenantTokenIssuer, connections: HumanConnections) -> Self {
        Self {
            issuer,
            connections,
        }
    }

    /// Begin a provider sign-in for `tenant_route_key` from the browser that
    /// will hold the returned login-transaction binding.
    ///
    /// A fresh random binding is generated and only its SHA-256 is bound to
    /// the login state ([`HumanConnections::begin_bound`]); the callback
    /// requires the browser to present the binding before any provider IO,
    /// so a provider redirect replayed into another browser completes
    /// nothing. The redirect URI is the callback on `origin`. Nothing is
    /// audited: initiation evaluates no principal permission.
    ///
    /// The login state commits before the binding reaches the browser. When
    /// that response is lost the state simply expires unused; the browser
    /// begins a new sign-in, which binds fresh state.
    ///
    /// # Errors
    /// Returns the refusals of [`HumanConnections::begin_bound`]: the one
    /// generic [`WyrdError::InvalidToken`] for an unknown tenant or one
    /// without an Active connection, and the provider and store
    /// unavailability errors.
    pub async fn begin(
        &self,
        tenant_route_key: &TenantSlug,
        origin: &Url,
    ) -> Result<BegunBrowserLogin, WyrdError> {
        let binding = SecretString::from(random_secret());
        let authorization_url = self
            .connections
            .begin_bound(
                tenant_route_key,
                LoginInitiation::Browser(Sha256Hex::digest(binding.expose_secret().as_bytes())),
                origin,
            )
            .await?;
        Ok(BegunBrowserLogin {
            authorization_url,
            binding,
        })
    }

    /// Resolve the session a cookie value names for one request.
    ///
    /// The value's tenant prefix opens that tenant's RLS transaction, where
    /// the value's SHA-256 must name an unexpired, unrevoked session. A human
    /// session's exact connection revision must still be the tenant's Active
    /// connection; a recovery session's API key must still be unrevoked,
    /// unexpired and its principal's. The principal's current authority is
    /// then resolved through the tenant issuer — with exactly the grant the
    /// session was created through, so a recovery session never widens into
    /// other authority — refusing an inactive tenant or principal. Nothing is
    /// written: resolution neither extends the session nor records activity.
    ///
    /// # Errors
    /// Returns [`WyrdError::InvalidToken`] for a malformed, unknown, expired,
    /// revoked, or other tenant's value and for a session whose connection or
    /// key is no longer valid; [`WyrdError::CredentialRevoked`] for an
    /// inactive principal or tenant; [`WyrdError::WorkspaceDeleting`] for a
    /// workspace being deleted; and [`WyrdError::AuthVerifyUnavailable`] when
    /// the store fails.
    pub async fn resolve(&self, cookie: &str) -> Result<BrowserSession, WyrdError> {
        let session = self.resolve_recovering(cookie).await?;
        if session.deleting {
            return Err(WyrdError::WorkspaceDeleting {
                message: "this workspace is being deleted and does no other work; an \
                          administrator can restore it until its recovery ends"
                    .to_owned(),
                details: json!({}),
            });
        }
        Ok(session)
    }

    /// [`Self::resolve`], also for a workspace being deleted. Only the
    /// workspace's deletion routes and the session listing may ask; the
    /// caller must confine a [`BrowserSession::deleting`] session to them.
    ///
    /// # Errors
    /// As [`Self::resolve`], less the deletion refusal.
    pub async fn resolve_recovering(&self, cookie: &str) -> Result<BrowserSession, WyrdError> {
        let (tenant, hash) = cookie_key(cookie)?;
        let mut conn = self
            .connections
            .postgres()
            .tenant_conn(tenant)
            .await
            .map_err(store_error)?;
        let live = live_browser_session(&mut conn, &hash)
            .await
            .map_err(store_error)?
            .ok_or_else(session_invalid)?;
        let session = self.authorize(&mut conn, live).await?;
        conn.commit().await.map_err(store_error)?;
        Ok(session)
    }

    /// Revoke the session a cookie value names for the tenant
    /// `tenant_route_key` selects, immediately and only that session; the API
    /// key or connection it was created through is untouched.
    ///
    /// The value's tenant must be the one the tenant directory names
    /// `tenant_route_key` before any revocation opens, so a value relabeled
    /// under another tenant's cookie revokes nothing. The directory read is
    /// status-independent and grants no admission: a suspended tenant's
    /// session is still revoked, so it stays dead when the tenant resumes. A malformed, unknown, mismatching or
    /// already revoked value revokes nothing and is not an error, so logout
    /// always clears the browser's cookie. Revocation commits before the
    /// cleared cookie reaches the browser; when that response is lost, the
    /// browser still presents a value that no longer resolves, and repeating
    /// the logout is safe.
    ///
    /// # Errors
    /// Returns [`WyrdError::AuthVerifyUnavailable`] when the store fails.
    pub async fn logout(
        &self,
        tenant_route_key: &TenantSlug,
        cookie: &str,
    ) -> Result<(), WyrdError> {
        let Ok((tenant, hash)) = cookie_key(cookie) else {
            return Ok(());
        };
        let postgres = self.connections.postgres();
        let named = postgres
            .tenant_directory_entry(tenant)
            .await
            .map_err(store_error)?;
        if named.is_none_or(|(slug, _)| &slug != tenant_route_key) {
            tracing::info!("logout cookie does not belong to the selected tenant");
            return Ok(());
        }
        let mut conn = postgres.tenant_conn(tenant).await.map_err(store_error)?;
        revoke_browser_session(&mut conn, &hash)
            .await
            .map_err(store_error)?;
        conn.commit().await.map_err(store_error)
    }

    /// The safe metadata of a resolved session, with the tenant's route key
    /// and display name from the tenant directory and the principal's local
    /// username, when it has one.
    ///
    /// # Errors
    /// Returns [`WyrdError::InvalidToken`] when the tenant is no longer in the
    /// directory, and [`WyrdError::AuthVerifyUnavailable`] when the read fails.
    pub async fn view(&self, session: &BrowserSession) -> Result<BrowserSessionView, WyrdError> {
        let principal = &session.verified.principal;
        let (tenant, tenant_name) = self
            .connections
            .postgres()
            .tenant_directory_entry(principal.tenant_id)
            .await
            .map_err(store_error)?
            .ok_or_else(session_invalid)?;
        let mut conn = self
            .connections
            .postgres()
            .tenant_conn(principal.tenant_id)
            .await
            .map_err(store_error)?;
        let username = local_username(&mut conn, principal.id.as_uuid())
            .await
            .map_err(store_error)?;
        conn.commit().await.map_err(store_error)?;
        Ok(BrowserSessionView {
            tenant,
            tenant_id: principal.tenant_id,
            tenant_name,
            principal_id: principal.id,
            username,
            principal_kind: principal.kind.tag(),
            credential: session.credential,
            permissions: permission_names(
                &principal
                    .effective_permissions
                    .flatten()
                    .unwrap_or_default(),
            ),
            hosted_billing: false,
            deleting: session.deleting,
            expires_at: session.expires_at,
        })
    }

    /// Re-check a live session's authority and resolve its principal.
    ///
    /// # Errors
    /// As [`Self::resolve`] after the lookup.
    async fn authorize(
        &self,
        conn: &mut TenantConn<'_>,
        live: LiveBrowserSession,
    ) -> Result<BrowserSession, WyrdError> {
        let (grant, credential) = match live.authority {
            BrowserSessionAuthority::Connection(binding) => {
                if !human_connection_is_active(
                    conn,
                    binding.connection_id,
                    binding.connection_revision,
                )
                .await
                .map_err(store_error)?
                {
                    return Err(IssuanceError::ConnectionInactive.into());
                }
                (TenantGrant::OidcLogin, BrowserCredential::Sso)
            }
            // API-key browser sessions are retired; existing rows fail closed.
            BrowserSessionAuthority::ApiKey(_) => return Err(session_invalid()),
            // The lookup already required this revision to be the User's
            // current one.
            BrowserSessionAuthority::Password(_) => {
                (TenantGrant::PasswordLogin, BrowserCredential::Password)
            }
            BrowserSessionAuthority::Social(_) => {
                (TenantGrant::OidcLogin, BrowserCredential::Social)
            }
        };
        let (password, social) = match live.authority {
            BrowserSessionAuthority::Password(_) => (true, None),
            BrowserSessionAuthority::Social(anchor) => (false, Some(anchor)),
            BrowserSessionAuthority::Connection(_) => (false, None),
            BrowserSessionAuthority::ApiKey(_) => return Err(session_invalid()),
        };
        if !self.issuer.method_still_offered(password, social).await? {
            return Err(IssuanceError::ConnectionInactive.into());
        }
        let VerifiedSignIn { token, deleting } = self
            .issuer
            .verify_sign_in(conn, live.principal_id, grant)
            .await?;
        Ok(BrowserSession {
            verified: token,
            deleting,
            credential,
            expires_at: live.expires_at,
            recent: live.recent && credential != BrowserCredential::ApiKey,
            anchor: live.authority.human_anchor(),
        })
    }

    /// Stage the allowed `auth.login` event for a session just created.
    pub(crate) fn stage_login(&self, session: &BrowserSession, request_id: &str) {
        let principal = &session.verified.principal;
        self.issuer.audit().stage(
            principal.tenant_id,
            principal_event(
                request_id,
                LOGIN_OPERATION,
                Attribution::direct(principal.id),
                principal.kind.tag(),
                None,
                AuditOutcome::Allowed,
            ),
        );
    }
}

/// Store a new session for `sign_in`'s principal created through
/// `authority` on `conn`, and return it with its cookie value.
///
/// The caller commits `conn`; nothing is visible until it does. A password
/// or social session is refused at the insert while the tenant requires
/// company SSO, so a completion that passed its earlier method check while a
/// policy change committed still creates nothing, and the caller's rollback
/// undoes any User it provisioned.
///
/// # Errors
/// Returns [`WyrdError::MethodUnavailable`] for a password or social session
/// while company SSO is required, and [`WyrdError::AuthVerifyUnavailable`]
/// when the insert fails.
pub(crate) async fn create_session(
    conn: &mut TenantConn<'_>,
    sign_in: VerifiedSignIn,
    authority: BrowserSessionAuthority,
) -> Result<CreatedBrowserSession, WyrdError> {
    let VerifiedSignIn {
        token: verified,
        deleting,
    } = sign_in;
    let tenant = conn.data_tenant_id();
    let cookie = SecretString::from(format!("{tenant}.{}", random_secret()));
    let expires_at = insert_browser_session(
        conn,
        &Sha256Hex::digest(cookie.expose_secret().as_bytes()),
        verified.principal.id.as_uuid(),
        authority,
        BROWSER_SESSION_TTL,
    )
    .await
    .map_err(store_error)?
    .ok_or_else(|| WyrdError::MethodUnavailable {
        message: "this workspace requires company SSO; sign in through your company".to_owned(),
        details: json!({ "reason": "method_unavailable" }),
    })?;
    let credential = match authority {
        BrowserSessionAuthority::Connection(_) => BrowserCredential::Sso,
        BrowserSessionAuthority::ApiKey(_) => BrowserCredential::ApiKey,
        BrowserSessionAuthority::Password(_) => BrowserCredential::Password,
        BrowserSessionAuthority::Social(_) => BrowserCredential::Social,
    };
    Ok(CreatedBrowserSession {
        cookie,
        session: BrowserSession {
            verified,
            credential,
            expires_at,
            recent: credential != BrowserCredential::ApiKey,
            anchor: authority.human_anchor(),
            deleting,
        },
    })
}

/// The tenant a cookie value routes to and the digest that names its row.
///
/// # Errors
/// Returns the invalid-session refusal for a value with no tenant prefix.
fn cookie_key(cookie: &str) -> Result<(DataTenantId, Sha256Hex), WyrdError> {
    let tenant = cookie
        .split_once('.')
        .and_then(|(tenant, _)| tenant.parse::<DataTenantId>().ok())
        .ok_or_else(session_invalid)?;
    Ok((tenant, Sha256Hex::digest(cookie.as_bytes())))
}

/// The `resource:action` names of a permission set, with composite resources
/// and actions expanded to their members.
pub fn permission_names(permissions: &PermissionSet) -> Vec<String> {
    /// The single resources a resource names.
    fn resources(resource: &Resource) -> Vec<&'static str> {
        match resource {
            Resource::AnyOf(members) => members.iter().flat_map(resources).collect(),
            single => single.as_str().into_iter().collect(),
        }
    }
    /// The single actions an action names.
    fn actions(action: &Action) -> Vec<&'static str> {
        match action {
            Action::AnyOf(members) => members.iter().flat_map(actions).collect(),
            single => single.as_str().into_iter().collect(),
        }
    }
    let mut names = permissions
        .iter()
        .flat_map(|permission| {
            let actions = actions(&permission.action);
            resources(&permission.resource)
                .into_iter()
                .flat_map(move |resource| {
                    actions
                        .clone()
                        .into_iter()
                        .map(move |action| format!("{resource}:{action}"))
                })
        })
        .collect::<Vec<_>>();
    names.sort_unstable();
    names.dedup();
    names
}

/// A fresh unguessable secret: 32 random bytes, base64url without padding.
pub fn random_secret() -> String {
    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The one refusal for a session that does not resolve, so a malformed,
/// unknown, expired, revoked, and other tenant's value are indistinguishable.
pub(crate) fn session_invalid() -> WyrdError {
    WyrdError::InvalidToken {
        message: "the browser session is missing, expired, or revoked; sign in again".to_owned(),
        details: json!({ "reason": "browser_session_invalid" }),
    }
}

/// Unit tests of the pure cookie-routing and permission-projection helpers;
/// store-backed session behavior is proven by the server's browser-session
/// integration tests.
#[cfg(test)]
mod tests {
    use wyrd_runtime::{Permission, PermissionSet};

    use super::{cookie_key, permission_names};

    /// Composite resources and actions expand to sorted, deduplicated
    /// `resource:action` names.
    ///
    /// # Panics
    /// Panics when the projection differs.
    #[test]
    fn permission_names_expand_composites() {
        let mut set = PermissionSet::new();
        for permission in ["cards:read", "cards:write", "users:read"] {
            set.insert(permission.parse::<Permission>().expect("permission parses"));
        }
        assert_eq!(
            permission_names(&set),
            ["cards:read", "cards:write", "users:read"]
        );
    }

    /// A value without a tenant prefix names no row.
    ///
    /// # Panics
    /// Panics when a malformed value is accepted.
    #[test]
    fn cookie_without_a_tenant_prefix_is_refused() {
        for value in ["", "no-dot", "not-a-uuid.secret"] {
            let error = cookie_key(value).expect_err("malformed value is refused");
            assert_eq!(error.code(), "WYRD_AUTH_401_INVALID_TOKEN");
        }
    }
}
