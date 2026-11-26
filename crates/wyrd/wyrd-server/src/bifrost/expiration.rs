//! Tenant administration of Bifrost table expiration policies.
//!
//! A tenant admin reads which of the tenant's tables can expire and sets or
//! clears a horizon on the ones the tenant owns. Each table's declaration,
//! from the Redux table-definition owner, decides what a write may do; the
//! policy itself is tenant-qualified durable state in Vala Postgres, read by
//! Forge's background maintenance pass. No handler here touches table data:
//! a policy change takes effect on the next pass.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use chrono::Utc;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::tables::{QueryProfilesTable, table_expiration};
use vala_sql::queries::table_expiration as policies;
use wyrd_runtime::Permission;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::expiration::{
    ExpirationDeclaration, ExpirationHorizon, PutTableExpirationRequest, TableExpirationList,
    TableExpirationView,
};

use crate::AppState;
use crate::audit;
use crate::bifrost::convert;
use crate::components::auth::Caller;
use crate::http::error::WyrdErrorResponse;

/// Expiration policy routes for the `/v1` Bifrost group.
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list))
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

/// Resolves a path's namespace and name to one table reference and its
/// fully-qualified name.
///
/// # Errors
///
/// Returns `WYRD_SPEC_400_VALIDATION` for a namespace Bifrost does not serve.
fn table_of(namespace: &str, name: &str) -> Result<(TableRef, String), WyrdError> {
    let table = TableRef::new(convert::namespace_from_wire(namespace)?, name);
    let fqn = table.fqn();
    Ok((table, fqn))
}

#[utoipa::path(
    get,
    path = "/bifrost/expiration",
    responses(
        (status = 200, description = "Every expirable table the tenant has registered, ordered by \
          name, with its policy and the horizon Forge enforces now", body = TableExpirationList),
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
/// Lists every expirable table the tenant has registered.
///
/// Requires `table_expiration:read`. One tenant-scoped statement reads the
/// registered tables and their stored policies; retained tables are omitted.
///
/// # Errors
///
/// Returns the permission refusal or `WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE`.
#[tracing::instrument(name = "bifrost.expiration.list", level = "debug", skip_all)]
pub(crate) async fn list(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<TableExpirationList>, WyrdErrorResponse> {
    audit::authorize(
        &state,
        &caller,
        &Permission::table_expiration_read(),
        "bifrost.expiration.list",
        "bifrost.expiration",
    )?;
    let rows = {
        let mut conn = state
            .postgres
            .vala()
            .tenant_conn(caller.data_tenant_id)
            .await
            .map_err(|error| store_unavailable("list", &error))?;
        policies::list_registered(&mut conn)
            .await
            .map_err(|error| store_unavailable("list", &error))?
    };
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
                now,
            )
        })
        .collect();
    Ok(Json(TableExpirationList { tables }))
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
    let registered = {
        let mut conn = state
            .postgres
            .vala()
            .tenant_conn(caller.data_tenant_id)
            .await
            .map_err(|error| store_unavailable("get", &error))?;
        policies::get_registered(&mut conn, &fqn)
            .await
            .map_err(|error| store_unavailable("get", &error))?
    }
    .ok_or_else(|| WyrdError::from(BifrostError::TableNotFound { table: fqn.clone() }))?;
    view(&state, &table, &fqn, registered.policy).map(Json)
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
        (status = 200, description = "The stored policy and the horizon Forge enforces from its \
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
/// Sets one tenant-owned table's expiration horizon.
///
/// Requires `table_expiration:write`. The table row is locked, the
/// declaration checks the horizon, and the policy is stored in the same
/// tenant transaction. Nothing is deleted here; Forge applies the horizon on
/// its next background pass.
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
    policies::get_registered(&mut conn, &fqn)
        .await
        .map_err(|error| store_unavailable("put", &error))?
        .ok_or_else(|| WyrdError::from(BifrostError::TableNotFound { table: fqn.clone() }))?;
    table_expiration(table.namespace, &table.name)
        .check_tenant_write(&fqn, body.horizon, Utc::now())
        .map_err(WyrdError::from)?;
    let policy = policies::put(&mut conn, &fqn, body.horizon)
        .await
        .map_err(|error| store_unavailable("put", &error))?
        .ok_or_else(|| WyrdError::from(BifrostError::TableNotFound { table: fqn.clone() }))?;
    conn.commit()
        .await
        .map_err(|error| store_unavailable("put", &error))?;
    view(&state, &table, &fqn, Some(policy)).map(Json)
}

#[utoipa::path(
    delete,
    path = "/bifrost/tables/{namespace}/{name}/expiration",
    params(
        ("namespace" = String, Path, description = "Table namespace"),
        ("name" = String, Path, description = "Table name")
    ),
    responses(
        (status = 200, description = "The table without a tenant policy: its declared default, if \
          any, is what Forge enforces from its next pass", body = TableExpirationView),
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
/// Clears one tenant-owned table's expiration policy.
///
/// Requires `table_expiration:write`. Clearing a table that stores no policy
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
    policies::get_registered(&mut conn, &fqn)
        .await
        .map_err(|error| store_unavailable("clear", &error))?
        .ok_or_else(|| WyrdError::from(BifrostError::TableNotFound { table: fqn.clone() }))?;
    table_expiration(table.namespace, &table.name)
        .check_tenant_clear(&fqn)
        .map_err(WyrdError::from)?;
    policies::clear(&mut conn, &fqn)
        .await
        .map_err(|error| store_unavailable("clear", &error))?;
    conn.commit()
        .await
        .map_err(|error| store_unavailable("clear", &error))?;
    view(&state, &table, &fqn, None).map(Json)
}

/// Projects one registered table's view, refusing a retained table.
///
/// # Errors
///
/// Returns `WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED` for a retained table.
fn view(
    state: &AppState,
    table: &TableRef,
    fqn: &str,
    policy: Option<wyrd_spec::vala::expiration::TableExpirationPolicy>,
) -> Result<TableExpirationView, WyrdErrorResponse> {
    TableExpirationView::project(
        table.namespace.as_str(),
        &table.name,
        declaration(state, table),
        policy,
        Utc::now(),
    )
    .ok_or_else(|| {
        WyrdError::from(BifrostError::ExpirationNotSupported {
            table: fqn.to_owned(),
        })
        .into()
    })
}
