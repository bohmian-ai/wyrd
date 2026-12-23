//! Axum request extractors backed by [`AuthHandles`] via [`FromRef`].
//!
//! Each domain state (and root `AppState`) implements `FromRef<S> for AuthHandles`
//! so every handler extracts [`Caller`], [`PlatformCaller`],
//! [`AuthenticatedPrincipal`], [`PublicOrigin`], and [`RequestSource`]
//! without depending on `AppState` or coupling `wyrd-server-auth` to Axum.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use axum::extract::{ConnectInfo, FromRef, FromRequestParts};
use http::request::Parts;
use url::Url;
use wyrd_auth_verify::TokenAudience;
use wyrd_runtime::Principal;
use wyrd_server_auth::AuthHandles;
use wyrd_server_auth::token::verify_authenticated_principal;
use wyrd_spec::error::WyrdError;
use wyrd_spec::request_id::RequestId;

use crate::error::WyrdErrorResponse;

/// Read the per-request [`RequestId`] the request-id layer inserted.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the extension is missing.
pub fn request_id(parts: &Parts) -> Result<RequestId, WyrdErrorResponse> {
    parts.extensions.get::<RequestId>().cloned().ok_or_else(|| {
        WyrdErrorResponse::from(WyrdError::Internal {
            message: "missing RequestId extension".to_owned(),
            details: serde_json::json!({ "extension": "RequestId" }),
        })
    })
}

/// The deployment's configured public origin (`WYRD_PUBLIC_URL`), where
/// login redirects, callbacks and issuer metadata point and against which
/// browser mutations check `Origin` exactly.
#[derive(Debug, Clone)]
pub struct PublicOrigin(
    /// The shared origin as a URL with an empty path.
    pub Arc<Url>,
);

impl<S> FromRequestParts<S> for PublicOrigin
where
    AuthHandles: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    fn from_request_parts(
        _parts: &mut Parts,
        state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let handles = AuthHandles::from_ref(state);
        std::future::ready(Ok(Self(Arc::clone(&handles.public_origin))))
    }
}

/// The trusted source of the current request; `None` when it cannot be
/// determined.
#[derive(Debug, Clone, Copy)]
pub struct RequestSource(
    /// The derived source address.
    pub Option<IpAddr>,
);

impl<S> FromRequestParts<S> for RequestSource
where
    AuthHandles: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let handles = AuthHandles::from_ref(state);
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.ip());
        let source = handles.trusted_ingress.source(peer, &parts.headers);
        std::future::ready(Ok(Self(source)))
    }
}

/// Axum extractor wrapper around [`wyrd_server_auth::AuthenticatedPrincipal`].
#[derive(Debug, Clone)]
pub struct HttpPrincipal(
    /// The verified transport-independent principal.
    pub wyrd_server_auth::AuthenticatedPrincipal,
);

impl HttpPrincipal {
    /// Unwrap the inner transport-independent [`wyrd_server_auth::AuthenticatedPrincipal`].
    #[must_use]
    pub fn into_inner(self) -> wyrd_server_auth::AuthenticatedPrincipal {
        self.0
    }
}

impl Deref for HttpPrincipal {
    type Target = wyrd_server_auth::AuthenticatedPrincipal;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for HttpPrincipal {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl AsRef<wyrd_server_auth::AuthenticatedPrincipal> for HttpPrincipal {
    fn as_ref(&self) -> &wyrd_server_auth::AuthenticatedPrincipal {
        &self.0
    }
}

impl From<wyrd_server_auth::AuthenticatedPrincipal> for HttpPrincipal {
    fn from(inner: wyrd_server_auth::AuthenticatedPrincipal) -> Self {
        Self(inner)
    }
}

impl From<HttpPrincipal> for wyrd_server_auth::AuthenticatedPrincipal {
    fn from(value: HttpPrincipal) -> Self {
        value.0
    }
}

impl From<HttpPrincipal> for Principal {
    fn from(value: HttpPrincipal) -> Self {
        Principal::from(value.0)
    }
}

impl<S> FromRequestParts<S> for HttpPrincipal
where
    AuthHandles: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = WyrdErrorResponse;

    /// The principal the authentication layer already verified, or the
    /// request's own bearer verified and authorized here when no layer ran.
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        if let Some(principal) = parts
            .extensions
            .get::<wyrd_server_auth::AuthenticatedPrincipal>()
        {
            return Ok(Self(principal.clone()));
        }
        let handles = AuthHandles::from_ref(state);
        let bearer = verify_authenticated_principal(
            handles.token_verifier.as_deref(),
            &parts.headers,
            TokenAudience::Wyrd,
        )?;
        Ok(Self(
            bearer
                .authorize(&handles.authority, handles.postgres().wyrd())
                .await?,
        ))
    }
}

