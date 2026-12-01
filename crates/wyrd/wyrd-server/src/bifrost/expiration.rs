//! Tenant administration of Bifrost table retention.
//!
//! A tenant admin reads which of the tenant's tables can expire, stores the
//! tenant default retention, and sets an exact rule (a horizon or an explicit
//! retain) or clears it to inherit on the tables the tenant owns. Each
//! table's declaration, from the Redux table-definition owner, decides what a
//! rule may do; rules and the default are tenant-qualified durable state in
//! Vala Postgres, read by Forge's background maintenance pass. No handler
//! here touches table data: a change takes effect on the next pass.
//!
//! Retention is part of the tenant resource policy, so every write also
//! advances the tenant's policy revision
//! ([`crate::components::tenant_policy::advance_revision`]). The two stores
//! cannot share a transaction: the revision's row lock is taken before the
//! Vala write and committed after it, so concurrent policy writers serialize,
//! and a Wyrd commit failing after the Vala commit leaves the rule stored
//! with the previous revision until the next policy change.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use chrono::Utc;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::tables::{QueryProfilesTable, builtin_tables, table_expiration};
use vala_sql::queries::table_expiration as policies;
use wyrd_runtime::Permission;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::expiration::{
    ExpirationDeclaration, ExpirationHorizon, PutTableExpirationRequest,
    TABLE_EXPIRATION_CURSOR_MAX_BYTES, TABLE_EXPIRATION_PAGE_DEFAULT, TABLE_EXPIRATION_PAGE_MAX,
    TableExpirationList, TableExpirationListQuery, TableExpirationView, TenantDefaultRetention,
    TenantRetention,
};

use crate::AppState;
use crate::audit;
use crate::bifrost::convert;
use crate::components::auth::Caller;
use crate::components::tenant_policy::advance_revision;
use crate::http::error::WyrdErrorResponse;

/// Expiration policy routes for the `/v1` Bifrost group.
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list))
        .routes(routes!(get_default, put_default))
        .routes(routes!(get, put, clear))
}

/// Maps a policy-store failure to the public catalog-unavailable refusal.
///
/// The detail is fixed so SQL text never reaches a client; the cause is
/// logged with the operation that hit it.
fn store_unavailable(operation: &'static str, error: &vala_sql::SqlError) -> WyrdError {
    tracing::warn!(operation, error = %error, "table expiration policy store failed");
    BifrostError::CatalogUnreachable {
        detail: "the table expiration policy store is unavailable".to_owned(),
    }
    .into()
}

/// The declaration a view reports for `table`: its own, except query
/// history, whose deployment-owned horizon is this deployment's configured
/// history window, the one Forge expires it by.
fn declaration(state: &AppState, table: &TableRef) -> ExpirationDeclaration {
    if QueryProfilesTable::is(table) {
        let days = state.settings.query_profile_retention.as_secs() / 86_400;
        ExpirationDeclaration::Deployment {
            horizon: ExpirationHorizon::days(u32::try_from(days).unwrap_or(u32::MAX)),
        }
    } else {
        table_expiration(table.namespace, &table.name)
    }
}

/// The built-in tables whose declaration, as this deployment reports it, lets
/// them expire. Caller-registered tables live under `bifrost.datasets` and
/// are always tenant-owned, so they need no list.
fn expirable_builtins(state: &AppState) -> Vec<String> {
    builtin_tables()
        .iter()
        .filter_map(|definition| {
            let table = TableRef::parse_fqn(&format!(
                "bifrost.{}.{}",
                definition.namespace, definition.name
            ))?;
            (declaration(state, &table) != ExpirationDeclaration::Retained).then(|| table.fqn())
        })
        .collect()
}

/// A malformed listing query as a validation refusal naming its field.
fn invalid_query(message: &str, field: &str) -> WyrdError {
    WyrdError::Validation {
        message: message.to_owned(),
        details: serde_json::json!({ "field": field }),
    }
}

/// Resolves a path's namespace and name to one table reference and its
/// fully-qualified name, validated by the Bifrost table-name owner.
///
/// # Errors
///
/// Returns `WYRD_SPEC_400_VALIDATION` for a namespace Bifrost does not serve
/// or a name that is not a safe Bifrost table name.
fn table_of(namespace: &str, name: &str) -> Result<(TableRef, String), WyrdError> {
    let fqn = TableRef::new(convert::namespace_from_wire(namespace)?, name).fqn();
    let table = TableRef::parse_fqn(&fqn).ok_or_else(|| WyrdError::Validation {
        message: "the table name is not a valid Bifrost table name".to_owned(),
        details: serde_json::json!({ "field": "name" }),
    })?;
    Ok((table, fqn))
}

