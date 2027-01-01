//! The `OpenAI`-compatible model list and Wyrd's capability discovery.
//!
//! [`models`] answers inference clients on the raw-key ingress.
//! [`gateway_capabilities_router`] registers the authenticated Wyrd read that
//! describes what each model accepts.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_gateway::PriceBook;
use wyrd_server_auth::Caller;
use wyrd_server_http::WyrdErrorResponse;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::gateway::openai::{GatewayModel, GatewayModelList, OpenAiErrorEnvelope};
use wyrd_spec::gateway::{
    GatewayCapabilitiesPage, GatewayCapabilitiesQuery, GatewayCapabilitiesSelection,
    GatewayContractError, ModelRef,
};

use super::GatewayResult;
use super::body::openai_error;
use crate::invocation::{GatewayInvocation, invalid_request};
use crate::state::GatewayState;

/// Audited operation name of every capability-discovery decision.
const CAPABILITIES_OPERATION: &str = "gateway.capabilities.list";

#[utoipa::path(
    get,
    path = "/v1/models",
    responses(
        (status = 200, description = "OpenAI model list of the exact `<provider>/<model>` projections configured for the tenant that the caller may invoke", body = GatewayModelList),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, or configuration is unavailable, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `GET /v1/models`: the `OpenAI` model list of exact projections configured
/// for the caller's tenant and visible to the caller.
///
/// Each entry's `owned_by` is its provider; `created` is `0` because the
/// gateway records no provider release time. Failures render as the `OpenAI`
/// error envelope.
#[tracing::instrument(skip_all, fields(operation = "gateway.models.list"))]
pub async fn models(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
) -> Response {
    let listed = match caller {
        Ok(caller) => GatewayInvocation::new(&state).models(&caller).await,
        Err(WyrdErrorResponse(error)) => Err(error),
    };
    match listed {
        Ok(models) => Json(GatewayModelList {
            object: "list".to_owned(),
            data: models
                .iter()
                .map(|model| GatewayModel {
                    id: model.to_string(),
                    object: "model".to_owned(),
                    created: 0,
                    owned_by: model.deployment.as_str().to_owned(),
                })
                .collect(),
        })
        .into_response(),
        Err(error) => openai_error(&error),
    }
}

/// Builds the capability discovery route for the `/v1` group.
///
/// It belongs outside the tenant mount, behind a layer that admits only a
/// Wyrd access token: the caller's verified tenant selects the workspace, and
/// a raw API key is never read here.
pub fn gateway_capabilities_router(state: GatewayState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(gateway_capabilities))
        .with_state(state)
}

