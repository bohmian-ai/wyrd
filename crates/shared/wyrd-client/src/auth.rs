//! Authentication middleware.
//!
//! [`AuthMiddleware`] is the single, `Arc`-shared auth path for the client. It
//! holds one durable secret (the resolved API key), exchanges it for a
//! short-lived access JWT at `{http.base_url}/auth/token`, caches the access
//! token, and refreshes it both proactively (at the 30s skew boundary) and
//! reactively (via [`AuthMiddleware::force_refresh`] after a `401`). Concurrent
//! callers single-flight one exchange instead of stampeding.
//!
//! Both durable-secret arms — [`ResolvedCredential::ApiKey`] and
//! [`ResolvedCredential::WorkloadJwt`] — exchange their secret for a short-lived
//! access token through the *same* cache and single-flight gate. A directly
//! supplied [`ResolvedCredential::BearerToken`] is passed through as-is. A
//! [`ResolvedCredential::Renewable`] source mints its token in-process through
//! that same cache and gate, and its tokens are never written to disk.
//! [`ResolvedCredential::Delegated`] middleware, built by
//! [`AuthMiddleware::on_behalf_of`], re-runs its RFC 8693 exchange through the
//! same cache and gate, drawing the actor token from the acting middleware.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use oauth2::basic::{
    BasicErrorResponse, BasicRevocationErrorResponse, BasicTokenIntrospectionResponse,
    BasicTokenType,
};
use oauth2::http::header::{ACCEPT, CONTENT_TYPE};
use oauth2::{
    AsyncHttpClient, AuthType, Client as OAuthClient, ClientId, DeviceAuthorizationUrl,
    EndpointNotSet, EndpointSet, ErrorResponse, ExtraTokenFields, HttpRequest, HttpResponse,
    RefreshToken, RequestTokenError, StandardRevocableToken, StandardTokenResponse,
    TokenResponse as _, TokenUrl,
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use uuid::Uuid;
use wyrd_runtime::Flights;
use wyrd_spec::auth::{
    ExchangeTokenType, OAuthClientId, OAuthErrorCode, OAuthErrorResponse, SecretBearer,
    TenantRoute, TokenAudience, TokenRequest, TokenResponse, TokenType,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, TenantSlug};
use wyrd_spec::operator_connection::HttpsOrigin;

use crate::config::{ClientConfig, TokenCacheMode};
use crate::credentials_file::CredentialsFile;
use crate::error::{WyrdClientError, from_problem_json};
use crate::transport::HttpConfig;
use crate::transport::credential::{AccessTokenSource, MintedAccessToken, ResolvedCredential};
use reqwest::Client;
use std::fmt::{Debug, Formatter, Result as FmtResult};

/// The RFC 8628 §3.2 device authorization response
/// [`TokenExchange::device_authorization`] returns and
/// [`TokenExchange::device_access_token`] redeems.
pub use oauth2::StandardDeviceAuthorizationResponse;

/// Fixed proactive-refresh skew. A cached access token is considered stale once
/// `now >= expires_at - SKEW`, so the client refreshes before the server would
/// reject it. The reactive `401` path is the clock-skew backstop.
const REFRESH_SKEW_SECONDS: i64 = 30;

/// Error surfaced by the auth path.
///
/// Two disjoint failure channels: [`AuthError::Client`] carries a client-local
/// [`WyrdClientError`] (a transport failure reaching `/auth/token` is
/// [`WyrdClientError::TransportDown`]); [`AuthError::Server`] carries a
/// server-reported [`WyrdError`] mapped from an `application/problem+json` body
/// via [`from_problem_json`]. A revoked or invalid API key is the only failure
/// that surfaces to the application.
#[derive(Debug, Error)]
pub enum AuthError {
    /// Client-local failure (transport down, unsupported credential).
    #[error(transparent)]
    Client(#[from] WyrdClientError),
    /// Server-reported failure mapped into the unified Wyrd error catalog.
    #[error(transparent)]
    Server(WyrdError),
}

impl AuthError {
    /// Project this failure onto the stable Wyrd catalog.
    ///
    /// A server-reported failure already *is* a catalog error and passes
    /// through; a client-local one keeps its `WYRD_CLIENT_*` identity through
    /// the shared client-error projection. Every caller that surfaces an auth
    /// failure to an application — the HTTP transport, the platform handle —
    /// maps it here, so a rejected credential reads the same whichever layer
    /// noticed it.
    #[must_use]
    pub fn into_wyrd(self) -> WyrdError {
        match self {
            Self::Server(wyrd) => wyrd,
            Self::Client(client_error) => client_error.into(),
        }
    }
}

/// One cached access token plus its expiry and, when its grant named it, its
/// tenant route key, published together so a request never pairs a token
/// with another credential's route. The refresh token is never stored.
#[derive(Debug, Clone)]
struct CachedToken {
    access_token: SecretBearer,
    expires_at: DateTime<Utc>,
    tenant: Option<TenantSlug>,
}

impl CachedToken {
    /// `true` once the token is within [`REFRESH_SKEW_SECONDS`] of expiry.
    fn is_stale(&self) -> bool {
        Utc::now() >= self.expires_at - chrono::Duration::seconds(REFRESH_SKEW_SECONDS)
    }
}

/// A renewable mint running on Tokio's blocking pool.
type PendingMint = JoinHandle<Result<MintedAccessToken, WyrdClientError>>;

/// The Wyrd extension fields of a device or refresh grant's RFC 6749 §5.1
/// reply.
///
/// Typed into the `oauth2` response so the verified route key the server
/// returns beside the token reaches [`TokenResponse::tenant`] instead of being
/// dropped with the other unknown members.
#[derive(Debug, Clone, Deserialize, Serialize)]
struct WyrdTokenFields {
    /// Route key of the tenant the grant was issued for, as
    /// [`TokenResponse::tenant`] names it; absent when the server sent none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tenant: Option<TenantSlug>,
}

impl ExtraTokenFields for WyrdTokenFields {}

/// An `oauth2` token response carrying [`WyrdTokenFields`].
type CliTokenResponse = StandardTokenResponse<WyrdTokenFields, BasicTokenType>;

/// The `wyrd-cli` OAuth client: the device authorization and token
/// endpoints of one deployment set, the rest unset, decoding
/// [`CliTokenResponse`].
type CliClient = OAuthClient<
    BasicErrorResponse,
    CliTokenResponse,
    BasicTokenIntrospectionResponse,
    StandardRevocableToken,
    BasicRevocationErrorResponse,
    EndpointNotSet,
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointSet,
>;

/// The redirect-free HTTP client every `/auth` call goes through.
///
/// The `oauth2` crate's own `reqwest` integration targets another `reqwest`
/// major version, so this adapter hands its requests to the workspace
/// client. That client follows no redirect, as OAuth clients do: a
/// `307`/`308` would replay the secret body at the redirect target, so a
/// redirect reaches the caller as an ordinary non-success response.
#[derive(Clone)]
struct AuthHttp(
    /// Workspace `reqwest` pool built with `redirect::Policy::none()` and the
    /// exchange timeout; cloning shares it.
    Client,
);

impl AuthHttp {
    /// Send one request and buffer its response.
    ///
    /// The `oauth2` request is converted to a `reqwest` request, executed on
    /// the redirect-free pool, and its status, headers, and whole body are
    /// copied into an `oauth2` response, so both the `oauth2` grants and the
    /// form POSTs see a complete reply or an error, never a partial body.
    ///
    /// Cancellation: dropping the future abandons the request at whatever
    /// point it reached. Once the body has been written the server may have
    /// acted on it even though no response is returned; each caller documents
    /// what that means for its grant.
    ///
    /// # Errors
    /// Returns the `reqwest` error when the request cannot be converted or
    /// sent, or its body cannot be read.
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, reqwest::Error> {
        let mut response = self.0.execute(request.try_into()?).await?;
        let status = response.status();
        let headers = std::mem::take(response.headers_mut());
        let mut buffered = HttpResponse::new(response.bytes().await?.to_vec());
        *buffered.status_mut() = status;
        *buffered.headers_mut() = headers;
        Ok(buffered)
    }
}

impl<'c> AsyncHttpClient<'c> for AuthHttp {
    /// The transport failure `oauth2` wraps in `RequestTokenError::Request`,
    /// which [`refused`] maps to [`WyrdClientError::TransportDown`].
    type Error = reqwest::Error;
    /// Boxed so the adapter needs no named future type; `Send` because the
    /// grants run on multi-threaded Tokio runtimes.
    type Future = Pin<Box<dyn Future<Output = Result<HttpResponse, reqwest::Error>> + Send + 'c>>;

    /// The `oauth2` crate's single HTTP entry point: every device
    /// authorization, device poll, and refresh request it builds is sent here,
    /// so they all go through [`AuthHttp::send`] and its redirect-free pool,
    /// with that method's cancellation behavior.
    fn call(&'c self, request: HttpRequest) -> Self::Future {
        Box::pin(self.send(request))
    }
}

/// The unauthenticated `/auth` surface of one Wyrd deployment.
///
/// Every grant that *mints* a Wyrd credential is presented without one: the API
/// key and workload exchanges behind [`AuthMiddleware`], an interactive device
/// login, a refresh-token rotation, a revocation, and the platform credential
/// exchange all reach a route that no access token could reach. This type owns
/// that one wire path so those callers do not each grow their own HTTP client
/// and their own idea of what a rejection looks like.
///
/// The device (RFC 8628) and refresh (RFC 6749 §6) grants run on the `oauth2`
/// crate as the public `wyrd-cli` client. The RFC 8693 token exchange and RFC
/// 7523 jwt-bearer grants, which that crate does not model, and RFC 7009
/// revocation, which it allows only over HTTPS, are one form POST through
/// the same redirect-free client.
///
/// It is separate from [`crate::transport::HttpTransport`] because that layer
/// injects a bearer on every request, and none of these calls has one yet.
#[derive(Clone)]
pub struct TokenExchange {
    /// Deployment origin from [`HttpConfig::validate`]; every endpoint is
    /// this origin plus an `/auth` path.
    origin: HttpsOrigin,
    /// Shared redirect-free connection pool for the exchange routes.
    http: AuthHttp,
    /// The `wyrd-cli` OAuth client bound to this deployment's endpoints.
    oauth: CliClient,
}

impl Debug for TokenExchange {
    /// Prints only the normalized, userinfo-free deployment origin, never the
    /// configured URL spelling. The pool and `oauth2` client are omitted;
    /// they carry no secret but no useful detail either.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("TokenExchange")
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl TokenExchange {
    /// Bind an exchange to one deployment.
    ///
    /// Every route this type calls carries a secret — an API key, a workload
    /// assertion, a device code, or a refresh token — so the target goes
    /// through the same [`HttpConfig::validate`] rule as the authenticated
    /// transport before anything is built: remote cleartext `http://` and
    /// userinfo are refused, HTTPS and loopback HTTP are accepted, and the
    /// returned origin, with any path, query, or fragment dropped, is the one
    /// every endpoint is built from. This one check covers every caller,
    /// including the CLI login, logout, and refresh commands.
    ///
    /// Installs Wyrd's process TLS provider next, for the same reason the
    /// authenticated transport does: the provider is process-global and the
    /// first client to build must be the one that sets it.
    ///
    /// # Arguments
    /// * `base_url` - Deployment URL; must be HTTPS or loopback HTTP without userinfo. Only its
    ///   origin is kept.
    /// * `timeout_ms` - Total per-request timeout in milliseconds for every `/auth` call; must
    ///   be nonzero.
    ///
    /// # Errors
    /// Returns [`WyrdClientError::Config`] for an empty, unparsable, remote
    /// cleartext, or userinfo-carrying `base_url` or a zero timeout, and [`WyrdClientError::TransportDown`]
    /// when another Rustls provider already owns the process, `SSL_CERT_FILE`
    /// names an unreadable or certificate-free file, or the HTTP client cannot
    /// be built.
    pub fn new(base_url: &str, timeout_ms: u64) -> Result<Self, WyrdClientError> {
        let origin = HttpConfig {
            base_url: base_url.to_owned(),
            timeout_ms,
            compression: false,
        }
        .validate()?;
        wyrd_tls::install_crypto_provider().map_err(|error| WyrdClientError::TransportDown {
            transport: "http".to_owned(),
            message: error.to_string(),
        })?;
        let builder = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .redirect(reqwest::redirect::Policy::none());
        let http = crate::transport::http::apply_env_root_certificates(builder)?
            .build()
            .map_err(|err| WyrdClientError::TransportDown {
                transport: "http".to_owned(),
                message: format!("failed to build HTTP client: {err}"),
            })?;
        let endpoint = |path: &str| format!("{origin}{path}");
        let invalid = |error: oauth2::url::ParseError| WyrdClientError::Config {
            field: "http_config.base_url".to_owned(),
            reason: error.to_string(),
        };
        let oauth: CliClient =
            OAuthClient::new(ClientId::new(OAuthClientId::WyrdCli.as_str().to_owned()))
                .set_auth_type(AuthType::RequestBody)
                .set_device_authorization_url(
                    DeviceAuthorizationUrl::new(endpoint("/auth/device_authorization"))
                        .map_err(invalid)?,
                )
                .set_token_uri(TokenUrl::new(endpoint("/auth/token")).map_err(invalid)?);
        Ok(Self {
            origin,
            http: AuthHttp(http),
            oauth,
        })
    }

    /// The normalized deployment origin this exchange targets,
    /// `scheme://host[:port]` with no trailing slash.
    #[must_use]
    pub fn base_url(&self) -> &str {
        self.origin.as_str()
    }

    /// Exchange a platform credential for a short-lived platform session
    /// through the RFC 8693 token exchange at `/auth/platform/token`.
    ///
    /// The one platform call that reads credential material; every later
    /// platform request presents the returned session on the canonical header.
    ///
    /// Cancellation: the credential is not consumed, so a dropped or failed
    /// call loses at most one short-lived session and is safe to retry.
    ///
    /// # Arguments
    /// * `credential` - Platform API key presented as the RFC 8693 subject token; not consumed.
    ///
    /// # Errors
    /// Returns [`AuthError::Server`] with the plane's indistinguishable
    /// refusal for every credential rejection, and [`AuthError::Client`] for a
    /// transport or decode failure.
    pub async fn platform_session(
        &self,
        credential: &SecretBearer,
    ) -> Result<TokenResponse, AuthError> {
        self.grant(
            "/auth/platform/token",
            &TokenRequest::TokenExchange {
                subject_token: credential.clone(),
                subject_token_type: ExchangeTokenType::ApiKey,
                actor_token: None,
                actor_token_type: None,
                audience: None,
                workload_uid: None,
            },
        )
        .await
    }

    /// Begin a device login at `tenant` (RFC 8628 §3.1), passing the tenant
    /// as the request's one extension parameter; redeem it with
    /// [`Self::device_access_token`].
    ///
    /// Cancellation: a dropped or failed call may leave an unused device code
    /// on the server, which grants nothing and expires; retrying begins a new
    /// login.
    ///
    /// # Arguments
    /// * `tenant` - Tenant route key the login is for, sent as the `tenant` extension
    ///   parameter.
    ///
    /// # Errors
    /// Returns [`AuthError::Server`] when the tenant offers no SSO login or
    /// the server refuses, and [`AuthError::Client`] for a transport or decode
    /// failure.
    pub async fn device_authorization(
        &self,
        tenant: &TenantSlug,
    ) -> Result<StandardDeviceAuthorizationResponse, AuthError> {
        self.oauth
            .exchange_device_code()
            .add_extra_param("tenant", tenant.as_str())
            .request_async(&self.http)
            .await
            .map_err(refused)
    }

    /// Poll the token endpoint with `device`'s code until the person
    /// completes the sign-in (RFC 8628 §3.4–3.5).
    ///
    /// The `oauth2` crate runs the poll: it waits the advertised interval
    /// after `authorization_pending`, five seconds longer from each
    /// `slow_down` on, and stops once the code expires. Dropping the future
    /// stops polling; the unredeemed code then expires on the server.
    ///
    /// Partial progress: once the person has approved, the poll that redeems
    /// the code consumes it and mints a session server-side. If that response
    /// is lost to a dropped future or a transport failure, the minted session
    /// is unreachable and the code is spent, so a retry with the same device
    /// response gets `invalid_grant`; the caller starts a new login. The
    /// unreachable refresh token expires unused.
    ///
    /// # Arguments
    /// * `device` - Response of [`Self::device_authorization`] whose device code, interval, and
    ///   expiry drive the poll.
    ///
    /// # Errors
    /// Returns [`AuthError::Server`] carrying the RFC error in
    /// `details.error` for every terminal refusal, including `access_denied`
    /// and `expired_token`, and [`AuthError::Client`] for a transport or
    /// decode failure.
    pub async fn device_access_token(
        &self,
        device: &StandardDeviceAuthorizationResponse,
    ) -> Result<TokenResponse, AuthError> {
        self.oauth
            .exchange_device_access_token(device)
            .request_async(&self.http, tokio::time::sleep, None)
            .await
            .map(token_response)
            .map_err(refused)
    }

    /// Rotate `refresh_token` (RFC 6749 §6) and return the new pair.
    ///
    /// Partial progress: the server rotates on receipt, so a response lost
    /// after the request was written (a dropped future or a transport failure)
    /// leaves the presented token retired and its successor unseen. A retry
    /// with the old token is then reuse of a rotated refresh token, which the
    /// server answers with `invalid_grant` and treats as replay of the whole
    /// login (RFC 9700 §4.14.2), so the person signs in again. Callers keep
    /// renewal under the saved-login file lock so concurrent processes never
    /// present the same token twice.
    ///
    /// # Arguments
    /// * `refresh_token` - Current refresh token; the server retires it on receipt.
    ///
    /// # Errors
    /// Returns [`AuthError::Server`] when the server refuses the refresh
    /// token, and [`AuthError::Client`] for a transport or decode failure.
    pub async fn refresh(&self, refresh_token: &SecretBearer) -> Result<TokenResponse, AuthError> {
        self.oauth
            .exchange_refresh_token(&RefreshToken::new(refresh_token.expose().to_owned()))
            .request_async(&self.http)
            .await
            .map(token_response)
            .map_err(refused)
    }

    /// Revoke the login `refresh_token` belongs to (RFC 7009 §2.1), so neither
    /// it nor any successor renews again; idempotent on the server.
    ///
    /// Sent as one form POST of `token` and `token_type_hint=refresh_token`
    /// through the redirect-free client, as the public `wyrd-cli` client like
    /// the RFC 8693 and RFC 7523 grants, and only the status is checked: any
    /// `2xx` is success. `oauth2` 5.0's `revoke_token` refuses every
    /// non-HTTPS revocation URL, so a logout from a loopback HTTP deployment,
    /// which [`HttpConfig::validate`] accepts, could not use it; the
    /// configured server URL decides the scheme here, as it does for the
    /// device and refresh grants.
    ///
    /// Revocation is idempotent (RFC 7009 §2.2): a dropped or failed call may
    /// or may not have revoked the login, and repeating it is safe. Logout
    /// treats a failure as unconfirmed and clears the local login anyway.
    ///
    /// # Arguments
    /// * `refresh_token` - Refresh token of the login to revoke.
    ///
    /// # Errors
    /// Returns [`AuthError::Server`] for a non-success status and
    /// [`AuthError::Client`] for an encoding or transport failure.
    pub async fn revoke_refresh_token(
        &self,
        refresh_token: &SecretBearer,
    ) -> Result<(), AuthError> {
        self.post_form(
            "/auth/revoke",
            &RevocationForm {
                token: refresh_token.expose(),
                token_type_hint: "refresh_token",
            },
        )
        .await
        .map(drop)
    }

    /// The route key of the tenant `bearer` belongs to, read from
    /// `GET /auth/tenant`.
    ///
    /// For a caller holding only an already-issued token. One request through
    /// the redirect-free client, outside every product path; the token is
    /// never decoded here, and a refusal is reported, never replaced by a
    /// guess.
    ///
    /// # Errors
    /// Returns [`AuthError::Server`] when the server refuses the token, and
    /// [`AuthError::Client`] for a transport or decode failure.
    pub async fn tenant(&self, bearer: &SecretBearer) -> Result<TenantSlug, AuthError> {
        let request = oauth2::http::Request::get(format!("{}/auth/tenant", self.origin))
            .header(ACCEPT, "application/json")
            .header(
                crate::transport::http::HEADER_WYRD_ACCESS_TOKEN,
                format!("Bearer {}", bearer.expose()),
            )
            .body(Vec::new())
            .map_err(|error| {
                AuthError::Client(WyrdClientError::Config {
                    field: "credential".to_owned(),
                    reason: error.to_string(),
                })
            })?;
        let response = self.http.send(request).await.map_err(transport_down)?;
        if !response.status().is_success() {
            return Err(refusal(response.body()));
        }
        serde_json::from_slice::<TenantRoute>(response.body())
            .map(|route| route.tenant)
            .map_err(|error| decode_failure(&error))
    }

    /// POST `request` to one unauthenticated `/auth` token path and decode
    /// the RFC 6749 §5.1 reply.
    ///
    /// Only the grants `oauth2` does not model come through here: the RFC
    /// 8693 token exchange (API key, delegation, platform credential) and the
    /// RFC 7523 jwt-bearer workload assertion, all built in this module. The
    /// device and refresh grants are reachable only through their `oauth2`
    /// methods. None of these grants consumes its input, so a dropped or
    /// failed call loses at most one access token and is safe to repeat.
    ///
    /// # Errors
    /// The errors of [`Self::post_form`], and [`AuthError::Client`] when the
    /// reply does not decode.
    async fn grant(&self, path: &str, request: &TokenRequest) -> Result<TokenResponse, AuthError> {
        let response = self.post_form(path, request).await?;
        serde_json::from_slice(response.body()).map_err(|error| decode_failure(&error))
    }

    /// POST `params` form-encoded to one unauthenticated `/auth` path as the
    /// public `wyrd-cli` client, identified by its `client_id` parameter
    /// (RFC 6749 §2.3), and return the successful response.
    ///
    /// The URL is the validated origin plus `path`, and the request goes
    /// through [`AuthHttp::send`], with its redirect and cancellation
    /// behavior.
    ///
    /// # Errors
    /// Returns [`AuthError::Server`] for a non-success status and
    /// [`AuthError::Client`] for an encoding or transport failure.
    async fn post_form<S: Serialize>(
        &self,
        path: &str,
        params: &S,
    ) -> Result<HttpResponse, AuthError> {
        let client_error = |reason: String| {
            AuthError::Client(WyrdClientError::Config {
                field: "token_request".to_owned(),
                reason,
            })
        };
        let form = serde_urlencoded::to_string(PublicClientForm {
            client_id: OAuthClientId::WyrdCli,
            params,
        })
        .map_err(|error| client_error(error.to_string()))?;
        let request = oauth2::http::Request::post(format!("{}{path}", self.origin))
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(ACCEPT, "application/json")
            .body(form.into_bytes())
            .map_err(|error| client_error(error.to_string()))?;
        let response = self.http.send(request).await.map_err(transport_down)?;
        if !response.status().is_success() {
            return Err(refusal(response.body()));
        }
        Ok(response)
    }
}

/// RFC 7009 §2.1 revocation parameters, besides the client's `client_id`.
#[derive(Serialize)]
struct RevocationForm<'a> {
    /// The refresh token to revoke.
    token: &'a str,
    /// Always `refresh_token`.
    token_type_hint: &'static str,
}

/// Form parameters of one `wyrd-cli` request: its `client_id` beside the
/// endpoint's own parameters.
#[derive(Serialize)]
struct PublicClientForm<'a, S> {
    /// Always `wyrd-cli`.
    client_id: OAuthClientId,
    /// The endpoint's parameters.
    #[serde(flatten)]
    params: &'a S,
}

/// The Wyrd form of an `oauth2` token response, its `tenant` extension
/// included.
///
/// A response without `expires_in` is treated as already expired, so the
/// next use renews it rather than trusting it indefinitely.
fn token_response(token: CliTokenResponse) -> TokenResponse {
    TokenResponse {
        access_token: SecretBearer::new(token.access_token().secret().to_owned()),
        token_type: TokenType::Bearer,
        expires_in: token.expires_in().map_or(0, |lifetime| lifetime.as_secs()),
        refresh_token: token
            .refresh_token()
            .map(|refresh| SecretBearer::new(refresh.secret().to_owned())),
        issued_token_type: None,
        tenant: token.extra_fields().tenant.clone(),
    }
}

/// Map an `oauth2` request failure onto the auth error channels.
///
/// A parsed RFC 6749 §5.2 refusal, and an unparsed error body such as a
/// `application/problem+json` one, both go through [`refusal`]; a transport
/// failure is [`WyrdClientError::TransportDown`].
fn refused<T: ErrorResponse>(error: RequestTokenError<reqwest::Error, T>) -> AuthError {
    match error {
        RequestTokenError::ServerResponse(response) => match serde_json::to_vec(&response) {
            Ok(body) => refusal(&body),
            Err(error) => decode_failure(&error),
        },
        RequestTokenError::Request(error) => transport_down(error),
        RequestTokenError::Parse(_, body) => refusal(&body),
        RequestTokenError::Other(message) => AuthError::Client(WyrdClientError::TransportDown {
            transport: "http".to_owned(),
            message,
        }),
    }
}

/// The catalog error of one non-success `/auth` response body.
///
/// An RFC 6749 §5.2 body is mapped through [`oauth_error`]; any other JSON
/// body is read as `application/problem+json`, so every caller reports the
/// server's own refusal rather than inventing a status-shaped error of its
/// own. A body that is not JSON, such as a redirect's, is a client-local
/// decode failure.
fn refusal(body: &[u8]) -> AuthError {
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(body) => AuthError::Server(
            match serde_json::from_value::<OAuthErrorResponse>(body.clone()) {
                Ok(error) => oauth_error(error),
                Err(_) => from_problem_json(&body),
            },
        ),
        Err(error) => decode_failure(&error),
    }
}