#[utoipa::path(
    get,
    path = "/bifrost/expiration",
    params(TableExpirationListQuery),
    responses(
        (status = 200, description = "One page of the expirable tables the tenant has registered, \
          ordered by name, with each policy and the horizon Forge enforces now", body = TableExpirationList),
        (status = 400, description = "The limit is outside 1–200 or the cursor is malformed \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not read expiration policies \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "The policy store is unreachable, or no verifier is \
          configured for the access token (WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Lists one page of the expirable tables the tenant has registered.
///
/// Requires `table_expiration:read`. One tenant-scoped statement reads at
/// most `limit + 1` eligible registrations after the cursor with their
/// stored rules, and one more reads the tenant default; retained tables
/// never reach the page. `next_cursor` is
/// the last listed name when more remain.
///
/// # Errors
///
/// Returns the permission refusal, `WYRD_SPEC_400_VALIDATION` for a limit
/// outside 1–200 or a malformed cursor, or
/// `WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE`.
#[tracing::instrument(name = "bifrost.expiration.list", level = "debug", skip_all)]
pub(crate) async fn list(
    State(state): State<AppState>,
    caller: Caller,
    query: Result<Query<TableExpirationListQuery>, QueryRejection>,
) -> Result<Json<TableExpirationList>, WyrdErrorResponse> {
    audit::authorize(
        &state,
        &caller,
        &Permission::table_expiration_read(),
        "bifrost.expiration.list",
        "bifrost.expiration",
    )?;
    let Query(query) = query.map_err(|rejection| WyrdError::Validation {
        message: "the expiration listing query is malformed".to_owned(),
        details: serde_json::json!({ "query": rejection.body_text() }),
    })?;
    let limit = query.limit.unwrap_or(TABLE_EXPIRATION_PAGE_DEFAULT);
    if !(1..=TABLE_EXPIRATION_PAGE_MAX).contains(&limit) {
        return Err(invalid_query("limit must be between 1 and 200", "limit").into());
    }
    let after = match query.cursor {
        Some(cursor) if cursor.is_empty() || cursor.len() > TABLE_EXPIRATION_CURSOR_MAX_BYTES => {
            return Err(
                invalid_query("cursor is not a continuation of this listing", "cursor").into(),
            );
        }
        cursor => cursor.unwrap_or_default(),
    };
    let mut rows = {
        let mut conn = state
            .postgres
            .vala()
            .tenant_conn(caller.data_tenant_id)
            .await
            .map_err(|error| store_unavailable("list", &error))?;
        policies::list_expirable_page(
            &mut conn,
            &expirable_builtins(&state),
            &format!("{}.", BifrostNamespace::Datasets.as_str()),
            &after,
            i64::from(limit) + 1,
        )
        .await
        .map_err(|error| store_unavailable("list", &error))?
    };
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let next_cursor = rows.last().filter(|_| more).map(|last| last.fqn.clone());
    let now = Utc::now();
    let tables = rows
        .into_iter()
        .filter_map(|row| {
            let table = TableRef::parse_fqn(&row.fqn)?;
            TableExpirationView::project(
                table.namespace.as_str(),
                &table.name,
                declaration(&state, &table),
                row.policy,
                row.inherited,
                now,
            )
        })
        .collect();
    Ok(Json(TableExpirationList {
        tables,
        next_cursor,
    }))
}

#[utoipa::path(
    get,
    path = "/bifrost/tables/{namespace}/{name}/expiration",
    params(
        ("namespace" = String, Path, description = "Table namespace"),
        ("name" = String, Path, description = "Table name")
    ),
    responses(
        (status = 200, description = "The table's expiration declaration, policy and effective \
          horizon", body = TableExpirationView),
        (status = 400, description = "The namespace is not one Bifrost serves, or the table is \
          retained and has no expiration (WYRD_SPEC_400_VALIDATION, \
          WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not read expiration policies \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "The tenant has no registered table of that name \
          (WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "The policy store is unreachable, or no verifier is \
          configured for the access token (WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Reads one table's expiration view.
///
/// Requires `table_expiration:read`.
///
/// # Errors
///
/// Returns the permission refusal, `WYRD_SPEC_400_VALIDATION`,
/// `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND`,
/// `WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED` or
/// `WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE`.
#[tracing::instrument(
    name = "bifrost.expiration.get",
    level = "debug",
    skip_all,
    fields(namespace = %namespace, table = %name)
)]
pub(crate) async fn get(
    State(state): State<AppState>,
    caller: Caller,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<TableExpirationView>, WyrdErrorResponse> {
    let fqn = format!("{namespace}.{name}");
    audit::authorize(
        &state,
        &caller,
        &Permission::table_expiration_read(),
        "bifrost.expiration.get",
        &fqn,
    )?;
    let (table, fqn) = table_of(&namespace, &name)?;
    let mut conn = state
        .postgres
        .vala()
        .tenant_conn(caller.data_tenant_id)
        .await
        .map_err(|error| store_unavailable("get", &error))?;
    let registered = policies::get_registered(&mut conn, &fqn)
        .await
        .map_err(|error| store_unavailable("get", &error))?
        .ok_or_else(|| WyrdError::from(BifrostError::TableNotFound { table: fqn.clone() }))?;
    drop(conn);
    view(
        &state,
        &table,
        &fqn,
        registered.policy,
        registered.inherited,
    )
    .map(Json)
}

#[utoipa::path(
    put,
    path = "/bifrost/tables/{namespace}/{name}/expiration",
    params(
        ("namespace" = String, Path, description = "Table namespace"),
        ("name" = String, Path, description = "Table name")
    ),
    request_body = PutTableExpirationRequest,
    responses(
        (status = 200, description = "The stored rule and the horizon Forge enforces from its \
          next maintenance pass", body = TableExpirationView),
        (status = 400, description = "The body does not decode, the namespace is not one Bifrost \
          serves, the table is retained, the amount is out of range, or the horizon is shorter \
          than the table's minimum (WYRD_SPEC_400_VALIDATION, \
          WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED, WYRD_VALA_400_EXPIRATION_HORIZON_INVALID, \
          WYRD_VALA_400_EXPIRATION_BELOW_MINIMUM)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not change expiration policies, or the \
          table's horizon is deployment-owned (WYRD_PERMISSION_403_DENIED_RBAC, \
          WYRD_VALA_403_EXPIRATION_DEPLOYMENT_OWNED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "The tenant has no registered table of that name \
          (WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "The policy store is unreachable, or no verifier is \
          configured for the access token (WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Sets one tenant-owned table's exact retention rule: a horizon, or
/// `null` to retain every partition regardless of the tenant default.
///
/// Requires `table_expiration:write`. The declaration checks the rule, the
/// tenant's policy revision advances, then one statement locks the table's
/// registration and stores the rule in the tenant transaction. Nothing is
/// deleted here; Forge applies the rule on its next background pass.
///
/// # Errors
///
/// Returns the permission refusal, `WYRD_SPEC_400_VALIDATION`,
/// `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND`, the declaration's
/// `WYRD_VALA_400_EXPIRATION_*` / `WYRD_VALA_403_EXPIRATION_DEPLOYMENT_OWNED`
/// refusal, or `WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE`.
#[tracing::instrument(
    name = "bifrost.expiration.put",
    level = "debug",
    skip_all,
    fields(namespace = %namespace, table = %name)
)]
pub(crate) async fn put(
    State(state): State<AppState>,
    caller: Caller,
    Path((namespace, name)): Path<(String, String)>,
    body: Result<Json<PutTableExpirationRequest>, JsonRejection>,
) -> Result<Json<TableExpirationView>, WyrdErrorResponse> {
    let fqn = format!("{namespace}.{name}");
    audit::authorize(
        &state,
        &caller,
        &Permission::table_expiration_write(),
        "bifrost.expiration.put",
        &fqn,
    )?;
    let Json(body) = body.map_err(|rejection| WyrdError::Validation {
        message: "the body does not decode as a PutTableExpirationRequest".to_owned(),
        details: serde_json::json!({ "field": "body", "reason": rejection.body_text() }),
    })?;
    let (table, fqn) = table_of(&namespace, &name)?;
    let mut conn = state
        .postgres
        .vala()
        .tenant_conn(caller.data_tenant_id)
        .await
        .map_err(|error| store_unavailable("put", &error))?;
    if let Err(refusal) = table_expiration(table.namespace, &table.name).check_tenant_write(
        &fqn,
        body.horizon,
        Utc::now(),
    ) {
        return Err(refused(&mut conn, "put", &fqn, refusal).await);
    }
    let revision = advance_revision(&state.postgres, caller.data_tenant_id).await?;
    let policy = policies::put(&mut conn, &fqn, body.horizon)
        .await
        .map_err(|error| store_unavailable("put", &error))?
        .ok_or_else(|| WyrdError::from(BifrostError::TableNotFound { table: fqn.clone() }))?;
    let inherited = policies::stored_retention(&mut conn, &fqn)
        .await
        .map_err(|error| store_unavailable("put", &error))?;
    conn.commit()
        .await
        .map_err(|error| store_unavailable("put", &error))?;
    revision.commit().await?;
    view(&state, &table, &fqn, Some(policy), inherited).map(Json)
}

#[utoipa::path(
    delete,
    path = "/bifrost/tables/{namespace}/{name}/expiration",
    params(
        ("namespace" = String, Path, description = "Table namespace"),
        ("name" = String, Path, description = "Table name")
    ),
    responses(
        (status = 200, description = "The table without a rule: the tenant default, else its \
          declared default, if any, is what Forge enforces from its next pass", body = TableExpirationView),
        (status = 400, description = "The namespace is not one Bifrost serves, or the table is \
          retained (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED)",
         body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not change expiration policies, or the \
          table's horizon is deployment-owned (WYRD_PERMISSION_403_DENIED_RBAC, \
          WYRD_VALA_403_EXPIRATION_DEPLOYMENT_OWNED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "The tenant has no registered table of that name \
          (WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "The policy store is unreachable, or no verifier is \
          configured for the access token (WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE, \
          WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Clears one tenant-owned table's exact rule, so it inherits the tenant
/// default retention, else its declared default.
///
/// Requires `table_expiration:write`. The declaration checks the clear, the
/// tenant's policy revision advances, then one statement locks the table's
/// registration and removes its rule. Clearing a table that stores no rule
/// succeeds and changes nothing.
///
/// # Errors
///
/// Returns the permission refusal, `WYRD_SPEC_400_VALIDATION`,
/// `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND`,
/// `WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED`,
/// `WYRD_VALA_403_EXPIRATION_DEPLOYMENT_OWNED` or
/// `WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE`.
#[tracing::instrument(
    name = "bifrost.expiration.clear",
    level = "debug",
    skip_all,
    fields(namespace = %namespace, table = %name)
)]
pub(crate) async fn clear(
    State(state): State<AppState>,
    caller: Caller,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<TableExpirationView>, WyrdErrorResponse> {
    let fqn = format!("{namespace}.{name}");
    audit::authorize(
        &state,
        &caller,
        &Permission::table_expiration_write(),
        "bifrost.expiration.clear",
        &fqn,
    )?;
    let (table, fqn) = table_of(&namespace, &name)?;
    let mut conn = state
        .postgres
        .vala()
        .tenant_conn(caller.data_tenant_id)
        .await
        .map_err(|error| store_unavailable("clear", &error))?;
    if let Err(refusal) = table_expiration(table.namespace, &table.name).check_tenant_clear(&fqn) {
        return Err(refused(&mut conn, "clear", &fqn, refusal).await);
    }
    let revision = advance_revision(&state.postgres, caller.data_tenant_id).await?;
    if !policies::clear(&mut conn, &fqn)
        .await
        .map_err(|error| store_unavailable("clear", &error))?
    {
        return Err(WyrdError::from(BifrostError::TableNotFound { table: fqn }).into());
    }
    let inherited = policies::stored_retention(&mut conn, &fqn)
        .await
        .map_err(|error| store_unavailable("clear", &error))?;
    conn.commit()
        .await
        .map_err(|error| store_unavailable("clear", &error))?;
    revision.commit().await?;
    view(&state, &table, &fqn, None, inherited).map(Json)
}

#[utoipa::path(
    get,
    path = "/bifrost/expiration/default",
    responses(
        (status = 200, description = "The tenant default retention", body = TenantDefaultRetention),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not read expiration policies \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "The policy store is unreachable \
          (WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Reads the tenant default retention.
///
/// Requires `table_expiration:read`; one tenant-scoped statement.
///
/// # Errors
///
/// Returns the permission refusal or
/// `WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE`.
#[tracing::instrument(name = "bifrost.expiration.default.get", level = "debug", skip_all)]
pub(crate) async fn get_default(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<TenantDefaultRetention>, WyrdErrorResponse> {
    audit::authorize(
        &state,
        &caller,
        &Permission::table_expiration_read(),
        "bifrost.expiration.default.get",
        "bifrost.expiration",
    )?;
    let mut conn = state
        .postgres
        .vala()
        .tenant_conn(caller.data_tenant_id)
        .await
        .map_err(|error| store_unavailable("default.get", &error))?;
    let horizon = policies::tenant_default(&mut conn)
        .await
        .map_err(|error| store_unavailable("default.get", &error))?;
    Ok(Json(TenantDefaultRetention { horizon }))
}

#[utoipa::path(
    put,
    path = "/bifrost/expiration/default",
    request_body = TenantDefaultRetention,
    responses(
        (status = 200, description = "The stored tenant default retention, which Forge applies to \
          every tenant-owned table without a rule from its next pass", body = TenantDefaultRetention),
        (status = 400, description = "The body does not decode or the amount is out of range \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "The principal may not change expiration policies \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "The policy store is unreachable \
          (WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE, WYRD_SERVER_503_SERVICE_UNAVAILABLE)",
         body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Bifrost"
)]
/// Stores the tenant default retention; `null` removes it.
///
/// Requires `table_expiration:write`. The tenant's policy revision advances
/// and one statement stores the default. Each table's minimum still bounds
/// what Forge enforces, and the default never expires Cards or standalone
/// Files.
///
/// # Errors
///
/// Returns the permission refusal, `WYRD_SPEC_400_VALIDATION` for a body
/// that does not decode or an amount out of range, or a store failure.
#[tracing::instrument(name = "bifrost.expiration.default.put", level = "debug", skip_all)]
pub(crate) async fn put_default(
    State(state): State<AppState>,
    caller: Caller,
    body: Result<Json<TenantDefaultRetention>, JsonRejection>,
) -> Result<Json<TenantDefaultRetention>, WyrdErrorResponse> {
    audit::authorize(
        &state,
        &caller,
        &Permission::table_expiration_write(),
        "bifrost.expiration.default.put",
        "bifrost.expiration",
    )?;
    let Json(body) = body.map_err(|rejection| WyrdError::Validation {
        message: "the body does not decode as a TenantDefaultRetention".to_owned(),
        details: serde_json::json!({ "field": "body", "reason": rejection.body_text() }),
    })?;
    if body.horizon.is_some_and(|horizon| !horizon.is_valid()) {
        return Err(WyrdError::Validation {
            message: "the default horizon amount is outside its unit's range".to_owned(),
            details: serde_json::json!({ "field": "horizon" }),
        }
        .into());
    }
    let revision = advance_revision(&state.postgres, caller.data_tenant_id).await?;
    let mut conn = state
        .postgres
        .vala()
        .tenant_conn(caller.data_tenant_id)
        .await
        .map_err(|error| store_unavailable("default.put", &error))?;
    policies::put_tenant_default(&mut conn, body.horizon)
        .await
        .map_err(|error| store_unavailable("default.put", &error))?;
    conn.commit()
        .await
        .map_err(|error| store_unavailable("default.put", &error))?;
    revision.commit().await?;
    Ok(Json(body))
}

/// The refusal of a write the table's declaration refuses: not found when
/// the tenant has no active table of that name, so an unregistered name
/// never reveals a declaration, otherwise the declaration's own refusal.
///
/// Only a refused write reads the registration; an accepted one checks it in
/// its single write statement.
async fn refused(
    conn: &mut vala_sql::TenantConn<'_>,
    operation: &'static str,
    fqn: &str,
    refusal: BifrostError,
) -> WyrdErrorResponse {
    match policies::get_registered(conn, fqn).await {
        Ok(Some(_)) => WyrdError::from(refusal).into(),
        Ok(None) => WyrdError::from(BifrostError::TableNotFound {
            table: fqn.to_owned(),
        })
        .into(),
        Err(error) => store_unavailable(operation, &error).into(),
    }
}

/// Projects one registered table's view from its exact rule `policy` and the
/// default and operator ceiling in `inherited`, refusing a retained table.
///
/// # Errors
///
/// Returns `WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED` for a retained table.
fn view(
    state: &AppState,
    table: &TableRef,
    fqn: &str,
    policy: Option<wyrd_spec::vala::expiration::TableExpirationPolicy>,
    inherited: TenantRetention,
) -> Result<TableExpirationView, WyrdErrorResponse> {
    TableExpirationView::project(
        table.namespace.as_str(),
        &table.name,
        declaration(state, table),
        policy,
        inherited,
        Utc::now(),
    )
    .ok_or_else(|| {
        WyrdError::from(BifrostError::ExpirationNotSupported {
            table: fqn.to_owned(),
        })
        .into()
    })
}