/// Axum extractor wrapper around [`wyrd_server_auth::Caller`].
#[derive(Debug, Clone)]
pub struct HttpCaller(
    /// The verified transport-independent tenant caller.
    pub wyrd_server_auth::Caller,
);

impl HttpCaller {
    /// Unwrap the inner transport-independent [`wyrd_server_auth::Caller`].
    #[must_use]
    pub fn into_inner(self) -> wyrd_server_auth::Caller {
        self.0
    }
}

impl Deref for HttpCaller {
    type Target = wyrd_server_auth::Caller;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for HttpCaller {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl AsRef<wyrd_server_auth::Caller> for HttpCaller {
    fn as_ref(&self) -> &wyrd_server_auth::Caller {
        &self.0
    }
}

impl From<wyrd_server_auth::Caller> for HttpCaller {
    fn from(inner: wyrd_server_auth::Caller) -> Self {
        Self(inner)
    }
}

impl From<HttpCaller> for wyrd_server_auth::Caller {
    fn from(value: HttpCaller) -> Self {
        value.0
    }
}

impl<S> FromRequestParts<S> for HttpCaller
where
    AuthHandles: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = WyrdErrorResponse;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let HttpPrincipal(principal) = HttpPrincipal::from_request_parts(parts, state).await?;
        let req_id = request_id(parts)?;
        Ok(Self(wyrd_server_auth::Caller::from_authenticated(
            &principal, req_id,
        )))
    }
}

/// Axum extractor wrapper around [`wyrd_server_auth::PlatformCaller`].
#[derive(Debug, Clone)]
pub struct HttpPlatformCaller(
    /// The verified transport-independent platform caller.
    pub wyrd_server_auth::PlatformCaller,
);

impl HttpPlatformCaller {
    /// Unwrap the inner transport-independent [`wyrd_server_auth::PlatformCaller`].
    #[must_use]
    pub fn into_inner(self) -> wyrd_server_auth::PlatformCaller {
        self.0
    }
}

