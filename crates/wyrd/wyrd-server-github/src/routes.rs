//! HTTP projection of the tenant GitHub connection.
//!
//! Four tenant operations under `/v1/tenants/{tenantKey}/integrations/github`,
//! authenticated like every other tenant route; setup and callback at the
//! fixed `/v1/integrations/github` paths the deployment's one App is
//! registered with, authenticated as the tenant caller (a browser session
//! reaches both); and one webhook that authenticates by GitHub's signature
//! instead. Each handler parses its typed input and delegates to
//! [`GithubConnections`].

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use secrecy::ExposeSecret as _;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_spec::error::WyrdProblem;
use wyrd_spec::github_connection::{
    GithubCallbackQuery, GithubConnectRequest, GithubConnectResponse, GithubConnectionView,
    GithubPullRequestReviewRequest, GithubPullRequestReviewResponse, GithubSetupQuery,
};

use crate::connections::{TRANSACTION_TTL, WebhookDisposition, not_configured};
use crate::state::{GithubState, PullRequestEvent};
use wyrd_server_auth::cookies::{cookie_header, cookie_pairs};
use wyrd_server_http::extract_required_idempotency_key;
use wyrd_server_http::no_store;
use wyrd_server_http::{WyrdErrorResponse, body_rejection, query_rejection};

/// Cookie binding a connection transaction to the browser that reached setup.
const BINDING_COOKIE: &str = "wyrd_github_binding";
/// The only path the binding cookie is sent to.
const CALLBACK_PATH: &str = "/v1/integrations/github/callback";

/// Build the tenant-authenticated GitHub connection routes for the tenant
/// product mount.
pub fn github_router(state: GithubState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(get_connection, disconnect))
        .routes(routes!(connect))
        .routes(routes!(review_pull_request))
        .with_state(state)
}

/// Build the tenant-authenticated GitHub setup and OAuth callback routes for
/// the `/v1` group, outside the tenant product mount.
///
/// The deployment registers one App with one Setup URL and one callback, so
/// GitHub returns every tenant's browser to the same fixed paths; the caller's
/// verified tenant, the transaction state and the binding cookie select the
/// connection, never a path key.
pub fn github_setup_router(state: GithubState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(setup))
        .routes(routes!(callback))
        .with_state(state)
}

/// Build the signature-authenticated GitHub webhook route for the `/v1`
/// group.
pub fn github_webhook_router(state: GithubState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(webhook))
        .with_state(state)
}

/// Begin a connection transaction and return GitHub's install URL for it.
///
/// # Errors
/// Returns a stable Wyrd error for a body that is not empty, missing
/// `github_connections:write`, no configured App, or a failed write.
#[utoipa::path(
    post,
    path = "/integrations/github/connect",
    request_body = GithubConnectRequest,
    responses(
        (status = 201, description = "Transaction begun", body = GithubConnectResponse),
        (status = 400, description = "The body is not an empty object \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable credential \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks github_connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "No GitHub App is configured, or the registry is \
          unavailable (WYRD_GITHUB_503_NOT_CONFIGURED, \
          WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "GitHub"
)]
#[tracing::instrument(
    skip(state, caller, body),
    fields(operation = "github_connection.connect")
)]
async fn connect(
    State(state): State<GithubState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<GithubConnectRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<GithubConnectResponse>), WyrdErrorResponse> {
    let Json(GithubConnectRequest {}) = body.map_err(|rejection| body_rejection(&rejection))?;
    let receipt = state.connections().connect(&caller).await?;
    Ok((StatusCode::CREATED, Json(receipt)))
}

