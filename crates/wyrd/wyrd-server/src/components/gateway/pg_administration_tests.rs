//! Postgres-backed proofs for tenant gateway administration.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::FromRequest;
use axum::extract::{Path, State};
use axum::http::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use url::Url;
use uuid::Uuid;
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_gateway::{CredentialAssignment, GatewayTenantSnapshot, ManagedSecretBinding};
use wyrd_kms::{KmsError, WyrdKms};
use wyrd_runtime::{Permission, PermissionSet, Principal, PrincipalId, PrincipalKind};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::GatewayAccess;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{
    GatewayCaptureMode, GatewayCapturePolicyWrite, GatewayFallbackPolicy, GatewayGovernancePolicy,
    GatewayPayloadField, ProviderCredentialState, ProviderCredentialWrite, ProviderDeployment,
    ProviderDeploymentsApply,
};
use wyrd_spec::ids::{
    CredentialBindingName, ProviderCredentialName, ProviderDeploymentName, ProviderId,
    SecretBackendName,
};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::security::SecretRef;
use wyrd_sql::queries::gateway::revoke_gateway_credential;
use wyrd_storage::{LocalSigner, StorageHandle};

use super::capture::recording::RecordingScribe;
use super::{GatewayAdministration, GatewayCredentialSource};
use crate::components::auth::Caller;
use crate::config::{GatewayConfig, GatewayCredentialBinding, VaultBackendConfig};
use crate::state::AppState;

/// Operator environment variable behind the `openai-env` binding; tenant
/// views must never disclose it.
const BINDING_VARIABLE: &str = "WYRD_TEST_OPENAI_KEY";

/// Builds server state with one environment binding and one external secret
/// backend, over its own runtime pools as a separately started replica owns,
/// so each replica's listeners hold connections of its own pool only.
///
/// # Panics
/// Panics when the runtime pools cannot connect.
pub(super) async fn test_state(fixture: &PgFixture) -> AppState {
    let (wyrd, vala) = fixture
        .fresh_runtime_handles()
        .await
        .expect("the replica's runtime pools connect");
    let postgres = Arc::new(crate::postgres::ServerPostgres::from_parts(wyrd, vala));
    let root = tempfile::tempdir()
        .expect("gateway storage tempdir")
        .keep()
        .join("gateway-storage");
    std::fs::create_dir_all(&root).expect("storage root creates");
    let signer = LocalSigner::new(root).expect("local signer creates");
    crate::test_support::test_app_state(
        postgres,
        Arc::new(StorageHandle::new(signer)),
        crate::test_support::test_catalog().await,
    )
    .with_owners_for_test(|owners| {
        owners.gateway = crate::components::gateway::Gateway::from_config(
            gateway_config(fixture.data_tenant_id()),
            crate::config::DeploymentProfile::Development,
            owners.auth.kms.clone(),
        )
        .expect("the gateway builds");
    })
}

/// Assigns a credential source to `tenant` and `provider` without a host.
pub(super) fn assigned(tenant: DataTenantId, provider: &str) -> CredentialAssignment {
    CredentialAssignment {
        tenant,
        provider: ProviderId::new(provider).expect("provider"),
        host: None,
    }
}

/// Operator gateway configuration for `tenant`: `openai-env` and
/// `anthropic-env` bindings plus a `vault` backend whose `openai` and
/// `anthropic` prefixes are assigned to the matching provider.
///
/// # Panics
/// Panics when a static binding or backend name is invalid.
fn gateway_config(tenant: DataTenantId) -> GatewayConfig {
    let binding = |variable: &str, provider| GatewayCredentialBinding {
        secret: SecretRef::Env {
            name: variable.to_owned(),
        },
        assignment: assigned(tenant, provider),
    };
    GatewayConfig {
        endpoints: wyrd_gateway::BuiltinEndpoints::default(),
        price_catalog: crate::config::GatewayPriceCatalogConfig::offline_for_test(),
        credential_bindings: BTreeMap::from([
            (
                CredentialBindingName::new("openai-env").expect("binding name"),
                binding(BINDING_VARIABLE, "openai"),
            ),
            (
                CredentialBindingName::new("anthropic-env").expect("binding name"),
                binding("WYRD_TEST_ANTHROPIC_KEY", "anthropic"),
            ),
        ]),
        secret_backends: BTreeMap::from([(
            SecretBackendName::new("vault").expect("backend"),
            VaultBackendConfig {
                address: Url::parse("http://127.0.0.1:1").expect("address"),
                mount: "secret".to_owned(),
                token: SecretRef::Env {
                    name: "WYRD_TEST_VAULT_TOKEN".to_owned(),
                },
                namespace: None,
                ca_cert: None,
                paths: BTreeMap::from([
                    ("openai".to_owned(), assigned(tenant, "openai")),
                    ("anthropic".to_owned(), assigned(tenant, "anthropic")),
                ]),
            },
        )]),
    }
}

/// Waits until every decision `state` staged has committed or been counted
/// lost.
///
/// Decisions are staged before their effect, so a commit can still be opening
/// its connection when the test's last request returns. A test settles before
/// its fixture drops the database: a commit stranded mid-login holds up every
/// `DROP DATABASE` in the cluster until Postgres times the login out.
///
/// # Panics
///
/// Panics when the outbox does not settle within thirty seconds.
pub(super) async fn settle_audit(state: &AppState) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    assert_eq!(
        state.bifrost.scribe_outbox().settle(deadline).await,
        0,
        "audit settles"
    );
}

/// Builds a caller in `tenant` holding exactly `permissions`.
pub(super) fn caller(
    tenant: DataTenantId,
    permissions: impl IntoIterator<Item = Permission>,
) -> Caller {
    Caller {
        data_tenant_id: tenant,
        principal: Principal::new(
            PrincipalId::new(Uuid::nil()),
            PrincipalKind::User,
            tenant,
            PermissionSet::from_iter(permissions),
        ),
        request_id: RequestId::now_v7(),
        delegation_chain: Vec::new(),
        executed_by: None,
    }
}

/// Builds a caller holding every gateway administration permission.
pub(super) fn admin(tenant: DataTenantId) -> Caller {
    caller(
        tenant,
        [
            Permission::gateway_read(),
            Permission::gateway_write(),
            Permission::gateway_delete(),
        ],
    )
}

/// Decodes a credential write from its wire JSON.
fn credential(name: &str, provider: &str, source: Value) -> ProviderCredentialWrite {
    serde_json::from_value(json!({"name": name, "provider": provider, "source": source}))
        .expect("credential write decodes")
}

/// Decodes a bearer-authenticated OpenAI deployment from its wire JSON.
fn deployment(name: &str, credential: &str) -> ProviderDeployment {
    serde_json::from_value(json!({
        "name": name,
        "adapter": "openai",
        "auth": {"bearer": {"credential": credential}},
        "capabilities": ["chat_completions"],
    }))
    .expect("deployment decodes")
}

/// Parses a credential name fixture.
fn credential_name(name: &str) -> ProviderCredentialName {
    ProviderCredentialName::new(name).expect("credential name")
}

/// Parses a deployment name fixture.
fn deployment_name(name: &str) -> ProviderDeploymentName {
    ProviderDeploymentName::new(name).expect("deployment name")
}

/// Asserts `error` is an invalid-configuration rejection for `field`.
fn assert_invalid(error: &WyrdError, field: &str) {
    match error {
        WyrdError::GatewayInvalidConfiguration { details, .. } => {
            assert_eq!(details["field"], field, "{error:?}");
        }
        other => panic!("expected invalid configuration for {field}, got {other:?}"),
    }
}

/// `(operation, outcome)` of every gateway decision `scribe` received for
/// `tenant`, in arrival order; settle the recorded state first.
pub(super) fn audit_decisions(
    scribe: &RecordingScribe,
    tenant: DataTenantId,
) -> Vec<(String, String)> {
    scribe
        .audit_decisions()
        .into_iter()
        .filter(|decision| decision.tenant == tenant && decision.operation.starts_with("gateway."))
        .map(|decision| (decision.operation, decision.outcome))
        .collect()
}

/// Proves create, idempotent rotation, terminal revoke, and redaction.
#[tokio::test]
async fn gateway_credential_lifecycle_rotates_revokes_and_redacts() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let state = test_state(&fixture).await;
    let tenant = fixture.data_tenant_id();
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    let name = credential_name("openai-env");
    let write = || {
        credential(
            "openai-env",
            "openai",
            json!({"environment": {"binding": "openai-env"}}),
        )
    };

    let created = gateway
        .put_credential(&admin, &name, write())
        .await
        .expect("create");
    assert_eq!(created.state, ProviderCredentialState::Active);
    assert!(created.rotated_at.is_none());
    let rotated = gateway
        .put_credential(&admin, &name, write())
        .await
        .expect("rotate");
    assert!(rotated.rotated_at.is_some());
    assert_eq!(rotated.created_at, created.created_at);
    assert_eq!(gateway.credentials(&admin).await.expect("list").len(), 1);

    let rendered = serde_json::to_string(&rotated).expect("view encodes");
    assert!(
        !rendered.contains(BINDING_VARIABLE),
        "view leaks operator reference: {rendered}"
    );

    let revoked = gateway
        .revoke_credential(&admin, &name)
        .await
        .expect("revoke");
    assert_eq!(revoked.state, ProviderCredentialState::Revoked);
    let again = gateway
        .revoke_credential(&admin, &name)
        .await
        .expect("revoke is idempotent");
    assert_eq!(again.revoked_at, revoked.revoked_at);
    assert_eq!(again.updated_at, revoked.updated_at);
    assert!(matches!(
        gateway.put_credential(&admin, &name, write()).await,
        Err(WyrdError::GatewayResourceConflict { .. })
    ));
    assert!(matches!(
        gateway
            .revoke_credential(&admin, &credential_name("missing"))
            .await,
        Err(WyrdError::GatewayResourceNotFound { .. })
    ));
    assert!(matches!(
        gateway
            .credential(&admin, &credential_name("missing"))
            .await,
        Err(WyrdError::GatewayResourceNotFound { .. })
    ));
    settle_audit(&state).await;
}

