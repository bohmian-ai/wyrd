//! Tenant resource policy, administered by the tenant and by the platform
//! operator over their own routes, against a real server.
//!
//! A tenant administrator reads the effective policy and replaces its own
//! rules; a platform operator replaces the separately protected operator
//! rules, retention ceilings included, and schedules pricing. Every source
//! advances one revision, a stale revision changes nothing, each plane
//! refuses the other's credential, and the smaller member limit refuses a
//! new User.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use bifrost_oracle::usage::{UsageEmitter as _, UsageEntry, UsageSummary};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use vala_sql::queries::table_expiration;
use wyrd_server_outbox::usage::ScribeUsageEmitter;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::AccountingPeriod;
use wyrd_spec::tenant_policy::TenantResourcePolicyV1;
use wyrd_spec::usage::{USAGE_METER_VERSION, UsageSource};
use wyrd_spec::vala::api::{DataTypeSpec, FieldSpec, RegisterTableRequest};
use wyrd_spec::vala::expiration::{ExpirationHorizon, ExpirationUnit};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::tenant_policies::{
    ResourceWrite, advance, operator_policy, tenant_policy_entries, write_resources,
};
use wyrd_testing::WyrdTestServer;

use super::{
    body_json, initialize_platform_root, platform_post, platform_request, platform_session,
    token_exchange,
};

/// Hosted subscription changes against a loopback billing authority.
pub(crate) mod subscription;

/// Workspace deletion, its undo, removal and restored backups.
mod deletion;

/// Sends one tenant-plane request as `jwt` and returns its status and body.
///
/// # Panics
/// Panics when the request cannot be built, the route fails to respond, or
/// the body is not JSON.
async fn tenant(
    srv: &WyrdTestServer,
    jwt: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .expect("request builds");
    let response = srv
        .oneshot_authenticated(jwt, request)
        .await
        .expect("route responds");
    (response.status(), body_json(response).await)
}

/// Sends one platform-plane request as `session` and returns its status and
/// body.
///
/// # Panics
/// Panics when the route fails to respond or the body is not JSON.
async fn platform(
    srv: &WyrdTestServer,
    session: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let response = srv
        .oneshot(platform_request(method, uri, session, body))
        .await
        .expect("route responds");
    (response.status(), body_json(response).await)
}

/// A platform session for a freshly initialized deployment.
///
/// # Panics
/// Panics when initialization or the credential exchange fails.
async fn operator(srv: &WyrdTestServer) -> String {
    let root = initialize_platform_root(srv)
        .await
        .expect("deployment initializes");
    platform_session(srv, secrecy::ExposeSecret::expose_secret(&root)).await
}

/// A tenant-plane access token for a user of the fixture tenant holding
/// `roles`.
///
/// # Panics
/// Panics when the user cannot be bootstrapped.
async fn user(srv: &WyrdTestServer, name: &str, roles: &[&str]) -> String {
    srv.bootstrap_user(name, roles)
        .await
        .expect("user bootstraps")
        .jwt()
        .expect("a user carries a token")
        .to_owned()
}

/// The stable error code of a problem body.
fn code(body: &Value) -> &str {
    body["code"].as_str().unwrap_or_default()
}

