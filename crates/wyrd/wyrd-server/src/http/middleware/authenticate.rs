//! Require-authenticated middleware for Wyrd protected surfaces.

use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderValue, Method, Request, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use std::sync::Arc;

use secrecy::SecretString;
use wyrd_auth_verify::TokenAudience;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::TenantSlug;
use wyrd_spec::request_id::RequestId;

use crate::auth::browser::{
    browser_sessions, require_same_origin, select_session_cookie, session_cookies,
};
use crate::auth::exchange_api_key::api_key_invalid;
use crate::components::auth::AuthenticatedPrincipal;
use crate::components::auth::routes::TokenGrants;
use crate::components::auth::token_extract::{
    WYRD_ACCESS_TOKEN_HEADER, WYRD_API_KEY_HEADER, verify_authenticated_principal,
    workload_uid_header,
};
use crate::http::error::WyrdErrorResponse;
use crate::http::tenant_route;
use crate::state::AppState;

/// Reject unauthenticated requests before they reach protected handlers.
///
/// A `from_fn_with_state` layer modeled on `attach_request_id`: it verifies the
/// `wyrd`-audience access token carried in `X-Wyrd-Access-Token`, and on success inserts the
/// verified [`AuthenticatedPrincipal`](crate::components::auth::principal_extractor::AuthenticatedPrincipal) into request extensions before calling
/// `next`. On any failure it returns the mapped Wyrd error response immediately
/// and does not call `next`.
///
/// It reuses the same token-extract and error-mapping helpers as
/// [`AuthenticatedPrincipal`](crate::components::auth::principal_extractor::AuthenticatedPrincipal)'s extractor, so its `400`/`401`/`503` rejections
/// are identical by construction.
pub async fn require_authenticated(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    authenticate_on(&state, request, next, TokenAudience::Wyrd).await
}

/// Reject unauthenticated requests to the protected tenant `/v1` HTTP
/// surface, which alone also accepts a browser session.
///
/// Identical to [`require_authenticated`] for every request carrying
/// `X-Wyrd-Access-Token`, and for every request carrying no browser-session
/// cookie; otherwise see [`authenticate_browser_session`]. MCP, OTLP, platform
/// and gateway ingress keep their bearer-only layers.
pub async fn require_tenant_authenticated(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    authenticate_tenant_http(&state, request, next, TokenAudience::Wyrd).await
}

/// Reject unauthenticated requests to the Bifrost HTTP surface.
///
/// Identical to [`require_tenant_authenticated`] except that it also accepts
/// a `bifrost`-audience delegated token. It layers only the Bifrost and query
/// routers, which is what confines a Bifrost-bound token to Bifrost.
pub async fn require_bifrost_authenticated(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    authenticate_tenant_http(&state, request, next, TokenAudience::Bifrost).await
}

