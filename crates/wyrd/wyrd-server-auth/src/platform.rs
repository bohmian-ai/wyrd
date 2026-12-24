//! Platform-control-plane authentication.
//!
//! A platform request presents a platform **session token**, never credential
//! material: the credential is exchanged once and the token carries every
//! request after that, so no served surface reads a secret, a lookup prefix, or
//! a credential record. The token arrives on `X-Wyrd-Access-Token`, the one
//! header every Wyrd plane authenticates on; the caller's own `Authorization`
//! header belongs to the calling application and is never read here.
//!
//! The header does not separate the planes — any client can set any header.
//! What separates them is the scope marker `verify_platform` requires and the
//! extractor a route declares: a tenant access token carries the wrong scope
//! and is refused here, and a platform session produces no tenant so it cannot
//! satisfy [`Caller`](crate::Caller).

use std::sync::Arc;

use http::HeaderMap;
use secrecy::{ExposeSecret, SecretString};
use uuid::Uuid;
use wyrd_auth::platform_sessions::{
    PlatformBrowserSession, PlatformSessionError, PlatformSessions,
};
use wyrd_runtime::{AuthContext, Permission, PermissionSet, PlatformPrincipal, PrincipalId};
use wyrd_spec::auth::PrincipalKindTag;
use wyrd_spec::error::WyrdError;
use wyrd_spec::request_id::RequestId;
use wyrd_sql::OperatorPool;
use wyrd_sql::queries::platform::principal_grants::platform_grant_for_principal;

use crate::cookies::{platform_cookie, require_same_origin};
use crate::errors::internal_failure;
use crate::state::AuthHandles;
use crate::token::WYRD_ACCESS_TOKEN_HEADER;

/// An authenticated platform-control-plane caller.
///
/// Holds no tenant, because a platform principal has none. Handlers reach the
/// tenant directory through the operator boundary and never through row-level
/// security, which is exactly the separation this type makes unrepresentable to
/// violate.
#[derive(Debug, Clone)]
pub struct PlatformCaller {
    /// The authenticated identity, always the platform variant.
    pub context: AuthContext,
    /// Credential that minted the presented session, carried into audit so an
    /// operation is traceable to the credential as well as the identity.
    ///
    /// `None` when the session came from federated login, where the caller
    /// presented an identity rather than a credential. Audit records the
    /// principal either way; only the credential column is left empty.
    pub credential_id: Option<Uuid>,
    /// The platform browser session the request presented, when it was
    /// authenticated by the platform console cookie rather than a platform
    /// token.
    pub browser: Option<PlatformBrowserSession>,
    /// Request correlator for audit and response headers.
    pub request_id: RequestId,
}

impl PlatformCaller {
    /// The authenticated platform principal id, for audit attribution.
    #[must_use]
    pub fn principal_id(&self) -> PrincipalId {
        self.context.principal_id()
    }

    /// Refuse a destructive operation from a platform browser session that
    /// holds no fresh human proof.
    ///
    /// A platform token is the separate CLI/API channel and passes; a browser
    /// session passes only within the shared five-minute window after its
    /// sign-in or its own principal's re-authentication.
    ///
    /// # Errors
    /// Returns `WYRD_AUTH_403_RECENT_LOGIN_REQUIRED` for a browser session
    /// without fresh proof.
    pub fn require_recent_proof(&self) -> Result<(), WyrdError> {
        match &self.browser {
            Some(session) if !session.view.recent => Err(WyrdError::RecentLoginRequired {
                message: "re-authenticate before this platform change".to_owned(),
                details: serde_json::json!({ "plane": "platform" }),
            }),
            _ => Ok(()),
        }
    }

    /// Refuse a platform browser session an operation reserved for headless
    /// administration: deployment key maintenance, tenant administrator
    /// recovery, and anything that answers with a bootstrap credential.
    ///
    /// Fresh proof does not lift this. The operator uses the separately held
    /// platform credential through the CLI or API instead.
    ///
    /// # Errors
    /// Returns `WYRD_PERMISSION_403_DENIED_RBAC` for a browser session.
    pub fn require_headless(&self) -> Result<(), WyrdError> {
        if self.browser.is_none() {
            return Ok(());
        }
        Err(WyrdError::PermissionDeniedRbac {
            message: "this operation is not available to browser sessions; use the platform \
                      credential through the CLI or API"
                .to_owned(),
            details: serde_json::json!({ "plane": "platform", "reason": "headless_only" }),
        })
    }