/// The tenant and the operator each replace only their own source at one
/// shared revision; the operator's retention ceiling caps a tenant retain
/// in the tenant's table view; a stale revision, a retention value on the
/// tenant route, an unnamed table, the wrong plane and a viewer are all
/// refused, and a tenant's retention write advances the same revision.
///
/// # Panics
/// Panics when a response differs from the documented contract.
#[tokio::test]
async fn tenant_and_operator_sources_compose_at_one_revision() {
    let srv = WyrdTestServer::builder()
        .with_public_url_for_test(super::SOCIAL_ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let tenant_id = srv.data_tenant_id();
    let admin = user(&srv, "policy-admin", &["admin"]).await;
    let viewer = user(&srv, "policy-viewer", &["viewer"]).await;
    let operator_uri = format!("/platform/tenants/{tenant_id}/policy");

    let (status, body) = tenant(
        &srv,
        &viewer,
        Method::GET,
        "/v1/tenants/test-tenant-1/tenant/policy",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(code(&body), "WYRD_PERMISSION_403_DENIED_RBAC");

    let (status, body) = tenant(
        &srv,
        &admin,
        Method::GET,
        "/v1/tenants/test-tenant-1/tenant/policy",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tenant_id"], tenant_id.to_string());
    let first = body["revision"].clone();

    let (status, body) = tenant(
        &srv,
        &viewer,
        Method::PUT,
        "/v1/tenants/test-tenant-1/tenant/policy/resources",
        Some(json!({ "expected_revision": first, "resources": { "member_limit": 50 } })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a viewer cannot write: {body}"
    );

    let (status, body) = tenant(
        &srv,
        &admin,
        Method::PUT,
        "/v1/tenants/test-tenant-1/tenant/policy/resources",
        Some(json!({ "expected_revision": first, "resources": { "member_limit": 50 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["resources"]["member_limit"], 50);
    let second = body["revision"].clone();
    assert_ne!(second, first, "a tenant write mints a revision");

    let operator_pool = srv.operator_pool();
    let entry = tenant_policy_entries(&operator_pool, &[tenant_id.as_uuid()])
        .await
        .expect("the policy reads")
        .remove(0);
    let budgets = srv
        .state()
        .tenant_policies
        .budgets(&operator_pool, tenant_id)
        .await
        .expect("budgets read")
        .expect("the tenant has a policy");
    assert!(
        !entry.has_budget && !budgets.has_budget(),
        "a member limit is not a byte budget: nothing is measured or refused"
    );

    for resources in [
        json!({ "object_storage": { "bytes": 0, "on_exhaustion": "reject" } }),
        json!({ "bifrost_ingress": { "period": "calendar_day_utc", "bytes": -1 } }),
        json!({ "object_storage": { "bytes": "1000" } }),
    ] {
        let (status, body) = tenant(
            &srv,
            &admin,
            Method::PUT,
            "/v1/tenants/test-tenant-1/tenant/policy/resources",
            Some(json!({ "expected_revision": second, "resources": resources })),
        )
        .await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "WYRD_SPEC_400_VALIDATION"),
            "a malformed amount is refused: {body}"
        );
    }
    let (status, body) = tenant(
        &srv,
        &admin,
        Method::PUT,
        "/v1/tenants/test-tenant-1/tenant/policy/resources",
        Some(json!({
            "expected_revision": second,
            "resources": { "member_limit": 40 },
            "padding": "x".repeat(1_048_576),
        })),
    )
    .await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            "WYRD_SPEC_413_PAYLOAD_TOO_LARGE"
        ),
        "the shared request body limit applies: {body}"
    );
    let (status, body) = tenant(
        &srv,
        &admin,
        Method::GET,
        "/v1/tenants/test-tenant-1/tenant/policy",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revision"], second, "a refused write changes nothing");
    assert_eq!(body["document"]["spec"]["resources"]["member_limit"], 50);
    assert_eq!(
        body["document"]["spec"]["resources"]["object_storage"],
        Value::Null
    );

    for resources in [
        json!({ "member_limit": 40 }),
        json!({ "default_retention": { "amount": 30, "unit": "days" } }),
    ] {
        let expected = if resources.get("member_limit").is_some() {
            &first
        } else {
            &second
        };
        let (status, body) = tenant(
            &srv,
            &admin,
            Method::PUT,
            "/v1/tenants/test-tenant-1/tenant/policy/resources",
            Some(json!({ "expected_revision": expected, "resources": resources })),
        )
        .await;
        let refused = if expected == &first {
            (StatusCode::CONFLICT, "WYRD_SPEC_409_CONFLICT")
        } else {
            (StatusCode::BAD_REQUEST, "WYRD_SPEC_400_VALIDATION")
        };
        assert_eq!((status, code(&body)), refused, "{body}");
    }

    let (status, body) = platform(&srv, &session, Method::GET, &operator_uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revision"], second, "both sources share the revision");
    assert_eq!(body["resources"]["member_limit"], Value::Null);

    let (status, body) = platform(
        &srv,
        &session,
        Method::PUT,
        &operator_uri,
        Some(json!({
            "expected_revision": second,
            "resources": { "retention": [{ "table": "events", "horizon": null }] },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["details"]["field"], "resources.retention[0].table");

    let suffix = Uuid::now_v7().simple().to_string();
    let table = format!("events_{suffix}");
    let ceilings = json!({
        "bifrost_ingress": null,
        "object_storage": null,
        "member_limit": 10,
        "default_retention": { "amount": 60, "unit": "days" },
        "retention": [{ "table": format!("bifrost.datasets.lifted_{suffix}"), "horizon": null }],
    });
    let (status, body) = platform(
        &srv,
        &session,
        Method::PUT,
        &operator_uri,
        Some(json!({ "expected_revision": second, "resources": ceilings })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["resources"], ceilings,
        "the reply carries the ceilings"
    );
    let third = body["revision"].clone();
    assert_ne!(third, second, "an operator write mints a revision");

    let (status, body) = platform(&srv, &session, Method::GET, &operator_uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revision"], third);
    assert_eq!(body["resources"], ceilings, "the ceilings read back");

    let (status, body) = tenant(
        &srv,
        &admin,
        Method::GET,
        "/v1/tenants/test-tenant-1/tenant/policy",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revision"], third);
    let own = &body["document"]["spec"]["resources"];
    assert_eq!(own["member_limit"], 50, "the tenant keeps its own rules");
    assert_eq!(own["default_retention"], Value::Null);

    let (status, body) = tenant(
        &srv,
        &admin,
        Method::POST,
        "/v1/tenants/test-tenant-1/bifrost/tables",
        Some(
            serde_json::to_value(RegisterTableRequest {
                namespace: "bifrost.datasets".to_owned(),
                name: table.clone(),
                fields: vec![FieldSpec {
                    name: "value".to_owned(),
                    data_type: DataTypeSpec::Int64,
                    nullable: false,
                    metadata: std::collections::BTreeMap::new(),
                }],
                physical_layout: None,
                compaction_target_file_size_bytes: None,
                compaction_type: None,
            })
            .expect("the request encodes"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "register {table}: {body}");
    let rule =
        format!("/v1/tenants/test-tenant-1/bifrost/tables/bifrost.datasets/{table}/expiration");
    let sixty = json!({ "amount": 60, "unit": "days" });
    let (status, body) = tenant(
        &srv,
        &admin,
        Method::PUT,
        &rule,
        Some(json!({ "horizon": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["policy"]["horizon"], Value::Null);
    assert_eq!(body["ceiling"], sixty);
    assert_eq!(
        body["effective"], sixty,
        "a tenant retain never lifts the ceiling"
    );
    let seven = json!({ "amount": 7, "unit": "days" });
    let (status, body) = tenant(
        &srv,
        &admin,
        Method::PUT,
        &rule,
        Some(json!({ "horizon": seven })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["effective"], seven, "a shorter tenant horizon applies");

    let (status, body) = tenant(
        &srv,
        &admin,
        Method::GET,
        "/v1/tenants/test-tenant-1/tenant/policy",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(
        body["revision"], third,
        "a retention write advances the revision"
    );
    assert_eq!(
        body["document"]["spec"]["resources"]["retention"],
        json!([{ "table": format!("bifrost.datasets.{table}"), "horizon": seven }])
    );

    let (status, _) = tenant(&srv, &admin, Method::GET, &operator_uri, None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a tenant token is not a platform session"
    );
    let (status, _) = platform(
        &srv,
        &session,
        Method::GET,
        "/v1/tenants/test-tenant-1/tenant/policy",
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a platform session is not a tenant token"
    );
    let (status, body) = platform(
        &srv,
        &session,
        Method::GET,
        &format!("/platform/tenants/{}/policy", Uuid::now_v7()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// A platform-provisioned tenant holds the smaller of both sources' member
/// limits: once it holds that many Users, User creation answers the stable
/// limit error. Pricing the operator schedules reads back for that tenant
/// only.
///
/// # Panics
/// Panics when a response differs from the documented contract.
#[tokio::test]
async fn member_limit_refuses_users_and_pricing_is_operator_scheduled() {
    let srv = WyrdTestServer::builder()
        .with_public_url_for_test(super::SOCIAL_ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let response = srv
        .oneshot(platform_post(
            "/platform/tenants",
            &session,
            json!({ "slug": "capped", "display_name": "Capped" }),
        ))
        .await
        .expect("tenant route responds");
    assert_eq!(response.status(), StatusCode::OK);
    let created = body_json(response).await;
    let capped = created["tenant"]["id"]
        .as_str()
        .expect("the tenant id is returned")
        .to_owned();
    let response = srv
        .oneshot(token_exchange(
            "/auth/token",
            created["admin"]["credential"]
                .as_str()
                .expect("the credential is returned once"),
        ))
        .await
        .expect("token exchange responds");
    let admin = body_json(response).await["access_token"]
        .as_str()
        .expect("the administrator authenticates")
        .to_owned();

    let (status, body) = tenant(
        &srv,
        &admin,
        Method::GET,
        "/v1/tenants/capped/tenant/policy",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["tenant_id"], capped,
        "each tenant reads its own policy"
    );
    let (status, body) = tenant(
        &srv,
        &admin,
        Method::PUT,
        "/v1/tenants/capped/tenant/policy/resources",
        Some(json!({ "expected_revision": body["revision"], "resources": { "member_limit": 5 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = platform(
        &srv,
        &session,
        Method::PUT,
        &format!("/platform/tenants/{capped}/policy"),
        Some(json!({ "expected_revision": body["revision"], "resources": { "member_limit": 1 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let create = |username: &str| {
        json!({
            "username": username,
            "password": "Quiet harbor lantern for capped",
            "assignments": [{ "role": "viewer", "scope": "all" }],
        })
    };
    let (status, body) = tenant(
        &srv,
        &admin,
        Method::POST,
        "/v1/tenants/capped/principals/users",
        Some(create("first")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = tenant(
        &srv,
        &admin,
        Method::POST,
        "/v1/tenants/capped/principals/users",
        Some(create("second")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "WYRD_AUTH_409_MEMBER_LIMIT_REACHED");

    let pricing = json!({
        "schema_version": "1",
        "spec": { "currency": "USD", "base_fee": "12.5" },
    });
    let uri = format!("/platform/tenants/{capped}/pricing");
    let (status, body) = platform(&srv, &session, Method::PUT, &uri, Some(pricing.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tenant_id"], capped);
    assert_eq!(body["document"]["spec"]["base_fee"], "12.5");
    let (status, body) = platform(&srv, &session, Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["current"],
        Value::Null,
        "pricing applies from next month"
    );
    assert_eq!(body["next"]["document"]["spec"]["base_fee"], "12.5");
    let scheduled = body["next"]["revision"].clone();
    for spec in [
        json!({ "currency": "USD", "base_fee": "-1" }),
        json!({ "currency": "USD", "base_fee": "1e3" }),
        json!({ "currency": "USD", "base_fee": 12.5 }),
    ] {
        let (status, body) = platform(
            &srv,
            &session,
            Method::PUT,
            &uri,
            Some(json!({ "schema_version": "1", "spec": spec })),
        )
        .await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "WYRD_SPEC_400_VALIDATION"),
            "a malformed amount is refused: {body}"
        );
    }
    let (status, body) = platform(&srv, &session, Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["next"]["revision"], scheduled,
        "a refused pricing write changes nothing"
    );
    assert_eq!(body["next"]["document"]["spec"]["base_fee"], "12.5");
    let (status, body) = platform(
        &srv,
        &session,
        Method::GET,
        &format!("/platform/tenants/{}/pricing", srv.data_tenant_id()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["next"], Value::Null, "pricing never crosses tenants");
}

/// A server started over a budgeted tenant and an unbudgeted one measures
/// the budgeted tenant with no request asking: the background refresh
/// claims it, measures it through the Usage owner and publishes the
/// measurement for its revision, and the replica's cached budgets follow
/// that commit, and a later disabling write, through the policy listener
/// while every read stays a hit. The unbudgeted tenant is never measured. The measured standalone
/// storage, which Bifrost files do not enter, is the inventory's and
/// exhausts the rejecting capacity budget; the day's ingress is measured,
/// not assumed zero, and within its budget.
///
/// # Panics
/// Panics when the restart, the listener, the pull or the background
/// measurement does not settle within its deadline, or a cached read
/// issues SQL.
#[tokio::test]
async fn startup_refresh_measures_budget_tenants_and_the_cache_follows_changes() {
    use std::time::{Duration, Instant};

    use tracing::Instrument as _;
    use wyrd_server_auth::tenant_policy::BudgetDecision;
    use wyrd_server_registry::storage::inventory::ObjectInventory;
    use wyrd_spec::auth::Sha256Hex;
    use wyrd_spec::storage::{ObjectDetail, ObjectState, UploadId};
    use wyrd_spec::tenant_policy::BudgetedResource;
    use wyrd_storage::tenant_path;
    use wyrd_testing::StatementCapture;

    let capture = StatementCapture::installed(&["tenant_policy_journey"]);
    let configuring = WyrdTestServer::builder()
        .with_public_url_for_test(super::SOCIAL_ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let tenant_id = configuring.data_tenant_id();
    let idle = configuring
        .seed_tenant("budget-idle")
        .await
        .expect("an unbudgeted tenant seeds");
    let admin = user(&configuring, "budget-admin", &["admin"]).await;
    let evidence_path = tenant_path::evidence(
        tenant_id,
        &Sha256Hex::new(&"cd".repeat(32)).expect("a canonical digest"),
        &UploadId::from_uuid(Uuid::now_v7()),
    );
    let wyrd_storage::settings::BackendConfig::Local { root } =
        configuring.state().storage.backend_config()
    else {
        panic!("test server must use local storage backend");
    };
    let full = root.join(evidence_path.full.as_str());
    std::fs::create_dir_all(full.parent().expect("parent dir")).expect("creates parent dir");
    std::fs::write(&full, vec![b'x'; 2_048]).expect("writes standalone object");
    configuring
        .record_object_for_test(
            &evidence_path,
            ObjectState::Completed,
            2_048,
            ObjectDetail {
                intake_id: Some("budget-object".to_owned()),
                ..ObjectDetail::default()
            },
        )
        .await
        .expect("a standalone object records");
    let (status, body) = tenant(
        &configuring,
        &admin,
        Method::GET,
        "/v1/tenants/test-tenant-1/tenant/policy",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = tenant(
        &configuring,
        &admin,
        Method::PUT,
        "/v1/tenants/test-tenant-1/tenant/policy/resources",
        Some(json!({
            "expected_revision": body["revision"],
            "resources": {
                "bifrost_ingress": { "period": "calendar_day_utc", "bytes": 1_000_000_000_u64 },
                "object_storage": { "bytes": 1_000, "on_exhaustion": "reject" },
            },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revision = body["revision"].clone();
    let entries = |pool: wyrd_sql::OperatorPool| async move {
        tenant_policy_entries(&pool, &[tenant_id.as_uuid(), idle.as_uuid()])
            .await
            .expect("policies read")
            .into_iter()
            .map(|entry| (entry.data_tenant_id, entry))
            .collect::<std::collections::HashMap<_, _>>()
    };
    let configured = entries(configuring.operator_pool()).await;
    let configured_entry = &configured[&tenant_id.as_uuid()];
    assert!(
        configured_entry.has_budget
            && configured_entry.ingress_day_measured_at.is_none()
            && configured_entry.ingress_month_measured_at.is_none()
            && configured_entry.storage_measured_at.is_none(),
        "the in-process server runs no refresh, so the budget starts unmeasured"
    );

    let srv =
        Box::pin(configuring.restart_bound(
            WyrdTestServer::builder().with_public_url_for_test(super::SOCIAL_ORIGIN),
        ))
        .await
        .expect("the server starts over the configured tenants");
    let operator_pool = srv.operator_pool();
    let cache = &srv.state().tenant_policies;
    let cached = || async {
        let budgets = cache
            .budgets(&operator_pool, tenant_id)
            .instrument(tracing::info_span!("tenant_policy_journey"))
            .await
            .expect("budgets read")
            .expect("tenant exists");
        (budgets, capture.take_touching(&["tenant_policies"]).len())
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    while cached().await.1 + cached().await.1 > 1 {
        assert!(Instant::now() < deadline, "the policy listener goes live");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let after = loop {
        let (budgets, reads) = cached().await;
        assert_eq!(reads, 0, "a cached read issues no SQL");
        if budgets.snapshot.is_some() {
            break budgets;
        }
        assert!(
            Instant::now() < deadline,
            "the background refresh measures the tenant and the hint refreshes the cache"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(json!(after.revision), revision);
    assert!(after.has_budget());
    let standalone: u64 = ObjectInventory::new(srv.state().registry())
        .stored_bytes(tenant_id, chrono::Utc::now())
        .await
        .expect("stored bytes read")
        .into_iter()
        .filter(|(origin, _)| !origin.is_bifrost())
        .map(|(_, bytes)| bytes)
        .sum();
    assert!(standalone >= 2_048, "the object is stored: {standalone}");
    let now = chrono::Utc::now();
    let snapshot = after.snapshot.as_ref().expect("measured");
    let storage = snapshot.storage.as_ref().expect("storage measured");
    assert_eq!(
        storage.standalone_bytes, standalone,
        "the budget measures the inventory's standalone bytes"
    );
    assert!(
        snapshot.ingress_day.is_none() && snapshot.ingress_month.is_none(),
        "a tenant with no recorded ingress keeps its ingress slots unknown, never zero"
    );
    assert_eq!(
        after.decide(BudgetedResource::ObjectStorage, now),
        BudgetDecision::Rejected
    );
    assert_eq!(
        after.decide(BudgetedResource::BifrostIngress, now),
        BudgetDecision::NotMeasured
    );
    let idle_entry = &entries(srv.operator_pool()).await[&idle.as_uuid()];
    assert!(
        !idle_entry.has_budget
            && idle_entry.ingress_day_measured_at.is_none()
            && idle_entry.ingress_month_measured_at.is_none(),
        "an unbudgeted tenant carries no budget and no ingress measurement"
    );
    let idle_budgets = cache
        .budgets(&operator_pool, idle)
        .await
        .expect("idle budgets read")
        .expect("idle tenant exists");
    assert!(
        !idle_budgets.has_budget() && idle_budgets.snapshot.is_none(),
        "an unbudgeted tenant never builds a budget snapshot"
    );

    let admin = user(&srv, "budget-disabler", &["admin"]).await;
    let (status, body) = tenant(
        &srv,
        &admin,
        Method::PUT,
        "/v1/tenants/test-tenant-1/tenant/policy/resources",
        Some(json!({ "expected_revision": revision, "resources": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let disabled = body["revision"].clone();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (budgets, reads) = cached().await;
        assert_eq!(reads, 0, "a cached read issues no SQL");
        if json!(budgets.revision) == disabled {
            assert!(!budgets.has_budget() && budgets.snapshot.is_none());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the hint replaces the cached entry with the disabled revision"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Either source's exhausted explicit `reject` ingress budget refuses a new
/// OTLP export at the Gate, naming only that source's violation, whatever
/// the other source says: an operator `reject` is not lifted by the
/// tenant's `allow_and_report`, nor a tenant `reject` by the operator's,
/// and with neither rejecting the export is accepted. While the export is
/// refused, the tenant administrator still reads and writes its policy.
///
/// # Panics
/// Panics when a write fails or an export's admission differs.
#[tokio::test]
async fn either_source_rejects_new_ingress_whatever_the_other_reports() {
    let srv = WyrdTestServer::builder()
        .with_public_url_for_test(super::SOCIAL_ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let admin = user(&srv, "budget-admin", &["admin"]).await;
    let operator_uri = format!("/platform/tenants/{}/policy", srv.data_tenant_id());
    let ingress = |on_exhaustion: &str| {
        json!({ "bifrost_ingress": {
            "period": "calendar_day_utc", "bytes": 10, "on_exhaustion": on_exhaustion,
        } })
    };
    let compose = |operator_action: &'static str, tenant_action: &'static str| {
        let (srv, session, operator_uri) = (&srv, &session, &operator_uri);
        async move {
            let (_, current) = platform(srv, session, Method::GET, operator_uri, None).await;
            let (status, body) = platform(
                srv,
                session,
                Method::PUT,
                operator_uri,
                Some(json!({
                    "expected_revision": current["revision"],
                    "resources": ingress(operator_action),
                })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let state = srv.state();
            state
                .tenant_policies
                .set_usage_for_test(
                    &state.postgres,
                    srv.data_tenant_id(),
                    &serde_json::from_value(ingress(tenant_action)).expect("valid rules"),
                    10,
                )
                .await;
        }
    };
    let export = || {
        let now = chrono::Utc::now()
            .timestamp_nanos_opt()
            .expect("now fits")
            .to_string();
        tenant(
            &srv,
            &admin,
            Method::POST,
            "/v1/traces",
            Some(json!({ "resourceSpans": [{
                "resource": { "attributes": [
                    { "key": "service.name", "value": { "stringValue": "budget" } }
                ] },
                "scopeSpans": [{ "spans": [{
                    "traceId": "5b8efff798038103d269b633813fc60c",
                    "spanId": "eee19b7ec3c1b174",
                    "name": "budgeted",
                    "kind": 1,
                    "startTimeUnixNano": now,
                    "endTimeUnixNano": now,
                }] }],
            }] })),
        )
    };
    let refused_by = |(status, body): (StatusCode, Value)| {
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(code(&body), "WYRD_USAGE_429_BUDGET_EXCEEDED");
        let origins: Vec<_> = body["details"]["violations"]
            .as_array()
            .expect("violations")
            .iter()
            .map(|violation| violation["origin"].clone())
            .collect();
        origins
    };

    compose("reject", "allow_and_report").await;
    assert_eq!(refused_by(export().await), [json!("operator")]);
    let (status, current) = tenant(
        &srv,
        &admin,
        Method::GET,
        "/v1/tenants/test-tenant-1/tenant/policy",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "reads stay available: {current}");
    let (status, body) = tenant(
        &srv,
        &admin,
        Method::PUT,
        "/v1/tenants/test-tenant-1/tenant/policy/resources",
        Some(json!({
            "expected_revision": current["revision"],
            "resources": ingress("allow_and_report"),
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "tenant policy administration stays available: {body}"
    );
    compose("allow_and_report", "reject").await;
    assert_eq!(refused_by(export().await), [json!("tenant")]);
    // Raising the operator cap does not reset usage or override a tighter tenant rule.
    compose("reject", "reject").await;
    let (status, initial) = platform(&srv, &session, Method::GET, &operator_uri, None).await;
    assert_eq!(status, StatusCode::OK);
    let change = |bytes: u64| {
        json!({
            "expected_revision":initial["revision"],
            "resources":{"bifrost_ingress":{"period":"calendar_day_utc","bytes":bytes,"on_exhaustion":"reject"}}
        })
    };
    let (status, raised) =
        platform(&srv, &session, Method::PUT, &operator_uri, Some(change(16))).await;
    assert_eq!(status, StatusCode::OK, "{raised}");
    assert_ne!(initial["revision"], raised["revision"]);
    let (status, stale) =
        platform(&srv, &session, Method::PUT, &operator_uri, Some(change(20))).await;
    assert_eq!(
        (status, code(&stale)),
        (StatusCode::CONFLICT, "WYRD_SPEC_409_CONFLICT")
    );
    let (status, effective) = platform(&srv, &session, Method::GET, &operator_uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(effective["revision"], raised["revision"]);
    assert_eq!(effective["resources"]["bifrost_ingress"]["bytes"], 16);
    assert_eq!(refused_by(export().await), [json!("tenant")]);
    compose("allow_and_report", "allow_and_report").await;
    let (status, body) = export().await;
    assert_eq!(status, StatusCode::OK, "neither source rejects: {body}");
}

/// Replaces the default allowances the fixture tenant's plan grants, as a
/// plan owner does in an operator session.
///
/// # Panics
/// Panics when the write fails or loses its revision.
async fn grant_plan(srv: &WyrdTestServer, resources: Value) {
    let tenant = srv.data_tenant_id();
    let pool = srv.operator_pool();
    let mut conn = pool
        .begin_platform_audited()
        .await
        .expect("operator session opens");
    let current = operator_policy(&mut conn, tenant)
        .await
        .expect("policy reads")
        .expect("the tenant has a policy");
    write_resources(
        &mut conn,
        tenant,
        current.entry.revision,
        ResourceWrite::Plan(&serde_json::from_value(resources).expect("valid rules")),
    )
    .await
    .expect("plan writes")
    .expect("the revision is current");
    conn.commit().await.expect("plan commits");
}

/// A platform operator raises a workspace held at its plan's 5 GiB to 8 GiB
/// total without touching what it has used. The plan's allowance refuses the
/// export first, and nothing the tenant writes lifts it. Of two operators
/// editing one revision, one is refused and reapplies after rereading. The
/// raise then admits the export while the counters, every unrelated rule and
/// the pricing of the month stay as they were, and the billing meter, past the
/// 5 GiB Free includes, still charges nothing. A tighter workspace rule still
/// refuses, the override outlives a plan change, and removing it brings the
/// plan's allowance back.
///
/// # Panics
/// Panics when a write or read differs from the contract, or an export's
/// admission does not follow the policy within ten seconds.
#[tokio::test]
async fn an_operator_raises_a_plan_allowance_without_resetting_usage() {
    const GIB: u64 = 1 << 30;
    const TENANT_POLICY: &str = "/v1/tenants/test-tenant-1/tenant/policy";

    let srv = WyrdTestServer::builder()
        .with_public_url_for_test(super::SOCIAL_ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let admin = user(&srv, "quota-admin", &["admin"]).await;
    let tenant_id = srv.data_tenant_id();
    let uri = format!("/platform/tenants/{tenant_id}/policy");
    let pricing_uri = format!("/platform/tenants/{tenant_id}/pricing");
    let monthly = |gib: u64| json!({ "period": "calendar_month_utc", "bytes": gib * GIB, "on_exhaustion": "reject" });
    let storage = |gib: u64| json!({ "bytes": gib * GIB, "on_exhaustion": "reject" });

    let read = async || {
        let (status, body) = platform(&srv, &session, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };
    let put = async |revision: &Value, resources: &Value| {
        let body = json!({ "expected_revision": revision, "resources": resources });
        platform(&srv, &session, Method::PUT, &uri, Some(body)).await
    };
    let tenant_put = async |resources: Value| {
        let (status, current) = tenant(&srv, &admin, Method::GET, TENANT_POLICY, None).await;
        assert_eq!(status, StatusCode::OK, "{current}");
        let (status, body) = tenant(
            &srv,
            &admin,
            Method::PUT,
            &format!("{TENANT_POLICY}/resources"),
            Some(json!({ "expected_revision": current["revision"], "resources": resources })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };
    // Sends real exports until the replica's admission matches `refused_by`:
    // the origins naming the refusal, or none for an accepted export.
    let exports_until = async |refused_by: &[&str]| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let now = chrono::Utc::now()
                .timestamp_nanos_opt()
                .expect("now fits")
                .to_string();
            let (status, body) = tenant(
                &srv,
                &admin,
                Method::POST,
                "/v1/traces",
                Some(json!({ "resourceSpans": [{
                    "resource": { "attributes": [
                        { "key": "service.name", "value": { "stringValue": "quota" } }
                    ] },
                    "scopeSpans": [{ "spans": [{
                        "traceId": "5b8efff798038103d269b633813fc60d",
                        "spanId": "eee19b7ec3c1b175",
                        "name": "quota",
                        "kind": 1,
                        "startTimeUnixNano": now,
                        "endTimeUnixNano": now,
                    }] }],
                }] })),
            )
            .await;
            let origins: Vec<_> = body["details"]["violations"]
                .as_array()
                .map(|violations| {
                    violations
                        .iter()
                        .filter_map(|violation| violation["origin"].as_str())
                        .collect()
                })
                .unwrap_or_default();
            let expected = if refused_by.is_empty() {
                StatusCode::OK
            } else {
                StatusCode::TOO_MANY_REQUESTS
            };
            if status == expected && origins == refused_by {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "admission never became {refused_by:?}: {status} {body}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    };
    // The budget the operator's view names as limiting monthly ingress.
    let limiting = |view: &Value| {
        let budgets = view["budgets"].as_array().expect("budgets");
        let named: Vec<_> = budgets
            .iter()
            .filter(|budget| budget["resource"] == "bifrost_ingress" && budget["limiting"] == true)
            .map(|budget| {
                json!([
                    budget["origin"],
                    budget["limit_bytes"].as_u64().expect("bytes") / GIB,
                    budget["state"]
                ])
            })
            .collect();
        assert_eq!(named.len(), 1, "one budget limits ingress: {view}");
        named[0].clone()
    };
    // Records `bytes` of accepted ingress with the billing meter, as Scribe does.
    let metered = async |bytes: u64| {
        ScribeUsageEmitter::new(std::sync::Arc::clone(srv.state().bifrost.scribe_outbox()))
            .emit(
                tenant_id,
                Uuid::now_v7(),
                &UsageSummary {
                    meter_version: USAGE_METER_VERSION,
                    entries: vec![UsageEntry {
                        accepted_at_micros: chrono::Utc::now().timestamp_micros(),
                        source: UsageSource::Traces,
                        bytes,
                        rows: 1,
                        objects: 0,
                    }],
                },
            )
            .await
            .expect("the meter records ingress");
    };
    // The month's charges under its pinned pricing, with that pricing, and
    // the bytes the billing meter holds for it.
    let charges = async || {
        srv.project_usage()
            .await
            .expect("metered usage is recorded");
        let (status, pricing) = platform(&srv, &session, Method::GET, &pricing_uri, None).await;
        assert_eq!(status, StatusCode::OK, "{pricing}");
        let now = chrono::Utc::now();
        let (from, to) = AccountingPeriod::CalendarMonthUtc
            .bounds(now)
            .expect("month bounds");
        let range = format!(
            "/v1/tenants/test-tenant-1/usage?from={}&to={}",
            from.format("%Y-%m-%dT%H:%M:%SZ"),
            to.format("%Y-%m-%dT%H:%M:%SZ")
        );
        let (status, usage) = tenant(&srv, &admin, Method::GET, &range, None).await;
        assert_eq!(status, StatusCode::OK, "{usage}");
        let estimate = &usage["estimate"];
        let charged = (
            pricing,
            estimate["pricing_revision"].clone(),
            estimate["ingress_amount"].clone(),
            estimate["total_amount"].clone(),
        );
        (
            charged,
            usage["total_bytes"].as_u64().expect("metered bytes"),
        )
    };

    // A Free month measured whole: 5 GiB included, and nothing due beyond it.
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    sqlx::query(
        "UPDATE vala.usage_accounting SET accounting_start = accounting_start - interval '40 days'",
    )
    .execute(&superuser)
    .await
    .expect("accounting began before the month");
    let (status, body) = platform(
        &srv,
        &session,
        Method::PUT,
        &pricing_uri,
        Some(json!({ "schema_version": "1", "spec": {
            "currency": "USD",
            "base_fee": "0",
            "bifrost_ingress": {
                "included_bytes": 5 * GIB,
                "overage": { "amount": "0", "per_bytes": GIB },
            },
        } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    srv.backdate_usage_pricing_for_test(tenant_id, 1)
        .await
        .expect("the pricing takes effect");

    grant_plan(
        &srv,
        json!({ "bifrost_ingress": monthly(5), "object_storage": storage(1) }),
    )
    .await;
    let unrelated = json!({
        "member_limit": 50,
        "object_storage": storage(20),
        "default_retention": { "amount": 90, "unit": "days" },
    });
    let current = read().await;
    let (status, body) = put(&current["revision"], &unrelated).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let state = srv.state();
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            tenant_id,
            &TenantResourcePolicyV1::default(),
            5 * GIB,
        )
        .await;

    exports_until(&["plan"]).await;
    let held = read().await;
    assert_eq!(limiting(&held), json!(["plan", 5, "rejected"]));
    let used = |view: &Value| {
        view["usage"]["ingress_month"]["bytes"]
            .as_u64()
            .expect("measured ingress")
    };
    assert!(
        held["usage"]["ingress_month"]["measured_at"].is_string(),
        "{held}"
    );
    metered(5 * GIB).await;
    let (charged, included) = charges().await;
    assert!(included >= 5 * GIB, "the meter holds the month: {included}");
    assert_eq!(
        (&charged.2, &charged.3),
        (&json!("0"), &json!("0")),
        "use within Free is not charged"
    );

    // The tenant cannot raise itself, on its own route or the platform's.
    tenant_put(json!({ "bifrost_ingress": monthly(8) })).await;
    exports_until(&["plan"]).await;
    let (status, body) = tenant(
        &srv,
        &admin,
        Method::PUT,
        &uri,
        Some(json!({
            "expected_revision": read().await["revision"],
            "resources": { "bifrost_ingress": monthly(8) },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    tenant_put(json!({})).await;

    // Two operators edit one revision; the refused one rereads and reapplies.
    let opened = read().await;
    let with_ingress = |view: &Value, budget: Value| {
        let mut resources = view["resources"].clone();
        resources["bifrost_ingress"] = budget;
        resources
    };
    let (six, eight) = (
        with_ingress(&opened, monthly(6)),
        with_ingress(&opened, monthly(8)),
    );
    let (first, second) = tokio::join!(
        put(&opened["revision"], &six),
        put(&opened["revision"], &eight)
    );
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    let (winner, loser) = if first.0 == StatusCode::OK {
        (6, second.1)
    } else {
        (8, first.1)
    };
    assert_eq!(code(&loser), "WYRD_SPEC_409_CONFLICT");
    let reread = read().await;
    assert_eq!(
        reread["resources"]["bifrost_ingress"]["bytes"],
        winner * GIB,
        "the refused edit changed nothing"
    );
    let (status, body) = put(&reread["revision"], &with_ingress(&reread, monthly(8))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    exports_until(&[]).await;
    let raised = read().await;
    assert_eq!(limiting(&raised), json!(["operator", 8, "within"]));
    let replaced = raised["budgets"]
        .as_array()
        .expect("budgets")
        .iter()
        .find(|budget| budget["origin"] == "plan" && budget["resource"] == "bifrost_ingress")
        .expect("the plan allowance is still reported");
    assert_eq!(
        (
            &replaced["in_effect"],
            replaced["limit_bytes"].as_u64().expect("bytes")
        ),
        (&json!(false), 5 * GIB)
    );
    assert_eq!(
        raised["usage"]["ingress_month"]["from"],
        held["usage"]["ingress_month"]["from"]
    );
    assert!(
        used(&raised) >= used(&held) && used(&raised) < used(&held) + (1 << 20),
        "a raise resets nothing: {} then {}",
        used(&held),
        used(&raised)
    );
    for rule in ["member_limit", "object_storage", "default_retention"] {
        assert_eq!(
            raised["resources"][rule], held["resources"][rule],
            "{rule} is preserved"
        );
        assert!(!raised["resources"][rule].is_null(), "{rule} was set");
    }
    // The admitted export is metered as itself, beside a further GiB.
    metered(GIB).await;
    let (overshot, total) = charges().await;
    assert!(
        total > included + GIB,
        "the meter passed Free by the admitted export too: {included} then {total}"
    );
    assert_eq!(
        overshot, charged,
        "at {total} metered bytes the month is neither repriced nor charged"
    );

    tenant_put(json!({ "bifrost_ingress": monthly(5) })).await;
    exports_until(&["tenant"]).await;
    assert_eq!(limiting(&read().await), json!(["tenant", 5, "rejected"]));
    tenant_put(json!({})).await;
    exports_until(&[]).await;

    grant_plan(&srv, json!({ "bifrost_ingress": monthly(1) })).await;
    let moved = read().await;
    assert_eq!(
        limiting(&moved),
        json!(["operator", 8, "within"]),
        "the override outlives a plan change"
    );
    assert_eq!(moved["resources"], raised["resources"]);
    exports_until(&[]).await;

    let (status, body) = put(&moved["revision"], &with_ingress(&moved, Value::Null)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    exports_until(&["plan"]).await;
    let removed = read().await;
    assert_eq!(limiting(&removed), json!(["plan", 1, "rejected"]));
    assert!(used(&removed) >= used(&held), "removal resets nothing");
}

/// A tenant read and an operator read each return one committed revision
/// with that revision's sections while a retention write commits between
/// the read's first statement and its retention statement: the write's new
/// revision with its new retention, never the old revision with the new
/// retention.
///
/// # Panics
/// Panics when a read mixes revisions or a step fails.
#[tokio::test]
async fn policy_reads_return_one_revision_while_retention_changes() {
    let srv = WyrdTestServer::builder()
        .with_public_url_for_test(super::SOCIAL_ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let tenant_id = srv.data_tenant_id();
    let admin = user(&srv, "policy-admin", &["admin"]).await;
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let horizon = ExpirationHorizon {
        amount: 45,
        unit: ExpirationUnit::Days,
    };

    let mut writer = locked(&superuser, tenant_id, "vala.tenant_expiration_defaults").await;
    let ((status, body), revision) = tokio::join!(
        tenant(
            &srv,
            &admin,
            Method::GET,
            "/v1/tenants/test-tenant-1/tenant/policy",
            None
        ),
        async {
            blocked_on(&superuser, "%FROM vala.tenant_expiration_defaults WHERE%").await;
            let revision = advanced(&mut writer, tenant_id).await;
            table_expiration::put_tenant_default(&mut writer, Some(horizon))
                .await
                .expect("the default writes");
            writer.commit().await.expect("the write commits");
            revision
        }
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (
            body["revision"].clone(),
            body["document"]["spec"]["resources"]["default_retention"].clone()
        ),
        (json!(revision), json!(horizon)),
        "the tenant read returns the write's revision with its retention"
    );

    let uri = format!("/platform/tenants/{tenant_id}/policy");
    let mut writer = locked(&superuser, tenant_id, "vala.operator_expiration_defaults").await;
    let ((status, body), revision) =
        tokio::join!(platform(&srv, &session, Method::GET, &uri, None), async {
            blocked_on(&superuser, "%LEFT JOIN vala.operator_expiration_defaults%").await;
            let revision = advanced(&mut writer, tenant_id).await;
            sqlx::query("SET LOCAL app.operator = 'on'")
                .execute(&mut **writer.transaction())
                .await
                .expect("the operator session binds");
            table_expiration::replace_operator_retention(
                &mut writer,
                tenant_id,
                Some(horizon),
                &[],
            )
            .await
            .expect("the ceiling writes");
            writer.commit().await.expect("the write commits");
            revision
        });
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (
            body["revision"].clone(),
            body["resources"]["default_retention"].clone()
        ),
        (json!(revision), json!(horizon)),
        "the operator read returns the write's revision with its ceiling"
    );
}

/// The operator read's three statements on a deployment that sells plans wait
/// together at locks they need, so none starts only after another answered.
///
/// # Panics
/// Panics when one statement waits alone or the released read fails.
#[tokio::test]
async fn the_operator_read_is_one_wave() {
    let simulator = wyrd_testing::billing::BillingSimulator::start().expect("the simulator starts");
    let srv = WyrdTestServer::builder()
        .with_billing_for_test(&simulator)
        .with_public_url_for_test(super::SOCIAL_ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let tenant_id = srv.data_tenant_id();
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let uri = format!("/platform/tenants/{tenant_id}/policy");
    let lock = locked(&superuser, tenant_id, "wyrd.tenant_policies").await;
    let ((status, body), ()) =
        tokio::join!(platform(&srv, &session, Method::GET, &uri, None), async {
            blocked_on(&superuser, "%policy.effective_from, t.display_name%").await;
            blocked_on(&superuser, "%LEFT JOIN vala.operator_expiration_defaults%").await;
            lock.commit().await.expect("the table unlocks");
        });
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tenant_id"], tenant_id.to_string());
}

/// A superuser transaction bound to `tenant` holding `table` exclusively, so
/// a statement blocks when it reaches that table.
///
/// # Panics
/// Panics when the transaction or lock fails.
pub(super) async fn locked<'a>(
    pool: &'a PgPool,
    tenant: DataTenantId,
    table: &str,
) -> TenantConn<'a> {
    let mut conn = TenantConn::acquire(pool, tenant)
        .await
        .expect("the writer opens");
    sqlx::query(AssertSqlSafe(format!(
        "LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"
    )))
    .execute(&mut **conn.transaction())
    .await
    .expect("the table locks");
    conn
}

/// Wait until a statement matching `pattern` waits on a lock.
///
/// # Panics
/// Panics when none does within 30 seconds.
pub(super) async fn blocked_on(pool: &PgPool, pattern: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
              WHERE wait_event_type = 'Lock' AND query LIKE $1",
        )
        .bind(pattern)
        .fetch_one(pool)
        .await
        .expect("activity reads");
        if waiting > 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no read reached {pattern}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Advance `tenant`'s policy revision on `conn` and return the new one.
///
/// # Panics
/// Panics when the statement fails or the tenant has no policy.
async fn advanced(conn: &mut TenantConn<'_>, tenant: DataTenantId) -> Uuid {
    advance(conn, tenant)
        .await
        .expect("the revision advances")
        .expect("the tenant has a policy")
        .revision
}

/// A governance patch, a price added and a price retired each advance the
/// policy revision, so a tenant read that already holds the Gateway section
/// when one commits returns the write's revision with its Gateway section,
/// never the old revision with either section.
///
/// # Panics
/// Panics when a write fails, does not advance the revision, or a read
/// mixes revisions.
#[tokio::test]
async fn gateway_section_writes_advance_the_policy_revision() {
    let srv = WyrdTestServer::builder()
        .with_public_url_for_test(super::SOCIAL_ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let tenant_id = srv.data_tenant_id();
    let admin = user(&srv, "gateway-admin", &["admin"]).await;
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let model = json!({"deployment": "openai", "model": "gpt-4o"});
    let writes = [
        (
            Method::PATCH,
            "/v1/tenants/test-tenant-1/admin/gateway/governance-policy",
            json!({"unknown_cost": "reject"}),
        ),
        (
            Method::POST,
            "/v1/tenants/test-tenant-1/admin/gateway/model-prices",
            json!({
                "model": model, "currency": "USD", "effective_at": "2027-01-01T00:00:00Z",
                "rates": [{"dimension": "input_tokens", "unit": "1m_tokens", "price": "3.00"}],
            }),
        ),
        (
            Method::POST,
            "/v1/tenants/test-tenant-1/admin/gateway/model-prices/retire",
            json!({"model": model}),
        ),
    ];

    for (method, uri, body) in writes {
        let (_, before) = tenant(
            &srv,
            &admin,
            Method::GET,
            "/v1/tenants/test-tenant-1/tenant/policy",
            None,
        )
        .await;
        let stall = locked(&superuser, tenant_id, "vala.tenant_expiration_defaults").await;
        let ((status, read), (written, response)) = tokio::join!(
            tenant(
                &srv,
                &admin,
                Method::GET,
                "/v1/tenants/test-tenant-1/tenant/policy",
                None
            ),
            async {
                blocked_on(&superuser, "%FROM vala.tenant_expiration_defaults WHERE%").await;
                let written = tenant(&srv, &admin, method, uri, Some(body)).await;
                stall.commit().await.expect("the stall releases");
                written
            }
        );
        assert!(written.is_success(), "{uri}: {response}");
        assert_eq!(status, StatusCode::OK, "{read}");
        let (_, after) = tenant(
            &srv,
            &admin,
            Method::GET,
            "/v1/tenants/test-tenant-1/tenant/policy",
            None,
        )
        .await;
        assert_ne!(
            after["revision"], before["revision"],
            "{uri} advances the policy revision"
        );
        assert_eq!(
            (&read["revision"], &read["document"]["spec"]["gateway"]),
            (&after["revision"], &after["document"]["spec"]["gateway"]),
            "{uri}: the read returns the write's revision with its Gateway section"
        );
    }
}

/// The tenant and operator policy reads cost the same statements with one
/// retention rule as with fifty: each section is one statement, and the
/// tenant read's revision re-read that proves them coherent is one more.
/// Neither submits a Bifrost query, which a real query shows the same probe
/// would see.
///
/// # Panics
/// Panics when a read fails, its statements differ between sizes or from its
/// budget, a read submits a query, or the probe misses one.
#[tokio::test]
async fn policy_reads_cost_fixed_statements_however_many_rules() {
    use tracing::Instrument as _;
    use wyrd_testing::StatementCapture;

    let capture =
        StatementCapture::installed(&["read_policy", "read_operator_resources", "probe.query"]);
    let srv = WyrdTestServer::builder()
        .with_public_url_for_test(super::SOCIAL_ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let tenant_id = srv.data_tenant_id();
    let admin = user(&srv, "budget-reader", &["admin"]).await;
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let operator_uri = format!("/platform/tenants/{tenant_id}/policy");
    let _ = capture.take_submissions();
    // The answer is an Arrow stream, drained so the query runs to its end.
    async {
        let request = Request::post("/v1/tenants/test-tenant-1/query")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "sql": "SELECT count(*) AS n FROM bifrost.verification.executions" })
                    .to_string(),
            ))
            .expect("request builds");
        let response = srv
            .oneshot_authenticated(&admin, request)
            .await
            .expect("query responds");
        assert_eq!(response.status(), StatusCode::OK);
        axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("query answer drains");
    }
    .instrument(tracing::info_span!("probe.query"))
    .await;
    assert_eq!(capture.take_submissions(), 1, "the probe sees a query");
    let mut counts = Vec::new();
    for (first, last) in [(1, 1), (2, 50)] {
        sqlx::query(
            "WITH t AS (
                 INSERT INTO vala.bifrost_tables (data_tenant_id, table_uid, fqn, fingerprint,
                                                  physical_layout, sub_principal_id, act_principal_id)
                 SELECT $1, uuid_send(gen_random_uuid()), 'bifrost.datasets.rule_' || g,
                        sha256(g::text::bytea), '{}'::jsonb, gen_random_uuid(), gen_random_uuid()
                   FROM generate_series($2::int, $3::int) g
                 RETURNING fqn)
             INSERT INTO vala.table_expiration_policies (data_tenant_id, fqn, horizon_amount, horizon_unit)
             SELECT $1, fqn, 7, 'days' FROM t",
        )
        .bind(tenant_id.as_uuid())
        .bind(first)
        .bind(last)
        .execute(&superuser)
        .await
        .expect("tenant rules seed");
        let mut operator = superuser.begin().await.expect("operator transaction opens");
        sqlx::query("SET LOCAL app.operator = 'on'")
            .execute(&mut *operator)
            .await
            .expect("operator session");
        sqlx::query(
            "INSERT INTO vala.operator_expiration_rules (data_tenant_id, fqn, horizon_amount, horizon_unit)
             SELECT $1, 'bifrost.datasets.rule_' || g, 30, 'days' FROM generate_series($2::int, $3::int) g",
        )
        .bind(tenant_id.as_uuid())
        .bind(first)
        .bind(last)
        .execute(&mut *operator)
        .await
        .expect("operator rules seed");
        operator.commit().await.expect("operator rules commit");

        capture.take();
        let (status, body) = tenant(
            &srv,
            &admin,
            Method::GET,
            "/v1/tenants/test-tenant-1/tenant/policy",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tenant_read = capture.take();
        let (status, body) = platform(&srv, &session, Method::GET, &operator_uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let operator_read = capture.take();
        assert_eq!(capture.take_submissions(), 0, "policy is metadata alone");
        assert_eq!(
            body["resources"]["retention"].as_array().map(Vec::len),
            usize::try_from(last).ok(),
            "every rule is returned"
        );
        counts.push((tenant_read.len(), operator_read.len()));
    }
    assert_eq!(
        counts[0], counts[1],
        "the reads do not grow with rules: {counts:?}"
    );
    // Every statement in each handler span, authorization and COMMIT
    // included; the capture records no BEGIN.
    assert_eq!(counts[0], (7, 3), "each read keeps its statement budget");
}
