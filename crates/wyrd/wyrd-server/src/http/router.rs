//! Axum router namespace for Wyrd server surfaces.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::sync::Arc;

use axum::Router;
use axum::error_handling::HandleErrorLayer;
use axum::extract::{FromRef, Request};
use axum::middleware;
use tower::ServiceBuilder;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::classify::{
    ClassifiedResponse, ClassifyResponse, MakeClassifier, NeverClassifyEos, ServerErrorsAsFailures,
    ServerErrorsFailureClass,
};
use tower_http::trace::{DefaultOnResponse, OnResponse as _, TraceLayer};
use tracing::Span;
use utoipa::{Modify, OpenApi};
use utoipa_axum::router::OpenApiRouter;
use wyrd_spec::error::WyrdError;

use wyrd_server_analytics::{
    analytics_router, bifrost_router, observe_router, query_router, rum_router, short_links_router,
    usage_router,
};
use wyrd_server_auth::AuthHandles;
use wyrd_server_gateway::routes::gateway_capabilities_router;
use wyrd_server_gateway::{gateway_ingress_router, gateway_router};
use wyrd_server_github::{github_router, github_setup_router, github_webhook_router};
use wyrd_server_http::HttpPrincipal;
use wyrd_server_http::error::WyrdErrorResponse;
use wyrd_server_http::middleware::authenticate::{
    private_responses, require_authenticated, require_bifrost_authenticated,
    require_otlp_authenticated, require_tenant_authenticated, require_tenant_route,
};
use wyrd_server_http::middleware::seat_limit::require_seats;
use wyrd_server_platform::{
    admin_router, auth_router, identity_router, operator_connections_router,
    permissions_catalog_router, platform_auth_router, platform_console_router,
    platform_credentials_router, platform_deletion_router, platform_identity_router,
    platform_login_router, platform_reservations_router, platform_router, platform_social_router,
    platform_stored_secrets_router, platform_telemetry_router, platform_tenant_policy_router,
    principals_router, subscription_notice_router, subscription_router, tenant_policy_router,
    workspace_deletion_router,
};
use wyrd_server_registry::{cards_router, experiments_router, storage_router};
use wyrd_server_verification::verification_router;

use crate::components::health::health_router;
use crate::http::openapi::{
    BrowserSessionAddon, ProblemMediaAddon, SecurityAddon, TENANT_MOUNT, TenantRouteAddon,
    WyrdApiDoc,
};
use crate::http::otlp::router as otlp_router;
use crate::state::AppState;