/// A `/auth` response body that does not decode.
fn decode_failure(error: &serde_json::Error) -> AuthError {
    AuthError::Client(WyrdClientError::TransportDown {
        transport: "http".to_owned(),
        message: format!("the auth response does not decode: {error}"),
    })
}

/// The catalog error for an RFC 6749 §5.2 / RFC 8628 §3.5 refusal.
///
/// A refusal carrying its Wyrd `code` extension member is that catalog error.
/// Otherwise the device-flow codes become [`WyrdError::DeviceAuthorization`]
/// carrying the code in `details.error`, so a poller can keep polling; the
/// rest map to the nearest catalog error. Every error keeps the OAuth code in
/// `details.error` and the server's description as its message.
fn oauth_error(error: OAuthErrorResponse) -> WyrdError {
    let message = error
        .error_description
        .unwrap_or_else(|| "the authorization server refused the request".to_owned());
    let details = serde_json::json!({ "error": error.error });
    if let Some(code) = error.code {
        return crate::error::code_to_wyrd_error(&code, message, details);
    }
    match error.error {
        OAuthErrorCode::AuthorizationPending
        | OAuthErrorCode::SlowDown
        | OAuthErrorCode::AccessDenied
        | OAuthErrorCode::ExpiredToken => WyrdError::DeviceAuthorization { message, details },
        OAuthErrorCode::InvalidGrant => WyrdError::InvalidToken { message, details },
        OAuthErrorCode::InvalidClient | OAuthErrorCode::UnauthorizedClient => {
            WyrdError::Unauthenticated { message, details }
        }
        OAuthErrorCode::UnsupportedGrantType => {
            WyrdError::UnsupportedGrantType { message, details }
        }
        OAuthErrorCode::InvalidRequest
        | OAuthErrorCode::UnsupportedResponseType
        | OAuthErrorCode::InvalidTarget => WyrdError::Validation { message, details },
        OAuthErrorCode::TemporarilyUnavailable => {
            WyrdError::AuthVerifyUnavailable { message, details }
        }
        OAuthErrorCode::ServerError => WyrdError::Internal { message, details },
    }
}

/// The instant an access token issued now with `expires_in` seconds of
/// lifetime expires (RFC 6749 §5.1); saturates at the latest representable
/// instant.
pub(crate) fn expires_at(expires_in: u64) -> DateTime<Utc> {
    i64::try_from(expires_in)
        .ok()
        .and_then(chrono::TimeDelta::try_seconds)
        .and_then(|lifetime| Utc::now().checked_add_signed(lifetime))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// Single, `Arc`-shared auth path: token exchange, cache, and refresh.
pub struct AuthMiddleware {
    credential: ResolvedCredential,
    /// The unauthenticated `/auth` surface this middleware exchanges against.
    exchange: TokenExchange,
    /// Total deadline of one `/auth/token` exchange, the same
    /// `HttpConfig::timeout_ms` that bounds the exchange client.
    exchange_timeout: Duration,
    cache: Mutex<Option<CachedToken>>,
    /// The renewable mint started under the `cache` gate and not yet
    /// consumed. Locked only while `cache` is held. It outlives a cancelled
    /// waiter, so the next caller awaits that same mint instead of starting a
    /// concurrent one.
    pending_mint: Mutex<Option<PendingMint>>,
    /// The credential file an API key's access token is cached in, beside
    /// that key, so every process using it reuses the token; set only in
    /// [`TokenCacheMode::Disk`] mode.
    credentials: Option<CredentialsFile>,
    /// Set once the first short-TTL token is observed, so the operational
    /// warning fires at most once per middleware instance (see [`Self::exchange`]).
    short_ttl_warned: AtomicBool,
    /// The exact Service root this middleware's requests run as, or
    /// `None` for rootless work. An exchanged credential requests it in the
    /// grant; every request also carries it on [`WORKLOAD_UID_HEADER`]. Fixed
    /// for the middleware's lifetime, so its one cache never mixes contexts.
    ///
    /// [`WORKLOAD_UID_HEADER`]: wyrd_spec::auth::WORKLOAD_UID_HEADER
    workload_uid: Option<CardUid>,
    /// The configured deployment environment native Bifrost writes and
    /// gateway calls carry on [`DEPLOYMENT_ENVIRONMENT_HEADER`], or `None` when
    /// unknown. Descriptive context only: it never enters a grant, so renewal
    /// cannot change it.
    ///
    /// [`DEPLOYMENT_ENVIRONMENT_HEADER`]: wyrd_spec::auth::DEPLOYMENT_ENVIRONMENT_HEADER
    deployment_environment: Option<String>,
    /// The route key the caller supplied beside an already-issued access
    /// token; the server refuses it on every request unless it is the
    /// token's own.
    selected_route: Option<TenantSlug>,
    /// The route key `GET /auth/tenant` resolved for this middleware's
    /// credential, which never changes for its lifetime; a failed discovery
    /// leaves it empty. Never held across an await.
    discovered_route: std::sync::Mutex<Option<TenantSlug>>,
    /// The one discovery request in flight: concurrent callers and every
    /// clone share its result, a failure included, and the entry ends with
    /// it, so a later call after a failure discovers afresh.
    discovery: Flights<(), Result<TenantSlug, WyrdError>>,
}

impl Debug for AuthMiddleware {
    /// Prints the credential source (already redacted by its own `Debug`), the
    /// credentials-file handle, and the deployment as the exchange's
    /// normalized, userinfo-free origin. The configured URL spelling is never
    /// printed, so userinfo or a secret-bearing path or query cannot reach a
    /// log line through this value.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("AuthMiddleware")
            .field("credential", &self.credential)
            .field("http_base_url", &self.exchange.origin)
            .field("credentials", &self.credentials)
            .field("workload_uid", &self.workload_uid)
            .field("deployment_environment", &self.deployment_environment)
            .field("selected_route", &self.selected_route)
            .finish_non_exhaustive()
    }
}

