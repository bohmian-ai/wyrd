use std::collections::HashMap;
use std::env;
use std::time::Duration as StdDuration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use base64::Engine as _;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use oauth2::TokenResponse as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;
use sqlx::PgPool;
use url::Url;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};
use wyrd_auth_oidc::IssuerConfigResolver;
use wyrd_auth_verify::WyrdAuthVerifySettings;
use wyrd_client::auth::AuthMiddleware;
use wyrd_client::config::{ClientConfig, TokenCacheMode};
use wyrd_client::transport::config::HttpConfig;
use wyrd_client::transport::credential::ResolvedCredential;
use wyrd_kms::{KmsBackendKind, KmsConfig, WyrdKms};
use wyrd_semver::VersionBlock;
use wyrd_server::config::{ClaimMappingEntry, ClientAuthEntry, IssuerEntry, WorkloadBindingEntry};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{
    IssuedCredential, IssuerTokenPolicy, IssuerUrl, PrincipalId, Sha256Hex, TokenAudience,
};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{CardName, CardUid};
use wyrd_spec::reference::CardRef;
use wyrd_testing::principal::within_propagation;
use wyrd_testing::{
    Bootstrap, KeycloakAdmin, OidcIssuerFixture, WyrdTestServer, WyrdTestServerBuilder,
    provider_sign_in,
};

fn keycloak_issuer() -> String {
    env::var("WYRD_KEYCLOAK_ISSUER")
        .unwrap_or_else(|_| "http://localhost:8180/realms/wyrd-test".to_owned())
}

fn dex_issuer() -> String {
    env::var("WYRD_DEX_ISSUER").unwrap_or_else(|_| "http://localhost:5556".to_owned())
}

/// Admin credentials for the fixture realm's privileged REST operations.
///
/// Signing-key rotation and group-membership changes are both driven through
/// the Keycloak admin API with the compose file's fixed development admin, so
/// the credential is written once here rather than at each call site.
fn keycloak_admin() -> KeycloakAdmin {
    KeycloakAdmin {
        base_url: "http://localhost:8180".to_owned(),
        username: "admin".to_owned(),
        password: "admin".to_owned(),
        realm: "wyrd-test".to_owned(),
    }
}

/// Tenant slug the fixture provisions; jwt-bearer resolves it to the implicit
/// `DataTenantId` the config seam binds issuers and bindings to.
const FIXTURE_TENANT_SLUG: &str = "test-tenant-1";

// ─── Config-driven boot helpers ──────────────────────────────────────────────

/// Build a `[[trusted_issuers]]` config DTO. The config carries no tenant; the
/// harness seam binds it to `fixture.data_tenant_id()` at boot.
fn issuer_entry(issuer: &str, audience: &str, principal_kind: IssuerTokenPolicy) -> IssuerEntry {
    IssuerEntry {
        issuer: issuer.to_owned(),
        client_id: audience.to_owned(),
        expected_audience: audience.to_owned(),
        client_auth: ClientAuthEntry::Public,
        claim_mapping: ClaimMappingEntry::default(),
        group_role_map: HashMap::new(),
        default_roles: Vec::new(),
        principal_kind,
        jwks_ttl_secs: Some(300),
    }
}

/// The Keycloak workload issuer, principal-kind Workload (jwt-bearer issuance).
fn keycloak_workload_issuer() -> IssuerEntry {
    issuer_entry(
        &keycloak_issuer(),
        "wyrd-workload",
        IssuerTokenPolicy::Workload,
    )
}

/// Build an exact `CardRef` of `kind` and `name` at version `1.0.0` under a
/// fresh UUIDv7 Card UID, for a `[[workload_bindings]]` entry to name.
///
/// # Panics
/// Panics when `name` is not a valid Card name or the fresh UUIDv7 is not
/// accepted as a Card UID.
fn binding_card_ref(kind: CardKind, name: &str) -> CardRef {
    CardRef {
        kind,
        name: CardName::new(name).expect("card name is valid"),
        version: VersionBlock::parse("1.0.0").expect("version is valid"),
        uid: Some(CardUid::from_uuid(Uuid::now_v7()).expect("UUIDv7 is a Card UID")),
    }
}

/// Boot a config-driven replica of `base` trusting Keycloak with `bindings`.
///
/// A config binding names an existing active Service account, so a journey
/// seeds its accounts through `base` first; the replica then runs the
/// production boot path over the same Postgres.
///
/// # Panics
/// Panics when the replica fails to boot.
async fn config_replica(
    base: &WyrdTestServer,
    bindings: Vec<WorkloadBindingEntry>,
) -> WyrdTestServer {
    base.start_replica(
        WyrdTestServerBuilder::default()
            .with_trusted_issuer_configs(vec![keycloak_workload_issuer()])
            .with_workload_binding_configs(bindings),
    )
    .await
    .expect("server boots config-driven")
}

/// Decode an unverified JWT payload into a JSON value.
fn jwt_claims(jwt: &str) -> Value {
    let payload = jwt.split('.').nth(1).expect("jwt has a payload segment");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .expect("payload base64 decodes");
    serde_json::from_slice(&bytes).expect("payload is JSON")
}

/// POST a jwt-bearer assertion at `/auth/token` for the fixture tenant.
async fn post_jwt_bearer(srv: &WyrdTestServer, assertion: &str) -> axum::http::Response<Body> {
    post_jwt_bearer_for_tenant(srv, assertion, FIXTURE_TENANT_SLUG).await
}

/// POST a jwt-bearer assertion at `/auth/token` routed to an explicit tenant.
///
/// The host carries no tenant subdomain, so the route resolves the tenant from
/// the form's `tenant` slug. The isolation test drives the same assertion at
/// two distinct tenant slugs to prove binding resolution is tenant-scoped.
async fn post_jwt_bearer_for_tenant(
    srv: &WyrdTestServer,
    assertion: &str,
    tenant: &str,
) -> axum::http::Response<Body> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer")
        .append_pair("assertion", assertion)
        .append_pair("tenant", tenant)
        .finish();
    srv.oneshot(
        Request::builder()
            .method(Method::POST)
            .uri("/auth/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .expect("request builds"),
    )
    .await
    .expect("jwt-bearer call completes")
}

/// Register a fresh `probe` Service Card as `jwt` and return the HTTP status.
///
/// Card registration is a `card_write`-guarded Wyrd API write, so the status
/// is the server's own permission decision for the token: `201` when the
/// token carries `card_write`, `403` when it does not, and `401` when the token
/// no longer verifies.
///
/// # Panics
/// Panics when the request cannot be built or the route does not respond.
async fn card_write_status(srv: &WyrdTestServer, jwt: &str, label: &str) -> StatusCode {
    let name = format!("{label}-probe-{}", Uuid::new_v4().simple());
    let body = serde_json::json!({ "submissions": [{
        "apiVersion": "wyrd/v1", "kind": "Service",
        "metadata": { "name": name, "version": "1.0.0" },
        "spec": {},
        "artifacts": []
    }] });
    srv.oneshot_authenticated(
        jwt,
        Request::builder()
            .method(Method::POST)
            .uri(format!(
                "/v1/tenants/{}/cards",
                srv.pg_fixture().tenant_slug()
            ))
            .header(header::CONTENT_TYPE, "application/json")
            .header("Idempotency-Key", name)
            .body(Body::from(body.to_string()))
            .expect("probe registration request builds"),
    )
    .await
    .expect("probe registration responds")
    .status()
}

/// Exchange `subject_jwt` through a fresh `writer` actor into a delegated token.
///
/// Returns the delegated token and the actor. A delegating actor must present
/// a direct Service token bound to its root, so the actor exchanges its key
/// for its own fixture Card. The actor is unrestricted, not that Card
/// family's runtime account, so the helper records no runtime activity.
///
/// # Panics
/// Panics when bootstrap, rooted key exchange, or delegation fails.
async fn delegate_through_writer(
    srv: &WyrdTestServer,
    subject_jwt: &str,
    label: &str,
) -> (String, Bootstrap) {
    let actor = srv
        .bootstrap_service(&format!("{label}-actor"), &["editor"])
        .await
        .expect("actor bootstraps");
    let actor_jwt = srv
        .exchange_rooted(&actor)
        .await
        .expect("actor key exchanges for its root");
    let delegated = srv
        .delegate(subject_jwt, &actor_jwt, TokenAudience::Wyrd)
        .await
        .expect("delegation succeeds");
    (delegated, actor)
}

/// Drive a delegated token to a real authorized Wyrd API write.
///
/// `subject_jwt` is the token of a principal holding `writer`. A freshly
/// seeded `writer` service exchanges it as the RFC 8693 actor, then registers
/// a Card with the delegated token, which Wyrd authorizes only when
/// `card_write` survives the subject/actor intersection.
///
/// # Panics
/// Panics when bootstrap, exchange, or delegation fails, or the write is not
/// `201`.
async fn assert_v1_delegated_write_ok(srv: &WyrdTestServer, subject_jwt: &str, label: &str) {
    let (delegated, _) = delegate_through_writer(srv, subject_jwt, label).await;
    assert_eq!(
        card_write_status(srv, &delegated, label).await,
        StatusCode::CREATED,
        "{label}: the subject/actor intersection allows card_write"
    );
}

fn response_code(body: &Value) -> &str {
    body["code"].as_str().unwrap_or("")
}

// ─── Discovery smoke tests ────────────────────────────────────────────────────

#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn discovery_resolves_keycloak() {
    let fixture = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let meta = fixture.metadata();
    assert!(
        meta.authorization_endpoint()
            .as_str()
            .contains("openid-connect/auth"),
        "Keycloak authorization_endpoint: {}",
        meta.authorization_endpoint().as_str()
    );
    assert!(
        meta.token_endpoint()
            .is_some_and(|u| u.as_str().contains("openid-connect/token")),
        "Keycloak token_endpoint missing or unexpected"
    );
    assert!(
        meta.jwks_uri().as_str().contains("openid-connect/certs"),
        "Keycloak jwks_uri: {}",
        meta.jwks_uri().as_str()
    );
}

#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn discovery_resolves_dex() {
    let fixture = OidcIssuerFixture::connect(&dex_issuer()).await;
    let meta = fixture.metadata();
    assert!(
        meta.jwks_uri().as_str().contains("/keys"),
        "Dex jwks_uri: {}",
        meta.jwks_uri().as_str()
    );
}

// ─── Trust/validation matrix: parameterized across Keycloak and Dex ───────────

/// Config-only trust/validation surface, run against either provider:
///   1. discovery resolves the provider,
///   2. JWKS is reachable,
///   3. the issuer boots through the production `ConfigFileIssuerResolver` +
///      OIDC discovery into the verifier's trust registry (fails closed if
///      discovery is unreachable), with `jwks_uri` filled from discovery.
///
/// This proves the OIDC trust/discovery/JWKS layer is spec-compliant and not
/// Keycloak-coupled. Dex participates here (validation only); it cannot mint
/// `client_credentials` tokens, so it never drives the workload issuance journey.
async fn assert_config_driven_trust_layer(issuer: &str, audience: &str) {
    let fixture = OidcIssuerFixture::connect(issuer).await;
    let jwks = reqwest::get(fixture.metadata().jwks_uri().url().clone())
        .await
        .expect("JWKS fetch succeeds");
    assert!(jwks.status().is_success(), "{issuer}: JWKS reachable");
    let body: Value = jwks.json().await.expect("JWKS is JSON");
    assert!(
        body["keys"].as_array().is_some(),
        "{issuer}: JWKS exposes a 'keys' array"
    );

    let srv = WyrdTestServerBuilder::default()
        .with_trusted_issuer_configs(vec![issuer_entry(
            issuer,
            audience,
            IssuerTokenPolicy::Workload,
        )])
        .start_in_process()
        .await
        .expect("server boots through config-driven issuer discovery");

    let tenant_id = srv.data_tenant_id();
    let resolver = srv
        .state()
        .auth
        .trusted_issuer_resolver
        .as_ref()
        .expect("config seam populated the trusted-issuer resolver");
    let key = IssuerUrl::new(issuer.to_owned()).expect("issuer URL is a valid issuer");
    let issuers = resolver
        .trusted_issuers(&tenant_id)
        .await
        .expect("issuer resolution from Postgres succeeds");
    let entry = issuers
        .iter()
        .find(|candidate| candidate.issuer == key)
        .expect("issuer resolves under the implicit tenant (F02 keying)");
    assert!(
        entry.jwks_uri.as_str().starts_with("http"),
        "{issuer}: jwks_uri filled from discovery, got {}",
        entry.jwks_uri
    );
}

#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn trust_layer_config_driven_keycloak() {
    Box::pin(assert_config_driven_trust_layer(
        &keycloak_issuer(),
        "wyrd-workload",
    ))
    .await;
}

#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn trust_layer_config_driven_dex() {
    Box::pin(assert_config_driven_trust_layer(
        &dex_issuer(),
        "wyrd-server",
    ))
    .await;
}

// ─── Workload token claims (Keycloak) ─────────────────────────────────────────

/// The Keycloak `client_credentials` token carries the expected issuer and
/// audience claims the jwt-bearer route verifies — asserted standalone so a
/// failing journey has a clear root cause.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn workload_token_keycloak_claims() {
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let raw_token = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    assert!(!raw_token.is_empty(), "workload token is non-empty");
    assert_eq!(
        raw_token.split('.').count(),
        3,
        "workload token has 3 JWT segments"
    );

    let claims = jwt_claims(&raw_token);
    assert_eq!(
        claims["iss"].as_str().unwrap_or(""),
        keycloak_issuer().trim_end_matches('/'),
        "issuer matches Keycloak realm"
    );
    let aud = &claims["aud"];
    let has_aud = aud.as_str() == Some("wyrd-workload")
        || aud
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "wyrd-workload"));
    assert!(
        has_aud,
        "workload token aud contains 'wyrd-workload': {aud}"
    );
}

/// A workload token must NOT carry an unrelated audience.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn workload_token_wrong_aud_absent_keycloak() {
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let raw_token = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    let claims = jwt_claims(&raw_token);
    let aud = &claims["aud"];
    let has_wrong = aud.as_str() == Some("wrong-audience")
        || aud
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "wrong-audience"));
    assert!(
        !has_wrong,
        "workload token must NOT contain 'wrong-audience' in aud: {aud}"
    );
}

// ─── Workload jwt-bearer journey (Keycloak only) ──────────────────────────────

/// Full config-driven workload journey:
///   1. Keycloak mints a `client_credentials` token (foreign OIDC JWT).
///   2. The bound Service's family runtime account is seeded, then
///      config-driven boot trusts the issuer and binds `(issuer, subject)` →
///      that account with the Service as its default root.
///   3. `POST /auth/token {jwt-bearer}` exchanges the assertion for a Wyrd
///      Service token.
///   4. The Service token delegates and reaches a real `/v1/tenants/{tenantKey}/cards` `200`.
///
/// # Panics
/// Panics when the Keycloak token has no `sub`, the server fails to boot or
/// seed the bound principal, the jwt-bearer exchange is not `200`, the grant
/// omits `access_token` or issues a refresh token, or the delegated
/// write does not return `201`.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn workload_jwt_bearer_journey_keycloak() {
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let assertion = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    let subject = jwt_claims(&assertion)["sub"]
        .as_str()
        .expect("workload token carries a subject")
        .to_owned();

    let card_ref = binding_card_ref(CardKind::Service, "wyrd-workload-sa");

    // Seed the bound family account and its Service. It holds writer so the
    // minted workload token can be the terminal's subject.
    let base = WyrdTestServer::start_in_process()
        .await
        .expect("base server starts");
    let principal = base
        .seed_card_principal(&card_ref, &["editor"])
        .await
        .expect("workload principal seeds");
    let srv = config_replica(
        &base,
        vec![machine_binding(
            &subject,
            Some("wyrd-workload"),
            principal,
            card_ref.uid.clone(),
        )],
    )
    .await;

    let resp = post_jwt_bearer(&srv, &assertion).await;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "bound workload jwt-bearer exchange returns 200: {}",
        resp.status()
    );
    let bytes = to_bytes(resp.into_body(), 65_536)
        .await
        .expect("token body reads");
    let token_body: Value = serde_json::from_slice(&bytes).expect("token response is JSON");
    let wyrd_token = token_body["access_token"]
        .as_str()
        .expect("access_token present");
    // A workload renews by re-presenting its platform assertion, so the grant
    // hands back nothing to rotate.
    assert!(
        token_body.get("refresh_token").is_none_or(Value::is_null),
        "a workload grant issues no refresh token: {token_body}"
    );

    assert_v1_delegated_write_ok(&srv, wyrd_token, "workload").await;
}

/// An unbound subject (issuer trusted, no matching binding) is refused by
/// the jwt-bearer route as `400 invalid_grant` without a token.
///
/// # Panics
/// Panics when the Keycloak workload token cannot be obtained, the base server
/// does not start, the other-subject account does not bootstrap, or the
/// exchange is not refused as `400 invalid_grant` without a token.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn workload_jwt_bearer_unbound_subject_returns_404_keycloak() {
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let assertion = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;

    // Registry is populated but bound to a different subject, so the live
    // subject misses the lookup → principal-not-found.
    let base = WyrdTestServer::start_in_process()
        .await
        .expect("base server starts");
    let other = base
        .bootstrap_service("unbound-sa", &[])
        .await
        .expect("bound account bootstraps");
    let srv = config_replica(
        &base,
        vec![machine_binding(
            "system:serviceaccount:unbound:other",
            Some("wyrd-workload"),
            other.id(),
            None,
        )],
    )
    .await;

    assert_jwt_bearer_refused(
        post_jwt_bearer(&srv, &assertion).await,
        "unbound workload subject",
    )
    .await;
}

/// The tenant's machine principals that record runtime activity, sorted.
///
/// Activity is written only by a qualifying API-key or workload `jwt-bearer`
/// exchange of a family account at a validated root, so naming the exact set
/// — not a bare count — is what proves an excluded path recorded nothing: a
/// grant that wrongly activated would add an id the caller never exchanged
/// for.
///
/// # Panics
/// Panics when the tenant connection or the query fails.
async fn activated_principals(srv: &WyrdTestServer) -> Vec<Uuid> {
    let mut conn = srv
        .tenant_conn_for(srv.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let mut ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT DISTINCT principal_id FROM wyrd.workload_activity")
            .fetch_all(&mut **conn.transaction())
            .await
            .expect("activity ids read");
    conn.commit().await.expect("assertion transaction commits");
    ids.sort_unstable();
    ids
}

/// Register an empty Service `name` at 1.0.0 through the public route.
///
/// Registration creates no principal; returns the Service's registered UID.
///
/// # Panics
/// Panics when the route fails to respond, refuses the Card, or returns no UID.
async fn declare_service(srv: &WyrdTestServer, jwt: &str, name: &str) -> Uuid {
    let body = serde_json::json!({ "submissions": [{
        "apiVersion": "wyrd/v1", "kind": "Service",
        "metadata": { "name": name, "version": "1.0.0" },
        "spec": {},
        "artifacts": []
    }] });
    let response = srv
        .oneshot_authenticated(
            jwt,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/tenants/test-tenant-1/cards")
                .header(header::CONTENT_TYPE, "application/json")
                .header("Idempotency-Key", format!("{name}-registration"))
                .body(Body::from(body.to_string()))
                .expect("registration request builds"),
        )
        .await
        .expect("registration responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65_536)
        .await
        .expect("registration body reads");
    let body: Value = serde_json::from_slice(&bytes).expect("registration body is JSON");
    assert_eq!(status, StatusCode::CREATED, "{body}");
    uuid::Uuid::parse_str(
        body["outcomes"][0]["card_ref"]["uid"]
            .as_str()
            .expect("Service outcome UID exists"),
    )
    .expect("Service UID parses")
}

/// The last qualifying exchange of any account at the exact root `owner`.
///
/// # Panics
/// Panics when the read fails.
async fn owner_last_authenticated(srv: &WyrdTestServer, owner: Uuid) -> Option<DateTime<Utc>> {
    let mut conn = srv
        .tenant_conn_for(srv.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let seen = sqlx::query_scalar(
        "SELECT max(last_authenticated_at) FROM wyrd.workload_activity \
          WHERE workload_card_uid = $1",
    )
    .bind(owner)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("owner principal reads");
    conn.commit().await.expect("assertion transaction commits");
    seen
}

/// A configured workload `jwt-bearer` exchange activates only its exact owner.
///
/// Registers the bound Service and an unbound sibling Service, binds the live
/// Keycloak workload subject to the bound family's runtime account with the
/// bound Service as default root, and exchanges the real assertion
/// twice. The first exchange activates exactly the bound owner; the second,
/// re-presenting the platform assertion as a workload does to renew, renews
/// that one timestamp. The sibling owner is never touched.
///
/// # Panics
/// Panics when the server fails to boot, a registration or exchange fails, or
/// an activity expectation does not hold.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn workload_jwt_bearer_activates_only_its_exact_owner_keycloak() {
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let assertion = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    let subject = jwt_claims(&assertion)["sub"]
        .as_str()
        .expect("workload token carries a subject")
        .to_owned();
    let base = WyrdTestServer::start_in_process()
        .await
        .expect("base server starts");
    let Bootstrap::User { jwt, .. } = base
        .bootstrap_user("workload-live-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let bound = declare_service(&base, &jwt, "wyrd-workload-live").await;
    let sibling = declare_service(&base, &jwt, "wyrd-workload-sibling").await;
    let bound_ref = CardRef {
        uid: Some(CardUid::from_uuid(bound).expect("registered UID is a Card UID")),
        ..binding_card_ref(CardKind::Service, "wyrd-workload-live")
    };
    let account = base
        .credential_registered_service(&bound_ref, &[])
        .await
        .expect("the family runtime account seeds");
    let srv = config_replica(
        &base,
        vec![machine_binding(
            &subject,
            Some("wyrd-workload"),
            account.id(),
            bound_ref.uid.clone(),
        )],
    )
    .await;
    assert_eq!(owner_last_authenticated(&srv, bound).await, None);

    let first = post_jwt_bearer(&srv, &assertion).await;
    assert_eq!(first.status(), StatusCode::OK, "first workload exchange");
    let activated = owner_last_authenticated(&srv, bound)
        .await
        .expect("the workload exchange activates its exact owner");
    assert_eq!(owner_last_authenticated(&srv, sibling).await, None);

    let renewal = post_jwt_bearer(&srv, &assertion).await;
    assert_eq!(
        renewal.status(),
        StatusCode::OK,
        "renewal workload exchange"
    );
    let renewed = owner_last_authenticated(&srv, bound)
        .await
        .expect("renewal keeps activity");
    assert!(
        renewed >= activated,
        "renewal never moves activity backward"
    );
    assert_eq!(
        owner_last_authenticated(&srv, sibling).await,
        None,
        "the sibling owner is never activated"
    );
}

// ─── TTL expiry journey ───────────────────────────────────────────────────────

/// Mint a short-lived access token, reach a real `/v1/tenants/{tenantKey}/cards` `200`, sleep
/// past `exp`, then assert the same token is rejected `401` on `/v1`.
///
/// # Panics
/// Panics when the server, service bootstrap, or key exchange fails, when the
/// fresh token does not reach `200`, or when the expired token is not rejected
/// with `401`.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn ttl_expiry_journey() {
    let srv = WyrdTestServerBuilder::default()
        .with_access_ttl(ChronoDuration::seconds(2))
        .with_auth_verify_settings(WyrdAuthVerifySettings {
            allowed_clock_skew: StdDuration::ZERO,
        })
        .start_in_process()
        .await
        .expect("test server starts");

    let principal = srv
        .bootstrap_service("ttl-svc", &["editor"])
        .await
        .expect("service bootstraps");
    let api_key = principal
        .api_key()
        .expect("machine principal has api key")
        .clone();
    let access_token = srv
        .exchange_api_key(&api_key)
        .await
        .expect("api key exchange succeeds");

    // Valid before expiry → real authenticated /v1 200.
    assert_v1_delegated_write_ok(&srv, &access_token, "ttl").await;

    // Sleep past access_ttl (2s) with margin for second-granular `exp`.
    tokio::time::sleep(StdDuration::from_secs(3)).await;

    // Expired token is rejected on /v1 (verify fails before the delegation guard).
    assert_eq!(
        card_write_status(&srv, &access_token, "ttl-after").await,
        StatusCode::UNAUTHORIZED,
        "expired token rejected on /v1"
    );
}

// ─── Revocation journey ───────────────────────────────────────────────────────

/// Mint a token, reach a real `/v1/tenants/{tenantKey}/cards` `200`, revoke the principal via
/// admin, and show revocation governs issuance and current authority: the
/// principal's durable key can no longer exchange, and the token it already
/// holds is refused at its next request.
///
/// # Panics
/// Panics when bootstrap or key exchange fails, the revoke `POST` does not
/// succeed, the revoked key can still exchange, or the pre-revocation token
/// is not refused with `401`.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn revocation_journey() {
    let srv = WyrdTestServerBuilder::default()
        .start_in_process()
        .await
        .expect("test server starts");

    let admin = srv
        .bootstrap_service("revoke-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let admin_key = admin.api_key().expect("admin has api key").clone();
    let admin_token = srv
        .exchange_api_key(&admin_key)
        .await
        .expect("admin api key exchange succeeds");

    let target = srv
        .bootstrap_service("revoke-target", &["editor"])
        .await
        .expect("target bootstraps");
    let target_key = target.api_key().expect("target has api key").clone();
    let target_token = srv
        .exchange_api_key(&target_key)
        .await
        .expect("target api key exchange succeeds");

    // Valid before revocation → real authenticated /v1 200.
    assert_v1_delegated_write_ok(&srv, &target_token, "revoke").await;

    // Admin revokes the target principal, naming its kind and the reason.
    let revoke_resp = srv
        .oneshot_authenticated(
            &admin_token,
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/principals/{}/revoke",
                    target.id()
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "principal_kind": "service",
                        "reason": "credential believed compromised"
                    })
                    .to_string(),
                ))
                .expect("revoke request builds"),
        )
        .await
        .expect("revoke call completes");
    assert!(
        revoke_resp.status().is_success(),
        "revocation POST succeeds: {}",
        revoke_resp.status()
    );

    // The suspended principal's key mints nothing new.
    assert!(
        srv.exchange_api_key(&target_key).await.is_err(),
        "a revoked principal cannot exchange its key again"
    );

    // The token minted before revocation spends the account's current
    // authority, so the revoked account is refused once the change propagates.
    assert_eq!(
        within_propagation(&StatusCode::UNAUTHORIZED, || card_write_status(
            &srv,
            &target_token,
            "revoke-window"
        ))
        .await,
        StatusCode::UNAUTHORIZED,
        "a revoked account's earlier token is refused"
    );
}

