//! Credential sources, managed secrets, rotation, and revocation.

use super::*;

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
    let catalogs = Arc::new(GatewayPriceCatalogs::new(
        crate::config::GatewayPriceCatalogConfig::offline_for_test(),
    ));
    let (snapshot, preparations) = service::load_snapshot(
        fixture.wyrd_postgres(),
        &gateway_config(tenant),
        tenant,
        &catalogs,
    )
    .await
    .expect("a fresh load reads the stored envelope");
    let snapshots = GatewaySnapshots::new(Some(Arc::clone(kms)), catalogs);
    for preparation in &preparations {
        snapshots.open(preparation).await;
    }
    snapshot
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
    let kms = crate::state::test_support::seeded_kms(1, &[]);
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
    let transit = wyrd_dev_fixtures::kms::TransitFixture::start_delayed(
        std::time::Duration::from_millis(300),
    )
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
    let prompt = wyrd_dev_fixtures::kms::TransitFixture::start().await;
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
        owners.gateway = Arc::new(
            crate::Gateway::from_config(
                config,
                wyrd_server_foundation::DeploymentProfile::Development,
                owners.auth.kms.clone(),
            )
            .expect("the gateway builds"),
        );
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