/// Builds the server's whole HTTP surface over `state`.
///
/// Health probes stay outside every fallible layer. The other routes are
/// grouped by how a request proves its workspace: product and Bifrost routes
/// under the tenant mount, whose key must name the caller's own tenant;
/// capability discovery and GitHub setup beside it under `/v1`, where the
/// verified caller alone selects the workspace; signed webhooks, OTLP, raw-key
/// inference ingress and MCP, each with its own protocol's credential; and
/// the sign-in and platform routes, which authenticate themselves. Product,
/// Bifrost, discovery and GitHub setup routes also admit the workspace's
/// seats and subscription. Every group but MCP contributes to the served
/// `OpenAPI` document.
pub fn build_router(state: AppState) -> Router {
    let tenant_spans = state.bifrost.tenant_span_sink();
    // Unprotected: /healthz and /readyz skip the fallible middleware stack so
    // they can respond even when inner layers are under pressure or broken.
    let unprotected = health_router().layer(CatchPanicLayer::custom(
        wyrd_server_http::error::wyrd_panic_response,
    ));

    // Default-deny: authentication is a property of the whole /v1 nest, not any
    // single handler. Each route group carries the verification layer for its
    // audience: the Bifrost and query routers accept a `bifrost`-audience
    // delegated token, every other group accepts only `wyrd`, so a token bound
    // to Bifrost cannot be replayed anywhere else. Unknown /v1 paths reach
    // v1_not_found, whose `AuthenticatedPrincipal` extractor rejects with 401
    // before the 404 is built (no route-existence oracle). attach_request_id
    // remains outermost on `protected`, so the RequestId extension is already
    // present when these layers run.
    //
    // Both product groups are mounted under `/v1/tenants/{tenantKey}`, and
    // inside each group's authentication layer `require_tenant_route` refuses
    // a key that is not the verified caller's own tenant before any handler,
    // then `require_seats` refuses a normal write of a workspace over its
    // plan's seats or unpaid, and a closed one's members.
    let auth = AuthHandles::from_ref(&state);
    let bifrost_group = bifrost_group(&state, &auth);
    // OTLP alone also admits a stock exporter's `x-wyrd-api-key`.
    let otlp_group: OpenApiRouter<()> =
        otlp_router()
            .with_state(state.clone())
            .layer(middleware::from_fn_with_state(
                auth.clone(),
                require_otlp_authenticated,
            ));
    let tenant_group = tenant_group(&state, &auth);
    // GitHub returns every tenant's browser to the one App's fixed Setup URL
    // and callback, so those two stay outside the tenant mount: they
    // authenticate the tenant caller exactly as the product routes do, and the
    // caller's verified tenant, not a path key, selects the connection.
    let github_setup_group: OpenApiRouter<()> = seated(
        &state,
        &auth,
        github_setup_router(state.github_state().clone()),
    )
    .layer(middleware::from_fn_with_state(
        auth.clone(),
        require_tenant_authenticated,
    ));
    // The shared permission catalog carries static vocabulary only, so it
    // stays outside the tenant mount: cookie calls select one workspace with
    // `?tenant=<key>`, and bearer calls use the verified principal.
    let shared_access_group: OpenApiRouter<()> =
        permissions_catalog_router(state.platform_state().clone()).layer(
            middleware::from_fn_with_state(auth.clone(), require_tenant_authenticated),
        );
    // The routes whose layer also accepts a browser session, read from the
    // registrations that mount them, so the document offers the cookie there
    // and nowhere else.
    let browser_session_paths = [&tenant_group, &bifrost_group]
        .into_iter()
        .flat_map(|group| group.get_openapi().paths.paths.keys())
        .map(|path| format!("{TENANT_MOUNT}{path}"))
        .chain(
            github_setup_group
                .get_openapi()
                .paths
                .paths
                .keys()
                .chain(shared_access_group.get_openapi().paths.paths.keys())
                .map(|path| format!("/v1{path}")),
        )
        .collect();
    // GitHub's webhook authenticates by its delivery signature, verified by
    // the handler before anything is read or routed; a configured billing
    // authority's notices do the same. They and OTLP are protocol surfaces, so
    // they stay outside the tenant mount.
    let v1_group: OpenApiRouter<()> = OpenApiRouter::new()
        .fallback(v1_not_found)
        .with_state(state.clone())
        .nest(
            TENANT_MOUNT.trim_start_matches("/v1"),
            tenant_group.merge(bifrost_group),
        )
        .merge(github_setup_group)
        .merge(shared_access_group)
        .merge(discovery_group(&state, &auth))
        .merge(github_webhook_router(state.github_state().clone()))
        .merge(subscription_notice_router(state.platform_state().clone()))
        .merge(otlp_group);

    // One MCP endpoint on the one public listener. It sits inside the same
    // protected edge as `/v1` — request-id, panic capture, load-shed,
    // concurrency, timeout, body limit — and carries the same default-deny
    // authentication, so `rmcp` never sees an unverified caller. The route is
    // not nested under `/v1`: the MCP protocol version, not the Wyrd API
    // version, governs this surface's compatibility. It speaks its own
    // protocol rather than the Wyrd HTTP contract, so it is mounted on a plain
    // Axum router and is deliberately not an OpenAPI operation. The check is a
    // route layer so it guards `/mcp` alone: a path no route matches stays an
    // ordinary miss rather than an authentication challenge.
    let mcp_route = Router::new()
        .route_service(
            "/mcp",
            wyrd_server_mcp::mcp_service(state.mcp_state().clone()),
        )
        .route_layer(middleware::from_fn_with_state(
            auth.clone(),
            require_authenticated,
        ));

    // Routing and documentation come out of the same composition: every handler
    // is registered once, through `routes!`, and the served document is
    // whatever that registration produced. There is no second list of paths to
    // keep in step with this one. Gateway inference sits outside `/v1`'s
    // default-deny layer because each protocol authenticates its own SDK
    // credential carrier, but it is documented by the same composition.
    let api: OpenApiRouter<()> = platform_routes(&state)
        .merge(gateway_ingress_router(state.gateway_state().clone()))
        .nest("/v1", v1_group);
    let (routed, mut document) = api.split_for_parts();
    // The document-wide modifiers run after composition because they read the
    // assembled paths.
    SecurityAddon.modify(&mut document);
    BrowserSessionAddon {
        paths: browser_session_paths,
    }
    .modify(&mut document);
    ProblemMediaAddon.modify(&mut document);
    TenantRouteAddon.modify(&mut document);
    let document = Arc::new(document);

    let protected = apply_protected_edge(routed.merge(mcp_route), &state);

    let router = Router::new()
        .merge(unprotected.with_state(state))
        .route(
            "/openapi.json",
            axum::routing::get(move || {
                let document = Arc::clone(&document);
                async move { axum::Json(document) }
            }),
        )
        .merge(protected)
        .merge(crate::http::spa::SpaAssets::embedded().router())
        .layer(axum::middleware::from_fn(
            wyrd_server_http::middleware::metrics::track_metrics,
        ))
        .layer(axum::middleware::from_fn(
            wyrd_server_http::middleware::trace_context::attach_trace_context,
        ));
    traced(router, tenant_spans)
}