/// Non-admin cannot revoke a principal — must return 403.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn revocation_requires_admin_permission() {
    let srv = WyrdTestServerBuilder::default()
        .start_in_process()
        .await
        .expect("test server starts");

    let caller = srv
        .bootstrap_service("revoke-nonadmin", &[])
        .await
        .expect("caller bootstraps");
    let caller_key = caller.api_key().expect("has api key").clone();
    let caller_token = srv
        .exchange_api_key(&caller_key)
        .await
        .expect("caller exchange succeeds");

    let target = srv
        .bootstrap_service("revoke-target-2", &[])
        .await
        .expect("target bootstraps");

    let resp = srv
        .oneshot_authenticated(
            &caller_token,
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/principals/{}/revoke",
                    target.id()
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "principal_kind": "service",
                        "reason": "unauthorized attempt"
                    })
                    .to_string(),
                ))
                .expect("request builds"),
        )
        .await
        .expect("call completes");
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "non-admin revoke attempt returns 403: {}",
        resp.status()
    );
}

// ─── Service-account issuer full chain ────────────────────────────────────────

/// Full-chain API-key journey with a **service-account** issuer:
///   1. Admin SA (`admin`) bootstrapped via harness SQL.
///   2. Target SA bootstrapped via harness SQL (the key is issued for it).
///   3. Admin key → `POST /auth/token` → access token.
///   4. `POST /v1/tenants/{tenantKey}/principals/{target}/credentials` authenticated as the admin
///      SA; the credential's issuing attribution is a service account, not a
///      user.
///   5. Issued key → `POST /auth/token` → access token.
///   6. `assert_v1_delegated_write_ok` → `POST /v1/tenants/{tenantKey}/cards 201`.
///
/// # Panics
/// Panics when bootstrap or either key exchange fails, credential issuance
/// does not return `200` with a non-nil id, or the issued key's token does
/// not reach `/v1/tenants/{tenantKey}/cards` `200`.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn service_account_issuer_full_chain() {
    let srv = WyrdTestServerBuilder::default()
        .start_in_process()
        .await
        .expect("test server starts");

    // Admin service account: holds admin so it has key-issuance permission.
    let admin = srv
        .bootstrap_service("sa-chain-admin", &["admin"])
        .await
        .expect("admin service account bootstraps");
    let admin_key = admin.api_key().expect("admin has api key").clone();

    // Exchange admin API key → access token (principal is the SA, not a user).
    let admin_token = srv
        .exchange_api_key(&admin_key)
        .await
        .expect("admin api key exchange succeeds");

    // Target service account the credential is issued for. Holds writer so
    // the issued token can later be the terminal's subject.
    let target = srv
        .bootstrap_service("sa-chain-target", &["editor"])
        .await
        .expect("target service account bootstraps");

    // Issue an additional credential as the admin SA: the issuing attribution
    // is a service account, not a user.
    let issue_resp = srv
        .oneshot_authenticated(
            &admin_token,
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/principals/{}/credentials",
                    target.id()
                ))
                .body(Body::empty())
                .expect("credential request builds"),
        )
        .await
        .expect("credential issuance completes");
    assert_eq!(
        issue_resp.status(),
        StatusCode::OK,
        "service-account issuer: credential issuance returns 200, got {}",
        issue_resp.status()
    );
    let issue_bytes = to_bytes(issue_resp.into_body(), 65_536)
        .await
        .expect("credential body reads");
    let issue_body: IssuedCredential =
        serde_json::from_slice(&issue_bytes).expect("credential response is valid JSON");
    assert!(!issue_body.id.is_nil(), "issued credential has an id");

    // Exchange the issued key → access token.
    let issued_secret = SecretString::from(issue_body.credential.expose().to_owned());
    let issued_token = srv
        .exchange_api_key(&issued_secret)
        .await
        .expect("issued key exchange succeeds");

    // Terminal: /v1/tenants/{tenantKey}/cards 200 — proves the issued token is valid and the
    // full chain succeeds with a service-account issuer.
    assert_v1_delegated_write_ok(&srv, &issued_token, "sa-chain").await;
}

// ─── Human OIDC login journey (Keycloak) ──────────────────────────────────────

/// Host every human journey's requests arrive at, sent as
/// `X-Forwarded-Host` as a proxy in front of the server would; it never
/// moves the server's origin.
const PUBLIC_HOST: &str = "test-tenant-1.wyrd.test";

/// The lane's `WYRD_PUBLIC_URL`; the server derives the tenant connection
/// callback `{origin}/auth/callback` from it, which the Keycloak fixture
/// clients register.
const PUBLIC_ORIGIN: &str = "http://test-tenant-1.wyrd.test";

/// The public PKCE Keycloak client human journeys sign in through.
const PUBLIC_HUMAN_CLIENT: &str = "wyrd-human";

/// The confidential Keycloak client the rotation journey authenticates to
/// with `SecretPost`, and its fixture secret.
const CONFIDENTIAL_HUMAN_CLIENT: &str = "wyrd-human-confidential";
/// The fixture secret Keycloak registers for [`CONFIDENTIAL_HUMAN_CLIENT`].
const CONFIDENTIAL_HUMAN_SECRET: &str = "wyrd-human-confidential-secret";

/// The group map every human journey grants through: the realm's
/// `wyrd-admins` group confers `writer`, so alice can be a delegation subject.
fn admins_write() -> HashMap<String, Vec<String>> {
    HashMap::from([("wyrd-admins".to_owned(), vec!["editor".to_owned()])])
}

/// A tenant administrator's access token and its recovery API key.
struct TenantAdmin {
    /// Bearer access token presented on every connection administration call.
    token: String,
    /// The admin's own API key; activation presents it as the recovery key.
    api_key: SecretString,
    /// Route key of the admin's tenant, whose `/v1/tenants/{slug}` mount its
    /// token is bound to.
    slug: String,
}

impl TenantAdmin {
    /// `route`, one of the fixture tenant's connection routes, under this
    /// admin's own tenant mount.
    fn at(&self, route: &str) -> String {
        route.replacen(
            "/v1/tenants/test-tenant-1/",
            &format!("/v1/tenants/{}/", self.slug),
            1,
        )
    }
}

/// Bootstrap a built-in `admin` service principal in `tenant` and exchange its
/// key: the principal that holds `identity_connections:write` and whose key
/// doubles as the activation recovery key.
///
/// # Panics
/// Panics when the bootstrap or exchange fails.
async fn tenant_admin(srv: &WyrdTestServer, tenant: DataTenantId, name: &str) -> TenantAdmin {
    let admin = srv
        .bootstrap_service_in_tenant(tenant, name, &["admin"])
        .await
        .expect("tenant admin bootstraps");
    let api_key = admin.api_key().expect("admin has an api key").clone();
    let token = srv
        .exchange_api_key(&api_key)
        .await
        .expect("admin api key exchanges");
    let slug = sqlx::query_scalar("SELECT slug FROM platform.tenants WHERE data_tenant_id = $1")
        .bind(tenant.as_uuid())
        .fetch_one(
            &srv.pg_fixture()
                .superuser_pool()
                .expect("superuser pool opens"),
        )
        .await
        .expect("the tenant's slug reads");
    TenantAdmin {
        token,
        api_key,
        slug,
    }
}

/// Call one authenticated JSON route at [`PUBLIC_HOST`] and read its status
/// and body.
///
/// # Panics
/// Panics when the request cannot be built or the router fails.
async fn call_json(
    srv: &WyrdTestServer,
    token: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("x-forwarded-host", PUBLIC_HOST);
    let body = match body {
        Some(body) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = srv
        .oneshot_authenticated(token, request.body(body).expect("request builds"))
        .await
        .expect("route responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 262_144)
        .await
        .expect("body reads");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A `ConnectionInput` body for the Keycloak realm.
fn connection_input(
    client_id: &str,
    client_auth: &str,
    client_secret: Option<&str>,
    expected_revision: Option<u64>,
) -> Value {
    serde_json::json!({
        "issuer": keycloak_issuer(),
        "client_id": client_id,
        "client_auth": client_auth,
        "client_secret": client_secret,
        "claim_mapping": { "subject": "sub", "email": "email", "groups": "groups" },
        "group_role_map": admins_write(),
        "expected_revision": expected_revision,
    })
}

/// Stage, test, and activate one Keycloak connection for `admin`'s tenant
/// through the served connection API, returning the Active view.
///
/// Any existing candidate is replaced at its current revision.
///
/// # Panics
/// Panics when any step does not return `200`.
async fn activate_keycloak_connection(
    srv: &WyrdTestServer,
    admin: &TenantAdmin,
    client_id: &str,
    client_auth: &str,
    client_secret: Option<&str>,
) -> Value {
    activate_connection(
        srv,
        admin,
        connection_input(client_id, client_auth, client_secret, None),
    )
    .await
}

/// Stage `input` as the candidate (at the current candidate revision, if
/// any), test it through one real sign-in, and activate it, returning the
/// Active view.
///
/// # Panics
/// Panics when any step does not return `200`.
async fn activate_connection(srv: &WyrdTestServer, admin: &TenantAdmin, mut input: Value) -> Value {
    let (_, listed) = call_json(srv, &admin.token, Method::GET, &admin.at(CONNECTIONS), None).await;
    input["expected_revision"] = listed["candidate"]["revision"].clone();
    let (status, candidate) = call_json(
        srv,
        &admin.token,
        Method::PUT,
        &admin.at(CANDIDATE),
        Some(input),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "candidate stages: {candidate}");
    let revision = candidate["revision"].as_u64().expect("candidate revision");
    let (status, begun) = begin_test(srv, &admin.token, &admin.at(CANDIDATE_TEST), revision).await;
    assert_eq!(status, StatusCode::OK, "candidate test begins: {begun}");
    assert_test_completion(&finish_test_sign_in(srv, &begun).await);
    let (status, active) = call_json(
        srv,
        &admin.token,
        Method::POST,
        &admin.at(CANDIDATE_ACTIVATE),
        Some(activation(revision, &admin.api_key)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "candidate activates: {active}");
    assert_eq!(active["state"], "Active");
    active
}

/// `POST` the candidate test `route` for `revision` as `token`, returning the
/// status and body; a begun test's body carries only the provider
/// authorization URL.
async fn begin_test(
    srv: &WyrdTestServer,
    token: &str,
    route: &str,
    revision: u64,
) -> (StatusCode, Value) {
    call_json(
        srv,
        token,
        Method::POST,
        route,
        Some(serde_json::json!({ "expected_revision": revision })),
    )
    .await
}

/// Complete a begun candidate test as a browser would: sign Keycloak's
/// `alice` in at the returned authorization URL (a mock provider redirects
/// at once), then present every parameter of the provider's return —
/// `code`, `state`, and any `iss` — to the common callback.
///
/// # Panics
/// Panics when the body carries no authorization URL or the provider
/// sign-in does not return to the deployment callback.
async fn finish_test_sign_in(srv: &WyrdTestServer, begun: &Value) -> CallbackReply {
    let authorization_url: Url = begun["authorization_url"]
        .as_str()
        .unwrap_or_else(|| panic!("a begun test returns an authorization URL: {begun}"))
        .parse()
        .expect("authorization URL parses");
    let returned = provider_sign_in(
        &authorization_url,
        "alice",
        "alice-password",
        &format!("{PUBLIC_ORIGIN}/auth/callback"),
    )
    .await;
    let params: Vec<(String, String)> = returned.query_pairs().into_owned().collect();
    let params: Vec<(&str, &str)> = params
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    callback_reply_with(srv, &params, None, None).await
}

/// Assert a candidate test sign-in completed: `200` with the static test
/// page, which carries no token.
///
/// # Panics
/// Panics when the reply differs.
fn assert_test_completion(reply: &CallbackReply) {
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "the test sign-in completes: {}",
        reply.body
    );
    assert!(
        reply.body.contains("Connection test complete"),
        "{}",
        reply.body
    );
    for leaked in ["access_token", "refresh_token"] {
        assert!(
            !reply.body.contains(leaked),
            "the test page carries no {leaked}"
        );
    }
}

/// A `ConnectionActivate` body.
fn activation(revision: u64, recovery_key: &SecretString) -> Value {
    serde_json::json!({
        "expected_revision": revision,
        "recovery_api_key": recovery_key.expose_secret(),
    })
}

/// Tenant connection administration routes.
const CONNECTIONS: &str = "/v1/tenants/test-tenant-1/identity/oidc/connections";
/// Stage or replace the tenant's Candidate connection.
const CANDIDATE: &str = "/v1/tenants/test-tenant-1/identity/oidc/candidate";
/// Check the Candidate's provider and begin its test sign-in.
const CANDIDATE_TEST: &str = "/v1/tenants/test-tenant-1/identity/oidc/candidate/test";
/// Promote the Tested Candidate to Active.
const CANDIDATE_ACTIVATE: &str = "/v1/tenants/test-tenant-1/identity/oidc/candidate/activate";
/// Deactivate the tenant's Active connection.
const ACTIVE_DEACTIVATE: &str = "/v1/tenants/test-tenant-1/identity/oidc/active/deactivate";

/// Start a human journey server whose fixture tenant has an Active public
/// Keycloak connection granting `writer` through `wyrd-admins`.
///
/// # Panics
/// Panics when the server or the connection setup fails.
async fn human_server() -> WyrdTestServer {
    let srv = WyrdTestServerBuilder::default()
        .start_in_process()
        .await
        .expect("test server starts");
    let admin = tenant_admin(&srv, srv.data_tenant_id(), "human-connection-admin").await;
    activate_keycloak_connection(&srv, &admin, PUBLIC_HUMAN_CLIENT, "Public", None).await;
    srv
}

/// The name of the short-lived login-transaction cookie
/// `POST /auth/browser/login` sets and the common callback requires.
const LOGIN_COOKIE: &str = "wyrd_login";

/// The `Set-Cookie` values of `headers`.
fn set_cookies(headers: &header::HeaderMap) -> Vec<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
        .collect()
}

/// The `name=value` pair of the cookie `name` that `cookies` set to a
/// non-empty value, if any.
fn cookie_set(cookies: &[String], name: &str) -> Option<String> {
    cookies.iter().find_map(|cookie| {
        let pair = cookie.split(';').next()?.trim();
        let value = pair.strip_prefix(name)?.strip_prefix('=')?;
        (!value.is_empty()).then(|| pair.to_owned())
    })
}

/// Whether `cookies` clear the cookie `name` (`Max-Age=0`, empty value).
fn cookie_cleared(cookies: &[String], name: &str) -> bool {
    cookies
        .iter()
        .any(|cookie| cookie.starts_with(&format!("{name}=;")) && cookie.contains("Max-Age=0"))
}

/// `POST /auth/browser/login` for `tenant_slug` from the deployment's own
/// origin at [`PUBLIC_HOST`], as the UI's server does for a browser; returns
/// the status, the `Set-Cookie` values, and the JSON body.
///
/// # Panics
/// Panics when the request cannot be built or the router fails.
async fn browser_login_request(
    srv: &WyrdTestServer,
    tenant_slug: &str,
) -> (StatusCode, Vec<String>, Value) {
    let response = srv
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/auth/browser/login")
                .header("x-forwarded-host", PUBLIC_HOST)
                .header(header::ORIGIN, PUBLIC_ORIGIN)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "tenant": tenant_slug }).to_string(),
                ))
                .expect("browser login request builds"),
        )
        .await
        .expect("auth call completes");
    let status = response.status();
    let cookies = set_cookies(response.headers());
    let bytes = to_bytes(response.into_body(), 65_536)
        .await
        .expect("browser login body reads");
    (
        status,
        cookies,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A begun browser sign-in: the provider authorization URL and the value of
/// the login-transaction cookie bound to it.
struct BegunBrowserLogin {
    /// The provider authorization URL carrying Wyrd's own state, nonce, and
    /// PKCE challenge.
    authorization_url: Url,
    /// The `wyrd_login` cookie value; only the browser presenting it can
    /// complete the sign-in.
    binding: String,
}

/// Begin a browser sign-in for `tenant_slug` and read its provider URL and
/// login-transaction cookie.
///
/// # Panics
/// Panics when the sign-in is refused, sets no login cookie, or returns no
/// authorization URL.
async fn begin_browser_login(srv: &WyrdTestServer, tenant_slug: &str) -> BegunBrowserLogin {
    let (status, cookies, body) = browser_login_request(srv, tenant_slug).await;
    assert_eq!(status, StatusCode::OK, "the browser login begins: {body}");
    let binding = cookie_set(&cookies, LOGIN_COOKIE)
        .and_then(|pair| pair.split_once('=').map(|(_, value)| value.to_owned()))
        .unwrap_or_else(|| panic!("the login sets {LOGIN_COOKIE}: {cookies:?}"));
    let authorization_url = body["authorization_url"]
        .as_str()
        .unwrap_or_else(|| panic!("the login returns an authorization URL: {body}"))
        .parse()
        .expect("authorization URL parses");
    BegunBrowserLogin {
        authorization_url,
        binding,
    }
}

/// Begin a browser sign-in for the fixture tenant and return the stable
/// error code it was refused with; a refusal sets no cookie.
///
/// # Panics
/// Panics when the sign-in begins or the refusal sets a cookie.
async fn login_refusal(srv: &WyrdTestServer) -> String {
    let (status, cookies, body) = browser_login_request(srv, FIXTURE_TENANT_SLUG).await;
    assert!(
        status.is_client_error() || status.is_server_error(),
        "{body}"
    );
    assert!(
        cookies.is_empty(),
        "a refused login sets no cookie: {cookies:?}"
    );
    body["code"].as_str().unwrap_or_default().to_owned()
}

/// Sign `username` in at `keycloak` as `client_id` for the provider
/// authorization URL Wyrd issued, returning the provider's redirect back to
/// the deployment callback.
///
/// The Keycloak fixture rebuilds the request from Wyrd's own state, nonce,
/// and PKCE challenge, so the sign-in also proves `client_id` is the client
/// the tenant's connection names.
///
/// # Panics
/// Panics when the URL lacks those parameters, the sign-in fails, or the
/// provider echoes a different state.
async fn keycloak_sign_in(
    keycloak: &OidcIssuerFixture,
    authorization_url: &Url,
    client_id: &str,
    username: &str,
    password: &str,
) -> wyrd_testing::LoginResult {
    let query = |name: &str| {
        authorization_url
            .query_pairs()
            .find(|(key, _)| key == name)
            .map_or_else(
                || panic!("the provider redirect carries {name}: {authorization_url}"),
                |(_, value)| value.into_owned(),
            )
    };
    let (code_challenge, nonce, state) = (query("code_challenge"), query("nonce"), query("state"));
    let redirect_uri: Url = format!("{PUBLIC_ORIGIN}/auth/callback")
        .parse()
        .expect("redirect URI parses");
    let login = keycloak
        .human_login(
            client_id,
            username,
            password,
            &redirect_uri,
            &state,
            &code_challenge,
            &nonce,
        )
        .await;
    assert!(
        !login.code.is_empty(),
        "Keycloak returned an authorization code"
    );
    assert_eq!(login.state, state, "state echoed back correctly");
    login
}

/// A provider's redirect back to Wyrd for one begun browser sign-in.
struct ProviderReturn {
    /// The tenant route key the sign-in began for.
    tenant: String,
    /// The authorization code the provider issued.
    code: String,
    /// The state the provider echoed; it names the login-state row.
    state: String,
    /// The RFC 9207 issuer the provider returned, forwarded to the callback
    /// exactly as a browser following the redirect would.
    iss: Option<String>,
    /// The browser's `wyrd_login` cookie value bound to the login.
    binding: String,
}

/// Begin a browser sign-in for `tenant_slug` and authenticate `username` at
/// `keycloak`, returning the provider's redirect back to Wyrd.
///
/// `POST /auth/browser/login` returns the provider URL with Wyrd's own PKCE
/// challenge, nonce, and state and sets the login-transaction cookie; the
/// Keycloak fixture submits the real HTML login form. Nothing is exchanged
/// yet, so a journey can change the tenant's connection between provider
/// authentication and the callback.
///
/// # Panics
/// Panics when the sign-in does not begin or the provider sign-in fails.
async fn authorization_code_for(
    srv: &WyrdTestServer,
    tenant_slug: &str,
    keycloak: &OidcIssuerFixture,
    client_id: &str,
    username: &str,
    password: &str,
) -> ProviderReturn {
    let begun = begin_browser_login(srv, tenant_slug).await;
    let login = keycloak_sign_in(
        keycloak,
        &begun.authorization_url,
        client_id,
        username,
        password,
    )
    .await;
    ProviderReturn {
        tenant: tenant_slug.to_owned(),
        code: login.code,
        state: login.state,
        iss: login.iss,
        binding: begun.binding,
    }
}

/// [`authorization_code_for`] the fixture tenant.
async fn authorization_code(
    srv: &WyrdTestServer,
    keycloak: &OidcIssuerFixture,
    client_id: &str,
    username: &str,
    password: &str,
) -> ProviderReturn {
    authorization_code_for(
        srv,
        FIXTURE_TENANT_SLUG,
        keycloak,
        client_id,
        username,
        password,
    )
    .await
}

/// The raw reply of the common callback.
struct CallbackReply {
    /// Response status.
    status: StatusCode,
    /// `Location` header, when present.
    location: Option<String>,
    /// Every `Set-Cookie` value.
    cookies: Vec<String>,
    /// Response body as text.
    body: String,
}

impl CallbackReply {
    /// The body as problem JSON (`Null` when it is not JSON).
    fn problem(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

/// Present `code`, `state`, the RFC 9207 `iss` (when `Some`), and the
/// browser's login-transaction cookie (when `Some`) to `GET /auth/callback`
/// at [`PUBLIC_HOST`], and read the raw reply.
///
/// # Panics
/// Panics when the request cannot be built or the router fails.
async fn callback_reply(
    srv: &WyrdTestServer,
    code: &str,
    state: &str,
    iss: Option<&str>,
    binding: Option<&str>,
) -> CallbackReply {
    callback_reply_with(srv, &[("code", code), ("state", state)], iss, binding).await
}

/// Present `params` plus the RFC 9207 `iss` (when `Some`) as the query of
/// `GET /auth/callback` at [`PUBLIC_HOST`], with the browser's
/// login-transaction cookie when `binding` is `Some`, and read the raw
/// reply; lets a journey add provider parameters Wyrd must tolerate.
///
/// # Panics
/// Panics when the request cannot be built or the router fails.
async fn callback_reply_with(
    srv: &WyrdTestServer,
    params: &[(&str, &str)],
    iss: Option<&str>,
    binding: Option<&str>,
) -> CallbackReply {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.extend_pairs(params);
    if let Some(iss) = iss {
        query.append_pair("iss", iss);
    }
    let query = query.finish();
    let mut request = Request::builder()
        .method(Method::GET)
        .uri(format!("/auth/callback?{query}"))
        .header(header::ACCEPT, "text/html")
        .header("x-forwarded-host", "untrusted.invalid");
    if let Some(binding) = binding {
        request = request.header(header::COOKIE, format!("{LOGIN_COOKIE}={binding}"));
    }
    let response = srv
        .oneshot(
            request
                .body(Body::empty())
                .expect("callback request builds"),
        )
        .await
        .expect("auth call completes");
    let status = response.status();
    if status.is_redirection() || status.is_client_error() {
        assert!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .is_some_and(|v| v == "no-store"),
            "callback {status} must prevent private response caching"
        );
    }
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned);
    let cookies = set_cookies(response.headers());
    let bytes = to_bytes(response.into_body(), 65_536)
        .await
        .expect("callback body reads");
    CallbackReply {
        status,
        location,
        cookies,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

/// Present `code`, `state`, and the optional RFC 9207 `iss` to the callback
/// without a login cookie and return the status and problem body, for
/// journeys asserting a refusal raised before the login state is consumed.
async fn finish_callback(
    srv: &WyrdTestServer,
    code: &str,
    state: &str,
    iss: Option<&str>,
) -> (StatusCode, Value) {
    let reply = callback_reply(srv, code, state, iss, None).await;
    (reply.status, reply.problem())
}

/// The `wyrd_session_<tenant>=<value>` cookie a successful browser callback
/// set, after asserting the `303` returns the browser to `/t/{tenant}`,
/// clears the login cookie, and carries neither a token nor the provider's
/// code.
///
/// # Panics
/// Panics when the reply is not that redirect.
fn signed_in_cookie(reply: &CallbackReply, tenant: &str, provider_code: &str) -> String {
    assert_eq!(
        reply.status,
        StatusCode::SEE_OTHER,
        "a browser sign-in completes with a redirect: {}",
        reply.body
    );
    let location = reply.location.as_deref().expect("the callback redirects");
    assert_eq!(location, format!("/t/{tenant}"), "the browser returns home");
    for leaked in ["access_token", "refresh_token", provider_code] {
        assert!(
            !reply.body.contains(leaked) && !location.contains(leaked),
            "the callback response carries no {leaked}"
        );
    }
    assert!(
        cookie_cleared(&reply.cookies, LOGIN_COOKIE),
        "the login cookie is cleared: {:?}",
        reply.cookies
    );
    cookie_set(&reply.cookies, &format!("wyrd_session_{tenant}"))
        .unwrap_or_else(|| panic!("the sign-in sets the session cookie: {:?}", reply.cookies))
}

/// Assert a browser callback was refused after its login state was
/// consumed: a `303` to `/t/{tenant}/login?login=failed` that clears the
/// login cookie and sets no session.
///
/// # Panics
/// Panics when the reply is not that redirect.
fn assert_browser_refused(reply: &CallbackReply, tenant: &str) {
    assert_eq!(
        reply.status,
        StatusCode::SEE_OTHER,
        "a refused browser sign-in redirects: {}",
        reply.body
    );
    assert_eq!(
        reply.location.as_deref(),
        Some(format!("/t/{tenant}/login?login=failed").as_str()),
        "the refusal returns to the tenant sign-in page"
    );
    assert!(
        cookie_cleared(&reply.cookies, LOGIN_COOKIE),
        "the login cookie is cleared: {:?}",
        reply.cookies
    );
    assert!(
        cookie_set(&reply.cookies, &format!("wyrd_session_{tenant}")).is_none(),
        "a refusal sets no session: {:?}",
        reply.cookies
    );
}

/// `POST /auth/token` with the form `params` as the public `wyrd-cli` client
/// (`client_id` alone), returning the status and RFC 6749 JSON body.
///
/// # Panics
/// Panics when the request cannot be built or the router fails.
async fn token_call(srv: &WyrdTestServer, params: &[(&str, &str)]) -> (StatusCode, Value) {
    let form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params)
        .append_pair("client_id", "wyrd-cli")
        .finish();
    let (status, _, body) = token_request(srv, "application/x-www-form-urlencoded", form).await;
    (status, body)
}

/// `POST /auth/token` with `body` of `content_type`, returning the status,
/// headers, and JSON body.
///
/// # Panics
/// Panics when the request cannot be built or the router fails.
async fn token_request(
    srv: &WyrdTestServer,
    content_type: &str,
    body: String,
) -> (StatusCode, header::HeaderMap, Value) {
    let response = srv
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/auth/token")
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from(body.clone()))
                .expect("token request builds"),
        )
        .await
        .expect("auth call completes");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 65_536)
        .await
        .expect("token body reads");
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Complete one browser provider return through the callback, returning the
/// tenant session cookie as a `Cookie` header pair.
///
/// # Panics
/// Panics when the callback does not sign the browser in, or the login state
/// can be replayed.
async fn complete_login(srv: &WyrdTestServer, provider: &ProviderReturn) -> String {
    let reply = callback_reply(
        srv,
        &provider.code,
        &provider.state,
        provider.iss.as_deref(),
        Some(&provider.binding),
    )
    .await;
    let session = signed_in_cookie(&reply, &provider.tenant, &provider.code);
    let (status, replay) = finish_callback(
        srv,
        &provider.code,
        &provider.state,
        provider.iss.as_deref(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a login completes once");
    assert_eq!(replay["code"], "WYRD_AUTH_400_INVALID_STATE", "{replay}");
    session
}

/// Read the live session metadata `session_cookie` names for `tenant` from
/// `GET /auth/browser/session`, returning the status and JSON body.
///
/// # Panics
/// Panics when the request cannot be built or the router fails.
async fn browser_session(
    srv: &WyrdTestServer,
    tenant: &str,
    session_cookie: &str,
) -> (StatusCode, Value) {
    let response = srv
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/auth/browser/session?tenant={tenant}"))
                .header("x-forwarded-host", PUBLIC_HOST)
                .header(header::COOKIE, session_cookie)
                .body(Body::empty())
                .expect("session request builds"),
        )
        .await
        .expect("auth call completes");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65_536)
        .await
        .expect("session body reads");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Drive one complete human login for the fixture tenant and return the
/// bearer session JSON (`access_token`, `refresh_token`, ...).
///
/// This is the served bearer path end to end: begin a `wyrd-cli` device
/// login, approve its user code, authenticate at Keycloak as `client_id`
/// with Wyrd's own state, nonce, and PKCE challenge, deliver the provider's
/// return to the common callback, and redeem the device code exactly once.
/// Journeys that need a bearer human session start here; browser journeys
/// use [`authorization_code`] and [`complete_login`].
///
/// # Panics
/// Panics when any leg of the flow fails.
async fn human_login(
    srv: &WyrdTestServer,
    keycloak: &OidcIssuerFixture,
    client_id: &str,
    username: &str,
    password: &str,
) -> Value {
    let device = begin_device_login(srv, &cli_client()).await;
    let sign_in = approve_device(srv, device.user_code().secret()).await;
    let login = keycloak_sign_in(keycloak, &sign_in, client_id, username, password).await;
    let reply = callback_reply(srv, &login.code, &login.state, login.iss.as_deref(), None).await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "the device sign-in completes: {}",
        reply.body
    );
    assert!(reply.body.contains("Sign-in complete"), "{}", reply.body);
    let (status, session) = device_poll(srv, device.device_code().secret()).await;
    assert_eq!(status, StatusCode::OK, "the device code redeems: {session}");
    let (status, replay) = device_poll(srv, device.device_code().secret()).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a device code redeems once"
    );
    assert_eq!(replay["error"], "invalid_grant", "{replay}");
    session
}