/// Proves source validation and the resolution inputs of both credential
/// sources.
#[tokio::test]
async fn gateway_credential_sources_resolve_from_operator_config() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let state = test_state(&fixture).await;
    let tenant = fixture.data_tenant_id();
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);

    let unknown_binding = gateway
        .put_credential(
            &admin,
            &credential_name("env"),
            credential(
                "env",
                "openai",
                json!({"environment": {"binding": "other"}}),
            ),
        )
        .await
        .expect_err("undeclared binding");
    assert_invalid(&unknown_binding, "source");
    let unknown_backend = gateway
        .put_credential(
            &admin,
            &credential_name("ext"),
            credential(
                "ext",
                "openai",
                json!({"external_secret": {"backend": "aws", "reference": "openai#api_key"}}),
            ),
        )
        .await
        .expect_err("undeclared backend");
    assert_invalid(&unknown_backend, "source");
    let mismatch = gateway
        .put_credential(
            &admin,
            &credential_name("other"),
            credential(
                "env",
                "openai",
                json!({"environment": {"binding": "openai-env"}}),
            ),
        )
        .await
        .expect_err("path/body mismatch");
    assert_invalid(&mismatch, "name");

    for write in [
        credential(
            "env",
            "openai",
            json!({"environment": {"binding": "openai-env"}}),
        ),
        credential(
            "ext",
            "anthropic",
            json!({"external_secret": {"backend": "vault", "reference": "anthropic/team#api_key"}}),
        ),
    ] {
        let name = write.name.clone();
        gateway
            .put_credential(&admin, &name, write)
            .await
            .expect("valid source stores");
    }

    let snapshot = gateway.snapshot(tenant).await.expect("snapshot");
    let sources: Vec<_> = snapshot
        .credentials
        .iter()
        .map(|c| (c.name.as_str(), &c.source))
        .collect();
    assert_eq!(sources.len(), 2);
    assert!(matches!(
        sources[0],
        ("env", GatewayCredentialSource::Environment { secret: Some(SecretRef::Env { name }), .. })
            if name == BINDING_VARIABLE
    ));
    assert!(matches!(
        sources[1],
        ("ext", GatewayCredentialSource::ExternalSecret { backend, reference })
            if backend.as_str() == "vault" && reference.as_str() == "anthropic/team#api_key"
    ));
    settle_audit(&state).await;
}

/// Gives `state` the deployment `[kms]` facade `kms` for both managed-secret
/// writes and a fresh Gateway owner (an empty snapshot cache) whose loads
/// prepare them, the way boot hands one facade to every owner.
///
/// # Panics
/// Panics when the Gateway owner cannot be built from the test config.
pub(super) fn with_kms(state: AppState, fixture: &PgFixture, kms: &Arc<WyrdKms>) -> AppState {
    state.with_owners_for_test(|owners| {
        owners.auth.kms = Some(Arc::clone(kms));
        owners.gateway = crate::components::gateway::Gateway::from_config(
            gateway_config(fixture.data_tenant_id()),
            crate::config::DeploymentProfile::Development,
            Some(Arc::clone(kms)),
        )
        .expect("the gateway builds");
    })
}

/// The provider key `credential` holds in `snapshot`, or `None` when its
/// managed envelope was not prepared.
///
/// # Panics
/// Panics when `credential` is not admitted or is not a managed secret.
fn prepared(snapshot: &GatewayTenantSnapshot, credential: &str) -> Option<String> {
    let credential = snapshot
        .credential(&credential_name(credential))
        .expect("admitted");
    let GatewayCredentialSource::ManagedSecret { secret } = &credential.source else {
        panic!("managed source");
    };
    secret
        .result()
        .and_then(Result::ok)
        .map(|secret| secret.expose_secret().to_owned())
}

/// Loads `tenant`'s snapshot fresh from storage and opens its managed
/// secrets with `kms`, as the background reload does.
///
/// # Panics
/// Panics when the load fails.
async fn opened(
    fixture: &PgFixture,
    tenant: DataTenantId,
    kms: &Arc<WyrdKms>,
) -> GatewayTenantSnapshot {
    let catalogs = Arc::new(super::GatewayPriceCatalogs::new(
        crate::config::GatewayPriceCatalogConfig::offline_for_test(),
    ));
    let (snapshot, preparations) = super::service::load_snapshot(
        fixture.wyrd_postgres(),
        &gateway_config(tenant),
        tenant,
        &catalogs,
    )
    .await
    .expect("a fresh load reads the stored envelope");
    let snapshots = super::GatewaySnapshots::new(Some(Arc::clone(kms)), catalogs);
    for preparation in &preparations {
        snapshots.open(preparation).await;
    }
    snapshot
}

/// Reads the persisted credential row of `name` as `(json, ciphertext)`,
/// where `json` is the whole row rendered as text so a test can assert no
/// column holds submitted plaintext.
///
/// # Panics
///
/// Panics when the tenant connection, the row query, or its commit fails.
async fn stored_credential(
    fixture: &PgFixture,
    tenant: DataTenantId,
    name: &str,
) -> (String, Option<Vec<u8>>) {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let row = sqlx::query_as::<_, (String, Option<Vec<u8>>)>(
        "SELECT row_to_json(c)::text, c.secret_ciphertext \
         FROM wyrd.gateway_provider_credentials c WHERE c.name = $1",
    )
    .bind(name)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("credential row");
    conn.commit().await.expect("row read commits");
    row
}

/// Proves a managed submission persists only a sealed envelope, that the
/// envelope is bound to its own credential row, and that a rejected
/// replacement leaves the previously sealed value resolvable.
///
/// # Panics
///
/// Panics when the fixture or any administration call fails, when the view or
/// the durable row discloses the submitted plaintext, when the envelope is not
/// the deployment `[kms]` envelope under its active key, when a copied
/// envelope opens or is prepared, or when the rejected replacement disturbs
/// the stored envelope.
#[tokio::test]
async fn gateway_managed_secrets_persist_sealed_and_bound_envelopes() {
    const SUBMITTED: &str = "sk-live-managed-submission";
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let kms = crate::test_support::seeded_kms(1, &[]);
    let state = with_kms(test_state(&fixture).await, &fixture, &kms);
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    let managed = |name: &str, secret: &str| {
        credential(
            name,
            "openai",
            json!({"managed_secret": {"secret": secret}}),
        )
    };

    for name in ["managed", "copied"] {
        gateway
            .put_credential(&admin, &credential_name(name), managed(name, SUBMITTED))
            .await
            .expect("managed submission stores");
    }

    let view = gateway
        .credential(&admin, &credential_name("managed"))
        .await
        .expect("read back");
    assert_eq!(
        serde_json::to_value(&view.source).expect("source"),
        json!("managed_secret"),
        "the view carries no member a caller could read the secret from"
    );
    assert!(
        !format!("{view:?}").contains(SUBMITTED),
        "the view never renders the submitted value"
    );

    let (row, ciphertext) = stored_credential(&fixture, tenant, "managed").await;
    assert!(
        !row.contains(SUBMITTED),
        "no column of the durable row holds the submitted plaintext"
    );
    let ciphertext = ciphertext.expect("sealed ciphertext");
    assert!(
        kms.is_current(&ciphertext).expect("a [kms] envelope"),
        "sealed as the deployment [kms] envelope under its active key"
    );

    // The envelope of `managed` copied onto another credential row stays shut.
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    sqlx::query(
        "UPDATE wyrd.gateway_provider_credentials SET secret_ciphertext = $1 \
         WHERE name = 'copied'",
    )
    .bind(ciphertext.as_slice())
    .execute(&mut **conn.transaction())
    .await
    .expect("envelope copied");
    conn.commit().await.expect("copy commits");

    let provider = ProviderId::new("openai").expect("provider");
    let copied = ManagedSecretBinding {
        tenant,
        name: &credential_name("copied"),
        provider: &provider,
    }
    .open(&kms, &ciphertext)
    .await;
    assert!(
        matches!(copied, Err(KmsError::Authentication)),
        "an envelope copied onto another credential name never opens: {copied:?}"
    );
    // A fresh load prepares only the envelope sealed for its own row.
    let reloaded = with_kms(test_state(&fixture).await, &fixture, &kms);
    let snapshot = GatewayAdministration::new(&reloaded)
        .snapshot(tenant)
        .await
        .expect("snapshot");
    assert_eq!(prepared(&snapshot, "managed").as_deref(), Some(SUBMITTED));
    assert_eq!(
        prepared(&snapshot, "copied"),
        None,
        "the copied envelope is never prepared"
    );

    // A rejected replacement leaves the previously sealed value in place.
    let rejected = gateway
        .put_credential(
            &admin,
            &credential_name("managed"),
            managed("managed", "  "),
        )
        .await
        .expect_err("blank secret");
    assert_invalid(&rejected, "source.secret");
    let (_, replaced) = stored_credential(&fixture, tenant, "managed").await;
    assert_eq!(replaced, Some(ciphertext));
    let snapshot =
        GatewayAdministration::new(&with_kms(test_state(&fixture).await, &fixture, &kms))
            .snapshot(tenant)
            .await
            .expect("snapshot");
    assert_eq!(prepared(&snapshot, "managed").as_deref(), Some(SUBMITTED));
    settle_audit(&state).await;
}