/// The refusal of a bearer for a browser session, which authenticates the
/// tenant `/v1` HTTP surface by cookie and never as a token.
fn browser_session_has_no_bearer() -> AuthError {
    AuthError::Client(WyrdClientError::Config {
        field: "credential".to_owned(),
        reason: "a browser session authenticates tenant /v1 HTTP requests only and has no bearer"
            .to_owned(),
    })
}

impl AuthMiddleware {
    /// Build the middleware from a [`ClientConfig`] and a resolved credential.
    ///
    /// The API key is sent only to `{config.http.base_url}/auth/token`. In
    /// [`TokenCacheMode::Disk`] mode a non-stale access token cached in
    /// `credentials.toml` beside that same API key is loaded as the initial
    /// cache, so the token survives process restarts.
    ///
    /// A non-empty `WYRD_WORKLOAD_UID` in [`ClientConfig::environment`] binds
    /// the middleware to that exact root, as [`Self::for_workload`] does; a
    /// rooted middleware caches in memory only. Beside an access token,
    /// [`ClientConfig::tenant`] is the token's route key, so
    /// [`Self::route`] needs no discovery.
    ///
    /// # Arguments
    /// * `config` - Client configuration supplying the HTTP base URL, timeout, token-cache
    ///   mode, and environment.
    /// * `credential` - Resolved credential this middleware exchanges or presents.
    ///
    /// # Errors
    /// Returns [`WyrdClientError::Config`] when `WYRD_WORKLOAD_UID` is not a
    /// UUIDv7 or a tenant selected beside an access token is not a route key,
    /// and [`WyrdClientError::TransportDown`] when another Rustls
    /// provider already owns the process or the underlying Reqwest client
    /// cannot be constructed.
    pub fn new(
        config: &ClientConfig,
        credential: ResolvedCredential,
    ) -> Result<Arc<Self>, WyrdClientError> {
        let credentials = if config.token_cache == TokenCacheMode::Disk {
            config.environment.config_dir().map(CredentialsFile::at)
        } else {
            None
        };
        Self::build(config, credential, credentials)
    }

    /// Construct over a resolved credential file. `new` locates
    /// `credentials.toml` in the configuration directory of
    /// [`ClientConfig::environment`]; tests inject one in a temporary
    /// directory.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::new`].
    fn build(
        config: &ClientConfig,
        credential: ResolvedCredential,
        credentials: Option<CredentialsFile>,
    ) -> Result<Arc<Self>, WyrdClientError> {
        let exchange = TokenExchange::new(&config.http.base_url, config.http.timeout_ms)?;
        let exchange_timeout = Duration::from_millis(config.http.timeout_ms);
        // ponytail: the disk cache holds one token per API key, so only rootless
        // work uses it; a rooted token is re-exchanged once per process. Key the
        // file entry by root if that exchange shows up in startup latency.
        let workload_uid = config
            .environment
            .var("WYRD_WORKLOAD_UID")
            .map(|uid| {
                CardUid::new(uid).map_err(|error| WyrdClientError::Config {
                    field: "WYRD_WORKLOAD_UID".to_owned(),
                    reason: error.to_string(),
                })
            })
            .transpose()?;
        let credentials = credentials.filter(|_| workload_uid.is_none());
        let selected_route = match &credential {
            ResolvedCredential::BearerToken(_) => config
                .tenant
                .as_deref()
                .filter(|tenant| !tenant.is_empty())
                .map(|tenant| {
                    TenantSlug::new(tenant.to_owned()).map_err(|error| WyrdClientError::Config {
                        field: "tenant".to_owned(),
                        reason: error.to_string(),
                    })
                })
                .transpose()?,
            _ => None,
        };

        let initial = match (&credentials, &credential) {
            (Some(file), ResolvedCredential::ApiKey(api_key)) => file
                .cached_api_key_token(api_key, exchange.base_url())
                .map(|cached| CachedToken {
                    access_token: cached.access_token,
                    expires_at: cached.expires_at,
                    tenant: cached.tenant,
                })
                .filter(|entry| !entry.is_stale()),
            _ => None,
        };

        Ok(Arc::new(Self {
            credential,
            exchange,
            exchange_timeout,
            cache: Mutex::new(initial),
            pending_mint: Mutex::new(None),
            credentials,
            short_ttl_warned: AtomicBool::new(false),
            workload_uid,
            deployment_environment: None,
            selected_route,
            discovered_route: std::sync::Mutex::new(None),
            discovery: Flights::default(),
        }))
    }

    /// Test-only constructor that injects the credential file, avoiding any
    /// `HOME`/`~` resolution so disk-cache tests are hermetic.
    ///
    /// # Errors
    /// The errors of [`Self::new`].
    #[cfg(test)]
    fn new_with_credentials(
        config: &ClientConfig,
        credential: ResolvedCredential,
        credentials: Option<CredentialsFile>,
    ) -> Result<Arc<Self>, WyrdClientError> {
        Self::build(config, credential, credentials)
    }

    /// Derive a middleware in which this one acts for the holder of
    /// `subject_token` against `audience`.
    ///
    /// The derived middleware shares this one's `/auth` connection pool and
    /// caches the delegated token in memory only, never on disk. Each exchange
    /// presents this middleware's current bearer as the RFC 8693 actor token,
    /// so the actor's own refresh keeps working underneath. No network call is
    /// made here.
    ///
    /// # Arguments
    /// * `subject_token` - Inbound principal's token presented as the RFC 8693 subject token.
    /// * `audience` - Surface the delegated token is bound to.
    #[must_use]
    pub fn on_behalf_of(
        self: &Arc<Self>,
        subject_token: SecretString,
        audience: TokenAudience,
    ) -> Arc<Self> {
        Arc::new(Self {
            credential: ResolvedCredential::Delegated {
                subject_token,
                audience,
                actor: Arc::clone(self),
            },
            exchange: self.exchange.clone(),
            exchange_timeout: self.exchange_timeout,
            cache: Mutex::new(None),
            pending_mint: Mutex::new(None),
            credentials: None,
            short_ttl_warned: AtomicBool::new(false),
            workload_uid: None,
            deployment_environment: None,
            selected_route: None,
            discovered_route: std::sync::Mutex::new(None),
            discovery: Flights::default(),
        })
    }

    /// Derive a middleware whose requests run as the exact Service
    /// root `uid`.
    ///
    /// The derived middleware shares this one's `/auth` connection pool and
    /// credential but starts with its own empty in-memory cache, so rootless,
    /// R1, and R2 tokens never collide; it never reads or writes the disk
    /// cache. An exchanged credential requests `uid` in its grant and renewal
    /// keeps it; every request carries it on
    /// [`WORKLOAD_UID_HEADER`](wyrd_spec::auth::WORKLOAD_UID_HEADER), which
    /// selects context for a bearer presented as-is. A delegated middleware
    /// rebinds its actor, which does the work, to `uid`. No network call is
    /// made here; the server validates the root on first use.
    ///
    /// # Arguments
    /// * `uid` - Exact Service Card UID the derived middleware runs as.
    #[must_use]
    pub fn for_workload(self: &Arc<Self>, uid: CardUid) -> Arc<Self> {
        self.for_service(uid, self.deployment_environment.clone())
    }

    /// Derive a middleware whose requests run as the exact Service root
    /// `uid` in `deployment_environment`, as [`Self::for_workload`] does.
    ///
    /// The environment rides beside the root on every request and never
    /// enters the grant, so the derived token cache is the root's alone.
    ///
    /// # Arguments
    /// * `uid` - Exact Service Card UID the derived middleware runs as.
    /// * `deployment_environment` - The non-empty configured environment, or
    ///   `None` when unknown.
    #[must_use]
    pub fn for_service(
        self: &Arc<Self>,
        uid: CardUid,
        deployment_environment: Option<String>,
    ) -> Arc<Self> {
        let (credential, workload_uid) = match &self.credential {
            ResolvedCredential::Delegated {
                subject_token,
                audience,
                actor,
            } => (
                ResolvedCredential::Delegated {
                    subject_token: subject_token.clone(),
                    audience: *audience,
                    actor: actor.for_workload(uid),
                },
                None,
            ),
            credential => (credential.clone(), Some(uid)),
        };
        Arc::new(Self {
            credential,
            exchange: self.exchange.clone(),
            exchange_timeout: self.exchange_timeout,
            cache: Mutex::new(None),
            pending_mint: Mutex::new(None),
            credentials: None,
            short_ttl_warned: AtomicBool::new(false),
            workload_uid,
            deployment_environment,
            selected_route: self.selected_route.clone(),
            discovered_route: std::sync::Mutex::new(None),
            discovery: Flights::default(),
        })
    }

    /// The configured deployment environment native Bifrost writes and
    /// gateway calls carry on
    /// [`DEPLOYMENT_ENVIRONMENT_HEADER`](wyrd_spec::auth::DEPLOYMENT_ENVIRONMENT_HEADER),
    /// or `None` when unknown.
    #[must_use]
    pub fn deployment_environment(&self) -> Option<&str> {
        self.deployment_environment.as_deref()
    }

    /// The exact root this middleware's requests run as, or `None` for
    /// rootless work.
    ///
    /// Transports send it on
    /// [`WORKLOAD_UID_HEADER`](wyrd_spec::auth::WORKLOAD_UID_HEADER) beside
    /// every bearer, and the Bifrost `ClientScope` keys its producer pool on
    /// it.
    #[must_use]
    pub fn workload_uid(&self) -> Option<&CardUid> {
        self.workload_uid.as_ref()
    }

    /// The route key the caller explicitly selected beside an already-issued
    /// access token, or `None` when the caller selected none.
    ///
    /// Native Bifrost ingest sends it on
    /// [`TENANT_ROUTE_HEADER`](wyrd_spec::auth::TENANT_ROUTE_HEADER), where
    /// the server refuses it before accepting data unless it is the token's
    /// own; HTTP names it in the request path instead.
    #[must_use]
    pub fn selected_route(&self) -> Option<&TenantSlug> {
        self.selected_route.as_ref()
    }

    /// The credential this middleware authenticates with.
    ///
    /// Exposed so a client-tier owner can fingerprint the secret material it
    /// is already bound to — the Bifrost `ClientScope` keys its producer
    /// pool on `(base URL, credential fingerprint)` — without re-resolving the
    /// credential chain and risking a different answer than the live transport
    /// uses.
    #[must_use]
    pub fn credential(&self) -> &ResolvedCredential {
        &self.credential
    }

    /// The HTTP base URL this middleware exchanges tokens against.
    ///
    /// The same normalized URL [`HttpTransport`](crate::transport::HttpTransport)
    /// joins relative paths onto, so a scope derived from it matches the plane
    /// requests actually reach.
    #[must_use]
    pub fn base_url(&self) -> &str {
        self.exchange.base_url()
    }

    /// The longest one token exchange may take.
    ///
    /// A caller that bounds an operation including [`Self::bearer`] or
    /// [`Self::force_refresh`], such as a retrying transport, sizes its budget
    /// from this value instead of restating the HTTP configuration.
    #[must_use]
    pub(crate) fn exchange_timeout(&self) -> Duration {
        self.exchange_timeout
    }

    /// Return the current access token, exchanging or refreshing as needed.
    ///
    /// For an [`ResolvedCredential::ApiKey`]: reads the cache and returns the
    /// cached token when it is still fresh; otherwise takes the exchange gate,
    /// re-reads under the gate (so N racing callers cause exactly one
    /// `/auth/token` round-trip), and exchanges the API key once. A
    /// [`ResolvedCredential::BearerToken`] is returned directly without
    /// exchange. A [`ResolvedCredential::WorkloadJwt`] follows the same
    /// cache/single-flight path as the API key, exchanging the ambient OIDC
    /// assertion via the `jwt-bearer` grant. A [`ResolvedCredential::Delegated`]
    /// follows it too, running the RFC 8693 token exchange. A
    /// [`ResolvedCredential::Renewable`] source reuses its cached token too
    /// until the refresh skew.
    ///
    /// # Errors
    /// Returns [`AuthError::Client`] on transport failure, an invalid tenant
    /// slug, or a [`ResolvedCredential::BrowserSession`], which has no bearer;
    /// or [`AuthError::Server`] when the server rejects the credential.
    pub async fn bearer(&self) -> Result<SecretBearer, AuthError> {
        match &self.credential {
            ResolvedCredential::Renewable(source) => {
                let mut cache = self.cache.lock().await;
                if let Some(entry) = cache.as_ref()
                    && !entry.is_stale()
                {
                    return Ok(entry.access_token.clone());
                }
                self.mint_into(source, &mut cache).await
            }
            ResolvedCredential::BearerToken(token) => {
                Ok(SecretBearer::new(token.expose_secret().to_owned()))
            }
            ResolvedCredential::WorkloadJwt { jwt, tenant } => {
                let mut cache = self.cache.lock().await;
                if let Some(entry) = cache.as_ref()
                    && !entry.is_stale()
                {
                    return Ok(entry.access_token.clone());
                }
                self.exchange_workload_and_store(jwt, tenant, &mut cache)
                    .await
            }
            ResolvedCredential::ApiKey(api_key) => {
                let mut cache = self.cache.lock().await;
                if let Some(entry) = cache.as_ref()
                    && !entry.is_stale()
                {
                    return Ok(entry.access_token.clone());
                }
                self.exchange_and_store(api_key, &mut cache).await
            }
            ResolvedCredential::Delegated {
                subject_token,
                audience,
                actor,
            } => {
                let mut cache = self.cache.lock().await;
                if let Some(entry) = cache.as_ref()
                    && !entry.is_stale()
                {
                    return Ok(entry.access_token.clone());
                }
                let entry = self
                    .exchange_delegated(subject_token, *audience, actor)
                    .await?;
                Ok(self.store(entry, &mut cache))
            }
            ResolvedCredential::BrowserSession(_) => Err(browser_session_has_no_bearer()),
        }
    }

