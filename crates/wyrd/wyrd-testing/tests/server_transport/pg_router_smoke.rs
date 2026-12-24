//! Edge-contract coverage for the composed Wyrd HTTP router.
//!
//! Every case drives [`WyrdTestServer`], which boots the server through
//! `wyrd_server_bifrost::compose_bifrost` and `build_router`, so the router,
//! middleware stack, and default-deny auth layer under assertion are the
//! production ones. The suite locks the edge behaviour that no individual
//! handler owns: request-id propagation, the 401/413/503 problem+json arms,
//! `/healthz` and `/readyz` shapes, and the guarantee that an unauthenticated
//! caller cannot distinguish a real `/v1` route from a missing one.

use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::{Request, StatusCode};
use wyrd_server::components::health::{ProbeOutcome, ProbeReason, ReadinessSnapshot};
use wyrd_testing::WyrdTestServer;

/// Build an upload-init request body that is well formed enough to pass the
/// auth layer and reach its handler.
fn upload_init_body() -> axum::body::Body {
    axum::body::Body::from(
        serde_json::json!({
            "card_uid": "018f0000-0000-7000-8000-000000000001",
            "relative_path": "model.bin",
            "expected_sha256": "abc",
            "expected_size_bytes": 1
        })
        .to_string(),
    )
}

/// Collect a response body and parse it as the Wyrd problem+json envelope.
///
/// # Panics
/// Panics when the body cannot be collected or is not valid JSON.
async fn problem_json(response: axum::response::Response) -> serde_json::Value {
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body collects");
    serde_json::from_slice(&body).expect("problem JSON")
}

/// `/healthz` is a liveness probe: it must answer before auth and must not
/// acquire a request id, so a probe cannot inflate request-id telemetry.
#[tokio::test]
async fn healthz_returns_ok_without_request_id() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");

    let response = server
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("wyrd-request-id"));
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body collects");
    assert_eq!(&body[..], b"ok");

    server.shutdown().await.expect("server shuts down");
}

/// An unauthenticated `/v1` call must be refused as problem+json carrying the
/// stable code and a request id an agent can quote back in a support request.
#[tokio::test]
async fn unauthenticated_v1_request_returns_problem_json() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");

    let response = server
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/tenants/test-tenant-1/cards/upload/init")
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/problem+json")
    );
    assert!(response.headers().contains_key("wyrd-request-id"));

    let problem = problem_json(response).await;
    assert_eq!(problem["code"], "WYRD_AUTH_401_UNAUTHENTICATED");
    assert_eq!(problem["status"], 401);

    server.shutdown().await.expect("server shuts down");
}

/// A real minted token must clear the principal extractor. The handler may
/// still fail downstream; the contract asserted here is only that the edge
/// stack does not reject an authenticated caller.
#[tokio::test]
async fn request_with_real_jwt_passes_extractor() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let user = server
        .bootstrap_user("router-smoke", &["admin"])
        .await
        .expect("user bootstraps");

    let response = server
        .oneshot_authenticated(
            user.jwt()
                .expect("bootstrapped user carries a minted token"),
            Request::builder()
                .method("POST")
                .uri("/v1/tenants/test-tenant-1/cards/upload/init")
                .header("content-type", "application/json")
                .body(upload_init_body())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);

    server.shutdown().await.expect("server shuts down");
}

/// A missing credential header is an authentication failure, not a malformed
/// request: it must map to the 401 arm rather than 400.
#[tokio::test]
async fn request_with_missing_header_returns_401_unauthenticated() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");

    let response = server
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/tenants/test-tenant-1/cards/upload/init")
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let problem = problem_json(response).await;
    assert_eq!(problem["code"], "WYRD_AUTH_401_UNAUTHENTICATED");

    server.shutdown().await.expect("server shuts down");
}

/// Guards two invariants: `/auth/token` is not behind the default-deny layer
/// (otherwise no client could ever obtain a first token), and auth routes still
/// carry `wyrd-request-id` from `attach_request_id`.
#[tokio::test]
async fn auth_routes_are_reachable_without_credential_and_carry_request_id() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");

    let response = server
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/token")
                .header("content-type", "application/json")
                .body(axum::body::Body::from("{}"))
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_ne!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "/auth/token must be reachable without a credential (public route)"
    );
    assert!(
        response.headers().contains_key("wyrd-request-id"),
        "auth routes sit in the protected router and must carry wyrd-request-id"
    );

    server.shutdown().await.expect("server shuts down");
}

/// When the composed state has no token verifier, every `/v1` request must
/// answer `503 WYRD_AUTH_503_VERIFY_UNAVAILABLE` — not 401 and not 500. This
/// locks the third arm of the 400/401/503 auth-error contract and the
/// `retry_after_seconds` hint agents use for backoff.
#[tokio::test]
async fn v1_request_without_verifier_configured_returns_503() {
    let issuer = WyrdTestServer::start_in_process()
        .await
        .expect("token-issuing server starts");
    let user = issuer
        .bootstrap_user("verify-unavailable", &["admin"])
        .await
        .expect("user bootstraps");
    let token = user
        .jwt()
        .expect("bootstrapped user carries a minted token")
        .to_owned();
    issuer.shutdown().await.expect("issuer shuts down");

    let server = WyrdTestServer::builder()
        .without_token_verifier_for_test()
        .start_in_process()
        .await
        .expect("verifier-less server starts");

    let response = server
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/tenants/test-tenant-1/cards/upload/init")
                .header("x-wyrd-access-token", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let problem = problem_json(response).await;
    assert_eq!(problem["code"], "WYRD_AUTH_503_VERIFY_UNAVAILABLE");
    assert_eq!(problem["status"], 503);

    server.shutdown().await.expect("server shuts down");
}

/// `/healthz` must never answer as problem+json; Kubernetes treats the body as
/// opaque and a problem envelope here would signal a routing regression.
#[tokio::test]
async fn healthz_returns_ok_without_problem_json() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");

    let response = server
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        !content_type.contains("problem"),
        "/healthz must not return problem+json"
    );

    server.shutdown().await.expect("server shuts down");
}

/// On cold boot the readiness snapshot is all-warmup, so `/readyz` must refuse
/// with 503 problem+json rather than reporting a server that cannot yet serve.
#[tokio::test]
async fn readyz_returns_json_even_on_cold_boot() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");

    let response = server
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/problem+json")
    );
    let problem = problem_json(response).await;
    assert_eq!(problem["code"], "WYRD_SERVER_503_NOT_READY");
    assert_eq!(problem["status"], 503);

    server.shutdown().await.expect("server shuts down");
}

/// Publish an all-ok snapshot into the composed state's live readiness cell and
/// assert `/readyz` flips to 200. Guards the success path so a wrong status code
/// or serialization regression cannot silently block Kubernetes readiness.
#[tokio::test]
async fn readyz_returns_ok_when_all_probes_pass() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");

    let ok_probe = ProbeOutcome {
        ok: true,
        reason: ProbeReason::Ok,
        elapsed_ms: 1,
    };
    server
        .state()
        .health
        .readiness
        .store(Arc::new(ReadinessSnapshot {
            postgres: ok_probe.clone(),
            storage: ok_probe.clone(),
            scribe: ok_probe.clone(),
            oracle: ok_probe.clone(),
            peer: ok_probe,
            forge_coordinator: None,
            forge_worker: None,
            verification: None,
            scribe_fault_is_role_local: false,
        }));

    let response = server
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body collects");
    let json: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(json["status"], "ok");

    server.shutdown().await.expect("server shuts down");
}

/// A body past the configured ceiling, whether its length is known or only
/// discovered while streaming, must be refused as 413 problem+json with its
/// request id by the edge layer, before any handler or credential check
/// consumes it.
#[tokio::test]
async fn oversized_body_returns_413_problem_json() {
    let server = WyrdTestServer::builder()
        .with_limits_for_test(wyrd_server_foundation::LimitsConfig {
            body_bytes: 10,
            audio_upload_bytes: 26_214_400,
            timeout: std::time::Duration::from_secs(30),
            concurrency: 1024,
        })
        .start_in_process()
        .await
        .expect("test server starts");

    // A sized body and a streamed one of unknown length are both refused.
    let streamed = || {
        axum::body::Body::from_stream(tokio_stream::iter(
            (0..10).map(|_| Ok::<_, std::io::Error>("a".repeat(10))),
        ))
    };
    for body in [axum::body::Body::from("a".repeat(100)), streamed()] {
        let response = server
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/tenants/test-tenant-1/cards/upload/init")
                    .header("content-type", "application/json")
                    .header("x-wyrd-access-token", "Bearer invalid.token.here")
                    .body(body)
                    .expect("request builds"),
            )
            .await
            .expect("router responds");

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/problem+json")
        );
        assert!(
            response.headers().contains_key("wyrd-request-id"),
            "the refusal carries its request id"
        );
        let problem = problem_json(response).await;
        assert_eq!(problem["code"], "WYRD_SPEC_413_PAYLOAD_TOO_LARGE");
    }

    server.shutdown().await.expect("server shuts down");
}

/// A generic buffered body is charged to the process memory ledger before
/// it is buffered: when process memory cannot hold it, a sized or streamed
/// body is refused as retryable 503 problem+json with `Retry-After: 1` before
/// any credential check, and once the memory frees the same request reaches
/// the auth layer.
///
/// # Panics
/// Panics when the server fails to start or a status, header, or code differs.
#[tokio::test]
async fn generic_body_beyond_process_memory_returns_503() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let memory = server
        .state()
        .bifrost
        .transport_admission()
        .process_memory()
        .clone();
    let request = |body: axum::body::Body| {
        Request::builder()
            .method("POST")
            .uri("/v1/tenants/test-tenant-1/cards/upload/init")
            .header("content-type", "application/json")
            .header("x-wyrd-access-token", "Bearer invalid.token.here")
            .body(body)
            .expect("request builds")
    };
    let streamed = || {
        axum::body::Body::from_stream(tokio_stream::iter(
            (0..10).map(|_| Ok::<_, std::io::Error>("a".repeat(10))),
        ))
    };

    let occupant = memory
        .try_charge(memory.available() - 10)
        .expect("the test occupies process memory");
    for body in [axum::body::Body::from("a".repeat(100)), streamed()] {
        let response = server
            .oneshot(request(body))
            .await
            .expect("router responds");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("1")
        );
        let problem = problem_json(response).await;
        assert_eq!(problem["code"], "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
    }
    drop(occupant);

    let response = server
        .oneshot(request(axum::body::Body::from("a".repeat(100))))
        .await
        .expect("router responds");
    let problem = problem_json(response).await;
    assert_eq!(
        problem["code"], "WYRD_AUTH_400_BAD_TOKEN_FORMAT",
        "the body passes the edge and the auth layer judges the credential"
    );

    server.shutdown().await.expect("server shuts down");
}

/// The default-deny layer wraps the `/v1` fallback, so an unknown `/v1` path
/// with no token is rejected with 401 before `v1_not_found` runs — not 404.
/// This is the "no route-existence oracle" guarantee: an unauthenticated caller
/// cannot distinguish a real route from a missing one.
#[tokio::test]
async fn unknown_v1_path_without_token_returns_401_via_layer() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");

    let response = server
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/this/route/does/not/exist")
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    server.shutdown().await.expect("server shuts down");
}

/// Sweep one real route from each mounted group (storage, authz, admin). With
/// no token every one must be rejected by the layer with 401, proving auth is a
/// property of the whole `/v1` nest rather than of any single handler.
#[tokio::test]
async fn representative_v1_routes_without_token_all_return_401() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");

    let routes = [
        ("POST", "/v1/tenants/test-tenant-1/cards/upload/init"),
        ("POST", "/v1/tenants/test-tenant-1/cards/download/init"),
        ("POST", "/v1/authz/check"),
        (
            "POST",
            "/v1/tenants/test-tenant-1/principals/018f0000-0000-7000-8000-000000000001/revoke",
        ),
        ("GET", "/v1/tenants/test-tenant-1/admin/trusted-issuers"),
        ("GET", "/v1/tenants/test-tenant-1/admin/workload-bindings"),
        (
            "GET",
            "/v1/tenants/test-tenant-1/admin/gateway/provider-credentials",
        ),
        (
            "GET",
            "/v1/tenants/test-tenant-1/admin/gateway/provider-credentials/primary",
        ),
        (
            "GET",
            "/v1/tenants/test-tenant-1/admin/gateway/provider-deployments",
        ),
        (
            "GET",
            "/v1/tenants/test-tenant-1/admin/gateway/provider-deployments/primary",
        ),
        (
            "GET",
            "/v1/tenants/test-tenant-1/admin/gateway/fallback-policy",
        ),
        (
            "GET",
            "/v1/tenants/test-tenant-1/admin/gateway/governance-policy",
        ),
        (
            "GET",
            "/v1/tenants/test-tenant-1/admin/gateway/capture-policy",
        ),
    ];

    for (method, path) in routes {
        let response = server
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(axum::body::Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");

        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path} must be rejected with 401 by the default-deny layer"
        );
    }

    server.shutdown().await.expect("server shuts down");
}