/// Authenticate a tenant `/v1` request by its bearer token or, without one,
/// by the single browser session matching the requested workspace.
///
/// An explicit `X-Wyrd-Access-Token` always takes the bearer path, and a
/// refused token never falls back to a cookie. When the route names a tenant
/// key (under `/v1/tenants/{tenantKey}/…`) or the shared permission catalog
/// names `?tenant=<key>`, cookie names are filtered before resolving any opaque
/// session value: unrelated workspace cookies are ignored, and duplicate
/// cookies for the requested workspace are refused. On fixed routes without a
/// workspace selector, more than one session cookie is refused rather than
/// choosing one. A request with no matching session cookie takes the bearer
/// path, so its refusal is unchanged.
async fn authenticate_tenant_http(
    state: &AppState,
    request: Request<Body>,
    next: Next,
    surface: TokenAudience,
) -> Response {
    if request.headers().contains_key(WYRD_ACCESS_TOKEN_HEADER) {
        return authenticate_on(state, request, next, surface).await;
    }
    let path = request
        .extensions()
        .get::<OriginalUri>()
        .map_or_else(|| request.uri().path(), |original| original.path());
    let mut catalog_selector = None;
    let selector = if path == "/v1/access/permissions" {
        let query_tenants: Vec<String> = request
            .uri()
            .query()
            .map(|query| {
                url::form_urlencoded::parse(query.as_bytes())
                    .filter(|(key, _)| key == "tenant")
                    .map(|(_, value)| value.into_owned())
                    .collect()
            })
            .unwrap_or_default();
        if query_tenants.len() > 1 {
            return WyrdErrorResponse(WyrdError::Validation {
                message: "send at most one ?tenant= query parameter".to_owned(),
                details: serde_json::json!({ "reason": "tenant_ambiguous" }),
            })
            .into_response();
        }
        if let Some(key) = query_tenants.into_iter().next() {
            let Ok(slug) = TenantSlug::new(key) else {
                return authenticate_on(state, request, next, surface).await;
            };
            catalog_selector = Some(crate::auth::browser::CatalogTenantSelector(slug.clone()));
            Some(slug)
        } else {
            if !session_cookies(request.headers()).is_empty() {
                return WyrdErrorResponse(WyrdError::Validation {
                    message: "cookie requests to the permission catalog require ?tenant=<key>"
                        .to_owned(),
                    details: serde_json::json!({ "reason": "tenant_required" }),
                })
                .into_response();
            }
            return authenticate_on(state, request, next, surface).await;
        }
    } else if let Some((key, _)) = tenant_route(path) {
        let Ok(slug) = TenantSlug::new(key) else {
            return authenticate_on(state, request, next, surface).await;
        };
        Some(slug)
    } else {
        None
    };
    let cookie = if let Some(slug) = selector {
        match select_session_cookie(request.headers(), &slug) {
            Ok(Some(cookie)) => cookie,
            Ok(None) => return authenticate_on(state, request, next, surface).await,
            Err(error) => return WyrdErrorResponse(error).into_response(),
        }
    } else {
        let mut cookies = session_cookies(request.headers());
        let Some((_, cookie)) = cookies.pop() else {
            return authenticate_on(state, request, next, surface).await;
        };
        if !cookies.is_empty() {
            return WyrdErrorResponse(WyrdError::Validation {
                message: "send exactly one browser-session cookie with a tenant API request"
                    .to_owned(),
                details: serde_json::json!({ "reason": "browser_session_ambiguous" }),
            })
            .into_response();
        }
        cookie
    };
    authenticate_browser_session(state, request, next, &cookie, catalog_selector).await
}

/// Authenticate a tenant `/v1` request by the one browser session it presents.
///
/// A request that may mutate (any method but `GET`, `HEAD` and `OPTIONS`)
/// must carry the deployment's exact public `Origin`. The session is then resolved
/// with the principal's current authority, never extending it, and the
/// principal is inserted exactly as a verified bearer's would be, so every
/// handler's permission checks and audit run unchanged.
async fn authenticate_browser_session(
    state: &AppState,
    mut request: Request<Body>,
    next: Next,
    cookie: &str,
    catalog_selector: Option<crate::auth::browser::CatalogTenantSelector>,
) -> Response {
    let safe = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if !safe && let Err(error) = require_same_origin(request.headers(), &state.auth.public_origin) {
        return WyrdErrorResponse(error).into_response();
    }
    let sessions = match browser_sessions(state) {
        Ok(sessions) => sessions,
        Err(rejection) => return rejection.into_response(),
    };
    match sessions.resolve(cookie).await {
        Ok(session) => {
            if session.recent {
                request
                    .extensions_mut()
                    .insert(crate::auth::browser::RecentHumanLogin(session.anchor));
            }
            if let Some(selector) = catalog_selector {
                request.extensions_mut().insert(selector);
            }
            request
                .extensions_mut()
                .insert(crate::auth::browser::BrowserAuthenticated);
            request
                .extensions_mut()
                .insert(AuthenticatedPrincipal::from_verified(Arc::new(
                    session.verified,
                )));
            next.run(request).await
        }
        Err(error) => WyrdErrorResponse(error).into_response(),
    }
}