/// Refuses in `group` a normal write of a workspace over its plan's seats or
/// unpaid, and a closed one's members. The caller layers authentication
/// outside it.
fn seated(state: &AppState, auth: &AuthHandles, group: OpenApiRouter<()>) -> OpenApiRouter<()> {
    group.layer(middleware::from_fn_with_state(
        (auth.clone(), Arc::clone(&state.tenant_policies)),
        require_seats,
    ))
}

/// The Bifrost and query routes under the tenant mount, which also accept a
/// `bifrost`-audience delegated token.
fn bifrost_group(state: &AppState, auth: &AuthHandles) -> OpenApiRouter<()> {
    let group = OpenApiRouter::new()
        .merge(bifrost_router(state.analytics().clone()))
        .merge(query_router(state.analytics().clone()));
    seated(state, auth, group)
        .layer(middleware::from_fn_with_state(
            auth.clone(),
            require_tenant_route,
        ))
        .layer(middleware::from_fn_with_state(
            auth.clone(),
            require_bifrost_authenticated,
        ))
}

/// Every other product route under the tenant mount.
fn tenant_group(state: &AppState, auth: &AuthHandles) -> OpenApiRouter<()> {
    let group = OpenApiRouter::new()
        .merge(principals_router(state.platform_state().clone()))
        .merge(operator_connections_router(state.platform_state().clone()))
        .merge(admin_router(state.platform_state().clone()))
        .merge(identity_router(state.platform_state().clone()))
        .merge(tenant_policy_router(state.platform_state().clone()))
        .merge(subscription_router(state.platform_state().clone()))
        .merge(workspace_deletion_router(state.platform_state().clone()))
        .merge(storage_router(state.registry().clone()))
        .merge(cards_router(state.registry().clone()))
        .merge(experiments_router(state.registry().clone()))
        .merge(analytics_router(state.analytics().clone()))
        .merge(observe_router(state.analytics().clone()))
        .merge(short_links_router(state.analytics().clone()))
        .merge(rum_router(state.analytics().clone()))
        .merge(usage_router(state.analytics().clone()))
        .merge(gateway_router(state.gateway_state().clone()))
        .merge(github_router(state.github_state().clone()))
        .merge(verification_router(state.verification_state().clone()));
    seated(state, auth, group)
        .layer(middleware::from_fn_with_state(
            auth.clone(),
            require_tenant_route,
        ))
        .layer(middleware::from_fn_with_state(
            auth.clone(),
            require_tenant_authenticated,
        ))
}