/// A minted valid token on a real `/v1` route must pass the default-deny layer.
/// The handler may still fail downstream; the layer itself must not answer 401.
#[tokio::test]
async fn valid_token_is_not_rejected_by_default_deny_layer() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let user = server
        .bootstrap_user("default-deny", &["admin"])
        .await
        .expect("user bootstraps");

    let response = server
        .oneshot_authenticated(
            user.jwt()
                .expect("bootstrapped user carries a minted token"),
            Request::builder()
                .method("POST")
                .uri("/v1/tenants/test-tenant-1/cards/upload/init")
                .header("content-type", "application/json")
                .body(upload_init_body())
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);

    server.shutdown().await.expect("server shuts down");
}

/// A composed, API-serving target validates on the production profile only
/// while it carries a token verifier.
///
/// `AppState::production_validate` short-circuits for a target that serves no
/// public API, so the guard can only be observed against a state composed
/// through `wyrd_server_bifrost::compose_bifrost` — which is exactly what the
/// harness builds.
///
/// # Panics
///
/// Panics when the test server fails to start or shut down, when the composed
/// production state is refused, or when removing its token verifier is not
/// refused as missing.
#[tokio::test]
async fn production_profile_requires_a_token_verifier_on_a_serving_target() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let state = server.state();
    let production = wyrd_server_foundation::ServerSettings {
        deployment_profile: wyrd_server_foundation::DeploymentProfile::Production,
        ..state.settings
    };
    wyrd_server::state::validate_production_settings(&production, &state.bifrost, &state.auth)
        .expect("a composed serving target with a verifier is production-valid");

    let without_verifier = wyrd_server_auth::ServerAuth {
        token_verifier: None,
        ..wyrd_server_auth::ServerAuth::clone(&state.auth)
    };
    assert!(
        matches!(
            wyrd_server::state::validate_production_settings(
                &production,
                &state.bifrost,
                &without_verifier
            ),
            Err(wyrd_server_foundation::ProductionValidationError::MissingTokenVerifier)
        ),
        "a production target without a token verifier must be refused"
    );

    server.shutdown().await.expect("server shuts down");
}

/// The removed authorization-check route answers as any unknown route does.
///
/// # Panics
///
/// Panics when the test server fails to start or shut down, the user cannot be
/// bootstrapped, or an authenticated request to the route is answered with
/// anything other than `404`.
#[tokio::test]
async fn authz_check_route_is_not_served() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");

    let user = server
        .bootstrap_user("authz-route-absent", &["admin"])
        .await
        .expect("user bootstraps");

    let response = server
        .oneshot_authenticated(
            user.jwt()
                .expect("bootstrapped user carries a minted token"),
            Request::builder()
                .method("POST")
                .uri("/v1/authz/check")
                .header("content-type", "application/json")
                .body(axum::body::Body::from("{}"))
                .expect("request builds"),
        )
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    server.shutdown().await.expect("server shuts down");
}

/// A production-valid serving target performs standard RFC 8693 delegation
/// with no preview setting anywhere in its configuration.
///
/// The harness composes the same signing key, concrete verifier, and
/// `TenantTokenIssuer` a production boot does; the test proves that exact
/// state passes `production_validate` under the production profile, and then
/// exchanges a subject and actor token through the real `/auth/token` route.
/// Nothing gates the grant beyond its verifier, permissions, and audit.
///
/// # Panics
///
/// Panics when the production-profile state is refused, a fixture cannot be
/// bootstrapped, or the exchange does not issue a token.
#[tokio::test]
async fn production_valid_target_serves_token_exchange_without_preview() {
    let server = WyrdTestServer::builder()
        .start_in_process()
        .await
        .expect("test server starts");
    let state = server.state();
    wyrd_server::state::validate_production_settings(
        &wyrd_server_foundation::ServerSettings {
            deployment_profile: wyrd_server_foundation::DeploymentProfile::Production,
            ..state.settings
        },
        &state.bifrost,
        &state.auth,
    )
    .expect("real verifier, audit, and signing key are production-valid");

    let subject = server
        .bootstrap_service("production-subject", &["editor"])
        .await
        .expect("subject bootstraps");
    let actor = server
        .bootstrap_service("production-actor", &["editor"])
        .await
        .expect("actor bootstraps");
    let subject_jwt = server
        .exchange_api_key(subject.api_key().expect("subject carries a key"))
        .await
        .expect("subject key exchanges");
    let actor_jwt = server
        .exchange_rooted(&actor)
        .await
        .expect("actor key exchanges");

    server
        .delegate(
            &subject_jwt,
            &actor_jwt,
            wyrd_spec::auth::TokenAudience::Wyrd,
        )
        .await
        .expect("a production-valid target serves standard token exchange");

    server.shutdown().await.expect("server shuts down");
}

/// Plan payload whose parameters no strategy contract accepts.
///
/// The worker's pre-effect gate terminalizes a claim carrying it before any
/// table fence, catalog load, or object IO, which is exactly what the durable
/// non-success rows assert.
const MALFORMED_PLAN: &str = r#"{"version":1,"inputs":["a.parquet"],"parameters":{}}"#;

/// Plan payload matching the small-files strategy contract exactly.
///
/// `validate_payload` requires the parameter object to be exactly the
/// live-rewrite kind, so this is the payload a case must seed when it needs the
/// claim to reach the fenced execution path rather than the pre-effect refusal.
const LIVE_REWRITE_PLAN: &str =
    r#"{"version":1,"inputs":["a.parquet"],"parameters":{"kind":"live_rewrite"}}"#;

/// Diagnostic ceiling for one Forge role transition.
///
/// Every transition this matrix drives is caused by an explicit scheduler pass,
/// worker run, or durable seed, so the wait is a deadlock detector rather than a
/// schedule. It is deliberately far shorter than the production scheduler
/// interval: a wait that could absorb one natural wake would let a missing
/// trigger pass as a slow success.
const FORGE_READINESS_CEILING: std::time::Duration = std::time::Duration::from_secs(15);

/// Diagnostic ceiling for the readiness loop's first computed snapshot.
const SNAPSHOT_PUBLICATION_CEILING: std::time::Duration = std::time::Duration::from_secs(5);

/// Drives exactly one production Forge scheduler pass and returns when it ends.
///
/// The scheduler is passive between wakes, so every coordinator transition in
/// this matrix is caused here rather than waited for. Completion is read from
/// the production pass counter, which advances whether the pass planned,
/// stood by, overflowed, or rolled back, so the caller may assert the resulting
/// readiness bit immediately instead of polling it.
///
/// # Panics
///
/// Panics when the requested pass does not complete within
/// [`FORGE_READINESS_CEILING`], which means the scheduler loop is not running or
/// is wedged rather than merely unready.
async fn drive_scheduler_pass(server: &WyrdTestServer, label: &str) {
    drive_forge_pass(
        server,
        label,
        WyrdTestServer::request_forge_scheduler_pass_for_test,
    )
    .await;
}

/// Requests one leader maintenance pass and waits until the timer loop returns.
///
/// Maintenance runs manifest rewrite, expiry, and cleanup apart from the
/// heartbeat, so it publishes no readiness of its own; the caller drives a
/// heartbeat pass afterwards to observe the coordinator bit.
///
/// # Panics
///
/// Panics when the requested pass does not complete within
/// [`FORGE_READINESS_CEILING`].
async fn drive_maintenance_pass(server: &WyrdTestServer, label: &str) {
    drive_forge_pass(
        server,
        label,
        WyrdTestServer::request_forge_maintenance_pass_for_test,
    )
    .await;
}

/// Issues one test-trigger request and waits for the pass counter to advance.
///
/// Both the heartbeat and maintenance loops count a returned pass on the same
/// trigger, so one bounded wait serves either request.
///
/// # Panics
///
/// Panics when the requested pass does not complete within
/// [`FORGE_READINESS_CEILING`], which means the loop is not running or is
/// wedged rather than merely unready.
async fn drive_forge_pass(server: &WyrdTestServer, label: &str, request: fn(&WyrdTestServer)) {
    let before = server.completed_forge_scheduler_passes_for_test();
    request(server);
    tokio::time::timeout(
        FORGE_READINESS_CEILING,
        server.wait_for_forge_scheduler_passes_for_test(before + 1),
    )
    .await
    .unwrap_or_else(|_| {
        let ready = server.state().forge().expect("Forge role").coordinator_readiness().is_ready();
        let completed = server.completed_forge_scheduler_passes_for_test();
        server.state().shutdown_token.cancel();
        panic!("{label}: scheduler timed out; ready={ready}, completed passes={completed}, requested={}", before + 1)
    });
}

/// Waits for the maintenance pass the coordinator runs as soon as it starts.
///
/// The leader maintenance timer's first tick is immediate, so a test that
/// drives its own passes must observe the boot pass first; otherwise the next
/// pass it drives is the boot pass still in flight, and its assertions describe
/// a pass that ran before the test finished arranging the world.
///
/// # Panics
///
/// Panics when the boot pass does not complete within the readiness budget.
async fn await_boot_scheduler_pass(server: &WyrdTestServer, label: &str) {
    tokio::time::timeout(
        FORGE_READINESS_CEILING,
        server.wait_for_forge_scheduler_passes_for_test(1),
    )
    .await
    .unwrap_or_else(|_| {
        server.state().shutdown_token.cancel();
        panic!("{label}: the coordinator's boot planning pass never completed");
    });
}