/// Request a fresh review of one connected pull request by its selected
/// Repository's whole `pull_request` binding set.
///
/// # Errors
/// Returns a stable Wyrd error for a malformed body or key, another host,
/// a missing permission, a pull request that cannot be reviewed now, a
/// repository the connection does not reach, or a retryable unavailability.
#[utoipa::path(
    post,
    path = "/integrations/github/pull-requests/reviews",
    request_body = GithubPullRequestReviewRequest,
    params(("Idempotency-Key" = String, Header, description = "Names the request: a retry with \
        the same key for the same pull request returns the same generation and members; a \
        distinct key admits a new generation", example = "review-pr-21-001")),
    responses(
        (status = 202, description = "Every member durably admitted or settled",
         body = GithubPullRequestReviewResponse),
        (status = 400, description = "The body, key or host is invalid \
          (WYRD_SPEC_400_VALIDATION, WYRD_REGISTRY_400_IDEMPOTENCY_KEY_REQUIRED, \
          WYRD_REGISTRY_400_IDEMPOTENCY_KEY_INVALID, WYRD_GITHUB_400_INVALID_REQUEST)",
         body = WyrdProblem),
        (status = 401, description = "The request carried no usable credential \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks cards:read, or verifier:read or \
          verifier:run on a selected Verifier, or the repository is not selected \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_GITHUB_403_REPOSITORY_INACCESSIBLE)",
         body = WyrdProblem),
        (status = 404, description = "The tenant has no GitHub installation \
          (WYRD_GITHUB_404_NOT_CONNECTED)", body = WyrdProblem),
        (status = 409, description = "The pull request is missing, closed or draft, or its \
          selected policy binds no pull requests (WYRD_GITHUB_409_PULL_REQUEST_NOT_REVIEWABLE), \
          or the connection changed meanwhile (WYRD_GITHUB_409_CONNECTION_CONFLICT)",
         body = WyrdProblem),
        (status = 503, description = "GitHub, the accountable authority or the Verifier queue is \
          unavailable; retry under the same key (WYRD_GITHUB_503_PROVIDER_UNAVAILABLE, \
          WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_GITHUB_503_NOT_CONFIGURED)",
         body = WyrdProblem)
    ),
    tag = "GitHub"
)]
#[tracing::instrument(
    skip(state, caller, headers, body),
    fields(operation = "github_connection.review_pull_request")
)]
async fn review_pull_request(
    State(state): State<GithubState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    headers: HeaderMap,
    body: Result<Json<GithubPullRequestReviewRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<GithubPullRequestReviewResponse>), WyrdErrorResponse> {
    let key = extract_required_idempotency_key(&headers)?;
    let Json(request) = body.map_err(|rejection| body_rejection(&rejection))?;
    let accepted = (state.pull_request_review)(caller, request, key).await?;
    Ok((StatusCode::ACCEPTED, Json(accepted)))
}

