//! HTTP routes for the tenant auth surfaces: the OAuth authorization
//! server (token, device authorization, revocation, and metadata
//! endpoints), browser sign-in sessions, and the OIDC provider callback.

use axum::Json;
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};

use wyrd_auth::callback::LoginCompletion;
use wyrd_server_auth::grants::TokenGrants;
use wyrd_spec::auth::{
    CallbackQuery, ExchangeTokenType, OAuthClientId, OAuthErrorCode, OAuthErrorResponse,
    TenantRoute, TokenRequest, TokenResponse,
};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::request_id::RequestId;

use super::browser::{login_binding, login_refused, signed_in};
use crate::auth::callback::exchange_authorization_code;
use crate::auth::jwt_bearer::exchange_jwt_bearer;
use crate::auth::oauth::{ClientForm, GRANT_TYPES, OAuthError, OAuthForm};
use crate::state::PlatformState;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_server_auth::token::verify_authenticated_principal;
use wyrd_server_http::PublicOrigin;
use wyrd_server_http::WyrdErrorResponse;
use wyrd_server_http::no_store;

/// Build the tenant-plane auth router.
///
/// Mounts the auth surfaces — browser sign-in
/// (`POST /auth/browser/login`), the CLI device authorization
/// (`POST /auth/device_authorization`) and its verification page
/// (`GET`/`POST /auth/device`), the common OIDC provider callback
/// (`GET /auth/callback`), the token endpoint (`POST /auth/token`), token
/// revocation (`POST /auth/revoke`), authorization server metadata, and the
/// browser-session operations under `/auth/browser`, and the bearer's tenant
/// route key (`GET /auth/tenant`). Device user-code
/// attempts are limited per client address at the gateway (RFC 8628 §5.1),
/// which sees the real client and one budget across replicas; the token endpoint enforces
/// the device polling interval with `slow_down`.
pub fn auth_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(crate::auth::browser::login))
        .routes(routes!(crate::auth::metadata::metadata))
        .routes(routes!(crate::auth::cli_login::device_authorization))
        .routes(routes!(
            crate::auth::cli_login::device_page,
            crate::auth::cli_login::device_decision
        ))
        .routes(routes!(crate::auth::cli_login::revoke))
        .routes(routes!(crate::auth::browser::session))
        .routes(routes!(crate::auth::browser::logout))
        .routes(routes!(crate::auth::browser::password_signup))
        .routes(routes!(crate::auth::browser::password_login))
        .routes(routes!(crate::auth::browser::password_change))
        .routes(routes!(crate::auth::browser::password_reset))
        .routes(routes!(crate::auth::browser::password_reset_request))
        .routes(routes!(crate::auth::browser::contact_request))
        .routes(routes!(crate::auth::browser::contact_verify))
        .routes(routes!(crate::auth::browser::discovery_request))
        .routes(routes!(crate::auth::browser::discovery_verify))
        .routes(routes!(crate::auth::browser::discovery_next))
        .routes(routes!(crate::auth::social::methods))
        .routes(routes!(crate::auth::social::callback))
        .routes(routes!(crate::auth::social::signup))
        .routes(routes!(crate::auth::social::signup_verify))
        .routes(routes!(crate::auth::social::signup_proof))
        .routes(routes!(crate::auth::social::signup_complete))
        .routes(routes!(callback))
        .routes(routes!(token))
        .routes(routes!(tenant))
        .with_state(state)
}