/// Polls one Forge role bit until it reaches `expected`.
///
/// The composed in-process server does not run the background readiness loop,
/// so the contract is observed at the same shared bit `/readyz` reads.
///
/// # Panics
///
/// Panics when the bit never reaches `expected` within the budget.
async fn await_forge_role(
    server: &WyrdTestServer,
    expected: bool,
    select: fn(&wyrd_server_bifrost::Forge) -> bifrost_oracle::forge::ForgeRoleReadiness,
    label: &str,
) {
    let readiness = select(server.state().forge().expect("Forge role"));
    if tokio::time::timeout(FORGE_READINESS_CEILING, async {
        while readiness.is_ready() != expected {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .is_err()
    {
        let ready = readiness.is_ready();
        server.state().shutdown_token.cancel();
        panic!(
            "{label}: expected ready={expected}, last ready={ready}, completed passes={}",
            server.completed_forge_scheduler_passes_for_test()
        );
    }
}

/// Publishes one readiness snapshot for a composed server and returns it.
///
/// The production `readiness_loop` is driven for exactly as long as it takes to
/// store its first computed snapshot, so the assertion reads the same probe
/// output `/readyz` serialises rather than a hand-built fixture.
///
/// # Panics
///
/// Panics when no snapshot is published within the budget.
async fn published_snapshot(server: &WyrdTestServer) -> Arc<ReadinessSnapshot> {
    let stop = server.state().shutdown_token.child_token();
    let mut loop_handle = tokio::spawn(wyrd_server::components::health::readiness_loop(
        server.state().clone(),
        std::time::Duration::from_millis(50),
        std::time::Duration::from_secs(5),
        stop.clone(),
    ));
    let snapshot = tokio::time::timeout(SNAPSHOT_PUBLICATION_CEILING, async {
        loop {
            let snapshot = server.state().health.readiness.load_full();
            if snapshot.postgres.reason != ProbeReason::Warmup {
                break snapshot;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        stop.cancel();
        loop_handle.abort();
        panic!(
            "readiness publication timed out; postgres={:?}, completed passes={}",
            server.state().health.readiness.load().postgres,
            server.completed_forge_scheduler_passes_for_test()
        );
    });
    stop.cancel();
    if tokio::time::timeout(SNAPSHOT_PUBLICATION_CEILING, &mut loop_handle)
        .await
        .is_err()
    {
        loop_handle.abort();
        panic!(
            "readiness loop did not stop; postgres={:?}",
            snapshot.postgres
        );
    }
    snapshot
}

/// Every production target projection publishes exactly the Forge checks it runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forge_checks_follow_target_selection() {
    for (target, coordinator, worker) in [
        (wyrd_server_foundation::ServerTarget::Combined, true, true),
        (wyrd_server_foundation::ServerTarget::Direct, false, false),
        (wyrd_server_foundation::ServerTarget::Worker, false, false),
        (
            wyrd_server_foundation::ServerTarget::BifrostQuery,
            false,
            false,
        ),
        (
            wyrd_server_foundation::ServerTarget::BifrostIngest,
            false,
            false,
        ),
        (
            wyrd_server_foundation::ServerTarget::BifrostMaintenance,
            true,
            true,
        ),
    ] {
        let server = WyrdTestServer::builder()
            .with_bifrost_target_for_test(target)
            .start_in_process()
            .await
            .expect("targeted server starts");
        let snapshot = published_snapshot(&server).await;
        assert_eq!(
            snapshot.forge_coordinator.is_some(),
            coordinator,
            "{target:?} published the wrong Forge coordinator check"
        );
        assert_eq!(
            snapshot.forge_worker.is_some(),
            worker,
            "{target:?} published the wrong Forge worker check"
        );
        server.shutdown().await.expect("targeted server shuts down");
    }
}

/// Process shutdown closes both Forge role bits before it cancels their token.
///
/// Readiness answers whether this replica can be routed work right now. If the
/// token were cancelled first, both loops would keep advertising themselves for
/// as long as it took them to notice, and the gateway would keep sending
/// maintenance to a replica that is already tearing down. Closing is terminal,
/// so a loop that publishes on its way out cannot reopen routing either.
///
/// # Panics
///
/// Panics when either role fails to reach ready, when a bit survives
/// `begin_shutdown`, when the Forge token is not cancelled, or when joining a
/// loop republishes readiness.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forge_begin_shutdown_closes_readiness_before_cancellation() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let forge = server
        .state()
        .forge()
        .expect("the default target selects Forge");
    let coordinator_ready = forge.coordinator_readiness();
    let worker_ready = forge.worker_readiness();

    let stop = server.state().shutdown_token.child_token();
    let worker = wyrd_server::boot::spawn_forge_worker(server.state(), stop.clone())
        .expect("the worker composes");
    let worker_handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(worker));
    let scheduler = wyrd_server::boot::spawn_maintenance_scheduler(server.state(), stop.clone())
        .expect("the scheduler composes")
        .expect("the default target selects a coordinator");
    let scheduler_handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(scheduler));

    await_forge_role(
        &server,
        true,
        wyrd_server_bifrost::Forge::worker_readiness,
        "worker before shutdown",
    )
    .await;
    drive_scheduler_pass(&server, "coordinator pass before shutdown").await;
    assert!(
        coordinator_ready.is_ready() && worker_ready.is_ready(),
        "both selected roles are ready before shutdown begins"
    );

    // No await between the call and the assertions: the contract is that
    // routing is already closed the moment `begin_shutdown` returns, not that
    // it closes soon afterwards.
    server.state().bifrost.begin_shutdown();
    assert!(
        !coordinator_ready.is_ready(),
        "coordinator routing closes synchronously with shutdown"
    );
    assert!(
        !worker_ready.is_ready(),
        "worker routing closes synchronously with shutdown"
    );
    assert!(
        forge.shutdown_token().is_cancelled(),
        "the Forge token is cancelled only after routing is already closed"
    );

    stop.cancel();
    join_forge_loop(&server, worker_handle)
        .await
        .expect("worker loop ok");
    join_forge_loop(&server, scheduler_handle)
        .await
        .expect("pass loop ok");
    assert!(
        !coordinator_ready.is_ready() && !worker_ready.is_ready(),
        "a closed role never republishes readiness while its loop drains"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A selected worker publishes ready only after its recovery drain, and clears
/// the bit on shutdown while liveness keeps answering.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forge_worker_readiness_gates_on_recovery() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let readiness = server
        .state()
        .forge()
        .expect("the default target selects Forge")
        .worker_readiness();
    assert!(
        !readiness.is_ready(),
        "a worker that has not drained recoverable work is not ready"
    );

    let stop = server.state().shutdown_token.child_token();
    let worker = wyrd_server::boot::spawn_forge_worker(server.state(), stop.clone())
        .expect("the worker composes");
    let handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(worker));

    await_forge_role(
        &server,
        true,
        wyrd_server_bifrost::Forge::worker_readiness,
        "worker",
    )
    .await;

    stop.cancel();
    join_forge_loop(&server, handle)
        .await
        .expect("worker loop ok");
    assert!(
        !readiness.is_ready(),
        "a stopped worker does not advertise ready"
    );

    let liveness = server
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("liveness answers");
    assert_eq!(
        liveness.status(),
        StatusCode::OK,
        "a draining Forge worker is still live"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// The coordinator publishes ready only once a full fenced pass completes, and
/// its guard removes the bit when the supervised loop stops.
///
/// # Panics
///
/// Panics if the server or scheduler fails to start or stop, or if readiness
/// is reported before the first completed pass or after the loop stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forge_coordinator_readiness_follows_a_completed_pass() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let forge = server
        .state()
        .forge()
        .expect("the default target selects Forge")
        .coordinator_readiness();
    assert!(
        !forge.is_ready(),
        "a coordinator that has not run a pass is not ready"
    );

    let stop = server.state().shutdown_token.child_token();
    let scheduler = wyrd_server::boot::spawn_maintenance_scheduler(server.state(), stop.clone())
        .expect("the scheduler composes")
        .expect("the default target selects a coordinator");
    let handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(scheduler));

    // The boot maintenance pass counts on the same trigger, so settle it
    // first; the driven pass is then the first heartbeat pass.
    await_boot_scheduler_pass(&server, "boot maintenance pass").await;
    drive_scheduler_pass(&server, "first coordinator pass").await;
    assert!(
        forge.is_ready(),
        "a coordinator that completed one fenced pass is ready"
    );

    stop.cancel();
    join_forge_loop(&server, handle)
        .await
        .expect("pass loop ok");
    assert!(
        !forge.is_ready(),
        "a stopped coordinator does not advertise ready"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A standby pass leaves the coordinator ready, and so does the complete fenced
/// pass that reclaims the fence once the peer's lease lapses.
///
/// Planning is a singleton fenced by a lease, so a second replica that finds a
/// live peer holding it is a healthy standby, not a failed one: it reached the
/// coordination store, its workers keep executing the durable queue, and it
/// takes over when the lease lapses. Scaling out with more `all` replicas
/// depends on every one of them reporting ready.
///
/// # Panics
///
/// Panics when a standby or completed pass publishes the wrong bit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_standby_pass_is_ready() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let readiness = server
        .state()
        .forge()
        .expect("the default target selects Forge")
        .coordinator_readiness();
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");

    // A live peer holds the fence, so every pass this replica runs is standby.
    sqlx::query(
        "UPDATE vala.forge_scheduler_state SET owner=$1,fencing_token=fencing_token+1,\
         expires_at=statement_timestamp()+interval '10 minutes',\
         updated_at=statement_timestamp() WHERE singleton",
    )
    .bind(uuid::Uuid::now_v7())
    .execute(&pool)
    .await
    .expect("a peer takes the scheduler fence");

    let stop = server.state().shutdown_token.child_token();
    let scheduler = wyrd_server::boot::spawn_maintenance_scheduler(server.state(), stop.clone())
        .expect("the scheduler composes")
        .expect("the default target selects a coordinator");
    let handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(scheduler));
    // Observe the immediate boot pass first, so each driven pass below is the
    // one it requested rather than a pass already in flight.
    await_boot_scheduler_pass(&server, "standby boot pass").await;

    drive_scheduler_pass(&server, "standby pass").await;
    assert!(
        readiness.is_ready(),
        "a standby replica behind a live peer's fence is a ready coordinator"
    );

    // Releasing the fence lets the very next pass complete under this replica.
    sqlx::query(
        "UPDATE vala.forge_scheduler_state SET expires_at=statement_timestamp()-interval '1 second' \
         WHERE singleton",
    )
    .execute(&pool)
    .await
    .expect("expire the peer fence");
    drive_scheduler_pass(&server, "pass after the fence is released").await;
    assert!(
        readiness.is_ready(),
        "the first pass to reclaim the fence completed and is ready"
    );

    stop.cancel();
    join_forge_loop(&server, handle)
        .await
        .expect("pass loop ok");
    server.shutdown().await.expect("test server shuts down");
}

/// Composes one server whose Forge worker observes an injectable production
/// observer, so a startup or recovery boundary can be failed exactly once.
///
/// # Panics
///
/// Panics when the server cannot start.
async fn server_with_forge_observer() -> (
    WyrdTestServer,
    bifrost_oracle::forge::ForgeWorkerCompletionObserver,
) {
    let observer = bifrost_oracle::forge::ForgeWorkerCompletionObserver::new();
    let server = WyrdTestServer::builder()
        .with_forge_completion_observer_for_test(observer.clone())
        .start_in_process()
        .await
        .expect("test server starts");
    (server, observer)
}

/// Runs one production Forge worker to completion and reports its result.
///
/// # Panics
///
/// Panics when the worker cannot be composed or its task panics.
async fn run_forge_worker_once(
    server: &WyrdTestServer,
) -> Result<(), bifrost_oracle::forge::ForgeError> {
    let stop = server.state().shutdown_token.child_token();
    let worker = wyrd_server::boot::spawn_forge_worker(server.state(), stop.clone())
        .expect("the worker composes");
    let mut handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(worker));
    let outcome = tokio::time::timeout(FORGE_READINESS_CEILING, &mut handle).await;
    if outcome.is_err() {
        stop.cancel();
        handle.abort();
        panic!(
            "worker did not return; ready={}",
            server
                .state()
                .forge()
                .expect("Forge role")
                .worker_readiness()
                .is_ready()
        );
    }
    let outcome = outcome.expect("bounded worker").expect("worker joins");
    stop.cancel();
    outcome
}

/// A worker whose durable registration fails returns that error and never
/// publishes ready; the one-shot is consumed, so a respawn recovers.
///
/// # Panics
///
/// Panics when the failed worker publishes ready or the respawned one does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_registration_failure_never_publishes_ready() {
    let (server, observer) = Box::pin(server_with_forge_observer()).await;
    let readiness = server
        .state()
        .forge()
        .expect("the default target selects Forge")
        .worker_readiness();
    observer.fail_next_registration();
    let error = run_forge_worker_once(&server)
        .await
        .expect_err("the injected registration failure is returned");
    assert!(
        format!("{error}").contains("injected Forge worker registration failure"),
        "the worker returned an unrelated error: {error}"
    );
    assert!(
        !readiness.is_ready(),
        "a worker that never registered advertised ready"
    );
    await_forge_role_while_running(&server, "worker after registration recovers").await;
    server.shutdown().await.expect("test server shuts down");
}

/// A worker whose recovery predicate fails returns that error before the
/// deterministic next-claim barrier and never publishes ready.
///
/// # Panics
///
/// Panics when the failed worker publishes ready or the respawned one does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_recovery_failure_never_publishes_ready() {
    let (server, observer) = Box::pin(server_with_forge_observer()).await;
    let readiness = server
        .state()
        .forge()
        .expect("the default target selects Forge")
        .worker_readiness();
    observer.fail_next_recovery_predicate();
    run_forge_worker_once(&server)
        .await
        .expect_err("the injected recovery failure is returned");
    assert!(
        !readiness.is_ready(),
        "a worker that has not drained recoverable work advertised ready"
    );
    await_forge_role_while_running(&server, "worker after recovery drains").await;
    server.shutdown().await.expect("test server shuts down");
}

/// Spawns one production worker and waits for it to publish ready, then stops it.
///
/// # Panics
///
/// Panics when readiness is never published or the worker loop returns an error.
async fn await_forge_role_while_running(server: &WyrdTestServer, label: &str) {
    let stop = server.state().shutdown_token.child_token();
    let worker = wyrd_server::boot::spawn_forge_worker(server.state(), stop.clone())
        .expect("the worker composes");
    let handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(worker));
    await_forge_role(
        server,
        true,
        wyrd_server_bifrost::Forge::worker_readiness,
        label,
    )
    .await;
    stop.cancel();
    join_forge_loop(server, handle)
        .await
        .expect("worker loop ok");
}

/// Registers one real Bifrost table through the retained production catalog.
///
/// Forge loads a table's snapshot before it reaches any durable write, so a
/// fault this matrix injects has to be raised against a table that really
/// exists rather than a name the catalog does not hold.
///
/// # Panics
///
/// Panics when the catalog refuses the registration.
async fn register_forge_table(server: &WyrdTestServer, table: &str) {
    server
        .create_bifrost_table_for_test(bifrost_oracle::catalog::CreateTableRequest {
            table: bifrost_oracle::catalog::TableRef::new(
                bifrost_oracle::namespaces::BifrostNamespace::Bifrost,
                table,
            ),
            user_fields: vec![arrow::datatypes::Field::new(
                "value",
                arrow::datatypes::DataType::Int64,
                false,
            )],
            tenant: server.data_tenant_id(),
            attribution: wyrd_spec::auth::Attribution::unresolved(),
            physical_layout: None,
        })
        .await
        .expect("the production catalog registers the table");
}

/// Spawns the production maintenance scheduler for one composed server.
///
/// # Panics
///
/// Panics when the scheduler cannot be composed for this target.
fn spawn_coordinator(
    server: &WyrdTestServer,
    stop: &tokio_util::sync::CancellationToken,
) -> tokio_util::task::AbortOnDropHandle<Result<(), bifrost_oracle::forge::ForgeError>> {
    let scheduler = wyrd_server::boot::spawn_maintenance_scheduler(server.state(), stop.clone())
        .expect("the scheduler composes")
        .expect("the default target selects a coordinator");
    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(scheduler))
}