/// Read the Wyrd principal id a session's access token was minted for.
///
/// Wyrd puts the principal id in `sub`, so a journey that has only driven the
/// browser flow can still name the principal an administrator must revoke.
/// There is no served endpoint that answers "who am I" with the id, and
/// reaching into the tenant store instead would prove the revocation against
/// state the caller never sees.
///
/// # Panics
/// Panics when the token carries no string `sub`.
fn principal_id_of(access_token: &str) -> String {
    jwt_claims(access_token)["sub"]
        .as_str()
        .expect("a Wyrd access token names its principal in sub")
        .to_owned()
}

/// The off-the-shelf `oauth2` crate client the CLI journeys play `wyrd-cli`
/// with: a public client sending its `client_id` in the form body.
type CliClient = oauth2::basic::BasicClient<
    oauth2::EndpointNotSet,
    oauth2::EndpointSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointSet,
>;

/// The `wyrd-cli` client, configured with nothing but the endpoint URLs the
/// server's RFC 8414 metadata publishes.
///
/// # Panics
/// Panics when an endpoint URL does not parse.
fn cli_client() -> CliClient {
    oauth2::basic::BasicClient::new(oauth2::ClientId::new("wyrd-cli".to_owned()))
        .set_auth_type(oauth2::AuthType::RequestBody)
        .set_device_authorization_url(
            oauth2::DeviceAuthorizationUrl::new(format!(
                "{PUBLIC_ORIGIN}/auth/device_authorization"
            ))
            .expect("device authorization URL parses"),
        )
        .set_token_uri(
            oauth2::TokenUrl::new(format!("{PUBLIC_ORIGIN}/auth/token")).expect("token URL parses"),
        )
}

/// Serve one `oauth2` crate request through `srv`'s router, exactly as the
/// crate's network client would deliver it.
///
/// # Errors
/// Never fails: a router failure panics instead.
///
/// # Panics
/// Panics when the router fails or the body cannot be read.
async fn oauth_http(
    srv: &WyrdTestServer,
    request: oauth2::HttpRequest,
) -> Result<oauth2::HttpResponse, std::convert::Infallible> {
    let response = srv
        .oneshot({
            let mut rebuilt = Request::builder()
                .method(request.method().clone())
                .uri(request.uri().clone());
            for (name, value) in request.headers() {
                rebuilt = rebuilt.header(name, value);
            }
            rebuilt
                .body(Body::from(request.body().clone()))
                .expect("request rebuilds")
        })
        .await
        .expect("auth call completes");
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, 65_536).await.expect("body reads");
    Ok(oauth2::HttpResponse::from_parts(parts, body.to_vec()))
}

/// Complete one CLI device login (RFC 8628) for the fixture tenant as
/// `username` with the `oauth2` crate: authorize a device code, approve its
/// user code on the verification page, sign in at the provider it redirects
/// to, deliver the provider's return to the common callback, and poll the
/// token endpoint until the device code redeems.
///
/// # Panics
/// Panics when any step fails.
async fn cli_login(
    srv: &WyrdTestServer,
    cli: &CliClient,
    username: &str,
    password: &str,
) -> oauth2::basic::BasicTokenResponse {
    let http = |request| oauth_http(srv, request);
    let device = begin_device_login(srv, cli).await;
    let sign_in = approve_device(srv, device.user_code().secret()).await;
    let returned = provider_sign_in(
        &sign_in,
        username,
        password,
        &format!("{PUBLIC_ORIGIN}/auth/callback"),
    )
    .await;
    let params: Vec<(String, String)> = returned.query_pairs().into_owned().collect();
    let params: Vec<(&str, &str)> = params
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let reply = callback_reply_with(srv, &params, None, None).await;
    assert_eq!(reply.status, StatusCode::OK, "the device sign-in completes");
    assert!(reply.body.contains("Sign-in complete"), "{}", reply.body);
    cli.exchange_device_access_token(&device)
        .request_async(&http, tokio::time::sleep, None)
        .await
        .expect("the device code redeems")
}

/// Approve `user_code` for the fixture tenant on the verification page and
/// return the provider sign-in URL it redirects to.
///
/// # Panics
/// Panics when the page refuses the approval.
async fn approve_device(srv: &WyrdTestServer, user_code: &str) -> Url {
    let response = decide_device(srv, user_code, "approve").await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "approval redirects to sign-in"
    );
    response
        .headers()
        .get(header::LOCATION)
        .and_then(|location| location.to_str().ok())
        .expect("approval names the sign-in URL")
        .parse()
        .expect("sign-in URL parses")
}

/// Post `decision` (`approve` or `deny`) for `user_code` and the fixture
/// tenant to the verification page from the deployment's origin, as the
/// page's own form does.
///
/// # Panics
/// Panics when the request cannot be built or the router fails.
async fn decide_device(
    srv: &WyrdTestServer,
    user_code: &str,
    decision: &str,
) -> axum::http::Response<Body> {
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("tenant", FIXTURE_TENANT_SLUG)
        .append_pair("user_code", user_code)
        .append_pair("decision", decision)
        .finish();
    srv.oneshot(
        Request::builder()
            .method(Method::POST)
            .uri("/auth/device")
            .header("x-forwarded-host", PUBLIC_HOST)
            .header(header::ORIGIN, PUBLIC_ORIGIN)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.clone()))
            .expect("device decision request builds"),
    )
    .await
    .expect("auth call completes")
}

/// Poll `POST /auth/token` once with `device_code` as the public `wyrd-cli`
/// client (RFC 8628 §3.4) and read the status and RFC 6749 body.
///
/// # Panics
/// Panics when the request cannot be built, the router fails, or the body
/// is not JSON.
async fn device_poll(srv: &WyrdTestServer, device_code: &str) -> (StatusCode, Value) {
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:device_code")
        .append_pair("device_code", device_code)
        .append_pair("client_id", "wyrd-cli")
        .finish();
    let response = srv
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/auth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form.clone()))
                .expect("device poll builds"),
        )
        .await
        .expect("auth call completes");
    let status = response.status();
    let body = to_bytes(response.into_body(), 65_536)
        .await
        .expect("poll body reads");
    (
        status,
        serde_json::from_slice(&body).expect("poll body is JSON"),
    )
}

/// Begin one device login for the fixture tenant as `wyrd-cli` with the
/// `oauth2` crate.
///
/// # Panics
/// Panics when the device authorization request is refused.
async fn begin_device_login(
    srv: &WyrdTestServer,
    cli: &CliClient,
) -> oauth2::StandardDeviceAuthorizationResponse {
    cli.exchange_device_code()
        .add_extra_param("tenant", FIXTURE_TENANT_SLUG)
        .request_async(&|request| oauth_http(srv, request))
        .await
        .expect("the device login begins")
}

/// Whether `result` is the RFC 6749 §5.2 `invalid_grant` refusal.
fn is_invalid_grant<T>(
    result: &Result<
        T,
        oauth2::RequestTokenError<std::convert::Infallible, oauth2::basic::BasicErrorResponse>,
    >,
) -> bool {
    matches!(
        result,
        Err(oauth2::RequestTokenError::ServerResponse(error))
            if *error.error() == oauth2::basic::BasicErrorResponseType::InvalidGrant
    )
}

/// Drive a complete config-driven human OIDC login through the CLI's device
/// grant with the off-the-shelf `oauth2` crate:
///   1. a tenant admin stages, tests, and activates the Keycloak connection
///      through `/v1/tenants/{tenantKey}/identity/oidc/*`, granting `writer` through the
///      `wyrd-admins` group so the federated human can be a subject,
///   2. `POST /auth/device_authorization` as the public `wyrd-cli` client,
///   3. alice approves the user code and signs in at Keycloak; the common
///      callback records only the approval,
///   4. the device-code poll at `POST /auth/token` mints the session,
///   5. the human token reaches a real Card write through delegation.
///
/// It then rotates the public client's refresh token, proves the successor
/// still authorizes, and proves a replay of the consumed token is refused
/// with `invalid_grant` and kills the successor (RFC 9700 §4.14.2).
///
/// # Panics
/// Panics when the server fails to start, a login, refresh, or check step
/// fails, or any status, code, or activity expectation does not hold.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn human_oidc_login_journey() {
    let srv = Box::pin(human_server()).await;
    let baseline_activity = activated_principals(&srv).await;
    let cli = cli_client();
    let http = |request| oauth_http(&srv, request);

    let token = cli_login(&srv, &cli, "alice", "alice-password").await;
    let access_token = token.access_token().secret();
    assert!(!access_token.is_empty(), "access token is non-empty");

    // Step 5: human token reaches a real authenticated /v1 200 via delegation.
    assert_v1_delegated_write_ok(&srv, access_token, "human-sso").await;

    // Step 6: the CLI session carries a refresh token and renews by rotating
    // it. The grant does not consult the clock, so presenting the refresh
    // token is the whole renewal.
    let refresh_token = token
        .refresh_token()
        .expect("a human session is issued a refresh token");
    let rotated = cli
        .exchange_refresh_token(refresh_token)
        .request_async(&http)
        .await
        .expect("the refresh token rotates");
    let successor = rotated
        .refresh_token()
        .expect("rotation returns the successor refresh token");
    assert_ne!(
        successor.secret(),
        refresh_token.secret(),
        "the token rotated"
    );

    // Step 7: the successor reaches the same protected /v1 200, proving the
    // renewed session kept the authority the provider asserted at login.
    assert_v1_delegated_write_ok(&srv, rotated.access_token().secret(), "human-sso-rotated").await;

    // Neither the human login, refresh, nor delegation records new machine
    // activity, and neither do the unrestricted writer actors' rooted key
    // exchanges: only a root family's runtime account activates it.
    // Connection setup may have activated its card-bound admin, so the set
    // after login must equal that baseline exactly.
    assert_eq!(
        activated_principals(&srv).await,
        baseline_activity,
        "no login, refresh, delegation, or unrestricted actor exchange records runtime activity"
    );

    // Step 8: replaying the consumed token is refused and contains the theft.
    let replay = cli
        .exchange_refresh_token(refresh_token)
        .request_async(&http)
        .await;
    assert!(
        is_invalid_grant(&replay),
        "replaying the consumed refresh token is refused: {replay:?}"
    );

    // Step 9: containment was committed with the refusal, so the successor the
    // attacker would hold is dead on a separate request and transaction.
    let after_replay = cli
        .exchange_refresh_token(successor)
        .request_async(&http)
        .await;
    assert!(
        is_invalid_grant(&after_replay),
        "the successor cannot rotate after replay: {after_replay:?}"
    );
}

/// The CLI's device grant issues nothing it should not (RFC 8628 §3.5), and
/// the authorization server publishes the endpoints the `oauth2` crate is
/// configured with (RFC 8414):
///   1. the metadata names the token, device, and revocation endpoints under
///      the public origin and advertises no authorization endpoint or
///      response type, since browser sign-in is not an OAuth client flow,
///   2. a pending code answers `authorization_pending`, then `slow_down` when
///      polled again within the interval; an unknown code is `invalid_grant`,
///   3. a denied code answers `access_denied` once and `invalid_grant` after,
///   4. an expired code answers `expired_token` once and `invalid_grant`
///      after, and can no longer be approved,
///   5. revoking an unknown token answers `200` (RFC 7009 §2.2).
///
/// No refused poll returns a token.
///
/// # Panics
/// Panics when the server fails to start or any answer differs.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn device_grant_refusal_journey() {
    let srv = Box::pin(human_server()).await;
    let cli = cli_client();

    // Step 1: RFC 8414 metadata.
    let response = srv
        .oneshot(
            Request::builder()
                .uri("/.well-known/oauth-authorization-server")
                .header("x-forwarded-host", PUBLIC_HOST)
                .body(Body::empty())
                .expect("metadata request builds"),
        )
        .await
        .expect("auth call completes");
    assert_eq!(response.status(), StatusCode::OK);
    let metadata: Value = serde_json::from_slice(
        &to_bytes(response.into_body(), 65_536)
            .await
            .expect("metadata reads"),
    )
    .expect("metadata is JSON");
    assert_eq!(metadata["issuer"], PUBLIC_ORIGIN, "{metadata}");
    for (field, path) in [
        ("token_endpoint", "/auth/token"),
        (
            "device_authorization_endpoint",
            "/auth/device_authorization",
        ),
        ("revocation_endpoint", "/auth/revoke"),
    ] {
        assert_eq!(metadata[field], format!("{PUBLIC_ORIGIN}{path}"), "{field}");
    }
    for retired in ["authorization_endpoint", "code_challenge_methods_supported"] {
        assert!(metadata.get(retired).is_none(), "{retired}: {metadata}");
    }
    assert_eq!(metadata["response_types_supported"], serde_json::json!([]));
    assert!(
        !metadata["grant_types_supported"]
            .as_array()
            .expect("grant types")
            .contains(&Value::from("authorization_code")),
        "{metadata}"
    );

    // Step 2: pending, too fast, unknown.
    let pending = begin_device_login(&srv, &cli).await;
    let code = pending.device_code().secret();
    for expected in ["authorization_pending", "slow_down"] {
        let (status, body) = device_poll(&srv, code).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], expected, "{body}");
    }
    let (status, body) = device_poll(&srv, "not-a-device-code").await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &serde_json::json!("invalid_grant"))
    );

    // Step 3: denied.
    let denial = decide_device(&srv, pending.user_code().secret(), "deny").await;
    assert_eq!(
        denial.status(),
        StatusCode::OK,
        "the page records the denial"
    );
    for expected in ["access_denied", "invalid_grant"] {
        let (status, body) = device_poll(&srv, code).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], expected, "{body}");
        assert!(body.get("access_token").is_none(), "{body}");
    }

    // Step 4: expired.
    let expiring = begin_device_login(&srv, &cli).await;
    sqlx::query(
        "UPDATE wyrd.auth_device_authorizations
            SET created_at = statement_timestamp() - interval '11 minutes',
                expires_at = statement_timestamp() - interval '1 minute'",
    )
    .execute(
        &srv.pg_fixture()
            .superuser_pool()
            .expect("superuser pool opens"),
    )
    .await
    .expect("the device code expires");
    let refused = decide_device(&srv, expiring.user_code().secret(), "approve").await;
    assert_eq!(
        refused.status(),
        StatusCode::BAD_REQUEST,
        "an expired code is not approved"
    );
    for expected in ["expired_token", "invalid_grant"] {
        let (status, body) = device_poll(&srv, expiring.device_code().secret()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], expected, "{body}");
        assert!(body.get("access_token").is_none(), "{body}");
    }

    // Step 5: revoking an unknown token succeeds and revokes nothing.
    let form = "token=not-a-token&client_id=wyrd-cli";
    let revoked = srv
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/auth/revoke")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .expect("revoke request builds"),
        )
        .await
        .expect("auth call completes");
    assert_eq!(revoked.status(), StatusCode::OK);
}

/// Present a `wyrd-cli` refresh token to `POST /auth/token` as that public
/// client and read the status and RFC 6749 body.
///
/// # Panics
/// Panics when the request cannot be built or the router fails.
async fn post_refresh(srv: &WyrdTestServer, refresh_token: &str) -> (StatusCode, Value) {
    token_call(
        srv,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ],
    )
    .await
}

/// Device login and token renewal identify the same workspace before any product call.
///
/// # Panics
/// Panics if either response omits the fixture workspace or changes its field.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn console_grant_and_refresh_workspace() {
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let srv = Box::pin(human_server()).await;

    let token_body = human_login(
        &srv,
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let refresh = token_body["refresh_token"].as_str().expect("refresh token");
    let (status, renewed) = post_refresh(&srv, refresh).await;
    assert_eq!(status, StatusCode::OK);
    let grants = [&token_body, &renewed].map(|reply| {
        let grant: wyrd_spec::auth::TokenResponse =
            serde_json::from_value(reply.clone()).expect("typed token");
        serde_json::to_value(grant).expect("wire fields")
    });
    for reply in &grants {
        assert_eq!(reply["tenant"], FIXTURE_TENANT_SLUG);
    }
    super::pg_principal_roles::assert_saved_workspace(
        &srv,
        serde_json::from_value(renewed.clone()).expect("renewed login"),
    )
    .await;
    for reply in [&token_body, &renewed] {
        let slug = reply["tenant"].as_str().expect("workspace key");
        let token = reply["access_token"].as_str().expect("bearer");
        let response = srv
            .oneshot_authenticated(
                token,
                Request::builder()
                    .uri(format!("/v1/tenants/{slug}/cards/inventory"))
                    .body(Body::empty())
                    .expect("inventory"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
    }
    srv.shutdown().await.expect("shutdown");
}

/// Revoking a human retires the session's refresh authority immediately.
///
/// A human session holds a short-lived access token and a refresh token. This
/// journey drives the served path an operator actually uses: log in, use the
/// access token, revoke the User principal through `/v1/tenants/{tenantKey}/principals/{id}/revoke`,
/// and then show the session cannot continue — the rotated refresh token no longer
/// renews — and the access token already issued is refused at its next
/// request.
///
/// # Panics
/// Panics when login yields no access or refresh token, admin bootstrap or
/// exchange fails, the revoke `POST` does not succeed, the issued access token
/// is not refused with `401`, or the refresh rotation is not refused or returns
/// any successor token.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn revoking_a_human_kills_the_session_refresh_authority() {
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let srv = Box::pin(human_server()).await;

    let token_body = human_login(
        &srv,
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let access_token = token_body["access_token"]
        .as_str()
        .expect("access_token present")
        .to_owned();
    let refresh_token = token_body["refresh_token"]
        .as_str()
        .expect("a human session is issued a refresh token")
        .to_owned();

    // The live session works before anyone revokes it.
    assert_v1_delegated_write_ok(&srv, &access_token, "human-revoke").await;

    // The public `wyrd-cli` refresh token rotates: renewal issues a
    // successor, which is the session's refresh authority from then on.
    let (status, renewed) = post_refresh(&srv, &refresh_token).await;
    assert_eq!(status, StatusCode::OK, "renewal: {renewed}");
    assert!(renewed["access_token"].is_string(), "{renewed}");
    let refresh_token = renewed["refresh_token"]
        .as_str()
        .expect("a wyrd-cli renewal issues a successor")
        .to_owned();

    // An administrator revokes the human principal by id and kind.
    let admin = srv
        .bootstrap_service("human-revoke-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let admin_token = srv
        .exchange_api_key(&admin.api_key().expect("admin has api key").clone())
        .await
        .expect("admin api key exchange succeeds");
    let revoke_resp = srv
        .oneshot_authenticated(
            &admin_token,
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/v1/tenants/{}/principals/{}/revoke",
                    srv.pg_fixture().tenant_slug(),
                    principal_id_of(&access_token)
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "principal_kind": "user",
                        "reason": "offboarded, session must end now"
                    })
                    .to_string(),
                ))
                .expect("revoke request builds"),
        )
        .await
        .expect("revoke call completes");
    assert!(
        revoke_resp.status().is_success(),
        "revoking the human principal succeeds: {}",
        revoke_resp.status()
    );

    // The access token spends the account's current authority, so the
    // revoked human is refused once the change propagates.
    assert_eq!(
        within_propagation(&StatusCode::UNAUTHORIZED, || card_write_status(
            &srv,
            &access_token,
            "human-revoke-window"
        ))
        .await,
        StatusCode::UNAUTHORIZED,
        "a revoked human's earlier access token is refused"
    );

    // The refresh half is retired in the same transaction, so renewal is
    // refused and mints nothing for the session to continue under.
    let (refresh_status, refresh_body) = post_refresh(&srv, &refresh_token).await;
    assert_eq!(
        (refresh_status, &refresh_body["error"]),
        (StatusCode::BAD_REQUEST, &Value::from("invalid_grant")),
        "the revoked human's refresh token cannot renew: {refresh_body}"
    );
    assert!(
        refresh_body["access_token"].is_null() && refresh_body["refresh_token"].is_null(),
        "a refused rotation issues no successor: {refresh_body}"
    );
}