impl Deref for HttpPlatformCaller {
    type Target = wyrd_server_auth::PlatformCaller;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for HttpPlatformCaller {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl AsRef<wyrd_server_auth::PlatformCaller> for HttpPlatformCaller {
    fn as_ref(&self) -> &wyrd_server_auth::PlatformCaller {
        &self.0
    }
}

impl From<wyrd_server_auth::PlatformCaller> for HttpPlatformCaller {
    fn from(inner: wyrd_server_auth::PlatformCaller) -> Self {
        Self(inner)
    }
}

impl From<HttpPlatformCaller> for wyrd_server_auth::PlatformCaller {
    fn from(value: HttpPlatformCaller) -> Self {
        value.0
    }
}

impl<S> FromRequestParts<S> for HttpPlatformCaller
where
    AuthHandles: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = WyrdErrorResponse;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let handles = AuthHandles::from_ref(state);
        let req_id = request_id(parts)?;
        let caller = wyrd_server_auth::PlatformCaller::authenticate(
            &handles,
            &parts.headers,
            parts.method.is_safe(),
            req_id,
        )
        .await?;
        Ok(Self(caller))
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::{ConnectInfo, FromRef, FromRequestParts};
    use axum::http::Request;
    use axum::http::request::Parts;
    use wyrd_auth_verify::{TokenPrincipalRef, VerifiedToken};
    use wyrd_runtime::permission::PermissionSet;
    use wyrd_runtime::{PrincipalId, PrincipalKind};
    use wyrd_server_auth::AuthHandles;
    use wyrd_server_auth::test_support::{admit_accounts, mint_test_user_jwt, test_auth_handles};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::PrincipalKindTag;
    use wyrd_spec::ids::CardUid;
    use wyrd_spec::request_id::RequestId;

    use super::{HttpCaller, HttpPrincipal, PublicOrigin, RequestSource};
    use crate::error::WyrdErrorResponse;

    fn request_parts(token: Option<&str>) -> Parts {
        let mut builder = Request::builder().uri("/v1/tenants/test-tenant-1/cards/upload/init");
        if let Some(token) = token {
            builder = builder.header("x-wyrd-access-token", format!("Bearer {token}"));
        }
        builder.body(()).expect("request builds").into_parts().0
    }

    fn assert_error_code(error: WyrdErrorResponse, code: &str) {
        assert_eq!(error.0.code(), code);
    }

    #[tokio::test]
    async fn caller_data_tenant_id_sourced_from_principal() {
        let tenant = DataTenantId::new_v7();
        let handles = test_auth_handles();
        let token = mint_test_user_jwt(&handles, tenant, chrono::Duration::minutes(5));
        let mut parts = request_parts(Some(&token));
        parts.extensions.insert(
            RequestId::parse(&uuid::Uuid::now_v7().to_string()).expect("request id parses"),
        );

        let HttpCaller(caller) = HttpCaller::from_request_parts(&mut parts, &handles)
            .await
            .expect("caller extracts");

        assert_eq!(caller.data_tenant_id, tenant);
        assert_eq!(caller.principal.tenant_id, tenant);
    }

    #[tokio::test]
    async fn extractor_passes_real_jwt() {
        let tenant = DataTenantId::new_v7();
        let handles = test_auth_handles();
        let token = mint_test_user_jwt(&handles, tenant, chrono::Duration::minutes(5));
        let mut parts = request_parts(Some(&token));

        let HttpPrincipal(extracted) = HttpPrincipal::from_request_parts(&mut parts, &handles)
            .await
            .expect("principal extracts");

        assert_eq!(extracted.principal().tenant_id, tenant);
    }

    #[tokio::test]
    async fn missing_header_returns_unauthenticated() {
        let handles = test_auth_handles();
        let mut parts = request_parts(None);

        let error = HttpPrincipal::from_request_parts(&mut parts, &handles)
            .await
            .expect_err("missing token fails");

        assert_error_code(error, "WYRD_AUTH_401_UNAUTHENTICATED");
    }

    /// Request state whose projection counts how often an extractor asks for
    /// the shared authentication bundle.
    struct CountingState {
        /// The real bundle every projection shares.
        handles: AuthHandles,
        /// Projections taken so far.
        extractions: AtomicUsize,
    }

    impl CountingState {
        /// Count projections of `handles` from zero.
        fn new(handles: AuthHandles) -> Self {
            Self {
                handles,
                extractions: AtomicUsize::new(0),
            }
        }

        /// Projections taken so far.
        fn extractions(&self) -> usize {
            self.extractions.load(Ordering::SeqCst)
        }
    }

    impl FromRef<CountingState> for AuthHandles {
        /// Count one projection and share the bundle.
        fn from_ref(state: &CountingState) -> Self {
            state.extractions.fetch_add(1, Ordering::SeqCst);
            state.handles.clone()
        }
    }

    /// A User principal in `tenant`, as an authentication layer stores it.
    fn stored_principal(tenant: DataTenantId) -> wyrd_server_auth::AuthenticatedPrincipal {
        wyrd_server_auth::AuthenticatedPrincipal::from_verified(Arc::new(VerifiedToken {
            principal: wyrd_runtime::Principal::new(
                PrincipalId::new(uuid::Uuid::now_v7()),
                PrincipalKind::User,
                tenant,
                PermissionSet::default(),
            ),
            permission_ceiling: None,
            delegation_chain: Vec::new(),
            exp: chrono::Utc::now() + chrono::Duration::minutes(5),
            iat: chrono::Utc::now(),
        }))
    }

    /// A principal the authentication layer stored is returned as is, without
    /// projecting the authentication bundle at all.
    #[tokio::test]
    async fn extension_hit_returns_stored_principal_without_extracting_handles() {
        let tenant = DataTenantId::new_v7();
        let state = CountingState::new(test_auth_handles());
        let stored = stored_principal(tenant);
        let request_id = RequestId::now_v7();
        let mut parts = request_parts(None);
        parts.extensions.insert(stored.clone());
        parts.extensions.insert(request_id.clone());

        let HttpPrincipal(extracted) = HttpPrincipal::from_request_parts(&mut parts, &state)
            .await
            .expect("extension hit bypasses verifier");
        let HttpCaller(caller) = HttpCaller::from_request_parts(&mut parts, &state)
            .await
            .expect("caller extracts from the stored principal");

        assert_eq!(extracted.principal().id, stored.principal().id);
        assert_eq!(extracted.principal().tenant_id, tenant);
        assert_eq!(caller.principal.id, stored.principal().id);
        assert_eq!(caller.data_tenant_id, tenant);
        assert_eq!(caller.request_id, request_id);
        assert_eq!(state.extractions(), 0);
    }

    /// A bearer no layer verified is verified here from one projection.
    #[tokio::test]
    async fn bearer_without_extension_extracts_handles_once() {
        let tenant = DataTenantId::new_v7();
        let handles = test_auth_handles();
        let token = mint_test_user_jwt(&handles, tenant, chrono::Duration::minutes(5));
        let state = CountingState::new(handles);
        let mut parts = request_parts(Some(&token));

        let HttpPrincipal(extracted) = HttpPrincipal::from_request_parts(&mut parts, &state)
            .await
            .expect("bearer verifies");

        assert_eq!(extracted.principal().tenant_id, tenant);
        assert_eq!(state.extractions(), 1);
    }

    /// The source comes from the configured trusted ingress and the origin
    /// from the configured public URL, shared rather than copied.
    #[tokio::test]
    async fn configured_ingress_and_public_origin_are_honored() {
        let mut handles = test_auth_handles();
        let auth = handles.auth_mut_for_test();
        auth.trusted_ingress = wyrd_server_auth::source::TrustedIngress::new(
            vec!["10.0.0.0/8".parse().expect("cidr parses")],
            http::HeaderName::from_static("cf-connecting-ip"),
        );
        auth.public_origin =
            Arc::new(url::Url::parse("https://wyrd.example.com").expect("origin parses"));
        let mut parts = request_parts(None);
        parts.headers.insert(
            "cf-connecting-ip",
            http::HeaderValue::from_static("198.51.100.7"),
        );
        parts
            .extensions
            .insert(ConnectInfo(SocketAddr::from(([10, 1, 2, 3], 443))));

        let Ok(RequestSource(source)) =
            RequestSource::from_request_parts(&mut parts, &handles).await;
        let Ok(PublicOrigin(origin)) = PublicOrigin::from_request_parts(&mut parts, &handles).await;

        assert_eq!(source, Some(std::net::IpAddr::from([198, 51, 100, 7])));
        assert_eq!(origin.as_str(), "https://wyrd.example.com/");
        assert!(Arc::ptr_eq(&origin, &handles.public_origin));
    }

    #[tokio::test]
    async fn authenticated_principal_preserves_verified_delegation_chain() {
        let tenant = DataTenantId::new_v7();
        let handles = test_auth_handles();
        let initiator = PrincipalId::new(uuid::Uuid::now_v7());
        let subject = PrincipalId::new(uuid::Uuid::now_v7());
        let token = mint_delegated_user_jwt(&handles, tenant, initiator, subject);
        let mut parts = request_parts(Some(&token));

        let HttpPrincipal(extracted) = HttpPrincipal::from_request_parts(&mut parts, &handles)
            .await
            .expect("delegated principal extracts");

        assert_eq!(extracted.principal().id, subject);
        assert_eq!(extracted.principal().tenant_id, tenant);
        let chain = extracted.delegation_chain();
        assert_eq!(chain.len(), 1, "one delegating actor is present");
        assert_eq!(chain[0].principal.id, initiator);
    }

    #[tokio::test]
    async fn malformed_header_returns_bad_token_format() {
        let handles = test_auth_handles();
        let mut parts = request_parts(Some("not-a-jwt"));

        let error = HttpPrincipal::from_request_parts(&mut parts, &handles)
            .await
            .expect_err("malformed token fails");

        assert_error_code(error, "WYRD_AUTH_400_BAD_TOKEN_FORMAT");
    }

    /// Mint a user token carrying a verified delegation chain.
    ///
    /// # Panics
    /// Panics when the token cannot be signed.
    fn mint_delegated_user_jwt(
        handles: &AuthHandles,
        tenant: DataTenantId,
        initiator: PrincipalId,
        subject: PrincipalId,
    ) -> String {
        admit_accounts(handles, tenant, &[subject], &[initiator]);
        let actor = wyrd_auth_verify::ActClaim {
            sub: initiator.to_string(),
            principal: TokenPrincipalRef {
                id: initiator,
                kind: PrincipalKindTag::Service,
                tenant_id: tenant,
            },
            workload_uid: CardUid::new(uuid::Uuid::now_v7().to_string())
                .expect("generated UUIDv7 is a valid CardUid"),
            cid: None,
            act: None,
        };
        handles
            .issuing_key
            .as_ref()
            .expect("test handles have issuing key")
            .issue_access_token(
                wyrd_auth_issue::AccessGrant {
                    principal: TokenPrincipalRef {
                        id: subject,
                        kind: PrincipalKindTag::User,
                        tenant_id: tenant,
                    },
                    permission_ceiling: None,
                    card_access: wyrd_spec::auth::CardAccess::Scoped { cards: Vec::new() },
                    workload_uid: None,
                    credential_id: None,
                    act: Some(Box::new(actor)),
                    audience: wyrd_spec::auth::TokenAudience::Wyrd,
                },
                chrono::Duration::minutes(5),
            )
            .expect("delegated jwt mints")
    }
}