/// Joins a spawned Forge loop within the same readiness diagnostic budget.
///
/// Timeout cancels the server's child work and aborts the retained loop before
/// panicking, so no scheduler or worker is detached from a failed assertion.
///
/// # Errors
/// Returns the production loop's original Forge failure.
/// # Panics
/// Panics on a task panic or timeout with the last role readiness and pass count.
async fn join_forge_loop(
    server: &WyrdTestServer,
    mut handle: tokio_util::task::AbortOnDropHandle<Result<(), bifrost_oracle::forge::ForgeError>>,
) -> Result<(), bifrost_oracle::forge::ForgeError> {
    let outcome = tokio::time::timeout(FORGE_READINESS_CEILING, &mut handle).await;
    if outcome.is_err() {
        server.state().shutdown_token.cancel();
        handle.abort();
        let forge = server.state().forge().expect("Forge role");
        panic!(
            "Forge join timed out; worker ready={}, coordinator ready={}, completed passes={}",
            forge.worker_readiness().is_ready(),
            forge.coordinator_readiness().is_ready(),
            server.completed_forge_scheduler_passes_for_test()
        );
    }
    outcome
        .expect("bounded Forge join")
        .expect("Forge task joins")
}

/// Publication evidence naming a snapshot the table never retained.
///
/// Reconciliation validates prepared evidence against the live table before it
/// resumes any effect, so an unretained snapshot id is the smallest fixture
/// that reaches that refusal with otherwise well-formed evidence.
const UNRETAINED_EVIDENCE: &str = r#"{"version":1,"committed_snapshot_id":999999,"committed_metadata_location":"metadata/v9.json","committed_metadata_digest":"digest","cleanup_candidates":[],"deleted_candidate_count":0}"#;

/// Moves one seeded task into a lapsed Prepared attempt awaiting reconciliation.
///
/// A Prepared row with an expired claim is exactly the residue a crashed owner
/// leaves behind, and it is what `claim_prepared_for_reconciliation` takes over.
/// `evidence` is the durable publication evidence the successor must validate.
///
/// # Panics
///
/// Panics when the update does not reach the seeded row.
async fn prepare_lapsed_attempt(pool: &sqlx::PgPool, task_id: uuid::Uuid, evidence: &str) {
    sqlx::query(
        "UPDATE vala.forge_tasks SET state='prepared',attempt_id=gen_random_uuid(),\
         claimed_by=gen_random_uuid(),claim_expires_at=statement_timestamp()-interval '1 hour',\
         watermark_snapshot_id=4242,watermark_timestamp_ms=0,\
         evidence=$2::jsonb,updated_at=statement_timestamp() WHERE task_id=$1",
    )
    .bind(task_id)
    .bind(evidence)
    .execute(pool)
    .await
    .expect("the seeded task becomes a lapsed Prepared attempt");
}

/// Boots a worker over one lapsed Prepared attempt whose evidence cannot validate.
///
/// Returns the worker's error and its readiness handle so each caller asserts
/// the precedence it owns.
///
/// # Panics
///
/// Panics when the worker does not return within the readiness ceiling, or
/// exits clean over unreconciled durable evidence.
async fn run_worker_over_invalid_prepared_evidence(
    server: &WyrdTestServer,
    observer: &bifrost_oracle::forge::ForgeWorkerCompletionObserver,
    table: &str,
) -> (String, uuid::Uuid, sqlx::PgPool) {
    register_forge_table(server, table).await;
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");
    let task_id = seed_ready_forge_task(
        &pool,
        uuid::Uuid::from(server.data_tenant_id()),
        table,
        "small_files",
        LIVE_REWRITE_PLAN,
    )
    .await;
    prepare_lapsed_attempt(&pool, task_id, UNRETAINED_EVIDENCE).await;
    let stop = server.state().shutdown_token.child_token();
    let worker = wyrd_server::boot::spawn_forge_worker(server.state(), stop.clone())
        .expect("the worker composes");
    let error = tokio::time::timeout(FORGE_READINESS_CEILING, worker)
        .await
        .unwrap_or_else(|_| {
            stop.cancel();
            panic!(
                "prepared recovery did not return; task={task_id}, ready={}, attempts={}",
                server
                    .state()
                    .forge()
                    .expect("Forge role")
                    .worker_readiness()
                    .is_ready(),
                observer.attempts()
            );
        })
        .expect_err("a worker does not exit clean over unreconciled prepared evidence");
    stop.cancel();
    (format!("{error}"), task_id, pool)
}

