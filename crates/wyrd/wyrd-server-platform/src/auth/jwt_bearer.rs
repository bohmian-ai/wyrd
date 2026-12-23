//! Workload OIDC `jwt-bearer` exchange.

use axum::http::HeaderMap;
use secrecy::SecretString;
use serde_json::json;
use wyrd_auth::issuance::ExchangedToken;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, TenantSlug};

use crate::state::PlatformState;
use wyrd_server_http::WyrdErrorResponse;
use wyrd_server_http::{auth_not_configured, invalid_token, tenant_slug_from_host};

/// Exchange a platform-attested workload assertion for a Wyrd access token.
///
/// Resolves the tenant from the request host (or the caller's fallback slug),
/// then hands the assertion and optional `workload_uid` root selector to the
/// workload exchange, which verifies it with
/// the issuance-side external verifier and mints through the shared tenant
/// issuer.
///
/// # Errors
/// Returns [`WyrdErrorResponse`] when the tenant cannot be resolved, auth is
/// not configured, or the workload exchange refuses the assertion.
#[tracing::instrument(level = "debug", skip(state, headers, assertion))]
pub async fn exchange_jwt_bearer(
    state: &PlatformState,
    headers: &HeaderMap,
    assertion: SecretString,
    tenant: Option<TenantSlug>,
    workload_uid: Option<CardUid>,
    request_id: &str,
) -> Result<ExchangedToken, WyrdErrorResponse> {
    let tenant_id = resolve_workload_tenant(state, headers, tenant).await?;
    let service = wyrd_auth::jwt_bearer::JwtBearer {
        issuer: state
            .auth
            .tenant_issuer(state.bifrost.scribe_outbox())
            .ok_or_else(auth_not_configured)?,
        verifier: state
            .auth
            .external_verifier
            .clone()
            .ok_or_else(auth_not_configured)?,
        workload_binding_resolver: state
            .auth
            .workload_binding_resolver
            .clone()
            .ok_or_else(auth_not_configured)?,
    };
    service
        .execute(
            state.postgres.wyrd(),
            tenant_id,
            assertion,
            workload_uid,
            request_id,
        )
        .await
        .map_err(WyrdErrorResponse::from)
}

async fn resolve_workload_tenant(
    state: &PlatformState,
    headers: &HeaderMap,
    tenant: Option<TenantSlug>,
) -> Result<DataTenantId, WyrdErrorResponse> {
    if let Some(host_tenant) = tenant_slug_from_host(headers) {
        return resolve_tenant_slug(state, &host_tenant)
            .await?
            .ok_or_else(|| invalid_token("request host tenant could not be resolved"));
    }

    let Some(fallback) = tenant else {
        return Err(invalid_token(
            "tenant could not be resolved for workload token",
        ));
    };
    resolve_tenant_slug(state, &fallback)
        .await?
        .ok_or_else(|| invalid_token("requested tenant could not be resolved"))
}

/// Resolve a workload tenant slug through the one `WyrdPostgres` resolver.
///
/// # Errors
/// Returns an [`WyrdError::AuthVerifyUnavailable`] response when the
/// resolver fails, including when no operator pool is configured.
async fn resolve_tenant_slug(
    state: &PlatformState,
    slug: &TenantSlug,
) -> Result<Option<DataTenantId>, WyrdErrorResponse> {
    state
        .postgres
        .wyrd()
        .resolve_tenant_slug(slug)
        .await
        .map_err(sql_error)
}

fn sql_error(error: impl Into<wyrd_sql::SqlError>) -> WyrdErrorResponse {
    let error = error.into();
    tracing::warn!(error = %error, "auth db unavailable");
    WyrdErrorResponse::from(WyrdError::AuthVerifyUnavailable {
        message: "auth backend unavailable".to_owned(),
        details: json!({ "retry_after_seconds": 1 }),
    })
}

#[cfg(test)]
mod pg_tests {
    use std::collections::{BTreeSet, HashMap};
    use std::sync::Arc;
    use std::time::Duration as StdDuration;

    use axum::http::{HeaderMap, header};
    use chrono::{Duration as ChronoDuration, Utc};
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
    use secrecy::{ExposeSecret, SecretString};
    use uuid::Uuid;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use wyrd_auth_issue::IssuingKey;
    use wyrd_auth_oidc::{
        ClaimMapping, ClaimPath, ClientAuth, JwksCache, TrustedIssuer, WorkloadBinding,
    };
    use wyrd_auth_verify::{
        ExternalVerifier, Kid, TokenVerifier, WyrdAuthVerifySettings, public_key_from_pem,
    };
    use wyrd_dev_fixtures::cards::seed_card_with_spec;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_runtime::{PrincipalKind, RoleRef};
    use wyrd_semver::VersionBlock;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{
        Attribution, CardAccess, FamilyRestriction, IssuerTokenPolicy, PLATFORM_AUDIT_PRINCIPAL,
        PrincipalId, WorkloadFamily, WorkloadKind,
    };
    use wyrd_spec::auth::{IssuerUrl, TokenType};
    use wyrd_spec::envelope::{CardKind, Spec};
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::ids::{CardName, CardUid, TenantSlug};
    use wyrd_spec::reference::CardRef;
    use wyrd_sql::TenantConn;
    use wyrd_sql::queries::auth::{
        SubjectColumns, advance_authorization_revision, insert_role_binding,
        insert_service_account, role_by_name, upsert_trusted_issuer, upsert_workload_binding,
    };
    use wyrd_storage::{LocalSigner, StorageHandle};

    use crate::state::PlatformState;
    use wyrd_auth::issue_api_key::WyrdApiKey;
    use wyrd_auth::pg_resolvers::{
        PgIssuerResolver, PgWorkloadBindingResolver, binding_write_from_binding,
        issuer_write_from_trusted,
    };
    use wyrd_auth::seed::seed_builtin_roles_for_tenant;
    use wyrd_server_outbox::recording::RecordingScribe;

