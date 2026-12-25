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

use wyrd_auth::exchange_api_key::api_key_invalid;
use wyrd_server_auth::cookies::{
    BrowserAuthenticated, CatalogTenantSelector, RecentHumanLogin, require_same_origin,
    select_session_cookie, session_cookies,
};
use wyrd_server_auth::token::{
    WYRD_ACCESS_TOKEN_HEADER, WYRD_API_KEY_HEADER, verify_authenticated_principal,
    workload_uid_header,
};
use wyrd_server_auth::{AuthHandles, AuthenticatedPrincipal};

use crate::error::WyrdErrorResponse;
use crate::tenant_route;

/// Reject unauthenticated requests before they reach protected handlers.
///
/// Verifies the `wyrd`-audience access token carried in `X-Wyrd-Access-Token`,
/// and on success inserts the verified [`AuthenticatedPrincipal`] into request
/// extensions before calling `next`. On any failure it returns the mapped Wyrd
/// error response immediately and does not call `next`.
pub async fn require_authenticated(
    State(handles): State<AuthHandles>,
    request: Request<Body>,
    next: Next,
) -> Response {
    authenticate_on(&handles, request, next, TokenAudience::Wyrd).await
}

/// Reject unauthenticated requests to the protected tenant `/v1` HTTP
/// surface, which alone also accepts a browser session.
///
/// Identical to [`require_authenticated`] for every request carrying
/// `X-Wyrd-Access-Token`, and for every request carrying no browser-session
/// cookie; otherwise see [`authenticate_browser_session`]. MCP, OTLP, platform
/// and gateway ingress keep their bearer-only layers.
pub async fn require_tenant_authenticated(
    State(handles): State<AuthHandles>,
    request: Request<Body>,
    next: Next,
) -> Response {
    authenticate_tenant_http(&handles, request, next, TokenAudience::Wyrd).await
}

/// Reject unauthenticated requests to the Bifrost HTTP surface.
///
/// Identical to [`require_tenant_authenticated`] except that it also accepts
/// a `bifrost`-audience delegated token. It layers only the Bifrost and query
/// routers, which is what confines a Bifrost-bound token to Bifrost.
pub async fn require_bifrost_authenticated(
    State(handles): State<AuthHandles>,
    request: Request<Body>,
    next: Next,
) -> Response {
    authenticate_tenant_http(&handles, request, next, TokenAudience::Bifrost).await
}