/// Read the tenant's redacted GitHub connection.
///
/// # Errors
/// Returns a stable Wyrd error for missing `github_connections:read`, no
/// configured App, or a failed read.
#[utoipa::path(
    get,
    path = "/integrations/github",
    responses(
        (status = 200, description = "The redacted connection", body = GithubConnectionView),
        (status = 401, description = "The request carried no usable credential \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks github_connections:read \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "No GitHub App is configured, or the registry is \
          unavailable (WYRD_GITHUB_503_NOT_CONFIGURED, \
          WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "GitHub"
)]
#[tracing::instrument(skip(state, caller), fields(operation = "github_connection.read"))]
async fn get_connection(
    State(state): State<GithubState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<Json<GithubConnectionView>, WyrdErrorResponse> {
    Ok(Json(state.connections().get(&caller).await?))
}

/// Fence the tenant's GitHub work and release its installation.
///
/// # Errors
/// Returns a stable Wyrd error for missing `github_connections:write`, no
/// configured App, no association, or a failed write.
#[utoipa::path(
    delete,
    path = "/integrations/github",
    responses(
        (status = 200, description = "Released", body = GithubConnectionView),
        (status = 401, description = "The request carried no usable credential \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks github_connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No installation is associated \
          (WYRD_GITHUB_404_NOT_CONNECTED)", body = WyrdProblem),
        (status = 503, description = "No GitHub App is configured, or the registry is \
          unavailable (WYRD_GITHUB_503_NOT_CONFIGURED, \
          WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "GitHub"
)]
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "github_connection.disconnect")
)]
async fn disconnect(
    State(state): State<GithubState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<Json<GithubConnectionView>, WyrdErrorResponse> {
    Ok(Json(state.connections().disconnect(&caller).await?))
}

/// GitHub's setup redirect: bind the transaction to this signed-in browser
/// and redirect to GitHub's OAuth authorization.
///
/// # Errors
/// Returns a stable Wyrd error for a malformed query, missing
/// `github_connections:write`, a transaction this browser session cannot
/// bind, no configured App, or a failed write.
#[utoipa::path(
    get,
    path = "/integrations/github/setup",
    params(
        ("installation_id" = Option<u64>, Query, description = "Installation GitHub reports; a hint"),
        ("setup_action" = Option<String>, Query, description = "GitHub's setup action; informational"),
        ("state" = Option<String>, Query, description = "Transaction state when begun from Wyrd")
    ),
    responses(
        (status = 302, description = "Redirect to GitHub's OAuth authorization"),
        (status = 400, description = "The query is malformed \
          (WYRD_SPEC_400_VALIDATION, WYRD_GITHUB_400_INVALID_REQUEST)", body = WyrdProblem),
        (status = 401, description = "The browser has no Wyrd session \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks github_connections:write, or \
          the transaction is not valid for this session \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_GITHUB_403_CONNECTION_REFUSED)",
          body = WyrdProblem),
        (status = 503, description = "No GitHub App is configured, or the registry is \
          unavailable (WYRD_GITHUB_503_NOT_CONFIGURED, \
          WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "GitHub"
)]
#[tracing::instrument(
    skip(state, caller, query),
    fields(operation = "github_connection.setup")
)]
async fn setup(
    State(state): State<GithubState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<GithubSetupQuery>, QueryRejection>,
) -> Result<Response, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    let redirect = state.connections().setup(&caller, &query).await?;
    let app = state.github.as_deref().ok_or_else(not_configured)?;
    let location = HeaderValue::from_str(redirect.authorize_url.as_str())
        .map_err(|_| crate::app::unavailable("the authorization URL"))?;
    let cookie = cookie_header(
        &app.settings().public_url,
        BINDING_COOKIE,
        redirect.binding.expose_secret(),
        CALLBACK_PATH,
        TRANSACTION_TTL.as_secs(),
    );
    Ok(no_store(
        StatusCode::FOUND,
        [(header::LOCATION, location), (header::SET_COOKIE, cookie)],
    ))
}

