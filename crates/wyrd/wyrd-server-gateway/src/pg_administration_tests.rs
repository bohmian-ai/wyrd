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
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_gateway::{CredentialAssignment, GatewayTenantSnapshot, ManagedSecretBinding};
use wyrd_kms::{KmsError, WyrdKms};
use wyrd_runtime::Permission;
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
use wyrd_spec::security::SecretRef;
use wyrd_sql::queries::gateway::revoke_gateway_credential;
use wyrd_storage::{LocalSigner, StorageHandle};

use super::pg_gateway_support::{admin, audit_decisions, caller};
use super::{
    GatewayAdministration, GatewayCredentialSource, GatewayPriceCatalogs, GatewaySnapshots, routes,
    service,
};
use crate::config::{GatewayConfig, GatewayCredentialBinding, VaultBackendConfig};
use crate::state::GatewayState;
use wyrd_server_auth::Caller;

mod credentials;
mod policies;
mod reads;

/// Operator environment variable behind the `openai-env` binding; tenant
/// views must never disclose it.
const BINDING_VARIABLE: &str = "WYRD_TEST_OPENAI_KEY";

/// Builds server state with one environment binding and one external secret
/// backend, over its own runtime pools as a separately started replica owns,
/// so each replica's listeners hold connections of its own pool only.
///
/// # Panics
/// Panics when the runtime pools cannot connect.
pub(super) async fn test_state(fixture: &PgFixture) -> GatewayState {
    let (wyrd, vala) = fixture
        .fresh_runtime_handles()
        .await
        .expect("the replica's runtime pools connect");
    let postgres = Arc::new(wyrd_server_foundation::ServerPostgres::from_parts(
        wyrd, vala,
    ));
    let root = tempfile::tempdir()
        .expect("gateway storage tempdir")
        .keep()
        .join("gateway-storage");
    std::fs::create_dir_all(&root).expect("storage root creates");
    let signer = LocalSigner::new(root).expect("local signer creates");
    crate::state::test_support::test_app_state(
        postgres,
        Arc::new(StorageHandle::new(signer)),
        crate::state::test_support::test_catalog(),
    )
    .with_owners_for_test(|owners| {
        owners.gateway = Arc::new(
            crate::Gateway::from_config(
                gateway_config(fixture.data_tenant_id()),
                wyrd_server_foundation::DeploymentProfile::Development,
                owners.auth.kms.clone(),
            )
            .expect("the gateway builds"),
        );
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
pub(super) async fn settle_audit(state: &GatewayState) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    assert_eq!(
        state.bifrost.scribe_outbox().settle(deadline).await,
        0,
        "audit settles"
    );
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

/// Gives `state` the deployment `[kms]` facade `kms` for both managed-secret
/// writes and a fresh Gateway owner (an empty snapshot cache) whose loads
/// prepare them, the way boot hands one facade to every owner.
///
/// # Panics
/// Panics when the Gateway owner cannot be built from the test config.
pub(super) fn with_kms(
    state: GatewayState,
    fixture: &PgFixture,
    kms: &Arc<WyrdKms>,
) -> GatewayState {
    state.with_owners_for_test(|owners| {
        owners.auth.auth_mut_for_test().kms = Some(Arc::clone(kms));
        owners.gateway = Arc::new(
            crate::Gateway::from_config(
                gateway_config(fixture.data_tenant_id()),
                wyrd_server_foundation::DeploymentProfile::Development,
                Some(Arc::clone(kms)),
            )
            .expect("the gateway builds"),
        );
    })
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