    /// Authenticate one platform-plane request from `headers` (bearer token or
    /// platform console cookie) and resolve its granted permissions.
    ///
    /// The session token is verified and confirmed against the store *before*
    /// any grant is read, so a stale or retired session never reaches the
    /// permission lookup. A missing operator pool, verifier, or issuing key is
    /// a deployment fault rather than a caller fault and is reported as
    /// internal, while every credential-shaped failure collapses into one
    /// indistinguishable unauthenticated refusal.
    ///
    /// # Errors
    /// Returns [`WyrdError::Unauthenticated`] when the request carries no
    /// valid platform token or browser session, [`WyrdError::OriginRefused`]
    /// for a foreign cookie mutation, [`WyrdError::AuthVerifyUnavailable`]
    /// when browser session lookup fails, and [`WyrdError::Internal`] when the
    /// platform control plane is not configured or grant lookup fails.
    pub async fn authenticate(
        handles: &AuthHandles,
        headers: &HeaderMap,
        is_safe_method: bool,
        request_id: RequestId,
    ) -> Result<Self, WyrdError> {
        let Some(pool) = handles.postgres().operator_pool() else {
            return Err(WyrdError::Internal {
                message: "platform control plane is not configured".to_owned(),
                details: serde_json::json!({ "plane": "platform" }),
            });
        };
        let Some(token) = extract_platform_token(headers) else {
            return authenticate_browser(handles, headers, is_safe_method, &pool, request_id).await;
        };
        let Some(verifier) = handles.token_verifier.clone() else {
            return Err(WyrdError::Internal {
                message: "token verification is not configured".to_owned(),
                details: serde_json::json!({ "plane": "platform" }),
            });
        };
        let Some(issuing_key) = handles.issuing_key.clone() else {
            return Err(WyrdError::Internal {
                message: "platform session issuance is not configured".to_owned(),
                details: serde_json::json!({ "plane": "platform" }),
            });
        };

        let Ok(claims) = verifier.verify_platform(token.expose_secret()) else {
            return Err(unauthenticated());
        };
        let sessions =
            PlatformSessions::new(pool.clone(), issuing_key, Arc::clone(handles.outbox()) as _);
        let session = match sessions.confirm(&claims).await {
            Ok(session) => session,
            Err(PlatformSessionError::Invalid) => return Err(unauthenticated()),
            Err(error) => {
                return Err(internal_failure(
                    "platform session verification failed",
                    &error,
                ));
            }
        };
        let principal_id = session.principal_id;
        let effective_permissions =
            resolve_grant(&pool, principal_id, session.principal_kind).await?;

        Ok(Self {
            context: AuthContext::from(
                PlatformPrincipal::new(principal_id, session.principal_kind, effective_permissions)
                    .with_credential_id(session.credential_id),
            ),
            credential_id: session.credential_id,
            browser: None,
            request_id,
        })
    }
}

/// Authenticate a platform request by its platform console cookie.
async fn authenticate_browser(
    handles: &AuthHandles,
    headers: &HeaderMap,
    is_safe_method: bool,
    pool: &OperatorPool,
    request_id: RequestId,
) -> Result<PlatformCaller, WyrdError> {
    let Some(cookie) = platform_cookie(headers) else {
        return Err(unauthenticated());
    };
    let Some(issuing_key) = handles.issuing_key.clone() else {
        return Err(WyrdError::Internal {
            message: "platform session issuance is not configured".to_owned(),
            details: serde_json::json!({ "plane": "platform" }),
        });
    };
    if !is_safe_method {
        require_same_origin(headers, &handles.public_origin)?;
    }
    let sessions =
        PlatformSessions::new(pool.clone(), issuing_key, Arc::clone(handles.outbox()) as _);
    let session = match sessions.resolve_browser(cookie).await {
        Ok(session) => session,
        Err(PlatformSessionError::Invalid) => return Err(unauthenticated()),
        Err(error) => {
            tracing::warn!(%error, "platform browser session could not be resolved");
            return Err(WyrdError::AuthVerifyUnavailable {
                message: "platform sessions are unavailable".to_owned(),
                details: serde_json::json!({ "plane": "platform" }),
            });
        }
    };
    let effective_permissions =
        resolve_grant(pool, session.principal_id, session.principal_kind).await?;
    Ok(PlatformCaller {
        context: AuthContext::from(PlatformPrincipal::new(
            session.principal_id,
            session.principal_kind,
            effective_permissions,
        )),
        credential_id: None,
        browser: Some(session),
        request_id,
    })
}

/// Read a platform session token from `X-Wyrd-Access-Token`.
///
/// Every malformed or missing case yields `None`, which the caller renders as
/// the same unauthenticated error as an unknown credential, so header shape is
/// not an oracle either.
fn extract_platform_token(headers: &HeaderMap) -> Option<SecretString> {
    let raw = headers.get(WYRD_ACCESS_TOKEN_HEADER)?.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?;
    if token.is_empty() {
        return None;
    }
    Some(SecretString::from(token.to_owned()))
}