/// Renewing a managed secret's encryption reseals the same provider key under
/// a fresh DEK on the same credential, and the next snapshot prepares the
/// unchanged key. A renewal racing a revoke or a replacement loses with the
/// resource conflict and leaves the winner's row; a revoked credential, a
/// credential with no managed secret, and a key outage refuse without a write.
///
/// # Panics
///
/// Panics when an administration call, stored envelope, or prepared key
/// differs.
#[tokio::test]
async fn gateway_managed_secret_renewal_keeps_the_key_and_loses_races() {
    const SUBMITTED: &str = "sk-live-renewed-submission";
    const REPLACED: &str = "sk-live-replacement-wins";
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let transit =
        wyrd_testing::kms::TransitFixture::start_delayed(std::time::Duration::from_millis(300))
            .await;
    let kms = Arc::new(WyrdKms::new(&transit.config("gw", &[]), false).expect("transit facade"));
    let state = with_kms(test_state(&fixture).await, &fixture, &kms);
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    let managed = |name: &str, secret: &str| {
        credential(
            name,
            "openai",
            json!({"managed_secret": {"secret": secret}}),
        )
    };
    let name = credential_name("managed");
    gateway
        .put_credential(&admin, &name, managed("managed", SUBMITTED))
        .await
        .expect("managed submission stores");
    let (_, before) = stored_credential(&fixture, tenant, "managed").await;

    let renewed = gateway
        .renew_credential_encryption(&admin, &name)
        .await
        .expect("renewal");
    assert_eq!(
        (renewed.name.as_str(), renewed.state),
        ("managed", ProviderCredentialState::Active)
    );
    assert!(
        renewed.rotated_at.is_none(),
        "renewal is not a credential rotation"
    );
    let (row, after) = stored_credential(&fixture, tenant, "managed").await;
    assert!(!row.contains(SUBMITTED), "the row never holds plaintext");
    assert_ne!(after, before, "the envelope is resealed under a fresh DEK");
    let snapshot = opened(&fixture, tenant, &kms).await;
    assert_eq!(prepared(&snapshot, "managed").as_deref(), Some(SUBMITTED));

    // The replacement seals through an undelayed key service, so it commits
    // while the renewal's reseal is still in flight; through the delayed one
    // both writes would wait the same 300 ms and either could commit first.
    let prompt = wyrd_testing::kms::TransitFixture::start().await;
    let prompt_kms =
        Arc::new(WyrdKms::new(&prompt.config("gw", &[]), false).expect("transit facade"));
    let prompt_state = with_kms(test_state(&fixture).await, &fixture, &prompt_kms);
    let replacer = GatewayAdministration::new(&prompt_state);
    let encrypts = transit.requests("encrypt").await;
    let renewal = gateway.renew_credential_encryption(&admin, &name);
    let replacement = async {
        while transit.requests("encrypt").await <= encrypts {
            tokio::task::yield_now().await;
        }
        replacer
            .put_credential(&admin, &name, managed("managed", REPLACED))
            .await
    };
    let (lost, won) = tokio::join!(renewal, replacement);
    won.expect("the replacement commits first");
    assert!(
        matches!(lost, Err(WyrdError::GatewayResourceConflict { .. })),
        "the renewal loses to the replacement: {lost:?}"
    );
    let snapshot = opened(&fixture, tenant, &kms).await;
    assert_eq!(prepared(&snapshot, "managed").as_deref(), Some(REPLACED));

    let encrypts = transit.requests("encrypt").await;
    let renewal = gateway.renew_credential_encryption(&admin, &name);
    let revoke = async {
        while transit.requests("encrypt").await <= encrypts {
            tokio::task::yield_now().await;
        }
        gateway.revoke_credential(&admin, &name).await
    };
    let (lost, revoked) = tokio::join!(renewal, revoke);
    assert_eq!(
        revoked.expect("revoke").state,
        ProviderCredentialState::Revoked
    );
    assert!(
        matches!(lost, Err(WyrdError::GatewayResourceConflict { .. })),
        "the renewal loses to the revoke: {lost:?}"
    );
    let (_, revoked_envelope) = stored_credential(&fixture, tenant, "managed").await;
    assert!(matches!(
        gateway.renew_credential_encryption(&admin, &name).await,
        Err(WyrdError::GatewayResourceConflict { .. })
    ));
    assert_eq!(
        gateway.credential(&admin, &name).await.expect("read").state,
        ProviderCredentialState::Revoked,
        "renewal never re-enables a revoked credential"
    );
    assert_eq!(
        stored_credential(&fixture, tenant, "managed").await.1,
        revoked_envelope
    );

    let environment = credential_name("openai-env");
    gateway
        .put_credential(
            &admin,
            &environment,
            credential(
                "openai-env",
                "openai",
                json!({"environment": {"binding": "openai-env"}}),
            ),
        )
        .await
        .expect("environment credential stores");
    assert!(matches!(
        gateway
            .renew_credential_encryption(&admin, &environment)
            .await,
        Err(WyrdError::GatewayResourceConflict { .. })
    ));
    assert!(matches!(
        gateway
            .renew_credential_encryption(&admin, &credential_name("missing"))
            .await,
        Err(WyrdError::GatewayResourceNotFound { .. })
    ));

    let outage = credential_name("outage");
    gateway
        .put_credential(&admin, &outage, managed("outage", SUBMITTED))
        .await
        .expect("managed submission stores");
    let (_, sealed) = stored_credential(&fixture, tenant, "outage").await;
    transit.set_available(false);
    let refused = gateway.renew_credential_encryption(&admin, &outage).await;
    transit.set_available(true);
    assert!(
        matches!(refused, Err(WyrdError::ServiceUnavailable { .. })),
        "{refused:?}"
    );
    assert_eq!(
        stored_credential(&fixture, tenant, "outage").await.1,
        sealed
    );
    settle_audit(&state).await;
}

/// Returns the details of an invalid-configuration rejection.
///
/// # Panics
///
/// Panics when `error` is not `WyrdError::GatewayInvalidConfiguration`.
fn invalid_details(error: WyrdError) -> Value {
    match error {
        WyrdError::GatewayInvalidConfiguration { details, .. } => details,
        other => panic!("expected invalid configuration, got {other:?}"),
    }
}

/// Proves operator assignments confine credential sources to one tenant,
/// provider, Vault path prefix, and compatible endpoint host: another
/// tenant's binding or prefix is rejected exactly like an unknown one, and the
/// admission snapshot carries the assignment the resolver re-checks.
#[tokio::test]
async fn gateway_credential_sources_stay_within_operator_assignments() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let other = DataTenantId::new_v7();
    let mut config = gateway_config(tenant);
    config.credential_bindings.extend([
        (
            CredentialBindingName::new("other-env").expect("binding name"),
            GatewayCredentialBinding {
                secret: SecretRef::Env {
                    name: "WYRD_TEST_OTHER_KEY".to_owned(),
                },
                assignment: assigned(other, "openai"),
            },
        ),
        (
            CredentialBindingName::new("deepseek-env").expect("binding name"),
            GatewayCredentialBinding {
                secret: SecretRef::Env {
                    name: "WYRD_TEST_DEEPSEEK_KEY".to_owned(),
                },
                assignment: CredentialAssignment {
                    host: Some("api.deepseek.example".to_owned()),
                    ..assigned(tenant, "deepseek")
                },
            },
        ),
    ]);
    config
        .secret_backends
        .get_mut(&SecretBackendName::new("vault").expect("backend"))
        .expect("vault backend")
        .paths
        .insert("other".to_owned(), assigned(other, "openai"));
    let state = test_state(&fixture).await.with_owners_for_test(|owners| {
        owners.gateway = crate::components::gateway::Gateway::from_config(
            config,
            crate::config::DeploymentProfile::Development,
            owners.auth.kms.clone(),
        )
        .expect("the gateway builds");
    });
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    let put = |name: &str, provider: &str, source: Value| {
        let write = credential(name, provider, source);
        let gateway = GatewayAdministration::new(&state);
        let admin = admin.clone();
        async move {
            gateway
                .put_credential(&admin, &write.name.clone(), write)
                .await
        }
    };
    let env = |binding: &str| json!({"environment": {"binding": binding}});
    let vault =
        |reference: &str| json!({"external_secret": {"backend": "vault", "reference": reference}});

    let unknown = invalid_details(
        put("key", "openai", env("absent-env"))
            .await
            .expect_err("unknown"),
    );
    assert_eq!(unknown["field"], "source", "{unknown}");
    for (provider, source) in [
        ("openai", env("other-env")),
        ("anthropic", env("openai-env")),
        ("openai", vault("absent/team#api_key")),
        ("openai", vault("other/team#api_key")),
        ("anthropic", vault("openai/team#api_key")),
        ("openai", vault("openai-team/key#api_key")),
        (
            "openai",
            json!({"external_secret": {"backend": "absent", "reference": "openai#api_key"}}),
        ),
    ] {
        let rejected = put("key", provider, source.clone())
            .await
            .expect_err("unassigned source");
        assert_eq!(invalid_details(rejected), unknown, "{provider} {source}");
    }
    put("key", "openai", vault("openai/team#api_key"))
        .await
        .expect("assigned prefix stores");
    put("deepseek-key", "deepseek", env("deepseek-env"))
        .await
        .expect("assigned binding stores");

    let compatible = |host: &str| -> ProviderDeployment {
        serde_json::from_value(json!({
            "name": "deepseek-chat",
            "adapter": {"openai_compatible": {"base_url": format!("https://{host}/v1")}},
            "auth": {"bearer": {"credential": "deepseek-key"}},
            "capabilities": ["chat_completions"],
        }))
        .expect("deployment decodes")
    };
    let name = deployment_name("deepseek-chat");
    let wrong_host = gateway
        .put_deployment(&admin, &name, compatible("evil.example"))
        .await
        .expect_err("unassigned host");
    assert_invalid(&wrong_host, "auth.credential");
    gateway
        .put_deployment(&admin, &name, compatible("api.deepseek.example"))
        .await
        .expect("assigned host stores");

    let snapshot = gateway.snapshot(tenant).await.expect("snapshot");
    let deepseek = snapshot
        .credentials
        .iter()
        .find(|c| c.name.as_str() == "deepseek-key")
        .expect("deepseek credential");
    assert_eq!(
        deepseek.assignment.as_ref().and_then(|a| a.host.as_deref()),
        Some("api.deepseek.example")
    );
    settle_audit(&state).await;
}

/// Proves deployment credential checks, reference-guarded delete, idempotent
/// deletes, and admission-snapshot immutability.
#[tokio::test]
async fn gateway_deployments_guard_credential_references() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let state = test_state(&fixture).await;
    let tenant = fixture.data_tenant_id();
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    let key = credential_name("openai-key");
    gateway
        .put_credential(
            &admin,
            &key,
            credential(
                "openai-key",
                "openai",
                json!({"environment": {"binding": "openai-env"}}),
            ),
        )
        .await
        .expect("credential");
    gateway
        .put_credential(
            &admin,
            &credential_name("claude-key"),
            credential(
                "claude-key",
                "anthropic",
                json!({"environment": {"binding": "anthropic-env"}}),
            ),
        )
        .await
        .expect("other provider credential");

    let missing = gateway
        .put_deployment(
            &admin,
            &deployment_name("primary"),
            deployment("primary", "nope"),
        )
        .await
        .expect_err("missing credential");
    assert_invalid(&missing, "auth.credential");
    let wrong_provider = gateway
        .put_deployment(
            &admin,
            &deployment_name("primary"),
            deployment("primary", "claude-key"),
        )
        .await
        .expect_err("provider mismatch");
    assert_invalid(&wrong_provider, "auth.credential");

    let name = deployment_name("primary");
    let stored = gateway
        .put_deployment(&admin, &name, deployment("primary", "openai-key"))
        .await
        .expect("deployment");
    gateway
        .put_deployment(&admin, &name, deployment("primary", "openai-key"))
        .await
        .expect("replace");
    assert_eq!(
        gateway.deployments(&admin).await.expect("list"),
        vec![stored.clone()]
    );
    let admitted = gateway.snapshot(tenant).await.expect("snapshot");

    assert!(matches!(
        gateway.delete_credential(&admin, &key).await,
        Err(WyrdError::GatewayResourceConflict { .. })
    ));
    let status = super::routes::delete_deployment(
        State(state.clone()),
        admin.clone(),
        Path((serde::de::IgnoredAny, "primary".to_owned())),
    )
    .await
    .expect("delete");
    assert_eq!(status, StatusCode::NO_CONTENT);
    gateway
        .delete_deployment(&admin, &name)
        .await
        .expect("idempotent delete");
    assert_eq!(
        admitted.deployments,
        vec![stored],
        "admitted snapshot is immutable"
    );
    gateway
        .delete_credential(&admin, &key)
        .await
        .expect("unreferenced delete");
    gateway
        .delete_credential(&admin, &key)
        .await
        .expect("idempotent delete");

    gateway
        .put_credential(
            &admin,
            &key,
            credential(
                "openai-key",
                "openai",
                json!({"environment": {"binding": "openai-env"}}),
            ),
        )
        .await
        .expect("recreate");
    gateway
        .revoke_credential(&admin, &key)
        .await
        .expect("revoke");
    let revoked = gateway
        .put_deployment(&admin, &name, deployment("primary", "openai-key"))
        .await
        .expect_err("revoked credential");
    assert_invalid(&revoked, "auth.credential");
    assert!(matches!(
        gateway.deployment(&admin, &name).await,
        Err(WyrdError::GatewayResourceNotFound { .. })
    ));
    settle_audit(&state).await;
}