/// A withdrawn provider role governs every token issued after it.
///
/// Wyrd's access token carries the permissions resolved at issuance, so a
/// token issued before the provider withdrew a group keeps that snapshot until
/// its five-minute expiry. This journey drives that from the provider side: log
/// in as a member of `wyrd-admins`, log in again unchanged and show the first
/// session still works, then remove the group at Keycloak and log in once more.
/// The changed login persists the reduced role set and issues a successor that
/// yields a delegated token that can no longer write; the earlier token is not
/// introspected. The granting and withdrawing logins each stage one
/// `auth.user.roles.sync` event for alice; the unchanged login stages none.
///
/// The membership is restored before the journey returns, because the realm is
/// shared with every other Keycloak journey in this target.
///
/// # Panics
/// Panics when the server or actor bootstrap fails, a login yields no access
/// token, the granted session stops reaching `200` after an unchanged
/// re-login, the role-sync event count differs, delegation from the reduced session fails, or the reduced
/// session's delegated `card_write` check is not `Deny`. A panic skips the
/// membership restore and leaves the shared realm altered.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn a_withdrawn_oidc_group_invalidates_the_roles_it_granted() {
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer())
        .await
        .with_keycloak_admin(keycloak_admin());
    keycloak
        .set_group_membership("alice", "wyrd-admins", true)
        .await;

    let srv = Box::pin(human_server()).await;

    // The group grants writer, so the first session's delegated checks allow.
    let granted = human_login(
        &srv,
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let granted_token = granted["access_token"]
        .as_str()
        .expect("access_token present")
        .to_owned();
    assert_v1_delegated_write_ok(&srv, &granted_token, "roles-granted").await;
    let alice = principal_id_of(&granted_token);
    assert_eq!(
        roles_sync_events(&srv, &alice).await,
        1,
        "the granting login records one role change"
    );

    // A second login asserting the same groups changes nothing, so the first
    // session keeps working: re-authenticating must not log a user out.
    let _unchanged = human_login(
        &srv,
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    assert_v1_delegated_write_ok(&srv, &granted_token, "roles-unchanged").await;
    assert_eq!(
        roles_sync_events(&srv, &alice).await,
        1,
        "an unchanged login records no role change"
    );

    // The provider withdraws the group; the next login persists the reduced set.
    keycloak
        .set_group_membership("alice", "wyrd-admins", false)
        .await;
    let reduced = human_login(
        &srv,
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let reduced_token = reduced["access_token"]
        .as_str()
        .expect("access_token present")
        .to_owned();
    assert_eq!(
        roles_sync_events(&srv, &alice).await,
        2,
        "the withdrawing login records its role change"
    );

    // The successor the same login issued carries the reduced authority: it can
    // still be a subject, but the intersection no longer holds card_write.
    let (delegated, _actor) =
        delegate_through_writer(&srv, &reduced_token, "roles-withdrawn").await;
    assert_eq!(
        card_write_status(&srv, &delegated, "roles-withdrawn").await,
        StatusCode::FORBIDDEN,
        "the reduced session cannot write through its actor"
    );

    keycloak
        .set_group_membership("alice", "wyrd-admins", true)
        .await;
}

/// Retained allowed `auth.user.roles.sync` events for User `principal_id`.
///
/// # Panics
/// Panics when audit retention does not settle or the read fails.
async fn roles_sync_events(srv: &WyrdTestServer, principal_id: &str) -> usize {
    retained_decisions(
        srv,
        srv.data_tenant_id(),
        &format!(
            "operation = 'auth.user.roles.sync' AND outcome = 'allowed' \
             AND sub_principal_id = '{principal_id}' \
             AND resource = 'principal:{principal_id}'"
        ),
    )
    .await
}

/// Count of `tenant`'s retained audit decisions matching `predicate`, read
/// once every decision `srv` staged so far is retained.
///
/// # Panics
/// Panics when audit retention does not settle or the read fails.
async fn retained_decisions(srv: &WyrdTestServer, tenant: DataTenantId, predicate: &str) -> usize {
    srv.await_audit_retained()
        .await
        .expect("audit retention settles");
    srv.retained_audit_records(tenant, "operation", predicate)
        .await
        .expect("retained audit reads")
        .len()
}

/// `tenant`'s retained candidate-activation decisions as
/// `(principal, credential, permission, outcome)`, read once every decision
/// `srv` staged so far is retained.
///
/// A replica reads its own live Scribe; a stopped replica's persisted rows
/// reach other replicas only through Forge publication, so callers read each
/// replica before it stops.
///
/// # Panics
/// Panics when audit retention does not settle or the read fails.
async fn activation_decisions(
    srv: &WyrdTestServer,
    tenant: DataTenantId,
) -> Vec<(String, Option<String>, String, String)> {
    srv.await_audit_retained()
        .await
        .expect("audit retention settles");
    srv.retained_audit_records(
        tenant,
        "sub_principal_id, credential_id, permission, outcome",
        "operation = 'identity.oidc.candidate.activate'",
    )
    .await
    .expect("retained activation decisions read")
    .into_iter()
    .map(|row| {
        (
            row[0].clone().unwrap_or_default(),
            row[1].clone(),
            row[2].clone().unwrap_or_default(),
            row[3].clone().unwrap_or_default(),
        )
    })
    .collect()
}

// ─── Tenant human connection administration ─────────────────────────────────

/// Assert a refusal's status and stable code.
///
/// # Panics
/// Panics when either differs.
fn assert_refused(status: StatusCode, body: &Value, expected: StatusCode, code: &str) {
    assert_eq!(status, expected, "expected {expected} {code}: {body}");
    assert_eq!(response_code(body), code, "stable code: {body}");
}

/// One published cookie-free administrator command: `method` on `url` with
/// `token` in the named header, as `curl -H "<header>: Bearer $TOKEN"` sends
/// it, returning the status and JSON body.
///
/// # Panics
/// Panics when the request cannot be sent.
async fn published_command(
    http: &reqwest::Client,
    header: &str,
    token: &str,
    method: Method,
    url: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut request = http
        .request(method, url)
        .header(header, format!("Bearer {token}"));
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request.send().await.expect("command reaches the server");
    let status = response.status();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

/// The four cookie-free OIDC commands in `operate/add-people.mdx` work as
/// published against a real listener.
///
/// The administrator's API key prints a token through
/// `wyrd auth access-token`. Sent as `X-Wyrd-Access-Token: Bearer`, it reads
/// the callback URL, stages the documented Keycloak candidate, begins and
/// completes the candidate test with a real sign-in, and activates the
/// connection with the key as recovery credential. The same token in
/// `Authorization: Bearer` is refused by every command and stages nothing.
///
/// # Panics
/// Panics when a published command fails, or an `Authorization` request is
/// accepted or changes the tenant's connections.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn published_oidc_admin_commands() {
    let srv = WyrdTestServerBuilder::default()
        .start_bound()
        .await
        .expect("bound server starts");
    let base = srv
        .base_url()
        .expect("bound server exposes a base URL")
        .to_owned();
    let admin = tenant_admin(&srv, srv.data_tenant_id(), "published-commands-admin").await;
    let home = tempfile::tempdir().expect("CLI home");
    let home_path = home.path().display().to_string();
    let printed = wyrd_cli(
        vec!["auth".to_owned(), "access-token".to_owned()],
        &[
            ("WYRD_SERVER_URL", base.clone()),
            ("WYRD_API_KEY", admin.api_key.expose_secret().to_owned()),
            ("WYRD_CONFIG_HOME", home_path.clone()),
            ("HOME", home_path),
        ],
    )
    .await;
    assert_cli_succeeded(&printed, "wyrd auth access-token prints a token");
    let token = String::from_utf8(printed.stdout).expect("token is UTF-8");
    let token = token.trim();
    let tenant_api = format!("{base}/v1/tenants/{}", admin.slug);
    let (connections, candidate, test, activate) = (
        format!("{tenant_api}/identity/oidc/connections"),
        format!("{tenant_api}/identity/oidc/candidate"),
        format!("{tenant_api}/identity/oidc/candidate/test"),
        format!("{tenant_api}/identity/oidc/candidate/activate"),
    );
    let connection = serde_json::json!({
        "issuer": keycloak_issuer(),
        "client_id": PUBLIC_HUMAN_CLIENT,
        "client_auth": "Public",
        "claim_mapping": { "subject": "sub", "email": "email" },
    });
    let test_body = serde_json::json!({ "expected_revision": 1 });
    let activate_body = activation(1, &admin.api_key);
    let http = reqwest::Client::new();

    // The unsupported header reaches none of the four commands.
    for (method, url, body) in [
        (Method::GET, &connections, None),
        (Method::PUT, &candidate, Some(&connection)),
        (Method::POST, &test, Some(&test_body)),
        (Method::POST, &activate, Some(&activate_body)),
    ] {
        let (status, body) =
            published_command(&http, "authorization", token, method, url, body).await;
        assert_refused(
            status,
            &body,
            StatusCode::UNAUTHORIZED,
            "WYRD_AUTH_401_UNAUTHENTICATED",
        );
    }

    // 1. Get the callback URL.
    let access = "x-wyrd-access-token";
    let (status, listed) =
        published_command(&http, access, token, Method::GET, &connections, None).await;
    assert_eq!(status, StatusCode::OK, "lists: {listed}");
    assert_eq!(
        listed,
        serde_json::json!({
            "active": null,
            "candidate": null,
            "callback_url": format!("{PUBLIC_ORIGIN}/auth/callback"),
        }),
        "the refused stage left no candidate"
    );
    // 3. Stage the connection.
    let (status, staged) = published_command(
        &http,
        access,
        token,
        Method::PUT,
        &candidate,
        Some(&connection),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "stages: {staged}");
    assert_eq!(staged["state"], "Candidate");
    assert_eq!(staged["revision"], 1);
    // 4. Test it with a real sign-in.
    let (status, begun) =
        published_command(&http, access, token, Method::POST, &test, Some(&test_body)).await;
    assert_eq!(status, StatusCode::OK, "test begins: {begun}");
    assert_test_completion(&finish_test_sign_in(&srv, &begun).await);
    // 5. Activate it.
    let (status, active) = published_command(
        &http,
        access,
        token,
        Method::POST,
        &activate,
        Some(&activate_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "activates: {active}");
    assert_eq!(active["state"], "Active");
    srv.shutdown().await.expect("shutdown");
}

/// Tenant human connection administration across two tenants, one issuer.
///
/// Tenant A and tenant B each configure the same Keycloak issuer through the
/// served `/v1/tenants/{tenantKey}/identity/oidc/*` API — A with the public client, B with the
/// confidential client and a `SecretPost` secret — and the journey proves:
///   1. an unauthorized tenant principal (`editor`, which does not hold
///      `identity_connections:write`) is
///      refused on read and write, and each refusal is audited;
///   2. each tenant reads only its own redacted connection with the
///      deployment callback URL, and no response carries B's secret;
///   3. B's administrator cannot remove A's connection (RLS answers not
///      found), and A's login keeps working afterwards;
///   4. a candidate mapping any subject claim but `sub` is refused with
///      `VALIDATION`, and the old Human trusted-issuer HTTP and CLI writers
///      are refused with `HUMAN_CONNECTION_REQUIRED` while a Workload CLI
///      write still succeeds;
///   5. the served OpenAPI document publishes all six operations;
///   6. deactivation stops A's login immediately, removal tombstones the
///      connection, and the retained audit history records every decision.
///
/// # Panics
/// Panics when any step deviates from the contract above.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn tenant_connection_admin_journey() {
    let srv = WyrdTestServerBuilder::default()
        .start_bound()
        .await
        .expect("bound server starts");
    let server_url: Url = srv
        .base_url()
        .expect("bound server exposes a base URL")
        .parse()
        .expect("base URL parses");
    let tenant_a = srv.data_tenant_id();
    let tenant_b = srv
        .seed_tenant("test-tenant-2")
        .await
        .expect("tenant B provisions");
    let admin_a = tenant_admin(&srv, tenant_a, "connection-admin-a").await;
    let admin_b = tenant_admin(&srv, tenant_b, "connection-admin-b").await;
    let operator = srv
        .bootstrap_service_in_tenant(tenant_a, "connection-editor", &["editor"])
        .await
        .expect("non-admin bootstraps");
    let operator_token = srv
        .exchange_api_key(operator.api_key().expect("non-admin has a key"))
        .await
        .expect("non-admin key exchanges");

    // 1. service_accounts:write alone does not administer human SSO.
    let (status, body) = call_json(&srv, &operator_token, Method::GET, CONNECTIONS, None).await;
    assert_refused(
        status,
        &body,
        StatusCode::FORBIDDEN,
        "WYRD_PERMISSION_403_DENIED_RBAC",
    );
    let (status, body) = call_json(
        &srv,
        &operator_token,
        Method::PUT,
        CANDIDATE,
        Some(connection_input(PUBLIC_HUMAN_CLIENT, "Public", None, None)),
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::FORBIDDEN,
        "WYRD_PERMISSION_403_DENIED_RBAC",
    );

    // 2. Both tenants trust the same issuer through their own connection.
    let active_a =
        activate_keycloak_connection(&srv, &admin_a, PUBLIC_HUMAN_CLIENT, "Public", None).await;
    let active_b = activate_keycloak_connection(
        &srv,
        &admin_b,
        CONFIDENTIAL_HUMAN_CLIENT,
        "SecretPost",
        Some(CONFIDENTIAL_HUMAN_SECRET),
    )
    .await;
    assert_eq!(
        active_a["issuer"], active_b["issuer"],
        "the same issuer in both tenants"
    );
    let callback = format!("{PUBLIC_ORIGIN}/auth/callback");
    for (admin, tenant, client) in [
        (&admin_a, tenant_a, PUBLIC_HUMAN_CLIENT),
        (&admin_b, tenant_b, CONFIDENTIAL_HUMAN_CLIENT),
    ] {
        let (status, listed) = call_json(
            &srv,
            &admin.token,
            Method::GET,
            &admin.at(CONNECTIONS),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "admin lists: {listed}");
        assert_eq!(listed["callback_url"], callback.as_str());
        assert_eq!(listed["active"]["tenant_id"], tenant.to_string());
        assert_eq!(
            listed["active"]["client_id"], client,
            "each tenant sees its own client"
        );
        assert!(
            listed["candidate"].is_null(),
            "activation consumed the candidate"
        );
        assert!(
            !listed.to_string().contains(CONFIDENTIAL_HUMAN_SECRET),
            "no read returns a provider secret: {listed}"
        );
    }
    let sealed = srv
        .human_connection_secret_ciphertext(tenant_b, "Active")
        .await
        .expect("ciphertext reads")
        .expect("tenant B stores a sealed secret");
    assert!(
        !sealed
            .windows(CONFIDENTIAL_HUMAN_SECRET.len())
            .any(|window| window == CONFIDENTIAL_HUMAN_SECRET.as_bytes()),
        "the secret is sealed at rest"
    );

    // 3. Tenant B cannot reach tenant A's connection.
    let a_id = active_a["id"].as_str().expect("connection id").to_owned();
    let (status, body) = call_json(
        &srv,
        &admin_b.token,
        Method::DELETE,
        &format!("{}/{a_id}", admin_b.at(CONNECTIONS)),
        None,
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::NOT_FOUND,
        "WYRD_SPEC_404_NOT_FOUND",
    );
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let session = human_login(
        &srv,
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let access = session["access_token"].as_str().expect("access token");
    assert_v1_delegated_write_ok(&srv, access, "tenant-a-connection").await;

    // 4. A human connection keyed by anything but the OIDC `sub` is refused,
    //    and the old Human writers are refused; Workload writes remain.
    let mut email_subject = connection_input(PUBLIC_HUMAN_CLIENT, "Public", None, None);
    email_subject["claim_mapping"]["subject"] = Value::from("email");
    let (status, body) = call_json(
        &srv,
        &admin_a.token,
        Method::PUT,
        CANDIDATE,
        Some(email_subject),
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::BAD_REQUEST,
        "WYRD_SPEC_400_VALIDATION",
    );
    let (status, body) = call_json(
        &srv,
        &admin_a.token,
        Method::POST,
        "/v1/tenants/test-tenant-1/admin/trusted-issuers",
        Some(serde_json::json!({
            "issuer": keycloak_issuer(),
            "expected_audience": PUBLIC_HUMAN_CLIENT,
            "client_id": PUBLIC_HUMAN_CLIENT,
            "client_auth": "Public",
            "claim_mapping": { "subject": "sub" },
            "principal_kind": "human",
        })),
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::BAD_REQUEST,
        "WYRD_AUTH_400_HUMAN_CONNECTION_REQUIRED",
    );
    let admin_environment = [("WYRD_ACCESS_TOKEN", admin_a.token.clone())];
    let refused = wyrd_cli(
        trusted_issuer_add_args(&server_url, "Public", "Human"),
        &admin_environment,
    )
    .await;
    assert_eq!(
        cli_error_code(&refused).as_deref(),
        Some("WYRD_AUTH_400_HUMAN_CONNECTION_REQUIRED"),
        "the CLI refuses a Human issuer: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_cli_succeeded(
        &wyrd_cli(
            trusted_issuer_add_args(&server_url, "Public", "Workload"),
            &admin_environment,
        )
        .await,
        "a Workload issuer is still authored through the CLI",
    );

    // 5. The served contract publishes the connection surface.
    let openapi = srv
        .oneshot(
            Request::builder()
                .uri("/openapi.json")
                .body(Body::empty())
                .expect("openapi request builds"),
        )
        .await
        .expect("openapi responds");
    let document: Value = serde_json::from_slice(
        &to_bytes(openapi.into_body(), 16 * 1024 * 1024)
            .await
            .expect("openapi body reads"),
    )
    .expect("openapi is JSON");
    for (path, method) in [
        (CONNECTIONS, "get"),
        (CANDIDATE, "put"),
        (CANDIDATE_TEST, "post"),
        (CANDIDATE_ACTIVATE, "post"),
        (ACTIVE_DEACTIVATE, "post"),
        (
            "/v1/tenants/test-tenant-1/identity/oidc/connections/{id}",
            "delete",
        ),
    ] {
        let path = path.replacen("/test-tenant-1/", "/{tenantKey}/", 1);
        assert!(
            document["paths"][&path][method].is_object(),
            "served OpenAPI publishes {method} {path}"
        );
    }

    // 6. Deactivation stops login at once; removal tombstones the record.
    let (status, body) =
        call_json(&srv, &admin_a.token, Method::POST, ACTIVE_DEACTIVATE, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "deactivates: {body}");
    assert_eq!(login_refusal(&srv).await, "WYRD_AUTH_401_INVALID_TOKEN");
    let (status, body) = call_json(
        &srv,
        &admin_a.token,
        Method::DELETE,
        &format!("{CONNECTIONS}/{a_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "removes: {body}");
    let (status, body) = call_json(
        &srv,
        &admin_a.token,
        Method::DELETE,
        &format!("{CONNECTIONS}/{a_id}"),
        None,
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::NOT_FOUND,
        "WYRD_SPEC_404_NOT_FOUND",
    );
    let (_, listed) = call_json(&srv, &admin_a.token, Method::GET, CONNECTIONS, None).await;
    assert!(
        listed["active"].is_null() && listed["candidate"].is_null(),
        "{listed}"
    );
    let (_, listed_b) = call_json(
        &srv,
        &admin_b.token,
        Method::GET,
        &admin_b.at(CONNECTIONS),
        None,
    )
    .await;
    assert_eq!(
        listed_b["active"]["id"], active_b["id"],
        "tenant B is untouched"
    );

    srv.await_audit_retained()
        .await
        .expect("tenant A audit publishes");
    let decisions = srv
        .retained_audit_records(
            tenant_a,
            "operation, outcome",
            "operation LIKE 'identity.oidc.%'",
        )
        .await
        .expect("retained audit reads");
    let decisions: Vec<(String, String)> = decisions
        .into_iter()
        .map(|row| {
            (
                row[0].clone().unwrap_or_default(),
                row[1].clone().unwrap_or_default().to_lowercase(),
            )
        })
        .collect();
    for (operation, outcome) in [
        ("identity.oidc.connections.list", "denied"),
        ("identity.oidc.candidate.put", "denied"),
        ("identity.oidc.candidate.put", "allowed"),
        ("identity.oidc.candidate.test", "allowed"),
        ("identity.oidc.candidate.tested", "allowed"),
        ("identity.oidc.candidate.activate", "allowed"),
        ("identity.oidc.active.deactivate", "allowed"),
        ("identity.oidc.connection.remove", "allowed"),
    ] {
        assert!(
            decisions
                .iter()
                .any(|(op, out)| op == operation && out == outcome),
            "retained audit records {operation} {outcome}: {decisions:?}"
        );
    }
    let audit_text = format!("{decisions:?}");
    assert!(!audit_text.contains(CONFIDENTIAL_HUMAN_SECRET));

    srv.shutdown().await.expect("server shuts down cleanly");
}

/// Run one explicit routine wrapping-key maintenance pass on `replica`, as a
/// platform administrator's `POST /platform/stored-secrets/maintenance` does.
///
/// # Panics
/// Panics when the pass fails or leaves an envelope behind.
async fn routine_pass(replica: &WyrdTestServer) {
    let report = wyrd_server::components::platform::stored_secrets::StoredSecretMaintenance::new(
        replica.operator_pool().clone(),
        replica.state().auth.kms.clone(),
    )
    .run(
        wyrd_spec::security::stored_secret::StoredSecretMaintenanceMode::Routine,
        None,
        std::time::Duration::from_secs(30),
    )
    .await
    .expect("the pass reads the catalog");
    assert_eq!(report.remaining, 0, "the pass moved everything: {report:?}");
}

/// Candidate lifecycle, secret rotation, and replica safety for one tenant.
///
/// Two replicas share one database and one `[kms]` key directory. Replica A
/// seals with active key K1 and retains K2; the journey proves:
///   1. an unsafe issuer (cloud metadata address) stages but fails its test
///      before any connection, and a stale `expected_revision` conflicts;
///   2. a candidate with a wrong secret begins its test, but the provider
///      refuses the test sign-in's code exchange (`401 INVALID_TOKEN`), so
///      it stays untested and cannot be activated;
///   3. the fixed candidate's stamp lasts fifteen minutes, a malformed
///      recovery key and one without `identity_connections:write` are
///      refused;
///   4. two concurrent activations of the same revision, recovered by a
///      principal distinct from the bearer caller, yield exactly one winner;
///   5. replica B boots with K2 as the active key and K1 retained, which moves
///      no stored secret; an explicit routine pass on B rewraps it under K2,
///      and both replicas still sign alice in;
///   6. A, still sealing with K1, stages a late secret after B's pass; A,
///      the only K1 writer, is then shut down, so the final explicit pass on
///      K2-writing B runs with no K1 writer left in service,
///      leaves every stored secret current under K2, and a replica holding
///      only K2 then signs alice in;
///   7. from then on only K2 writers serve: a same-issuer secret rotation
///      staged on B is activated by the recovery principal and served by the
///      K2-only replica at once, and deactivation on B stops login there;
///   8. retained audit history attributes each recovery decision to its
///      principal and verified credential: Denied for the underprivileged key, Allowed for
///      each successful activation, and nothing for the malformed key.
///
/// # Panics
/// Panics when any step deviates from the contract above.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn tenant_connection_rotation_journey() {
    use std::os::unix::fs::PermissionsExt as _;

    use base64::Engine as _;
    let keys = tempfile::tempdir().expect("key directory");
    for (name, byte) in [("k1", 0x11_u8), ("k2", 0x22_u8)] {
        let path = keys.path().join(name);
        std::fs::write(
            &path,
            base64::engine::general_purpose::STANDARD.encode([byte; 32]),
        )
        .expect("key file writes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    let keyring = |active: &str, retained: &[&str]| KmsConfig {
        backend: Some(KmsBackendKind::File),
        active_key: Some(active.to_owned()),
        retained_keys: retained.iter().map(|key| (*key).to_owned()).collect(),
        key_dir: Some(keys.path().to_path_buf()),
        ..KmsConfig::default()
    };
    let replica_a = WyrdTestServerBuilder::default()
        .with_kms_for_test(keyring("k1", &["k2"]))
        .start_in_process()
        .await
        .expect("replica A starts");
    let tenant = replica_a.data_tenant_id();
    let admin = tenant_admin(&replica_a, tenant, "rotation-admin").await;
    let token = admin.token.as_str();

    // 1. Unsafe discovery fails closed; stale revisions conflict.
    let mut unsafe_input = connection_input(PUBLIC_HUMAN_CLIENT, "Public", None, None);
    unsafe_input["issuer"] = "https://169.254.169.254".into();
    let (status, staged) = call_json(
        &replica_a,
        token,
        Method::PUT,
        CANDIDATE,
        Some(unsafe_input),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "staging does no provider IO: {staged}"
    );
    assert_eq!(staged["revision"], 1);
    let (status, body) = call_json(
        &replica_a,
        token,
        Method::POST,
        CANDIDATE_TEST,
        Some(serde_json::json!({ "expected_revision": 1 })),
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::SERVICE_UNAVAILABLE,
        "WYRD_AUTH_503_DISCOVERY_UNAVAILABLE",
    );
    let (status, body) = call_json(
        &replica_a,
        token,
        Method::PUT,
        CANDIDATE,
        Some(connection_input(PUBLIC_HUMAN_CLIENT, "Public", None, None)),
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::CONFLICT,
        "WYRD_AUTH_409_CONNECTION_CONFLICT",
    );

    // 2. A wrong secret fails the test: the provider refuses the sign-in's
    //    code exchange, and the candidate stays untested.
    let (status, staged) = call_json(
        &replica_a,
        token,
        Method::PUT,
        CANDIDATE,
        Some(connection_input(
            CONFIDENTIAL_HUMAN_CLIENT,
            "SecretPost",
            Some("not-the-secret"),
            Some(1),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "candidate replaces: {staged}");
    assert_eq!(staged["revision"], 2);
    let (status, begun) = begin_test(&replica_a, token, CANDIDATE_TEST, 2).await;
    assert_eq!(status, StatusCode::OK, "the test begins: {begun}");
    let reply = finish_test_sign_in(&replica_a, &begun).await;
    assert_refused(
        reply.status,
        &reply.problem(),
        StatusCode::UNAUTHORIZED,
        "WYRD_AUTH_401_INVALID_TOKEN",
    );
    let (_, listed) = call_json(&replica_a, token, Method::GET, CONNECTIONS, None).await;
    assert!(
        listed["candidate"]["tested_until"].is_null(),
        "a failed test leaves the candidate untested: {listed}"
    );
    let (status, body) = call_json(
        &replica_a,
        token,
        Method::POST,
        CANDIDATE_ACTIVATE,
        Some(activation(2, &admin.api_key)),
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::CONFLICT,
        "WYRD_AUTH_409_CONNECTION_NOT_TESTED",
    );

    // 3. The fixed candidate tests for fifteen minutes; activation still
    //    needs a qualifying recovery key and a durable audit decision.
    let (status, staged) = call_json(
        &replica_a,
        token,
        Method::PUT,
        CANDIDATE,
        Some(connection_input(
            CONFIDENTIAL_HUMAN_CLIENT,
            "SecretPost",
            Some(CONFIDENTIAL_HUMAN_SECRET),
            Some(2),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "candidate replaces: {staged}");
    assert!(
        staged["tested_until"].is_null(),
        "a replaced candidate is untested"
    );
    let (status, begun) = begin_test(&replica_a, token, CANDIDATE_TEST, 3).await;
    assert_eq!(status, StatusCode::OK, "the test begins: {begun}");
    let pool = replica_a
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let database_now = "SELECT statement_timestamp()";
    let before: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(database_now)
        .fetch_one(&pool)
        .await
        .expect("database clock reads");
    assert_test_completion(&finish_test_sign_in(&replica_a, &begun).await);
    let after: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(database_now)
        .fetch_one(&pool)
        .await
        .expect("database clock reads");
    let (_, tested) = call_json(&replica_a, token, Method::GET, CONNECTIONS, None).await;
    assert_eq!(tested["candidate"]["tested_revision"], 3);
    let tested_until: chrono::DateTime<chrono::Utc> =
        serde_json::from_value(tested["candidate"]["tested_until"].clone())
            .expect("tested_until is a timestamp");
    let lasts = ChronoDuration::minutes(15);
    assert!(
        before + lasts <= tested_until && tested_until <= after + lasts,
        "the stamp lasts fifteen minutes from the test on PostgreSQL's clock: \
         {before} + 15m <= {tested_until} <= {after} + 15m"
    );
    let non_admin = replica_a
        .bootstrap_service_in_tenant(tenant, "rotation-editor", &["editor"])
        .await
        .expect("non-admin bootstraps");
    let recovery_admin = replica_a
        .bootstrap_service_in_tenant(tenant, "rotation-recovery-admin", &["admin"])
        .await
        .expect("recovery admin bootstraps");
    let recovery_key = recovery_admin
        .api_key()
        .expect("recovery admin has a key")
        .clone();
    let (status, body) = call_json(
        &replica_a,
        token,
        Method::POST,
        CANDIDATE_ACTIVATE,
        Some(activation(3, &SecretString::from("not-a-wyrd-api-key"))),
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::CONFLICT,
        "WYRD_AUTH_409_CONNECTION_CONFLICT",
    );
    let (status, body) = call_json(
        &replica_a,
        token,
        Method::POST,
        CANDIDATE_ACTIVATE,
        Some(activation(
            3,
            non_admin.api_key().expect("non-admin has a key"),
        )),
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::CONFLICT,
        "WYRD_AUTH_409_CONNECTION_CONFLICT",
    );
    assert!(
        !body.to_string().contains(
            non_admin
                .api_key()
                .expect("non-admin has a key")
                .expose_secret()
        ),
        "the refusal never echoes the recovery key"
    );

    let superuser = replica_a
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");

    // 4. Concurrent activations of one revision have exactly one winner.
    let first = call_json(
        &replica_a,
        token,
        Method::POST,
        CANDIDATE_ACTIVATE,
        Some(activation(3, &recovery_key)),
    );
    let second = call_json(
        &replica_a,
        token,
        Method::POST,
        CANDIDATE_ACTIVATE,
        Some(activation(3, &recovery_key)),
    );
    let ((first_status, first_body), (second_status, second_body)) = tokio::join!(first, second);
    let mut statuses = [first_status, second_status];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::CONFLICT],
        "exactly one activation wins: {first_body} / {second_body}"
    );

    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let session = human_login(
        &replica_a,
        &keycloak,
        CONFIDENTIAL_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    assert_v1_delegated_write_ok(
        &replica_a,
        session["access_token"].as_str().expect("access token"),
        "rotation-k1",
    )
    .await;

    // 5. Replica B switches the write key to K2; activation moves nothing,
    //    and an explicit routine pass on B rewraps the secret.
    let under_k1 = replica_a
        .human_connection_secret_ciphertext(tenant, "Active")
        .await
        .expect("ciphertext reads")
        .expect("active connection stores a secret");
    let k2_only = WyrdKms::new(&keyring("k2", &[]), false).expect("K2 facade builds");
    assert!(
        !k2_only.is_current(&under_k1).expect("a common envelope"),
        "K1 sealed the first secret"
    );
    let replica_b = replica_a
        .start_replica(WyrdTestServerBuilder::default().with_kms_for_test(keyring("k2", &["k1"])))
        .await
        .expect("replica B starts");
    assert_eq!(
        replica_a
            .human_connection_secret_ciphertext(tenant, "Active")
            .await
            .expect("ciphertext reads")
            .as_deref(),
        Some(under_k1.as_slice()),
        "activation alone moved no stored secret"
    );
    routine_pass(&replica_b).await;
    let under_k2 = replica_a
        .human_connection_secret_ciphertext(tenant, "Active")
        .await
        .expect("ciphertext reads")
        .expect("active connection stores a secret");
    assert_ne!(
        under_k1, under_k2,
        "the routine pass rewrapped the stored secret"
    );
    assert!(
        k2_only.is_current(&under_k2).expect("a common envelope"),
        "the rewrapped secret references only the active key"
    );
    for (replica, label) in [(&replica_a, "rotation-a"), (&replica_b, "rotation-b")] {
        let session = human_login(
            replica,
            &keycloak,
            CONFIDENTIAL_HUMAN_CLIENT,
            "alice",
            "alice-password",
        )
        .await;
        assert_v1_delegated_write_ok(
            replica,
            session["access_token"].as_str().expect("access token"),
            label,
        )
        .await;
    }

    // 6. A still seals with K1 after B's pass reported nothing left: a late
    //    K1 write. A is then taken out of service, so no K1 writer remains;
    //    a final explicit pass on K2-writing B reseals the late write, and a
    //    K2-only replica then serves login.
    let (status, late) = call_json(
        &replica_a,
        token,
        Method::PUT,
        CANDIDATE,
        Some(connection_input(
            CONFIDENTIAL_HUMAN_CLIENT,
            "SecretPost",
            Some(CONFIDENTIAL_HUMAN_SECRET),
            None,
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "A stages a late candidate: {late}");
    let late_under_k1 = replica_a
        .human_connection_secret_ciphertext(tenant, "Candidate")
        .await
        .expect("ciphertext reads")
        .expect("the late candidate stores a secret");
    assert!(
        !k2_only
            .is_current(&late_under_k1)
            .expect("a common envelope"),
        "A sealed the late write under K1"
    );
    let mut recovery_decisions = activation_decisions(&replica_a, tenant).await;
    replica_a
        .shutdown()
        .await
        .expect("replica A, the last K1 writer, shuts down");
    routine_pass(&replica_b).await;
    for state in ["Active", "Candidate"] {
        let sealed = replica_b
            .human_connection_secret_ciphertext(tenant, state)
            .await
            .expect("ciphertext reads")
            .expect("the connection stores a secret");
        assert!(
            k2_only.is_current(&sealed).expect("a common envelope"),
            "the final pass left the {state} secret current under K2"
        );
    }
    let replica_k2 = replica_b
        .start_replica(WyrdTestServerBuilder::default().with_kms_for_test(keyring("k2", &[])))
        .await
        .expect("a K2-only replica starts once nothing needs K1");
    let session = human_login(
        &replica_k2,
        &keycloak,
        CONFIDENTIAL_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    assert_v1_delegated_write_ok(
        &replica_k2,
        session["access_token"].as_str().expect("access token"),
        "rotation-k2-only",
    )
    .await;

    // 7. A same-issuer secret rotation on B survives a failed recovery
    //    decision append unchanged, then is served by the K2-only replica
    //    without restart.
    let (_, before) = call_json(&replica_b, token, Method::GET, CONNECTIONS, None).await;
    let (status, staged) = call_json(
        &replica_b,
        token,
        Method::PUT,
        CANDIDATE,
        Some(connection_input(
            CONFIDENTIAL_HUMAN_CLIENT,
            "SecretPost",
            Some(CONFIDENTIAL_HUMAN_SECRET),
            before["candidate"]["revision"].as_u64(),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "B stages the rotation: {staged}");
    let revision = staged["revision"].as_u64().expect("candidate revision");
    let (status, begun) = begin_test(&replica_b, token, CANDIDATE_TEST, revision).await;
    assert_eq!(status, StatusCode::OK, "the rotation test begins: {begun}");
    assert_test_completion(&finish_test_sign_in(&replica_b, &begun).await);
    let (status, rotated) = call_json(
        &replica_b,
        token,
        Method::POST,
        CANDIDATE_ACTIVATE,
        Some(activation(revision, &recovery_key)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the rotation activates: {rotated}");
    let (_, listed) = call_json(&replica_k2, token, Method::GET, CONNECTIONS, None).await;
    assert_eq!(
        listed["active"]["id"], rotated["id"],
        "the K2-only replica serves B's activation"
    );
    assert_eq!(listed["active"]["revision"], 5);
    let session = human_login(
        &replica_k2,
        &keycloak,
        CONFIDENTIAL_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    assert!(
        session["access_token"].is_string(),
        "the K2-only replica signs in through the rotated connection"
    );
    let (status, body) = call_json(&replica_b, token, Method::POST, ACTIVE_DEACTIVATE, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "B deactivates: {body}");
    assert_eq!(
        login_refusal(&replica_k2).await,
        "WYRD_AUTH_401_INVALID_TOKEN"
    );

    // 8. Each recovery decision is retained on the canonical audit path,
    //    attributed to the recovery principal and its verified credential;
    //    the malformed key left none. The rows are compared per principal in
    //    decision order: A's, read before it stopped, then B's.
    recovery_decisions.extend(activation_decisions(&replica_b, tenant).await);
    let admin_id = principal_id_of(token);
    let runtime_id = non_admin.id().as_uuid().to_string();
    let recovery_id = recovery_admin.id().as_uuid().to_string();
    let decisions_of = |principal: &str| -> Vec<(Option<String>, String, String)> {
        recovery_decisions
            .iter()
            .filter(|(id, ..)| id == principal)
            .map(|(_, credential, permission, outcome)| {
                (credential.clone(), permission.clone(), outcome.clone())
            })
            .collect()
    };
    let write = "identity_connections:write".to_owned();
    assert_eq!(
        decisions_of(&runtime_id),
        vec![(
            Some(api_key_id(&superuser, &non_admin).await),
            write.clone(),
            "denied".to_owned()
        )],
        "the underprivileged recovery key is audited as Denied: {recovery_decisions:?}"
    );
    let allowed = (
        Some(api_key_id(&superuser, &recovery_admin).await),
        write,
        "allowed".to_owned(),
    );
    assert_eq!(
        decisions_of(&recovery_id),
        vec![allowed.clone(), allowed],
        "each successful activation audits its recovery principal once: \
         {recovery_decisions:?}"
    );
    assert!(
        recovery_decisions
            .iter()
            .all(|(id, ..)| [&admin_id, &runtime_id, &recovery_id].contains(&id)),
        "no decision is attributed to an unresolved key: {recovery_decisions:?}"
    );

    replica_k2
        .shutdown()
        .await
        .expect("K2-only replica shuts down");
    replica_b.shutdown().await.expect("replica B shuts down");
}

/// Read the id of `principal`'s one API key — the credential id its
/// verified recovery decisions are attributed to — as superuser.
///
/// # Panics
/// Panics when the read fails or the principal has no single key.
async fn api_key_id(superuser: &PgPool, principal: &Bootstrap) -> String {
    sqlx::query_scalar::<_, String>(
        "SELECT id::text FROM wyrd.auth_api_keys WHERE principal_id = $1",
    )
    .bind(principal.id().as_uuid())
    .fetch_one(superuser)
    .await
    .expect("the principal's key id reads")
}

/// Count the refresh rows ever issued to `principal_id`, read as superuser so
/// the count sees every tenant row regardless of session state.
///
/// # Panics
/// Panics when the superuser pool or the read fails.
async fn refresh_rows(srv: &WyrdTestServer, principal_id: &str) -> i64 {
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.auth_refresh_tokens WHERE principal_id = $1::uuid",
    )
    .bind(principal_id)
    .fetch_one(&superuser)
    .await
    .expect("refresh rows read")
}

/// Assert `refresh_token` no longer renews on `srv` and that the refusal
/// inserted no successor for its principal.
///
/// # Panics
/// Panics when the refresh is not `400 invalid_grant`, it returns any token,
/// or a refresh row was added.
async fn assert_refresh_cut_off(srv: &WyrdTestServer, session: &Value, label: &str) {
    let principal = principal_id_of(session["access_token"].as_str().expect("access token"));
    let before = refresh_rows(srv, &principal).await;
    let (status, body) = post_refresh(
        srv,
        session["refresh_token"].as_str().expect("refresh token"),
    )
    .await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &Value::from("invalid_grant")),
        "{label}: a stale session no longer renews: {body}"
    );
    assert!(
        body.get("refresh_token").is_none() && body.get("access_token").is_none(),
        "{label}: a stale session gets no successor: {body}"
    );
    assert_eq!(
        refresh_rows(srv, &principal).await,
        before,
        "{label}: the refusal inserted no refresh row"
    );
}

/// Human sessions end with the connection revision they signed in through,
/// across replicas.
///
/// Replica A signs alice in; replica B then changes the tenant's connection,
/// and A must refuse to renew the old session without minting a successor:
///   1. a session renews on B while its connection is unchanged;
///   2. B replaces the Active connection, and A refuses the old session;
///   3. B deactivates, and A refuses the session minted by the replacement;
///   4. B removes a freshly activated connection, and A refuses its session;
///   5. a callback paused after provider authentication — held on the User's
///      refresh-family lock while B's deactivation commits — then fences on
///      the connection slot, returns the browser to the tenant sign-in page,
///      and commits no browser session, role change, login audit, or refresh
///      row.
///
/// # Panics
/// Panics when any step deviates from the contract above.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn tenant_connection_session_cutoff_journey() {
    let replica_a = WyrdTestServerBuilder::default()
        .start_in_process()
        .await
        .expect("replica A starts");
    let replica_b = replica_a
        .start_replica(WyrdTestServerBuilder::default())
        .await
        .expect("replica B starts");
    let tenant = replica_a.data_tenant_id();
    let admin = tenant_admin(&replica_a, tenant, "cutoff-admin").await;
    let token = admin.token.as_str();
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let sign_in = || {
        human_login(
            &replica_a,
            &keycloak,
            PUBLIC_HUMAN_CLIENT,
            "alice",
            "alice-password",
        )
    };

    // 1. An unchanged connection renews on the other replica.
    activate_keycloak_connection(&replica_b, &admin, PUBLIC_HUMAN_CLIENT, "Public", None).await;
    let first = sign_in().await;
    let (status, renewed) = post_refresh(
        &replica_b,
        first["refresh_token"].as_str().expect("refresh token"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "B renews an A session: {renewed}");

    // 2. Replacement on B cuts off the renewed session on A.
    activate_keycloak_connection(&replica_b, &admin, PUBLIC_HUMAN_CLIENT, "Public", None).await;
    assert_refresh_cut_off(&replica_a, &first, "replacement").await;

    // 3. Deactivation on B cuts off the replacement's session on A.
    let second = sign_in().await;
    let (status, body) = call_json(&replica_b, token, Method::POST, ACTIVE_DEACTIVATE, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "B deactivates: {body}");
    assert_refresh_cut_off(&replica_a, &second, "deactivation").await;

    // 4. Removal on B cuts off the removed connection's session on A.
    let active =
        activate_keycloak_connection(&replica_b, &admin, PUBLIC_HUMAN_CLIENT, "Public", None).await;
    let third = sign_in().await;
    let id = active["id"].as_str().expect("active connection id");
    let (status, body) = call_json(
        &replica_b,
        token,
        Method::DELETE,
        &format!("{CONNECTIONS}/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "B removes: {body}");
    assert_refresh_cut_off(&replica_a, &third, "removal").await;

    // 5. A login paused after provider IO is refused once deactivation
    // commits, and commits nothing.
    activate_keycloak_connection(&replica_b, &admin, PUBLIC_HUMAN_CLIENT, "Public", None).await;
    let principal = principal_id_of(
        sign_in().await["access_token"]
            .as_str()
            .expect("access token"),
    );
    let superuser = replica_a
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let committed = || async {
        let rows = sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM wyrd.auth_refresh_tokens
                      WHERE principal_id = $1::uuid),
                    (SELECT count(*) FROM wyrd.auth_browser_sessions
                      WHERE principal_id = $1::uuid),
                    (SELECT count(*) FROM wyrd.auth_role_bindings WHERE user_id = $1::uuid)",
        )
        .bind(&principal)
        .fetch_one(&superuser)
        .await
        .expect("committed effects read");
        let audits = retained_decisions(
            &replica_a,
            tenant,
            "operation IN ('auth.login', 'auth.user.roles.sync')",
        )
        .await;
        (rows, audits)
    };
    let before = committed().await;
    let provider = authorization_code(
        &replica_a,
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    // The same key `lock_refresh_family` derives for this User.
    let family: i64 = sqlx::query_scalar(
        "SELECT hashtextextended(
             'wyrd.auth_refresh_tokens:' || $1::uuid::text || ':user:' || $2::uuid::text, 0)",
    )
    .bind(tenant.as_uuid())
    .bind(&principal)
    .fetch_one(&superuser)
    .await
    .expect("family lock key derives");
    let mut hold = superuser.begin().await.expect("hold transaction begins");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(family)
        .execute(&mut *hold)
        .await
        .expect("the User's refresh family locks");
    let release = async {
        let deadline = tokio::time::Instant::now() + StdDuration::from_secs(30);
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks
                  WHERE locktype = 'advisory' AND NOT granted
                    AND ((classid::bigint << 32) | objid::bigint) = $1)",
            )
            .bind(family)
            .fetch_one(&superuser)
            .await
            .expect("lock waiters read");
            if waiting {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the callback never reached its family lock"
            );
            tokio::time::sleep(StdDuration::from_millis(20)).await;
        }
        let (status, body) =
            call_json(&replica_b, token, Method::POST, ACTIVE_DEACTIVATE, None).await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "B deactivates mid-callback: {body}"
        );
        hold.commit().await.expect("hold releases");
    };
    let (reply, ()) = tokio::join!(
        callback_reply(
            &replica_a,
            &provider.code,
            &provider.state,
            provider.iss.as_deref(),
            Some(&provider.binding),
        ),
        release
    );
    assert_browser_refused(&reply, FIXTURE_TENANT_SLUG);
    assert_eq!(
        committed().await,
        before,
        "the in-flight login committed no session, code, role, or login audit"
    );

    replica_b.shutdown().await.expect("replica B shuts down");
    replica_a.shutdown().await.expect("replica A shuts down");
}

// ─── Tenant human login and Wyrd authority ───────────────────────────────────

/// The second Keycloak realm: a distinct issuer whose `alice` shares the
/// first realm's email, used to switch a tenant's provider.
fn keycloak_second_issuer() -> String {
    format!("{}-2", keycloak_issuer().trim_end_matches('/'))
}

/// A connection input for the second realm's public `wyrd-human` client with
/// `group_role_map`.
fn second_provider_input(group_role_map: &HashMap<String, Vec<String>>) -> Value {
    serde_json::json!({
        "issuer": keycloak_second_issuer(),
        "client_id": PUBLIC_HUMAN_CLIENT,
        "client_auth": "Public",
        "client_secret": null,
        "claim_mapping": { "subject": "sub", "email": "email", "groups": "groups" },
        "group_role_map": group_role_map,
        "expected_revision": null,
    })
}

/// The real Card-write status through a fresh `writer` actor delegated by
/// `subject_jwt`: `201` only when the subject holds `card_write`.
///
/// # Panics
/// Panics when bootstrap, exchange, delegation, or the Card call fails.
async fn delegated_write_decision(
    srv: &WyrdTestServer,
    subject_jwt: &str,
    label: &str,
) -> StatusCode {
    let (delegated, _) = delegate_through_writer(srv, subject_jwt, label).await;
    card_write_status(srv, &delegated, label).await
}

/// Number of role grants recorded for the user `principal_id`.
///
/// # Panics
/// Panics when the query fails.
async fn user_role_count(srv: &WyrdTestServer, principal_id: &str) -> i64 {
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    sqlx::query_scalar("SELECT count(*) FROM wyrd.auth_role_bindings WHERE user_id = $1::uuid")
        .bind(principal_id)
        .fetch_one(&superuser)
        .await
        .expect("user roles read")
}

/// Tenant human browser login end to end through the browser login
/// transaction, the common callback, and the Rust-owned session cookie:
///   1. alice signs in: `POST /auth/browser/login` returns the provider URL
///      and sets the login cookie, and the callback presented with it answers
///      `303` to `/t/{tenant}` with the tenant session cookie but no token or
///      provider code; the login state completes once and the session
///      resolves to alice;
///   2. the login created one user keyed by the Keycloak (issuer, subject);
///   3. alice's mapped group (`wyrd-admins` → `writer`) allows a delegated
///      write, while a call outside that grant (connection administration) is
///      refused;
///   4. bob, in no mapped group, signs in with zero role grants and his
///      delegated write is denied;
///   5. the successful issuance is retained on the canonical audit path.
///
/// # Panics
/// Panics when any step deviates from the contract above.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn tenant_human_login_journey() {
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let srv = Box::pin(human_server()).await;

    // 1. Begin, provider, 303 with the session cookie, once (asserted by
    // `complete_login`); the session names alice.
    let provider = authorization_code(
        &srv,
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let cookie = complete_login(&srv, &provider).await;
    let (status, sessions) = browser_session(&srv, FIXTURE_TENANT_SLUG, &cookie).await;
    assert_eq!(status, StatusCode::OK, "the session is live: {sessions}");
    let browser_alice = sessions["sessions"][0]["principal_id"]
        .as_str()
        .expect("the session names its principal")
        .to_owned();
    assert_eq!(sessions["sessions"][0]["credential"], "sso", "{sessions}");
    let session = human_login(
        &srv,
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let access = session["access_token"].as_str().expect("access token");
    let alice = principal_id_of(access);
    assert_eq!(browser_alice, alice, "both logins are the same user");

    // 2. One user, keyed by the verified (issuer, subject).
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let identities: Vec<(String, String)> = sqlx::query_as(
        "SELECT issuer, subject FROM wyrd.auth_user_identities WHERE user_id = $1::uuid",
    )
    .bind(&alice)
    .fetch_all(&superuser)
    .await
    .expect("identities read");
    assert_eq!(identities.len(), 1, "one identity: {identities:?}");
    assert_eq!(
        identities[0].0.trim_end_matches('/'),
        keycloak_issuer().trim_end_matches('/')
    );

    // 3. The mapped group allows; outside the grant is refused.
    assert_v1_delegated_write_ok(&srv, access, "tenant-login-alice").await;
    let (status, body) = call_json(&srv, access, Method::GET, CONNECTIONS, None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "writer cannot administer connections: {body}"
    );

    // 4. An unmapped subject has no authority.
    let bob = human_login(&srv, &keycloak, PUBLIC_HUMAN_CLIENT, "bob", "wyrd-test").await;
    let bob_access = bob["access_token"].as_str().expect("bob access token");
    let bob_id = principal_id_of(bob_access);
    assert_ne!(bob_id, alice, "bob is a separate user");
    assert_eq!(user_role_count(&srv, &bob_id).await, 0, "bob has no grants");
    assert_eq!(
        delegated_write_decision(&srv, bob_access, "tenant-login-bob").await,
        StatusCode::FORBIDDEN,
        "an unmapped subject cannot write"
    );

    // 5. The issuance decision is on the canonical audit path.
    let allowed = retained_decisions(
        &srv,
        srv.data_tenant_id(),
        &format!(
            "operation = 'auth.login' AND outcome = 'allowed' \
             AND sub_principal_id = '{alice}'"
        ),
    )
    .await;
    assert!(allowed >= 1, "alice's browser sign-in is audited");

    srv.shutdown().await.expect("server shuts down");
}

/// Ed25519 key the mock provider signs ID tokens with, and its JWKS `x`.
const MOCK_SIGNING_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEID78cHNjuFihX8aWPytQRoR2iUKHVXgdh92bcTcjQTYV\n-----END PRIVATE KEY-----\n";
/// Public half of [`MOCK_SIGNING_KEY`] as a JWK `x`.
const MOCK_SIGNING_X: &str = "WhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ-DZ8Vw";
/// An Ed25519 key the mock provider does not publish.
const FOREIGN_SIGNING_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIPNZb/xl9U5jhHGkOTPVsxugPf3cN1/NZDDcvMG8Vczw\n-----END PRIVATE KEY-----\n";
/// Client id the seeded mock connection records.
const MOCK_CLIENT_ID: &str = "wyrd-fixture";

/// Serve discovery and JWKS for the mock provider, and answer the token
/// endpoint with `token_response`.
async fn mount_mock_provider(
    server: &wiremock::MockServer,
    token_response: wiremock::ResponseTemplate,
) {
    mount_mock_provider_advertising(server, token_response, &["EdDSA"]).await;
}

/// [`mount_mock_provider`] whose discovery advertises `algorithms` as its
/// ID-token signing algorithms.
async fn mount_mock_provider_advertising(
    server: &wiremock::MockServer,
    token_response: wiremock::ResponseTemplate,
    algorithms: &[&str],
) {
    let discovery = mock_discovery(&server.uri(), algorithms);
    mount_mock_provider_discovering(server, token_response, discovery).await;
}

/// The mock provider's discovery document at `issuer`, advertising
/// `algorithms` and no RFC 9207 issuer-parameter support.
fn mock_discovery(issuer: &str, algorithms: &[&str]) -> Value {
    serde_json::json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "jwks_uri": format!("{issuer}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": algorithms,
    })
}

/// Reset `server`, then serve `discovery`, the mock JWKS, and
/// `token_response` from the token endpoint; clearing recorded requests lets
/// a journey count the token calls of exactly one callback.
async fn mount_mock_provider_discovering(
    server: &wiremock::MockServer,
    token_response: wiremock::ResponseTemplate,
    discovery: Value,
) {
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(discovery))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "keys": [{ "kty": "OKP", "crv": "Ed25519", "kid": "mock-1", "x": MOCK_SIGNING_X }]
        })))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(token_response)
        .mount(server)
        .await;
}

/// Sign `claims` as an ID token with `header` and the Ed25519 `pem`.
///
/// # Panics
/// Panics when `pem` is not a valid Ed25519 private key in PEM form, or when
/// `jsonwebtoken` cannot encode the token, such as when `header` names an
/// algorithm the Ed25519 key cannot sign with.
fn sign_id_token(header: &jsonwebtoken::Header, claims: &Value, pem: &str) -> String {
    let key = jsonwebtoken::EncodingKey::from_ed_pem(pem.as_bytes()).expect("key parses");
    jsonwebtoken::encode(header, claims, &key).expect("token signs")
}

/// A token endpoint reply carrying `id_token`.
fn id_token_reply(id_token: &str) -> wiremock::ResponseTemplate {
    wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "access_token": "provider-access",
        "token_type": "Bearer",
        "id_token": id_token,
    }))
}

/// Give `tenant` an Active connection to the mock provider at `issuer`.
///
/// # Panics
/// Panics when seeding fails.
async fn seed_mock_connection(srv: &WyrdTestServer, tenant: DataTenantId, issuer: &str) {
    let mut conn = srv
        .tenant_conn_for(tenant)
        .await
        .expect("tenant conn opens");
    let binding = wyrd_dev_fixtures::pg::seed_active_human_connection(&mut conn)
        .await
        .expect("connection seeds");
    conn.commit().await.expect("seed commits");
    sqlx::query(
        "UPDATE wyrd.auth_human_connections SET issuer_url = $1, jwks_uri = $2 \
          WHERE connection_id = $3",
    )
    .bind(issuer)
    .bind(format!("{issuer}/jwks"))
    .bind(binding.connection_id)
    .execute(
        &srv.pg_fixture()
            .superuser_pool()
            .expect("superuser pool opens"),
    )
    .await
    .expect("connection points at the mock provider");
}

/// Begin a browser sign-in for `slug` and return its login-cookie binding
/// and the state and nonce of the provider redirect.
///
/// # Panics
/// Panics when the sign-in does not begin with a state and nonce.
async fn begin_mock_login(srv: &WyrdTestServer, slug: &str) -> (String, String, String) {
    let begun = begin_browser_login(srv, slug).await;
    let url = begun.authorization_url;
    let query = |name: &str| {
        url.query_pairs().find(|(key, _)| key == name).map_or_else(
            || panic!("the provider redirect carries {name}: {url}"),
            |(_, value)| value.into_owned(),
        )
    };
    (begun.binding, query("state"), query("nonce"))
}

/// Assert a token-endpoint reply is the RFC 6749 §5.2 refusal `error` with
/// `status`, carrying no token.
///
/// # Panics
/// Panics when the reply differs.
fn assert_oauth_refusal(reply: &(StatusCode, Value), status: StatusCode, error: &str, label: &str) {
    assert_eq!(reply.0, status, "{label}: {}", reply.1);
    assert_eq!(reply.1["error"], error, "{label}: {}", reply.1);
    assert!(
        reply.1.get("access_token").is_none(),
        "{label}: a refusal serves no token"
    );
}

/// The common callback and the token endpoint refuse every unusable login and
/// issue nothing:
///   1. a wrong (tampered), unknown, replayed, or expired state is
///      `400 INVALID_STATE`;
///   2. a provider return presented without the browser's login cookie, or
///      with another browser's, is refused to `/t/{tenant}/login?login=failed`
///      and spends its state;
///   3. the retired UI OAuth path is gone: no `/auth/authorize`, the
///      `authorization_code` grant is `unsupported_grant_type`, and the
///      `wyrd-ui` client is `401 invalid_client`;
///   4. a JSON token request is `invalid_request` and consumes nothing — the
///      same refresh token still rotates, with `Cache-Control: no-store`;
///   5. a login begun for tenant B under the same issuer completes into B
///      only;
///   6. against a mock provider: a nonce, issuer, audience, signature, or
///      algorithm mismatch, a validly signed token without `iat`, a
///      multi-audience token without `azp`, an untrusted additional audience
///      even when `azp` names the client, an `azp`
///      naming another client, a validly signed token whose algorithm
///      discovery did not advertise, an `HS256` token even when discovery
///      advertises `HS256` beside an asymmetric algorithm each return the
///      browser to the tenant sign-in page, a provider outage is answered as
///      `503 WYRD_AUTH_503_VERIFY_UNAVAILABLE` without a redirect, and none
///      leaves a session, User, identity, role grant, or refresh row, while a
///      valid single-audience token whose `azp` names the client signs in.
///
/// A discovered unsafe (cleartext or internal) provider URL is proven by the
/// `wyrd-auth` unit tests (`login::destination_tests`,
/// `callback::screening_tests`): the journey server is permissive toward
/// local providers so Keycloak is reachable.
///
/// # Panics
/// Panics when any step deviates from the contract above.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn tenant_callback_refusal_journey() {
    /// Builds the mock provider's token-endpoint response for one refusal
    /// case from the nonce the login began with, so each case can reply with a
    /// forged or failing token exchange.
    type Mutation<'a> = Box<dyn Fn(&str) -> wiremock::ResponseTemplate + 'a>;
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let srv = Box::pin(human_server()).await;
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let sign_in = || {
        authorization_code(
            &srv,
            &keycloak,
            PUBLIC_HUMAN_CLIENT,
            "alice",
            "alice-password",
        )
    };

    // 1. Wrong, unknown, replayed, and expired state.
    let provider = sign_in().await;
    let (status, body) = finish_callback(
        &srv,
        &provider.code,
        &format!("{}x", provider.state),
        provider.iss.as_deref(),
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::BAD_REQUEST,
        "WYRD_AUTH_400_INVALID_STATE",
    );
    let (status, body) = finish_callback(
        &srv,
        &provider.code,
        "never-issued",
        provider.iss.as_deref(),
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::BAD_REQUEST,
        "WYRD_AUTH_400_INVALID_STATE",
    );
    // `complete_login` also proves the replayed state is INVALID_STATE.
    let cookie = complete_login(&srv, &provider).await;
    let (status, sessions) = browser_session(&srv, FIXTURE_TENANT_SLUG, &cookie).await;
    assert_eq!(status, StatusCode::OK, "the session is live: {sessions}");
    let alice = sessions["sessions"][0]["principal_id"]
        .as_str()
        .expect("the session names its principal")
        .to_owned();
    let expiring = sign_in().await;
    sqlx::query(
        "UPDATE wyrd.auth_login_state SET expires_at = now() - interval '1 second' \
          WHERE state_hash = $1",
    )
    .bind(
        Sha256Hex::digest(expiring.state.as_bytes())
            .as_bytes()
            .as_slice(),
    )
    .execute(&superuser)
    .await
    .expect("state expires");
    let reply = callback_reply(
        &srv,
        &expiring.code,
        &expiring.state,
        expiring.iss.as_deref(),
        Some(&expiring.binding),
    )
    .await;
    assert_refused(
        reply.status,
        &reply.problem(),
        StatusCode::BAD_REQUEST,
        "WYRD_AUTH_400_INVALID_STATE",
    );

    // 2. Only the browser that began a sign-in completes it: a return
    //    presented without the login cookie, or with another browser's, is
    //    refused to the sign-in page before any provider request, and its
    //    state is spent even for the right browser afterwards.
    let other = sign_in().await;
    for binding in [None, Some(other.binding.as_str())] {
        let provider = sign_in().await;
        let reply = callback_reply(
            &srv,
            &provider.code,
            &provider.state,
            provider.iss.as_deref(),
            binding,
        )
        .await;
        assert_browser_refused(&reply, FIXTURE_TENANT_SLUG);
        let reply = callback_reply(
            &srv,
            &provider.code,
            &provider.state,
            provider.iss.as_deref(),
            Some(&provider.binding),
        )
        .await;
        assert_refused(
            reply.status,
            &reply.problem(),
            StatusCode::BAD_REQUEST,
            "WYRD_AUTH_400_INVALID_STATE",
        );
    }

    // 3. The retired UI OAuth client path is gone: there is no authorization
    //    endpoint, no authorization-code grant, and no `wyrd-ui` client.
    let unrouted = |uri: &'static str| {
        srv.oneshot(
            Request::builder()
                .uri(uri)
                .header("x-forwarded-host", PUBLIC_HOST)
                .body(Body::empty())
                .expect("request builds"),
        )
    };
    let authorize = unrouted("/auth/authorize?response_type=code&client_id=wyrd-ui")
        .await
        .expect("auth call completes");
    let unknown = unrouted("/auth/not-a-route")
        .await
        .expect("auth call completes");
    assert_eq!(
        authorize.status(),
        unknown.status(),
        "/auth/authorize answers as an unrouted path"
    );
    assert!(authorize.headers().get(header::LOCATION).is_none());
    let session = human_login(
        &srv,
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let refresh_token = session["refresh_token"]
        .as_str()
        .expect("a CLI session renews")
        .to_owned();
    let code_grant = token_call(
        &srv,
        &[("grant_type", "authorization_code"), ("code", "any-code")],
    )
    .await;
    assert_oauth_refusal(
        &code_grant,
        StatusCode::BAD_REQUEST,
        "unsupported_grant_type",
        "authorization_code grant",
    );
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "refresh_token")
        .append_pair("refresh_token", &refresh_token)
        .append_pair("client_id", "wyrd-ui")
        .finish();
    let (status, _, body) = token_request(&srv, "application/x-www-form-urlencoded", form).await;
    assert_oauth_refusal(
        &(status, body),
        StatusCode::UNAUTHORIZED,
        "invalid_client",
        "wyrd-ui client",
    );

    // 4. A JSON body is not a token request and consumes nothing — the same
    //    refresh token still rotates, with an uncached response.
    let (status, _, body) = token_request(
        &srv,
        "application/json",
        serde_json::json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "client_id": "wyrd-cli",
        })
        .to_string(),
    )
    .await;
    assert_oauth_refusal(
        &(status, body),
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "JSON body",
    );
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "refresh_token")
        .append_pair("refresh_token", &refresh_token)
        .append_pair("client_id", "wyrd-cli")
        .finish();
    let (status, headers, renewed) =
        token_request(&srv, "application/x-www-form-urlencoded", form).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the unconsumed refresh token rotates: {renewed}"
    );
    assert_eq!(renewed["token_type"], "Bearer", "{renewed}");
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::PRAGMA, "no-cache"),
    ] {
        assert_eq!(
            headers.get(&name).and_then(|value| value.to_str().ok()),
            Some(value),
            "a token response is never cached"
        );
    }

    // 5. Same issuer, another tenant: the state alone decides the tenant.
    let tenant_b = srv
        .seed_tenant("test-tenant-2")
        .await
        .expect("tenant B seeds");
    let admin_b = tenant_admin(&srv, tenant_b, "refusal-admin-b").await;
    activate_keycloak_connection(&srv, &admin_b, PUBLIC_HUMAN_CLIENT, "Public", None).await;
    let in_b = authorization_code_for(
        &srv,
        "test-tenant-2",
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let b_cookie = complete_login(&srv, &in_b).await;
    let (status, b_sessions) = browser_session(&srv, "test-tenant-2", &b_cookie).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the B session is live: {b_sessions}"
    );
    assert_eq!(
        b_sessions["sessions"][0]["tenant_id"],
        tenant_b.to_string(),
        "the session belongs to tenant B"
    );
    assert_ne!(b_sessions["sessions"][0]["principal_id"], alice.as_str());

    // 6. Token verification refusals against a mock provider.
    let mock = wiremock::MockServer::start().await;
    let issuer = mock.uri();
    let tenant_c = srv
        .seed_tenant("test-tenant-3")
        .await
        .expect("tenant C seeds");
    seed_mock_connection(&srv, tenant_c, &issuer).await;
    let now = chrono::Utc::now();
    let claims = |nonce: &str| {
        serde_json::json!({
            "sub": "mock-user",
            "iss": issuer,
            "aud": MOCK_CLIENT_ID,
            "exp": (now + ChronoDuration::hours(1)).timestamp(),
            "iat": now.timestamp(),
            "nonce": nonce,
        })
    };
    let mut eddsa = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
    eddsa.kid = Some("mock-1".to_owned());
    let mut hs256 = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    hs256.kid = Some("mock-1".to_owned());
    let cases: Vec<(&str, Mutation)> = vec![
        (
            "nonce",
            Box::new(|_| {
                id_token_reply(&sign_id_token(
                    &eddsa,
                    &claims("other-nonce"),
                    MOCK_SIGNING_KEY,
                ))
            }),
        ),
        (
            "issuer",
            Box::new(|nonce| {
                let mut wrong = claims(nonce);
                wrong["iss"] = Value::from("https://evil.example.com");
                id_token_reply(&sign_id_token(&eddsa, &wrong, MOCK_SIGNING_KEY))
            }),
        ),
        (
            "audience",
            Box::new(|nonce| {
                let mut wrong = claims(nonce);
                wrong["aud"] = Value::from("another-client");
                id_token_reply(&sign_id_token(&eddsa, &wrong, MOCK_SIGNING_KEY))
            }),
        ),
        (
            "signature",
            Box::new(|nonce| {
                id_token_reply(&sign_id_token(&eddsa, &claims(nonce), FOREIGN_SIGNING_KEY))
            }),
        ),
        (
            "algorithm",
            Box::new(|nonce| {
                let key = jsonwebtoken::EncodingKey::from_secret(MOCK_SIGNING_X.as_bytes());
                id_token_reply(&jsonwebtoken::encode(&hs256, &claims(nonce), &key).expect("signs"))
            }),
        ),
        (
            "multi-audience token without azp",
            Box::new(|nonce| {
                let mut wrong = claims(nonce);
                wrong["aud"] = serde_json::json!([MOCK_CLIENT_ID, "another-client"]);
                id_token_reply(&sign_id_token(&eddsa, &wrong, MOCK_SIGNING_KEY))
            }),
        ),
        (
            "untrusted additional audience with azp naming the client",
            Box::new(|nonce| {
                let mut wrong = claims(nonce);
                wrong["aud"] = serde_json::json!([MOCK_CLIENT_ID, "another-client"]);
                wrong["azp"] = Value::from(MOCK_CLIENT_ID);
                id_token_reply(&sign_id_token(&eddsa, &wrong, MOCK_SIGNING_KEY))
            }),
        ),
        (
            "azp naming another client",
            Box::new(|nonce| {
                let mut wrong = claims(nonce);
                wrong["azp"] = Value::from("another-client");
                id_token_reply(&sign_id_token(&eddsa, &wrong, MOCK_SIGNING_KEY))
            }),
        ),
        (
            "missing iat",
            Box::new(|nonce| {
                let mut wrong = claims(nonce);
                wrong.as_object_mut().expect("claims object").remove("iat");
                id_token_reply(&sign_id_token(&eddsa, &wrong, MOCK_SIGNING_KEY))
            }),
        ),
    ];
    for (label, reply_for) in &cases {
        mount_mock_provider(&mock, id_token_reply("unused")).await;
        let (binding, state, nonce) = begin_mock_login(&srv, "test-tenant-3").await;
        mount_mock_provider(&mock, reply_for(&nonce)).await;
        let reply = callback_reply(&srv, "mock-code", &state, None, Some(&binding)).await;
        assert_eq!(
            reply.status,
            StatusCode::SEE_OTHER,
            "{label}: {}",
            reply.body
        );
        assert_browser_refused(&reply, "test-tenant-3");
    }
    // A provider outage is the server's failure, not a credential refusal: it
    // is answered as its own `503` problem, not redirected to sign-in, and
    // still spends the login transaction.
    mount_mock_provider(&mock, id_token_reply("unused")).await;
    let (binding, state, _) = begin_mock_login(&srv, "test-tenant-3").await;
    mount_mock_provider(&mock, wiremock::ResponseTemplate::new(503)).await;
    let reply = callback_reply(&srv, "mock-code", &state, None, Some(&binding)).await;
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "outage: {}",
        reply.body
    );
    let problem: Value = serde_json::from_str(&reply.body).expect("outage problem decodes");
    assert_eq!(problem["code"], "WYRD_AUTH_503_VERIFY_UNAVAILABLE");
    assert!(reply.location.is_none(), "an outage does not redirect");
    assert!(
        cookie_cleared(&reply.cookies, LOGIN_COOKIE),
        "the outage clears the login cookie: {:?}",
        reply.cookies
    );
    assert!(
        cookie_set(&reply.cookies, "wyrd_session_test-tenant-3").is_none(),
        "an outage sets no session: {:?}",
        reply.cookies
    );
    // A validly signed token whose algorithm discovery did not advertise is
    // refused by the advertised-set check; `HS256` advertised beside an
    // asymmetric algorithm (discovery requires one) passes that check and is
    // refused by the shared verifier's symmetric-algorithm guard. Discovery is
    // cached per issuer, so each advertised set is its own provider and tenant
    // C's connection is pointed at it, as a real provider change would be.
    let hmac_key = jsonwebtoken::EncodingKey::from_secret(MOCK_SIGNING_X.as_bytes());
    let algorithm_cases = [
        ("unadvertised EdDSA", &eddsa, None, &["RS256"][..]),
        (
            "advertised HS256",
            &hs256,
            Some(&hmac_key),
            &["EdDSA", "HS256"][..],
        ),
    ];
    for (label, header, hmac, advertised) in algorithm_cases {
        let provider = wiremock::MockServer::start().await;
        seed_mock_connection(&srv, tenant_c, &provider.uri()).await;
        mount_mock_provider_advertising(&provider, id_token_reply("unused"), advertised).await;
        let (binding, state, nonce) = begin_mock_login(&srv, "test-tenant-3").await;
        let mut provider_claims = claims(&nonce);
        provider_claims["iss"] = Value::from(provider.uri());
        let id_token = match hmac {
            Some(key) => jsonwebtoken::encode(header, &provider_claims, key).expect("signs"),
            None => sign_id_token(header, &provider_claims, MOCK_SIGNING_KEY),
        };
        mount_mock_provider_advertising(&provider, id_token_reply(&id_token), advertised).await;
        let reply = callback_reply(&srv, "mock-code", &state, None, Some(&binding)).await;
        assert_eq!(
            reply.status,
            StatusCode::SEE_OTHER,
            "{label}: {}",
            reply.body
        );
        assert_browser_refused(&reply, "test-tenant-3");
    }
    // Every refusal and the outage above happened before identity: tenant C
    // holds no User, provider identity, role grant, refresh row, or browser
    // session.
    let persisted: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM wyrd.auth_users WHERE data_tenant_id = $1), \
                (SELECT count(*) FROM wyrd.auth_user_identities WHERE data_tenant_id = $1), \
                (SELECT count(*) FROM wyrd.auth_role_bindings WHERE data_tenant_id = $1 AND user_id IS NOT NULL), \
                (SELECT count(*) FROM wyrd.auth_refresh_tokens WHERE data_tenant_id = $1), \
                (SELECT count(*) FROM wyrd.auth_browser_sessions WHERE data_tenant_id = $1)",
    )
    .bind(tenant_c.as_uuid())
    .fetch_one(&superuser)
    .await
    .expect("tenant C rows read");
    assert_eq!(
        persisted,
        (0, 0, 0, 0, 0),
        "refused logins persisted no User, identity, role grant, refresh row, or session"
    );
    seed_mock_connection(&srv, tenant_c, &issuer).await;
    mount_mock_provider(&mock, id_token_reply("unused")).await;
    let (binding, state, nonce) = begin_mock_login(&srv, "test-tenant-3").await;
    let mut with_azp = claims(&nonce);
    with_azp["azp"] = Value::from(MOCK_CLIENT_ID);
    mount_mock_provider(
        &mock,
        id_token_reply(&sign_id_token(&eddsa, &with_azp, MOCK_SIGNING_KEY)),
    )
    .await;
    let reply = callback_reply(&srv, "mock-code", &state, None, Some(&binding)).await;
    signed_in_cookie(&reply, "test-tenant-3", "mock-code");

    srv.shutdown().await.expect("server shuts down");
}