#[utoipa::path(
    get,
    path = "/gateway/capabilities",
    params(GatewayCapabilitiesQuery),
    responses(
        (status = 200, description = "Models the caller may invoke and the request features each accepts", body = GatewayCapabilitiesPage),
        (status = 400, description = "Malformed model, cursor or limit, an unknown parameter, or a credential that is not a Wyrd access token (WYRD_GATEWAY_400_INVALID_REQUEST, WYRD_AUTH_400_BAD_TOKEN_FORMAT)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Access token required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 402, description = "The workspace's subscription is unpaid and closed to this caller (WYRD_AUTH_402_SUBSCRIPTION_UNPAID)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "The server is draining, or configuration, subscription or token verification is unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/gateway/capabilities`.
///
/// Lists the models the caller may invoke, ordered by deployment then model,
/// with the request features each accepts. A `model` the caller may not invoke
/// and one that is not configured both answer the same empty page.
///
/// A warm tenant is answered from process memory. A cold one waits for the
/// tenant snapshot, which concurrent requests load once between them. No
/// request opens or queues a managed secret, probes a supplier or changes
/// anything but the audit trail.
///
/// # Cancellation
/// Only the snapshot load awaits, so a request dropped there leaves the load
/// to the requests sharing it and has audited nothing. Nothing after it can
/// be interrupted.
///
/// # Errors
/// Returns `GatewayInvalidRequest` for a malformed query, and authentication
/// or configuration-availability errors. Retrying is always safe: a repeated
/// request reads again and audits its own decisions.
#[tracing::instrument(skip_all, fields(operation = CAPABILITIES_OPERATION))]
pub async fn gateway_capabilities(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<GatewayCapabilitiesQuery>, QueryRejection>,
) -> GatewayResult<Json<GatewayCapabilitiesPage>> {
    let Query(query) = query.map_err(|_| {
        invalid_request(GatewayContractError::new(
            "query",
            "must be model, cursor and limit parameters",
        ))
    })?;
    let selection = query.try_into().map_err(invalid_request)?;
    Ok(Json(capabilities_page(&state, &caller, &selection).await?))
}

/// Describes the models of `selection` that `caller` may invoke.
///
/// Candidates are the exact models deployments list, or only the filtered
/// address when its deployment permits it; an open deployment lists none, and
/// a built-in provider this release only reads is never a candidate. Each
/// candidate is authorized and audited as [`GatewayInvocation::models`] does,
/// until one model past the page is visible, so the cursor is always an
/// address the caller already received. Everything is read from the tenant
/// snapshot and the active price catalog in process memory; the snapshot is
/// loaded as [`GatewaySnapshots::metadata`](crate::snapshots::GatewaySnapshots::metadata) does, so no managed secret is
/// prepared for a model the caller may or may not reach.
///
/// Each page audits exactly the candidates it judged, not the whole
/// inventory: those up to and including the first visible model past the
/// page, which the next page judges and audits again. A client therefore owes
/// one request per cursor to see every model, and a listing abandoned midway
/// leaves the decisions of the pages it read.
///
/// # Cancellation
/// The snapshot load is the only await and precedes every decision, so a
/// dropped call has staged either no audit record or all of its page's.
///
/// # Errors
/// Returns `ServiceUnavailable` while the server drains or when the tenant
/// snapshot cannot be loaded, before any decision is audited. The caller may
/// retry it unchanged.
async fn capabilities_page(
    state: &GatewayState,
    caller: &Caller,
    selection: &GatewayCapabilitiesSelection,
) -> Result<GatewayCapabilitiesPage, WyrdError> {
    let gateway = GatewayInvocation::new(state);
    gateway.refuse_draining()?;
    let snapshot = state
        .gateway
        .snapshots()
        .metadata(
            state.postgres.wyrd(),
            state.gateway.config(),
            caller.data_tenant_id,
        )
        .await?;
    let candidates: BTreeSet<ModelRef> = match &selection.model {
        Some(model) => snapshot
            .deployment(&model.deployment)
            .filter(|deployment| deployment.adapter.enabled() && deployment.permits(&model.model))
            .map(|_| model.clone())
            .into_iter()
            .collect(),
        None => snapshot.inventory(),
    };
    let mut visible = candidates
        .into_iter()
        .filter(|model| selection.after.as_ref().is_none_or(|after| model > after))
        .filter(|model| {
            gateway
                .decide(caller, CAPABILITIES_OPERATION, model, &snapshot)
                .is_ok()
        });
    let models: Vec<ModelRef> = visible.by_ref().take(selection.limit()).collect();
    let next_cursor = visible
        .next()
        .and_then(|_| models.last())
        .map(ToString::to_string);
    let catalog = state.gateway.catalogs().active();
    let prices = PriceBook::new(
        &snapshot.governance,
        &snapshot.deployments,
        catalog.as_deref(),
    );
    let now = Utc::now();
    Ok(GatewayCapabilitiesPage {
        items: models
            .iter()
            .filter_map(|model| {
                let deployment = snapshot.deployment(&model.deployment)?;
                Some(deployment.capabilities(&model.model, prices.disclosed(model, now)))
            })
            .collect(),
        next_cursor,
    })
}

#[cfg(test)]
mod pg_tests {
    use std::sync::Arc;

    use serde_json::{Value, json};
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json as SqlJson;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_dev_fixtures::statements::StatementCapture;
    use wyrd_gateway::GatewayCredentialSource;
    use wyrd_server_http::HttpCaller;
    use wyrd_spec::gateway::GatewayRates;

    use super::*;
    use crate::GatewayAdministration;
    use crate::pg_administration_tests::{test_state, with_kms};
    use crate::pg_gateway_support::{
        admin, audit_decisions, drain_gateway, invoker, model_access, open_access,
    };

    /// Stores a keyless deployment `name` using `adapter`; `models` is its
    /// allowlist, or null for an open one.
    ///
    /// # Panics
    /// Panics when the document does not decode or store.
    async fn deploy(state: &GatewayState, caller: &Caller, name: &str, models: Value) {
        let deployment = json!({
            "name": name, "auth": "none", "models": models,
            "adapter": {"openai_compatible": {"base_url": "https://acme.example/v1"}},
        });
        GatewayAdministration::new(state)
            .put_deployment(
                caller,
                &name.parse().expect("name"),
                serde_json::from_value(deployment).expect("deployment decodes"),
            )
            .await
            .expect("deployment stores");
    }

    /// Reads one page through the handler, returning its refusal's HTTP
    /// status and code.
    ///
    /// # Errors
    /// Returns the handler's refusal.
    async fn page(
        state: &GatewayState,
        caller: &Caller,
        query: Value,
    ) -> Result<GatewayCapabilitiesPage, WyrdError> {
        gateway_capabilities(
            State(state.clone()),
            HttpCaller(caller.clone()),
            Ok(Query(serde_json::from_value(query).expect("query"))),
        )
        .await
        .map(|Json(page)| page)
        .map_err(|WyrdErrorResponse(error)| error)
    }

    /// The addresses `page` lists.
    fn addresses(page: &GatewayCapabilitiesPage) -> Vec<&str> {
        page.items
            .iter()
            .map(|item| item.address.as_str())
            .collect()
    }

    /// Pages hold only invokable models in address order, their cursors name
    /// only returned addresses, a later page sees a revoked grant, and a
    /// tenant price and every denied or upstream name are withheld.
    ///
    /// # Panics
    /// Panics when the fixture fails or a page differs.
    #[tokio::test]
    async fn gateway_capabilities_disclose_only_invokable_models() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = test_state(&fixture).await;
        let admin = admin(tenant);
        deploy(&state, &admin, "dep-b", json!(["one", "secret", "two"])).await;
        deploy(&state, &admin, "dep-a", json!(["last", "hidden"])).await;
        GatewayAdministration::new(&state)
            .put_governance(
                &admin,
                serde_json::from_value(json!({"limits": [], "budgets": [], "unknown_cost": "allow_unpriced", "pricing": [{
                    "model": {"deployment": "dep-b", "model": "one"}, "version": "negotiated-v1",
                    "currency": "USD", "effective_at": "2020-01-01T00:00:00Z", "active": true,
                    "rates": [{"dimension": "input_tokens", "unit": "1m_tokens", "price": "1.25"}],
                }]}))
                .expect("governance decodes"),
            )
            .await
            .expect("governance stores");

        let granted = ["dep-a/last", "dep-b/one", "dep-b/two"].map(model_access);
        let caller = invoker(tenant, 7, granted);
        let first = page(&state, &caller, json!({"limit": 1}))
            .await
            .expect("page");
        assert_eq!(addresses(&first), ["dep-a/last"]);
        assert_eq!(first.next_cursor.as_deref(), Some("dep-a/last"));
        let rest = page(&state, &caller, json!({"limit": 2, "cursor": "dep-a/last"}))
            .await
            .expect("page");
        assert_eq!(addresses(&rest), ["dep-b/one", "dep-b/two"]);
        assert_eq!(
            rest.next_cursor, None,
            "a denied model never earns a cursor"
        );
        assert_eq!(
            rest.items
                .iter()
                .map(|item| &item.rates)
                .collect::<Vec<_>>(),
            [&GatewayRates::WorkspacePrivate, &GatewayRates::Unknown]
        );
        let shown = serde_json::to_string(&(&first, &rest)).expect("serializes");
        for private in ["secret", "hidden", "acme.example", "1.25", "negotiated"] {
            assert!(!shown.contains(private), "{private} is private: {shown}");
        }

        let revoked = invoker(tenant, 7, [model_access("dep-b/one")]);
        let rest = page(&state, &revoked, json!({"cursor": "dep-a/last"}))
            .await
            .expect("page");
        assert_eq!(addresses(&rest), ["dep-b/one"], "each page is authorized");
    }

    /// A page holds 50 models unless asked for fewer or up to 100, and
    /// following its cursor yields every model once, in order.
    ///
    /// # Panics
    /// Panics when the fixture fails or a page's size or order differs.
    #[tokio::test]
    async fn gateway_capabilities_page_by_fifty_up_to_a_hundred() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = test_state(&fixture).await;
        let models: Vec<String> = (0..120).map(|n| format!("m-{n:03}")).collect();
        deploy(&state, &admin(tenant), "wide", json!(models)).await;
        let caller = invoker(tenant, 7, [open_access()]);
        for (limit, sizes) in [(None, vec![50, 50, 20]), (Some(100), vec![100, 20])] {
            let (mut seen, mut held, mut cursor) = (Vec::new(), Vec::new(), None);
            loop {
                let read = page(&state, &caller, json!({"limit": limit, "cursor": cursor}))
                    .await
                    .expect("page");
                held.push(read.items.len());
                seen.extend(read.items.into_iter().map(|item| item.address));
                cursor = read.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            assert_eq!(held, sizes);
            let every: Vec<String> = models.iter().map(|m| format!("wide/{m}")).collect();
            assert_eq!(seen, every);
        }
    }

    /// A filter answers one permitted address: a denied, unlisted or unknown
    /// one gets the same empty page, and an open deployment is described only
    /// when asked for exactly. A malformed query or a draining server is
    /// refused, and every decision is audited.
    ///
    /// # Panics
    /// Panics when the fixture fails or a page, refusal or decision differs.
    #[tokio::test]
    async fn gateway_capabilities_filter_refuse_and_audit() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (state, scribe) =
            crate::state::test_support::attach_recording_scribe(test_state(&fixture).await);
        let admin = admin(tenant);
        deploy(&state, &admin, "dep-b", json!(["one", "secret"])).await;
        deploy(&state, &admin, "open", Value::Null).await;
        let caller = invoker(tenant, 7, [model_access("dep-b/one")]);
        let shown = page(&state, &caller, json!({"model": "dep-b/one"})).await;
        assert_eq!(addresses(&shown.expect("page")), ["dep-b/one"]);

        let empty = GatewayCapabilitiesPage {
            items: Vec::new(),
            next_cursor: None,
        };
        for hidden in ["dep-b/secret", "dep-b/absent", "nowhere/one", "open/any"] {
            let filtered = page(&state, &caller, json!({"model": hidden})).await;
            assert_eq!(filtered.expect("page"), empty, "{hidden}");
        }
        let everywhere = invoker(tenant, 8, [open_access()]);
        let listed = page(&state, &everywhere, json!({})).await.expect("page");
        assert_eq!(listed.items.len(), 2, "an open deployment has no inventory");
        let exact = page(&state, &everywhere, json!({"model": "open/any/native"}))
            .await
            .expect("page");
        assert_eq!(addresses(&exact), ["open/any/native"]);
        assert_eq!(exact.items[0].revision, None);
        assert!(
            exact.items[0]
                .operations
                .iter()
                .all(|o| o.verified.is_empty())
        );

        for (query, field) in [
            (json!({"model": "unqualified"}), "model"),
            (json!({"cursor": "unqualified"}), "cursor"),
            (json!({"limit": 101}), "limit"),
        ] {
            let refused = page(&state, &caller, query).await;
            assert!(
                matches!(&refused, Err(WyrdError::GatewayInvalidRequest { details, .. })
                    if details["field"] == field),
                "{field}: {refused:?}"
            );
        }

        drain_gateway(&state).await;
        let decisions: Vec<String> = audit_decisions(&scribe, tenant)
            .into_iter()
            .filter(|(operation, _)| operation == CAPABILITIES_OPERATION)
            .map(|(_, outcome)| outcome)
            .collect();
        let expected = [
            "allowed", "denied", "denied", "allowed", "allowed", "allowed",
        ];
        assert_eq!(decisions, expected, "one decision for each judged model");

        state.shutdown_token.cancel();
        assert!(matches!(
            page(&state, &caller, json!({})).await,
            Err(WyrdError::ServiceUnavailable { .. })
        ));
    }

    /// A warm page issues no SQL and concurrent cold pages share one snapshot
    /// load, with the same statements at one and at fifty models beside as
    /// many denied ones; a page during an invalidation still issues none.
    ///
    /// # Panics
    /// Panics when the fixture fails or a page issues other statements.
    #[tokio::test]
    async fn gateway_capabilities_read_memory_at_any_size() {
        let capture = StatementCapture::installed(&["gateway_capabilities"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        // No reload worker runs, so only the pages can load the snapshot.
        let state = test_state(&fixture).await;
        let snapshots = state.gateway.snapshots();
        let admin = admin(tenant);
        let caller = invoker(
            tenant,
            7,
            (0..50).map(|n| model_access(&format!("dep-{n:02}/shown"))),
        );
        let mut cold = Vec::new();
        for size in [1, 50] {
            for n in 0..size {
                deploy(
                    &state,
                    &admin,
                    &format!("dep-{n:02}"),
                    json!(["denied", "shown"]),
                )
                .await;
            }
            snapshots.reset(true);
            page(&state, &caller, json!({})).await.expect("warms");
            capture.take();
            let warm = page(&state, &caller, json!({})).await.expect("page");
            assert_eq!(warm.items.len(), size);
            assert_eq!(
                capture.take(),
                Vec::new(),
                "a warm page of {size} reads memory"
            );

            snapshots.invalidate(&tenant.as_uuid().to_string());
            page(&state, &caller, json!({})).await.expect("page");
            assert_eq!(
                capture.take(),
                Vec::new(),
                "an owed reload is not waited on"
            );

            snapshots.reset(true);
            let pages = (0..8).map(|_| page(&state, &caller, json!({})));
            for read in futures_util::future::join_all(pages).await {
                assert_eq!(read.expect("page").items.len(), size);
            }
            let read: Vec<String> = capture.take().into_iter().map(|(_, sql)| sql).collect();
            let loads = read
                .iter()
                .filter(|sql| sql.contains("gateway_provider_deployments"))
                .count();
            assert_eq!(loads, 1, "eight cold pages share one load: {read:?}");
            cold.push(read);
        }
        assert_eq!(cold[0], cold[1], "a load does not grow with the models");
    }

    /// Cold pages open no managed secret with a key service this process could
    /// answer itself, not even a granted model's; the calls that follow share
    /// the same snapshot and find every secret opened.
    ///
    /// # Panics
    /// Panics when the fixture fails, a page opens a secret, or a call reloads
    /// the snapshot or finds a secret unopened.
    #[tokio::test]
    async fn gateway_capabilities_leave_managed_secrets_sealed() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let kms = crate::state::test_support::seeded_kms(1, &[]);
        let state = with_kms(test_state(&fixture).await, &fixture, &kms);
        let (admin, gateway) = (admin(tenant), GatewayAdministration::new(&state));
        for name in ["denied", "granted"] {
            let credential = json!({"name": name, "provider": "openai",
                "source": {"managed_secret": {"secret": "sk-managed"}}});
            gateway
                .put_credential(
                    &admin,
                    &name.parse().expect("name"),
                    serde_json::from_value(credential).expect("credential decodes"),
                )
                .await
                .expect("credential stores");
            deploy(&state, &admin, name, json!(["m"])).await;
        }
        let snapshots = state.gateway.snapshots();
        snapshots.reset(true);

        let caller = invoker(tenant, 7, [model_access("granted/m")]);
        let pages = (0..8).map(|_| page(&state, &caller, json!({})));
        for read in futures_util::future::join_all(pages).await {
            assert_eq!(addresses(&read.expect("page")), ["granted/m"]);
        }
        let shared = snapshots.cached(tenant).expect("the pages cached it");
        let opened = || -> Vec<bool> {
            shared
                .credentials
                .iter()
                .map(|credential| match &credential.source {
                    GatewayCredentialSource::ManagedSecret { secret } => {
                        secret.result().is_some_and(|opened| opened.is_ok())
                    }
                    other => panic!("a managed credential loads as {other:?}"),
                })
                .collect()
        };
        assert_eq!(opened(), [false, false], "a page opened a secret");

        let calls = (0..8).map(|_| gateway.snapshot(tenant));
        for called in futures_util::future::join_all(calls).await {
            assert!(Arc::ptr_eq(&called.expect("snapshot"), &shared));
        }
        assert_eq!(opened(), [true, true]);
    }

    /// The snapshot load a cold page waits on makes every one of its table
    /// reads, each policy read included, by an index and in index
    /// order, however many rows other tenants hold.
    ///
    /// # Panics
    /// Panics when the fixture fails, the load is not captured, or its plan
    /// scans a table, sorts, or omits a table.
    #[tokio::test]
    async fn gateway_capabilities_cold_load_uses_indexes() {
        let capture = StatementCapture::installed(&["gateway_capabilities"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let neighbor = fixture
            .seed_additional_tenant("capabilities-neighbor")
            .await
            .expect("neighbor seeds");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        for (owner, rows) in [(tenant, 50), (neighbor, 20_000)] {
            for seed in [
                "INSERT INTO wyrd.gateway_provider_credentials (data_tenant_id, name, provider, source, state)
                 SELECT $1, 'cred-' || g, 'openai', '{}', 'active' FROM generate_series(1, $2) AS g",
                "INSERT INTO wyrd.gateway_provider_deployments (data_tenant_id, name, deployment)
                 SELECT $1, 'dep-' || g, jsonb_build_object('name', 'dep-' || g) FROM generate_series(1, $2) AS g",
                "INSERT INTO wyrd.gateway_model_pricing
                     (data_tenant_id, deployment, model, version, effective_at, active, entry)
                 SELECT $1, 'dep-' || g, 'm', 'v1', now(), true, '{}' FROM generate_series(1, $2) AS g",
            ] {
                sqlx::query(seed)
                    .bind(owner.as_uuid())
                    .bind(rows)
                    .execute(&superuser)
                    .await
                    .expect("rows seed");
            }
        }
        // A tenant holds one policy row, so only more tenants grow that table.
        sqlx::raw_sql(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT gen_random_uuid(), 'policy-' || g, 'policy-' || g, 'active'
               FROM generate_series(1, 20000) AS g;
             INSERT INTO wyrd.gateway_policies (data_tenant_id, fallback, governance, capture)
             SELECT data_tenant_id, '{}', '{}', '{}' FROM platform.tenants;
             ANALYZE wyrd.gateway_provider_credentials; ANALYZE wyrd.gateway_provider_deployments;
             ANALYZE wyrd.gateway_model_pricing; ANALYZE wyrd.gateway_policies",
        )
        .execute(&superuser)
        .await
        .expect("statistics refresh");

        // The seeded documents are placeholders, so the load is captured from
        // the page's own statement and only its plan is read.
        let state = test_state(&fixture).await;
        let _ = page(&state, &invoker(tenant, 7, []), json!({})).await;
        let load = capture.take_touching(&["gateway_provider_deployments"]);
        let (_, sql) = load.first().expect("the cold page loads the snapshot");
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let (SqlJson(plan),): (SqlJson<Value>,) =
            sqlx::query_as(AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {sql}")))
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("load explains");
        let mut nodes = vec![&plan[0]["Plan"]];
        let mut indexed = BTreeSet::new();
        while let Some(node) = nodes.pop() {
            let kind = node["Node Type"].as_str().unwrap_or_default();
            assert!(!kind.contains("Sort"), "the load sorts: {plan}");
            if let Some(table) = node["Relation Name"].as_str() {
                assert!(
                    kind.starts_with("Index"),
                    "{table} is read by {kind}: {plan}"
                );
                indexed.insert(table);
            }
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        let tables = BTreeSet::from([
            "gateway_model_pricing",
            "gateway_policies",
            "gateway_provider_credentials",
            "gateway_provider_deployments",
        ]);
        assert_eq!(indexed, tables, "every table is explained: {plan}");
    }
}