/// Proves RBAC per operation class, decision audit, and tenant isolation.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_administration_is_authorized_audited_and_tenant_isolated() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let (state, scribe) = RecordingScribe::attach(test_state(&fixture).await);
    let tenant = fixture.data_tenant_id();
    let other = fixture
        .seed_additional_tenant("gateway-other")
        .await
        .expect("tenant b");
    let gateway = GatewayAdministration::new(&state);
    let key = credential_name("openai-key");
    let write = || {
        credential(
            "openai-key",
            "openai",
            json!({"environment": {"binding": "openai-env"}}),
        )
    };

    let invoker = caller(
        tenant,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: "openai".parse().expect("deployment"),
        })],
    );
    assert!(
        gateway.credentials(&invoker).await.is_err(),
        "invoke-only cannot list"
    );
    assert!(gateway.deployments(&invoker).await.is_err());
    let reader = caller(tenant, [Permission::gateway_read()]);
    assert!(
        gateway
            .put_credential(&reader, &key, write())
            .await
            .is_err()
    );
    let writer = caller(
        tenant,
        [Permission::gateway_read(), Permission::gateway_write()],
    );
    gateway
        .put_credential(&writer, &key, write())
        .await
        .expect("writer puts");
    assert!(
        gateway.delete_credential(&writer, &key).await.is_err(),
        "delete needs gateway:delete"
    );

    let other_admin = admin(other);
    assert!(
        gateway
            .credentials(&other_admin)
            .await
            .expect("other list")
            .is_empty()
    );
    assert!(matches!(
        gateway.credential(&other_admin, &key).await,
        Err(WyrdError::GatewayResourceNotFound { .. })
    ));
    gateway
        .delete_credential(&other_admin, &key)
        .await
        .expect("no-op in other tenant");
    assert_eq!(
        gateway
            .credentials(&reader)
            .await
            .expect("still present")
            .len(),
        1
    );

    settle_audit(&state).await;
    // Distinct callers' decisions use different Scribe lanes, so only the
    // multiset of decisions is promised, not their cross-call commit order.
    let mut decisions = audit_decisions(&scribe, tenant);
    decisions.sort();
    let mut expected: Vec<(String, String)> = [
        ("gateway.provider_credential.list", "denied"),
        ("gateway.provider_deployment.list", "denied"),
        ("gateway.provider_credential.put", "denied"),
        ("gateway.provider_credential.put", "allowed"),
        ("gateway.provider_credential.delete", "denied"),
        ("gateway.provider_credential.list", "allowed"),
    ]
    .into_iter()
    .map(|(op, outcome)| (op.to_owned(), outcome.to_owned()))
    .collect();
    expected.sort();
    assert_eq!(decisions, expected);
    settle_audit(&state).await;
}

/// Proves fallback defaults, replacement, and idempotent delete.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_fallback_policy_replaces_and_resets() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let state = test_state(&fixture).await;
    let admin = admin(fixture.data_tenant_id());
    let gateway = GatewayAdministration::new(&state);
    assert_eq!(
        gateway.fallback(&admin).await.expect("default"),
        GatewayFallbackPolicy::default()
    );
    let policy: GatewayFallbackPolicy = serde_json::from_value(json!({"rules": [{
        "scope": "global",
        "candidates": [{"deployment": "openai", "model": "gpt-4o"}, {"deployment": "anthropic", "model": "claude"}],
    }]}))
    .expect("policy decodes");
    gateway
        .put_fallback(&admin, policy.clone())
        .await
        .expect("put");
    assert_eq!(gateway.fallback(&admin).await.expect("get"), policy);
    gateway.delete_fallback(&admin).await.expect("delete");
    gateway.delete_fallback(&admin).await.expect("idempotent");
    assert_eq!(
        gateway.fallback(&admin).await.expect("reset"),
        GatewayFallbackPolicy::default()
    );
    settle_audit(&state).await;
}

/// `(version, effective_at, entry)` of every stored pricing version, as
/// stored text, in version order.
///
/// # Panics
/// Panics when the tenant connection, read, or commit fails.
async fn price_contents(
    fixture: &PgFixture,
    tenant: DataTenantId,
) -> Vec<(String, String, String)> {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let rows = sqlx::query_as(
        "SELECT version, effective_at::text, entry::text \
           FROM wyrd.gateway_model_pricing ORDER BY version",
    )
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("pricing reads");
    conn.commit().await.expect("pricing read commits");
    rows
}

/// Proves governance validation, insert-only pricing versions (an identical
/// resend is accepted, a changed one refused, and no write rewrites a stored
/// version, including one stored before entries stopped carrying `active`),
/// and retention of omitted versions, inactive, across replace, retire and
/// delete.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_governance_retains_referenced_pricing() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let state = test_state(&fixture).await;
    let tenant = fixture.data_tenant_id();
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    let pricing = |version: &str, at: &str, price: &str| {
        json!({
            "model": {"deployment": "openai", "model": "gpt-4o"}, "version": version, "currency": "USD",
            "effective_at": at, "active": true,
            "rates": [{"dimension": "input_tokens", "unit": "1m_tokens", "price": price}],
        })
    };
    let policy = |pricing: Vec<Value>| -> GatewayGovernancePolicy {
        serde_json::from_value(json!({
            "limits": [{"subject": "tenant", "target": "all", "requests_per_minute": 60, "tokens_per_minute": null, "concurrent_calls": null}],
            "budgets": [{"subject": "tenant", "target": "all", "period": "calendar_month_utc", "amount": "100", "currency": "USD"}],
            "pricing": pricing,
            "unknown_cost": "reject",
        }))
        .expect("governance decodes")
    };

    assert_eq!(
        gateway.governance(&admin).await.expect("default"),
        GatewayGovernancePolicy::default()
    );
    let duplicate = gateway
        .put_governance(
            &admin,
            policy(vec![
                pricing("v1", "2026-01-01T00:00:00Z", "2.50"),
                pricing("v1", "2026-02-01T00:00:00Z", "2.50"),
            ]),
        )
        .await
        .expect_err("duplicate version");
    assert!(matches!(
        duplicate,
        WyrdError::GatewayInvalidConfiguration { .. }
    ));

    // A version stored before entries stopped carrying `active`.
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    sqlx::query(
        "INSERT INTO wyrd.gateway_model_pricing \
         (data_tenant_id, deployment, model, version, effective_at, active, entry) \
         VALUES ($1, 'openai', 'gpt-4o', 'v0', '2025-12-01T00:00:00Z', true, $2)",
    )
    .bind(tenant.as_uuid())
    .bind(pricing("v0", "2025-12-01T00:00:00Z", "2.00"))
    .execute(&mut **conn.transaction())
    .await
    .expect("legacy version seeds");
    conn.commit().await.expect("seed commits");
    let legacy = price_contents(&fixture, tenant).await;
    let superuser = fixture.superuser_pool().expect("superuser pool");
    let revision = || async {
        sqlx::query_scalar::<_, uuid::Uuid>(
            "SELECT revision FROM wyrd.tenant_policies WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(&superuser)
        .await
        .expect("policy revision reads")
    };
    let unsaved = revision().await;

    let stored = gateway
        .put_governance(
            &admin,
            policy(vec![
                pricing("v1", "2026-01-01T00:00:00Z", "2.50"),
                pricing("v2", "2026-03-01T00:00:00Z", "3.00"),
            ]),
        )
        .await
        .expect("put");
    assert_eq!(stored.pricing.len(), 3);
    let saved = revision().await;
    assert_ne!(
        saved, unsaved,
        "a governance save advances the tenant policy"
    );
    let written = price_contents(&fixture, tenant).await;
    assert_eq!(
        written[0], legacy[0],
        "retaining a version never rewrites it"
    );
    assert!(
        written[1..]
            .iter()
            .all(|(_, _, entry)| !entry.contains("\"active\"")),
        "eligibility lives only in its column: {written:?}"
    );
    gateway
        .put_governance(
            &admin,
            policy(vec![
                pricing("v1", "2026-01-01T00:00:00Z", "2.50"),
                pricing("v2", "2026-03-01T00:00:00Z", "3.00"),
            ]),
        )
        .await
        .expect("an identical resend is accepted");
    let resent = revision().await;
    let changed = gateway
        .put_governance(
            &admin,
            policy(vec![pricing("v1", "2026-01-01T00:00:00Z", "9.99")]),
        )
        .await
        .expect_err("pricing version is immutable");
    match &changed {
        WyrdError::GatewayResourceConflict { details, .. } => {
            assert_eq!(details["field"], "pricing[0]", "{changed:?}");
        }
        other => panic!("expected a pricing version conflict, got {other:?}"),
    }
    assert_eq!(price_contents(&fixture, tenant).await, written);
    assert_eq!(
        revision().await,
        resent,
        "a refused save changes no revision"
    );

    let replaced = gateway
        .put_governance(
            &admin,
            policy(vec![pricing("v3", "2026-04-01T00:00:00Z", "4.00")]),
        )
        .await
        .expect("replace");
    let versions: Vec<(&str, bool)> = replaced
        .pricing
        .iter()
        .map(|p| (p.version.as_str(), p.active))
        .collect();
    assert_eq!(
        versions,
        vec![("v0", false), ("v1", false), ("v2", false), ("v3", true)],
        "omitted versions are retained inactive"
    );
    let replaced = price_contents(&fixture, tenant).await;
    assert_eq!(replaced[..3], written[..], "replacement only appends");
    let retirement: wyrd_spec::gateway::GatewayPriceRetirement =
        serde_json::from_value(json!({"model": {"deployment": "openai", "model": "gpt-4o"}}))
            .expect("retirement decodes");
    let retired = gateway
        .retire_price(&admin, retirement)
        .await
        .expect("retire");
    assert_eq!(retired.retired, 1);
    let before_delete = revision().await;
    gateway.delete_governance(&admin).await.expect("delete");
    assert_ne!(
        revision().await,
        before_delete,
        "a governance delete advances the tenant policy"
    );
    gateway.delete_governance(&admin).await.expect("idempotent");
    assert_eq!(
        price_contents(&fixture, tenant).await,
        replaced,
        "retiring and deleting set only `active`"
    );
    let reset = gateway.governance(&admin).await.expect("reset");
    assert!(reset.limits.is_empty() && reset.budgets.is_empty());
    assert_eq!(
        reset.unknown_cost,
        GatewayGovernancePolicy::default().unknown_cost
    );
    let versions: Vec<(&str, bool)> = reset
        .pricing
        .iter()
        .map(|p| (p.version.as_str(), p.active))
        .collect();
    assert_eq!(
        versions,
        vec![("v0", false), ("v1", false), ("v2", false), ("v3", false)]
    );
    settle_audit(&state).await;
}