/// Capability discovery, outside the tenant mount: the caller's verified tenant
/// selects the workspace. It admits only an access token, so neither a browser
/// session nor, unlike the inference routes it describes, a raw API key.
fn discovery_group(state: &AppState, auth: &AuthHandles) -> OpenApiRouter<()> {
    let group = gateway_capabilities_router(state.gateway_state().clone());
    seated(state, auth, group).layer(middleware::from_fn_with_state(
        auth.clone(),
        require_authenticated,
    ))
}

/// The document root with the sign-in and platform routes, which authenticate
/// themselves outside `/v1`.
fn platform_routes(state: &AppState) -> OpenApiRouter<()> {
    let platform = state.platform_state().clone();
    let api: OpenApiRouter<()> = OpenApiRouter::with_openapi(WyrdApiDoc::openapi())
        .merge(auth_router(platform.clone()))
        .merge(platform_auth_router(platform.clone()))
        .merge(platform_login_router(platform.clone()))
        .merge(platform_console_router(platform.clone()))
        .merge(platform_router(platform.clone()))
        .merge(platform_reservations_router(platform.clone()))
        .merge(platform_tenant_policy_router(platform.clone()))
        .merge(platform_deletion_router(platform.clone()))
        .merge(platform_identity_router(platform.clone()))
        .merge(platform_social_router(platform.clone()))
        .merge(platform_credentials_router(platform.clone()))
        .merge(platform_stored_secrets_router(platform.clone()))
        .merge(platform_telemetry_router(platform.clone()));
    #[cfg(feature = "bench")]
    let api = api.merge(wyrd_server_platform::platform_benchmark_router(platform));
    api
}

/// Wraps `router` in the per-request trace span and response log.
///
/// A 5xx response or a handler error logs as a request failure at ERROR,
/// except a not-ready `/readyz`, whose 503 is the probe's expected answer
/// while dependencies start; readiness transitions are logged by the
/// readiness loop instead.
fn traced(router: Router, tenant_spans: Option<Arc<dyn wyrd_telemetry::TenantSpanSink>>) -> Router {
    router.layer(
        TraceLayer::new(RequestFailures::default())
            .make_span_with(move |request: &Request| request_span(request, tenant_spans.as_ref()))
            .on_response(record_response),
    )
}

/// Opens the SERVER span of one HTTP request.
///
/// A valid inbound `traceparent` makes the caller's span its parent, so the
/// request and everything done on its behalf continue the caller's trace; a
/// missing, malformed, or repeated one leaves it the root of a new trace. It
/// records the method, path, and version but never the query: a URL-borne
/// credential, such as a provider SDK's `?key=` that ingress refuses, is
/// already in the request when this span opens, before any authentication
/// runs, and must not reach logs or exported traces. It also carries the
/// OpenTelemetry HTTP server attributes: `http.request.method`, `http.route`
/// as the matched route template (never the raw path), and
/// `http.response.status_code`, which [`record_response`] fills in. A
/// continued trace stages its tenant span copies on this server's
/// `tenant_spans` sink, except a platform trace read, which is diagnostic
/// work from its root and carries no sink. A benchmark server attaches its declared benchmark
/// headers to the span as it opens
/// ([`wyrd_benchmark::label_request`]); they select a timing
/// series only and carry no authority.
pub(crate) fn request_span(
    request: &Request,
    tenant_spans: Option<&Arc<dyn wyrd_telemetry::TenantSpanSink>>,
) -> Span {
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(axum::extract::MatchedPath::as_str);
    let span = tracing::info_span!(
        "request",
        otel.kind = "server",
        path = request.uri().path(),
        http.request.method = %request.method(),
        http.route = route,
        http.response.status_code = tracing::field::Empty,
    );
    // A platform trace read is diagnostic work from its root: without the
    // sink, neither it nor anything it opens is projected, so reading
    // diagnostics records none of itself. It has no tenant to copy for.
    let diagnostic_read =
        route.is_some_and(|route| route.starts_with("/platform/telemetry/traces"));
    wyrd_telemetry::serve_request(
        &span,
        wyrd_telemetry::inbound_context(request.headers()).as_ref(),
        tenant_spans.filter(|_| !diagnostic_read),
    );
    wyrd_benchmark::label_request(&span, request.headers());
    span
}