/// Reject unauthenticated requests to the OTLP HTTP routes.
///
/// Identical to [`require_authenticated`], except that a request with no
/// access token may carry its exporter's Wyrd API key in `x-wyrd-api-key`,
/// since a stock OpenTelemetry exporter sends only static headers, with an
/// optional `x-wyrd-workload-uid` root. The key is verified on every request
/// through [`TokenGrants::api_key_principal`] and yields the principal its
/// exchanged token would carry under that root. An access token, when
/// present, always wins.
pub async fn require_otlp_authenticated(
    State(state): State<AppState>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    if request.headers().contains_key(WYRD_ACCESS_TOKEN_HEADER) {
        return authenticate_on(&state, request, next, TokenAudience::Wyrd).await;
    }
    let Some(presented) = request.headers().get(WYRD_API_KEY_HEADER) else {
        return authenticate_on(&state, request, next, TokenAudience::Wyrd).await;
    };
    let Ok(presented) = presented.to_str() else {
        return WyrdErrorResponse(api_key_invalid()).into_response();
    };
    let api_key = SecretString::from(presented.to_owned());
    let workload_uid = match workload_uid_header(request.headers()) {
        Ok(workload_uid) => workload_uid,
        Err(error) => return WyrdErrorResponse(error).into_response(),
    };
    let request_id = request
        .extensions()
        .get::<RequestId>()
        .cloned()
        .unwrap_or_else(RequestId::now_v7);
    let grants = TokenGrants {
        state: &state,
        request_id: request_id.as_str(),
    };
    match grants.api_key_principal(&api_key, workload_uid).await {
        Ok(verified) => {
            request
                .extensions_mut()
                .insert(AuthenticatedPrincipal::from_verified(Arc::new(verified)));
            next.run(request).await
        }
        Err(error) => WyrdErrorResponse(error).into_response(),
    }
}