    use super::exchange_jwt_bearer;

    const PRIVATE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEID78cHNjuFihX8aWPytQRoR2iUKHVXgdh92bcTcjQTYV\n-----END PRIVATE KEY-----\n";
    const PUBLIC_KEY_PEM: &[u8] = b"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAWhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ+DZ8Vw=\n-----END PUBLIC KEY-----\n";
    const EXTERNAL_ISSUER: &str = "https://idp.example.com/realms/workload";
    const EXTERNAL_AUDIENCE: &str = "wyrd-workload";
    const EXTERNAL_KID: &str = "ext-workload-key";
    const ED_X: &str = "WhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ-DZ8Vw";

    /// A bound workload assertion exchanges for a Service access token whose
    /// principal is the binding's stable account with its granted roles, no
    /// refresh token, and one successful self-attributed audit row.
    ///
    /// # Panics
    /// Panics when fixture seeding or the exchange fails, or when the issued
    /// token's principal, roles, token type, refresh token, or audit row differ
    /// from the binding's Service account.
    #[tokio::test]
    async fn workload_jwt_bearer_mints_service_token() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let subject = "system:serviceaccount:default:svc";
        let role_name = builtin_role_name();
        let account = bootstrap_principal(&fixture, tenant, "svc", None, &[role_name])
            .await
            .expect("service account seeds");
        let (state, scribe) = crate::state::test_support::attach_recording_scribe(
            test_state_with_external(
                &fixture,
                vec![trusted_issuer(
                    tenant,
                    jwks_uri(&fixture).await,
                    EXTERNAL_AUDIENCE,
                )],
                vec![binding(
                    tenant,
                    subject,
                    account,
                    None,
                    Some(EXTERNAL_AUDIENCE),
                )],
            )
            .await,
        );

        let assertion = encode_external_token(&external_claims(
            subject,
            EXTERNAL_AUDIENCE,
            ChronoDuration::hours(1),
        ));
        let exchanged = exchange_jwt_bearer(
            &state,
            &tenant_headers(tenant_slug(&fixture)),
            SecretString::from(assertion),
            None,
            None,
            "req-1",
        )
        .await
        .expect("jwt-bearer exchange succeeds");

        let principal =
            authorize_issued_token(&state, tenant, exchanged.access_token.expose_secret()).await;
        assert_eq!(principal.kind, PrincipalKind::Service);
        assert_eq!(principal.id.as_uuid(), account);
        assert_eq!(principal.card_access, CardAccess::AnyRegistered);
        assert_eq!(principal.workload_uid, None);
        assert_eq!(role_names(&principal.roles), set_of(&[role_name]));
        assert_eq!(exchanged.token_type, TokenType::Bearer);
        assert!(
            exchanged.refresh_token.is_none(),
            "workload jwt-bearer grant must not issue a refresh token"
        );