/// Classifies request outcomes for the trace layer's failure log.
///
/// As a [`MakeClassifier`] it marks a `/readyz` request; as the per-request
/// [`ClassifyResponse`] it treats that request's 503 as a successful probe
/// answer and classifies everything else as [`ServerErrorsAsFailures`] does.
#[derive(Clone, Copy, Default)]
struct RequestFailures {
    /// Whether the request is the readiness probe.
    readiness_probe: bool,
}

impl MakeClassifier for RequestFailures {
    type Classifier = Self;
    type FailureClass = ServerErrorsFailureClass;
    type ClassifyEos = NeverClassifyEos<ServerErrorsFailureClass>;

    /// The classifier for one request, marked when it targets `/readyz`.
    fn make_classifier<B>(&self, request: &axum::http::Request<B>) -> Self {
        Self {
            readiness_probe: request.uri().path() == "/readyz",
        }
    }
}

impl ClassifyResponse for RequestFailures {
    type FailureClass = ServerErrorsFailureClass;
    type ClassifyEos = NeverClassifyEos<ServerErrorsFailureClass>;

    /// A readiness 503 succeeds; any other response is classified by status.
    fn classify_response<B>(
        self,
        response: &axum::http::Response<B>,
    ) -> ClassifiedResponse<Self::FailureClass, Self::ClassifyEos> {
        if self.readiness_probe && response.status() == axum::http::StatusCode::SERVICE_UNAVAILABLE
        {
            return ClassifiedResponse::Ready(Ok(()));
        }
        ServerErrorsAsFailures::new().classify_response(response)
    }

    /// A handler error is always a failure.
    fn classify_error<E: std::fmt::Display + 'static>(self, error: &E) -> Self::FailureClass {
        ServerErrorsAsFailures::new().classify_error(error)
    }
}

/// Records the response status on the request span, then logs the response
/// as the default `TraceLayer` does.
fn record_response(response: &axum::response::Response, latency: std::time::Duration, span: &Span) {
    span.record("http.response.status_code", response.status().as_u16());
    DefaultOnResponse::default().on_response(response, latency, span);
}