/// Recovery refuses a Prepared attempt whose evidence no longer validates, and
/// never advertises readiness over it.
///
/// # Panics
///
/// Panics when the refusal is not the validation refusal, readiness is
/// published, or the attempt is settled instead of retained.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_evidence_validation_failure_never_publishes_ready() {
    let (server, observer) = Box::pin(server_with_forge_observer()).await;
    let readiness = server
        .state()
        .forge()
        .expect("the default target selects Forge")
        .worker_readiness();
    let (error, task_id, pool) =
        run_worker_over_invalid_prepared_evidence(&server, &observer, "prepared_validation").await;
    assert!(
        error.contains("Prepared evidence snapshot is no longer retained"),
        "recovery returned an unrelated error: {error}"
    );
    assert!(
        !readiness.is_ready(),
        "a worker advertised ready over unreconciled prepared evidence"
    );
    let state: String = sqlx::query_scalar("SELECT state FROM vala.forge_tasks WHERE task_id=$1")
        .bind(task_id)
        .fetch_one(&pool)
        .await
        .expect("the retained attempt is readable");
    assert_eq!(
        state, "prepared",
        "invalid evidence was settled instead of retained for a later owner"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A worker whose cancelled-claim release fails reports that failure, clears
/// readiness, and retains the claim for durable recovery.
///
/// A clean shutdown drains a just-claimed task back to a claimable state so the
/// pod's active claims reach zero. When that drain fails the claim is still held
/// in durable state by an owner that is no longer running it, so the worker must
/// not report that it drained: it returns the error, clears readiness, and
/// leaves the row for lease-expiry recovery rather than releasing it optimistically.
///
/// # Panics
///
/// Panics when the release failure is swallowed, readiness survives it, or the
/// claim is released despite the failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancellation_release_failure_closes_readiness() {
    let (server, observer) = Box::pin(server_with_forge_observer()).await;
    let readiness = server
        .state()
        .forge()
        .expect("the default target selects Forge")
        .worker_readiness();
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");
    let task_id = seed_ready_forge_task(
        &pool,
        uuid::Uuid::from(server.data_tenant_id()),
        "cancelled_release",
        "small_files",
        LIVE_REWRITE_PLAN,
    )
    .await;
    // The barrier holds the worker after its durable claim, so cancellation
    // lands in the pre-execution window this release owns rather than racing it.
    observer.hold_after_claims_for_test(1);
    observer.fail_next_cancelled_claim_release();

    let stop = server.state().shutdown_token.child_token();
    let worker = wyrd_server::boot::spawn_forge_worker(server.state(), stop.clone())
        .expect("the worker composes");
    let handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(worker));
    if tokio::time::timeout(FORGE_READINESS_CEILING, observer.wait_for_claims_for_test())
        .await
        .is_err()
    {
        stop.cancel();
        handle.abort();
        panic!(
            "claim barrier timed out; ready={}, attempts={}",
            readiness.is_ready(),
            observer.attempts()
        );
    }
    stop.cancel();
    observer.release_claims_for_test();

    let error = tokio::time::timeout(FORGE_READINESS_CEILING, handle)
        .await
        .unwrap_or_else(|_| {
            stop.cancel();
            panic!(
                "cancelled-claim release did not return; ready={}, attempts={}",
                readiness.is_ready(),
                observer.attempts()
            );
        })
        .expect("worker joins")
        .expect_err("a worker that cannot drain its own claim does not exit clean");
    assert!(
        format!("{error}").contains("injected Forge cancelled claim release failure"),
        "the worker returned an unrelated error: {error}"
    );
    assert!(
        !readiness.is_ready(),
        "a worker still holding an undrained claim advertised ready"
    );
    let state: String = sqlx::query_scalar("SELECT state FROM vala.forge_tasks WHERE task_id=$1")
        .bind(task_id)
        .fetch_one(&pool)
        .await
        .expect("the retained claim row is readable");
    assert_eq!(
        state, "claimed",
        "the claim was released despite its release failing"
    );
    assert_eq!(
        observer.completed(),
        0,
        "a drained claim was reported as a completion"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// Seeds one claimable Forge task row directly.
///
/// The durable non-success outcome under test is reachable only from a row the
/// planner would not produce today — a row whose plan parameters do not match
/// its strategy — so the row is written directly rather than through an enqueue
/// that would reject it. `parameters` is the exact plan parameter object: the
/// worker's pre-effect gate
/// refuses a claim whose parameters do not match its strategy contract before it
/// acquires any table fence, so a case that needs the fenced path must supply the
/// contract-valid object rather than an empty one.
///
/// # Panics
///
/// Panics when the insert fails.
async fn seed_ready_forge_task(
    pool: &sqlx::PgPool,
    tenant: uuid::Uuid,
    table_name: &str,
    strategy: &str,
    parameters: &str,
) -> uuid::Uuid {
    let task_id = uuid::Uuid::now_v7();
    let statement = "INSERT INTO vala.forge_tasks (task_id,data_tenant_id,catalog_name,\
         namespace_name,table_name,strategy,base_snapshot_id,plan,plan_hash,estimated_files,\
         estimated_bytes,state,ready_at,next_eligible_at,updated_at) \
         VALUES ($1,$2,'wyrd-redux','bifrost.bifrost',$3,$4,4242,$5::jsonb,\
         decode(repeat('33',32),'hex'),1,100,'ready',statement_timestamp()-interval '1 hour',\
         statement_timestamp()-interval '1 hour',statement_timestamp())";
    sqlx::query(statement)
        .bind(task_id)
        .bind(tenant)
        .bind(table_name)
        .bind(strategy)
        .bind(parameters)
        .execute(pool)
        .await
        .expect("seed a claimable Forge task");
    task_id
}

/// Waits until the seeded task leaves its claimable states and reports the
/// durable state it settled in.
///
/// # Panics
///
/// Panics when the row never settles inside the bounded wait.
async fn await_settled_task_state(
    server: &WyrdTestServer,
    pool: &sqlx::PgPool,
    task_id: uuid::Uuid,
) -> String {
    let mut state = String::from("unobserved");
    let settled = tokio::time::timeout(FORGE_READINESS_CEILING, async {
        loop {
            state = sqlx::query_scalar("SELECT state FROM vala.forge_tasks WHERE task_id=$1")
                .bind(task_id)
                .fetch_one(pool)
                .await
                .expect("the seeded task row is readable");
            if !matches!(
                state.as_str(),
                "ready" | "retryable" | "claimed" | "running"
            ) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    if settled.is_err() {
        server.state().shutdown_token.cancel();
        panic!(
            "task {task_id} did not settle; last state={state}, ready={}",
            server
                .state()
                .forge()
                .expect("Forge role")
                .worker_readiness()
                .is_ready()
        );
    }
    state
}

/// A claim that settles durably without producing an effect keeps the worker
/// ready and reports no completion.
///
/// A row whose payload does not match its strategy is a healthy worker outcome:
/// the worker terminalized durable state and produced nothing. Readiness answers
/// whether this replica can take the next claim, so that outcome may not clear it.
///
/// # Panics
///
/// Panics when the row is reported as a completion or clears readiness.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn durably_settled_claims_keep_readiness() {
    // Expired cleanup's exact work is its parameters, so a copied input set is
    // exactly what its payload contract forbids.
    for (table_name, strategy, expected) in [("malformed_payload", "expired_cleanup", "failed")] {
        let (server, observer) = Box::pin(server_with_forge_observer()).await;
        let readiness = server
            .state()
            .forge()
            .expect("the default target selects Forge")
            .worker_readiness();
        let pool = server
            .pg_fixture()
            .superuser_pool()
            .expect("superuser pool");
        let task_id = seed_ready_forge_task(
            &pool,
            uuid::Uuid::from(server.data_tenant_id()),
            table_name,
            strategy,
            MALFORMED_PLAN,
        )
        .await;

        let stop = server.state().shutdown_token.child_token();
        let worker = wyrd_server::boot::spawn_forge_worker(server.state(), stop.clone())
            .expect("the worker composes");
        let handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(worker));
        await_forge_role(
            &server,
            true,
            wyrd_server_bifrost::Forge::worker_readiness,
            table_name,
        )
        .await;

        let settled = await_settled_task_state(&server, &pool, task_id).await;
        assert_eq!(
            settled, expected,
            "{table_name} settled in an unexpected durable state"
        );
        assert_eq!(
            observer.completed(),
            0,
            "{table_name} produced no effect but was reported as a completion"
        );
        assert!(
            readiness.is_ready(),
            "{table_name} is a healthy outcome and must not clear worker readiness"
        );

        stop.cancel();
        join_forge_loop(&server, handle)
            .await
            .expect("worker loop ok");
        server.shutdown().await.expect("test server shuts down");
    }
}

/// Resolves the physical Iceberg identity the production planner uses.
///
/// # Panics
///
/// Panics when the tenant/table pair cannot be bound.
fn forge_table_ident(server: &WyrdTestServer, table: &str) -> iceberg::TableIdent {
    bifrost_oracle::catalog::TenantTableBinding::resolve((
        server.data_tenant_id(),
        bifrost_oracle::catalog::TableRef::new(
            bifrost_oracle::namespaces::BifrostNamespace::Bifrost,
            table,
        ),
    ))
    .expect("the seeded table binds")
    .table_ident()
}

/// A maintenance pass whose object store cannot serve one table's manifest
/// list completes and keeps coordinator readiness.
///
/// The leader's maintenance timer isolates per-table failures: an unreadable
/// table is logged and skipped while the pass continues, exactly as the
/// RisingWave Iceberg GC loop treats one table's error. Coordinator readiness
/// answers whether this replica holds or can contest leadership and read
/// promotion debt, so one table's missing object must not drain the replica.
///
/// # Panics
///
/// Panics when the faulted pass does not complete or clears readiness, or when
/// the pass after restoring the exact bytes is not ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_object_store_failure_keeps_readiness() {
    let server = WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("test server starts");
    let readiness = server
        .state()
        .forge()
        .expect("the default target selects Forge")
        .coordinator_readiness();
    // The coordinator's first tick is immediate, so the boot pass must be
    // observed before this test arranges anything. Otherwise the pass this
    // test drives below can be that boot pass still in flight — one that ran
    // before the table held any rows — and the promotion loop would count it.
    await_boot_scheduler_pass(&server, "boot pass before object-store fault").await;
    let table = "coordinator_object_store";

    register_forge_table(&server, table).await;
    server
        .seed_bifrost_rows(&format!("bifrost.bifrost.{table}"), &[1, 2, 3])
        .await
        .expect("the table publishes a real snapshot");
    // The rows are hot until Scribe promotion publishes them, and the manifest
    // list this case removes only exists once a snapshot does.
    server
        .flush_bifrost()
        .await
        .expect("the seeded rows publish as hot files");
    // The coordinator promotes inline, so a driven pass returns only after the
    // promoting attempt settled: a visible snapshot already proves ownership
    // finished.
    let catalog = server.bifrost_catalog();
    let ident = forge_table_ident(&server, table);
    let mut completed = server.completed_forge_scheduler_passes_for_test();
    let location = tokio::time::timeout(FORGE_READINESS_CEILING, async {
        loop {
            drive_scheduler_pass(&server, "promotion pass").await;
            completed = server.completed_forge_scheduler_passes_for_test();
            let loaded = iceberg::Catalog::load_table(catalog.iceberg_catalog().as_ref(), &ident)
                .await
                .expect("the registered table loads");
            if let Some(snapshot) = loaded.metadata().current_snapshot() {
                break snapshot.manifest_list().to_owned();
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        server.state().shutdown_token.cancel();
        panic!(
            "promotion timed out without a snapshot; ready={}, completed passes={completed}",
            readiness.is_ready()
        );
    });
    drive_scheduler_pass(&server, "healthy pass after promotion ownership completes").await;
    assert!(readiness.is_ready(), "the healthy pass did not complete");

    // Retain the exact manifest-list bytes, then remove that exact object. The
    // table is otherwise untouched, so restoring the bytes restores the table.
    let file_io = catalog.file_io();
    let retained = file_io
        .new_input(&location)
        .expect("the manifest list is addressable")
        .read()
        .await
        .expect("the manifest list reads before removal");
    file_io
        .delete(&location)
        .await
        .expect("the manifest list is removable");

    drive_maintenance_pass(&server, "object-store faulted maintenance pass").await;
    drive_scheduler_pass(&server, "heartbeat after the faulted maintenance").await;
    assert!(
        readiness.is_ready(),
        "one table's unreadable manifest list drained the coordinator"
    );

    file_io
        .new_output(&location)
        .expect("the manifest list location is writable")
        .write(retained)
        .await
        .expect("the exact manifest list bytes are restored");
    drive_scheduler_pass(&server, "restoration pass").await;
    assert!(
        readiness.is_ready(),
        "the pass after restoring the manifest list was not ready"
    );

    server.state().shutdown_token.cancel();
    server.shutdown().await.expect("test server shuts down");
}

/// A transient execution failure settles the task retryable and keeps the
/// worker ready.
///
/// A contract-valid rewrite whose table the catalog cannot load is an
/// environment failure, not a defect in the task or in this replica. The
/// durable row must return to `retryable` for a later attempt, the worker must
/// report no completion, and readiness must survive: a replica that unreadied
/// itself over another table's absence would drain the whole pod for one bad
/// row.
///
/// # Panics
///
/// Panics when the task terminalizes instead of retrying, is reported as a
/// completion, or clears readiness.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transient_execution_failure_retries_and_keeps_readiness() {
    let (server, observer) = Box::pin(server_with_forge_observer()).await;
    let readiness = server
        .state()
        .forge()
        .expect("the default target selects Forge")
        .worker_readiness();
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");
    let task_id = seed_ready_forge_task(
        &pool,
        uuid::Uuid::from(server.data_tenant_id()),
        "absent_table",
        "small_files",
        LIVE_REWRITE_PLAN,
    )
    .await;

    let stop = server.state().shutdown_token.child_token();
    let worker = wyrd_server::boot::spawn_forge_worker(server.state(), stop.clone())
        .expect("the worker composes");
    let handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(worker));
    await_forge_role(
        &server,
        true,
        wyrd_server_bifrost::Forge::worker_readiness,
        "worker",
    )
    .await;

    // Poll for the retryable transition rather than a terminal state: this row
    // deliberately never terminalizes, so a settle-wait would time out on it.
    let mut observed = String::from("unobserved");
    let retried = tokio::time::timeout(FORGE_READINESS_CEILING, async {
        loop {
            observed = sqlx::query_scalar("SELECT state FROM vala.forge_tasks WHERE task_id=$1")
                .bind(task_id)
                .fetch_one(&pool)
                .await
                .expect("the seeded task row is readable");
            if observed == "retryable" {
                break;
            }
            assert!(
                !matches!(observed.as_str(), "succeeded" | "failed" | "cancelled"),
                "a transient catalog failure terminalized as {observed}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    if retried.is_err() {
        stop.cancel();
        handle.abort();
        panic!(
            "retry transition timed out; task={task_id}, state={observed}, ready={}",
            readiness.is_ready()
        );
    }
    assert_eq!(
        observer.completed(),
        0,
        "a failed attempt was reported as a completion"
    );
    assert!(
        readiness.is_ready(),
        "a replica unreadied itself over another table's absence"
    );

    stop.cancel();
    join_forge_loop(&server, handle)
        .await
        .expect("worker loop ok");
    server.shutdown().await.expect("test server shuts down");
}

/// A live claim owned by another worker is not this worker's recovery residue
/// and does not delay its readiness.
///
/// Recovery drains what this owner must resolve. A peer's unexpired claim is
/// owned by that peer's own recovery, so treating it as residue would stall
/// every replica behind the slowest one.
///
/// # Panics
///
/// Panics when the foreign claim blocks readiness or is disturbed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_foreign_claim_does_not_block_readiness() {
    let (server, _observer) = Box::pin(server_with_forge_observer()).await;
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");
    let task_id = seed_ready_forge_task(
        &pool,
        uuid::Uuid::from(server.data_tenant_id()),
        "foreign_claim",
        "small_files",
        MALFORMED_PLAN,
    )
    .await;
    let peer = uuid::Uuid::now_v7();
    sqlx::query(
        "UPDATE vala.forge_tasks SET state='claimed',claimed_by=$2,attempt_id=$3,\
         claim_expires_at=statement_timestamp()+interval '10 minutes' WHERE task_id=$1",
    )
    .bind(task_id)
    .bind(peer)
    .bind(uuid::Uuid::now_v7())
    .execute(&pool)
    .await
    .expect("a live peer holds the claim");

    await_forge_role_while_running(&server, "worker beside a live foreign claim").await;

    let (state, owner): (String, Option<uuid::Uuid>) =
        sqlx::query_as("SELECT state,claimed_by FROM vala.forge_tasks WHERE task_id=$1")
            .bind(task_id)
            .fetch_one(&pool)
            .await
            .expect("the foreign claim is readable");
    assert_eq!(state, "claimed", "the foreign claim was disturbed");
    assert_eq!(owner, Some(peer), "the foreign claim changed owner");
    server.shutdown().await.expect("test server shuts down");
}

/// A worker whose failed attempt cannot settle durably returns that settlement
/// error, clears readiness, and recovers on respawn.
///
/// The claim is still held by an owner that can no longer prove what it did.
/// Readiness must clear before anything is routed to that owner, and the
/// stopping worker must take no further work of its own — newly eligible
/// demand has to wait for a successor.
///
/// # Panics
///
/// Panics when the settlement failure is swallowed, readiness survives it, the
/// stopping worker claims newly eligible work, or the respawned worker does not
/// recover.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settlement_failure_clears_readiness() {
    let metrics = metrics_exporter_prometheus::PrometheusBuilder::new()
        .install_recorder()
        .expect("process-local Prometheus recorder");
    let observer = bifrost_oracle::forge::ForgeWorkerCompletionObserver::new();
    let server = WyrdTestServer::builder()
        .with_forge_completion_observer_for_test(observer.clone())
        .start_in_process()
        .await
        .expect("the test server starts");
    let readiness = server
        .state()
        .forge()
        .expect("the default target selects Forge")
        .worker_readiness();
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");

    let stop = server.state().shutdown_token.child_token();
    let worker = wyrd_server::boot::spawn_forge_worker(server.state(), stop.clone())
        .expect("the worker composes");
    let mut handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(worker));
    // The fault is a one-shot, so it is armed only after the recovery drain has
    // published ready.
    await_forge_role(
        &server,
        true,
        wyrd_server_bifrost::Forge::worker_readiness,
        "worker before its settlement fault is armed",
    )
    .await;
    observer.hold_before_fatal_observation_for_test();
    observer.fail_next_failure_settlement();

    // A well-formed payload on a table this catalog does not carry fails its
    // attempt, so its settlement is the one this fault meets.
    let task_id = seed_ready_forge_task(
        &pool,
        uuid::Uuid::from(server.data_tenant_id()),
        "settlement_only",
        "small_files",
        LIVE_REWRITE_PLAN,
    )
    .await;

    if tokio::time::timeout(
        FORGE_READINESS_CEILING,
        observer.wait_for_fatal_observation_for_test(),
    )
    .await
    .is_err()
    {
        stop.cancel();
        handle.abort();
        panic!(
            "settlement attempt did not reach its barrier: ready={}, attempts={}",
            readiness.is_ready(),
            observer.attempts()
        );
    }
    assert!(
        !observer.failure_settlement_failure_armed(),
        "the first task consumed the settlement fault"
    );
    assert!(
        !readiness.is_ready(),
        "a known fatal settlement must close readiness before telemetry"
    );

    // Demand that becomes eligible while the worker is stopping belongs to a
    // successor, not to the owner that is on its way out.
    let successor_work = seed_ready_forge_task(
        &pool,
        uuid::Uuid::from(server.data_tenant_id()),
        "settlement_successor_work",
        "small_files",
        LIVE_REWRITE_PLAN,
    )
    .await;
    let before: (String, i32, Option<uuid::Uuid>) = sqlx::query_as(
        "SELECT state,attempt_count,attempt_id FROM vala.forge_tasks WHERE task_id=$1",
    )
    .bind(successor_work)
    .fetch_one(&pool)
    .await
    .expect("newly eligible row");
    assert_eq!(before.0, "ready");
    assert_eq!(before.1, 0, "the new task has not executed an attempt");
    assert!(before.2.is_none());

    observer.release_fatal_observation_for_test();
    let joined = tokio::time::timeout(FORGE_READINESS_CEILING, &mut handle).await;
    stop.cancel();
    let error = if let Ok(outcome) = joined {
        outcome
            .expect("worker joins")
            .expect_err("the injected settlement failure is returned")
    } else {
        handle.abort();
        panic!(
            "faulted worker did not return; new demand={before:?}, ready={}, attempts={}",
            readiness.is_ready(),
            observer.attempts()
        )
    };
    assert!(
        format!("{error}").contains("injected Forge failure settlement failure"),
        "the worker returned an unrelated error: {error}"
    );
    assert!(
        !readiness.is_ready(),
        "a worker holding an unsettled claim advertised ready"
    );
    let rendered = metrics.render();
    assert!(
        !rendered.lines().any(|line| {
            line.starts_with("bifrost_forge_task_attempts_total")
                && line.contains("task_type=\"small_files\"")
        }),
        "an attempt whose settlement never committed has no durable result to observe"
    );
    let active = rendered
        .lines()
        .find(|line| {
            line.starts_with("bifrost_forge_active_tasks{")
                && line.contains("task_type=\"small_files\"")
        })
        .expect("active ownership series");
    assert_eq!(
        active.rsplit_once(' ').expect("active sample").1,
        "0",
        "{active}"
    );
    let state: String = sqlx::query_scalar("SELECT state FROM vala.forge_tasks WHERE task_id=$1")
        .bind(task_id)
        .fetch_one(&pool)
        .await
        .expect("the unsettled task row is readable");
    assert!(
        matches!(state.as_str(), "claimed" | "running"),
        "the unsettled claim is retained for expiry recovery, not released: {state}"
    );
    let after: (String, i32, Option<uuid::Uuid>) = sqlx::query_as(
        "SELECT state,attempt_count,attempt_id FROM vala.forge_tasks WHERE task_id=$1",
    )
    .bind(successor_work)
    .fetch_one(&pool)
    .await
    .expect("newly eligible row after the worker joins");
    assert_eq!(
        after, before,
        "the stopping worker must not execute or claim newly eligible work"
    );
    let successor_claims = observer.lifecycle_events().iter().filter(|event| matches!(event,
        bifrost_oracle::forge::ForgeLifecycleEvent::Claimed { task_id, .. } if *task_id == successor_work
    )).count();
    assert_eq!(
        successor_claims, 0,
        "newly eligible work must receive no claim from the stopping worker"
    );
    eprintln!("after worker join: new demand={after:?}; no later claim or attempt");
    // The unsettled claim lapses on its production TTL before the respawned
    // owner may reclaim it; the test proves the recovery, not the wait.
    sqlx::query(
        "UPDATE vala.forge_tasks SET claim_expires_at=statement_timestamp()-interval '1 millisecond' \
         WHERE task_id=$1",
    )
    .bind(task_id)
    .execute(&pool)
    .await
    .expect("the unsettled claim lapses");
    await_forge_role_while_running(&server, "worker after its settlement failure recovers").await;
    server.shutdown().await.expect("test server shuts down");
}

/// An unavailable promotion-debt read clears coordinator readiness until the
/// read returns.
///
/// Scribe's `file_list` is the one durable read the leader makes on every
/// heartbeat, so a leader that cannot read it cannot recover stranded
/// promotions and must not advertise that it coordinates. Restoring the read
/// lets the next pass restore readiness.
///
/// # Panics
/// Panics if the pass without the debt read reports ready or the restored pass
/// does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_promotion_debt_read_failure_clears_readiness() {
    let server = WyrdTestServer::start_in_process().await.expect("server");
    let readiness = server
        .state()
        .forge()
        .expect("Forge")
        .coordinator_readiness();
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");
    sqlx::query("ALTER TABLE vala.file_list RENAME TO unavailable_promotion_debt")
        .execute(&pool)
        .await
        .expect("fail promotion-debt read");
    let stop = server.state().shutdown_token.child_token();
    let handle = spawn_coordinator(&server, &stop);
    await_boot_scheduler_pass(&server, "boot pass with unavailable debt read").await;
    drive_scheduler_pass(&server, "pass with unavailable debt read").await;
    assert!(
        !readiness.is_ready(),
        "a leader that cannot read promotion debt advertised ready"
    );
    sqlx::query("ALTER TABLE vala.unavailable_promotion_debt RENAME TO file_list")
        .execute(&pool)
        .await
        .expect("restore promotion-debt read");
    drive_scheduler_pass(&server, "restored promotion-debt read").await;
    assert!(
        readiness.is_ready(),
        "the pass after restoring the debt read stayed unready"
    );
    stop.cancel();
    join_forge_loop(&server, handle)
        .await
        .expect("coordinator stops");
    server.shutdown().await.expect("server shuts down");
}

