//! Postgres-backed proofs that stored-secret maintenance and replicas sharing
//! one deployment `[kms]` keep managed gateway credentials tenant-bound and
//! served.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_gateway::GatewayEngine;
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_gateway::pg_gateway_support::{
    Scripted, Step, admin, completed, drain_gateway, gateway_over, invoker, model_access, reloaded,
    request, served, serving, warm,
};
use wyrd_server_gateway::{
    GatewayAdministration, GatewayCallResponse, GatewayInvocation, GatewayState,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{ProviderCredentialName, ProviderDeploymentName};
use wyrd_storage::{LocalSigner, StorageHandle};

use crate::state::PlatformState;
use crate::state::test_support::{owners_over_gateway, seeded_kms, test_catalog};

/// Builds one serving replica whose administration, snapshot loads, and
/// maintenance share the deployment `[kms]` facade `kms`, over its own runtime
/// pools, the shape a restarted or additional process has when it boots with
/// the same `[kms]` configuration.
///
/// # Panics
///
/// Panics when the replica's application state cannot be built on `fixture`.
async fn managed_replica(
    fixture: &PgFixture,
    kms: Option<Arc<wyrd_kms::WyrdKms>>,
    dispatch: impl Into<GatewayEngine>,
) -> PlatformState {
    let (wyrd, vala) = fixture
        .fresh_runtime_handles()
        .await
        .expect("the replica's runtime pools connect");
    let root = tempfile::tempdir()
        .expect("gateway storage tempdir")
        .keep()
        .join("gateway-storage");
    std::fs::create_dir_all(&root).expect("storage root creates");
    let state = PlatformState::new(owners_over_gateway(
        Arc::new(ServerPostgres::from_parts(wyrd, vala)),
        Arc::new(StorageHandle::new(
            LocalSigner::new(root).expect("local signer creates"),
        )),
        test_catalog(),
        gateway_over(dispatch, kms.clone()),
        kms,
    ));
    serving(state.gateway_state().clone()).await;
    state
}

/// Exposed provider key of every attempt dispatched to `dispatch`, in order.
///
/// # Panics
///
/// Panics when an attempt reached dispatch without a resolved key.
fn keys(dispatch: &Scripted) -> Vec<String> {
    let credentials = dispatch.credentials().into_iter();
    credentials
        .map(|key| key.expect("a managed deployment resolves its key"))
        .collect()
}

/// Reads `tenant`'s stored `managed` envelope through that tenant's own
/// row-level-secured connection.
///
/// # Panics
///
/// Panics when the tenant connection, the row query, or its commit fails.
async fn managed_envelope(fixture: &PgFixture, tenant: DataTenantId) -> Vec<u8> {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let sealed = sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT secret_ciphertext FROM wyrd.gateway_provider_credentials WHERE name = 'managed'",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("managed envelope");
    conn.commit().await.expect("read commits");
    sealed
}

/// Overwrites `tenant`'s stored `managed` envelope with `sealed` through that
/// tenant's own connection, as a database-level copy attack would.
///
/// # Panics
///
/// Panics when the tenant connection, the update, or its commit fails, or
/// when no `managed` row exists.
async fn replace_managed_envelope(fixture: &PgFixture, tenant: DataTenantId, sealed: &[u8]) {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let updated = sqlx::query(
        "UPDATE wyrd.gateway_provider_credentials SET secret_ciphertext = $1 \
         WHERE name = 'managed'",
    )
    .bind(sealed)
    .execute(&mut **conn.transaction())
    .await
    .expect("envelope replaced");
    assert_eq!(updated.rows_affected(), 1, "the managed row exists");
    conn.commit().await.expect("replace commits");
}

/// Submits `secret` as `tenant`'s managed credential and points the only
/// deployment of `dep-a/a` at it with bearer authentication.
///
/// # Panics
///
/// Panics when a fixture identifier is invalid, when a fixture body does not
/// decode, or when the credential, deployment, or governance write fails.
async fn configure_managed(state: &GatewayState, tenant: DataTenantId, secret: &str) {
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(state);
    gateway
        .put_credential(
            &admin,
            &ProviderCredentialName::new("managed").expect("credential name"),
            serde_json::from_value(json!({
                "name": "managed",
                "provider": "acme",
                "source": {"managed_secret": {"secret": secret}},
            }))
            .expect("credential decodes"),
        )
        .await
        .expect("managed submission stores");
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("dep-a").expect("deployment name"),
            serde_json::from_value(json!({
                "name": "dep-a",
                "adapter": {"openai_compatible": {"base_url": "https://acme.example/v1"}},
                "auth": {"bearer": {"credential": "managed"}},
                "capabilities": ["chat_completions"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    gateway
        .put_governance(
            &admin,
            serde_json::from_value(json!({
                "limits": [], "budgets": [], "pricing": [],
                "unknown_cost": "allow_unpriced",
            }))
            .expect("governance decodes"),
        )
        .await
        .expect("governance stores");
}

/// Invokes `dep-a/a` in `tenant` as a narrowly scoped caller.
///
/// # Errors
/// Forwards every [`GatewayInvocation::invoke`] failure unchanged — the
/// permission denial, the redacted credential-unavailable class, and each
/// dispatch error — so a caller can assert on the exact refusal.
async fn invoke_managed(
    state: &GatewayState,
    tenant: DataTenantId,
) -> Result<GatewayCallResponse, WyrdError> {
    GatewayInvocation::new(state)
        .invoke(
            &invoker(tenant, 7, [model_access("dep-a/a")]),
            request("dep-a/a", None, Duration::from_secs(10)),
        )
        .await
}

/// Asserts that invoking `dep-a/a` in `tenant` on `state` is refused with the
/// stable, redacted upstream-unavailable error.
///
/// # Panics
///
/// Panics when the call succeeds or fails with any other error.
async fn assert_refused(state: &GatewayState, tenant: DataTenantId, reason: &str) {
    let refused = invoke_managed(state, tenant)
        .await
        .expect_err("key authority is unusable");
    assert!(
        matches!(refused, WyrdError::GatewayUpstreamUnavailable { .. }),
        "{reason}: {refused:?}"
    );
}

/// Managed credentials are sealed through the deployment `[kms]` and stay
/// tenant-bound: two tenants send their own key upstream, a restarted replica
/// with the same key keeps resolving, a routine maintenance pass moves every
/// envelope onto a rotated active key, and an envelope copied into another
/// tenant's row, a keyless deployment, a key retired before rewrap, or a
/// revoked credential all fail with the stable 503-class error before any
/// dispatch.
///
/// # Panics
///
/// Panics when a tenant's own key does not reach dispatch, when the rewrap
/// leaves an envelope on the old key, when a refusal dispatches, or when a
/// refusal is not the redacted upstream-unavailable error.
#[tokio::test]
async fn gateway_managed_credentials_resolve_per_tenant_across_restart_and_rotation() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let first = fixture.data_tenant_id();
    let second = fixture
        .seed_additional_tenant("gateway-managed-second")
        .await
        .expect("second tenant");
    let tenants = [first, second];
    let dispatch = Scripted::repeating(|| Step::Return(completed(10, 5)));

    let state = managed_replica(&fixture, Some(seeded_kms(1, &[])), dispatch.clone()).await;
    configure_managed(state.gateway_state(), first, "sk-first-tenant").await;
    configure_managed(state.gateway_state(), second, "sk-second-tenant").await;
    for tenant in tenants {
        invoke_managed(state.gateway_state(), tenant)
            .await
            .expect("invoke");
    }
    assert_eq!(
        keys(&dispatch),
        vec!["sk-first-tenant".to_owned(), "sk-second-tenant".to_owned()],
        "each tenant's own key, and only it, reaches dispatch"
    );

    // A restarted replica booting with the same `[kms]` key resolves
    // committed values.
    let restarted = managed_replica(&fixture, Some(seeded_kms(1, &[])), dispatch.clone()).await;
    warm(restarted.gateway_state(), [first, second]).await;
    invoke_managed(restarted.gateway_state(), first)
        .await
        .expect("restart");
    assert_eq!(dispatch.credentials().len(), 3);

    // Rotation follows the deployment procedure: the new active key with the
    // old one retained still resolves, while a replica holding only the new
    // key refuses until a routine maintenance pass has rewrapped every
    // envelope.
    let rotation = seeded_kms(2, &[1]);
    let rotated = managed_replica(&fixture, Some(Arc::clone(&rotation)), dispatch.clone()).await;
    warm(rotated.gateway_state(), [first, second]).await;
    invoke_managed(rotated.gateway_state(), first)
        .await
        .expect("retained key");
    let retired = managed_replica(&fixture, Some(seeded_kms(2, &[])), dispatch.clone()).await;
    warm(retired.gateway_state(), [first, second]).await;
    assert_refused(
        retired.gateway_state(),
        first,
        "the old key was retired before rewrap",
    )
    .await;
    assert_eq!(
        dispatch.credentials().len(),
        4,
        "the refusal did not dispatch"
    );

    let committed = managed_envelope(&fixture, first).await;
    let report = crate::platform::stored_secrets::StoredSecretMaintenance::new(
        fixture.operator_pool().clone(),
        Some(Arc::clone(&rotation)),
    )
    .run(
        wyrd_spec::security::stored_secret::StoredSecretMaintenanceMode::Routine,
        None,
        Duration::from_secs(30),
    )
    .await
    .expect("routine pass");
    assert_eq!((report.changed, report.remaining), (2, 0), "{report:?}");
    assert_ne!(
        managed_envelope(&fixture, first).await,
        committed,
        "the rewrap rewrapped the stored envelope"
    );
    // A replica booting with only the new key after the rewrap opens every
    // envelope. It is a fresh process, as in the rollout.
    let rewrapped = managed_replica(&fixture, Some(seeded_kms(2, &[])), dispatch.clone()).await;
    warm(rewrapped.gateway_state(), [first, second]).await;
    for tenant in tenants {
        invoke_managed(rewrapped.gateway_state(), tenant)
            .await
            .expect("a rewrapped envelope opens under the new key alone");
    }
    assert_eq!(
        keys(&dispatch)[3..],
        ["sk-first-tenant", "sk-first-tenant", "sk-second-tenant"]
    );

    // Every tenant shares the deployment `[kms]`, yet an envelope copied into
    // another tenant's row never opens there, and a keyless deployment opens
    // nothing.
    let dispatched = dispatch.credentials().len();
    let foreign = managed_envelope(&fixture, second).await;
    let snapshot = served(rewrapped.gateway_state(), first);
    replace_managed_envelope(&fixture, first, &foreign).await;
    reloaded(rewrapped.gateway_state(), first, |current| {
        !Arc::ptr_eq(current, &snapshot)
    })
    .await;
    assert_refused(
        rewrapped.gateway_state(),
        first,
        "another tenant's envelope opened",
    )
    .await;
    let unconfigured = managed_replica(&fixture, None, dispatch.clone()).await;
    warm(unconfigured.gateway_state(), [first, second]).await;
    assert_refused(
        unconfigured.gateway_state(),
        second,
        "a keyless deployment opened a secret",
    )
    .await;
    assert_eq!(
        dispatch.credentials().len(),
        dispatched,
        "no refusal reached the provider"
    );
    invoke_managed(rewrapped.gateway_state(), second)
        .await
        .expect("the copied-from tenant still resolves its own key");

    // Revocation is equally terminal for a managed credential once another
    // replica's background reload replaces the snapshot it serves.
    let served = served(rewrapped.gateway_state(), second);
    GatewayAdministration::new(state.gateway_state())
        .revoke_credential(
            &admin(second),
            &ProviderCredentialName::new("managed").expect("credential name"),
        )
        .await
        .expect("revoke");
    reloaded(rewrapped.gateway_state(), second, |current| {
        !Arc::ptr_eq(current, &served)
    })
    .await;
    assert_refused(
        rewrapped.gateway_state(),
        second,
        "a revoked credential resolved",
    )
    .await;
    assert_eq!(
        dispatch.credentials().len(),
        dispatched + 1,
        "no refusal reached the provider"
    );
    drain_gateway(state.gateway_state()).await;
    drain_gateway(restarted.gateway_state()).await;
    drain_gateway(rotated.gateway_state()).await;
    drain_gateway(retired.gateway_state()).await;
    drain_gateway(rewrapped.gateway_state()).await;
    drain_gateway(unconfigured.gateway_state()).await;
}

/// Runs one `mode` maintenance pass on `state`, as its platform route does,
/// and asserts that `state` serves `tenant`'s moved credential when the pass
/// returns and calls it without opening the secret again.
///
/// # Panics
///
/// Panics when the pass does not move exactly the one credential, returns
/// before `state` reloads `tenant`, or a later call unwraps the secret.
async fn assert_pass_serves(
    state: &PlatformState,
    tenant: DataTenantId,
    mode: wyrd_spec::security::stored_secret::StoredSecretMaintenanceMode,
    transit: &wyrd_dev_fixtures::kms::TransitFixture,
) {
    let before = served(state.gateway_state(), tenant);
    let report = crate::platform::stored_secrets::StoredSecretMaintenance::new(
        state.postgres.operator_pool().expect("operator pool"),
        state.auth.kms.clone(),
    )
    .run_serving(state, mode, None)
    .await
    .expect("pass runs");
    assert_eq!((report.changed, report.remaining), (1, 0), "{report:?}");
    assert!(
        !Arc::ptr_eq(&served(state.gateway_state(), tenant), &before),
        "the {mode:?} pass returned before its own server served the moved envelope"
    );
    let unwraps = transit.requests("decrypt").await;
    invoke_managed(state.gateway_state(), tenant)
        .await
        .expect("invoke");
    assert_eq!(
        transit.requests("decrypt").await,
        unwraps,
        "a call reuses the prepared secret"
    );
}

/// The server that runs an explicit maintenance pass serves what it
/// committed: once a routine pass, and later a recovery pass into a fresh
/// key, returns, that replica's Gateway already serves a snapshot loaded from
/// the moved envelope, with no restart, renewal, or wait on its background
/// reload (held back here by a slow key service), and the next call sends the
/// unchanged secret without opening it again.
///
/// # Panics
///
/// Panics when a pass returns before its own replica reloads, a call after it
/// unwraps the secret or sends another, or a pass moves the wrong count.
#[tokio::test]
async fn a_maintenance_pass_refreshes_the_gateway_that_ran_it() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let transit =
        wyrd_dev_fixtures::kms::TransitFixture::start_delayed(Duration::from_millis(300)).await;
    let kms = |active: &str, retained: &[&str]| {
        Arc::new(wyrd_kms::WyrdKms::new(&transit.config(active, retained), false).expect("facade"))
    };
    let dispatch = Scripted::repeating(|| Step::Return(completed(10, 5)));
    let writer = managed_replica(&fixture, Some(kms("k1", &[])), dispatch.clone()).await;
    configure_managed(writer.gateway_state(), tenant, "sk-maintained").await;

    let rotating = managed_replica(&fixture, Some(kms("k2", &["k1"])), dispatch.clone()).await;
    warm(rotating.gateway_state(), [tenant]).await;
    assert_pass_serves(
        &rotating,
        tenant,
        wyrd_spec::security::stored_secret::StoredSecretMaintenanceMode::Routine,
        &transit,
    )
    .await;

    let recovering = managed_replica(&fixture, Some(kms("k3", &["k2"])), dispatch.clone()).await;
    warm(recovering.gateway_state(), [tenant]).await;
    assert_pass_serves(
        &recovering,
        tenant,
        wyrd_spec::security::stored_secret::StoredSecretMaintenanceMode::Recovery,
        &transit,
    )
    .await;

    assert_eq!(keys(&dispatch), ["sk-maintained", "sk-maintained"]);
    drain_gateway(writer.gateway_state()).await;
    drain_gateway(rotating.gateway_state()).await;
    drain_gateway(recovering.gateway_state()).await;
}