/// Authenticate a tenant `/v1` request by its bearer token or, without one,
/// by the single browser session matching the requested workspace.
async fn authenticate_tenant_http(
    handles: &AuthHandles,
    request: Request<Body>,
    next: Next,
    surface: TokenAudience,
) -> Response {
    if request.headers().contains_key(WYRD_ACCESS_TOKEN_HEADER) {
        return authenticate_on(handles, request, next, surface).await;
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
                return authenticate_on(handles, request, next, surface).await;
            };
            catalog_selector = Some(CatalogTenantSelector(slug.clone()));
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
            return authenticate_on(handles, request, next, surface).await;
        }
    } else if let Some((key, _)) = tenant_route(path) {
        let Ok(slug) = TenantSlug::new(key) else {
            return authenticate_on(handles, request, next, surface).await;
        };
        Some(slug)
    } else {
        None
    };
    let cookie = if let Some(slug) = selector {
        match select_session_cookie(request.headers(), &slug) {
            Ok(Some(cookie)) => cookie,
            Ok(None) => return authenticate_on(handles, request, next, surface).await,
            Err(error) => return WyrdErrorResponse(error).into_response(),
        }
    } else {
        let mut cookies = session_cookies(request.headers());
        let Some((_, cookie)) = cookies.pop() else {
            return authenticate_on(handles, request, next, surface).await;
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
    authenticate_browser_session(handles, request, next, &cookie, catalog_selector).await
}

/// The tenant routes a browser session keeps while its workspace is being
/// deleted.
const RECOVERY_ROUTES: [&str; 2] = ["tenant/deletion", "tenant/deletion/restore"];

/// Authenticate a tenant `/v1` request by the one browser session it presents.
async fn authenticate_browser_session(
    handles: &AuthHandles,
    mut request: Request<Body>,
    next: Next,
    cookie: &str,
    catalog_selector: Option<CatalogTenantSelector>,
) -> Response {
    let safe = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if !safe && let Err(error) = require_same_origin(request.headers(), &handles.public_origin) {
        return WyrdErrorResponse(error).into_response();
    }
    let sessions = match handles.browser_sessions() {
        Ok(sessions) => sessions,
        Err(error) => return WyrdErrorResponse(error).into_response(),
    };
    // A workspace being deleted admits its members to nothing but its recovery.
    // The mount strips `/v1` from the request's own URI.
    let path = request
        .extensions()
        .get::<OriginalUri>()
        .map_or_else(|| request.uri().path(), |original| original.path());
    let recovery = tenant_route(path).is_some_and(|(_, rest)| RECOVERY_ROUTES.contains(&rest));
    let resolved = if recovery {
        sessions.resolve_recovering(cookie).await
    } else {
        sessions.resolve(cookie).await
    };
    match resolved {
        Ok(session) => {
            if session.recent {
                request
                    .extensions_mut()
                    .insert(RecentHumanLogin(session.anchor));
            }
            if let Some(selector) = catalog_selector {
                request.extensions_mut().insert(selector);
            }
            request.extensions_mut().insert(BrowserAuthenticated);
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
pub async fn require_otlp_authenticated(
    State(handles): State<AuthHandles>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    if request.headers().contains_key(WYRD_ACCESS_TOKEN_HEADER) {
        return authenticate_on(&handles, request, next, TokenAudience::Wyrd).await;
    }
    let Some(presented) = request.headers().get(WYRD_API_KEY_HEADER) else {
        return authenticate_on(&handles, request, next, TokenAudience::Wyrd).await;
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
    let grants = handles.token_grants(request_id.as_str());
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
    handles: &AuthHandles,
    mut request: Request<Body>,
    next: Next,
    surface: TokenAudience,
) -> Response {
    let verified = match verify_authenticated_principal(
        handles.token_verifier.as_deref(),
        request.headers(),
        surface,
    ) {
        Ok(bearer) => bearer,
        Err(error) => return WyrdErrorResponse(error).into_response(),
    };
    let selected = match workload_uid_header(request.headers()) {
        Ok(root) => match verified
            .authorize(&handles.authority, handles.postgres().wyrd())
            .await
        {
            Ok(principal) => {
                principal
                    .select_root(&handles.authority, handles.postgres().wyrd(), root.as_ref())
                    .await
            }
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
pub async fn require_tenant_route(
    State(handles): State<AuthHandles>,
    request: Request<Body>,
    next: Next,
) -> Response {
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
    match handles
        .authority
        .require_route(handles.postgres().wyrd(), tenant, key)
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
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::extract::Extension;
    use axum::http::{Request, StatusCode};
    use axum::middleware::from_fn_with_state;
    use axum::routing::get;
    use tower::ServiceExt;
    use wyrd_server_auth::test_support::{mint_test_user_jwt, test_auth_handles};
    use wyrd_server_auth::{AuthHandles, AuthenticatedPrincipal, ServerAuth};
    use wyrd_spec::DataTenantId;

    use super::require_authenticated;

    #[tokio::test]
    async fn valid_token_runs_next_and_inserts_principal() {
        let tenant = DataTenantId::new_v7();
        let handles = test_auth_handles();
        let jwt = mint_test_user_jwt(&handles, tenant, chrono::Duration::minutes(5));

        let response = test_router(handles)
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
        let handles = test_auth_handles();

        let response = test_router(handles)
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
        let handles = test_auth_handles();

        let response = test_router(handles)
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

    #[tokio::test]
    async fn missing_verifier_refuses_a_protected_route() {
        let tenant = DataTenantId::new_v7();
        let mut handles = test_auth_handles();
        let jwt = mint_test_user_jwt(&handles, tenant, chrono::Duration::minutes(5));
        let issuing_key = handles.issuing_key.clone();
        *handles.auth_mut_for_test() = ServerAuth {
            issuing_key,
            token_verifier: None,
            ..ServerAuth::default()
        };

        let response = test_router(handles)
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

    fn test_router(handles: AuthHandles) -> Router {
        Router::new()
            .route("/v1/protected", get(protected))
            .layer(from_fn_with_state(handles.clone(), require_authenticated))
            .with_state(handles)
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