/// Waits until a promotion-debt read is blocked on a table lock.
///
/// # Panics
///
/// Panics when no such read blocks within the readiness budget.
async fn await_blocked_debt_read(pool: &sqlx::PgPool) {
    tokio::time::timeout(FORGE_READINESS_CEILING, async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event_type='Lock' \
             AND query LIKE 'SELECT DISTINCT data_tenant_id,namespace,table_name FROM vala.file_list%')",
        )
        .fetch_one(pool)
        .await
        .expect("read blocked statements")
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the leader's debt read blocks");
}

/// A coordinator is unready from acquiring a term until that term's first
/// promotion-debt read returns, on its first term and on a reacquired one.
///
/// A lock on `vala.file_list` holds the read open, so the acquired term is
/// observed while its debt is still unread.
///
/// # Panics
///
/// Panics when either term is ready while its first debt read is blocked, or
/// stays unready once that read returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_is_unready_until_each_term_reads_its_debt() {
    let server = WyrdTestServer::start_in_process().await.expect("server");
    let readiness = server
        .state()
        .forge()
        .expect("Forge")
        .coordinator_readiness();
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");
    let stop = server.state().shutdown_token.child_token();
    let mut handle = None;
    for term in ["initial", "reacquired"] {
        let mut held = pool.begin().await.expect("lock transaction begins");
        sqlx::query("LOCK TABLE vala.file_list IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *held)
            .await
            .expect("hold the debt read");
        if handle.is_none() {
            handle = Some(spawn_coordinator(&server, &stop));
        } else {
            // The lapsed term is refused renewal and won back in one heartbeat.
            sqlx::query(
                "UPDATE vala.forge_scheduler_state \
                 SET expires_at=statement_timestamp()-interval '1 second' WHERE singleton",
            )
            .execute(&pool)
            .await
            .expect("expire the held term");
        }
        server.request_forge_scheduler_pass_for_test();
        await_forge_role(
            &server,
            false,
            wyrd_server_bifrost::Forge::coordinator_readiness,
            term,
        )
        .await;
        await_blocked_debt_read(&pool).await;
        for _ in 0..20 {
            assert!(
                !readiness.is_ready(),
                "the {term} term advertised ready before its first debt read"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        held.rollback().await.expect("release the debt read");
        await_forge_role(
            &server,
            true,
            wyrd_server_bifrost::Forge::coordinator_readiness,
            term,
        )
        .await;
    }
    stop.cancel();
    join_forge_loop(&server, handle.expect("the coordinator was spawned"))
        .await
        .expect("coordinator stops");
    server.shutdown().await.expect("server shuts down");
}

/// A real boot composes Forge only for a Forge process.
///
/// Composition runs against the same Postgres-backed graph the worker later
/// admits plans on, so a booted server is where it is observed: the default
/// target composes a Forge coordinator, and a process without the Forge role
/// composes no Forge at all.
///
/// # Panics
///
/// Panics when either server fails to boot, when the default target composes
/// no Forge, or when a Forge-absent target still composes one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forge_runtime_composes_only_for_forge_targets() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    assert!(
        server
            .state()
            .forge()
            .and_then(|forge| forge.coordinator())
            .is_some(),
        "the default target selects Forge"
    );

    server.shutdown().await.expect("server shuts down");

    let scribe = WyrdTestServer::builder()
        .with_bifrost_target_for_test(wyrd_server_foundation::ServerTarget::BifrostIngest)
        .start_in_process()
        .await
        .expect("a Scribe-only server starts");
    assert!(
        scribe.state().forge().is_none(),
        "a process without the Forge role composes no admitting Forge"
    );
    scribe.shutdown().await.expect("server shuts down");
}

/// Trace id of the caller span that the trace-continuity cases send.
const CALLER_TRACE: &str = "0af7651916cd43dd8448eb211c80319c";
/// Span id of the caller span that the trace-continuity cases send.
const CALLER_SPAN: &str = "b7ad6b7169203331";

/// Send `/healthz` with each `traceparent` value in `parents`, drain the
/// response, and return the finished `request` spans it produced.
///
/// # Panics
/// Panics when the server does not start, the probe does not answer `200`,
/// or the server does not shut down.
async fn traced_healthz(
    traces: &wyrd_telemetry::TestTraceCapture,
    parents: &[&str],
) -> Vec<wyrd_telemetry::CapturedSpan> {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let checkpoint = traces.checkpoint();
    let mut request = Request::builder().uri("/healthz");
    for parent in parents {
        request = request.header("traceparent", *parent);
    }
    let response = server
        .oneshot(
            request
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body collects");
    server.shutdown().await.expect("server shuts down");
    traces
        .finished_since(checkpoint)
        .into_iter()
        .filter(|span| span.name == "request")
        .collect()
}

/// A valid inbound `traceparent` makes the caller's span the parent of the
/// request's SERVER span, which is exported at the production `info` level.
///
/// # Panics
/// Panics when the request span is missing, is not a SERVER child of the
/// caller's span, or is recorded below `info`.
#[tokio::test]
async fn inbound_traceparent_parents_the_request_span() {
    let (_telemetry, traces) =
        wyrd_server::install_capture_runtime(wyrd_telemetry::TelemetryConfig::default())
            .expect("production-shaped telemetry installs");
    let spans = traced_healthz(&traces, &[&format!("00-{CALLER_TRACE}-{CALLER_SPAN}-01")]).await;
    let [request] = spans.as_slice() else {
        panic!("one request span: {spans:#?}");
    };
    assert_eq!(request.trace_id, CALLER_TRACE, "{request:?}");
    assert_eq!(request.parent_span_id, CALLER_SPAN, "{request:?}");
    assert_eq!(request.kind, "Server", "{request:?}");
    assert_eq!(
        request.attributes.get("level").map(String::as_str),
        Some("INFO"),
        "{request:?}"
    );
}

/// A malformed or repeated `traceparent` starts a new trace and the request
/// still succeeds.
///
/// # Panics
/// Panics when a request fails or its span joins the supplied trace.
#[tokio::test]
async fn malformed_traceparent_starts_a_new_trace() {
    let (_telemetry, traces) =
        wyrd_server::install_capture_runtime(wyrd_telemetry::TelemetryConfig::default())
            .expect("production-shaped telemetry installs");
    let valid = format!("00-{CALLER_TRACE}-{CALLER_SPAN}-01");
    for parents in [
        vec!["not-a-traceparent"],
        vec![valid.as_str(), valid.as_str()],
    ] {
        let spans = traced_healthz(&traces, &parents).await;
        let [request] = spans.as_slice() else {
            panic!("one request span for {parents:?}: {spans:#?}");
        };
        assert_ne!(request.trace_id, CALLER_TRACE, "{parents:?}: {request:?}");
        assert_eq!(
            request.parent_span_id, "0000000000000000",
            "{parents:?}: {request:?}"
        );
    }
}

/// Boot publishes the one resolved process resource plan every capacity owner
/// sizes from, each resource a positive gauge.
///
/// # Panics
/// Panics when the server does not start or a plan resource is missing or
/// not positive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boot_publishes_the_process_resource_plan() {
    let metrics = metrics_exporter_prometheus::PrometheusBuilder::new()
        .install_recorder()
        .expect("process-local Prometheus recorder");
    let _server = WyrdTestServer::builder()
        .start_in_process()
        .await
        .expect("the test server starts");
    let rendered = metrics.render();
    for resource in [
        "effective_cpu",
        "memory_limit_bytes",
        "managed_memory_bytes",
        "scratch_limit_bytes",
    ] {
        let series = format!("wyrd_process_resource_plan{{resource=\"{resource}\"}} ");
        let value: f64 = rendered
            .lines()
            .find_map(|line| line.strip_prefix(&series))
            .unwrap_or_else(|| panic!("{series}missing from {rendered}"))
            .parse()
            .expect("a numeric sample");
        assert!(value > 0.0, "{series}{value}");
    }
}

/// Missing chunks and failed API calls must never receive a successful shell.
///
/// # Panics
/// Panics when the composed router serves a document for a resource miss.
#[tokio::test]
async fn console_resource_miss() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let mut misses = Vec::new();
    for path in ["/assets/absent-chunk.js", "/v1/tenants/acme/missing"] {
        let response = server
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header("accept", "text/html")
                    .body(axum::body::Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");
        let html = response
            .headers()
            .get("content-type")
            .is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
        misses.push((path, response.status(), html));
    }
    assert_eq!(
        misses[0],
        ("/assets/absent-chunk.js", StatusCode::NOT_FOUND, false),
        "{misses:?}"
    );
    assert!(misses[1].1.is_client_error() && !misses[1].2, "{misses:?}");
    server.shutdown().await.expect("server shuts down");
}