/// Verify the request's token for `surface`, apply its optional
/// `x-wyrd-workload-uid` selector, insert the principal, and run `next`; any
/// verification or selection failure is returned without calling `next`.
async fn authenticate_on(
    state: &AppState,
    mut request: Request<Body>,
    next: Next,
    surface: TokenAudience,
) -> Response {
    let verified = match verify_authenticated_principal(
        state.auth.token_verifier.as_deref(),
        request.headers(),
        surface,
    ) {
        Ok(bearer) => bearer,
        Err(rejection) => return rejection.into_response(),
    };
    let selected = match workload_uid_header(request.headers()) {
        Ok(root) => match verified.authorize(state).await {
            Ok(principal) => principal.select_root(state, root.as_ref()).await,
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    match selected {
        Ok(principal) => {
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(error) => WyrdErrorResponse(error).into_response(),
    }
}

/// Refuse a tenant product request whose `{tenantKey}` is not the verified
/// caller's own tenant, before any product work runs.
///
/// Layered inside each tenant group's authentication layer, so the principal
/// it reads was verified for this request. The key never selects anything:
/// the caller's tenant is the verified tenant id, and the key is only
/// compared with that tenant's route key, held in the authority cache beside
/// its authority, so a warm request reads nothing. A missing principal or key,
/// or a key naming any other tenant, fails closed; the refusal is the same
/// `404` an absent route answers, so it reveals nothing about other tenants.
pub async fn require_tenant_route(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    // The key is read from the undecoded request path, not the decoded path
    // parameters: an undecodable sibling parameter is the handler's own
    // documented refusal, and must not turn into an extractor rejection here.
    let path = request
        .extensions()
        .get::<OriginalUri>()
        .map_or_else(|| request.uri().path(), |original| original.path());
    let key = tenant_route(path).map(|(key, _)| key);
    let Some(principal) = request.extensions().get::<AuthenticatedPrincipal>() else {
        return WyrdErrorResponse(WyrdError::Unauthenticated {
            message: "a tenant route needs a verified caller".to_owned(),
            details: serde_json::json!({}),
        })
        .into_response();
    };
    let tenant = principal.principal().tenant_id;
    match state
        .auth
        .authority
        .require_route(state.postgres.wyrd(), tenant, key)
        .await
    {
        Ok(()) => next.run(request).await,
        Err(error) => WyrdErrorResponse(error).into_response(),
    }
}

/// Mark every response behind the protected edge `Cache-Control: no-store`
/// unless its handler chose a policy: answers and refusals alike are private
/// to their caller.
pub async fn private_responses(request: Request<Body>, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod pg_tests {
    use axum::Router;
    use axum::body::Body;
    use axum::extract::Extension;
    use axum::http::{Request, StatusCode};
    use axum::middleware::from_fn_with_state;
    use axum::routing::get;
    use tower::ServiceExt;
    use wyrd_spec::DataTenantId;

    use super::require_authenticated;
    use crate::components::auth::AuthenticatedPrincipal;
    use crate::components::auth::test_support::{mint_test_user_jwt, test_state};
    use crate::state::AppState;

    #[tokio::test]
    async fn valid_token_runs_next_and_inserts_principal() {
        let tenant = DataTenantId::new_v7();
        let state = test_state().await;
        let jwt = mint_test_user_jwt(&state, tenant, chrono::Duration::minutes(5));

        let response = test_router(state)
            .oneshot(
                Request::builder()
                    .uri("/v1/protected")
                    .header("x-wyrd-access-token", format!("Bearer {jwt}"))
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn missing_header_returns_unauthenticated() {
        let state = test_state().await;

        let response = test_router(state)
            .oneshot(
                Request::builder()
                    .uri("/v1/protected")
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_error_code(response, "WYRD_AUTH_401_UNAUTHENTICATED").await;
    }

    #[tokio::test]
    async fn malformed_header_returns_bad_token_format() {
        let state = test_state().await;

        let response = test_router(state)
            .oneshot(
                Request::builder()
                    .uri("/v1/protected")
                    .header("x-wyrd-access-token", "Bearer not-a-jwt")
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_error_code(response, "WYRD_AUTH_400_BAD_TOKEN_FORMAT").await;
    }

    /// A protected route must refuse when no token verifier is configured.
    ///
    /// The token itself is good, so anything other than the retryable `503`
    /// would be the served surface admitting a principal it never verified.
    ///
    /// # Panics
    /// Panics when the router fails to respond, or when the response is not the
    /// stable retryable verify-unavailable problem.
    #[tokio::test]
    async fn missing_verifier_refuses_a_protected_route() {
        let tenant = DataTenantId::new_v7();
        let state = test_state().await;
        let jwt = mint_test_user_jwt(&state, tenant, chrono::Duration::minutes(5));
        let issuing_key = state.auth.issuing_key.clone();
        let state = state.with_owners_for_test(|owners| {
            owners.auth = crate::components::auth::ServerAuth {
                issuing_key,
                token_verifier: None,
                ..crate::components::auth::ServerAuth::default()
            }
        });

        let response = test_router(state)
            .oneshot(
                Request::builder()
                    .uri("/v1/protected")
                    .header("x-wyrd-access-token", format!("Bearer {jwt}"))
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_error_code(response, "WYRD_AUTH_503_VERIFY_UNAVAILABLE").await;
    }

    async fn protected(Extension(principal): Extension<AuthenticatedPrincipal>) -> StatusCode {
        let _ = principal.principal().tenant_id;
        StatusCode::OK
    }

    fn test_router(state: AppState) -> Router {
        Router::new()
            .route("/v1/protected", get(protected))
            .layer(from_fn_with_state(state.clone(), require_authenticated))
            .with_state(state)
    }

    async fn assert_error_code(response: axum::response::Response, code: &str) {
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body reads");
        let json: serde_json::Value = serde_json::from_slice(&bytes).expect("problem+json body");
        assert_eq!(
            json.get("code").and_then(serde_json::Value::as_str),
            Some(code)
        );
    }
}