/// Proves capture validation and content-driven versioning.
#[tokio::test]
async fn gateway_capture_policy_versions_only_on_change() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let state = test_state(&fixture).await;
    let admin = admin(fixture.data_tenant_id());
    let gateway = GatewayAdministration::new(&state);
    let write = |mode, fields: &[GatewayPayloadField]| GatewayCapturePolicyWrite {
        mode,
        payload_fields: fields.iter().copied().collect(),
    };

    let initial = gateway.capture(&admin).await.expect("default");
    assert_eq!(
        (initial.mode, initial.version.get()),
        (GatewayCaptureMode::Disabled, 1)
    );
    let same = gateway
        .put_capture(&admin, write(GatewayCaptureMode::Disabled, &[]))
        .await
        .expect("unchanged");
    assert_eq!(same.version.get(), 1);
    assert!(
        gateway
            .put_capture(&admin, write(GatewayCaptureMode::Payload, &[]))
            .await
            .is_err()
    );
    assert!(
        gateway
            .put_capture(
                &admin,
                write(
                    GatewayCaptureMode::Metadata,
                    &[GatewayPayloadField::Request]
                )
            )
            .await
            .is_err()
    );
    let payload = gateway
        .put_capture(
            &admin,
            write(GatewayCaptureMode::Payload, &[GatewayPayloadField::Request]),
        )
        .await
        .expect("payload");
    assert_eq!(payload.version.get(), 2);
    let repeat = gateway
        .put_capture(
            &admin,
            write(GatewayCaptureMode::Payload, &[GatewayPayloadField::Request]),
        )
        .await
        .expect("repeat");
    assert_eq!(repeat.version.get(), 2);
    let Json(read) = super::routes::get_capture(State(state.clone()), admin.clone())
        .await
        .expect("handler read");
    assert_eq!(read, repeat);
    settle_audit(&state).await;
}

/// Proves every authorized outcome — success, validation, not-found, and
/// conflict — records exactly one allowed decision.
#[tokio::test]
async fn gateway_failed_operations_keep_one_allowed_decision() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let (state, scribe) = RecordingScribe::attach(test_state(&fixture).await);
    let tenant = fixture.data_tenant_id();
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    let key = credential_name("openai-key");

    gateway
        .put_credential(
            &admin,
            &key,
            credential(
                "openai-key",
                "openai",
                json!({"environment": {"binding": "openai-env"}}),
            ),
        )
        .await
        .expect("put");
    gateway
        .put_deployment(
            &admin,
            &deployment_name("primary"),
            deployment("primary", "openai-key"),
        )
        .await
        .expect("deployment");
    let undeclared = gateway
        .put_credential(
            &admin,
            &key,
            credential(
                "openai-key",
                "openai",
                json!({"environment": {"binding": "undeclared"}}),
            ),
        )
        .await
        .expect_err("validation");
    assert!(matches!(
        undeclared,
        WyrdError::GatewayInvalidConfiguration { .. }
    ));
    assert!(matches!(
        gateway
            .revoke_credential(&admin, &credential_name("absent"))
            .await,
        Err(WyrdError::GatewayResourceNotFound { .. })
    ));
    assert!(matches!(
        gateway.delete_credential(&admin, &key).await,
        Err(WyrdError::GatewayResourceConflict { .. })
    ));

    let expected: Vec<(String, String)> = [
        ("gateway.provider_credential.put", "allowed"),
        ("gateway.provider_deployment.put", "allowed"),
        ("gateway.provider_credential.put", "allowed"),
        ("gateway.provider_credential.revoke", "allowed"),
        ("gateway.provider_credential.delete", "allowed"),
    ]
    .into_iter()
    .map(|(op, outcome)| (op.to_owned(), outcome.to_owned()))
    .collect();
    settle_audit(&state).await;
    assert_eq!(audit_decisions(&scribe, tenant), expected);
}

/// Proves policy resets are writes: write-only principals reset both policies
/// and delete-only principals are refused.
#[tokio::test]
async fn gateway_policy_resets_require_write() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let state = test_state(&fixture).await;
    let tenant = fixture.data_tenant_id();
    let gateway = GatewayAdministration::new(&state);
    let writer = caller(tenant, [Permission::gateway_write()]);
    let deleter = caller(tenant, [Permission::gateway_delete()]);

    gateway
        .delete_fallback(&writer)
        .await
        .expect("writer resets fallback");
    gateway
        .delete_governance(&writer)
        .await
        .expect("writer resets governance");
    assert!(gateway.delete_fallback(&deleter).await.is_err());
    assert!(gateway.delete_governance(&deleter).await.is_err());
    settle_audit(&state).await;
}

/// Proves malformed, shape-invalid, and untyped gateway bodies become the
/// stable invalid-configuration problem instead of Axum's plain rejection.
#[tokio::test]
async fn gateway_body_rejections_render_wyrd_problems() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let state = test_state(&fixture).await;
    let admin = admin(fixture.data_tenant_id());
    for (content_type, body) in [
        ("application/json", "{not json"),
        ("application/json", r#"{"rules": "wrong"}"#),
        ("text/plain", r#"{"rules": []}"#),
    ] {
        let request = Request::put("/v1/tenants/test-tenant-1/admin/gateway/fallback-policy")
            .header("content-type", content_type)
            .body(Body::from(body))
            .expect("request builds");
        let extracted = Json::<GatewayFallbackPolicy>::from_request(request, &()).await;
        assert!(extracted.is_err(), "{body} must be rejected by extraction");
        let response = super::routes::put_fallback(State(state.clone()), admin.clone(), extracted)
            .await
            .expect_err("rejected body")
            .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.headers()["content-type"],
            "application/problem+json"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("problem body");
        let problem: Value = serde_json::from_slice(&bytes).expect("problem json");
        assert_eq!(problem["code"], "WYRD_GATEWAY_400_INVALID_CONFIGURATION");
        assert_eq!(problem["details"]["field"], "body");
    }
    settle_audit(&state).await;
}

/// Waits until `waiters` lock requests in `fixture`'s database are blocked on a
/// heavyweight lock, the barrier that fixes the order concurrent writers
/// acquire a held row.
///
/// # Panics
///
/// Panics when `pg_locks` cannot be read or the barrier is not reached
/// within ten seconds.
pub(super) async fn await_lock_waiters(fixture: &PgFixture, waiters: i64) {
    let superuser = fixture.superuser_pool().expect("superuser pool");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
                 WHERE NOT l.granted AND a.datname = current_database()",
            )
            .fetch_one(&superuser)
            .await
            .expect("lock waiters counted");
            if blocked >= waiters {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("writers reach the lock barrier");
}

/// Proves last-committed-write-wins for one credential and one deployment and
/// that concurrent fallback and governance updates both survive the shared
/// policy row. A held row lock queues the writers in a known order.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_concurrent_replacements_are_last_committed_and_family_independent() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let state = test_state(&fixture).await;
    let tenant = fixture.data_tenant_id();
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    let key = credential_name("shared");
    let env = || {
        credential(
            "shared",
            "openai",
            json!({"environment": {"binding": "openai-env"}}),
        )
    };
    let external = || {
        credential(
            "shared",
            "openai",
            json!({"external_secret": {"backend": "vault", "reference": "openai#api_key"}}),
        )
    };
    gateway
        .put_credential(&admin, &key, env())
        .await
        .expect("seed");
    gateway
        .put_deployment(
            &admin,
            &deployment_name("primary"),
            deployment("primary", "shared"),
        )
        .await
        .expect("seed deployment");
    gateway
        .delete_fallback(&admin)
        .await
        .expect("seed policy row");

    // Credential: the env write queues first, the external write second.
    let mut holder = fixture.tenant_conn_for(tenant).await.expect("holder");
    sqlx::query("SELECT 1 FROM wyrd.gateway_provider_credentials WHERE name = 'shared' FOR UPDATE")
        .execute(&mut **holder.transaction())
        .await
        .expect("credential row held");
    let first = tokio::spawn({
        let (state, admin, key, write) = (state.clone(), admin.clone(), key.clone(), env());
        async move {
            GatewayAdministration::new(&state)
                .put_credential(&admin, &key, write)
                .await
        }
    });
    await_lock_waiters(&fixture, 1).await;
    let second = tokio::spawn({
        let (state, admin, key, write) = (state.clone(), admin.clone(), key.clone(), external());
        async move {
            GatewayAdministration::new(&state)
                .put_credential(&admin, &key, write)
                .await
        }
    });
    await_lock_waiters(&fixture, 2).await;
    holder.commit().await.expect("release credential");
    first.await.expect("first joins").expect("first commits");
    let last = second.await.expect("second joins").expect("second commits");
    assert_eq!(gateway.credential(&admin, &key).await.expect("read"), last);
    assert_eq!(
        serde_json::to_value(&last.source).expect("source")["external_secret"]["backend"],
        "vault"
    );

    // Deployment: the `gpt-4o` list queues first, the `gpt-4.1` list commits last.
    let listing = |model: &str| {
        let mut value = serde_json::to_value(deployment("primary", "shared")).expect("encode");
        value["models"] = json!([model]);
        serde_json::from_value::<ProviderDeployment>(value).expect("decode")
    };
    let mut holder = fixture.tenant_conn_for(tenant).await.expect("holder");
    sqlx::query(
        "SELECT 1 FROM wyrd.gateway_provider_deployments WHERE name = 'primary' FOR UPDATE",
    )
    .execute(&mut **holder.transaction())
    .await
    .expect("deployment row held");
    let name = deployment_name("primary");
    let first = tokio::spawn({
        let (state, admin, name, write) = (
            state.clone(),
            admin.clone(),
            name.clone(),
            listing("gpt-4o"),
        );
        async move {
            GatewayAdministration::new(&state)
                .put_deployment(&admin, &name, write)
                .await
        }
    });
    await_lock_waiters(&fixture, 1).await;
    let second = tokio::spawn({
        let (state, admin, name, write) = (
            state.clone(),
            admin.clone(),
            name.clone(),
            listing("gpt-4.1"),
        );
        async move {
            GatewayAdministration::new(&state)
                .put_deployment(&admin, &name, write)
                .await
        }
    });
    await_lock_waiters(&fixture, 2).await;
    holder.commit().await.expect("release deployment");
    first.await.expect("first joins").expect("first commits");
    second.await.expect("second joins").expect("second commits");
    assert_eq!(
        gateway.deployment(&admin, &name).await.expect("read"),
        listing("gpt-4.1")
    );

    // Policy families: fallback and governance wait on the same row; both land.
    let fallback: GatewayFallbackPolicy = serde_json::from_value(json!({"rules": [{
        "scope": "global",
        "candidates": [{"deployment": "openai", "model": "gpt-4o"}, {"deployment": "anthropic", "model": "claude"}],
    }]}))
    .expect("fallback decodes");
    let governance: GatewayGovernancePolicy = serde_json::from_value(json!({
        "limits": [{"subject": "tenant", "target": "all", "requests_per_minute": 60, "tokens_per_minute": null, "concurrent_calls": null}],
        "budgets": [],
        "pricing": [],
        "unknown_cost": "reject",
    }))
    .expect("governance decodes");
    let mut holder = fixture.tenant_conn_for(tenant).await.expect("holder");
    sqlx::query("SELECT 1 FROM wyrd.gateway_policies FOR UPDATE")
        .execute(&mut **holder.transaction())
        .await
        .expect("policy row held");
    let first = tokio::spawn({
        let (state, admin, policy) = (state.clone(), admin.clone(), fallback.clone());
        async move {
            GatewayAdministration::new(&state)
                .put_fallback(&admin, policy)
                .await
        }
    });
    await_lock_waiters(&fixture, 1).await;
    let second = tokio::spawn({
        let (state, admin, policy) = (state.clone(), admin.clone(), governance.clone());
        async move {
            GatewayAdministration::new(&state)
                .put_governance(&admin, policy)
                .await
        }
    });
    await_lock_waiters(&fixture, 2).await;
    holder.commit().await.expect("release policies");
    first
        .await
        .expect("fallback joins")
        .expect("fallback commits");
    second
        .await
        .expect("governance joins")
        .expect("governance commits");
    assert_eq!(gateway.fallback(&admin).await.expect("fallback"), fallback);
    assert_eq!(
        gateway.governance(&admin).await.expect("governance"),
        governance
    );
    settle_audit(&state).await;
}

