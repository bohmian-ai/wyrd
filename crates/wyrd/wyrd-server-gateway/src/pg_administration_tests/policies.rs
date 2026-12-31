//! Deployments, fallback, governance, and capture policy writes: authorization,
//! audit, isolation, and atomic replacement.

use super::*;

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
    let status = routes::delete_deployment(
        State(state.clone()),
        wyrd_server_http::HttpCaller(admin.clone()),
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
        vec![stored.into()],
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
    let (state, scribe) =
        crate::state::test_support::attach_recording_scribe(test_state(&fixture).await);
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
    let Json(read) = routes::get_capture(
        State(state.clone()),
        wyrd_server_http::HttpCaller(admin.clone()),
    )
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
    let (state, scribe) =
        crate::state::test_support::attach_recording_scribe(test_state(&fixture).await);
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
        let response = routes::put_fallback(
            State(state.clone()),
            wyrd_server_http::HttpCaller(admin.clone()),
            extracted,
        )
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
    let (state, scribe) =
        crate::state::test_support::attach_recording_scribe(test_state(&fixture).await);
    let kms = crate::state::test_support::seeded_kms(2, &[]);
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