/// Apply the core protective edge stack to `router`: private caching,
/// request-id propagation, panic→`WyrdError` capture, tower error mapping,
/// load-shed, concurrency, timeout, and body limit. This is exactly what wraps core `/v1`; it is reused
/// by `WyrdServer::merge_http_protected` so enterprise write routes get an
/// identical edge. Does NOT add authentication — callers layer
/// `require_authenticated` themselves (core does it on `v1_group`;
/// `merge_http_protected` does it before calling this).
///
/// Generic over `S` so it can be applied to both `Router<AppState>` (core) and
/// `Router<()>` (finalized enterprise routers). The protective layers derive
/// their configuration from `state: &AppState`; the router's state parameter
/// `S` is independent and unchanged.
///
/// Every response behind this edge is private to its caller — platform,
/// sign-in, `/v1`, MCP and gateway answers, and the edge's own refusals
/// (load-shed, timeout, body limit, panic) — so `private_responses` marks it
/// `Cache-Control: no-store` unless its handler already chose a policy.
/// Public resources (`/healthz`, `/readyz`, `/openapi.json`) sit outside it.
///
/// Full request traversal (outermost → innermost):
///   0. private_responses — `no-store` on every response that has no policy
///   1. attach_request_id — mints/propagates ID; injects instance into errors
///   2. CatchPanic — converts panics to 500 before they escape the stack
///   3. HandleErrorLayer — maps BoxError (Elapsed, Overloaded) → HTTP response
///   4. EdgeCapacity (two layers) — load-sheds requests beyond the in-flight
///      concurrency cap; `POST /v1/tenants/{tenantKey}/query` bypasses both and waits in Oracle's bounded
///      query queue instead
///   6. EdgeTimeout — enforces the per-request deadline; `POST /v1/tenants/{tenantKey}/query`
///      hands its remaining wait to the Oracle query deadline after admission
///   7. WyrdBodyLimit — enforces max body size
///   8. DefaultBodyLimit::disable — leaves WyrdBodyLimit as the only size
///      policy for extractors and explicit route readers
///   9. handler
pub(crate) fn apply_protected_edge<S>(router: Router<S>, state: &AppState) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let inner_stack = ServiceBuilder::new()
        .layer(HandleErrorLayer::new(
            wyrd_server_http::error::map_tower_error_to_wyrd,
        ))
        .layer(
            wyrd_server_http::middleware::edge_capacity::EdgeCapacityLayer::new(
                state.settings.limits.concurrency,
            ),
        )
        .layer(
            wyrd_server_http::middleware::edge_timeout::EdgeTimeoutLayer::new(
                state.settings.limits.timeout,
            ),
        )
        .layer(wyrd_server_http::middleware::body_limit::wyrd_body_limit(
            state.settings.limits.body_bytes,
            state
                .bifrost
                .serves_api()
                .then(|| state.bifrost.gate().otlp_decoding_message_size()),
            state
                .bifrost
                .serves_api()
                .then(|| state.bifrost.transport_admission()),
            state.bifrost.transport_admission().process_memory().clone(),
        ));
    router
        // Wyrd's body limit above is the one request-size policy here; Axum's
        // own 2 MiB extraction default would silently cap it.
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(inner_stack)
        .layer(CatchPanicLayer::custom(
            wyrd_server_http::error::wyrd_panic_response,
        ))
        .layer(middleware::from_fn(
            wyrd_server_http::middleware::request_id::attach_request_id,
        ))
        .layer(middleware::from_fn(private_responses))
}

/// Answer an unmatched `/v1` path with `404` — but only for an authenticated
/// caller.
///
/// The [`AuthenticatedPrincipal`] extractor runs first and rejects with `401`,
/// so an unauthenticated caller cannot probe which routes exist.
///
/// # Errors
/// Always returns an error: the extractor's `400`/`401`/`503`, or `404`.
async fn v1_not_found(
    _principal: HttpPrincipal,
    request: Request,
) -> Result<(), WyrdErrorResponse> {
    Err(WyrdError::NotFound {
        message: "Wyrd route not found".to_owned(),
        details: serde_json::json!({ "path": request.uri().path() }),
    }
    .into())
}

#[cfg(test)]
mod tests {
    //! Request trace failure logging.

    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::routing::get;
    use tower::ServiceExt as _;

    use super::*;
    use wyrd_dev_fixtures::logs::LogCapture;

    /// Send `GET path` through `router` and return the response status.
    ///
    /// # Panics
    /// Panics when the request cannot be built or the router fails.
    async fn status_of(router: &Router, path: &str) -> StatusCode {
        let request = Request::get(path).body(Body::empty()).expect("request");
        router
            .clone()
            .oneshot(request)
            .await
            .expect("router")
            .status()
    }

    /// A not-ready `/readyz` 503 is the probe's answer, logged below ERROR,
    /// while the same 503 from any other route still logs as a failure.
    ///
    /// # Panics
    /// Panics when the readiness 503 logs at ERROR or the control does not.
    #[tokio::test]
    async fn readiness_503_is_not_logged_as_a_failure() {
        let unavailable = || async { StatusCode::SERVICE_UNAVAILABLE };
        let router = traced(
            Router::new()
                .route("/readyz", get(unavailable))
                .route("/v1/cards", get(unavailable)),
            None,
        );
        let logs = LogCapture::install();

        assert_eq!(
            status_of(&router, "/readyz").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let readiness = logs.text();
        assert!(!readiness.contains("ERROR"), "{readiness}");
        assert!(readiness.contains("DEBUG"), "{readiness}");

        assert_eq!(
            status_of(&router, "/v1/cards").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let control = logs.text();
        assert!(control.contains("ERROR"), "{control}");
    }
}