/// The single indistinguishable rejection for the platform plane.
fn unauthenticated() -> WyrdError {
    WyrdError::Unauthenticated {
        message: "invalid platform session".to_owned(),
        details: serde_json::json!({ "plane": "platform" }),
    }
}

/// Resolve a verified platform principal's granted permissions.
///
/// Tenant administrator recovery and platform credential administration
/// belong to the deployment root alone, so a human's stored grant is read
/// without them: one persisted before they were withdrawn from the ordinary
/// administrator grant confers neither. The kind only narrows a grant here;
/// it never adds to one.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the grant cannot be read or decoded.
async fn resolve_grant(
    pool: &OperatorPool,
    principal_id: PrincipalId,
    kind: PrincipalKindTag,
) -> Result<PermissionSet, WyrdError> {
    let stored = platform_grant_for_principal(pool, principal_id.as_uuid())
        .await
        .map_err(|error| internal_failure("platform grant lookup failed", &error))?;
    let Some(stored) = stored else {
        return Ok(PermissionSet::new());
    };
    let permissions: Vec<Permission> = serde_json::from_value(stored)
        .map_err(|error| internal_failure("platform grant permissions are corrupt", &error))?;
    let withheld = [
        Permission::tenant_recover_admin(),
        Permission::platform_credential_write(),
    ];
    let mut set = PermissionSet::new();
    for permission in permissions {
        if kind == PrincipalKindTag::GlobalAdmin || !withheld.contains(&permission) {
            set.insert(permission);
        }
    }
    Ok(set)
}

/// Token extraction and the caller shape the authenticator hands a handler.
#[cfg(test)]
mod tests {
    use http::HeaderMap;
    use secrecy::ExposeSecret;
    use uuid::Uuid;
    use wyrd_runtime::{AuthContext, PermissionSet, PlatformPrincipal, PrincipalId};

    use super::{PlatformCaller, extract_platform_token};

    /// Build a platform caller for shape assertions.
    fn caller() -> PlatformCaller {
        PlatformCaller {
            context: AuthContext::from(PlatformPrincipal::new(
                PrincipalId::new(Uuid::now_v7()),
                wyrd_spec::auth::PrincipalKindTag::GlobalAdmin,
                PermissionSet::new(),
            )),
            credential_id: Some(Uuid::now_v7()),
            browser: None,
            request_id: wyrd_spec::request_id::RequestId::parse(&Uuid::now_v7().to_string())
                .expect("generated UUIDv7 is a valid request id"),
        }
    }

    #[test]
    fn bearer_session_token_is_extracted() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-wyrd-access-token",
            "Bearer header.payload.sig".parse().expect("valid header"),
        );

        let extracted = extract_platform_token(&headers).expect("token is present");

        assert_eq!(extracted.expose_secret(), "header.payload.sig");
    }

    #[test]
    fn malformed_headers_yield_no_token() {
        for value in ["", "Bearer ", "Basic abc", "header.payload.sig"] {
            let mut headers = HeaderMap::new();
            if !value.is_empty() {
                headers.insert("x-wyrd-access-token", value.parse().expect("valid header"));
            }
            assert!(
                extract_platform_token(&headers).is_none(),
                "{value:?} must not resolve to a session token"
            );
        }
    }

    #[test]
    fn an_applications_own_authorization_header_is_never_read() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            "Bearer the.applications.own.token"
                .parse()
                .expect("valid header"),
        );
        headers.insert(
            "x-wyrd-access-token",
            "Bearer the.wyrd.session".parse().expect("valid header"),
        );

        let extracted = extract_platform_token(&headers).expect("the Wyrd header is read");

        assert_eq!(extracted.expose_secret(), "the.wyrd.session");
    }

    #[test]
    fn authorization_alone_yields_no_token() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            "Bearer a.platform.session".parse().expect("valid header"),
        );

        assert!(
            extract_platform_token(&headers).is_none(),
            "a token on Authorization must not authenticate a platform request"
        );
    }

    #[test]
    fn platform_caller_exposes_no_tenant() {
        let caller = caller();

        assert_eq!(caller.context.tenant_id(), None);
        assert!(caller.context.tenant().is_none());
    }

    #[test]
    fn a_caller_carries_a_credential_only_when_one_minted_its_session() {
        let federated = PlatformCaller {
            credential_id: None,
            ..caller()
        };
        let from_credential = caller();

        assert!(
            from_credential.credential_id.is_some(),
            "a credential-minted session names the credential audit must record"
        );
        assert!(
            federated.credential_id.is_none(),
            "a federated session names no credential, because none was presented"
        );
    }
}