/// A direct anonymous navigation returns revalidated HTML and the immutable application script.
///
/// # Panics
/// Panics if the real document or its referenced script cannot load.
#[tokio::test]
async fn console_deep_link() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let response = server
        .oneshot(
            Request::builder()
                .uri("/t/acme/settings/account")
                .header("accept", "text/html")
                .body(axum::body::Body::empty())
                .expect("page request"),
        )
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("set-cookie"));
    assert!(
        response.headers()["content-type"]
            .to_str()
            .expect("type")
            .starts_with("text/html")
    );
    let cache = response.headers()["cache-control"]
        .to_str()
        .expect("cache policy");
    assert!(
        cache.contains("no-cache") || cache.contains("max-age=0"),
        "{cache}"
    );
    let html = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("shell");
    let script = std::str::from_utf8(&html)
        .expect("HTML")
        .split("<script ")
        .skip(1)
        .filter_map(|tag| {
            tag.split_once('>')?
                .0
                .split_once("src=\"")?
                .1
                .split_once('"')
                .map(|(url, _)| url)
        })
        .find(|url| {
            url.starts_with('/') && url.rsplit_once('.').is_some_and(|(_, ext)| ext == "js")
        })
        .expect("local application script");
    let (_, hash) = script
        .trim_end_matches(".js")
        .rsplit_once('-')
        .expect("fingerprinted entry");
    assert!(
        !script.starts_with("//") && !hash.is_empty() && !hash.contains('/'),
        "{script}"
    );
    let asset = server
        .oneshot(
            Request::builder()
                .uri(script)
                .body(axum::body::Body::empty())
                .expect("script request"),
        )
        .await
        .expect("asset response");
    assert_eq!(asset.status(), StatusCode::OK);
    let policy = asset.headers()["cache-control"]
        .to_str()
        .expect("asset cache policy");
    for directive in ["public", "immutable", "max-age=31536000"] {
        assert!(
            policy.split(',').any(|item| item.trim() == directive),
            "{policy}"
        );
    }
    assert!(
        asset.headers()["content-type"]
            .to_str()
            .expect("script type")
            .contains("javascript")
    );
    assert!(
        !to_bytes(asset.into_body(), usize::MAX)
            .await
            .expect("script body")
            .is_empty()
    );
    server.shutdown().await.expect("server shuts down");
}

/// API errors, auth callbacks, platform reads, MCP, and unknown top-level paths
/// must never return HTML, and private endpoints must carry `Cache-Control: no-store`.
///
/// # Panics
/// Panics if any non-page route returns HTML or drops `no-store`.
#[tokio::test]
async fn console_non_html_surfaces_and_private_no_store() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    for (path, require_no_store) in [
        ("/assets/absent-chunk.js", true),
        ("/v1/tenants/acme/missing", true),
        ("/v1/tenants/acme/cards", true),
        ("/auth/callback", true),
        ("/auth/browser/session", true),
        ("/platform/browser/session", true),
        ("/mcp", true),
        ("/unknown/route", false),
    ] {
        let response = server
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header("accept", "text/html")
                    .body(axum::body::Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("router responds");
        let is_html = response
            .headers()
            .get("content-type")
            .is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
        assert!(!is_html, "{path} unexpectedly returned HTML");
        if require_no_store {
            let cache = response
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            assert!(
                cache.split(',').any(|item| item.trim() == "no-store"),
                "{path} missing no-store: {cache:?}"
            );
        }
    }

    // Explicit `/auth/callback` outcomes must never return HTML fallback and
    // must keep `Cache-Control: no-store`: missing `state` returns Axum's
    // `400 text/plain` extractor refusal, while a parsed callback with an
    // unknown `state` reaches the handler and returns `application/problem+json`.
    let bare_callback = server
        .oneshot(
            Request::builder()
                .uri("/auth/callback")
                .header("accept", "text/html")
                .body(axum::body::Body::empty())
                .expect("callback request"),
        )
        .await
        .expect("callback responds");
    assert_eq!(bare_callback.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        bare_callback.headers().get("cache-control"),
        Some(&axum::http::HeaderValue::from_static("no-store"))
    );
    let bare_media = bare_callback
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        bare_media.starts_with("text/plain"),
        "bare /auth/callback content-type: {bare_media}"
    );
    let bare_body = to_bytes(bare_callback.into_body(), 4096)
        .await
        .expect("bare callback body");
    assert!(
        !bare_body.is_empty() && !bare_body.starts_with(b"<!doctype"),
        "bare /auth/callback body: {bare_body:?}"
    );

    let parsed_callback = server
        .oneshot(
            Request::builder()
                .uri("/auth/callback?error=access_denied&state=bogus")
                .header("accept", "text/html")
                .body(axum::body::Body::empty())
                .expect("callback request"),
        )
        .await
        .expect("callback responds");
    assert_eq!(parsed_callback.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        parsed_callback.headers().get("cache-control"),
        Some(&axum::http::HeaderValue::from_static("no-store"))
    );
    let parsed_media = parsed_callback
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        parsed_media.starts_with("application/problem+json"),
        "parsed /auth/callback content-type: {parsed_media}"
    );
    let body = problem_json(parsed_callback).await;
    assert_eq!(
        body["code"],
        serde_json::json!("WYRD_AUTH_400_INVALID_STATE"),
        "parsed /auth/callback unexpected code: {body}"
    );
    server.shutdown().await.expect("server shuts down");
}

/// The embedded SPA shell and its fingerprinted script honor `ETag` / `If-None-Match`
/// revalidation with `304 Not Modified` and preserve their cache and nosniff headers.
///
/// # Panics
/// Panics if ETag headers are missing or conditional requests do not return `304`.
#[tokio::test]
async fn console_shell_etag_and_revalidation() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let page = server
        .oneshot(
            Request::builder()
                .uri("/t/acme/settings/account")
                .header("accept", "text/html")
                .body(axum::body::Body::empty())
                .expect("page request"),
        )
        .await
        .expect("router responds");
    assert_eq!(page.status(), StatusCode::OK);
    let page_etag = page
        .headers()
        .get("etag")
        .expect("shell ETag")
        .to_str()
        .expect("valid ETag")
        .to_owned();
    assert_eq!(page.headers()["cache-control"], "no-cache");
    assert_eq!(page.headers()["x-content-type-options"], "nosniff");
    assert!(!page.headers().contains_key("set-cookie"));
    let html = to_bytes(page.into_body(), 1 << 20).await.expect("shell");
    let script = std::str::from_utf8(&html)
        .expect("HTML")
        .split("<script ")
        .skip(1)
        .filter_map(|tag| {
            tag.split_once('>')?
                .0
                .split_once("src=\"")?
                .1
                .split_once('"')
                .map(|(url, _)| url)
        })
        .find(|url| {
            url.starts_with("/assets/")
                && std::path::Path::new(url)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("js"))
        })
        .expect("fingerprinted script under /assets/");

    let page_head = server
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri("/t/acme/settings/account")
                .body(axum::body::Body::empty())
                .expect("HEAD page request"),
        )
        .await
        .expect("router responds");
    assert_eq!(page_head.status(), StatusCode::OK);
    assert_eq!(page_head.headers()["etag"], page_etag.as_str());
    assert_eq!(page_head.headers()["cache-control"], "no-cache");
    assert!(
        to_bytes(page_head.into_body(), 1024)
            .await
            .expect("empty HEAD page body")
            .is_empty()
    );

    let page_304 = server
        .oneshot(
            Request::builder()
                .uri("/t/acme/settings/account")
                .header("if-none-match", &page_etag)
                .body(axum::body::Body::empty())
                .expect("conditional page request"),
        )
        .await
        .expect("router responds");
    assert_eq!(page_304.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(page_304.headers()["etag"], page_etag.as_str());
    assert_eq!(page_304.headers()["cache-control"], "no-cache");

    let page_head_304 = server
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri("/t/acme/settings/account")
                .header("if-none-match", &page_etag)
                .body(axum::body::Body::empty())
                .expect("conditional HEAD page request"),
        )
        .await
        .expect("router responds");
    assert_eq!(page_head_304.status(), StatusCode::NOT_MODIFIED);
    assert!(
        to_bytes(page_head_304.into_body(), 1024)
            .await
            .expect("empty HEAD 304 page body")
            .is_empty()
    );

    let asset = server
        .oneshot(
            Request::builder()
                .uri(script)
                .body(axum::body::Body::empty())
                .expect("asset request"),
        )
        .await
        .expect("router responds");
    assert_eq!(asset.status(), StatusCode::OK);
    let asset_etag = asset
        .headers()
        .get("etag")
        .expect("asset ETag")
        .to_str()
        .expect("valid asset ETag")
        .to_owned();
    assert_eq!(
        asset.headers()["cache-control"],
        "public, max-age=31536000, immutable"
    );
    assert_eq!(asset.headers()["x-content-type-options"], "nosniff");
    assert!(!asset.headers().contains_key("set-cookie"));

    let asset_head = server
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri(script)
                .body(axum::body::Body::empty())
                .expect("HEAD asset request"),
        )
        .await
        .expect("router responds");
    assert_eq!(asset_head.status(), StatusCode::OK);
    assert_eq!(asset_head.headers()["etag"], asset_etag.as_str());
    assert_eq!(
        asset_head.headers()["cache-control"],
        "public, max-age=31536000, immutable"
    );
    assert!(
        to_bytes(asset_head.into_body(), 1024)
            .await
            .expect("empty HEAD asset body")
            .is_empty()
    );

    let asset_304 = server
        .oneshot(
            Request::builder()
                .uri(script)
                .header("if-none-match", &asset_etag)
                .body(axum::body::Body::empty())
                .expect("conditional asset request"),
        )
        .await
        .expect("router responds");
    assert_eq!(asset_304.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(asset_304.headers()["etag"], asset_etag.as_str());
    assert_eq!(
        asset_304.headers()["cache-control"],
        "public, max-age=31536000, immutable"
    );

    let asset_head_304 = server
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri(script)
                .header("if-none-match", &asset_etag)
                .body(axum::body::Body::empty())
                .expect("conditional HEAD asset request"),
        )
        .await
        .expect("router responds");
    assert_eq!(asset_head_304.status(), StatusCode::NOT_MODIFIED);
    assert!(
        to_bytes(asset_head_304.into_body(), 1024)
            .await
            .expect("empty HEAD 304 asset body")
            .is_empty()
    );

    server.shutdown().await.expect("server shuts down");
}

/// An untrusted request cannot choose the issuer or redirect a CLI token exchange.
///
/// # Panics
/// Panics if local development metadata reflects a supplied authority.
#[tokio::test]
async fn console_public_origin() {
    let server = wyrd_testing::WyrdTestServer::start_bound()
        .await
        .expect("server");
    let url = format!(
        "{}/.well-known/oauth-authorization-server",
        server.base_url().expect("origin")
    );
    let http = reqwest::Client::new();
    for host in ["localhost:8080", "untrusted.invalid"] {
        let response = http
            .get(&url)
            .header("host", host)
            .header("forwarded", "host=untrusted.invalid;proto=https")
            .header("x-forwarded-host", "untrusted.invalid")
            .header("x-forwarded-proto", "https")
            .send()
            .await
            .expect("metadata response");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.expect("metadata");
        assert_eq!(body["issuer"], "http://localhost:8080");
        assert_eq!(body["token_endpoint"], "http://localhost:8080/auth/token");
        assert_eq!(
            body["device_authorization_endpoint"],
            "http://localhost:8080/auth/device_authorization"
        );
    }
    server.shutdown().await.expect("shutdown");
}

/// A configured origin controls issuer metadata and browser admission independently
/// of the private listener host. Run once per deployment origin in isolated processes.
///
/// # Panics
/// Panics when forwarding changes a link or bypasses exact Origin verification.
#[tokio::test]
async fn console_configured_origin() {
    let public = std::env::var("WYRD_PUBLIC_URL").expect("set the test deployment origin");
    assert_ne!(public, "http://localhost:8080");
    let server = WyrdTestServer::start_bound().await.expect("server");
    let base = server.base_url().expect("listener");
    let tenant = server.pg_fixture().tenant_slug();
    let wyrd_testing::Bootstrap::User { jwt: admin_jwt, .. } = server
        .bootstrap_user("origin-admin", &["admin"])
        .await
        .expect("admin user")
    else {
        panic!("expected user bootstrap");
    };
    let password = "correct horse origin check 2026";
    let http = reqwest::Client::new();
    let enrolled = http
        .post(format!("{base}/v1/tenants/{tenant}/principals/users"))
        .header("x-wyrd-access-token", format!("Bearer {admin_jwt}"))
        .json(&serde_json::json!({
            "username": "origin-reader",
            "password": password,
            "assignments": [{ "role": "viewer", "scope": "all" }]
        }))
        .send()
        .await
        .expect("user enrolled");
    assert_eq!(enrolled.status(), StatusCode::CREATED);
    let mut results = Vec::new();
    for origin in [&public, "https://untrusted.invalid", base] {
        let response = http
            .post(format!("{base}/auth/browser/password/login"))
            .header("origin", origin)
            .header("x-forwarded-host", "untrusted.invalid")
            .header("x-forwarded-proto", "https")
            .json(&serde_json::json!({
                "tenant": tenant,
                "username": "origin-reader",
                "password": password
            }))
            .send()
            .await
            .expect("session response");
        let cookie = response.headers().contains_key("set-cookie");
        results.push((response.status(), cookie));
    }
    let metadata: serde_json::Value = http
        .get(format!("{base}/.well-known/oauth-authorization-server"))
        .header("x-forwarded-host", "untrusted.invalid")
        .header("x-forwarded-proto", "https")
        .send()
        .await
        .expect("response")
        .json()
        .await
        .expect("metadata");
    assert_eq!(
        results,
        [
            (StatusCode::OK, true),
            (StatusCode::FORBIDDEN, false),
            (StatusCode::FORBIDDEN, false)
        ]
    );
    assert_eq!(metadata["issuer"], public);
    assert_eq!(metadata["token_endpoint"], format!("{public}/auth/token"));
    server.shutdown().await.expect("shutdown");
}