/// GitHub's OAuth callback: verify the authorization and installation and
/// associate it with the signed-in tenant.
///
/// # Errors
/// Returns a stable Wyrd error for a malformed query, missing
/// `github_connections:write`, a refused or conflicting association, no
/// configured App, an unreachable GitHub, or a failed write.
#[utoipa::path(
    get,
    path = "/integrations/github/callback",
    params(
        ("code" = Option<String>, Query, description = "Transient user authorization code"),
        ("state" = Option<String>, Query, description = "The transaction's one-use state"),
        ("installation_id" = Option<u64>, Query, description = "Installation GitHub reports; a hint"),
        ("setup_action" = Option<String>, Query, description = "GitHub's setup action; informational"),
        ("error" = Option<String>, Query, description = "OAuth error when authorization was denied")
    ),
    responses(
        (status = 200, description = "Associated", body = GithubConnectionView),
        (status = 400, description = "The query is malformed \
          (WYRD_SPEC_400_VALIDATION, WYRD_GITHUB_400_INVALID_REQUEST)", body = WyrdProblem),
        (status = 401, description = "The browser has no Wyrd session \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks github_connections:write, or \
          a connection check refused (WYRD_PERMISSION_403_DENIED_RBAC, \
          WYRD_GITHUB_403_CONNECTION_REFUSED)", body = WyrdProblem),
        (status = 409, description = "The connection changed, the tenant holds another \
          installation, or another tenant holds this one \
          (WYRD_GITHUB_409_CONNECTION_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "No GitHub App is configured, GitHub is unreachable, \
          or the registry is unavailable (WYRD_GITHUB_503_NOT_CONFIGURED, \
          WYRD_GITHUB_503_PROVIDER_UNAVAILABLE, WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)",
          body = WyrdProblem)
    ),
    tag = "GitHub"
)]
#[tracing::instrument(
    skip(state, caller, headers, query),
    fields(operation = "github_connection.callback")
)]
async fn callback(
    State(state): State<GithubState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    headers: HeaderMap,
    query: Result<Query<GithubCallbackQuery>, QueryRejection>,
) -> Result<Response, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    let mut bindings = cookie_pairs(&headers).filter(|(name, _)| *name == BINDING_COOKIE);
    let binding = match (bindings.next(), bindings.next()) {
        (Some((_, value)), None) => Some(value),
        _ => None,
    };
    let view = state
        .connections()
        .callback(&caller, &query, binding)
        .await?;
    let app = state.github.as_deref().ok_or_else(not_configured)?;
    let cleared = cookie_header(
        &app.settings().public_url,
        BINDING_COOKIE,
        "",
        CALLBACK_PATH,
        0,
    );
    Ok(([(header::SET_COOKIE, cleared)], Json(view)).into_response())
}

/// One GitHub webhook delivery, authenticated by `X-Hub-Signature-256`.
///
/// # Errors
/// Returns a stable Wyrd error for a missing or wrong signature, a body that
/// is not an event, a suspension GitHub cannot report or that raced a
/// connection change, no configured App, or a failed write.
#[utoipa::path(
    post,
    path = "/integrations/github/webhook",
    request_body(content = String, description = "GitHub's event payload, signed"),
    responses(
        (status = 202, description = "Accepted"),
        (status = 400, description = "The body is not a GitHub event \
          (WYRD_GITHUB_400_INVALID_REQUEST)", body = WyrdProblem),
        (status = 401, description = "The signature does not verify \
          (WYRD_GITHUB_401_WEBHOOK_REFUSED)", body = WyrdProblem),
        (status = 409, description = "The connection changed while GitHub reported a \
          suspension; redeliver (WYRD_GITHUB_409_CONNECTION_CONFLICT)", body = WyrdProblem),
        (status = 421, description = "This server's deployment target does not run queued Verifier \
          work (WYRD_VERIFICATION_421_WRONG_TARGET)", body = WyrdProblem),
        (status = 503, description = "No GitHub App is configured, GitHub could not report \
          a suspension, or the registry is unavailable (WYRD_GITHUB_503_NOT_CONFIGURED, \
          WYRD_GITHUB_503_PROVIDER_UNAVAILABLE, WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    security(()),
    tag = "GitHub"
)]
#[tracing::instrument(
    skip(state, headers, body),
    fields(operation = "github_connection.webhook")
)]
async fn webhook(
    State(state): State<GithubState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, WyrdErrorResponse> {
    let header_str = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    if let WebhookDisposition::PullRequest {
        app: _,
        tenant,
        installation_id,
        delivery,
    } = state
        .connections()
        .handle_webhook(
            header_str("x-github-event"),
            header_str("x-github-delivery"),
            header_str("x-hub-signature-256"),
            &body,
        )
        .await?
    {
        let app = state.github.clone().ok_or_else(not_configured)?;
        let event: PullRequestEvent = serde_json::from_slice(&body).map_err(|_| {
            wyrd_spec::error::WyrdError::GithubRequestInvalid {
                message: "the webhook body is not a pull_request event".to_owned(),
                details: serde_json::json!({ "field": "body" }),
            }
        })?;
        (state.pull_request_webhook)(app, tenant, installation_id, delivery, event).await?;
    }
    Ok(StatusCode::ACCEPTED)
}
