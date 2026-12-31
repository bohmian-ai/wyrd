//! Calls over real HTTP dispatch that reuse their admitted deployment: a
//! replaced snapshot never moves an admitted call, and a shared preparation
//! never shares or retains a credential.

use std::collections::BTreeMap;

use tokio::sync::Semaphore;
use url::Url;
use wyrd_server_foundation::DeploymentProfile;
use wyrd_spec::ids::{CredentialBindingName, SecretBackendName};
use wyrd_spec::security::SecretRef;

use super::super::pg_administration_tests::assigned;
use super::super::pg_gateway_support::served;
use super::*;
use crate::config::{
    GatewayConfig, GatewayCredentialBinding, GatewayPriceCatalogConfig, VaultBackendConfig,
};

/// Vault whose every read parks until the test releases it, so a call is held
/// after admission and before its destination is used.
#[derive(Clone)]
struct HeldVault {
    /// One permit per read that arrived.
    entered: Arc<Semaphore>,
    /// One permit per read the test lets answer.
    released: Arc<Semaphore>,
}

impl HeldVault {
    /// Serves the vault on a free loopback port and returns its address.
    ///
    /// # Panics
    /// Panics when the listener cannot bind.
    async fn start() -> (Self, Url) {
        let vault = Self {
            entered: Arc::new(Semaphore::new(0)),
            released: Arc::new(Semaphore::new(0)),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("vault binds");
        let address = format!("http://{}", listener.local_addr().expect("vault address"));
        let app = axum::Router::new()
            .fallback(Self::read)
            .with_state(vault.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (vault, Url::parse(&address).expect("vault url"))
    }

    /// Reports the read, waits for its release, and answers the provider key.
    async fn read(State(vault): State<Self>) -> axum::Json<Value> {
        vault.entered.add_permits(1);
        vault.released.acquire().await.expect("open").forget();
        axum::Json(json!({"data": {"data": {"key": "sk-acme"}}}))
    }
}

/// Assigns a credential source to `tenant`'s `acme` provider on loopback.
fn loopback(tenant: DataTenantId) -> wyrd_gateway::CredentialAssignment {
    wyrd_gateway::CredentialAssignment {
        host: Some("127.0.0.1".to_owned()),
        ..assigned(tenant, "acme")
    }
}

/// Builds a serving replica from `config` through production composition
/// under `profile`, recording into the returned Scribe.
///
/// # Panics
/// Panics when the gateway cannot be composed.
async fn composed(
    fixture: &PgFixture,
    config: GatewayConfig,
    profile: DeploymentProfile,
) -> (GatewayState, Arc<RecordingScribe>) {
    let config = GatewayConfig {
        price_catalog: GatewayPriceCatalogConfig::offline_for_test(),
        ..config
    };
    let state = test_state(fixture).await.with_owners_for_test(|owners| {
        owners.gateway =
            Arc::new(crate::Gateway::from_config(config, profile, None).expect("gateway composes"));
    });
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(state);
    (serving(state).await, scribe)
}

/// Stores `tenant`'s `acme-key` credential read from `source`.
///
/// # Panics
/// Panics when the credential does not decode or store.
async fn put_key(state: &GatewayState, tenant: DataTenantId, source: Value) {
    GatewayAdministration::new(state)
        .put_credential(
            &admin(tenant),
            &ProviderCredentialName::new("acme-key").expect("name"),
            serde_json::from_value(
                json!({"name": "acme-key", "provider": "acme", "source": source}),
            )
            .expect("credential decodes"),
        )
        .await
        .expect("credential stores");
}

/// Stores `tenant`'s compatible deployment `acme` at `base_url`, sending
/// `acme-key` in the `x-acme-key` header.
///
/// # Panics
/// Panics when the deployment does not decode or store.
async fn put_acme(state: &GatewayState, tenant: DataTenantId, base_url: &str) {
    GatewayAdministration::new(state)
        .put_deployment(
            &admin(tenant),
            &ProviderDeploymentName::new("acme").expect("name"),
            serde_json::from_value(json!({
                "name": "acme",
                "adapter": {"openai_compatible": {"base_url": base_url}},
                "auth": {"api_key_header": {"header": "x-acme-key", "credential": "acme-key"}},
                "capabilities": ["chat_completions"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
}

/// An upstream answering every chat with 100 input and 50 output tokens.
async fn answering() -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-test", "object": "chat.completion", "choices": [],
            "usage": {"prompt_tokens": 100, "completion_tokens": 50, "total_tokens": 150},
        })))
        .mount(&upstream)
        .await;
    upstream
}

/// `(path, x-acme-key)` of every request `upstream` received, in order, after
/// requiring exactly one `x-acme-key` value on each and no other credential:
/// no other authentication or Wyrd header, and no provider key, all of which
/// start with `sk-` here, in any other header's values.
///
/// # Panics
/// Panics when recording is off or a request carried anything else.
async fn deliveries(upstream: &MockServer) -> Vec<(String, String)> {
    let received = upstream.received_requests().await.expect("recording");
    received
        .iter()
        .map(|request| {
            let mut keys = Vec::new();
            for (name, value) in &request.headers {
                let (name, value) = (name.as_str(), value.to_str().expect("text header"));
                if name == "x-acme-key" {
                    keys.push(value.to_owned());
                    continue;
                }
                let authenticates = ["authorization", "cookie", "key", "token", "wyrd"]
                    .iter()
                    .any(|part| name.contains(part));
                assert!(
                    !authenticates && !value.contains("sk-"),
                    "only the deployment's key authenticates, not {name}: {value}"
                );
            }
            assert_eq!(keys.len(), 1, "exactly one key value: {keys:?}");
            (request.url.path().to_owned(), keys.remove(0))
        })
        .collect()
}

/// First message content of every request `upstream` received, in order, which
/// names the call that sent it.
///
/// # Panics
/// Panics when recording is off or a body is not JSON.
async fn messages(upstream: &MockServer) -> Vec<Value> {
    let received = upstream.received_requests().await.expect("recording");
    received
        .iter()
        .map(|request| {
            let body: Value = request.body_json().expect("json body");
            body["messages"][0]["content"].clone()
        })
        .collect()
}

/// A price and destination change applies only to calls admitted after it: a
/// call admitted before, and still resolving its credential when the new
/// snapshot is installed, reaches its original destination at its original
/// price, while the next call reaches the new destination at the new price.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn a_price_and_destination_change_applies_only_to_calls_admitted_after_it() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (old, new) = (answering().await, answering().await);
    let (vault, address) = HeldVault::start().await;
    let config = GatewayConfig {
        secret_backends: BTreeMap::from([(
            SecretBackendName::new("vault").expect("backend"),
            VaultBackendConfig {
                address,
                mount: "secret".to_owned(),
                // The test runner always sets it; the held vault ignores it.
                token: SecretRef::Env {
                    name: "CARGO_PKG_NAME".to_owned(),
                },
                namespace: None,
                ca_cert: None,
                paths: BTreeMap::from([("acme".to_owned(), loopback(tenant))]),
            },
        )]),
        ..GatewayConfig::default()
    };
    let (state, scribe) = composed(&fixture, config, DeploymentProfile::Development).await;
    let source = json!({"external_secret": {"backend": "vault", "reference": "acme/team#key"}});
    put_key(&state, tenant, source).await;
    put_acme(&state, tenant, &format!("{}/old/v1", old.uri())).await;
    capture_metadata(&state, tenant).await;
    let gateway = GatewayAdministration::new(&state);
    let admin = admin(tenant);
    let add_price = async |input: &str, output: &str, age: i64| {
        let write: GatewayPriceVersionWrite = serde_json::from_value(json!({
            "model": model("acme/m"), "currency": "USD",
            "effective_at": Utc::now() - TimeDelta::seconds(age),
            "rates": [
                {"dimension": "input_tokens", "unit": "1m_tokens", "price": input},
                {"dimension": "output_tokens", "unit": "1m_tokens", "price": output},
            ],
        }))
        .expect("price decodes");
        gateway
            .add_price(&admin, write)
            .await
            .expect("price adds")
            .version
    };
    let old_price = add_price("2", "8", 60).await;
    warm(&state, [tenant]).await;

    let caller = invoker(tenant, 1, [open_access()]);
    let invocation = GatewayInvocation::new(&state);
    let call = |marker: &str| GatewayCallRequest {
        body: json!({"model": "acme/m", "messages": [{"role": "user", "content": marker}]}).into(),
        ..request("acme/m", None, Duration::from_secs(30))
    };
    let change = async {
        vault.entered.acquire().await.expect("open").forget();
        let destination = format!("{}/new/v1", new.uri());
        put_acme(&state, tenant, &destination).await;
        let new_price = add_price("4", "16", 1).await;
        warm(&state, [tenant]).await;

        let installed = served(&state, tenant);
        let acme = &installed.deployments[0];
        assert_eq!(
            json!(acme.adapter),
            json!({"openai_compatible": {"base_url": destination}}),
            "the new destination is installed"
        );
        assert!(
            installed
                .governance
                .pricing
                .iter()
                .any(|price| price.version == new_price),
            "the new price is installed"
        );
        assert!(
            deliveries(&old).await.is_empty() && deliveries(&new).await.is_empty(),
            "the held call has not used a destination yet"
        );
        vault.released.add_permits(2);
        let late = invocation.invoke(&caller, call("next")).await;
        (new_price, late.expect("later call completes"))
    };
    let (early, (new_price, late)) = tokio::join!(invocation.invoke(&caller, call("held")), change);
    let early = early.expect("held call completes");
    drain_gateway(&state).await;

    let sent = |path: &str| vec![(path.to_owned(), "sk-acme".to_owned())];
    assert_eq!(deliveries(&old).await, sent("/old/v1/chat/completions"));
    assert_eq!(deliveries(&new).await, sent("/new/v1/chat/completions"));
    assert_eq!(
        messages(&old).await,
        ["held"],
        "the held call kept its route"
    );
    assert_eq!(
        messages(&new).await,
        ["next"],
        "the next call took the new route"
    );
    let before = captured(&scribe, early.call_id);
    assert_eq!(before["pricing_versions"], json!([old_price]), "{before}");
    assert_cost(&row_cost(&before), "0.0006");
    let after = captured(&scribe, late.call_id);
    assert_eq!(after["pricing_versions"], json!([new_price]), "{after}");
    assert_cost(&row_cost(&after), "0.0012");
}

/// Two tenants' same-named deployments over one shared transport each send
/// only their own tenant's current key: rotating one key applies to that
/// tenant's next call on the same prepared snapshot and leaves the other's
/// unchanged. A key that no longer resolves, and an endpoint the production
/// policy refuses, both fail the call with nothing delivered.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn prepared_deployments_share_no_credential_across_tenants_or_rotation() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let first = fixture.data_tenant_id();
    let second = fixture
        .seed_additional_tenant("prepared-second")
        .await
        .expect("second tenant seeds");
    let upstream = answering().await;
    let secret = |value: &str| {
        let file = tempfile::NamedTempFile::new().expect("secret file");
        std::fs::write(file.path(), value).expect("secret writes");
        file
    };
    let (first_key, second_key) = (secret("sk-first"), secret("sk-second"));
    let binding = |name: &str, tenant, file: &tempfile::NamedTempFile| {
        (
            CredentialBindingName::new(name).expect("binding"),
            GatewayCredentialBinding {
                secret: SecretRef::File {
                    path: file.path().display().to_string(),
                },
                assignment: loopback(tenant),
            },
        )
    };
    let config = GatewayConfig {
        credential_bindings: BTreeMap::from([
            binding("first-file", first, &first_key),
            binding("second-file", second, &second_key),
        ]),
        ..GatewayConfig::default()
    };
    let (state, _) = composed(&fixture, config.clone(), DeploymentProfile::Development).await;
    for (tenant, name) in [(first, "first"), (second, "second")] {
        let source = json!({"environment": {"binding": format!("{name}-file")}});
        put_key(&state, tenant, source).await;
        put_acme(&state, tenant, &format!("{}/{name}/v1", upstream.uri())).await;
    }
    let call = async |state: &GatewayState, tenant| {
        GatewayInvocation::new(state)
            .invoke(
                &invoker(tenant, 1, [open_access()]),
                request("acme/m", None, Duration::from_secs(30)),
            )
            .await
            .map(|response| response.status)
            .map_err(|error| error.code())
    };
    // Every write's own notification has reloaded, so nothing but a rotation
    // could replace a snapshot from here on.
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.gateway.snapshot_invalidations() < 4 || !state.gateway.snapshots_settled() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("administration settles");
    let prepared = [first, second].map(|tenant| served(&state, tenant));