/// Serve a mock provider that signs any user in at once under `discovery`:
/// the mock JWKS, `token_response` from the token endpoint, and an
/// authorization endpoint redirecting to the common callback with
/// `mock-code` and the request's state.
async fn mount_authorizing_provider(
    server: &wiremock::MockServer,
    discovery: Value,
    token_response: wiremock::ResponseTemplate,
) {
    mount_mock_provider_discovering(server, token_response, discovery).await;
    Mock::given(method("GET"))
        .and(path("/authorize"))
        .respond_with(|request: &wiremock::Request| {
            let state = request
                .url
                .query_pairs()
                .find(|(key, _)| key == "state")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default();
            let mut location: Url = format!("{PUBLIC_ORIGIN}/auth/callback")
                .parse()
                .expect("callback parses");
            location
                .query_pairs_mut()
                .append_pair("code", "mock-code")
                .append_pair("state", &state);
            ResponseTemplate::new(302).insert_header("location", location.as_str())
        })
        .mount(server)
        .await;
}

/// Token-endpoint requests `server` recorded since its last reset.
///
/// # Panics
/// Panics when the mock does not record requests.
async fn token_calls(server: &wiremock::MockServer) -> usize {
    server
        .received_requests()
        .await
        .expect("the mock records requests")
        .iter()
        .filter(|request| request.method == Method::POST && request.url.path() == "/token")
        .count()
}