    /// The route key of the tenant this middleware's credential belongs to,
    /// the `{tenantKey}` of its `/v1/tenants/{tenantKey}/...` paths.
    ///
    /// Resolved without decoding any token, in order: the key selected beside
    /// an access token; a browser session's cookie name; the key the current
    /// grant named, published with its token by [`Self::bearer`]; and
    /// otherwise one `GET /auth/tenant` with the current bearer, kept for the
    /// middleware's lifetime. Concurrent callers share that one request and
    /// its result, a refusal included; a refused discovery is returned as is,
    /// never replaced by a guess, and the next call after it asks again.
    /// When the server refuses the token itself (`401`) and the credential
    /// can be re-exchanged, the shared discovery re-exchanges it once and
    /// takes the route the replacement grant names; any other failure, or a
    /// refusal of a bare access token, is returned without an exchange.
    ///
    /// # Errors
    /// The stable Wyrd form ([`AuthError::into_wyrd`]) of the errors of
    /// [`Self::bearer`], of a session cookie that names no route key, and of
    /// the discovery request's refusal or transport failure.
    pub async fn route(&self) -> Result<TenantSlug, WyrdError> {
        if let Some(route) = &self.selected_route {
            return Ok(route.clone());
        }
        match &self.credential {
            ResolvedCredential::BrowserSession(session) => {
                return session
                    .tenant()
                    .map_err(|error| AuthError::from(error).into_wyrd());
            }
            ResolvedCredential::BearerToken(_) => {}
            _ => {
                Box::pin(self.bearer())
                    .await
                    .map_err(AuthError::into_wyrd)?;
                if let Some(route) = self
                    .cache
                    .lock()
                    .await
                    .as_ref()
                    .and_then(|entry| entry.tenant.clone())
                {
                    return Ok(route);
                }
            }
        }
        if let Some(route) = self.discovered() {
            return Ok(route);
        }
        Box::pin(self.discovery.share((), async {
            // A caller arriving just after an earlier discovery ended finds
            // its key here rather than asking again.
            if let Some(route) = self.discovered() {
                return Ok(route);
            }
            let bearer = Box::pin(self.bearer())
                .await
                .map_err(AuthError::into_wyrd)?;
            let route = match self.exchange.tenant(&bearer).await {
                // A server refusing a token this middleware can re-exchange,
                // such as a locally fresh cached one it no longer accepts,
                // gets one re-exchange inside the shared discovery, so
                // concurrent callers cause one. Its grant names the route
                // beside the replacement token; a refused replacement fails
                // here, before any product request.
                Err(AuthError::Server(refused))
                    if refused.status() == 401 && self.reexchanges_on_refusal() =>
                {
                    Box::pin(self.force_refresh())
                        .await
                        .map_err(AuthError::into_wyrd)?;
                    if let Some(route) = self.granted_route().await {
                        return Ok(route);
                    }
                    let bearer = Box::pin(self.bearer())
                        .await
                        .map_err(AuthError::into_wyrd)?;
                    self.exchange
                        .tenant(&bearer)
                        .await
                        .map_err(AuthError::into_wyrd)?
                }
                discovered => discovered.map_err(AuthError::into_wyrd)?,
            };
            *self
                .discovered_route
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(route.clone());
            Ok(route)
        }))
        .await
    }

    /// Whether a server refusal of this middleware's token may be answered
    /// by re-exchanging its credential: an API key, a workload assertion or
    /// a delegation can mint a replacement, while a bare access token, a
    /// saved human login (renewed by its own source) and a browser session
    /// cannot be re-exchanged here.
    fn reexchanges_on_refusal(&self) -> bool {
        matches!(
            self.credential,
            ResolvedCredential::ApiKey(_)
                | ResolvedCredential::WorkloadJwt { .. }
                | ResolvedCredential::Delegated { .. }
        )
    }

    /// The route key the current grant named beside its cached token.
    async fn granted_route(&self) -> Option<TenantSlug> {
        self.cache
            .lock()
            .await
            .as_ref()
            .and_then(|entry| entry.tenant.clone())
    }

    /// The route key an earlier discovery resolved, if one succeeded.
    fn discovered(&self) -> Option<TenantSlug> {
        self.discovered_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Unconditionally re-exchange the credential, replacing the cache.
    ///
    /// The reactive `401` path. The replay-safe HTTP/gRPC transport calls this
    /// after a rejected request, then retries that request once. The native
    /// gateway call, which is not replay-safe, calls it without retrying so
    /// only later calls carry the renewed bearer. Takes the same single-flight
    /// gate as [`AuthMiddleware::bearer`].
    ///
    /// # Errors
    /// Returns [`AuthError::Client`] on transport failure or an unsupported
    /// credential, including a browser session, or [`AuthError::Server`] when
    /// the server rejects the key.
    pub async fn force_refresh(&self) -> Result<SecretBearer, AuthError> {
        match &self.credential {
            ResolvedCredential::Renewable(source) => {
                let mut cache = self.cache.lock().await;
                self.mint_into(source, &mut cache).await
            }
            ResolvedCredential::BearerToken(token) => {
                Ok(SecretBearer::new(token.expose_secret().to_owned()))
            }
            ResolvedCredential::WorkloadJwt { jwt, tenant } => {
                let mut cache = self.cache.lock().await;
                self.exchange_workload_and_store(jwt, tenant, &mut cache)
                    .await
            }
            ResolvedCredential::ApiKey(api_key) => {
                let mut cache = self.cache.lock().await;
                self.exchange_and_store(api_key, &mut cache).await
            }
            ResolvedCredential::Delegated {
                subject_token,
                audience,
                actor,
            } => {
                let mut cache = self.cache.lock().await;
                let entry = self
                    .exchange_delegated(subject_token, *audience, actor)
                    .await?;
                Ok(self.store(entry, &mut cache))
            }
            ResolvedCredential::BrowserSession(_) => Err(browser_session_has_no_bearer()),
        }
    }

    /// Exchange the API key, cache the result beside that key in
    /// `credentials.toml` ([`Self::persist`]), and replace the in-memory
    /// cache. The shared post-exchange tail of [`AuthMiddleware::bearer`] and
    /// [`AuthMiddleware::force_refresh`]; the caller holds the exchange gate.
    ///
    /// # Errors
    /// The exchange's [`AuthError`]; a failed cache write is not an error.
    async fn exchange_and_store(
        &self,
        api_key: &SecretString,
        cache: &mut Option<CachedToken>,
    ) -> Result<SecretBearer, AuthError> {
        let entry = self.exchange(api_key).await?;
        self.persist(api_key, &entry).await;
        Ok(self.store(entry, cache))
    }

    /// Exchange the workload JWT and replace the in-memory cache. The [`ResolvedCredential::WorkloadJwt`] analogue of
    /// [`AuthMiddleware::exchange_and_store`]; the caller holds the exchange gate
    /// and both credentials share the one cache.
    async fn exchange_workload_and_store(
        &self,
        jwt: &SecretString,
        tenant: &str,
        cache: &mut Option<CachedToken>,
    ) -> Result<SecretBearer, AuthError> {
        let entry = self.exchange_workload(jwt, tenant).await?;
        Ok(self.store(entry, cache))
    }

    /// Mint a fresh token from `source` and replace the in-memory cache.
    ///
    /// The [`ResolvedCredential::Renewable`] tail of [`AuthMiddleware::bearer`]
    /// and [`AuthMiddleware::force_refresh`]; the caller holds the exchange gate,
    /// so racing callers mint once. Unlike an exchanged token, a minted token is
    /// never persisted: the source mints again after a restart.
    ///
    /// The synchronous [`AccessTokenSource::mint`] may block, so it runs on
    /// Tokio's blocking pool and this future stays pollable: a caller's timeout
    /// can abandon it while the mint is still running. The running mint is kept
    /// in `pending_mint` until a caller receives its result, so a caller
    /// arriving after a cancelled one awaits that mint rather than starting
    /// another; at most one mint runs per middleware.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Client`] with the source's error when minting fails;
    /// the cache is left unchanged.
    ///
    /// # Cancellation
    ///
    /// Dropping the future releases the gate without touching the cache. An
    /// already started mint keeps running and stays pending; its token is
    /// installed only by the next caller that awaits it.
    ///
    /// # Panics
    ///
    /// Panics when the source's `mint` panics.
    async fn mint_into(
        &self,
        source: &Arc<dyn AccessTokenSource>,
        cache: &mut Option<CachedToken>,
    ) -> Result<SecretBearer, AuthError> {
        let mut pending = self.pending_mint.lock().await;
        let mint = pending.get_or_insert_with(|| {
            let source = Arc::clone(source);
            tokio::task::spawn_blocking(move || source.mint())
        });
        let joined = mint.await;
        *pending = None;
        let minted = joined.expect("renewable mint task joins")?;
        let bearer = minted.access_token.clone();
        *cache = Some(CachedToken {
            access_token: minted.access_token,
            expires_at: minted.expires_at,
            tenant: minted.tenant,
        });
        Ok(bearer)
    }

    /// Replace the in-memory cache with a freshly exchanged token,
    /// returning the access bearer. The shared cache-write tail of every
    /// exchange path.
    fn store(&self, entry: CachedToken, cache: &mut Option<CachedToken>) -> SecretBearer {
        let bearer = entry.access_token.clone();
        *cache = Some(entry);
        bearer
    }

    /// Forward an inbound `wyrd-request-id` or mint a fresh UUIDv7.
    ///
    /// The id spine is independent of `traceparent`. A non-empty `inbound` id is
    /// forwarded verbatim; otherwise a new UUIDv7 is minted.
    ///
    /// # Arguments
    /// * `inbound` - Caller-supplied request id; `None` or an empty string mints a fresh
    ///   UUIDv7.
    #[must_use]
    pub fn request_id(&self, inbound: Option<&str>) -> String {
        let id = match inbound {
            Some(value) if !value.is_empty() => value.to_owned(),
            _ => Uuid::now_v7().to_string(),
        };
        tracing::trace!(target: "wyrd.client.request", wyrd_request_id = %id, "resolved wyrd-request-id");
        id
    }

    /// Exchange the API key for an access token at `/auth/token`, requesting
    /// this middleware's workload root when it has one.
    ///
    /// # Errors
    /// Returns the [`AuthError`] the exchange produced: a transport failure, or
    /// [`AuthError::Server`] carrying the server's refusal of the key.
    async fn exchange(&self, api_key: &SecretString) -> Result<CachedToken, AuthError> {
        let request = TokenRequest::TokenExchange {
            subject_token: SecretBearer::new(api_key.expose_secret().to_owned()),
            subject_token_type: ExchangeTokenType::ApiKey,
            actor_token: None,
            actor_token_type: None,
            audience: None,
            workload_uid: self.workload_uid.clone(),
        };
        self.post_token_request(request).await
    }

    /// Exchange the workload OIDC assertion for an access token at `/auth/token`
    /// via the `jwt-bearer` grant, requesting this middleware's workload root
    /// when it has one.
    ///
    /// The tenant slug is validated client-side first: an invalid slug is a
    /// client-local [`WyrdClientError::Config`] surfaced before any network call.
    ///
    /// # Errors
    /// Returns [`AuthError::Client`] wrapping [`WyrdClientError::Config`] when
    /// `tenant` is not a valid tenant slug, and otherwise the exchange's
    /// transport failure or [`AuthError::Server`] carrying the server's refusal.
    async fn exchange_workload(
        &self,
        jwt: &SecretString,
        tenant: &str,
    ) -> Result<CachedToken, AuthError> {
        let tenant = TenantSlug::new(tenant.to_owned()).map_err(|err| {
            AuthError::Client(WyrdClientError::Config {
                field: "tenant".to_owned(),
                reason: format!("invalid workload tenant slug: {err}"),
            })
        })?;
        let request = TokenRequest::JwtBearer {
            assertion: SecretBearer::new(jwt.expose_secret().to_owned()),
            tenant: Some(tenant),
            workload_uid: self.workload_uid.clone(),
        };
        self.post_token_request(request).await
    }

    /// Run the RFC 8693 exchange: `actor`'s current bearer acts for the holder
    /// of `subject_token`, bound to `audience`.
    ///
    /// # Errors
    /// Returns the actor's own [`AuthError`] when it cannot produce a bearer,
    /// and otherwise the exchange's transport failure or server refusal.
    async fn exchange_delegated(
        &self,
        subject_token: &SecretString,
        audience: TokenAudience,
        actor: &AuthMiddleware,
    ) -> Result<CachedToken, AuthError> {
        let request = TokenRequest::TokenExchange {
            subject_token: SecretBearer::new(subject_token.expose_secret().to_owned()),
            subject_token_type: ExchangeTokenType::AccessToken,
            // Boxed because the actor may itself be delegated, which makes
            // `bearer` recursive.
            actor_token: Some(Box::pin(actor.bearer()).await?),
            actor_token_type: Some(ExchangeTokenType::AccessToken),
            audience: Some(audience),
            workload_uid: None,
        };
        self.post_token_request(request).await
    }

    /// POST a token request to `/auth/token`, map a refusal into
    /// [`AuthError::Server`], and decode the success
    /// body into a [`CachedToken`]. The shared POST/decode tail of every grant.
    ///
    /// # Errors
    /// Returns the [`AuthError`] the exchange produced: a transport failure, or
    /// [`AuthError::Server`] carrying the server's refusal.
    async fn post_token_request(&self, request: TokenRequest) -> Result<CachedToken, AuthError> {
        let token = self.exchange.grant("/auth/token", &request).await?;
        let expires_at = expires_at(token.expires_in);
        self.warn_if_short_ttl(expires_at);
        // `token.refresh_token` is intentionally dropped here: never cached,
        // never written to disk. The durable secret is re-exchanged instead.
        Ok(CachedToken {
            access_token: token.access_token,
            expires_at,
            tenant: token.tenant,
        })
    }

    /// Warn once if the issued access TTL is below `2 × REFRESH_SKEW_SECONDS`.
    ///
    /// The proactive-refresh skew is a fixed [`REFRESH_SKEW_SECONDS`]. When the
    /// server issues a token whose lifetime is under twice that, the cache is
    /// effectively always stale and every call re-exchanges. This is a server
    /// misconfiguration, not a client bug, so the client logs an operational
    /// warning (once) rather than changing the documented skew.
    fn warn_if_short_ttl(&self, expires_at: DateTime<Utc>) {
        let ttl = expires_at - Utc::now();
        if ttl < chrono::Duration::seconds(2 * REFRESH_SKEW_SECONDS)
            && !self.short_ttl_warned.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                target: "wyrd.client.auth",
                ttl_seconds = ttl.num_seconds(),
                refresh_skew_seconds = REFRESH_SKEW_SECONDS,
                "server-issued access TTL is below 2x the refresh skew; the token \
                 cache will refresh on nearly every call"
            );
        }
    }

    /// Cache an API key's freshly exchanged access token beside that key in
    /// `credentials.toml`, in [`TokenCacheMode::Disk`] mode, together with
    /// its expiry, this exchange's origin and the route key its grant named,
    /// so a later process reuses the route only for the same key and origin.
    ///
    /// The write takes the credential file's lock and may wait for another
    /// process, so it runs on the blocking pool. Best-effort: a key that is
    /// not `[default].api_key`, an unsafe file, or a failed write leaves the
    /// token in memory only and never fails the exchange.
    async fn persist(&self, api_key: &SecretString, entry: &CachedToken) {
        let Some(file) = self.credentials.clone() else {
            return;
        };
        let api_key = api_key.clone();
        let origin = self.exchange.base_url().to_owned();
        let access_token = entry.access_token.clone();
        let expires_at = entry.expires_at;
        let tenant = entry.tenant.clone();
        let written = tokio::task::spawn_blocking(move || {
            file.cache_api_key_token(
                &api_key,
                &origin,
                &access_token,
                expires_at,
                tenant.as_ref(),
            )
        })
        .await;
        if let Ok(Err(error)) = written {
            tracing::debug!(target: "wyrd.client.auth", %error, "API key access token not cached");
        }
    }
}

