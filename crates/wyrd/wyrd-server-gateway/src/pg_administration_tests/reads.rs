//! Administration views and inventory: statement budgets and index use.

use super::*;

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
    use crate::state::test_support::StatementLog;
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
    use crate::state::test_support::StatementLog;
    use wyrd_spec::gateway::GatewayViewQuery;
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let other = fixture
        .seed_additional_tenant("gateway-inventory-other")
        .await
        .expect("tenant b");
    let keyless = test_state(&fixture).await;
    let kms = crate::state::test_support::seeded_kms(3, &[]);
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