    assert_eq!(call(&state, first).await, Ok(200));
    assert_eq!(call(&state, second).await, Ok(200));
    std::fs::write(first_key.path(), "sk-first-rotated").expect("secret rotates");
    assert_eq!(call(&state, first).await, Ok(200));
    assert_eq!(call(&state, second).await, Ok(200));
    let sent = |tenant: &str, key: &str| {
        (
            format!("/{tenant}/v1/chat/completions"),
            format!("sk-{key}"),
        )
    };
    let delivered = [
        sent("first", "first"),
        sent("second", "second"),
        sent("first", "first-rotated"),
        sent("second", "second"),
    ];
    drain_gateway(&state).await;
    assert_eq!(deliveries(&upstream).await, delivered);
    for (tenant, before) in [first, second].into_iter().zip(&prepared) {
        assert!(
            Arc::ptr_eq(before, &served(&state, tenant)),
            "rotation reuses the prepared deployment"
        );
    }

    let refused = Err("WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE");
    let (production, _) = composed(&fixture, config, DeploymentProfile::Production).await;
    assert_eq!(
        call(&production, second).await,
        refused,
        "production refuses a loopback endpoint though its key resolves"
    );
    drop(first_key);
    assert_eq!(
        call(&state, first).await,
        refused,
        "no earlier key is retained"
    );
    drain_gateway(&production).await;
    drain_gateway(&state).await;
    assert_eq!(
        deliveries(&upstream).await,
        delivered,
        "neither refusal reaches the provider"
    );
}