/// A public query stream delivers its first chunk while the query is still
/// running, and a client that walks away releases the query's owners without
/// the query ever being resumed, exactly as a fully drained stream does.
///
/// # Panics
/// Panics when no chunk arrives before completion, or the abandoned or the
/// drained query is still admitted afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_stream_disconnect_releases_its_query() {
    let server = WyrdTestServer::start_bound().await.expect("server");
    let url = format!(
        "{}/v1/tenants/{}/query",
        server.base_url().expect("origin"),
        server.pg_fixture().tenant_slug()
    );
    assert_stream_disconnect_releases(&server, &url, &reqwest::Client::new()).await;
    server.shutdown().await.expect("shutdown");
}

/// The same parked stream, disconnect and drained control as
/// [`public_stream_disconnect_releases_its_query`], with the client on the
/// public side of a real Caddy HTTPS gateway: TLS terminates at Caddy, which
/// forwards to the server's loopback listener with response buffering off
/// (`flush_interval -1`), the deployment shape for the same-host proxy.
///
/// The client trusts only the gateway's certificate. Caddy's access log
/// shows both streams crossed the public listener over HTTP/2.
///
/// # Panics
/// Panics when Caddy is not on `PATH`, the gateway does not start, a stream
/// misbehaves as in the direct test, or the access log lacks either stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires caddy on PATH; runs in mise run test:ingress:journey"]
async fn gateway_stream_disconnect_releases_its_query() {
    let server = WyrdTestServer::start_bound().await.expect("server");
    let upstream = server.base_url().expect("origin").to_owned();
    let identity =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("identity");
    let home = tempfile::tempdir().expect("gateway home");
    let (cert, key, log) = (
        home.path().join("gateway.crt"),
        home.path().join("gateway.key"),
        home.path().join("access.log"),
    );
    std::fs::write(&cert, identity.cert.pem()).expect("gateway.crt");
    std::fs::write(&key, identity.signing_key.serialize_pem()).expect("gateway.key");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|probe| probe.local_addr())
        .expect("free port")
        .port();
    let config = home.path().join("Caddyfile");
    std::fs::write(
        &config,
        format!(
            "{{
    admin off
    auto_https off
    servers {{
        protocols h1 h2
    }}
}}
https://localhost:{port} {{
    bind 127.0.0.1
    tls {cert} {key}
    log {{
        output file {log}
        format json
    }}
    reverse_proxy {upstream} {{
        flush_interval -1
    }}
}}
",
            cert = cert.display(),
            key = key.display(),
            log = log.display(),
        ),
    )
    .expect("Caddyfile");
    let mut caddy = Gateway(
        std::process::Command::new("caddy")
            .args(["run", "--adapter", "caddyfile", "--config"])
            .arg(&config)
            .current_dir(home.path())
            .env("HOME", home.path())
            .spawn()
            .expect("caddy starts"),
    );
    let public = format!("https://localhost:{port}");
    let http = reqwest::Client::builder()
        .tls_certs_only([
            reqwest::Certificate::from_pem(identity.cert.pem().as_bytes()).expect("trust root"),
        ])
        .resolve("localhost", ([127, 0, 0, 1], port).into())
        .build()
        .expect("gateway client");
    let ready = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        match http.get(format!("{public}/healthz")).send().await {
            Ok(response) if response.status() == StatusCode::OK => break,
            _ if tokio::time::Instant::now() < ready => {
                assert!(
                    caddy.0.try_wait().expect("caddy status").is_none(),
                    "caddy exited before serving"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            other => panic!("the gateway never served /healthz: {other:?}"),
        }
    }
    let path = format!("/v1/tenants/{}/query", server.pg_fixture().tenant_slug());
    assert_stream_disconnect_releases(&server, &format!("{public}{path}"), &http).await;
    let logged = || -> Vec<serde_json::Value> {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|entry| entry["request"]["uri"] == path.as_str())
            .collect()
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while logged().len() < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let streams = logged();
    assert_eq!(
        streams.len(),
        2,
        "both streams crossed the gateway: {streams:?}"
    );
    for entry in &streams {
        assert_eq!(entry["request"]["method"], "POST", "{entry}");
        assert_eq!(entry["request"]["proto"], "HTTP/2.0", "{entry}");
        assert_eq!(entry["status"], 200, "{entry}");
        assert!(
            entry["size"].as_u64().is_some_and(|size| size > 0),
            "{entry}"
        );
    }
    drop(caddy);
    server.shutdown().await.expect("shutdown");
}

/// A running Caddy process, stopped when the test ends, including by panic.
struct Gateway(std::process::Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Run one drained and one abandoned query stream against `url` with `http`
/// and assert the abandoned stream settles exactly like the drained one.
///
/// Each stream parks the query after its first batch, so the first chunk must
/// reach the client while the query is still admitted. The drained control
/// resumes and reads to the end; the abandoned stream drops its response.
///
/// # Panics
/// Panics when no chunk arrives before completion, the parked query is not
/// the only active one, or either query is still admitted afterwards.
async fn assert_stream_disconnect_releases(
    server: &WyrdTestServer,
    url: &str,
    http: &reqwest::Client,
) {
    let user = server
        .bootstrap_user("stream-reader", &["admin"])
        .await
        .expect("user");
    let bearer = format!("Bearer {}", user.jwt().expect("jwt"));
    let active = || {
        server
            .oracle_runtime_inspection()
            .expect("Oracle inspection")
            .active_queries
    };
    let mut settled = Vec::new();
    for drained in [true, false] {
        let park = server.park_next_query_after_rows().expect("park");
        let mut response = http
            .post(url)
            .header("x-wyrd-access-token", &bearer)
            .json(&serde_json::json!({"sql":"SELECT COUNT(*) AS n FROM bifrost.verification.results","params":[],"profile":false}))
            .send()
            .await
            .expect("stream opens");
        assert_eq!(response.status(), StatusCode::OK);
        tokio::time::timeout(std::time::Duration::from_secs(30), park.wait_entered())
            .await
            .expect("the query parks after its first batch");
        let first = response.chunk().await.expect("first chunk");
        assert!(
            first.is_some_and(|chunk| !chunk.is_empty()),
            "no chunk before completion"
        );
        assert_eq!(active(), 1, "the parked query is still running");
        if drained {
            park.resume();
            while response.chunk().await.expect("stream drains").is_some() {}
        } else {
            drop(response);
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while active() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let inspection = server
            .oracle_runtime_inspection()
            .expect("Oracle inspection");
        settled.push((inspection.active_queries, inspection.reserved_memory_bytes));
    }
    let [drained, abandoned] = settled[..] else {
        unreachable!("two streams ran")
    };
    assert_eq!(drained.0, 0, "the drained query is released");
    assert_eq!(
        abandoned, drained,
        "an abandoned stream settles like a drained one"
    );
}

/// HTML negotiation must preserve the protected API, binary query stream and their refusals.
///
/// Platform directory reads and refusals and the protected edge's own early
/// refusals are private as well, while public resources carry no private
/// policy.
///
/// # Panics
/// Panics on a fallback page, missing cache protection or an incorrect result.
#[tokio::test]
async fn console_private_responses() {
    let server = WyrdTestServer::start_bound().await.expect("server");
    let user = server
        .bootstrap_user("private-reader", &["admin"])
        .await
        .expect("user");
    let base = server.base_url().expect("origin");
    let root = format!("{base}/v1/tenants/{}", server.pg_fixture().tenant_slug());
    let http = reqwest::Client::new();
    let mut failures = Vec::new();
    for resource in ["cards/inventory", "query"] {
        for allowed in [true, false] {
            let url = format!("{root}/{resource}");
            let mut request = if resource == "query" {
                http.post(url).json(&serde_json::json!({"sql":"SELECT COUNT(*) AS n FROM bifrost.verification.results","params":[],"profile":false}))
            } else {
                http.get(url)
            };
            if allowed {
                request = request.header(
                    "x-wyrd-access-token",
                    format!("Bearer {}", user.jwt().expect("jwt")),
                );
            }
            let response = request
                .header("accept", "text/html")
                .send()
                .await
                .expect("response");
            let status = response.status();
            let media = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let private = response
                .headers()
                .get("cache-control")
                .is_some_and(|v| v == "no-store");
            let body = response.bytes().await.expect("response body");
            let valid = if !allowed {
                status == StatusCode::UNAUTHORIZED
                    && media.starts_with("application/problem+json")
                    && serde_json::from_slice::<serde_json::Value>(&body)
                        .is_ok_and(|v| v["code"].is_string())
            } else if resource == "query" {
                status == StatusCode::OK
                    && media == "application/vnd.wyrd.bifrost-query-stream"
                    && !body.is_empty()
            } else {
                status == StatusCode::OK
                    && media.starts_with("application/json")
                    && serde_json::from_slice::<serde_json::Value>(&body)
                        .is_ok_and(|v| v["counts"].is_array())
            };
            if !private || !valid {
                failures.push((resource, allowed, status, media, private));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");

    // Platform answers sit outside `/v1` but are just as private: the
    // operator's tenant directory, and a refusal of the same read.
    let root_credential = server
        .initialize_platform_root()
        .await
        .expect("platform root");
    let exchanged = http
        .post(format!("{base}/auth/platform/token"))
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            (
                "subject_token",
                secrecy::ExposeSecret::expose_secret(&root_credential),
            ),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .send()
        .await
        .expect("platform exchange");
    assert_eq!(exchanged.status(), StatusCode::OK);
    let session: serde_json::Value = exchanged.json().await.expect("platform token");
    let session = session["access_token"].as_str().expect("access token");
    let directory = http
        .get(format!("{base}/platform/tenants"))
        .header("x-wyrd-access-token", format!("Bearer {session}"))
        .send()
        .await
        .expect("directory");
    assert_eq!(directory.status(), StatusCode::OK);
    assert_eq!(directory.headers()["cache-control"], "no-store");
    let listed: serde_json::Value = directory.json().await.expect("directory body");
    let slug = server.pg_fixture().tenant_slug();
    assert!(
        listed.to_string().contains(&format!("\"{slug}\"")),
        "the operator reads the actual directory: {listed}"
    );
    let refused = http
        .get(format!("{base}/platform/tenants"))
        .send()
        .await
        .expect("refused directory");
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(refused.headers()["cache-control"], "no-store");
    assert!(
        refused.headers()["content-type"]
            .to_str()
            .expect("media")
            .starts_with("application/problem+json")
    );
    let problem: serde_json::Value = refused.json().await.expect("problem");
    assert_eq!(problem["code"], "WYRD_AUTH_401_UNAUTHENTICATED");

    // The edge refuses an oversized anonymous body before authentication or
    // any handler runs (a handler would have answered 401), and that refusal
    // is private too.
    let oversized = http
        .post(format!("{root}/cards"))
        .header("content-type", "application/json")
        .body(vec![b' '; 2 * 1_048_576])
        .send()
        .await
        .expect("oversized");
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(oversized.headers()["cache-control"], "no-store");

    // Public resources keep their own policy: nothing marks them private.
    for path in ["/healthz", "/openapi.json"] {
        let public = http
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("public resource");
        assert_eq!(public.status(), StatusCode::OK, "{path}");
        assert!(
            !public.headers().contains_key("cache-control"),
            "{path}: {:?}",
            public.headers().get("cache-control")
        );
    }

    // Platform SPA document routes serve the anonymous HTML shell (or 503 when
    // compiled without embedded assets), while platform APIs never fall through to HTML.
    for page in ["/platform", "/platform/ui", "/platform/ui/callback"] {
        let resp = http
            .get(format!("{base}{page}"))
            .header("accept", "text/html")
            .send()
            .await
            .expect("platform page");
        assert_ne!(resp.status(), StatusCode::NOT_FOUND, "{page}");
        if resp.status() == StatusCode::OK {
            assert_eq!(resp.headers()["content-type"], "text/html; charset=utf-8");
            assert_eq!(resp.headers()["cache-control"], "no-cache");
        }
    }
    for api_path in [
        "/platform/tenants",
        "/platform/admins",
        "/platform/browser/session",
    ] {
        let resp = http
            .get(format!("{base}{api_path}"))
            .header("accept", "text/html")
            .send()
            .await
            .expect("platform api");
        let media = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            !media.starts_with("text/html"),
            "{api_path} fell through to HTML ({media})"
        );
    }
    server.shutdown().await.expect("shutdown");
}