/// `POST /auth/token` — the OAuth token endpoint.
///
/// Every tenant grant arrives here as form parameters and leaves with the
/// same RFC 6749 §5.1 [`TokenResponse`]: a refresh token (§6), an RFC 8628 device code
/// (`wyrd-cli`), an RFC 8693 token exchange — a Wyrd API key as subject, or
/// a delegation — and an RFC 7523 workload assertion. The human grants
/// require their client, which names itself with `client_id`. Tenant and principal are derived
/// from the verified credential, never from a client-supplied header.
///
/// # Errors
/// Answers the RFC 6749 §5.2 body: `invalid_request` for a malformed
/// request — and, per RFC 8693 §2.2.2, an unusable subject or actor token —
/// `invalid_target` for a token exchange naming an unsupported `audience`,
/// `invalid_client` (`401`) for a missing or refused client,
/// `unauthorized_client` for a grant another client must use,
/// `unsupported_grant_type`, `invalid_grant` for every unusable refresh
/// token, device code, or assertion, the RFC 8628 §3.5 device codes,
/// and `server_error` or `temporarily_unavailable` when issuance or the store
/// fails. Each grant's audit event is staged on the process audit outbox and
/// never refuses the grant.
#[utoipa::path(
    post,
    path = "/auth/token",
    request_body(content = ClientForm<TokenRequest>,
        content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 200, description = "Access token issued", body = TokenResponse),
        (status = 400, description = "RFC 6749 §5.2 or RFC 8628 §3.5 refusal: \
          `invalid_request`, `invalid_grant`, `unauthorized_client`, \
          `unsupported_grant_type`, `invalid_target`, `authorization_pending`, `slow_down`, `access_denied`, \
          or `expired_token`", body = OAuthErrorResponse),
        (status = 401, description = "`invalid_client`", body = OAuthErrorResponse),
        (status = 500, description = "`server_error`", body = OAuthErrorResponse),
        (status = 503, description = "`temporarily_unavailable`", body = OAuthErrorResponse)
    ),
    // No session exists yet at this operation: a client names itself with
    // `client_id` and needs nothing.
    security(()),
    tag = "Auth"
)]
#[tracing::instrument(level = "debug", skip_all)]
async fn token(
    State(state): State<PlatformState>,
    headers: HeaderMap,
    request_id: Option<Extension<RequestId>>,
    form: OAuthForm,
) -> Result<Response, OAuthError> {
    let client = crate::auth::oauth::identify_client(&headers, &form)?;
    match form.get("grant_type") {
        None => return Err(OAuthError(OAuthErrorCode::InvalidRequest, None)),
        Some(grant) if !GRANT_TYPES.contains(&grant) => {
            return Err(OAuthError(OAuthErrorCode::UnsupportedGrantType, None));
        }
        Some(_) => {}
    }
    let request_id = request_id.map_or_else(RequestId::now_v7, |Extension(id)| id);
    let grants = TokenGrants::new(
        &state.postgres,
        &state.auth,
        state.bifrost.scribe_outbox(),
        request_id.as_str(),
    );
    let required = client.ok_or(OAuthError(OAuthErrorCode::InvalidClient, None));
    // The single-use grants resolve their route key before they commit, so a
    // directory failure leaves the device code or refresh token usable; the
    // others consume nothing and resolve it after the grant.
    let (exchanged, exchange, route) = match form.token_request()? {
        TokenRequest::RefreshToken { refresh_token } => {
            let (exchanged, route) = grants
                .refresh(&refresh_token, required?)
                .await
                .map_err(OAuthError::from)?;
            (exchanged, false, Some(route))
        }
        TokenRequest::DeviceCode { device_code } => {
            if required? != OAuthClientId::WyrdCli {
                return Err(OAuthError(OAuthErrorCode::UnauthorizedClient, None));
            }
            let (exchanged, route) = crate::auth::cli_login::cli_logins(&state)?
                .redeem(&device_code, request_id.as_str())
                .await?;
            (exchanged, false, Some(route))
        }
        TokenRequest::TokenExchange {
            subject_token,
            subject_token_type: ExchangeTokenType::ApiKey,
            actor_token: None,
            actor_token_type: None,
            audience: None,
            workload_uid,
        } => (
            grants
                .api_key(&subject_token, workload_uid)
                .await
                .map_err(OAuthError::request)?,
            true,
            None,
        ),
        TokenRequest::TokenExchange {
            subject_token,
            subject_token_type: ExchangeTokenType::AccessToken,
            actor_token: Some(actor_token),
            actor_token_type: Some(ExchangeTokenType::AccessToken),
            audience: Some(audience),
            workload_uid: None,
        } => (
            grants
                .delegate(&subject_token, &actor_token, audience)
                .await
                .map_err(OAuthError::request)?,
            true,
            None,
        ),
        TokenRequest::TokenExchange { .. } => {
            return Err(OAuthError(OAuthErrorCode::InvalidRequest, None));
        }
        TokenRequest::JwtBearer {
            assertion,
            tenant,
            workload_uid,
        } => (
            exchange_jwt_bearer(
                &state,
                &headers,
                assertion.into_secret_string(),
                tenant,
                workload_uid,
                request_id.as_str(),
            )
            .await
            .map_err(|error| OAuthError::from(error.0))?,
            false,
            None,
        ),
    };
    // The route key comes from the tenant the grant verified; a warm tenant
    // reuses the key bound in memory.
    let route = match route {
        Some(route) => route,
        None => state
            .auth
            .authority
            .route(state.postgres.wyrd(), exchanged.tenant)
            .await
            .map_err(OAuthError::from)?,
    };
    let response = if exchange {
        exchanged.into_exchange_response(route)
    } else {
        exchanged.into_response(route)
    };
    Ok(no_store(StatusCode::OK, Json(response)))
}