/// `(credential names, deployment names)` the tenant of `admin` holds.
///
/// # Panics
/// Panics when either listing fails.
async fn resource_names(
    gateway: &GatewayAdministration<'_>,
    admin: &Caller,
) -> (Vec<String>, Vec<String>) {
    let credentials = gateway.credentials(admin).await.expect("credentials list");
    let deployments = gateway.deployments(admin).await.expect("deployments list");
    (
        credentials
            .into_iter()
            .map(|view| view.name.to_string())
            .collect(),
        deployments
            .into_iter()
            .map(|deployment| deployment.name.to_string())
            .collect(),
    )
}

/// Decodes a composite apply document from its wire JSON.
///
/// # Panics
/// Panics when `value` is not a valid composite apply document.
fn apply_document(value: Value) -> ProviderDeploymentsApply {
    serde_json::from_value(value).expect("apply document decodes")
}

/// Proves the composite apply commits every named credential and deployment
/// or none: a later invalid deployment, a missing `[kms]`, a denied
/// caller, another tenant's reference, and a concurrently revoked credential
/// each leave the earlier resources exactly as they were, a later SQL
/// foreign-key refusal rolls back an earlier rotation of an existing managed
/// secret, which still opens to its original value, while a valid
/// document commits managed and operator-sourced credentials together with
/// deployments referencing them and answers only with redacted views.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_apply_is_atomic_and_tenant_scoped() {
    /// Managed-secret value submitted inline, which no answer may repeat.
    const SUBMITTED: &str = "sk-live-apply-submission";
    /// Replacement managed secret of a document the database aborts, which
    /// must never replace the committed value.
    const ROTATED: &str = "sk-live-apply-rotation";
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let other = fixture
        .seed_additional_tenant("gateway-apply-other")
        .await
        .expect("tenant b");
    let keyless = test_state(&fixture).await;
    let (state, scribe) = RecordingScribe::attach(test_state(&fixture).await);
    let kms = crate::test_support::seeded_kms(2, &[]);
    let state = with_kms(state, &fixture, &kms);
    let admin_of = admin;
    let admin = admin_of(tenant);
    let gateway = GatewayAdministration::new(&state);
    let managed = json!({
        "name": "managed-key", "provider": "openai",
        "source": {"managed_secret": {"secret": SUBMITTED}},
    });
    let bearer = |name: &str, credential: &str| {
        serde_json::to_value(deployment(name, credential)).expect("encode")
    };

    gateway
        .put_credential(
            &admin,
            &credential_name("shared"),
            credential(
                "shared",
                "openai",
                json!({"environment": {"binding": "openai-env"}}),
            ),
        )
        .await
        .expect("seed shared credential");
    gateway
        .put_deployment(
            &admin,
            &deployment_name("untouched"),
            deployment("untouched", "shared"),
        )
        .await
        .expect("seed unrelated deployment");
    let revoked = credential(
        "revoked",
        "openai",
        json!({"environment": {"binding": "openai-env"}}),
    );
    gateway
        .put_credential(&admin, &credential_name("revoked"), revoked)
        .await
        .expect("seed revoked credential");
    gateway
        .revoke_credential(&admin, &credential_name("revoked"))
        .await
        .expect("revoke");
    let baseline = resource_names(&gateway, &admin).await;

    // A later deployment naming a revoked credential rolls back the earlier
    // credential and deployment writes of the same document.
    let rejected = gateway
        .apply_deployments(
            &admin,
            apply_document(json!({
                "credentials": [managed],
                "deployments": [bearer("primary", "managed-key"), bearer("broken", "revoked")],
            })),
        )
        .await
        .expect_err("revoked reference");
    assert_invalid(&rejected, "auth.credential");
    assert_eq!(
        resource_names(&gateway, &admin).await,
        baseline,
        "nothing from the refused document committed"
    );

    // A keyless deployment refuses the managed secret and stores nothing.
    let refused = GatewayAdministration::new(&keyless)
        .apply_deployments(
            &admin,
            apply_document(json!({
                "credentials": [managed], "deployments": [bearer("primary", "managed-key")],
            })),
        )
        .await
        .expect_err("no [kms]");
    assert!(
        matches!(refused, WyrdError::ServiceUnavailable { .. }),
        "{refused:?}"
    );
    assert!(!format!("{refused:?}").contains(SUBMITTED));
    assert_eq!(resource_names(&gateway, &admin).await, baseline);

    // A caller without gateway:write is refused before any work.
    let reader = caller(tenant, [Permission::gateway_read()]);
    assert!(matches!(
        gateway
            .apply_deployments(
                &reader,
                apply_document(json!({
                    "deployments": [bearer("primary", "shared")],
                }))
            )
            .await,
        Err(WyrdError::PermissionDeniedRbac { .. })
    ));

    // Another tenant cannot reference this tenant's credential.
    let foreign = gateway
        .apply_deployments(
            &admin_of(other),
            apply_document(json!({
                "deployments": [bearer("primary", "shared")],
            })),
        )
        .await
        .expect_err("foreign reference");
    assert_invalid(&foreign, "auth.credential");
    assert_eq!(resource_names(&gateway, &admin).await, baseline);

    // A valid document commits all of its resources together.
    let applied = gateway
        .apply_deployments(
            &admin,
            apply_document(json!({
                "credentials": [managed],
                "deployments": [bearer("primary", "managed-key"), bearer("secondary", "shared")],
            })),
        )
        .await
        .expect("apply commits");
    let rendered = serde_json::to_string(&applied).expect("response encodes");
    assert!(!rendered.contains(SUBMITTED) && !format!("{applied:?}").contains(SUBMITTED));
    assert_eq!(applied.credentials[0].name.as_str(), "managed-key");
    assert_eq!(
        applied
            .deployments
            .iter()
            .map(|deployment| deployment.name.as_str())
            .collect::<Vec<_>>(),
        ["primary", "secondary"]
    );
    let (row, ciphertext) = stored_credential(&fixture, tenant, "managed-key").await;
    assert!(
        !row.contains(SUBMITTED) && ciphertext.is_some(),
        "only the sealed envelope is stored"
    );
    assert_eq!(
        resource_names(&gateway, &admin).await,
        (
            vec![
                "managed-key".to_owned(),
                "revoked".to_owned(),
                "shared".to_owned()
            ],
            vec![
                "primary".to_owned(),
                "secondary".to_owned(),
                "untouched".to_owned()
            ],
        )
    );

    // A database-aborted document rolls back its earlier rotation: the
    // existing managed secret is rotated first, then moving the referenced
    // `shared` credential to another provider trips the deployments' foreign
    // key, so the whole transaction, rotation included, is discarded.
    let committed_row = stored_credential(&fixture, tenant, "managed-key").await;
    let referenced = stored_credential(&fixture, tenant, "shared").await;
    let deployments = gateway.deployments(&admin).await.expect("deployments");
    let rotate = |name: &str, provider: &str| {
        json!({
            "name": name, "provider": provider,
            "source": {"managed_secret": {"secret": ROTATED}},
        })
    };
    let aborted = gateway
        .apply_deployments(
            &admin,
            apply_document(json!({
                "credentials": [rotate("managed-key", "openai"), rotate("shared", "anthropic")],
                "deployments": [bearer("primary", "managed-key"), bearer("secondary", "shared")],
            })),
        )
        .await
        .expect_err("the foreign key refuses the provider change");
    assert!(
        matches!(aborted, WyrdError::GatewayResourceConflict { .. }),
        "{aborted:?}"
    );
    assert!(!format!("{aborted:?}").contains(ROTATED));
    assert_eq!(
        stored_credential(&fixture, tenant, "managed-key").await,
        committed_row,
        "the earlier rotation's envelope and metadata rolled back"
    );
    assert_eq!(
        stored_credential(&fixture, tenant, "shared").await,
        referenced
    );
    assert_eq!(
        gateway.deployments(&admin).await.expect("deployments"),
        deployments
    );
    let snapshot =
        GatewayAdministration::new(&with_kms(test_state(&fixture).await, &fixture, &kms))
            .snapshot(tenant)
            .await
            .expect("snapshot");
    assert_eq!(
        prepared(&snapshot, "managed-key").as_deref(),
        Some(SUBMITTED),
        "the original envelope still opens"
    );

    // A revoke that commits while the apply waits on the credential row is
    // observed by the apply, which then refuses instead of committing a
    // deployment that names a revoked credential.
    let mut holder = fixture.tenant_conn_for(tenant).await.expect("holder");
    revoke_gateway_credential(&mut holder, "shared")
        .await
        .expect("revoke held");
    let waiting = tokio::spawn({
        let (state, admin) = (state.clone(), admin.clone());
        let document = apply_document(json!({"deployments": [bearer("tertiary", "shared")]}));
        async move {
            GatewayAdministration::new(&state)
                .apply_deployments(&admin, document)
                .await
        }
    });
    await_lock_waiters(&fixture, 1).await;
    holder.commit().await.expect("revoke commits");
    let raced = waiting
        .await
        .expect("apply joins")
        .expect_err("revoked during apply");
    assert_invalid(&raced, "auth.credential");
    assert!(matches!(
        gateway
            .deployment(&admin, &deployment_name("tertiary"))
            .await,
        Err(WyrdError::GatewayResourceNotFound { .. })
    ));

    settle_audit(&state).await;
    settle_audit(&keyless).await;
    // The reader's denial travels on its own call's lane, so compare outcomes
    // without assuming cross-call commit order.
    let mut applies = audit_decisions(&scribe, tenant)
        .into_iter()
        .filter(|(operation, _)| operation == "gateway.provider_deployments.apply")
        .map(|(_, outcome)| outcome)
        .collect::<Vec<_>>();
    applies.sort();
    assert_eq!(
        applies,
        ["allowed", "allowed", "allowed", "allowed", "denied"]
    );
}