/// One issuer-binding callback case: its label, the provider and its
/// discovery document, extra provider response parameters, the `iss` sent (if
/// any), and whether the login must complete.
type IssuerCase<'a> = (
    &'a str,
    &'a wiremock::MockServer,
    &'a Value,
    &'a [(&'a str, &'a str)],
    Option<&'a str>,
    bool,
);

/// The common callback binds every authorization response to the issuer its
/// login state recorded (RFC 9207), provider-agnostically:
///   1. a provider whose discovery does not advertise
///      `authorization_response_iss_parameter_supported` is tested and
///      activated through the served connection API;
///   2. against it, a response without `iss`, with the login's exact `iss`,
///      and with an unrelated `session_state` parameter each complete;
///   3. a response whose `iss` names another issuer — including a
///      trailing-slash variant of the login's issuer — is refused
///      `401 INVALID_TOKEN` and audited as a denied exchange, with no
///      token-endpoint request and no completion;
///   4. once the connection names a provider that advertises support, a
///      response without `iss` is refused the same way, and one with the exact
///      `iss` completes. Discovery is cached per issuer, so the advertising
///      provider is a second issuer the Active connection is pointed at.
///
/// # Panics
/// Panics when any step deviates from the contract above.
#[tokio::test]
#[ignore = "runs in the identity journey lane"]
async fn tenant_callback_issuer_binding_journey() {
    let srv = WyrdTestServerBuilder::default()
        .start_in_process()
        .await
        .expect("test server starts");
    let tenant = srv.data_tenant_id();
    let mock = wiremock::MockServer::start().await;
    let issuer = mock.uri();
    let silent = mock_discovery(&issuer, &["EdDSA"]);
    let advertising_mock = wiremock::MockServer::start().await;
    let advertising_issuer = advertising_mock.uri();
    let mut advertising = mock_discovery(&advertising_issuer, &["EdDSA"]);
    advertising["authorization_response_iss_parameter_supported"] = Value::Bool(true);

    let mut eddsa = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
    eddsa.kid = Some("mock-1".to_owned());
    let id_token_for = |issuer: &str, nonce: &str| {
        let now = chrono::Utc::now();
        id_token_reply(&sign_id_token(
            &eddsa,
            &serde_json::json!({
                "sub": "issuer-binding-user",
                "iss": issuer,
                "aud": MOCK_CLIENT_ID,
                "exp": (now + ChronoDuration::hours(1)).timestamp(),
                "iat": now.timestamp(),
                "nonce": nonce,
            }),
            MOCK_SIGNING_KEY,
        ))
    };

    // 1. A provider that does not advertise issuer support is tested through
    //    a real sign-in (its return carries no `iss`) and activated.
    let admin = tenant_admin(&srv, tenant, "issuer-binding-admin").await;
    mount_mock_provider_discovering(&mock, id_token_reply("unused"), silent.clone()).await;
    let (status, candidate) = call_json(
        &srv,
        &admin.token,
        Method::PUT,
        CANDIDATE,
        Some(serde_json::json!({
            "issuer": issuer,
            "client_id": MOCK_CLIENT_ID,
            "client_auth": "Public",
            "claim_mapping": { "subject": "sub" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "candidate stages: {candidate}");
    let (status, begun) = begin_test(&srv, &admin.token, &admin.at(CANDIDATE_TEST), 1).await;
    assert_eq!(status, StatusCode::OK, "the test begins: {begun}");
    let test_nonce = Url::parse(begun["authorization_url"].as_str().expect("url"))
        .expect("authorization url parses")
        .query_pairs()
        .find(|(name, _)| name == "nonce")
        .map(|(_, value)| value.into_owned())
        .expect("the test sign-in carries a nonce");
    mount_authorizing_provider(&mock, silent.clone(), id_token_for(&issuer, &test_nonce)).await;
    assert_test_completion(&finish_test_sign_in(&srv, &begun).await);
    let (status, active) = call_json(
        &srv,
        &admin.token,
        Method::POST,
        CANDIDATE_ACTIVATE,
        Some(activation(1, &admin.api_key)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "candidate activates: {active}");

    let denied = || {
        retained_decisions(
            &srv,
            tenant,
            "operation = 'auth.token.exchange' AND outcome = 'denied'",
        )
    };
    let wrong_slash = format!("{issuer}/");
    let cases: Vec<IssuerCase> = vec![
        ("unadvertised, no iss", &mock, &silent, &[], None, true),
        (
            "unadvertised, exact iss",
            &mock,
            &silent,
            &[],
            Some(&issuer),
            true,
        ),
        (
            "unadvertised, unrelated session_state",
            &mock,
            &silent,
            &[("session_state", "provider-session")],
            Some(&issuer),
            true,
        ),
        (
            "unadvertised, foreign iss",
            &mock,
            &silent,
            &[],
            Some("https://evil.example.com"),
            false,
        ),
        (
            "unadvertised, trailing-slash iss",
            &mock,
            &silent,
            &[],
            Some(&wrong_slash),
            false,
        ),
        (
            "advertised, no iss",
            &advertising_mock,
            &advertising,
            &[],
            None,
            false,
        ),
        (
            "advertised, foreign iss",
            &advertising_mock,
            &advertising,
            &[],
            Some("https://evil.example.com"),
            false,
        ),
        (
            "advertised, exact iss",
            &advertising_mock,
            &advertising,
            &[],
            Some(&advertising_issuer),
            true,
        ),
    ];
    for (label, provider, discovery, extra, iss, completes) in cases {
        let provider_issuer = provider.uri();
        seed_mock_connection(&srv, tenant, &provider_issuer).await;
        mount_mock_provider_discovering(provider, id_token_reply("unused"), discovery.clone())
            .await;
        let (binding, state, nonce) = begin_mock_login(&srv, FIXTURE_TENANT_SLUG).await;
        mount_mock_provider_discovering(
            provider,
            id_token_for(&provider_issuer, &nonce),
            discovery.clone(),
        )
        .await;
        let denied_before = denied().await;
        let mut params = vec![("code", "mock-code"), ("state", state.as_str())];
        params.extend_from_slice(extra);
        let reply = callback_reply_with(&srv, &params, iss, Some(&binding)).await;
        if completes {
            signed_in_cookie(&reply, FIXTURE_TENANT_SLUG, "mock-code");
            assert_eq!(token_calls(provider).await, 1, "{label}: one code exchange");
        } else {
            assert_eq!(
                reply.status,
                StatusCode::SEE_OTHER,
                "{label}: {}",
                reply.body
            );
            assert_browser_refused(&reply, FIXTURE_TENANT_SLUG);
            assert_eq!(
                token_calls(provider).await,
                0,
                "{label}: the code never reaches a token endpoint"
            );
            assert_eq!(
                denied().await,
                denied_before + 1,
                "{label}: refusal audited"
            );
            let (status, body) = finish_callback(&srv, "mock-code", &state, iss).await;
            assert_refused(
                status,
                &body,
                StatusCode::BAD_REQUEST,
                "WYRD_AUTH_400_INVALID_STATE",
            );
        }
    }

    srv.shutdown().await.expect("server shuts down");
}

/// Sign Keycloak's `alice` in at a begun test's authorization URL and return
/// every query parameter of the provider's return to the deployment
/// callback, without presenting it.
///
/// # Panics
/// Panics when the body carries no authorization URL or the sign-in does not
/// return to the deployment callback.
async fn test_sign_in_return(begun: &Value) -> Vec<(String, String)> {
    let authorization_url: Url = begun["authorization_url"]
        .as_str()
        .unwrap_or_else(|| panic!("a begun test returns an authorization URL: {begun}"))
        .parse()
        .expect("authorization URL parses");
    provider_sign_in(
        &authorization_url,
        "alice",
        "alice-password",
        &format!("{PUBLIC_ORIGIN}/auth/callback"),
    )
    .await
    .query_pairs()
    .into_owned()
    .collect()
}

/// Present `params` to the common callback, replacing `state` with
/// `state_override` when one is given and keeping every other parameter.
async fn present_test_return(
    srv: &WyrdTestServer,
    params: &[(String, String)],
    state_override: Option<&str>,
) -> CallbackReply {
    let params: Vec<(&str, &str)> = params
        .iter()
        .map(|(name, value)| match (name.as_str(), state_override) {
            ("state", Some(state)) => ("state", state),
            (name, _) => (name, value.as_str()),
        })
        .collect();
    callback_reply_with(srv, &params, None, None).await
}

/// The `state` of a provider return.
///
/// # Panics
/// Panics when the return carries no state.
fn returned_state(params: &[(String, String)]) -> &str {
    params
        .iter()
        .find(|(name, _)| name == "state")
        .map(|(_, value)| value.as_str())
        .expect("the provider return carries state")
}

/// Stage a public Keycloak candidate for `admin`'s tenant and begin its test,
/// returning the candidate revision and the begun test body.
///
/// # Panics
/// Panics when staging or beginning the test does not return `200`.
async fn begin_keycloak_test(srv: &WyrdTestServer, admin: &TenantAdmin) -> (u64, Value) {
    let (_, listed) = call_json(srv, &admin.token, Method::GET, &admin.at(CONNECTIONS), None).await;
    let (status, staged) = call_json(
        srv,
        &admin.token,
        Method::PUT,
        &admin.at(CANDIDATE),
        Some(connection_input(
            PUBLIC_HUMAN_CLIENT,
            "Public",
            None,
            listed["candidate"]["revision"].as_u64(),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "candidate stages: {staged}");
    let revision = staged["revision"].as_u64().expect("candidate revision");
    let (status, begun) = begin_test(srv, &admin.token, &admin.at(CANDIDATE_TEST), revision).await;
    assert_eq!(status, StatusCode::OK, "the test begins: {begun}");
    (revision, begun)
}

/// Whether `admin`'s tenant candidate carries an unexpired test stamp.
async fn candidate_tested(srv: &WyrdTestServer, admin: &TenantAdmin) -> bool {
    let (_, listed) = call_json(srv, &admin.token, Method::GET, &admin.at(CONNECTIONS), None).await;
    !listed["candidate"]["tested_until"].is_null()
}

/// A client secret is bound to its own connection: when the Active
/// connection's valid secret is copied onto a Candidate that names the same
/// issuer, client, and method, the Candidate's test sign-in is refused before
/// the secret reaches the provider and the Candidate stays untested. The
/// Active connection still signs alice in with its own secret, and the
/// Candidate tests once it is staged again with its own secret.
///
/// # Panics
/// Panics when the copied secret is used, or an intact connection does not
/// authenticate.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn tenant_connection_refuses_a_secret_copied_between_connections() {
    let srv = WyrdTestServerBuilder::default()
        .start_in_process()
        .await
        .expect("test server starts");
    let tenant = srv.data_tenant_id();
    let admin = tenant_admin(&srv, tenant, "copied-secret-admin").await;
    activate_keycloak_connection(
        &srv,
        &admin,
        CONFIDENTIAL_HUMAN_CLIENT,
        "SecretPost",
        Some(CONFIDENTIAL_HUMAN_SECRET),
    )
    .await;
    let (status, staged) = call_json(
        &srv,
        &admin.token,
        Method::PUT,
        CANDIDATE,
        Some(connection_input(
            CONFIDENTIAL_HUMAN_CLIENT,
            "SecretPost",
            Some("not-the-secret"),
            None,
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "candidate stages: {staged}");
    let revision = staged["revision"].as_u64().expect("candidate revision");
    let pool = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let copied = sqlx::query(
        "UPDATE wyrd.auth_human_connections AS candidate \
            SET client_secret_enc = active.client_secret_enc \
           FROM wyrd.auth_human_connections AS active \
          WHERE candidate.data_tenant_id = $1 AND candidate.state = 'Candidate' \
            AND active.data_tenant_id = $1 AND active.state = 'Active'",
    )
    .bind(tenant.as_uuid())
    .execute(&pool)
    .await
    .expect("the active secret copies onto the candidate");
    assert_eq!(copied.rows_affected(), 1);

    let (status, begun) = begin_test(&srv, &admin.token, &admin.at(CANDIDATE_TEST), revision).await;
    assert_eq!(status, StatusCode::OK, "the test begins: {begun}");
    let reply = finish_test_sign_in(&srv, &begun).await;
    assert_refused(
        reply.status,
        &reply.problem(),
        StatusCode::SERVICE_UNAVAILABLE,
        "WYRD_AUTH_503_VERIFY_UNAVAILABLE",
    );
    assert!(
        !candidate_tested(&srv, &admin).await,
        "a copied secret leaves the candidate untested"
    );

    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let session = human_login(
        &srv,
        &keycloak,
        CONFIDENTIAL_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    assert_v1_delegated_write_ok(
        &srv,
        session["access_token"].as_str().expect("access token"),
        "copied-secret-active",
    )
    .await;
    let (status, staged) = call_json(
        &srv,
        &admin.token,
        Method::PUT,
        CANDIDATE,
        Some(connection_input(
            CONFIDENTIAL_HUMAN_CLIENT,
            "SecretPost",
            Some(CONFIDENTIAL_HUMAN_SECRET),
            Some(revision),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "candidate restages: {staged}");
    let revision = staged["revision"].as_u64().expect("candidate revision");
    let (status, begun) = begin_test(&srv, &admin.token, &admin.at(CANDIDATE_TEST), revision).await;
    assert_eq!(status, StatusCode::OK, "the test begins: {begun}");
    assert_test_completion(&finish_test_sign_in(&srv, &begun).await);
}

/// A candidate is tested by one real provider sign-in through the common
/// callback, with login state's protections and nothing issued:
///   1. tenant A's genuine provider return presented under tenant B's test
///      state is refused, and neither candidate is tested;
///   2. an expired test state is refused `400 INVALID_STATE` and leaves the
///      candidate untested;
///   3. a completed test sign-in returns the static test page, marks the
///      candidate tested, records one allowed `identity.oidc.candidate.tested`
///      decision, and creates no User, refresh token, API key, browser
///      session, or completion;
///   4. replaying that return is refused `400 INVALID_STATE`;
///   5. on a deployment whose callback the provider does not register, the
///      provider refuses the sign-in and never returns to Wyrd, so the
///      candidate stays untested and cannot be activated.
///
/// A wrong client secret failing the test is proven by
/// `tenant_connection_rotation_journey`.
///
/// # Panics
/// Panics when any step deviates from the contract above.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn tenant_connection_test_sign_in_journey() {
    let srv = WyrdTestServerBuilder::default()
        .start_in_process()
        .await
        .expect("test server starts");
    let tenant_a = srv.data_tenant_id();
    let tenant_b = srv
        .seed_tenant("test-sign-in-b")
        .await
        .expect("tenant B seeds");
    let admin_a = tenant_admin(&srv, tenant_a, "test-sign-in-admin-a").await;
    let admin_b = tenant_admin(&srv, tenant_b, "test-sign-in-admin-b").await;
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let issued = || async {
        sqlx::query_as::<_, (i64, i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM wyrd.auth_users WHERE auth_type = 'oidc'),
                    (SELECT count(*) FROM wyrd.auth_refresh_tokens),
                    (SELECT count(*) FROM wyrd.auth_api_keys),
                    (SELECT count(*) FROM wyrd.auth_login_state
                      WHERE code_hash IS NOT NULL)",
        )
        .fetch_one(&superuser)
        .await
        .expect("issued state reads")
    };
    let before = issued().await;

    // 1. Cross-tenant: A's genuine return under B's state is refused.
    let (_, begun_a) = begin_keycloak_test(&srv, &admin_a).await;
    let (_, begun_b) = begin_keycloak_test(&srv, &admin_b).await;
    let return_a = test_sign_in_return(&begun_a).await;
    let return_b = test_sign_in_return(&begun_b).await;
    let mixed = present_test_return(&srv, &return_a, Some(returned_state(&return_b))).await;
    assert_refused(
        mixed.status,
        &mixed.problem(),
        StatusCode::UNAUTHORIZED,
        "WYRD_AUTH_401_INVALID_TOKEN",
    );
    assert!(!candidate_tested(&srv, &admin_a).await, "A stays untested");
    assert!(!candidate_tested(&srv, &admin_b).await, "B stays untested");

    // 2. Expired: a test state past its expiry is refused.
    let (_, begun) = begin_keycloak_test(&srv, &admin_a).await;
    let expired = test_sign_in_return(&begun).await;
    sqlx::query(
        "UPDATE wyrd.auth_login_state SET expires_at = now() - interval '1 second' \
          WHERE state_hash = $1",
    )
    .bind(
        Sha256Hex::digest(returned_state(&expired).as_bytes())
            .as_bytes()
            .as_slice(),
    )
    .execute(&superuser)
    .await
    .expect("the test state expires");
    let reply = present_test_return(&srv, &expired, None).await;
    assert_refused(
        reply.status,
        &reply.problem(),
        StatusCode::BAD_REQUEST,
        "WYRD_AUTH_400_INVALID_STATE",
    );
    assert!(!candidate_tested(&srv, &admin_a).await, "A stays untested");

    // 3. A completed test sign-in marks the candidate tested and issues nothing.
    let (revision, begun) = begin_keycloak_test(&srv, &admin_a).await;
    let genuine = test_sign_in_return(&begun).await;
    assert_test_completion(&present_test_return(&srv, &genuine, None).await);
    let (_, listed) = call_json(&srv, &admin_a.token, Method::GET, CONNECTIONS, None).await;
    assert_eq!(listed["candidate"]["tested_revision"], revision);
    let decisions = retained_decisions(
        &srv,
        tenant_a,
        "operation = 'identity.oidc.candidate.tested' AND outcome = 'allowed'",
    )
    .await;
    assert_eq!(decisions, 1, "the tester's authority is decided once");
    assert_eq!(
        issued().await,
        before,
        "a test issues no User, credential, session, or authorization code"
    );

    // 4. Replay: the consumed test state is refused.
    let replayed = present_test_return(&srv, &genuine, None).await;
    assert_refused(
        replayed.status,
        &replayed.problem(),
        StatusCode::BAD_REQUEST,
        "WYRD_AUTH_400_INVALID_STATE",
    );
    srv.shutdown().await.expect("server shuts down");

    // 5. Wrong callback: a test begun on a deployment whose public origin
    // the provider does not register sends an unregistered redirect, which
    // the provider refuses.
    let unregistered = WyrdTestServerBuilder::default()
        .with_public_url_for_test("http://unregistered.wyrd.test")
        .start_in_process()
        .await
        .expect("unregistered server starts");
    let admin = tenant_admin(&unregistered, unregistered.data_tenant_id(), "unregistered").await;
    let (revision, _) = begin_keycloak_test(&unregistered, &admin).await;
    let (status, begun) = call_json(
        &unregistered,
        &admin.token,
        Method::POST,
        CANDIDATE_TEST,
        Some(serde_json::json!({ "expected_revision": revision })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the test begins: {begun}");
    let refused = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client builds")
        .get(begun["authorization_url"].as_str().expect("url"))
        .send()
        .await
        .expect("provider answers");
    assert_eq!(
        refused.status(),
        StatusCode::BAD_REQUEST,
        "the provider refuses an unregistered callback"
    );
    assert!(refused.headers().get(header::LOCATION).is_none());
    assert!(!candidate_tested(&unregistered, &admin).await);
    let (status, body) = call_json(
        &unregistered,
        &admin.token,
        Method::POST,
        CANDIDATE_ACTIVATE,
        Some(activation(revision, &admin.api_key)),
    )
    .await;
    assert_refused(
        status,
        &body,
        StatusCode::CONFLICT,
        "WYRD_AUTH_409_CONNECTION_NOT_TESTED",
    );
    unregistered.shutdown().await.expect("server shuts down");
}

/// Switching a tenant's provider ends the old provider's sessions and grants
/// nothing across providers:
///   1. alice signs in through the first realm; her access token lives at
///      most five minutes (`exp - iat <= 300`), which bounds how long a
///      pre-switch access token outlives the switch;
///   2. the administrator tests and activates the second realm with no group
///      mapping, and the pre-switch refresh token is refused;
///   3. the second realm's alice — same email — becomes a separate user with
///      no grants, and her delegated write is denied;
///   4. a mapping change applies at her next issuance;
///   5. the owner's recovery API key still authenticates and administers.
///
/// # Panics
/// Panics when any step deviates from the contract above.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn tenant_provider_switch_journey() {
    let first = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let second = OidcIssuerFixture::connect(&keycloak_second_issuer()).await;
    let srv = WyrdTestServerBuilder::default()
        .start_in_process()
        .await
        .expect("test server starts");
    let tenant = srv.data_tenant_id();
    let admin = tenant_admin(&srv, tenant, "switch-admin").await;
    activate_keycloak_connection(&srv, &admin, PUBLIC_HUMAN_CLIENT, "Public", None).await;

    // 1. A first-provider session with a bounded access token.
    let before = human_login(&srv, &first, PUBLIC_HUMAN_CLIENT, "alice", "alice-password").await;
    let before_access = before["access_token"].as_str().expect("access token");
    let claims = jwt_claims(before_access);
    let lifetime = claims["exp"].as_i64().expect("exp") - claims["iat"].as_i64().expect("iat");
    assert!(
        lifetime <= 300,
        "access tokens live at most five minutes: {lifetime}"
    );
    let first_alice = principal_id_of(before_access);

    // 2. Switch providers; the old refresh token is refused.
    activate_connection(&srv, &admin, second_provider_input(&HashMap::new())).await;
    assert_refresh_cut_off(&srv, &before, "provider switch").await;

    // 3. Same email, separate user, no inherited grants.
    let switched = human_login(
        &srv,
        &second,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let switched_access = switched["access_token"].as_str().expect("access token");
    let second_alice = principal_id_of(switched_access);
    assert_ne!(second_alice, first_alice, "a new issuer is a new user");
    assert_eq!(user_role_count(&srv, &second_alice).await, 0);
    assert_eq!(
        delegated_write_decision(&srv, switched_access, "switch-unmapped").await,
        StatusCode::FORBIDDEN,
        "the second provider's alice inherits nothing"
    );
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let same_email: i64 =
        sqlx::query_scalar("SELECT count(*) FROM wyrd.auth_users WHERE email = 'alice@wyrd.test'")
            .fetch_one(&superuser)
            .await
            .expect("users read");
    assert_eq!(same_email, 2, "both providers' alice exist separately");

    // 4. A mapping change applies at the next issuance.
    activate_connection(&srv, &admin, second_provider_input(&admins_write())).await;
    let remapped = human_login(
        &srv,
        &second,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let remapped_access = remapped["access_token"].as_str().expect("access token");
    assert_eq!(principal_id_of(remapped_access), second_alice);
    assert_v1_delegated_write_ok(&srv, remapped_access, "switch-remapped").await;

    // 5. The owner's API key still recovers administration.
    let recovered = srv
        .exchange_api_key(&admin.api_key)
        .await
        .expect("the owner's key still exchanges");
    let (status, listed) = call_json(&srv, &recovered, Method::GET, CONNECTIONS, None).await;
    assert_eq!(status, StatusCode::OK, "the owner administers: {listed}");
    assert_eq!(
        listed["active"]["issuer"]
            .as_str()
            .map(|issuer| issuer.trim_end_matches('/')),
        Some(keycloak_second_issuer().as_str())
    );

    srv.shutdown().await.expect("server shuts down");
}

/// A Keycloak workload binding entry mapping `subject` to the Service account
/// `principal_id`, optionally pinning `workload_uid` as its default root.
fn machine_binding(
    subject: &str,
    audience: Option<&str>,
    principal_id: PrincipalId,
    workload_uid: Option<CardUid>,
) -> WorkloadBindingEntry {
    WorkloadBindingEntry {
        issuer: keycloak_issuer(),
        subject: subject.to_owned(),
        audience: audience.map(ToOwned::to_owned),
        principal_id,
        workload_uid,
    }
}

/// Assert a jwt-bearer refusal: the RFC 6749 §5.2 `400 invalid_grant` and
/// no token.
///
/// # Panics
/// Panics when the exchange is accepted or refused differently.
async fn assert_jwt_bearer_refused(response: axum::http::Response<Body>, label: &str) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65_536)
        .await
        .expect("body reads");
    let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &Value::from("invalid_grant")),
        "{label}: refused: {body}"
    );
    assert!(body.get("access_token").is_none(), "{label}: no token");
}

/// Machine credentials are independent of tenant SSO: while the tenant's
/// human connection is Active,
///   1. a human still signs in (SSO is live);
///   2. a tenant API key exchanges and authorizes;
///   3. an exactly bound workload assertion exchanges and authorizes;
///   4. an assertion from another issuer, an unbound subject of the trusted
///      issuer, a bound subject whose token carries another audience, and the
///      exact assertion presented to another tenant are all refused.
///
/// # Panics
/// Panics when any step deviates from the contract above.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn tenant_machine_independence_journey() {
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let other_issuer = OidcIssuerFixture::connect(&keycloak_second_issuer()).await;
    let bound = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    let peer = keycloak
        .workload_token(
            "wyrd-workload-peer",
            "wyrd-workload-peer-secret",
            "wyrd-workload",
        )
        .await;
    let foreign_audience = keycloak
        .workload_token(
            "wyrd-workload-foreign",
            "wyrd-workload-foreign-secret",
            "wyrd-foreign",
        )
        .await;
    let wrong_issuer = other_issuer
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    let subject_of = |jwt: &str| {
        jwt_claims(jwt)["sub"]
            .as_str()
            .expect("workload token carries a subject")
            .to_owned()
    };
    let base = WyrdTestServer::start_in_process()
        .await
        .expect("base server starts");
    let machine_ref = binding_card_ref(CardKind::Service, "machine-sa");
    let machine = base
        .seed_card_principal(&machine_ref, &["editor"])
        .await
        .expect("workload principal seeds");
    // The foreign-audience token is refused at the audience check before any
    // principal resolution, so its account holds no grant.
    let foreign = base
        .bootstrap_service("foreign-sa", &[])
        .await
        .expect("foreign account bootstraps");
    let srv = config_replica(
        &base,
        vec![
            machine_binding(
                &subject_of(&bound),
                Some("wyrd-workload"),
                machine,
                machine_ref.uid.clone(),
            ),
            machine_binding(&subject_of(&foreign_audience), None, foreign.id(), None),
        ],
    )
    .await;
    let tenant = srv.data_tenant_id();
    let admin = tenant_admin(&srv, tenant, "machine-admin").await;
    activate_keycloak_connection(&srv, &admin, PUBLIC_HUMAN_CLIENT, "Public", None).await;

    // 1. SSO is live.
    let human = human_login(
        &srv,
        &keycloak,
        PUBLIC_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    assert!(human["access_token"].is_string());

    // 2. An API key is unaffected.
    let keyed = srv
        .bootstrap_service("machine-key", &["editor"])
        .await
        .expect("keyed service bootstraps");
    let keyed_token = srv
        .exchange_api_key(keyed.api_key().expect("service has a key"))
        .await
        .expect("api key exchanges");
    assert_v1_delegated_write_ok(&srv, &keyed_token, "machine-api-key").await;

    // 3. The exact workload binding is unaffected.
    let response = post_jwt_bearer(&srv, &bound).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "bound workload exchanges"
    );
    let bytes = to_bytes(response.into_body(), 65_536)
        .await
        .expect("body reads");
    let body: Value = serde_json::from_slice(&bytes).expect("token JSON");
    assert_v1_delegated_write_ok(
        &srv,
        body["access_token"].as_str().expect("access token"),
        "machine-workload",
    )
    .await;

    // 4. Every inexact assertion is refused.
    assert_jwt_bearer_refused(post_jwt_bearer(&srv, &wrong_issuer).await, "wrong issuer").await;
    assert_jwt_bearer_refused(post_jwt_bearer(&srv, &peer).await, "wrong subject").await;
    assert_jwt_bearer_refused(
        post_jwt_bearer(&srv, &foreign_audience).await,
        "wrong audience",
    )
    .await;
    srv.seed_tenant("test-tenant-2")
        .await
        .expect("tenant B seeds");
    assert_jwt_bearer_refused(
        post_jwt_bearer_for_tenant(&srv, &bound, "test-tenant-2").await,
        "wrong tenant",
    )
    .await;

    srv.shutdown().await.expect("server shuts down");
}

// ─── Federated cloud journey: CLI-authored issuer + binding ───────────────────

/// Drive the full federated workload credential lifecycle through the REAL
/// operator path — `wyrd auth trusted-issuer add` and `wyrd auth
/// workload-binding add` over HTTP into `/admin` → Postgres — then exchange a
/// live Keycloak assertion and reach `/v1`:
///   1. an admin SA (`admin`) mints the access token the CLI presents,
///   2. the trusted issuer is authored via the CLI with a `SecretPost` client
///      secret, which must be sealed to ciphertext at rest (never plaintext),
///   3. the `(issuer, subject)` binding is authored via the CLI, resolving to
///      a seeded family runtime account with its Service as default root,
///   4. `POST /auth/token {jwt-bearer}` exchanges the Keycloak assertion → 200,
///   5. the exchanged Service token reaches a real `/v1/tenants/{tenantKey}/cards` 200,
///   6. the production `wyrd-client` middleware caches one exchange, reuses the
///      cached token while fresh, and re-exchanges on `force_refresh`.
///
/// Unlike the config-driven `workload_jwt_bearer_journey_keycloak`, every trust
/// record here is authored post-boot through the CLI the operator runs, proving
/// the `PgIssuerResolver`/`PgWorkloadBindingResolver` serve runtime-authored
/// rows immediately.
///
/// # Panics
/// Panics when the bound server, admin bootstrap, principal seeding, or either
/// CLI verb fails, the stored client secret is missing, empty, or equal to the
/// plaintext, the jwt-bearer exchange is not `200`, the exchanged token does not
/// reach `200`, the client middleware lifecycle assertions fail, or shutdown
/// fails.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn federated_cloud_journey_cli_authored_keycloak() {
    // Real socket: the `wyrd auth` CLI authors through HTTP against `/admin`.
    let srv = WyrdTestServerBuilder::default()
        .start_bound()
        .await
        .expect("bound server starts");
    let server_url: Url = srv
        .base_url()
        .expect("bound server exposes a base URL")
        .parse()
        .expect("base URL parses");

    // Foreign OIDC assertion from Keycloak; bind it to its real subject.
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let assertion = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    let subject = jwt_claims(&assertion)["sub"]
        .as_str()
        .expect("workload token carries a subject")
        .to_owned();

    // Admin SA holding admin → access token used as the CLI bearer.
    let admin = srv
        .bootstrap_service("cloud-journey-admin", &["admin"])
        .await
        .expect("admin service account bootstraps");
    let admin_token = srv
        .exchange_api_key(admin.api_key().expect("admin has api key"))
        .await
        .expect("admin api key exchange succeeds");

    // The family runtime account the binding resolves to, rooted at its
    // Service by default.
    let card_ref = binding_card_ref(CardKind::Service, "cloud-journey-sa");
    let principal = srv
        .seed_card_principal(&card_ref, &["editor"])
        .await
        .expect("workload principal seeds");

    // Author the trusted issuer THROUGH the real CLI verb, with a SecretPost
    // client secret that must round-trip to ciphertext at rest.
    let client_secret = "cli-authored-issuer-secret";
    assert_cli_succeeded(
        &wyrd_cli(
            trusted_issuer_add_args(&server_url, "SecretPost", "Workload"),
            &[
                ("WYRD_ACCESS_TOKEN", admin_token.clone()),
                ("WYRD_ISSUER_CLIENT_SECRET", client_secret.to_owned()),
            ],
        )
        .await,
        "CLI trusted-issuer add succeeds",
    );

    // Author the workload binding THROUGH the real CLI verb.
    assert_cli_succeeded(
        &wyrd_cli(
            workload_binding_add_args(&server_url, &subject, principal, card_ref.uid.as_ref()),
            &[("WYRD_ACCESS_TOKEN", admin_token.clone())],
        )
        .await,
        "CLI workload-binding add succeeds",
    );

    // Ciphertext-at-rest: the stored secret is sealed, never the plaintext.
    let ciphertext = srv
        .trusted_issuer_secret_ciphertext(srv.data_tenant_id(), &keycloak_issuer())
        .await
        .expect("ciphertext read succeeds")
        .expect("CLI-authored issuer stores a sealed client secret");
    assert!(
        !ciphertext.is_empty(),
        "stored client secret ciphertext is non-empty"
    );
    assert_ne!(
        ciphertext.as_slice(),
        client_secret.as_bytes(),
        "stored client secret is sealed ciphertext, not plaintext"
    );

    // jwt-bearer exchange against the CLI-authored issuer+binding → 200.
    let resp = post_jwt_bearer(&srv, &assertion).await;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "CLI-authored workload jwt-bearer exchange returns 200: {}",
        resp.status()
    );
    let bytes = to_bytes(resp.into_body(), 65_536)
        .await
        .expect("token body reads");
    let token_body: Value = serde_json::from_slice(&bytes).expect("token response is JSON");
    let wyrd_token = token_body["access_token"]
        .as_str()
        .expect("access_token present");

    // Terminal: the exchanged Service token reaches a real /v1/tenants/{tenantKey}/cards 200.
    assert_v1_delegated_write_ok(&srv, wyrd_token, "cloud-journey").await;

    // Client lifecycle: the production wyrd-client middleware caches one
    // exchange, reuses it while fresh, and re-exchanges on force_refresh.
    assert_client_workload_lifecycle(&srv, &assertion).await;

    srv.shutdown().await.expect("server shuts down cleanly");
}

/// Tenant human-login and workload-issuer client secrets are sealed through
/// the deployment's remote wrapping backend and opened through it by their
/// real consumers, before and after a restart:
///   1. a confidential Keycloak connection staged, tested, and activated
///      through the served API seals its secret through Transit, and its test
///      sign-in's code exchange already needs the opened secret;
///   2. a person then signs in through that connection;
///   3. a `SecretPost` trusted issuer authored through the CLI seals its
///      secret through Transit, and a jwt-bearer exchange against it, which
///      decodes the issuer and so opens the secret, returns `200`;
///   4. the restarted process opens both committed envelopes through Transit
///      again: the person signs in and the workload exchanges once more.
///
/// # Panics
/// Panics when any step deviates from the contract above.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn auth_client_secrets_open_through_vault_transit_across_restart() {
    let transit = wyrd_testing::kms::TransitFixture::start().await;
    let srv = WyrdTestServerBuilder::default()
        .with_kms_for_test(transit.config("identity", &[]))
        .start_bound()
        .await
        .expect("bound server starts");
    let server_url: Url = srv
        .base_url()
        .expect("bound server exposes a base URL")
        .parse()
        .expect("base URL parses");
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;

    // 1–2. Tenant human login through a confidential connection.
    let admin = tenant_admin(&srv, srv.data_tenant_id(), "transit-admin").await;
    activate_keycloak_connection(
        &srv,
        &admin,
        CONFIDENTIAL_HUMAN_CLIENT,
        "SecretPost",
        Some(CONFIDENTIAL_HUMAN_SECRET),
    )
    .await;
    human_login(
        &srv,
        &keycloak,
        CONFIDENTIAL_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let human_sealed = transit.requests("encrypt").await;
    assert!(
        human_sealed >= 1,
        "the connection secret sealed through Transit"
    );

    // 3. Workload exchange against a CLI-authored confidential issuer.
    let assertion = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    let subject = jwt_claims(&assertion)["sub"]
        .as_str()
        .expect("workload token carries a subject")
        .to_owned();
    let card_ref = binding_card_ref(CardKind::Service, "transit-workload");
    let principal = srv
        .seed_card_principal(&card_ref, &["editor"])
        .await
        .expect("workload principal seeds");
    assert_cli_succeeded(
        &wyrd_cli(
            trusted_issuer_add_args(&server_url, "SecretPost", "Workload"),
            &[
                ("WYRD_ACCESS_TOKEN", admin.token.clone()),
                (
                    "WYRD_ISSUER_CLIENT_SECRET",
                    "transit-issuer-secret".to_owned(),
                ),
            ],
        )
        .await,
        "CLI trusted-issuer add succeeds",
    );
    assert_cli_succeeded(
        &wyrd_cli(
            workload_binding_add_args(&server_url, &subject, principal, card_ref.uid.as_ref()),
            &[("WYRD_ACCESS_TOKEN", admin.token.clone())],
        )
        .await,
        "CLI workload-binding add succeeds",
    );
    assert!(
        transit.requests("encrypt").await > human_sealed,
        "the issuer secret sealed through Transit"
    );
    assert_eq!(
        post_jwt_bearer(&srv, &assertion).await.status(),
        StatusCode::OK,
        "the workload exchanges against the confidential issuer"
    );
    let opened = transit.requests("decrypt").await;
    assert!(
        opened >= 2,
        "both consumers opened their secret through Transit"
    );

    // 4. The restarted process opens both envelopes through Transit again.
    let srv = Box::pin(srv.restart_bound(WyrdTestServerBuilder::default()))
        .await
        .expect("server restarts");
    human_login(
        &srv,
        &keycloak,
        CONFIDENTIAL_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;
    let human_reopened = transit.requests("decrypt").await;
    assert!(
        human_reopened > opened,
        "the restarted sign-in opened its secret"
    );
    assert_eq!(
        post_jwt_bearer(&srv, &assertion).await.status(),
        StatusCode::OK,
        "the workload exchanges after the restart"
    );
    assert!(
        transit.requests("decrypt").await > human_reopened,
        "the restarted exchange opened the issuer secret"
    );

    srv.shutdown().await.expect("server shuts down cleanly");
}

/// Renewing and replacing auth client secrets through the shipped surfaces
/// keeps every client working with no reconfiguration:
///   1. a person signs in through a confidential Keycloak connection;
///   2. `POST /v1/tenants/{tenantKey}/identity/oidc/connections/{id}/renew-encryption` reseals its
///      secret under the same id and revision; the existing session still
///      reaches `/v1` and refreshes, and a fresh sign-in, whose code exchange
///      opens the renewed secret, completes;
///   3. a `SecretPost` trusted issuer and its workload binding are authored
///      through the CLI, and a workload exchanges against them;
///   4. `wyrd auth trusted-issuer renew-encryption` reseals the issuer secret
///      and `wyrd auth trusted-issuer replace-secret` stores a new one, each
///      changing the stored envelope while the binding keeps the workload
///      exchanging; `replace-secret` with no secret source is refused before
///      any request.
///
/// # Panics
/// Panics when any step deviates from the contract above.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn renewing_and_replacing_auth_secrets_keeps_clients_working() {
    let srv = WyrdTestServerBuilder::default()
        .start_bound()
        .await
        .expect("bound server starts");
    let server_url: Url = srv
        .base_url()
        .expect("bound server exposes a base URL")
        .parse()
        .expect("base URL parses");
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;

    // 1. A live session through a confidential connection.
    let admin = tenant_admin(&srv, srv.data_tenant_id(), "renewal-admin").await;
    let active = activate_keycloak_connection(
        &srv,
        &admin,
        CONFIDENTIAL_HUMAN_CLIENT,
        "SecretPost",
        Some(CONFIDENTIAL_HUMAN_SECRET),
    )
    .await;
    let session = human_login(
        &srv,
        &keycloak,
        CONFIDENTIAL_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;

    // 2. Renew over HTTP; the session and later sign-ins continue.
    let id = active["id"].as_str().expect("connection id");
    let (status, renewed) = call_json(
        &srv,
        &admin.token,
        Method::POST,
        &format!("{CONNECTIONS}/{id}/renew-encryption"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "renewal: {renewed}");
    assert_eq!(
        (&renewed["id"], &renewed["revision"], &renewed["state"]),
        (&active["id"], &active["revision"], &active["state"]),
        "renewal keeps the connection's identity and revision"
    );
    assert!(
        !renewed.to_string().contains(CONFIDENTIAL_HUMAN_SECRET),
        "the view never carries the secret"
    );
    let access_token = session["access_token"].as_str().expect("access token");
    assert_v1_delegated_write_ok(&srv, access_token, "renewed-session").await;
    let (status, refreshed) = post_refresh(
        &srv,
        session["refresh_token"].as_str().expect("refresh token"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the session refreshes: {refreshed}");
    human_login(
        &srv,
        &keycloak,
        CONFIDENTIAL_HUMAN_CLIENT,
        "alice",
        "alice-password",
    )
    .await;

    // 3. A CLI-authored confidential issuer and binding exchange.
    let assertion = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    let subject = jwt_claims(&assertion)["sub"]
        .as_str()
        .expect("workload token carries a subject")
        .to_owned();
    let card_ref = binding_card_ref(CardKind::Service, "renewal-workload");
    let principal = srv
        .seed_card_principal(&card_ref, &["editor"])
        .await
        .expect("workload principal seeds");
    let credential = [("WYRD_ACCESS_TOKEN", admin.token.clone())];
    assert_cli_succeeded(
        &wyrd_cli(
            trusted_issuer_add_args(&server_url, "SecretPost", "Workload"),
            &[
                ("WYRD_ACCESS_TOKEN", admin.token.clone()),
                ("WYRD_ISSUER_CLIENT_SECRET", "issuer-secret-v1".to_owned()),
            ],
        )
        .await,
        "CLI trusted-issuer add succeeds",
    );
    assert_cli_succeeded(
        &wyrd_cli(
            workload_binding_add_args(&server_url, &subject, principal, card_ref.uid.as_ref()),
            &credential,
        )
        .await,
        "CLI workload-binding add succeeds",
    );
    let exchanges = |label: &'static str| {
        let srv = &srv;
        let assertion = &assertion;
        async move {
            assert_eq!(
                post_jwt_bearer(srv, assertion).await.status(),
                StatusCode::OK,
                "the workload exchanges {label}"
            );
        }
    };
    exchanges("before any rotation").await;
    let stored = || async {
        srv.trusted_issuer_secret_ciphertext(srv.data_tenant_id(), &keycloak_issuer())
            .await
            .expect("ciphertext reads")
            .expect("the issuer stores a sealed secret")
    };
    let sealed = stored().await;

    // 4. Renew and replace through the CLI; the binding keeps working.
    let issuer_args = |verb: &str| {
        [
            "auth",
            "trusted-issuer",
            verb,
            "--issuer",
            &keycloak_issuer(),
            "--server",
            server_url.as_str(),
        ]
        .map(str::to_owned)
        .to_vec()
    };
    let output = wyrd_cli(issuer_args("renew-encryption"), &credential).await;
    assert_cli_succeeded(&output, "CLI trusted-issuer renew-encryption succeeds");
    assert!(String::from_utf8_lossy(&output.stdout).contains("renewed:"));
    let renewed_envelope = stored().await;
    assert_ne!(renewed_envelope, sealed, "renewal reseals the secret");
    exchanges("after renewal").await;

    let refused = wyrd_cli(issuer_args("replace-secret"), &credential).await;
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("WYRD_ISSUER_CLIENT_SECRET"),
        "replace-secret needs a secret source: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(
        stored().await,
        renewed_envelope,
        "a refused replacement sends nothing"
    );
    let output = wyrd_cli(
        issuer_args("replace-secret"),
        &[
            ("WYRD_ACCESS_TOKEN", admin.token.clone()),
            ("WYRD_ISSUER_CLIENT_SECRET", "issuer-secret-v2".to_owned()),
        ],
    )
    .await;
    assert_cli_succeeded(&output, "CLI trusted-issuer replace-secret succeeds");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("replaced:") && !stdout.contains("issuer-secret-v2"));
    assert_ne!(
        stored().await,
        renewed_envelope,
        "replacement stores a new secret"
    );
    exchanges("after replacement, through the unchanged binding").await;

    srv.shutdown().await.expect("server shuts down cleanly");
}

/// Assert the production `wyrd-client` workload-credential lifecycle end-to-end
/// against the live bound server: one cached exchange, reuse while fresh, and a
/// fresh re-exchange on `force_refresh` — the exact path a workload's transport
/// drives at startup and on a reactive `401`.
async fn assert_client_workload_lifecycle(srv: &WyrdTestServer, assertion: &str) {
    // Connect via `localhost` (not the bound `127.0.0.1`): the workload
    // exchange resolves the tenant from the request host first, and an IP host
    // is misread as a subdomain; a single-label `localhost` host yields no host
    // tenant, so the route falls back to the body `tenant` slug the
    // `WorkloadJwt` credential carries — the path this credential exists to
    // drive. Both names reach the same loopback listener.
    let base_url = srv
        .base_url()
        .expect("bound server exposes a base URL")
        .replace("127.0.0.1", "localhost");
    let config = ClientConfig {
        http: HttpConfig {
            base_url,
            ..HttpConfig::default()
        },
        token_cache: TokenCacheMode::InMemory,
        ..ClientConfig::default()
    };

    let middleware = AuthMiddleware::new(
        &config,
        ResolvedCredential::WorkloadJwt {
            jwt: SecretString::from(assertion.to_owned()),
            tenant: FIXTURE_TENANT_SLUG.to_owned(),
        },
    )
    .expect("workload auth middleware builds");

    // First bearer() exchanges the assertion once; the second returns the
    // cached token unchanged (a single /auth/token round-trip while fresh).
    let first = middleware
        .bearer()
        .await
        .expect("first workload exchange succeeds");
    let second = middleware.bearer().await.expect("cached bearer succeeds");
    assert_eq!(
        first.expose(),
        second.expose(),
        "cached workload token is reused while fresh (single exchange)"
    );

    // force_refresh re-exchanges, yielding a fresh, well-formed Wyrd token.
    let refreshed = middleware
        .force_refresh()
        .await
        .expect("force_refresh re-exchanges the assertion");
    assert!(
        !refreshed.expose().is_empty(),
        "refreshed token is non-empty"
    );
    assert_eq!(
        refreshed.expose().split('.').count(),
        3,
        "refreshed token is a 3-segment JWT"
    );

    // The exchanged token is a real Wyrd access token usable on /v1.
    assert_v1_delegated_write_ok(srv, refreshed.expose(), "cloud-journey-client").await;
}

// ─── Same-issuer two-tenant isolation ─────────────────────────────────────────

/// Prove RLS-scoped binding isolation: the SAME issuer URL authored in two
/// tenants, with a subject bound only in tenant A, resolves in A and fails
/// closed in B.
///   1. tenant A is the fixture tenant; tenant B is provisioned fresh,
///   2. per-tenant `admin` principals each author the same issuer via the
///      real CLI (so the issuer is trusted in BOTH tenants),
///   3. the `(issuer, subject)` binding is authored via the CLI only in A, and
///      its principal is seeded only in A,
///   4. a storage cross-check drives TWO distinct `TenantConn`s (RLS, not a
///      shared filter): the binding is visible under A, invisible under B,
///   5. the same Keycloak assertion resolves at tenant A's slug → 200, and at
///      tenant B's slug fails closed with `WYRD_AUTH_404_PRINCIPAL_NOT_FOUND`
///      (issuer trusted, binding absent).
///
/// # Panics
/// Panics when tenant B, either admin, or the tenant-A principal fails to
/// provision, a CLI verb fails, the binding is not visible under A or is
/// visible under B, tenant A's exchange is not `200`, or tenant B's exchange
/// does not fail closed with `WYRD_AUTH_404_PRINCIPAL_NOT_FOUND`.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn same_issuer_two_tenant_isolation_keycloak() {
    // Tenant A is the fixture tenant; tenant B is provisioned fresh.
    const TENANT_A_SLUG: &str = FIXTURE_TENANT_SLUG;
    const TENANT_B_SLUG: &str = "test-tenant-2";
    let srv = WyrdTestServerBuilder::default()
        .start_bound()
        .await
        .expect("bound server starts");
    let server_url: Url = srv
        .base_url()
        .expect("bound server exposes a base URL")
        .parse()
        .expect("base URL parses");

    let tenant_a = srv.data_tenant_id();
    let tenant_b = srv
        .seed_tenant(TENANT_B_SLUG)
        .await
        .expect("tenant B provisions");

    // The foreign assertion both tenants independently present.
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let assertion = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    let subject = jwt_claims(&assertion)["sub"]
        .as_str()
        .expect("workload token carries a subject")
        .to_owned();

    // Per-tenant admins, each minted under its own tenant so its
    // access token authors into that tenant.
    let admin_a = srv
        .bootstrap_service_in_tenant(tenant_a, "iso-admin-a", &["admin"])
        .await
        .expect("tenant A admin bootstraps");
    let admin_token_a = srv
        .exchange_api_key(admin_a.api_key().expect("admin A has api key"))
        .await
        .expect("admin A api key exchange succeeds");
    let admin_b = srv
        .bootstrap_service_in_tenant(tenant_b, "iso-admin-b", &["admin"])
        .await
        .expect("tenant B admin bootstraps");
    let admin_token_b = srv
        .exchange_api_key(admin_b.api_key().expect("admin B has api key"))
        .await
        .expect("admin B api key exchange succeeds");

    // Author the SAME issuer URL in BOTH tenants via the real CLI.
    for token in [&admin_token_a, &admin_token_b] {
        assert_cli_succeeded(
            &wyrd_cli(
                trusted_issuer_add_args(&server_url, "Public", "Workload"),
                &[("WYRD_ACCESS_TOKEN", token.clone())],
            )
            .await,
            "CLI trusted-issuer add succeeds",
        );
    }

    // Seed the account in tenant A only, then bind the subject ONLY in A (CLI).
    let card_ref = binding_card_ref(CardKind::Service, "iso-sa");
    let principal = srv
        .seed_card_principal_in_tenant(tenant_a, &card_ref, &["workload"])
        .await
        .expect("tenant A workload principal seeds");
    assert_cli_succeeded(
        &wyrd_cli(
            workload_binding_add_args(&server_url, &subject, principal, card_ref.uid.as_ref()),
            &[("WYRD_ACCESS_TOKEN", admin_token_a.clone())],
        )
        .await,
        "CLI workload-binding add (tenant A) succeeds",
    );

    // Storage cross-check via TWO distinct tenant connections (RLS, not a
    // shared filter): the binding is visible under A, absent under B.
    assert!(
        srv.workload_binding_exists(
            tenant_a,
            &keycloak_issuer(),
            &subject,
            Some("wyrd-workload")
        )
        .await
        .expect("tenant A binding lookup succeeds"),
        "binding is visible under tenant A's RLS scope"
    );
    assert!(
        !srv.workload_binding_exists(
            tenant_b,
            &keycloak_issuer(),
            &subject,
            Some("wyrd-workload")
        )
        .await
        .expect("tenant B binding lookup succeeds"),
        "binding is invisible under tenant B's RLS scope"
    );

    // Resolve at tenant A's slug → 200.
    let resp_a = post_jwt_bearer_for_tenant(&srv, &assertion, TENANT_A_SLUG).await;
    assert_eq!(
        resp_a.status(),
        StatusCode::OK,
        "tenant A resolves the bound subject: {}",
        resp_a.status()
    );

    // The SAME subject token at tenant B's slug fails closed (issuer trusted,
    // binding absent under B).
    assert_jwt_bearer_refused(
        post_jwt_bearer_for_tenant(&srv, &assertion, TENANT_B_SLUG).await,
        "tenant B fails closed for the unbound subject",
    )
    .await;

    srv.shutdown().await.expect("server shuts down cleanly");
}

// ─── Conformance: server route error codes ────────────────────────────────────

/// A jwt-bearer exchange against a server with no trusted external issuer fails
/// closed with a 401-family error code.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn conformance_untrusted_issuer_rejected() {
    let srv = WyrdTestServerBuilder::default()
        .start_in_process()
        .await
        .expect("test server starts");

    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer()).await;
    let token = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;

    assert_jwt_bearer_refused(post_jwt_bearer(&srv, &token).await, "untrusted issuer").await;
}

/// A browser sign-in for a route key naming no tenant is refused with
/// `401 INVALID_TOKEN` and sets no cookie; no request header plays a part.
///
/// # Panics
/// Panics when the server fails to start or the refusal differs.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn conformance_login_rejects_bare_localhost_host() {
    let srv = WyrdTestServerBuilder::default()
        .start_in_process()
        .await
        .expect("test server starts");

    let (status, cookies, body) = browser_login_request(&srv, "no-such-tenant").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["code"], "WYRD_AUTH_401_INVALID_TOKEN", "{body}");
    assert!(cookies.is_empty(), "a refusal sets no cookie: {cookies:?}");
}

// ─── Key rotation (Keycloak admin API) ────────────────────────────────────────

/// Force a Keycloak signing-key rotation via the admin REST API and verify that
/// both pre- and post-rotation tokens are well-formed JWTs with a `kid` header.
#[tokio::test]
#[ignore = "requires the Keycloak and Dex identity lane"]
async fn key_rotation_keycloak_admin_api() {
    let keycloak = OidcIssuerFixture::connect(&keycloak_issuer())
        .await
        .with_keycloak_admin(keycloak_admin());

    let pre_token = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    let pre_kid = extract_kid(&pre_token).expect("pre-rotation token has kid");

    keycloak.rotate_signing_key().await;

    let post_token = keycloak
        .workload_token("wyrd-workload", "wyrd-workload-secret", "wyrd-workload")
        .await;
    let post_kid = extract_kid(&post_token).expect("post-rotation token has kid");

    assert!(
        !pre_kid.is_empty() && !post_kid.is_empty(),
        "pre and post rotation tokens both carry a kid header"
    );
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

fn extract_kid(jwt: &str) -> Option<String> {
    let header_b64 = jwt.split('.').next()?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(header_b64)
        .ok()?;
    let header: Value = serde_json::from_slice(&bytes).ok()?;
    header["kid"].as_str().map(std::borrow::ToOwned::to_owned)
}

/// Run the `wyrd` CLI with `args` as an operator's shell would.
///
/// The CLI takes no secret as an argument: its tenant credential comes from
/// the ambient chain and an issuer client secret from the environment. The
/// child starts from an empty environment holding only `environment`, so no
/// credential of the developer's shell can authenticate it. The identity lane
/// builds the binary into the target directory that holds this test binary's
/// `deps/` directory.
///
/// # Panics
/// Panics when the `wyrd` binary cannot be found or started.
async fn wyrd_cli(args: Vec<String>, environment: &[(&str, String)]) -> std::process::Output {
    let test_binary = std::env::current_exe().expect("test binary path");
    let target_dir = test_binary
        .parent()
        .and_then(std::path::Path::parent)
        .expect("test binary lives in <target>/deps");
    let mut command = std::process::Command::new(target_dir.join("wyrd"));
    command.env_clear().args(args);
    for (name, value) in environment {
        command.env(name, value);
    }
    tokio::task::spawn_blocking(move || command.output())
        .await
        .expect("CLI wait joins")
        .expect("the wyrd binary starts")
}

/// Arguments for `wyrd auth trusted-issuer add` of the Keycloak issuer with
/// `client_auth` and `principal_kind`.
fn trusted_issuer_add_args(server: &Url, client_auth: &str, principal_kind: &str) -> Vec<String> {
    [
        "auth",
        "trusted-issuer",
        "add",
        "--issuer",
        &keycloak_issuer(),
        "--expected-audience",
        "wyrd-workload",
        "--client-id",
        "wyrd-workload",
        "--client-auth",
        client_auth,
        "--claim-subject",
        "sub",
        "--principal-kind",
        principal_kind,
        "--jwks-ttl-secs",
        "300",
        "--server",
        server.as_str(),
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Arguments for `wyrd auth workload-binding add` binding `subject` of the
/// Keycloak issuer to the Service account `principal`, optionally pinning
/// `workload_uid` as its default root.
fn workload_binding_add_args(
    server: &Url,
    subject: &str,
    principal: PrincipalId,
    workload_uid: Option<&CardUid>,
) -> Vec<String> {
    let mut args = [
        "auth",
        "workload-binding",
        "add",
        "--issuer",
        &keycloak_issuer(),
        "--subject",
        subject,
        "--audience",
        "wyrd-workload",
        "--principal",
        &principal.to_string(),
        "--server",
        server.as_str(),
    ]
    .map(str::to_owned)
    .to_vec();
    if let Some(uid) = workload_uid {
        args.extend(["--workload-uid".to_owned(), uid.to_string()]);
    }
    args
}

/// Assert the CLI exited successfully, reporting its stderr otherwise.
///
/// # Panics
/// Panics with `context` and the CLI's stderr when it exited unsuccessfully.
fn assert_cli_succeeded(output: &std::process::Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The catalog code of the structured error a failed CLI run printed first on
/// stderr, or `None` when it printed none.
fn cli_error_code(output: &std::process::Output) -> Option<String> {
    let first = String::from_utf8_lossy(&output.stderr)
        .lines()
        .next()?
        .to_owned();
    let error: Value = serde_json::from_str(&first).ok()?;
    error["code"].as_str().map(str::to_owned)
}