/// `GET /auth/tenant` — the route key of the tenant the presented access
/// token belongs to.
///
/// For a client holding only an already-issued token, human or Service: it
/// learns where its `/v1/tenants/{tenantKey}/...` paths live without decoding
/// the token. The token is verified within its own audience — a
/// Bifrost-bound delegated token included — and its caller's current
/// authority must still be live, but the read confers nothing: a restricted
/// caller learns its own key and keeps exactly its restrictions. Beyond
/// authentication it reads the tenant directory once and Bifrost never. Every
/// answer, refusals included, is `no-store`.
///
/// # Errors
/// `401` for a missing, malformed or refused token or an inactive caller or
/// tenant, and `503` when the verifier, the authority or the directory is
/// unavailable.
#[utoipa::path(
    get,
    path = "/auth/tenant",
    responses(
        (status = 200, description = "The token's tenant route key", body = TenantRoute),
        (status = 401, description = "Missing, malformed or refused access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN), or the \
          token's workspace is no longer active (WYRD_PERMISSION_401_UNAUTHENTICATED)",
          body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE), or the tenant directory could not be \
          read (WYRD_AUTH_503_AUTHORIZATION_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Auth"
)]
#[tracing::instrument(level = "debug", skip_all)]
async fn tenant(State(state): State<PlatformState>, headers: HeaderMap) -> Response {
    let route = async {
        // Discovery asks who the bearer is, so a value that is not an issued
        // token is unauthenticated here rather than a malformed request.
        let verified = verify_authenticated_principal(
            state.auth.token_verifier.as_deref(),
            &headers,
            wyrd_auth_verify::TokenAudience::Bifrost,
        )
        .map_err(|error| match error {
            WyrdError::BadTokenFormat { .. } => WyrdErrorResponse(WyrdError::Unauthenticated {
                message: "the bearer is not an issued Wyrd access token".to_owned(),
                details: serde_json::json!({ "reason": "bad_token_format" }),
            }),
            refused => WyrdErrorResponse(refused),
        })?;
        let tenant = verified.tenant();
        verified
            .authorize(&state.auth.authority, state.postgres.wyrd())
            .await?;
        Ok::<_, WyrdErrorResponse>(
            state
                .auth
                .authority
                .resolve_route(state.postgres.wyrd(), tenant)
                .await?,
        )
    };
    match route.await {
        Ok(tenant) => no_store(StatusCode::OK, Json(TenantRoute { tenant })),
        Err(refusal) => {
            let refusal = refusal.into_response();
            no_store(refusal.status(), refusal)
        }
    }
}

/// Static page a device-code login's browser tab shows once the callback
/// has recorded the approval. It carries no token, code, or state.
const CLI_LOGIN_COMPLETE_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\">\
<title>Wyrd sign-in complete</title></head><body><p>Sign-in complete. You can return to your \
terminal.</p></body></html>";

/// Static page a candidate connection test's browser tab shows once the
/// callback has marked the candidate revision tested. The test issued no
/// session; the page carries no token, code, or state.
const CONNECTION_TEST_COMPLETE_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\">\
<title>Wyrd connection test complete</title></head><body><p>Connection test complete. Return to \
Wyrd settings to activate the connection.</p></body></html>";