/// Map a `reqwest` transport error to [`WyrdClientError::TransportDown`].
fn transport_down(err: reqwest::Error) -> AuthError {
    AuthError::Client(WyrdClientError::TransportDown {
        transport: "http".to_owned(),
        message: err.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use chrono::Utc;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    use super::{
        AuthError, AuthMiddleware, CachedToken, StandardDeviceAuthorizationResponse, TokenExchange,
    };
    use crate::config::{ClientConfig, TokenCacheMode};
    use crate::credentials_file::CredentialsFile;
    use crate::environment::Environment;
    use crate::error::WyrdClientError;
    use crate::saved_login::{SavedLogin, SavedLogins};
    use crate::transport::credential::{AccessTokenSource, MintedAccessToken, ResolvedCredential};
    use wyrd_spec::auth::{SecretBearer, TokenRequest};
    use wyrd_spec::ids::{CardUid, TenantSlug};

    struct MockServer {
        base_url: String,
        hits: Arc<AtomicUsize>,
        _handle: tokio::task::JoinHandle<()>,
    }

    async fn spawn_mock(status_line: &str, body: String) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_loop = hits.clone();
        let response = format!(
            "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body,
        );
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                hits_loop.fetch_add(1, Ordering::SeqCst);
                let response = response.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        MockServer {
            base_url: format!("http://{addr}"),
            hits,
            _handle: handle,
        }
    }

    /// Builds a mock `/auth/token` success body in the RFC 6749 §5.1 shape
    /// both the `oauth2` grants and the form POSTs decode: a relative
    /// `expires_in` lifetime, and a refresh token the API-key middleware must
    /// drop rather than cache.
    fn token_body(access: &str, expires_in_secs: i64) -> String {
        serde_json::json!({
            "access_token": access,
            "refresh_token": "refresh-should-drop",
            "token_type": "Bearer",
            "expires_in": expires_in_secs,
        })
        .to_string()
    }

    fn config_for(base_url: String, cache: TokenCacheMode) -> ClientConfig {
        let mut config = ClientConfig::default();
        config.http.base_url = base_url;
        config.token_cache = cache;
        config
    }

    fn api_key_credential() -> ResolvedCredential {
        ResolvedCredential::ApiKey("api-key-value".to_owned().into())
    }

    fn workload_jwt_credential(tenant: &str) -> ResolvedCredential {
        ResolvedCredential::WorkloadJwt {
            jwt: "workload-oidc-assertion".to_owned().into(),
            tenant: tenant.to_owned(),
        }
    }

    #[tokio::test]
    async fn exchange_caches_access_token_and_drops_refresh() {
        let mock = spawn_mock("HTTP/1.1 200 OK", token_body("access-123", 3600)).await;
        let mw = AuthMiddleware::new(
            &config_for(mock.base_url.clone(), TokenCacheMode::InMemory),
            api_key_credential(),
        )
        .expect("middleware builds");

        let bearer = mw.bearer().await.expect("exchange succeeds");
        assert_eq!(bearer.expose(), "access-123");
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);

        // Second call is served from cache: no new round-trip.
        let again = mw.bearer().await.expect("cached");
        assert_eq!(again.expose(), "access-123");
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            1,
            "fresh token must be served from cache"
        );
    }

    #[test]
    fn is_stale_true_at_and_within_skew_boundary() {
        let inside = CachedToken {
            access_token: SecretBearer::new("x".to_owned()),
            expires_at: Utc::now() + chrono::Duration::seconds(20),
            tenant: None,
        };
        assert!(inside.is_stale(), "20s < 30s skew must be stale");

        let boundary = CachedToken {
            access_token: SecretBearer::new("x".to_owned()),
            expires_at: Utc::now() + chrono::Duration::seconds(30),
            tenant: None,
        };
        assert!(boundary.is_stale(), "exactly at 30s skew boundary is stale");
    }

    #[test]
    fn is_stale_false_outside_skew() {
        let fresh = CachedToken {
            access_token: SecretBearer::new("x".to_owned()),
            expires_at: Utc::now() + chrono::Duration::seconds(120),
            tenant: None,
        };
        assert!(!fresh.is_stale());
    }

    #[tokio::test]
    async fn force_refresh_re_exchanges_once() {
        let mock = spawn_mock("HTTP/1.1 200 OK", token_body("access-1", 3600)).await;
        let mw = AuthMiddleware::new(
            &config_for(mock.base_url.clone(), TokenCacheMode::InMemory),
            api_key_credential(),
        )
        .expect("middleware builds");

        let _ = mw.bearer().await.expect("first exchange");
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
        let _ = mw.force_refresh().await.expect("forced re-exchange");
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            2,
            "force_refresh must perform exactly one additional exchange"
        );
    }

    /// A delegated middleware exchanges once (after the actor's own exchange),
    /// serves the result from its memory cache, re-exchanges exactly once on a
    /// forced refresh while reusing the actor's cached bearer, and never prints
    /// the subject token.
    ///
    /// # Panics
    /// Panics when an exchange fails or a hit count or redaction check differs.
    #[tokio::test]
    async fn on_behalf_of_caches_the_exchange_and_redacts_the_subject() {
        let mock = spawn_mock("HTTP/1.1 200 OK", token_body("delegated-1", 3600)).await;
        let actor = AuthMiddleware::new(
            &config_for(mock.base_url.clone(), TokenCacheMode::InMemory),
            api_key_credential(),
        )
        .expect("middleware builds");
        let delegated = actor.on_behalf_of(
            "subject-secret".to_owned().into(),
            wyrd_spec::auth::TokenAudience::Bifrost,
        );

        let bearer = delegated.bearer().await.expect("delegated exchange");
        assert_eq!(bearer.expose(), "delegated-1");
        assert_eq!(mock.hits.load(Ordering::SeqCst), 2, "actor then exchange");
        delegated.bearer().await.expect("cached");
        assert_eq!(mock.hits.load(Ordering::SeqCst), 2, "served from cache");
        delegated.force_refresh().await.expect("forced re-exchange");
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            3,
            "only the delegated exchange repeats"
        );

        assert!(delegated.credentials.is_none(), "never persisted to disk");
        let debug = format!("{delegated:?}");
        assert!(!debug.contains("subject-secret"), "{debug}");
        assert!(debug.contains("Bifrost"), "{debug}");
    }

    #[tokio::test]
    async fn stale_token_re_exchanges_without_error() {
        // expires_at is immediately within the 30s skew, so every read is stale.
        let mock = spawn_mock("HTTP/1.1 200 OK", token_body("access-stale", 5)).await;
        let mw = AuthMiddleware::new(
            &config_for(mock.base_url.clone(), TokenCacheMode::InMemory),
            api_key_credential(),
        )
        .expect("middleware builds");

        let first = mw.bearer().await.expect("first exchange ok");
        let second = mw.bearer().await.expect("stale token never errors");
        assert_eq!(first.expose(), second.expose());
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            2,
            "a stale cached token must trigger a fresh exchange, not an error"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_bearer_callers_single_flight() {
        let mock = spawn_mock("HTTP/1.1 200 OK", token_body("access-shared", 3600)).await;
        let mw = AuthMiddleware::new(
            &config_for(mock.base_url.clone(), TokenCacheMode::InMemory),
            api_key_credential(),
        )
        .expect("middleware builds");

        let mut handles = Vec::new();
        for _ in 0..16 {
            let mw = mw.clone();
            handles.push(tokio::spawn(async move {
                mw.bearer()
                    .await
                    .expect("concurrent bearer ok")
                    .expose()
                    .to_owned()
            }));
        }
        for handle in handles {
            assert_eq!(handle.await.expect("task joins"), "access-shared");
        }
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            1,
            "N concurrent callers on an empty cache must trigger exactly one exchange"
        );
    }

    #[tokio::test]
    async fn revoked_key_maps_to_wyrd_error() {
        let body = serde_json::json!({
            "type": "https://wyrd.dev/problems/WYRD_AUTH_401_API_KEY_INVALID",
            "title": "API key not found, revoked, or hash mismatch",
            "status": 401,
            "code": "WYRD_AUTH_401_API_KEY_INVALID",
            "detail": "API key revoked",
            "details": {},
        })
        .to_string();
        let mock = spawn_mock("HTTP/1.1 401 Unauthorized", body).await;
        let mw = AuthMiddleware::new(
            &config_for(mock.base_url.clone(), TokenCacheMode::InMemory),
            api_key_credential(),
        )
        .expect("middleware builds");

        let err = mw.bearer().await.expect_err("revoked key must fail");
        match err {
            AuthError::Server(wyrd) => {
                // The mapper reconstructs the typed variant for this catalog
                // code, so it keeps its real code and 401 status rather than
                // collapsing into the 502 catch-all.
                assert_eq!(
                    wyrd.code(),
                    "WYRD_AUTH_401_API_KEY_INVALID",
                    "the revoked-key code must be preserved in the mapped WyrdError"
                );
                assert_eq!(
                    wyrd.status(),
                    401,
                    "revoked-key status must be 401, not the 502 catch-all"
                );
            }
            AuthError::Client(other) => panic!("expected server error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn workload_exchange_caches_and_serves_from_shared_cache() {
        let mock = spawn_mock("HTTP/1.1 200 OK", token_body("workload-access", 3600)).await;
        let mw = AuthMiddleware::new(
            &config_for(mock.base_url.clone(), TokenCacheMode::InMemory),
            workload_jwt_credential("acme"),
        )
        .expect("middleware builds");

        let bearer = mw.bearer().await.expect("workload exchange succeeds");
        assert_eq!(bearer.expose(), "workload-access");
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);

        // Second call is served from the same cache the API-key path uses.
        let again = mw.bearer().await.expect("cached");
        assert_eq!(again.expose(), "workload-access");
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            1,
            "a fresh workload token must be served from cache, not re-exchanged"
        );
    }

    #[tokio::test]
    async fn workload_force_refresh_re_exchanges_once() {
        let mock = spawn_mock("HTTP/1.1 200 OK", token_body("workload-1", 3600)).await;
        let mw = AuthMiddleware::new(
            &config_for(mock.base_url.clone(), TokenCacheMode::InMemory),
            workload_jwt_credential("acme"),
        )
        .expect("middleware builds");

        let _ = mw.bearer().await.expect("first workload exchange");
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
        let _ = mw
            .force_refresh()
            .await
            .expect("forced workload re-exchange");
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            2,
            "force_refresh must perform exactly one additional workload exchange"
        );
    }

    #[tokio::test]
    async fn workload_invalid_tenant_slug_is_client_error_preflight() {
        let mock = spawn_mock("HTTP/1.1 200 OK", token_body("never-issued", 3600)).await;
        let mw = AuthMiddleware::new(
            &config_for(mock.base_url.clone(), TokenCacheMode::InMemory),
            workload_jwt_credential("INVALID SLUG!"),
        )
        .expect("middleware builds");

        let err = mw
            .bearer()
            .await
            .expect_err("invalid tenant slug must fail");
        match err {
            AuthError::Client(WyrdClientError::Config { field, .. }) => {
                assert_eq!(field, "tenant");
            }
            other => panic!("expected client-local config error, got {other:?}"),
        }
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            0,
            "an invalid tenant slug must be rejected before any network call"
        );
    }

    #[tokio::test]
    async fn workload_server_rejection_maps_to_server_error() {
        let body = serde_json::json!({
            "type": "https://wyrd.dev/problems/WYRD_AUTH_401_INVALID_TOKEN",
            "title": "Token rejected",
            "status": 401,
            "code": "WYRD_AUTH_401_INVALID_TOKEN",
            "detail": "workload assertion rejected",
            "details": {},
        })
        .to_string();
        let mock = spawn_mock("HTTP/1.1 401 Unauthorized", body).await;
        let mw = AuthMiddleware::new(
            &config_for(mock.base_url.clone(), TokenCacheMode::InMemory),
            workload_jwt_credential("acme"),
        )
        .expect("middleware builds");

        let err = mw
            .bearer()
            .await
            .expect_err("server rejection of workload assertion must fail");
        match err {
            AuthError::Server(_) => {}
            AuthError::Client(other) => panic!("expected server error, got {other:?}"),
        }
    }

    #[test]
    fn cached_token_debug_redacts_secret() {
        let entry = CachedToken {
            access_token: SecretBearer::new("top-secret-token".to_owned()),
            expires_at: Utc::now(),
            tenant: None,
        };
        let debug = format!("{entry:?}");
        assert!(debug.contains("REDACTED"));
        assert!(!debug.contains("top-secret-token"));
    }

    /// Write a private `credentials.toml` holding `[default].api_key` and a
    /// user comment into a fresh directory.
    ///
    /// # Panics
    ///
    /// Panics when the temporary directory or file cannot be created.
    fn credentials_dir() -> tempfile::TempDir {
        let dir = crate::credentials_file::private_tempdir();
        let path = dir.path().join("credentials.toml");
        std::fs::write(
            &path,
            "# kept by the user\n[default]\napi_key = \"api-key-value\"\n",
        )
        .expect("write credentials");
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod credentials");
        dir
    }

    /// How the routing double answers `POST /auth/token`.
    #[derive(Clone, Copy)]
    enum Exchange {
        /// Grant a fresh token naming route key `acme`.
        Grants,
        /// Refuse the credential with `401 invalid_client`.
        Refuses,
    }

    /// How the routing double answers `GET /auth/tenant`.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Discovery {
        /// `401` for the restored token, `acme` for any other.
        RefusesRestored,
        /// `legacy` for the restored token, `acme` for any other: the
        /// previous key's bearer is still valid, so only the client can keep
        /// it from being used.
        AcceptsRestored,
        /// `503` for every token: an outage, not a credential refusal.
        Unavailable,
    }

    /// The token an earlier client cached on disk.
    const RESTORED_TOKEN: &str = "restored-access";

    /// A loopback double of the token, discovery and one product route,
    /// recording each request as `METHOD path bearer` in arrival order.
    ///
    /// The token grant names route key `acme` and holds briefly, so
    /// concurrent callers overlap it; a product request answers `200 {}`
    /// for any bearer, except the restored one unless `discovery` is
    /// [`Discovery::AcceptsRestored`].
    async fn spawn_routes(
        exchange: Exchange,
        discovery: Discovery,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base_url = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 4096];
                    let head = loop {
                        let Ok(read) = stream.read(&mut buf).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        request.extend_from_slice(&buf[..read]);
                        let text = String::from_utf8_lossy(&request).into_owned();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let length = head
                                .lines()
                                .find_map(|line| {
                                    line.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|value| value.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            if body.len() >= length {
                                break head.to_owned();
                            }
                        }
                    };
                    let mut line = head.lines().next().unwrap_or_default().split(' ');
                    let (method, path) = (
                        line.next().unwrap_or_default().to_owned(),
                        line.next().unwrap_or_default().to_owned(),
                    );
                    let bearer = head
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .starts_with("x-wyrd-access-token:")
                                .then(|| line.rsplit(' ').next().unwrap_or_default().to_owned())
                        })
                        .unwrap_or_default();
                    log.lock()
                        .expect("log")
                        .push(format!("{method} {path} {bearer}").trim_end().to_owned());
                    let problem = |status: u16, code: &str| {
                        serde_json::json!({
                            "type": format!("https://docs.wyrd.dev/errors/{code}"),
                            "title": "refused",
                            "status": status,
                            "code": code,
                            "detail": "refused by the double",
                        })
                        .to_string()
                    };
                    let (status, body) = match (method.as_str(), path.as_str()) {
                        ("POST", "/auth/token") => {
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            match exchange {
                                Exchange::Grants => (
                                    "200 OK",
                                    serde_json::json!({
                                        "access_token": "replacement-access",
                                        "token_type": "Bearer",
                                        "expires_in": 3600,
                                        "tenant": "acme",
                                    })
                                    .to_string(),
                                ),
                                Exchange::Refuses => (
                                    "401 Unauthorized",
                                    serde_json::json!({
                                        "error": "invalid_client",
                                        "error_description": "the API key is revoked",
                                    })
                                    .to_string(),
                                ),
                            }
                        }
                        ("GET", "/auth/tenant") => match discovery {
                            Discovery::Unavailable => (
                                "503 Service Unavailable",
                                problem(503, "WYRD_AUTH_503_VERIFY_UNAVAILABLE"),
                            ),
                            Discovery::RefusesRestored if bearer == RESTORED_TOKEN => (
                                "401 Unauthorized",
                                problem(401, "WYRD_AUTH_401_INVALID_TOKEN"),
                            ),
                            Discovery::AcceptsRestored if bearer == RESTORED_TOKEN => (
                                "200 OK",
                                serde_json::json!({"tenant": "legacy"}).to_string(),
                            ),
                            Discovery::RefusesRestored | Discovery::AcceptsRestored => {
                                ("200 OK", serde_json::json!({"tenant": "acme"}).to_string())
                            }
                        },
                        _ if bearer == RESTORED_TOKEN
                            && discovery != Discovery::AcceptsRestored =>
                        {
                            (
                                "401 Unauthorized",
                                problem(401, "WYRD_AUTH_401_INVALID_TOKEN"),
                            )
                        }
                        _ => ("200 OK", "{}".to_owned()),
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (base_url, seen)
    }

    /// The requests the routing double has recorded so far, in arrival order.
    fn recorded(seen: &Mutex<Vec<String>>) -> Vec<String> {
        seen.lock().expect("log").clone()
    }

    /// A product read through the shared HTTP transport over `auth`.
    async fn product_read(
        base_url: &str,
        auth: &Arc<AuthMiddleware>,
    ) -> Result<serde_json::Value, wyrd_spec::error::WyrdError> {
        crate::transport::HttpTransport::new(
            &crate::transport::HttpConfig {
                base_url: base_url.to_owned(),
                ..crate::transport::HttpConfig::default()
            },
            Arc::clone(auth),
        )
        .expect("transport builds")
        .request_json::<(), serde_json::Value>(reqwest::Method::GET, "/v1/cards/inventory", None)
        .await
    }

    /// Write a `[default]` profile holding `api_key` and a locally fresh
    /// [`RESTORED_TOKEN`] from an earlier client, followed by `attribution`
    /// lines.
    ///
    /// # Panics
    ///
    /// Panics when the file cannot be written.
    fn restored_entry(dir: &tempfile::TempDir, api_key: &str, attribution: &str) {
        let path = dir.path().join("credentials.toml");
        let expires = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        std::fs::write(
            &path,
            format!(
                "[default]\napi_key = \"{api_key}\"\naccess_token = \"{RESTORED_TOKEN}\"\n\
                 access_expires_at = \"{expires}\"\n{attribution}"
            ),
        )
        .expect("write credentials");
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod credentials");
    }

    /// The profile a client written before grant attribution left behind:
    /// `api_key` beside a fresh token, with no issuing origin, key digest or
    /// route.
    fn legacy_entry(dir: &tempfile::TempDir, api_key: &str) {
        restored_entry(dir, api_key, "");
    }

    /// A profile whose fresh token names `api-key-value` and `origin` as its
    /// issuers but carries no route, so the client must discover one.
    fn routeless_entry(dir: &tempfile::TempDir, origin: &str) {
        use sha2::Digest as _;
        let digest = hex::encode(sha2::Sha256::digest(b"api-key-value"));
        restored_entry(
            dir,
            "api-key-value",
            &format!("access_key_sha256 = \"{digest}\"\naccess_origin = \"{origin}\"\n"),
        );
    }

    /// Control: `origin` still accepts [`RESTORED_TOKEN`] as a bare bearer,
    /// resolving it to route key `legacy`, so a client that kept it from
    /// being sent is what the surrounding test observes.
    ///
    /// # Panics
    ///
    /// Panics when the double refuses the restored token.
    async fn restored_token_is_still_accepted(origin: &str) {
        let bare = AuthMiddleware::new(
            &config_for(origin.to_owned(), TokenCacheMode::InMemory),
            ResolvedCredential::BearerToken(secrecy::SecretString::from(RESTORED_TOKEN)),
        )
        .expect("middleware builds");
        product_read(origin, &bare)
            .await
            .expect("the double accepts the previous key's bearer");
    }

    /// The requests `seen` recorded that carried [`RESTORED_TOKEN`].
    fn restored_requests(seen: &Mutex<Vec<String>>) -> Vec<String> {
        recorded(seen)
            .into_iter()
            .filter(|request| request.ends_with(RESTORED_TOKEN))
            .collect()
    }

    /// An API key's exchanged token is cached in `credentials.toml` beside
    /// that key with its issuing origin and the route key its grant named,
    /// reused by a later middleware, and never written for another key or
    /// into a separate file.
    ///
    /// A fresh client over the cache sends the scoped product request as its
    /// very first request: no exchange and no discovery. The same file read
    /// for another origin, or for another key, inherits neither the token
    /// nor its route.
    ///
    /// # Panics
    ///
    /// Panics when the cache is missing, insecure, drops user content, holds
    /// the refresh token, loses the route, is not reused, or is inherited by
    /// another origin or key.
    #[tokio::test]
    async fn disk_cache_writes_token_beside_its_api_key() {
        let dir = credentials_dir();
        let path = dir.path().join("credentials.toml");
        let (base_url, seen) = spawn_routes(Exchange::Grants, Discovery::RefusesRestored).await;
        let config = config_for(base_url.clone(), TokenCacheMode::Disk);
        let file = || Some(CredentialsFile::at(dir.path().to_path_buf()));

        let mw = AuthMiddleware::new_with_credentials(&config, api_key_credential(), file())
            .expect("middleware builds");
        mw.bearer().await.expect("exchange ok");

        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&path)
                .expect("credentials")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "credentials.toml must stay 0600");
        }
        let contents = std::fs::read_to_string(&path).expect("read credentials");
        assert!(contents.contains("# kept by the user"), "{contents}");
        assert!(contents.contains("api_key = \"api-key-value\""));
        assert!(contents.contains("access_token = \"replacement-access\""));
        assert!(contents.contains("access_expires_at"));
        assert!(
            contents.contains(&format!("access_origin = \"{base_url}\"")),
            "{contents}"
        );
        assert!(contents.contains("access_tenant = \"acme\""), "{contents}");
        assert!(!contents.contains("refresh"), "refresh token never written");
        assert!(
            !dir.path().join("tokens").exists(),
            "no separate token cache"
        );

        seen.lock().expect("log").clear();
        let reused = AuthMiddleware::new_with_credentials(&config, api_key_credential(), file())
            .expect("middleware builds");
        product_read(&base_url, &reused)
            .await
            .expect("the cached grant reaches the product");
        assert_eq!(
            recorded(&seen),
            ["GET /v1/tenants/acme/cards/inventory replacement-access"],
            "the scoped product request is the first and only request"
        );

        // Another origin reading the same file inherits neither the token
        // nor its route: it exchanges for its own grant.
        let (other_origin, other_seen) =
            spawn_routes(Exchange::Grants, Discovery::RefusesRestored).await;
        let elsewhere = AuthMiddleware::new_with_credentials(
            &config_for(other_origin.clone(), TokenCacheMode::Disk),
            api_key_credential(),
            file(),
        )
        .expect("middleware builds");
        product_read(&other_origin, &elsewhere)
            .await
            .expect("the other origin exchanges");
        assert_eq!(
            recorded(&other_seen),
            [
                "POST /auth/token",
                "GET /v1/tenants/acme/cards/inventory replacement-access"
            ],
            "another origin never reuses the cached token or route"
        );
        let rewritten = std::fs::read_to_string(&path).expect("read credentials");
        assert!(
            rewritten.contains(&format!("access_origin = \"{other_origin}\"")),
            "{rewritten}"
        );

        seen.lock().expect("log").clear();
        let other = AuthMiddleware::new_with_credentials(
            &config,
            ResolvedCredential::ApiKey("other-key".to_owned().into()),
            file(),
        )
        .expect("middleware builds");
        other.bearer().await.expect("other key exchanges");
        assert_eq!(
            recorded(&seen),
            ["POST /auth/token"],
            "another key never reuses it"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read credentials"),
            rewritten,
            "another key never writes the cache"
        );
    }

    /// Replacing `[default].api_key` in place, on the same origin, never
    /// inherits the token or route cached for the previous key: the new key
    /// exchanges before its first product request, and its own grant
    /// replaces the entry.
    ///
    /// # Panics
    ///
    /// Panics when the replaced key's client sends a product request before
    /// exchanging, or the entry is not rebound to the new key.
    #[tokio::test]
    async fn replaced_key_never_inherits_the_cached_grant() {
        use sha2::Digest as _;

        let dir = credentials_dir();
        let path = dir.path().join("credentials.toml");
        let (base_url, seen) = spawn_routes(Exchange::Grants, Discovery::RefusesRestored).await;
        let config = config_for(base_url.clone(), TokenCacheMode::Disk);
        let file = || Some(CredentialsFile::at(dir.path().to_path_buf()));
        AuthMiddleware::new_with_credentials(&config, api_key_credential(), file())
            .expect("middleware builds")
            .bearer()
            .await
            .expect("exchange ok");
        let digest = |key: &str| hex::encode(sha2::Sha256::digest(key.as_bytes()));
        let cached = std::fs::read_to_string(&path).expect("read credentials");
        assert!(
            cached.contains(&format!(
                "access_key_sha256 = \"{}\"",
                digest("api-key-value")
            )),
            "{cached}"
        );
        assert!(cached.contains("access_tenant = \"acme\""), "{cached}");

        std::fs::write(
            &path,
            cached.replace("api_key = \"api-key-value\"", "api_key = \"rotated-key\""),
        )
        .expect("replace the key in place");
        seen.lock().expect("log").clear();
        let rotated = AuthMiddleware::new_with_credentials(
            &config,
            ResolvedCredential::ApiKey("rotated-key".to_owned().into()),
            file(),
        )
        .expect("middleware builds");
        product_read(&base_url, &rotated)
            .await
            .expect("the replaced key exchanges");
        assert_eq!(
            recorded(&seen),
            [
                "POST /auth/token",
                "GET /v1/tenants/acme/cards/inventory replacement-access"
            ],
            "the replaced key exchanges before any product request"
        );
        let rebound = std::fs::read_to_string(&path).expect("read credentials");
        assert!(
            rebound.contains(&format!(
                "access_key_sha256 = \"{}\"",
                digest("rotated-key")
            )),
            "{rebound}"
        );
    }

    /// Replacing `[default].api_key` in place on the same origin inside a
    /// previous-revision cache entry that names `access_origin` without
    /// `access_key_sha256` never reuses the prior key's bearer or route.
    ///
    /// # Panics
    ///
    /// Panics when the client reuses the unattributed bearer or sends a
    /// product request before exchanging the replacement key.
    #[tokio::test]
    async fn previous_revision_origin_cache_without_key_digest_reexchanges_on_same_origin() {
        use sha2::Digest as _;

        let dir = credentials_dir();
        let path = dir.path().join("credentials.toml");
        let (base_url, seen) = spawn_routes(Exchange::Grants, Discovery::RefusesRestored).await;
        let config = config_for(base_url.clone(), TokenCacheMode::Disk);
        let file = Some(CredentialsFile::at(dir.path().to_path_buf()));
        let future = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        std::fs::write(
            &path,
            format!(
                "[default]\napi_key = \"rotated-key\"\naccess_token = \"old-access\"\naccess_expires_at = \"{future}\"\naccess_origin = \"{base_url}\"\naccess_tenant = \"acme\"\n"
            ),
        )
        .expect("write previous-revision credentials");
        let rotated = AuthMiddleware::new_with_credentials(
            &config,
            ResolvedCredential::ApiKey("rotated-key".to_owned().into()),
            file,
        )
        .expect("middleware builds");
        product_read(&base_url, &rotated)
            .await
            .expect("the replacement key exchanges");
        assert_eq!(
            recorded(&seen),
            [
                "POST /auth/token",
                "GET /v1/tenants/acme/cards/inventory replacement-access"
            ],
            "an origin-bearing cache entry without access_key_sha256 must not reuse old-access"
        );
        let rebound = std::fs::read_to_string(&path).expect("read credentials");
        let digest = hex::encode(sha2::Sha256::digest(b"rotated-key"));
        assert!(
            rebound.contains(&format!("access_key_sha256 = \"{digest}\"")),
            "{rebound}"
        );
    }

    /// A profile written before grant attribution, whose key was replaced in
    /// place with `rotated-key`, never sends the previous key's bearer,
    /// although the server still accepts it: the replacement key exchanges
    /// first and the product request uses its bearer and verified route.
    ///
    /// # Panics
    ///
    /// Panics when any request carries the previous bearer, the product
    /// request precedes the exchange or uses another route, or the profile
    /// is not rewritten with the replacement's attribution.
    #[tokio::test]
    async fn legacy_profile_with_replaced_key_never_sends_the_previous_bearer() {
        use sha2::Digest as _;

        let dir = credentials_dir();
        legacy_entry(&dir, "rotated-key");
        let (base_url, seen) = spawn_routes(Exchange::Grants, Discovery::AcceptsRestored).await;
        restored_token_is_still_accepted(&base_url).await;
        seen.lock().expect("log").clear();

        let rotated = AuthMiddleware::new_with_credentials(
            &config_for(base_url.clone(), TokenCacheMode::Disk),
            ResolvedCredential::ApiKey("rotated-key".to_owned().into()),
            Some(CredentialsFile::at(dir.path().to_path_buf())),
        )
        .expect("middleware builds");
        product_read(&base_url, &rotated)
            .await
            .expect("the replacement key reaches the product");
        assert_eq!(
            recorded(&seen),
            [
                "POST /auth/token",
                "GET /v1/tenants/acme/cards/inventory replacement-access"
            ],
            "the replacement key exchanges before its product request"
        );
        let rewritten =
            std::fs::read_to_string(dir.path().join("credentials.toml")).expect("read credentials");
        let digest = hex::encode(sha2::Sha256::digest(b"rotated-key"));
        assert!(
            rewritten.contains(&format!("access_key_sha256 = \"{digest}\"")),
            "{rewritten}"
        );
        assert!(!rewritten.contains(RESTORED_TOKEN), "{rewritten}");
    }

    /// A profile written before grant attribution, opened against a
    /// configured origin that still accepts its bearer, never transmits that
    /// bearer there: the current key establishes the origin's grant.
    ///
    /// # Panics
    ///
    /// Panics when the origin receives the previous bearer or the current
    /// key does not reach the product through its own grant.
    #[tokio::test]
    async fn legacy_profile_never_sends_its_bearer_to_the_configured_origin() {
        let dir = credentials_dir();
        legacy_entry(&dir, "api-key-value");
        let (origin, seen) = spawn_routes(Exchange::Grants, Discovery::AcceptsRestored).await;
        restored_token_is_still_accepted(&origin).await;
        seen.lock().expect("log").clear();

        let mw = AuthMiddleware::new_with_credentials(
            &config_for(origin.clone(), TokenCacheMode::Disk),
            api_key_credential(),
            Some(CredentialsFile::at(dir.path().to_path_buf())),
        )
        .expect("middleware builds");
        product_read(&origin, &mw)
            .await
            .expect("the current key reaches the product");
        assert!(
            restored_requests(&seen).is_empty(),
            "the unattributed bearer never reaches the origin: {:?}",
            recorded(&seen)
        );
        assert_eq!(
            recorded(&seen),
            [
                "POST /auth/token",
                "GET /v1/tenants/acme/cards/inventory replacement-access"
            ],
        );
    }

    /// A recoverable profile written before grant attribution completes
    /// through the existing exchange, is rewritten with its issuing key
    /// digest, origin and route, and a later client reuses that grant with
    /// no exchange or discovery.
    ///
    /// # Panics
    ///
    /// Panics when the rewritten profile lacks any attribution or the later
    /// client sends anything before its scoped product request.
    #[tokio::test]
    async fn legacy_profile_is_rewritten_with_complete_attribution() {
        use sha2::Digest as _;

        let dir = credentials_dir();
        legacy_entry(&dir, "api-key-value");
        let (base_url, seen) = spawn_routes(Exchange::Grants, Discovery::AcceptsRestored).await;
        let config = config_for(base_url.clone(), TokenCacheMode::Disk);
        let file = || Some(CredentialsFile::at(dir.path().to_path_buf()));
        let first = AuthMiddleware::new_with_credentials(&config, api_key_credential(), file())
            .expect("middleware builds");
        product_read(&base_url, &first)
            .await
            .expect("the profile recovers");
        assert!(restored_requests(&seen).is_empty(), "{:?}", recorded(&seen));

        let rewritten =
            std::fs::read_to_string(dir.path().join("credentials.toml")).expect("read credentials");
        let digest = hex::encode(sha2::Sha256::digest(b"api-key-value"));
        for line in [
            "access_token = \"replacement-access\"".to_owned(),
            format!("access_key_sha256 = \"{digest}\""),
            format!("access_origin = \"{base_url}\""),
            "access_tenant = \"acme\"".to_owned(),
        ] {
            assert!(rewritten.contains(&line), "missing {line}: {rewritten}");
        }

        seen.lock().expect("log").clear();
        let reopened = AuthMiddleware::new_with_credentials(&config, api_key_credential(), file())
            .expect("middleware builds");
        product_read(&base_url, &reopened)
            .await
            .expect("the attributed grant reaches the product");
        assert_eq!(
            recorded(&seen),
            ["GET /v1/tenants/acme/cards/inventory replacement-access"],
            "the attributed grant is reused with no exchange or discovery"
        );
    }

    /// A profile written before grant attribution whose current key the
    /// server refuses fails the operation with that refusal: the previous
    /// bearer, though still accepted, is never used as a fallback and no
    /// product request runs.
    ///
    /// # Panics
    ///
    /// Panics when the operation succeeds, the previous bearer is sent, or
    /// any request follows the refused exchange.
    #[tokio::test]
    async fn legacy_profile_failed_replacement_never_falls_back() {
        let dir = credentials_dir();
        legacy_entry(&dir, "api-key-value");
        let (base_url, seen) = spawn_routes(Exchange::Refuses, Discovery::AcceptsRestored).await;
        restored_token_is_still_accepted(&base_url).await;
        seen.lock().expect("log").clear();

        let mw = AuthMiddleware::new_with_credentials(
            &config_for(base_url.clone(), TokenCacheMode::Disk),
            api_key_credential(),
            Some(CredentialsFile::at(dir.path().to_path_buf())),
        )
        .expect("middleware builds");
        let error = product_read(&base_url, &mw)
            .await
            .expect_err("the refused key fails the operation");
        assert_eq!(error.status(), 401, "{error:?}");
        assert_eq!(
            recorded(&seen),
            ["POST /auth/token"],
            "no fallback bearer and no product request after the refusal"
        );
    }

    /// A restored attributed cache entry without a route, whose locally
    /// fresh token the server refuses, recovers through one re-exchange of the still-valid
    /// key, shared by concurrent callers, and every caller then receives the
    /// product result under the replacement grant's route.
    ///
    /// # Panics
    ///
    /// Panics when a caller fails, more than one exchange or discovery runs,
    /// or a product request carries the refused token.
    #[tokio::test]
    async fn refused_restored_token_reexchanges_once() {
        let dir = credentials_dir();
        let (base_url, seen) = spawn_routes(Exchange::Grants, Discovery::RefusesRestored).await;
        routeless_entry(&dir, &base_url);
        let mw = AuthMiddleware::new_with_credentials(
            &config_for(base_url.clone(), TokenCacheMode::Disk),
            api_key_credential(),
            Some(CredentialsFile::at(dir.path().to_path_buf())),
        )
        .expect("middleware builds");
        let (first, second, third) = tokio::join!(
            product_read(&base_url, &mw),
            product_read(&base_url, &mw),
            product_read(&base_url, &mw)
        );
        for result in [first, second, third] {
            assert_eq!(result.expect("the product answers"), serde_json::json!({}));
        }
        let product = "GET /v1/tenants/acme/cards/inventory replacement-access";
        assert_eq!(
            recorded(&seen),
            [
                format!("GET /auth/tenant {RESTORED_TOKEN}").as_str(),
                "POST /auth/token",
                product,
                product,
                product
            ],
            "one refused discovery, one shared re-exchange, then the products"
        );
        let contents =
            std::fs::read_to_string(dir.path().join("credentials.toml")).expect("read credentials");
        assert!(contents.contains("access_tenant = \"acme\""), "{contents}");
    }

    /// A refused reactive replacement of an attributed routeless entry's
    /// refused token fails the operation before any product request, with
    /// the server's refusal observable.
    ///
    /// # Panics
    ///
    /// Panics when the operation succeeds, a product request is sent, or the
    /// failure is not the credential refusal.
    #[tokio::test]
    async fn refused_replacement_issues_no_product_request() {
        let dir = credentials_dir();
        let (base_url, seen) = spawn_routes(Exchange::Refuses, Discovery::RefusesRestored).await;
        routeless_entry(&dir, &base_url);
        let mw = AuthMiddleware::new_with_credentials(
            &config_for(base_url.clone(), TokenCacheMode::Disk),
            api_key_credential(),
            Some(CredentialsFile::at(dir.path().to_path_buf())),
        )
        .expect("middleware builds");
        let error = product_read(&base_url, &mw)
            .await
            .expect_err("the refused replacement fails the operation");
        assert_eq!(error.status(), 401, "{error:?}");
        assert_eq!(
            recorded(&seen),
            [
                format!("GET /auth/tenant {RESTORED_TOKEN}").as_str(),
                "POST /auth/token"
            ],
            "no product request follows a refused replacement"
        );
    }

    /// A discovery outage for an attributed routeless entry is not a
    /// credential refusal: it is returned as is, with no exchange and no
    /// product request.
    ///
    /// # Panics
    ///
    /// Panics when the outage triggers an exchange or a product request.
    #[tokio::test]
    async fn discovery_outage_does_not_reexchange() {
        let dir = credentials_dir();
        let (base_url, seen) = spawn_routes(Exchange::Grants, Discovery::Unavailable).await;
        routeless_entry(&dir, &base_url);
        let mw = AuthMiddleware::new_with_credentials(
            &config_for(base_url.clone(), TokenCacheMode::Disk),
            api_key_credential(),
            Some(CredentialsFile::at(dir.path().to_path_buf())),
        )
        .expect("middleware builds");
        let error = product_read(&base_url, &mw)
            .await
            .expect_err("the outage fails the operation");
        assert_eq!(error.status(), 503, "{error:?}");
        assert_eq!(
            recorded(&seen),
            [format!("GET /auth/tenant {RESTORED_TOKEN}")],
            "an outage costs no exchange and no product request"
        );
    }

    /// A bare access token the server refuses during discovery is never
    /// exchanged: there is no machine credential behind it.
    ///
    /// # Panics
    ///
    /// Panics when the refusal triggers an exchange or a product request.
    #[tokio::test]
    async fn refused_bare_bearer_does_not_exchange() {
        let (base_url, seen) = spawn_routes(Exchange::Grants, Discovery::RefusesRestored).await;
        let mw = AuthMiddleware::new(
            &config_for(base_url.clone(), TokenCacheMode::InMemory),
            ResolvedCredential::BearerToken(secrecy::SecretString::from(RESTORED_TOKEN)),
        )
        .expect("middleware builds");
        let error = product_read(&base_url, &mw)
            .await
            .expect_err("the refused bearer fails the operation");
        assert_eq!(error.code(), "WYRD_AUTH_401_INVALID_TOKEN", "{error:?}");
        assert_eq!(
            recorded(&seen),
            [format!("GET /auth/tenant {RESTORED_TOKEN}")],
            "a bare bearer is never exchanged"
        );
    }

    /// Source double minting sequentially numbered tokens of a fixed lifetime.
    struct CountingSource {
        /// Tokens minted so far.
        minted: AtomicUsize,
        /// Lifetime of every minted token.
        ttl_seconds: i64,
    }

    impl CountingSource {
        /// Builds one shared source minting tokens valid for `ttl_seconds`.
        fn new(ttl_seconds: i64) -> Arc<Self> {
            Arc::new(Self {
                minted: AtomicUsize::new(0),
                ttl_seconds,
            })
        }
    }

    impl AccessTokenSource for CountingSource {
        /// Names the fixed test identity.
        fn identity(&self) -> &'static str {
            "test-system-producer"
        }

        /// Mints `minted-<n>` expiring after the configured lifetime.
        ///
        /// # Errors
        ///
        /// This test source never fails.
        fn mint(&self) -> Result<MintedAccessToken, WyrdClientError> {
            let ordinal = self.minted.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(MintedAccessToken {
                access_token: SecretBearer::new(format!("minted-{ordinal}")),
                expires_at: Utc::now() + chrono::Duration::seconds(self.ttl_seconds),
                tenant: None,
            })
        }
    }

    /// A renewable source reuses the exchange cache, proactive refresh,
    /// single-flight, and forced refresh, and never touches the network.
    ///
    /// # Panics
    ///
    /// Panics when a fresh token re-mints, a stale or forced read does not,
    /// or concurrent readers on an empty cache mint more than once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn renewable_source_uses_the_shared_refresh_lifecycle() {
        let config = config_for("http://127.0.0.1:9".to_owned(), TokenCacheMode::InMemory);
        let fresh = CountingSource::new(900);
        let mw = AuthMiddleware::new(&config, ResolvedCredential::Renewable(fresh.clone()))
            .expect("middleware builds");
        let mut readers = Vec::new();
        for _ in 0..16 {
            let mw = Arc::clone(&mw);
            readers.push(tokio::spawn(async move {
                mw.bearer().await.expect("mint").expose().to_owned()
            }));
        }
        for reader in readers {
            assert_eq!(reader.await.expect("reader joins"), "minted-1");
        }
        assert_eq!(fresh.minted.load(Ordering::SeqCst), 1, "single-flight mint");
        assert_eq!(
            mw.force_refresh().await.expect("forced mint").expose(),
            "minted-2"
        );
        assert_eq!(mw.bearer().await.expect("cached").expose(), "minted-2");

        let stale = CountingSource::new(5);
        let mw = AuthMiddleware::new(&config, ResolvedCredential::Renewable(stale.clone()))
            .expect("middleware builds");
        mw.bearer().await.expect("first mint");
        assert_eq!(
            mw.bearer().await.expect("proactive refresh").expose(),
            "minted-2",
            "a token inside the refresh skew is replaced before use"
        );
    }

    /// A saved login's token is used as saved until it nears expiry, with no
    /// server call. Renewal then happens under the file lock: a removed
    /// login asks for `wyrd auth login`, an unreachable server leaves the
    /// record unchanged for a later retry, and an unsafe file fails closed.
    ///
    /// # Panics
    ///
    /// Panics when a fresh token is not reused or a renewal failure is not
    /// reported.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn saved_login_token_is_reused_until_expiry() {
        let dir = crate::credentials_file::private_tempdir();
        let origin = "http://127.0.0.1:9";
        let login = SavedLogin {
            origin: origin.to_owned(),
            tenant_key: "acme".parse::<TenantSlug>().expect("slug"),
            access_token: SecretBearer::new("first".to_owned()),
            access_expires_at: Utc::now() + chrono::Duration::hours(1),
            refresh_token: SecretBearer::new("refresh".to_owned()),
        };
        let store = SavedLogins::at(dir.path().to_path_buf());
        store.save(login.clone()).expect("saves");
        let source = || {
            let exchange = TokenExchange::new(origin, 1_000).expect("exchange builds");
            AuthMiddleware::new(
                &config_for(origin.to_owned(), TokenCacheMode::InMemory),
                ResolvedCredential::Renewable(store.renewing_source(&login, exchange)),
            )
            .expect("middleware builds")
        };
        let refused = |result: Result<SecretBearer, AuthError>| match result {
            Err(AuthError::Client(error)) => error.to_string(),
            other => panic!("the renewal is refused, got {other:?}"),
        };
        assert_eq!(source().bearer().await.expect("saved").expose(), "first");

        let expired = SavedLogin {
            access_expires_at: Utc::now(),
            ..login.clone()
        };
        store.save(expired.clone()).expect("saves");
        let error = refused(source().bearer().await);
        assert!(
            !error.contains("saved user login"),
            "transport error: {error}"
        );
        assert_eq!(store.list().expect("lists"), vec![expired]);

        std::fs::set_permissions(
            dir.path().join("credentials.toml"),
            std::fs::Permissions::from_mode(0o644),
        )
        .expect("chmod");
        assert!(refused(source().bearer().await).contains("(unsafe_store)"));
        std::fs::set_permissions(
            dir.path().join("credentials.toml"),
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("chmod");
        store
            .remove(origin, &login.tenant_key)
            .expect("removes")
            .expect("was saved");
        assert!(refused(source().bearer().await).contains("(logged_out)"));
    }

    /// The refresh or device grant reply body, naming `tenant` when given.
    fn grant_reply(tenant: Option<&str>) -> String {
        let mut body = serde_json::json!({
            "access_token": "renewed",
            "refresh_token": "rotated",
            "token_type": "Bearer",
            "expires_in": 3600,
        });
        if let Some(tenant) = tenant {
            body["tenant"] = serde_json::json!(tenant);
        }
        body.to_string()
    }

    /// The outcome of renewing an expired `acme` saved login against a server
    /// whose refresh reply names `tenant`.
    struct Renewal {
        minted: Result<MintedAccessToken, WyrdClientError>,
        before: SavedLogin,
        after: Vec<SavedLogin>,
    }

    /// Save an expired `acme` login, renew it once through the real `oauth2`
    /// refresh grant against a mock replying with `tenant`, and read the
    /// store back.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot be built or the renewal does not send
    /// exactly one request.
    #[cfg(unix)]
    async fn renew_saved_login(tenant: Option<&str>) -> Renewal {
        let server = spawn_mock("HTTP/1.1 200 OK", grant_reply(tenant)).await;
        let dir = crate::credentials_file::private_tempdir();
        let before = SavedLogin {
            origin: server.base_url.clone(),
            tenant_key: "acme".parse::<TenantSlug>().expect("slug"),
            access_token: SecretBearer::new("first".to_owned()),
            access_expires_at: Utc::now(),
            refresh_token: SecretBearer::new("refresh".to_owned()),
        };
        let store = SavedLogins::at(dir.path().to_path_buf());
        store.save(before.clone()).expect("saves");
        let exchange = TokenExchange::new(&server.base_url, 5_000).expect("exchange builds");
        let source = store.renewing_source(&before, exchange);
        let minted = tokio::task::spawn_blocking(move || source.mint())
            .await
            .expect("mint joins");
        assert_eq!(server.hits.load(Ordering::SeqCst), 1, "one refresh request");
        let after = store.list().expect("lists");
        Renewal {
            minted,
            before,
            after,
        }
    }

    /// A refresh reply naming the login's own tenant replaces the saved pair
    /// and publishes that route.
    ///
    /// # Panics
    ///
    /// Panics when the renewal is refused or the rotated pair is not saved.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn saved_login_renewal_for_its_own_tenant_is_saved() {
        let renewal = renew_saved_login(Some("acme")).await;

        let minted = renewal.minted.expect("the renewal is accepted");
        assert_eq!(minted.access_token.expose(), "renewed");
        assert_eq!(minted.tenant, Some(renewal.before.tenant_key));
        assert_eq!(renewal.after.len(), 1);
        assert_eq!(renewal.after[0].access_token.expose(), "renewed");
        assert_eq!(renewal.after[0].refresh_token.expose(), "rotated");
    }

    /// A refresh reply naming another tenant is refused before the saved
    /// record changes.
    ///
    /// # Panics
    ///
    /// Panics when the renewal is accepted or the saved record changes.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn saved_login_renewal_for_another_tenant_is_refused() {
        let renewal = renew_saved_login(Some("globex")).await;

        let error = renewal.minted.expect_err("the renewal is refused");
        assert!(error.to_string().contains("tenant_mismatch"), "{error}");
        assert_eq!(renewal.after, vec![renewal.before]);
    }

    /// A refresh reply without a tenant is refused before the saved record
    /// changes.
    ///
    /// # Panics
    ///
    /// Panics when the renewal is accepted or the saved record changes.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn saved_login_renewal_without_a_tenant_is_refused() {
        let renewal = renew_saved_login(None).await;

        let error = renewal.minted.expect_err("the renewal is refused");
        assert!(error.to_string().contains("tenant_mismatch"), "{error}");
        assert_eq!(renewal.after, vec![renewal.before]);
    }

    /// The device grant's reply carries `tenant` through the real `oauth2`
    /// device flow into the login it creates.
    ///
    /// # Panics
    ///
    /// Panics when the grant fails, drops `tenant`, or the login is refused.
    #[tokio::test]
    async fn device_grant_reply_names_its_tenant() {
        let server = spawn_mock("HTTP/1.1 200 OK", grant_reply(Some("acme"))).await;
        let exchange = TokenExchange::new(&server.base_url, 5_000).expect("exchange builds");
        let device =
            serde_json::from_value::<StandardDeviceAuthorizationResponse>(serde_json::json!({
                "device_code": "device",
                "user_code": "ABCD-EFGH",
                "verification_uri": format!("{}/device", server.base_url),
                "expires_in": 600,
                "interval": 1,
            }))
            .expect("device response decodes");

        let granted = exchange
            .device_access_token(&device)
            .await
            .expect("the device grant redeems");

        let acme = "acme".parse::<TenantSlug>().expect("slug");
        assert_eq!(granted.tenant, Some(acme.clone()));
        let login = SavedLogin::from_token(server.base_url.clone(), acme, granted)
            .expect("the granted login is for its tenant");
        assert_eq!(login.access_token.expose(), "renewed");
    }

    /// Concurrent route lookups for a bearer-only credential share one
    /// `GET /auth/tenant`, its refusal included: three callers racing a
    /// refused discovery see one request and the same refusal, and the next
    /// lookup after it asks again rather than reusing the failure.
    ///
    /// # Panics
    ///
    /// Panics when a lookup succeeds, the concurrent lookups send more than
    /// one discovery request, or a later lookup does not send a new one.
    #[tokio::test]
    async fn concurrent_failed_discovery_is_shared_then_retried() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base_url = format!("http://{}", listener.local_addr().expect("addr"));
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let body = serde_json::json!({
            "type": "https://docs.wyrd.dev/errors/WYRD_AUTH_401_INVALID_TOKEN",
            "title": "Invalid token",
            "status": 401,
            "code": "WYRD_AUTH_401_INVALID_TOKEN",
            "detail": "the access token is not valid",
        })
        .to_string();
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    // Held long enough for every concurrent caller to join.
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    let response = format!(
                        "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/problem+json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        let middleware = AuthMiddleware::new(
            &config_for(base_url, TokenCacheMode::InMemory),
            ResolvedCredential::BearerToken(secrecy::SecretString::from("issued-token")),
        )
        .expect("middleware builds");
        let shared = Arc::clone(&middleware);
        let (first, second, third) =
            tokio::join!(middleware.route(), shared.route(), middleware.route());
        for refused in [first, second, third] {
            let error = refused.expect_err("a refused discovery is never a route");
            assert_eq!(error.code(), "WYRD_AUTH_401_INVALID_TOKEN", "{error:?}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "one shared discovery");

        middleware
            .route()
            .await
            .expect_err("the retried discovery is refused again");
        assert_eq!(hits.load(Ordering::SeqCst), 2, "a later lookup asks again");
    }

    /// A minted token stays in memory even when the client caches on disk.
    ///
    /// # Panics
    ///
    /// Panics when the disk-mode middleware changes `credentials.toml`.
    #[tokio::test]
    async fn renewable_tokens_are_never_persisted() {
        let dir = credentials_dir();
        let before = std::fs::read_to_string(dir.path().join("credentials.toml")).expect("read");
        let mw = AuthMiddleware::new_with_credentials(
            &config_for("http://127.0.0.1:9".to_owned(), TokenCacheMode::Disk),
            ResolvedCredential::Renewable(CountingSource::new(900)),
            Some(CredentialsFile::at(dir.path().to_path_buf())),
        )
        .expect("middleware builds");
        mw.bearer().await.expect("mint");
        let after = std::fs::read_to_string(dir.path().join("credentials.toml")).expect("read");
        assert_eq!(before, after, "a minted capture token must not reach disk");
        assert!(format!("{mw:?}").contains("test-system-producer"));
    }

    /// Every secret-bearing `/auth` route refuses a remote cleartext target
    /// at construction, before any request, while HTTPS and loopback HTTP
    /// stay usable.
    #[test]
    fn token_exchange_refuses_remote_cleartext() {
        for remote in [
            "http://wyrd.example.com",
            "http://10.0.0.5:8080/",
            "HTTP://wyrd.example.com",
            "Http://10.0.0.5:8080/",
        ] {
            let error = TokenExchange::new(remote, 30_000).expect_err("remote http is refused");
            assert!(
                matches!(&error, WyrdClientError::Config { reason, .. } if reason.contains("cleartext")),
                "{error:?}"
            );
        }
        for allowed in [
            "https://wyrd.example.com",
            "http://localhost:8080",
            "http://127.0.0.1:9000/",
            "http://[::1]:8080",
            "HTTPS://Wyrd.Example.com",
        ] {
            TokenExchange::new(allowed, 30_000).expect("allowed target builds");
        }
    }

    /// A `307` or `308` from the token or revocation route fails the
    /// `oauth2` refresh, the RFC 7523 form-POST grant, and the RFC 7009
    /// revocation form POST alike, since all three go through the
    /// redirect-free adapter, and never replays a secret body at the redirect
    /// target.
    ///
    /// # Panics
    /// Panics when a mock server cannot bind, the exchange does not build,
    /// any of the three redirected calls succeeds, the redirector does not
    /// see exactly three requests per status, or the redirect target sees any
    /// request (a replayed body).
    #[tokio::test]
    async fn token_exchange_never_follows_a_redirect() {
        let target = spawn_mock("HTTP/1.1 200 OK", token_body("stolen", 3600)).await;
        for status in ["307 Temporary Redirect", "308 Permanent Redirect"] {
            let redirect = spawn_mock(
                &format!(
                    "HTTP/1.1 {status}\r\nlocation: {}/auth/token",
                    target.base_url
                ),
                String::new(),
            )
            .await;
            let exchange = TokenExchange::new(&redirect.base_url, 30_000).expect("builds");
            exchange
                .refresh(&SecretBearer::new("refresh-secret".to_owned()))
                .await
                .expect_err("a redirected refresh fails");
            exchange
                .grant(
                    "/auth/token",
                    &TokenRequest::JwtBearer {
                        assertion: SecretBearer::new("workload-secret".to_owned()),
                        tenant: None,
                        workload_uid: None,
                    },
                )
                .await
                .expect_err("a redirected exchange fails");
            exchange
                .revoke_refresh_token(&SecretBearer::new("refresh-secret".to_owned()))
                .await
                .expect_err("a redirected revocation fails");
            assert_eq!(redirect.hits.load(Ordering::SeqCst), 3);
        }
        assert_eq!(
            target.hits.load(Ordering::SeqCst),
            0,
            "no body was replayed"
        );
    }

    #[test]
    fn request_id_forwards_supplied_id() {
        let mw = AuthMiddleware::new(&ClientConfig::default(), api_key_credential())
            .expect("middleware builds");
        assert_eq!(mw.request_id(Some("inbound-abc")), "inbound-abc");
        // Empty inbound is treated as absent and mints a fresh id.
        assert_ne!(mw.request_id(Some("")), "");
    }

    #[test]
    fn request_id_mints_uuid_v7_when_absent() {
        let mw = AuthMiddleware::new(&ClientConfig::default(), api_key_credential())
            .expect("middleware builds");
        let id = mw.request_id(None);
        let parsed = Uuid::parse_str(&id).expect("minted id is a valid uuid");
        assert_eq!(
            parsed.get_version_num(),
            7,
            "minted request id must be UUIDv7"
        );
    }

    /// Answers `/auth/token` with a token named after the requested
    /// `workload_uid` (`token-rootless` without one), or a
    /// `WYRD_AUTH_401_WORKLOAD_UID_REFUSED` problem for `refused`, recording
    /// every request body.
    ///
    /// # Panics
    ///
    /// Panics when the loopback listener cannot bind or report its address, or
    /// when the recorded-bodies lock is poisoned inside a connection task.
    async fn spawn_workload_mock(refused: String) -> (MockServer, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let (hits_loop, bodies_loop) = (hits.clone(), bodies.clone());
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                hits_loop.fetch_add(1, Ordering::SeqCst);
                let (refused, bodies) = (refused.clone(), bodies_loop.clone());
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 2048];
                    let body = loop {
                        let Ok(read) = stream.read(&mut buf).await else {
                            return;
                        };
                        request.extend_from_slice(&buf[..read]);
                        let text = String::from_utf8_lossy(&request).into_owned();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length = head
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if body.len() >= length || read == 0 {
                            break body.to_owned();
                        }
                    };
                    let root = body
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("workload_uid="))
                        .map(str::to_owned);
                    bodies.lock().expect("bodies lock").push(body);
                    let (status_line, reply) = if root.as_deref() == Some(refused.as_str()) {
                        (
                            "HTTP/1.1 401 Unauthorized",
                            serde_json::json!({
                                "type": "about:blank",
                                "title": "Workload root refused",
                                "status": 401,
                                "code": "WYRD_AUTH_401_WORKLOAD_UID_REFUSED",
                                "detail": "the workload root is refused",
                            })
                            .to_string(),
                        )
                    } else {
                        let name = root.unwrap_or_else(|| "rootless".to_owned());
                        (
                            "HTTP/1.1 200 OK",
                            token_body(&format!("token-{name}"), 3600),
                        )
                    };
                    let response = format!(
                        "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len(),
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        let mock = MockServer {
            base_url: format!("http://{addr}"),
            hits,
            _handle: handle,
        };
        (mock, bodies)
    }

    /// Rootless, R1, and R2 middlewares over one credential each request their
    /// own root, serve only their own cache, and never reuse or overwrite the
    /// rootless disk token; `WYRD_WORKLOAD_UID` binds a root like
    /// `for_workload`; renewal re-requests the root; and a refused root costs
    /// exactly one exchange per call instead of a renewal loop.
    ///
    /// # Panics
    /// Panics when contexts share a token, renewal drops the root, or a
    /// refusal is retried.
    #[tokio::test]
    async fn renewal_and_caches_keep_workload_context_separate() {
        let uid = || CardUid::from_uuid(Uuid::now_v7()).expect("v7");
        let (r1, r2, refused) = (uid(), uid(), uid());
        let (mock, bodies) = spawn_workload_mock(refused.as_str().to_owned()).await;
        let hits = || mock.hits.load(Ordering::SeqCst);
        let last_body = || {
            bodies
                .lock()
                .expect("bodies lock")
                .last()
                .cloned()
                .unwrap_or_default()
        };
        let dir = credentials_dir();
        let path = dir.path().join("credentials.toml");
        let file = || Some(CredentialsFile::at(dir.path().to_path_buf()));
        let disk = config_for(mock.base_url.clone(), TokenCacheMode::Disk);

        let rootless = AuthMiddleware::new_with_credentials(&disk, api_key_credential(), file())
            .expect("middleware builds");
        assert_eq!(rootless.workload_uid(), None);
        assert_eq!(
            rootless.bearer().await.expect("rootless").expose(),
            "token-rootless"
        );
        assert!(!last_body().contains("workload_uid"), "{}", last_body());

        let mut rooted = config_for(mock.base_url.clone(), TokenCacheMode::Disk);
        rooted.environment = Environment::Fixed(HashMap::from([(
            "WYRD_WORKLOAD_UID".to_owned(),
            r1.as_str().to_owned(),
        )]));
        let from_env = AuthMiddleware::new_with_credentials(&rooted, api_key_credential(), file())
            .expect("middleware builds");
        assert_eq!(from_env.workload_uid(), Some(&r1));
        assert_eq!(
            from_env.bearer().await.expect("R1").expose(),
            format!("token-{}", r1.as_str()),
            "a rooted middleware never reuses the rootless disk token"
        );
        let r2_auth = rootless.for_workload(r2.clone());
        assert_eq!(
            r2_auth.bearer().await.expect("R2").expose(),
            format!("token-{}", r2.as_str())
        );
        assert_eq!(hits(), 3);

        for (auth, expected) in [
            (&rootless, "token-rootless".to_owned()),
            (&from_env, format!("token-{}", r1.as_str())),
            (&r2_auth, format!("token-{}", r2.as_str())),
        ] {
            assert_eq!(auth.bearer().await.expect("cached").expose(), expected);
        }
        assert_eq!(hits(), 3, "each context serves its own cache");
        let contents = std::fs::read_to_string(&path).expect("read credentials");
        assert!(
            contents.contains("access_token = \"token-rootless\""),
            "{contents}"
        );
        assert!(!contents.contains(r1.as_str()) && !contents.contains(r2.as_str()));

        assert_eq!(
            from_env.force_refresh().await.expect("renewal").expose(),
            format!("token-{}", r1.as_str())
        );
        assert_eq!(hits(), 4);
        assert!(last_body().contains(&format!("workload_uid={}", r1.as_str())));

        let workload = AuthMiddleware::new(
            &config_for(mock.base_url.clone(), TokenCacheMode::InMemory),
            workload_jwt_credential("acme"),
        )
        .expect("middleware builds")
        .for_workload(r2.clone());
        assert_eq!(
            workload.bearer().await.expect("jwt-bearer R2").expose(),
            format!("token-{}", r2.as_str())
        );
        assert!(last_body().contains("jwt-bearer"), "{}", last_body());
        assert!(last_body().contains(&format!("workload_uid={}", r2.as_str())));
        assert_eq!(hits(), 5);

        let denied = rootless.for_workload(refused);
        for expected in [6, 7] {
            let error = denied.bearer().await.expect_err("the root is refused");
            assert_eq!(
                error.into_wyrd().code(),
                "WYRD_AUTH_401_WORKLOAD_UID_REFUSED"
            );
            assert_eq!(hits(), expected, "one refused exchange per call");
        }
        denied
            .force_refresh()
            .await
            .expect_err("renewal is refused too");
        assert_eq!(hits(), 8, "a refused renewal is not retried");
        assert_eq!(
            r2_auth.bearer().await.expect("unaffected").expose(),
            format!("token-{}", r2.as_str())
        );
        assert_eq!(hits(), 8, "a refused root never evicts another context");
    }
}