/// Tenant pricing JSON for `deployment/model` at `version`, effective `at`.
fn price(model: &str, version: usize, at: chrono::DateTime<chrono::Utc>, active: bool) -> Value {
    json!({
        "model": {"deployment": "openai", "model": model}, "version": format!("v{version}"),
        "currency": "USD", "effective_at": at, "active": active,
        "rates": [{"dimension": "input_tokens", "unit": "1m_tokens", "price": "2.50"}],
    })
}

/// A governance policy with one tenant limit and `pricing`.
fn governance_with(pricing: Vec<Value>) -> GatewayGovernancePolicy {
    serde_json::from_value(json!({
        "limits": [{"subject": "tenant", "target": "all", "requests_per_minute": 60, "tokens_per_minute": null, "concurrent_calls": null}],
        "budgets": [],
        "pricing": pricing,
        "unknown_cost": "allow_unpriced",
    }))
    .expect("governance decodes")
}

/// Statements naming a Gateway table.
const GATEWAY_TABLES: &[&str] = &["wyrd.gateway_"];

/// Proves each administration view and section mutation costs a fixed number
/// of Gateway statements however much history and how many deployments the
/// tenant holds, and that a full replacement stays constant in its pricing.
#[tokio::test]
async fn gateway_views_and_section_writes_cost_fixed_statements() {
    use crate::test_support::StatementLog;
    use wyrd_spec::gateway::{
        GatewayGovernancePatch, GatewayPriceRetirement, GatewayPriceVersionWrite, GatewayViewQuery,
    };
    let fixture = PgFixture::start().await.expect("fixture starts");
    let state = test_state(&fixture).await;
    let tenant = fixture.data_tenant_id();
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    let start = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .expect("start")
        .to_utc();

    gateway
        .put_credential(
            &admin,
            &credential_name("shared"),
            credential(
                "shared",
                "openai",
                json!({"environment": {"binding": "openai-env"}}),
            ),
        )
        .await
        .expect("credential");
    for index in 0..201 {
        let name = format!("d{index:03}");
        gateway
            .put_deployment(&admin, &deployment_name(&name), deployment(&name, "shared"))
            .await
            .expect("deployment");
    }

    // Full replacement: the same statements for no, one, and 1000 versions.
    let mut full_costs = Vec::new();
    for count in [0_usize, 1, 1000] {
        let pricing = (0..count)
            .map(|v| {
                let at = start + chrono::Duration::hours(i64::try_from(v).expect("hours"));
                price("gpt-4o", v, at, v + 1 == count)
            })
            .chain((0..201).map(|m| price(&format!("m{m:03}"), 0, start, true)))
            .collect();
        let (stored, log) =
            StatementLog::capture(gateway.put_governance(&admin, governance_with(pricing))).await;
        stored.expect("full replacement");
        full_costs.push(log.committed().naming(GATEWAY_TABLES).len());
    }
    assert_eq!(
        full_costs,
        [5, 5, 5],
        "a full replacement costs the same for 0, 1 and 1000 versions"
    );

    let query = GatewayViewQuery::default();
    gateway
        .pricing_view(&admin, &query)
        .await
        .expect("warm the enforcement catalog");
    let (overview, log) = StatementLog::capture(gateway.overview_view(&admin, &query)).await;
    let overview = overview.expect("overview");
    assert_eq!(overview.deployments.len(), 200);
    assert_eq!(overview.next.as_deref(), Some("d199"));
    assert_eq!(log.naming(GATEWAY_TABLES).len(), 1, "overview: {:?}", log.0);

    let (deployments, log) = StatementLog::capture(gateway.deployments_view(&admin, &query)).await;
    let deployments = deployments.expect("deployments");
    assert_eq!(deployments.deployments.len(), 200);
    assert!(deployments.next.is_some());
    assert_eq!(
        log.naming(GATEWAY_TABLES).len(),
        2,
        "deployments: a page and the fallback policy: {:?}",
        log.0
    );
    let names: Vec<String> = deployments
        .deployments
        .iter()
        .map(|state| state.deployment.name.to_string())
        .collect();
    assert!(
        names.windows(2).all(|pair| pair[0] < pair[1]),
        "ordered by name"
    );
    let (rest, log) = StatementLog::capture(gateway.deployments_view(
        &admin,
        &GatewayViewQuery {
            after: deployments.next.clone(),
            ..GatewayViewQuery::default()
        },
    ))
    .await;
    let rest = rest.expect("second page");
    assert_eq!(
        log.naming(GATEWAY_TABLES).len(),
        2,
        "next page: {:?}",
        log.0
    );
    assert_eq!(
        rest.deployments
            .iter()
            .map(|state| state.deployment.name.to_string())
            .collect::<Vec<_>>(),
        ["d200"],
        "the cursor continues after the last name"
    );

    let (controls, log) = StatementLog::capture(gateway.controls_view(&admin, &query)).await;
    let controls = controls.expect("controls");
    assert_eq!(controls.limits.len(), 1);
    assert_eq!(controls.deployments.len(), 200);
    assert_eq!(
        log.naming(GATEWAY_TABLES).len(),
        3,
        "controls: policies, currency and a page of choices: {:?}",
        log.0
    );
    let (small, log) = StatementLog::capture(gateway.controls_view(
        &admin,
        &GatewayViewQuery {
            limit: Some(1),
            ..GatewayViewQuery::default()
        },
    ))
    .await;
    assert_eq!(small.expect("one choice").deployments.len(), 1);
    assert_eq!(
        log.naming(GATEWAY_TABLES).len(),
        3,
        "controls of one: {:?}",
        log.0
    );

    let history = GatewayViewQuery {
        model: Some("openai/gpt-4o".to_owned()),
        ..GatewayViewQuery::default()
    };
    let (pricing, log) = StatementLog::capture(gateway.pricing_view(&admin, &history)).await;
    let pricing = pricing.expect("pricing");
    assert_eq!(pricing.models.len(), 200, "one page of 202 priced models");
    assert!(pricing.next.is_some());
    let page = pricing.history.expect("gpt-4o history");
    assert!(page.next_before.is_some(), "1000 versions span pages");
    assert_eq!(
        log.naming(GATEWAY_TABLES).len(),
        5,
        "pricing with history: governance, currency, models, prices, history: {:?}",
        log.0
    );
    assert!(
        page.versions
            .iter()
            .all(|v| v.model.model.as_str() == "gpt-4o"),
        "history holds only the requested model"
    );
    assert!(
        page.versions
            .windows(2)
            .all(|pair| pair[0].effective_at > pair[1].effective_at),
        "history is newest first"
    );
    assert_eq!(
        page.summary.since,
        Some(start + chrono::Duration::hours(999)),
        "the active version is the one in force"
    );
    let (older, log) = StatementLog::capture(gateway.pricing_view(
        &admin,
        &GatewayViewQuery {
            before: page.next_before,
            ..history.clone()
        },
    ))
    .await;
    let older = older.expect("older history").history.expect("history");
    assert_eq!(log.naming(GATEWAY_TABLES).len(), 5, "older: {:?}", log.0);
    assert!(
        older.versions[0].effective_at < page.versions[page.versions.len() - 1].effective_at,
        "the next history page starts before the last version shown"
    );
    let (models, log) = StatementLog::capture(gateway.pricing_view(
        &admin,
        &GatewayViewQuery {
            after: pricing.next.clone(),
            ..GatewayViewQuery::default()
        },
    ))
    .await;
    let models = models.expect("next models");
    assert_eq!(
        log.naming(GATEWAY_TABLES).len(),
        4,
        "pricing without history: {:?}",
        log.0
    );
    assert_eq!(models.models.len(), 2, "202 models, 200 per page");
    assert!(models.next.is_none());
    // One shown model and the opened one beyond it are priced in the same one batch.
    let (one, log) = StatementLog::capture(gateway.pricing_view(
        &admin,
        &GatewayViewQuery {
            limit: Some(1),
            model: Some("openai/m200".to_owned()),
            ..GatewayViewQuery::default()
        },
    ))
    .await;
    let one = one.expect("one model");
    assert_eq!(one.models.len(), 1);
    assert_eq!(one.models[0].model.model.as_str(), "gpt-4o");
    let off_page = one.history.expect("the opened model off the page");
    assert_eq!(off_page.summary.model.model.as_str(), "m200");
    assert!(
        off_page.summary.overridden,
        "the off-page model's override is read"
    );
    assert_eq!(
        log.naming(GATEWAY_TABLES).len(),
        5,
        "pricing of one: {:?}",
        log.0
    );
    // A page past the last model prices nothing, so its empty batch is skipped.
    let (none, log) = StatementLog::capture(gateway.pricing_view(
        &admin,
        &GatewayViewQuery {
            after: Some("zzz/zzz".to_owned()),
            ..GatewayViewQuery::default()
        },
    ))
    .await;
    assert!(none.expect("empty page").models.is_empty());
    assert_eq!(
        log.naming(GATEWAY_TABLES).len(),
        3,
        "empty pricing page: {:?}",
        log.0
    );

    let (inventory, log) =
        StatementLog::capture(gateway.credential_inventory(&admin, &query)).await;
    let inventory = inventory.expect("inventory");
    assert_eq!(inventory.credentials[0].deployments.len(), 201);
    assert_eq!(
        log.naming(GATEWAY_TABLES).len(),
        1,
        "inventory: {:?}",
        log.0
    );

    let patch = GatewayGovernancePatch {
        limits: Some(Vec::new()),
        ..GatewayGovernancePatch::default()
    };
    let (patched, log) = StatementLog::capture(gateway.patch_governance(&admin, patch)).await;
    assert!(patched.expect("patch").limits.is_empty());
    let patch_log = log.committed();
    let patch_statements = patch_log.naming(GATEWAY_TABLES);
    assert_eq!(patch_statements.len(), 3, "patch: {patch_statements:?}");
    assert!(
        patch_statements.iter().all(|statement| {
            !statement.contains("INTO wyrd.gateway_model_pricing")
                && !statement.contains("UPDATE wyrd.gateway_model_pricing")
        }),
        "a section patch writes no pricing: {patch_statements:?}"
    );

    let write: GatewayPriceVersionWrite = serde_json::from_value(json!({
        "model": {"deployment": "openai", "model": "gpt-4o"}, "currency": "USD",
        "effective_at": start + chrono::Duration::days(400),
        "rates": [{"dimension": "input_tokens", "unit": "1m_tokens", "price": "3.00"}],
    }))
    .expect("price write decodes");
    let (added, log) = StatementLog::capture(gateway.add_price(&admin, write)).await;
    added.expect("add price");
    let add_statements = log.committed().naming(GATEWAY_TABLES).len();
    assert_eq!(add_statements, 4, "add price: {:?}", log.0);

    let retirement: GatewayPriceRetirement =
        serde_json::from_value(json!({"model": {"deployment": "openai", "model": "gpt-4o"}}))
            .expect("retirement decodes");
    let (retired, log) = StatementLog::capture(gateway.retire_price(&admin, retirement)).await;
    assert!(retired.expect("retire").retired >= 1);
    let retire_statements = log.committed().naming(GATEWAY_TABLES).len();
    assert_eq!(retire_statements, 4, "retire: {:?}", log.0);
    settle_audit(&state).await;
}