/// `GET /auth/callback` — the common provider callback for tenant human login.
///
/// Anonymous by construction: the caller is mid-login and has no Wyrd session
/// yet. The opaque `state` generated at initiation is the only input that
/// selects the tenant and connection. The RFC 9207 `iss` parameter, when
/// sent, is forwarded so the exchange can bind the response to the login's
/// issuer before any token request. The response carries no token and not
/// the provider code. A browser sign-in completes only for the browser
/// presenting its `wyrd_login` login-transaction cookie: on success the
/// tenant's session cookie is set and the browser redirected (`303`) to
/// `/t/{tenant}`; once its state was consumed, any refusal — including a
/// provider's own `error` or a missing binding — redirects (`303`) to
/// `/t/{tenant}/login?login=failed`. Both clear the login cookie. A
/// device-code login records its approval and receives a static page; a
/// candidate connection test marks its bound candidate revision tested,
/// issues nothing, and receives a static page.
///
/// # Errors
/// Returns problem JSON for every refusal of
/// [`exchange_authorization_code`] that cannot be returned to a browser
/// sign-in page.
#[utoipa::path(
    get,
    path = "/auth/callback",
    params(
        ("code" = Option<String>, Query, description = "Authorization code from the identity \
          provider; exactly one of `code` or `error` is present"),
        ("error" = Option<String>, Query, description = "The identity provider's RFC 6749 \
          §4.1.2.1 error code"),
        ("state" = String, Query, description = "Opaque login state Wyrd generated at initiation"),
        ("iss" = Option<String>, Query, description = "RFC 9207 authorization-response issuer; \
          when present it must equal the login's issuer, and it is required when the \
          provider's discovery advertises `authorization_response_iss_parameter_supported`")
    ),
    responses(
        (status = 200, description = "A device-code login was approved and the CLI's token \
          poll issues the session, or a candidate connection test sign-in marked that \
          candidate revision tested and issued no session; the browser shows a static page",
          content_type = "text/html", body = String),
        (status = 303, description = "A browser sign-in completed: redirect to `/t/{tenant}` \
          with the tenant session cookie set, or, when refused, to \
          `/t/{tenant}/login?login=failed`; the `wyrd_login` cookie is cleared",
          headers(
            ("Location" = String, description = "The tenant home or sign-in page"),
            ("Set-Cookie" = String, description = "The tenant session cookie and the cleared \
              login-transaction cookie")
          )),
        (status = 400, description = "The query carries both or neither of `code` and \
          `error` (WYRD_SPEC_400_VALIDATION), the login state is unknown, expired, or replayed \
          (WYRD_AUTH_400_INVALID_STATE), the ID token nonce does not match \
          (WYRD_AUTH_400_INVALID_NONCE)", body = WyrdProblem),
        (status = 401, description = "The code or ID token is not usable, the response `iss` \
          does not match the login's issuer or is missing while the provider advertises it, or \
          the login's connection changed (WYRD_AUTH_401_INVALID_TOKEN)", body = WyrdProblem),
        (status = 403, description = "The principal that began a connection test no longer \
          holds identity_connections:write (WYRD_PERMISSION_403_DENIED_RBAC)",
         body = WyrdProblem),
        (status = 409, description = "The tested candidate changed during its test sign-in \
          (WYRD_AUTH_409_CONNECTION_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The identity provider or auth backend is unavailable \
          (WYRD_AUTH_503_DISCOVERY_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    // No session exists yet at this operation, so it clears the document-wide
    // requirement instead of inheriting it.
    security(()),
    tag = "Auth"
)]
#[tracing::instrument(level = "debug", skip_all)]
async fn callback(
    State(state): State<PlatformState>,
    PublicOrigin(origin): PublicOrigin,
    headers: HeaderMap,
    request_id: Option<Extension<RequestId>>,
    Query(query): Query<CallbackQuery>,
) -> Result<Response, WyrdErrorResponse> {
    let request_id = request_id.map_or_else(RequestId::now_v7, |Extension(id)| id);
    let binding = login_binding(&headers);
    let completed = exchange_authorization_code(
        &state,
        query.response()?,
        &query.state,
        query.iss.as_deref(),
        binding.as_deref(),
        request_id.as_str(),
    )
    .await?;
    match completed {
        LoginCompletion::SignedIn(created) => {
            signed_in(
                &state,
                &origin,
                &created,
                wyrd_server_auth::cookies::LOGIN_COOKIE_PATH,
            )
            .await
        }
        LoginCompletion::Refused { tenant_id, error } => {
            login_refused(
                &state,
                &origin,
                tenant_id,
                error,
                wyrd_server_auth::cookies::LOGIN_COOKIE_PATH,
            )
            .await
        }
        LoginCompletion::DeviceApproved => Ok(Html(CLI_LOGIN_COMPLETE_PAGE).into_response()),
        LoginCompletion::ConnectionTested => {
            Ok(Html(CONNECTION_TEST_COMPLETE_PAGE).into_response())
        }
    }
}

#[cfg(test)]
mod pg_tests {
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::auth_router;
    use crate::state::test_support::fixture_state;

    /// The auth router builds with its token routes mounted without panicking.
    ///
    /// # Panics
    ///
    /// Panics when the fixture does not start, two routes collide, or a token
    /// route is not mounted.
    #[tokio::test]
    async fn mounts_token_routes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let document = auth_router(fixture_state(&fixture)).into_openapi();
        for path in ["/auth/token", "/auth/tenant", "/auth/callback"] {
            assert!(document.paths.paths.contains_key(path), "{path} is mounted");
        }
    }
}