        let rows = audit_rows(&state, &scribe, tenant).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].subject_principal_id, rows[0].actor_principal_id);
        assert_eq!(rows[0].error_tag, "");
    }

    /// The tenant slug fallback resolves the workload tenant when the host
    /// names none, and a binding's pinned default Service root becomes the
    /// token's exact root.
    ///
    /// # Panics
    /// Panics when fixture seeding or the slug-fallback exchange fails, or when
    /// the issued token does not carry the binding's account and pinned root.
    #[tokio::test]
    async fn workload_jwt_bearer_falls_back_to_tenant_slug_with_service_root() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let slug = tenant_slug(&fixture);
        let subject = "spiffe://cluster.local/ns/default/sa/agent";
        let role_name = builtin_role_name();
        let account = bootstrap_principal(&fixture, tenant, "agent-runtime", None, &[role_name])
            .await
            .expect("service account seeds");
        let agent = seed_root(&fixture, tenant, CardKind::Service, "agent", "1.0.0").await;
        let state = test_state_with_external(
            &fixture,
            vec![trusted_issuer(
                tenant,
                jwks_uri(&fixture).await,
                EXTERNAL_AUDIENCE,
            )],
            vec![binding(
                tenant,
                subject,
                account,
                Some(agent.clone()),
                Some(EXTERNAL_AUDIENCE),
            )],
        )
        .await;

        let assertion = encode_external_token(&external_claims(
            subject,
            EXTERNAL_AUDIENCE,
            ChronoDuration::hours(1),
        ));
        let exchanged = exchange_jwt_bearer(
            &state,
            &localhost_headers(),
            SecretString::from(assertion),
            Some(slug),
            None,
            "req-2",
        )
        .await
        .expect("jwt-bearer exchange succeeds");

        let verified = verify_issued_token(&state, tenant, exchanged.access_token.expose_secret())
            .expect("issued token verifies");
        assert_eq!(verified.principal.id.as_uuid(), account);
        assert_eq!(verified.principal.workload_uid, Some(agent.clone()));
        assert!(verified.principal.authorizes_card_uid(&agent));
    }

    /// A binding whose pinned default root is an Agent issues nothing:
    /// workloads are Services only, and the refusal is the same one an
    /// unknown root earns.
    ///
    /// # Panics
    /// Panics when fixture seeding fails or the exchange does not fail with
    /// `WorkloadUidRefused`.
    #[tokio::test]
    async fn workload_jwt_bearer_refuses_an_agent_default_root() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let slug = tenant_slug(&fixture);
        let subject = "spiffe://cluster.local/ns/default/sa/agent";
        let role_name = builtin_role_name();
        let account = bootstrap_principal(&fixture, tenant, "agent-runtime", None, &[role_name])
            .await
            .expect("service account seeds");
        let agent = seed_root(&fixture, tenant, CardKind::Agent, "agent", "1.0.0").await;
        let state = test_state_with_external(
            &fixture,
            vec![trusted_issuer(
                tenant,
                jwks_uri(&fixture).await,
                EXTERNAL_AUDIENCE,
            )],
            vec![binding(
                tenant,
                subject,
                account,
                Some(agent),
                Some(EXTERNAL_AUDIENCE),
            )],
        )
        .await;

        let assertion = encode_external_token(&external_claims(
            subject,
            EXTERNAL_AUDIENCE,
            ChronoDuration::hours(1),
        ));
        let refused = exchange_jwt_bearer(
            &state,
            &localhost_headers(),
            SecretString::from(assertion),
            Some(slug),
            None,
            "req-agent-root",
        )
        .await
        .expect_err("an Agent root is refused");
        assert!(
            matches!(refused.0, WyrdError::WorkloadUidRefused { .. }),
            "{:?}",
            refused.0
        );
    }

    /// An assertion for an audience the trusted issuer does not expect is
    /// refused as an invalid token and audited under the platform principal.
    ///
    /// # Panics
    /// Panics when fixture seeding fails, the exchange succeeds or fails with
    /// anything but `InvalidToken`, or the single audit row is not a platform
    /// `INVALID_TOKEN` denial.
    #[tokio::test]
    async fn wrong_audience_is_rejected_and_audited() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let role_name = builtin_role_name();
        let account = bootstrap_principal(&fixture, tenant, "svc", None, &[role_name])
            .await
            .expect("service account seeds");
        let (state, scribe) = crate::state::test_support::attach_recording_scribe(
            test_state_with_external(
                &fixture,
                vec![trusted_issuer(
                    tenant,
                    jwks_uri(&fixture).await,
                    EXTERNAL_AUDIENCE,
                )],
                vec![binding(
                    tenant,
                    "system:serviceaccount:default:svc",
                    account,
                    None,
                    Some(EXTERNAL_AUDIENCE),
                )],
            )
            .await,
        );

        let assertion = encode_external_token(&external_claims(
            "system:serviceaccount:default:svc",
            "wrong-audience",
            ChronoDuration::hours(1),
        ));
        let error = exchange_jwt_bearer(
            &state,
            &tenant_headers(tenant_slug(&fixture)),
            SecretString::from(assertion),
            None,
            None,
            "req-3",
        )
        .await
        .expect_err("wrong audience rejected");
        assert!(matches!(error.0, WyrdError::InvalidToken { .. }));

        let rows = audit_rows(&state, &scribe, tenant).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].subject_principal_id,
            PLATFORM_AUDIT_PRINCIPAL.as_uuid()
        );
        assert_eq!(
            rows[0].actor_principal_id,
            PLATFORM_AUDIT_PRINCIPAL.as_uuid()
        );
        assert_eq!(rows[0].error_tag, "INVALID_TOKEN");
    }

    /// An assertion whose `exp` is two minutes in the past is refused as an
    /// expired token.
    ///
    /// # Panics
    /// Panics when fixture seeding fails or the exchange does not fail with
    /// `TokenExpired`.
    #[tokio::test]
    async fn expired_assertion_is_rejected() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let account = bootstrap_principal(&fixture, tenant, "svc", None, &[])
            .await
            .expect("service account seeds");
        let state = test_state_with_external(
            &fixture,
            vec![trusted_issuer(
                tenant,
                jwks_uri(&fixture).await,
                EXTERNAL_AUDIENCE,
            )],
            vec![binding(
                tenant,
                "system:serviceaccount:default:svc",
                account,
                None,
                Some(EXTERNAL_AUDIENCE),
            )],
        )
        .await;

        let assertion = encode_external_token(&external_claims(
            "system:serviceaccount:default:svc",
            EXTERNAL_AUDIENCE,
            ChronoDuration::seconds(-120),
        ));
        let error = exchange_jwt_bearer(
            &state,
            &tenant_headers(tenant_slug(&fixture)),
            SecretString::from(assertion),
            None,
            None,
            "req-4",
        )
        .await
        .expect_err("expired assertion rejected");
        assert!(matches!(error.0, WyrdError::TokenExpired { .. }));
    }

    /// An assertion from an issuer the tenant does not trust is refused as an
    /// invalid token.
    ///
    /// # Panics
    /// Panics when fixture seeding fails or the exchange does not fail with
    /// `InvalidToken`.
    #[tokio::test]
    async fn untrusted_issuer_is_rejected() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = test_state_with_external(
            &fixture,
            vec![trusted_issuer(
                tenant,
                jwks_uri(&fixture).await,
                EXTERNAL_AUDIENCE,
            )],
            vec![],
        )
        .await;

        let assertion = encode_external_token(&serde_json::json!({
            "sub": "system:serviceaccount:default:svc",
            "iss": "https://idp.example.com/realms/untrusted",
            "aud": EXTERNAL_AUDIENCE,
            "exp": (Utc::now() + ChronoDuration::hours(1)).timestamp(),
            "iat": Utc::now().timestamp(),
        }));
        let error = exchange_jwt_bearer(
            &state,
            &tenant_headers(tenant_slug(&fixture)),
            SecretString::from(assertion),
            None,
            None,
            "req-5",
        )
        .await
        .expect_err("untrusted issuer rejected");
        assert!(matches!(error.0, WyrdError::InvalidToken { .. }));
    }

    /// A verified assertion whose subject has no server-owned workload binding
    /// is refused as `PrincipalNotFound`, even when a Service account exists.
    ///
    /// # Panics
    /// Panics when fixture seeding fails or the exchange does not fail with
    /// `PrincipalNotFound`.
    #[tokio::test]
    async fn server_owned_binding_denial_returns_principal_not_found() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let role_name = builtin_role_name();
        bootstrap_principal(&fixture, tenant, "svc", None, &[role_name])
            .await
            .expect("service account seeds");
        let state = test_state_with_external(
            &fixture,
            vec![trusted_issuer(
                tenant,
                jwks_uri(&fixture).await,
                EXTERNAL_AUDIENCE,
            )],
            vec![],
        )
        .await;

        let assertion = encode_external_token(&external_claims(
            "system:serviceaccount:default:svc",
            EXTERNAL_AUDIENCE,
            ChronoDuration::hours(1),
        ));
        let error = exchange_jwt_bearer(
            &state,
            &tenant_headers(tenant_slug(&fixture)),
            SecretString::from(assertion),
            None,
            None,
            "req-6",
        )
        .await
        .expect_err("unbound workload rejected");
        assert!(matches!(error.0, WyrdError::PrincipalNotFound { .. }));
    }

    /// A cloud workload-identity `principal://` subject resolves through its
    /// server-owned binding to the bound Service account like any other
    /// subject shape.
    ///
    /// # Panics
    /// Panics when fixture seeding or the exchange fails, or when the issued
    /// token is not a Service token for the bound account.
    #[tokio::test]
    async fn cloud_workload_subject_shape_uses_server_owned_binding() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let subject = "principal://iam.googleapis.com/projects/123/locations/global/workloadIdentityPools/pool/subject/deploy";
        let role_name = builtin_role_name();
        let account = bootstrap_principal(&fixture, tenant, "cloud-service", None, &[role_name])
            .await
            .expect("cloud service account seeds");
        let state = test_state_with_external(
            &fixture,
            vec![trusted_issuer(
                tenant,
                jwks_uri(&fixture).await,
                EXTERNAL_AUDIENCE,
            )],
            vec![binding(
                tenant,
                subject,
                account,
                None,
                Some(EXTERNAL_AUDIENCE),
            )],
        )
        .await;

        let assertion = encode_external_token(&external_claims(
            subject,
            EXTERNAL_AUDIENCE,
            ChronoDuration::hours(1),
        ));
        let exchanged = exchange_jwt_bearer(
            &state,
            &tenant_headers(tenant_slug(&fixture)),
            SecretString::from(assertion),
            None,
            None,
            "req-cloud",
        )
        .await
        .expect("cloud workload exchange succeeds");

        let verified = verify_issued_token(&state, tenant, exchanged.access_token.expose_secret())
            .expect("issued token verifies");
        assert_eq!(verified.principal.kind, PrincipalKind::Service);
        assert_eq!(verified.principal.id.as_uuid(), account);
    }

    /// The same issuer and subject bound in tenant A grant nothing when the
    /// exchange targets tenant B, which trusts the issuer but holds no binding.
    ///
    /// # Panics
    /// Panics when fixture or tenant B seeding fails, or the tenant B exchange
    /// does not fail with `PrincipalNotFound`.
    #[tokio::test]
    async fn same_issuer_subject_is_tenant_scoped() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant_a = fixture.data_tenant_id();
        let tenant_b = tenant_b(&fixture).await;
        let role_name = builtin_role_name();
        let subject = "system:serviceaccount:default:svc";
        let jwks = jwks_uri(&fixture).await;
        let account = bootstrap_principal(&fixture, tenant_a, "svc", None, &[role_name])
            .await
            .expect("service account seeds");
        let state = test_state_with_external(
            &fixture,
            vec![
                trusted_issuer(tenant_a, jwks.clone(), EXTERNAL_AUDIENCE),
                trusted_issuer(tenant_b, jwks, EXTERNAL_AUDIENCE),
            ],
            vec![binding(
                tenant_a,
                subject,
                account,
                None,
                Some(EXTERNAL_AUDIENCE),
            )],
        )
        .await;

        let assertion = encode_external_token(&external_claims(
            subject,
            EXTERNAL_AUDIENCE,
            ChronoDuration::hours(1),
        ));
        let error = exchange_jwt_bearer(
            &state,
            &localhost_headers(),
            SecretString::from(assertion),
            Some(TenantSlug::new("workload-tenant-b").expect("slug is valid")),
            None,
            "req-7",
        )
        .await
        .expect_err("tenant B binding missing");
        assert!(matches!(error.0, WyrdError::PrincipalNotFound { .. }));
    }

    /// A binding maps a verified workload to one stable Service account and
    /// its context: an explicit `workload_uid` wins, then the binding's
    /// pinned default, then rootless family semantics, always inside the
    /// account's restriction. Assertion claims naming another principal grant
    /// nothing, a binding to anything but an active Service account never
    /// lands, and foreign and unknown roots — explicit or pinned — refuse
    /// identically.
    ///
    /// # Panics
    /// Panics when fixture seeding fails, the stray binding lands, an allowed
    /// root is not selected with the binding's account and roles, the rootless
    /// exchange does not carry the family restriction, or a foreign, unknown,
    /// or misbound root is not refused with one identical `WorkloadUidRefused`
    /// code.
    #[tokio::test]
    async fn stable_account_mapping_selects_only_allowed_context() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let role_name = builtin_role_name();
        let family = WorkloadFamily {
            kind: WorkloadKind::Service,
            name: CardName::new("checkout").expect("static card name is valid"),
        };
        let account = bootstrap_principal(
            &fixture,
            tenant,
            "checkout-runtime",
            Some(&family),
            &[role_name],
        )
        .await
        .expect("family account seeds");
        let other = bootstrap_principal(&fixture, tenant, "other", None, &[])
            .await
            .expect("other account seeds");
        let release_1 = seed_root(&fixture, tenant, CardKind::Service, "checkout", "1.0.0").await;
        let release_2 = seed_root(&fixture, tenant, CardKind::Service, "checkout", "2.0.0").await;
        let foreign = seed_root(&fixture, tenant, CardKind::Service, "billing", "1.0.0").await;
        let unknown = CardUid::from_uuid(Uuid::now_v7()).expect("v7 Card UID");

        let pinned = "system:serviceaccount:shop:checkout";
        let rootless = "system:serviceaccount:shop:checkout-batch";
        let misbound = "system:serviceaccount:shop:checkout-misbound";
        let state = test_state_with_external(
            &fixture,
            vec![trusted_issuer(
                tenant,
                jwks_uri(&fixture).await,
                EXTERNAL_AUDIENCE,
            )],
            vec![
                binding(
                    tenant,
                    pinned,
                    account,
                    Some(release_1.clone()),
                    Some(EXTERNAL_AUDIENCE),
                ),
                binding(tenant, rootless, account, None, Some(EXTERNAL_AUDIENCE)),
                binding(
                    tenant,
                    misbound,
                    account,
                    Some(foreign.clone()),
                    Some(EXTERNAL_AUDIENCE),
                ),
            ],
        )
        .await;

        // A binding to an unknown principal never lands.
        let mut conn = fixture
            .tenant_conn_for(tenant)
            .await
            .expect("tenant conn opens");
        let stray = binding(
            tenant,
            "system:serviceaccount:shop:stray",
            Uuid::now_v7(),
            None,
            Some(EXTERNAL_AUDIENCE),
        );
        assert!(
            !upsert_workload_binding(&mut conn, &binding_write_from_binding(&stray))
                .await
                .expect("binding upsert runs"),
            "a binding to anything but an active Service account is refused"
        );
        conn.commit().await.expect("stray upsert commits");

        let exchange = |subject: &'static str, workload_uid: Option<CardUid>| {
            let state = state.clone();
            let slug = tenant_slug(&fixture);
            async move {
                let mut claims =
                    external_claims(subject, EXTERNAL_AUDIENCE, ChronoDuration::hours(1));
                // Assertion claims naming another account or root grant nothing.
                claims["principal_id"] = serde_json::json!(other.to_string());
                claims["workload_uid"] = serde_json::json!(foreign_claim());
                let exchanged = exchange_jwt_bearer(
                    &state,
                    &tenant_headers(slug),
                    SecretString::from(encode_external_token(&claims)),
                    None,
                    workload_uid,
                    "req-select",
                )
                .await?;
                Ok::<_, wyrd_server_http::WyrdErrorResponse>(
                    authorize_issued_token(&state, tenant, exchanged.access_token.expose_secret())
                        .await,
                )
            }
        };

        for (subject, explicit, root) in [
            (pinned, Some(release_2.clone()), &release_2),
            (pinned, None, &release_1),
            (rootless, Some(release_1.clone()), &release_1),
        ] {
            let principal = exchange(subject, explicit)
                .await
                .expect("an allowed root is selected");
            assert_eq!(principal.id.as_uuid(), account, "identity is the binding's");
            assert_eq!(principal.workload_uid.as_ref(), Some(root));
            assert!(principal.authorizes_card_uid(root));
            assert_eq!(role_names(&principal.roles), set_of(&[role_name]));
        }

        let principal = exchange(rootless, None)
            .await
            .expect("a rootless family exchange succeeds");
        assert_eq!(principal.id.as_uuid(), account);
        assert_eq!(principal.workload_uid, None);
        assert_eq!(
            principal.card_access,
            CardAccess::RootRequired {
                restriction: FamilyRestriction::Family(family.clone()),
            }
        );

        let mut codes = Vec::new();
        for (subject, explicit) in [
            (pinned, Some(foreign.clone())),
            (pinned, Some(unknown.clone())),
            (misbound, None),
        ] {
            let error = exchange(subject, explicit)
                .await
                .expect_err("a root outside the restriction is refused");
            assert!(
                matches!(error.0, WyrdError::WorkloadUidRefused { .. }),
                "{:?}",
                error.0
            );
            codes.push(error.0.code());
        }
        assert!(
            codes.windows(2).all(|pair| pair[0] == pair[1]),
            "foreign and unknown roots refuse identically: {codes:?}"
        );
    }

    /// The API-key exchange keeps issuing bearer tokens, without a refresh
    /// token, alongside the workload jwt-bearer grant.
    ///
    /// # Panics
    /// Panics when fixture seeding, key issuance, or the exchange fails, or
    /// when the exchange returns a refresh token.
    #[tokio::test]
    async fn api_key_grant_still_mints() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let role_name = builtin_role_name();
        let state = test_state_with_external(&fixture, Vec::new(), Vec::new()).await;
        bootstrap_principal(&fixture, tenant, "api-key", None, &[role_name])
            .await
            .expect("service account seeds");
        let token = issue_api_key(&fixture, tenant, "api-key").await;

        let mut conn = fixture
            .tenant_conn_for(tenant)
            .await
            .expect("tenant conn opens");
        let exchanged = wyrd_auth::exchange_api_key::ExchangeApiKey {
            issuer: state
                .auth
                .tenant_issuer(state.bifrost.scribe_outbox())
                .expect("issuing key configured"),
        }
        .execute(&mut conn, SecretString::from(token), None, "req-api-key")
        .await
        .expect("api-key exchange still succeeds");
        conn.commit().await.expect("api-key exchange commits");

        assert_eq!(exchanged.token_type, TokenType::Bearer);
        assert!(
            exchanged.refresh_token.is_none(),
            "a machine re-exchanges its durable credential instead of holding a refresh token"
        );
    }

    fn test_state(fixture: &PgFixture) -> PlatformState {
        let postgres = Arc::new(wyrd_server_foundation::ServerPostgres::from_parts(
            fixture.wyrd_postgres().clone(),
            fixture.vala_postgres().clone(),
        ));
        let dir = tempfile::tempdir().expect("jwt-bearer storage tempdir");
        let storage_root = dir.keep().join("jwt-bearer-storage");
        std::fs::create_dir_all(&storage_root).expect("storage root creates");
        let signer = LocalSigner::new(storage_root).expect("local signer creates");
        crate::state::test_support::test_app_state(
            postgres,
            Arc::new(StorageHandle::new(signer)),
            crate::state::test_support::test_catalog(),
        )
    }

    /// Build an [`PlatformState`] whose auth owner serves the given trusted issuers
    /// and workload bindings from Postgres through the production Pg
    /// resolvers, with a local Ed25519 issuing key and an external verifier.
    ///
    /// # Panics
    /// Panics when an issuer or binding fails to seed or commit, a binding
    /// does not target an active Service account, or the issuing key, kid, or
    /// public key fails to parse.
    async fn test_state_with_external(
        fixture: &PgFixture,
        trusted: Vec<TrustedIssuer>,
        bindings: Vec<WorkloadBinding>,
    ) -> PlatformState {
        // Seed issuers (and then bindings, which FK-reference them) directly into
        // Postgres so the production Pg resolvers serve them per-request. These
        // test issuers use PrivateKeyJwt and carry no secret, so no `[kms]` is
        // needed. Each issuer/binding carries its own tenant for tenant-scoping.
        for issuer in &trusted {
            let write = issuer_write_from_trusted(issuer, None)
                .await
                .expect("issuer encodes");
            let mut conn = fixture
                .tenant_conn_for(issuer.tenant_id)
                .await
                .expect("tenant conn opens");
            upsert_trusted_issuer(&mut conn, &write)
                .await
                .expect("issuer upsert");
            conn.commit().await.expect("issuer seed commits");
        }
        for binding in &bindings {
            let write = binding_write_from_binding(binding);
            let mut conn = fixture
                .tenant_conn_for(binding.tenant_id)
                .await
                .expect("tenant conn opens");
            assert!(
                upsert_workload_binding(&mut conn, &write)
                    .await
                    .expect("binding upsert"),
                "the binding targets an active Service account"
            );
            conn.commit().await.expect("binding seed commits");
        }

        let issuer_resolver =
            Arc::new(PgIssuerResolver::new(fixture.wyrd_postgres().clone(), None));
        let binding_resolver = Arc::new(PgWorkloadBindingResolver::new(
            fixture.wyrd_postgres().clone(),
        ));

        let issuing_key = Arc::new(
            IssuingKey::from_ed_pem(
                SecretString::from(PRIVATE_KEY_PEM.to_owned()),
                Kid::new("k1").expect("kid is valid"),
                "wyrd",
            )
            .expect("issuing key parses"),
        );
        let mut local_keys = HashMap::new();
        local_keys.insert(
            Kid::new("k1").expect("kid is valid"),
            Arc::new(public_key_from_pem(PUBLIC_KEY_PEM).expect("public key parses")),
        );
        let verifier = TokenVerifier::new(local_keys, "wyrd", WyrdAuthVerifySettings::default());
        let external_verifier = ExternalVerifier::new(
            Arc::new(JwksCache::new(
                wyrd_auth_oidc::ScreenedHttp::allowing_internal(),
                StdDuration::from_mins(5),
                StdDuration::from_secs(5),
            )),
            Arc::clone(&issuer_resolver),
            WyrdAuthVerifySettings::default(),
        );
        test_state(fixture).with_owners_for_test(|owners| {
            *owners.auth.auth_mut_for_test() = wyrd_server_auth::ServerAuth {
                issuing_key: Some(issuing_key),
                token_verifier: Some(Arc::new(verifier)),
                external_verifier: Some(Arc::new(external_verifier)),
                trusted_issuer_resolver: Some(issuer_resolver),
                workload_binding_resolver: Some(binding_resolver),
                ..wyrd_server_auth::ServerAuth::default()
            }
        })
    }

    /// Insert a stable Service account named `name`, restricted to `family`
    /// when given, with the named roles and return its id, so each test
    /// starts from an account the grant path can actually resolve.
    ///
    /// # Errors
    /// Returns the [`sqlx::Error`] of the failing insert.
    ///
    /// # Panics
    /// Panics when the tenant connection does not open, builtin roles fail to
    /// seed, a named role is not a builtin role, or the seed fails to commit.
    async fn bootstrap_principal(
        fixture: &PgFixture,
        tenant: DataTenantId,
        name: &str,
        family: Option<&WorkloadFamily>,
        role_names: &[&str],
    ) -> Result<Uuid, sqlx::Error> {
        let mut conn = fixture
            .tenant_conn_for(tenant)
            .await
            .expect("tenant conn opens");
        seed_builtin_roles_for_tenant(&mut conn, tenant)
            .await
            .expect("builtin roles seed");
        let creator_id = insert_creator_user(fixture, tenant).await?;
        let id = Uuid::now_v7();
        insert_service_account(
            &mut conn,
            id,
            "service",
            family,
            name,
            None,
            Attribution::direct(PrincipalId::new(creator_id)),
        )
        .await?;
        for role_name in role_names {
            let role = role_by_name(&mut conn, role_name)
                .await?
                .expect("builtin role exists");
            let subject = SubjectColumns {
                user_id: None,
                service_account_id: Some(id),
                group_id: None,
            };
            insert_role_binding(
                &mut conn,
                Uuid::now_v7(),
                role.id,
                subject,
                &wyrd_spec::auth::PermissionScope::All,
                wyrd_spec::auth::RoleSource::Direct,
            )
            .await?;
        }
        advance_authorization_revision(&mut conn).await?;
        conn.commit().await.expect("principal seed commits");
        Ok(id)
    }

    /// Register an active `kind`/`name`@`version` root Card in `tenant` and
    /// return its registry uid.
    ///
    /// # Panics
    /// Panics when seeding or the uid read-back fails.
    async fn seed_root(
        fixture: &PgFixture,
        tenant: DataTenantId,
        kind: CardKind,
        name: &str,
        version: &str,
    ) -> CardUid {
        let creator = insert_creator_user(fixture, tenant)
            .await
            .expect("creator user inserts");
        let root = card_ref(kind, name, version);
        let mut conn = fixture
            .tenant_conn_for(tenant)
            .await
            .expect("tenant conn opens");
        insert_test_card(&mut conn, &root, creator)
            .await
            .expect("root card seeds");
        let uid = wyrd_sql::queries::cards::get_card_by_ref(
            &mut conn,
            root.kind.clone(),
            &root.name,
            &root.version,
        )
        .await
        .expect("root card registered")
        .card_uid;
        conn.commit().await.expect("root seed commits");
        uid
    }

    /// Seeds a minimal Card of `target_ref`'s kind owned by `creator`; an
    /// Agent first seeds its `<name>-prompt` Prompt Card and references it.
    ///
    /// # Errors
    /// Never returns an error; the `Result` matches the fixture helpers it is
    /// called alongside.
    ///
    /// # Panics
    /// Panics when a fixture spec does not decode, seeding fails, or the kind is
    /// not a Service, Agent, or Prompt.
    async fn insert_test_card(
        conn: &mut TenantConn<'_>,
        target_ref: &CardRef,
        creator: Uuid,
    ) -> Result<(), sqlx::Error> {
        let spec = match &target_ref.kind {
            CardKind::Service => {
                Spec::from_kind_and_value(&CardKind::Service, serde_json::json!({}))
                    .expect("service fixture spec decodes")
            }
            CardKind::Agent => {
                let prompt_ref = card_ref(
                    CardKind::Prompt,
                    &format!("{}-prompt", target_ref.name),
                    "1.0.0",
                );
                let prompt_spec = Spec::from_kind_and_value(
                    &CardKind::Prompt,
                    serde_json::json!({
                        "provider": "openai",
                        "model": "gpt-4o-mini",
                        "system": "Fixture agent."
                    }),
                )
                .expect("prompt fixture spec decodes");
                seed_card_with_spec(conn, &prompt_ref, &prompt_spec, creator).await;
                Spec::from_kind_and_value(
                    &CardKind::Agent,
                    serde_json::json!({
                        "prompt": prompt_ref, "execution_route": {"kind": "native"},
                    }),
                )
                .expect("agent fixture spec decodes")
            }
            CardKind::Prompt => Spec::from_kind_and_value(
                &CardKind::Prompt,
                serde_json::json!({
                    "provider": "openai",
                    "model": "gpt-4o-mini",
                    "messages": "Fixture agent."
                }),
            )
            .expect("prompt fixture spec decodes"),
            other => panic!("unexpected test card kind: {other:?}"),
        };
        seed_card_with_spec(conn, target_ref, &spec, creator).await;
        Ok(())
    }

    async fn insert_creator_user(
        fixture: &PgFixture,
        tenant: DataTenantId,
    ) -> Result<Uuid, sqlx::Error> {
        let mut conn = fixture
            .tenant_conn_for(tenant)
            .await
            .expect("tenant conn opens");
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wyrd.auth_users (id, data_tenant_id, email, password_hash, auth_type, status)
             VALUES ($1, $2, $3, NULL, 'password', 'active')",
        )
        .bind(id)
        .bind(tenant.as_uuid())
        .bind(format!("creator-{id}@test.wyrd"))
        .execute(&mut **conn.transaction())
        .await?;
        conn.commit().await.expect("creator seed commits");
        Ok(id)
    }

    async fn issue_api_key(fixture: &PgFixture, tenant: DataTenantId, name: &str) -> String {
        let mut conn = fixture
            .tenant_conn_for(tenant)
            .await
            .expect("tenant conn opens");
        let row = sqlx::query_as::<_, (Uuid,)>(
            "SELECT id FROM wyrd.auth_service_accounts WHERE data_tenant_id = $1 AND name = $2",
        )
        .bind(tenant.as_uuid())
        .bind(name)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("service account exists");
        let principal_id = row.0;
        conn.commit().await.expect("principal lookup commits");
        let key = WyrdApiKey::generate(tenant);
        let key_hash = wyrd_auth_issue::hash_secret(key.secret.expose_secret());
        let creator = insert_creator_user(fixture, tenant)
            .await
            .expect("creator user inserts");
        let mut conn = fixture
            .tenant_conn_for(tenant)
            .await
            .expect("tenant conn opens");
        let prefix = key.prefix.clone();
        wyrd_sql::queries::auth::insert_api_key(
            &mut conn,
            Uuid::now_v7(),
            principal_id,
            &prefix,
            &key_hash,
            Attribution::direct(PrincipalId::new(creator)),
            Some(std::time::Duration::from_hours(720)),
        )
        .await
        .expect("api key inserts");
        conn.commit().await.expect("api key seed commits");
        key.secret.expose_secret().to_owned()
    }

    /// Recorded `auth.token.exchange` decisions for `tenant`, in arrival
    /// order, read after `state`'s Scribe outbox settles into `scribe`.
    ///
    /// # Panics
    /// Panics when the outbox does not settle or a recorded detail names a
    /// principal id that is not a UUID.
    async fn audit_rows(
        state: &PlatformState,
        scribe: &RecordingScribe,
        tenant: DataTenantId,
    ) -> Vec<AuditRow> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        assert_eq!(
            state.bifrost.scribe_outbox().settle(deadline).await,
            0,
            "audit settles"
        );
        scribe
            .audit_decisions()
            .into_iter()
            .filter(|decision| {
                decision.tenant == tenant && decision.operation == "auth.token.exchange"
            })
            .map(|decision| {
                let detail = decision.detail.unwrap_or_default();
                let id = |field: &str| {
                    detail
                        .get(field)
                        .and_then(serde_json::Value::as_str)
                        .map_or(decision.sub_principal_id, |value| {
                            value.parse().expect("audit principal id is a uuid")
                        })
                };
                AuditRow {
                    subject_principal_id: id("subject_principal_id"),
                    actor_principal_id: id("actor_principal_id"),
                    error_tag: detail
                        .get("error_code")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                }
            })
            .collect()
    }

    /// Verify `token` as `tenant` and authorize it against the tenant's
    /// current authority, the principal a request with it would act as.
    ///
    /// # Panics
    /// Panics when the token does not verify or its account is not current.
    async fn authorize_issued_token(
        state: &PlatformState,
        tenant: DataTenantId,
        token: &str,
    ) -> wyrd_runtime::Principal {
        let verified = verify_issued_token(state, tenant, token).expect("issued token verifies");
        state
            .auth
            .authority
            .authorize(state.postgres.wyrd(), &verified)
            .await
            .expect("the issued token's account is current")
    }

    fn verify_issued_token(
        state: &PlatformState,
        tenant: DataTenantId,
        token: &str,
    ) -> Result<wyrd_auth_verify::VerifiedToken, wyrd_auth_verify::AuthError> {
        state
            .auth
            .token_verifier
            .as_ref()
            .expect("token verifier configured")
            .verify(&SecretString::from(token.to_owned()), &tenant)
    }

    fn builtin_role_name() -> &'static str {
        wyrd_runtime::builtin_roles::BUILTIN_ROLES
            .first()
            .expect("builtin roles available")
            .name
    }

    fn tenant_slug(fixture: &PgFixture) -> TenantSlug {
        TenantSlug::new(fixture.tenant_slug().to_owned()).expect("tenant slug is valid")
    }

    fn tenant_headers(slug: TenantSlug) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            format!("{}.example.com", slug.as_str())
                .parse()
                .expect("host header is valid"),
        );
        headers
    }

    fn localhost_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            "localhost:3000".parse().expect("host header is valid"),
        );
        headers
    }

    async fn jwks_uri(fixture: &PgFixture) -> url::Url {
        let _ = fixture;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ed_jwks_json(EXTERNAL_KID)))
            .mount(&server)
            .await;
        let url = format!("{}/jwks", server.uri())
            .parse()
            .expect("wiremock URI is valid");
        Box::leak(Box::new(server));
        url
    }

    async fn tenant_b(fixture: &PgFixture) -> DataTenantId {
        let tenant_b = DataTenantId::new_v7();
        fixture
            .seed_additional_tenant_with_uuid(tenant_b, "workload-tenant-b")
            .await
            .expect("tenant B inserts");
        tenant_b
    }

    /// A binding of `subject` to the Service account `principal`, with an
    /// optional pinned default root.
    ///
    /// # Panics
    /// Panics when the static external issuer URL does not parse.
    fn binding(
        tenant: DataTenantId,
        subject: &str,
        principal: Uuid,
        workload_uid: Option<CardUid>,
        audience: Option<&str>,
    ) -> WorkloadBinding {
        WorkloadBinding {
            tenant_id: tenant,
            issuer: IssuerUrl::new(EXTERNAL_ISSUER).expect("issuer URL is valid"),
            subject: subject.to_owned(),
            audience: audience.map(std::borrow::ToOwned::to_owned),
            principal_id: PrincipalId::new(principal),
            workload_uid,
        }
    }

    /// A root uid an assertion claims, which a binding never honors.
    fn foreign_claim() -> String {
        Uuid::now_v7().to_string()
    }

    fn trusted_issuer(tenant: DataTenantId, jwks_uri: url::Url, audience: &str) -> TrustedIssuer {
        TrustedIssuer {
            tenant_id: tenant,
            issuer: IssuerUrl::new(EXTERNAL_ISSUER).expect("issuer URL is valid"),
            jwks_uri,
            expected_audience: audience.to_owned(),
            client_id: audience.to_owned(),
            client_auth: ClientAuth::PrivateKeyJwt,
            claim_mapping: ClaimMapping {
                subject: ClaimPath::new("sub"),
                email: None,
                groups: None,
            },
            group_role_map: HashMap::new(),
            default_roles: Vec::new(),
            principal_kind: IssuerTokenPolicy::Workload,
            jwks_ttl: StdDuration::from_mins(5),
        }
    }

    fn external_claims(
        subject: &str,
        audience: &str,
        expires_in: ChronoDuration,
    ) -> serde_json::Value {
        let now = Utc::now();
        serde_json::json!({
            "sub": subject,
            "iss": EXTERNAL_ISSUER,
            "aud": audience,
            "exp": (now + expires_in).timestamp(),
            "iat": now.timestamp(),
        })
    }

    fn encode_external_token(claims: &serde_json::Value) -> String {
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some(EXTERNAL_KID.to_owned());
        let key = EncodingKey::from_ed_pem(PRIVATE_KEY_PEM.as_bytes())
            .expect("external private key parses");
        encode(&header, claims, &key).expect("external token signs")
    }

    fn role_names(roles: &[RoleRef]) -> BTreeSet<String> {
        roles.iter().map(|role| role.as_str().to_owned()).collect()
    }

    fn set_of(values: &[&str]) -> BTreeSet<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    /// Unresolved [`CardRef`] for `kind`/`name`@`version` with no uid.
    ///
    /// # Panics
    /// Panics when `name` is not a valid Card name or `version` does not parse.
    fn card_ref(kind: CardKind, name: &str, version: &str) -> CardRef {
        CardRef {
            kind,
            name: CardName::new(name).expect("static card name is valid"),
            version: VersionBlock::parse(version).expect("static version is valid"),
            uid: None,
        }
    }

    fn ed_jwks_json(kid: &str) -> serde_json::Value {
        serde_json::json!({
            "keys": [{
                "kty": "OKP",
                "crv": "Ed25519",
                "kid": kid,
                "x": ED_X,
            }]
        })
    }

    #[derive(Debug)]
    struct AuditRow {
        subject_principal_id: Uuid,
        actor_principal_id: Uuid,
        error_tag: String,
    }
}