/// Proves the credential inventory pairs each key with the deployments naming
/// it in one statement, keeps unused keys, hides a neighbor tenant's keys,
/// and that views of a managed key need no KMS.
#[tokio::test]
async fn gateway_credential_inventory_is_one_statement_and_keyless() {
    use crate::test_support::StatementLog;
    use wyrd_spec::gateway::GatewayViewQuery;
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let other = fixture
        .seed_additional_tenant("gateway-inventory-other")
        .await
        .expect("tenant b");
    let keyless = test_state(&fixture).await;
    let kms = crate::test_support::seeded_kms(3, &[]);
    let state = with_kms(test_state(&fixture).await, &fixture, &kms);
    let gateway = GatewayAdministration::new(&state);
    let admin_of = admin;
    let admin = admin_of(tenant);
    let environment = json!({"environment": {"binding": "openai-env"}});
    for name in ["shared", "unused"] {
        gateway
            .put_credential(
                &admin,
                &credential_name(name),
                credential(name, "openai", environment.clone()),
            )
            .await
            .expect("credential");
    }
    let managed = |name: &str| {
        credential(
            name,
            "openai",
            json!({"managed_secret": {"secret": "sk-inventory"}}),
        )
    };
    for name in [
        "managed",
        "managed-2",
        "managed-3",
        "managed-4",
        "managed-5",
    ] {
        gateway
            .put_credential(&admin, &credential_name(name), managed(name))
            .await
            .expect("managed credential");
    }
    gateway
        .put_credential(
            &admin_of(other),
            &credential_name("neighbor-key"),
            managed("neighbor-key"),
        )
        .await
        .expect("neighbor credential");
    for (name, key) in [
        ("dep-a", "shared"),
        ("dep-b", "shared"),
        ("dep-c", "managed"),
    ] {
        gateway
            .put_deployment(&admin, &deployment_name(name), deployment(name, key))
            .await
            .expect("deployment");
    }

    // Views read no secret, so a replica without a KMS still serves them.
    let keyless_gateway = GatewayAdministration::new(&keyless);
    let query = GatewayViewQuery::default();
    let (inventory, log) =
        StatementLog::capture(keyless_gateway.credential_inventory(&admin, &query)).await;
    let inventory = inventory.expect("inventory without a KMS");
    assert_eq!(log.naming(GATEWAY_TABLES).len(), 1, "{:?}", log.0);
    let uses: Vec<(String, Vec<String>)> = inventory
        .credentials
        .iter()
        .map(|item| {
            (
                item.credential.name.to_string(),
                item.deployments.iter().map(ToString::to_string).collect(),
            )
        })
        .collect();
    assert_eq!(
        uses,
        vec![
            ("managed".to_owned(), vec!["dep-c".to_owned()]),
            ("managed-2".to_owned(), Vec::new()),
            ("managed-3".to_owned(), Vec::new()),
            ("managed-4".to_owned(), Vec::new()),
            ("managed-5".to_owned(), Vec::new()),
            (
                "shared".to_owned(),
                vec!["dep-a".to_owned(), "dep-b".to_owned()]
            ),
            ("unused".to_owned(), Vec::new()),
        ]
    );
    assert!(!format!("{inventory:?}").contains("sk-inventory"));
    let bounded = keyless_gateway
        .credential_inventory(
            &admin,
            &GatewayViewQuery {
                limit: Some(2),
                ..GatewayViewQuery::default()
            },
        )
        .await
        .expect("bounded inventory");
    assert_eq!(bounded.credentials.len(), 2);
    assert_eq!(bounded.next.as_deref(), Some("managed-2"));

    // A selected key beyond that page is read on its own, with its deployments, in one statement.
    let named = |name: &str| GatewayViewQuery {
        limit: Some(2),
        name: Some(credential_name(name)),
        ..GatewayViewQuery::default()
    };
    let (selected, log) =
        StatementLog::capture(keyless_gateway.credential_inventory(&admin, &named("shared"))).await;
    let selected = selected.expect("selected inventory");
    assert_eq!(log.naming(GATEWAY_TABLES).len(), 1, "selected: {:?}", log.0);
    assert_eq!(selected.credentials.len(), 1);
    assert_eq!(selected.credentials[0].credential.name.as_str(), "shared");
    assert_eq!(
        selected.credentials[0]
            .deployments
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["dep-a", "dep-b"]
    );
    assert!(selected.next.is_none());
    let foreign = keyless_gateway
        .credential_inventory(&admin, &named("neighbor-key"))
        .await
        .expect("foreign name");
    assert!(
        foreign.credentials.is_empty(),
        "a neighbor's key is never selectable"
    );

    // Each view's facts come from storage and this replica's memory alone.
    let deployments = keyless_gateway
        .deployments_view(&admin, &query)
        .await
        .expect("deployments without a KMS");
    let managed_deployment = &deployments.deployments[2];
    assert_eq!(managed_deployment.deployment.name.as_str(), "dep-c");
    assert_eq!(
        managed_deployment.credential_state,
        Some(ProviderCredentialState::Active)
    );
    assert!(!managed_deployment.cooling_down, "no failure seen here");
    // A revoked key stays named by its deployments, which show it revoked.
    gateway
        .revoke_credential(&admin, &credential_name("shared"))
        .await
        .expect("revoke");
    let revoked = keyless_gateway
        .deployments_view(&admin, &query)
        .await
        .expect("deployments after a revocation");
    assert_eq!(
        revoked
            .deployments
            .iter()
            .map(|state| (state.deployment.name.to_string(), state.credential_state))
            .collect::<Vec<_>>(),
        [
            ("dep-a".to_owned(), Some(ProviderCredentialState::Revoked)),
            ("dep-b".to_owned(), Some(ProviderCredentialState::Revoked)),
            ("dep-c".to_owned(), Some(ProviderCredentialState::Active)),
        ]
    );
    let controls = keyless_gateway
        .controls_view(&admin, &query)
        .await
        .expect("controls without a KMS");
    assert!(controls.quotas.is_empty(), "no limit or budget holds quota");
    keyless_gateway
        .pricing_view(&admin, &query)
        .await
        .expect("pricing without a KMS");
    let overview = keyless_gateway
        .overview_view(&admin, &query)
        .await
        .expect("overview without a KMS");
    assert_eq!(overview.recording.staged, 0, "nothing recorded yet");

    let neighbor = keyless_gateway
        .credential_inventory(&admin_of(other), &query)
        .await
        .expect("neighbor inventory");
    let neighbor: Vec<String> = neighbor
        .credentials
        .iter()
        .map(|item| item.credential.name.to_string())
        .collect();
    assert_eq!(neighbor, ["neighbor-key"], "no key crosses tenants");
    settle_audit(&state).await;
    settle_audit(&keyless).await;
}
