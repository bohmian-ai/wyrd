//! Scoped tenant access administration: roles, role bindings, local groups,
//! and one account's access summary.
//!
//! Reads need principal administration; every write needs tenant
//! administration (`*`), is decided and audited before anything is read, and
//! advances the tenant's authorization revision in the same transaction, so
//! every replica's current authority follows the commit.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;
use wyrd_runtime::builtin_roles::BUILTIN_ROLES;
use wyrd_runtime::{Permission, RoleRef};
use wyrd_spec::auth::{
    ACCESS_GRANT_PAGE_SIZE, AccessCounts, AccessGrant, AccessQuery, AccessSummary, BindingSubject,
    BrowserSessionQuery, CreateGroupRequest, CreateRoleBindingRequest, GrantSource, GroupList,
    GroupMember, GroupView, Operation, PermissionCatalog, PermissionScope, PrincipalId,
    PrincipalKindTag, PrincipalStatusCounts, PutRoleRequest, ROLE_PAGE_SIZE, RoleBindingList,
    RoleBindingQuery, RoleBindingView, RoleList, RoleQuery, RoleSource, RoleView,
    ScopedRoleAssignment, compile_binding, permission_catalog,
};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::ids::{AccessGroupId, RoleBindingId};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::{
    MembershipRow, RoleBindingRow, RoleRow, RoleSelection, SubjectColumns, access_counts,
    account_contributions, account_grant_page, advance_authorization_revision, delete_group,
    delete_group_membership, delete_role, delete_role_binding, insert_group,
    insert_group_membership, insert_role, insert_role_binding, list_group_memberships, list_groups,
    list_role_bindings, role_by_id, role_by_name, role_holder_counts, role_page, role_total,
    set_role_description,
};

use super::routes::{
    authorize, internal, invalid, principal_status, require_assignable, tenant_conn,
};
use crate::audit;
use crate::components::auth::Caller;
use crate::http::TenantKey;
use crate::http::error::{WyrdErrorResponse, body_rejection, path_rejection};
use crate::state::AppState;

/// Build the shared permission-catalog router mounted directly under `/v1`,
/// outside `/v1/tenants/{tenantKey}`.
pub(crate) fn permissions_catalog_router() -> utoipa_axum::router::OpenApiRouter<AppState> {
    utoipa_axum::router::OpenApiRouter::new().routes(utoipa_axum::routes!(list_access_permissions))
}

/// Return the shared permission catalog derived from the compiler's own
/// operation definitions.
///
/// Conveys no grants and issues zero product SQL statements and zero Bifrost
/// submissions. Cookie callers must pass `?tenant=<key>` as on session metadata
/// to select a single workspace cookie, and the resolved tenant must match.
/// Bearer callers authenticate strictly by their verified principal, ignoring
/// any `?tenant=` query parameter.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a malformed query, missing `?tenant=`
/// on a cookie call, or ambiguous workspace session cookie;
/// `WYRD_AUTH_401_UNAUTHENTICATED` / `WYRD_AUTH_401_INVALID_TOKEN` /
/// `WYRD_AUTH_401_TOKEN_EXPIRED` when unauthenticated; and
/// `WYRD_SPEC_404_NOT_FOUND` when a cookie call's `?tenant` names another
/// workspace.
#[utoipa::path(
    get,
    path = "/access/permissions",
    params(BrowserSessionQuery),
    responses(
        (status = 200, description = "Shared permission catalog", body = PermissionCatalog),
        (status = 400, description = "Malformed query, missing ?tenant= on a cookie call, or \
          ambiguous workspace session cookie (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token or matching \
          workspace browser session (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 404, description = "The requested tenant does not match the verified browser \
          session (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "Authorization or verifier unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE, WYRD_AUTH_503_AUTHORIZATION_UNAVAILABLE)",
          body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "debug", skip(state, caller, browser, query))]
pub(crate) async fn list_access_permissions(
    State(state): State<AppState>,
    caller: Caller,
    browser: Option<axum::extract::Extension<crate::auth::browser::BrowserAuthenticated>>,
    query: Result<Query<BrowserSessionQuery>, QueryRejection>,
) -> Result<Json<PermissionCatalog>, WyrdErrorResponse> {
    if browser.is_some() {
        let Query(query) = query.map_err(|rejection| {
            invalid(&rejection.body_text(), json!({ "reason": "query_invalid" }))
        })?;
        let Some(requested) = query.tenant else {
            return Err(invalid(
                "cookie requests to the permission catalog require ?tenant=<key>",
                json!({ "reason": "tenant_required" }),
            ));
        };
        let route = state
            .auth
            .authority
            .route(state.postgres.wyrd(), caller.data_tenant_id)
            .await?;
        if route != requested {
            return Err(WyrdErrorResponse::from(WyrdError::NotFound {
                message: "Wyrd route not found".to_owned(),
                details: json!({ "reason": "tenant_mismatch" }),
            }));
        }
    }
    Ok(Json(permission_catalog()))
}

/// Decide and audit tenant administration for one access write, then open
/// the write transaction.
///
/// # Errors
/// Returns the RBAC denial without `*`, or an internal error when no tenant
/// connection is available.
async fn administer<'a>(
    state: &'a AppState,
    caller: &Caller,
    operation: &str,
    resource: &str,
) -> Result<TenantConn<'a>, WyrdErrorResponse> {
    audit::authorize(state, caller, &Permission::wildcard(), operation, resource)?;
    tenant_conn(state, caller).await
}

/// Advance the revision, commit one access write, and have this process's
/// authority cache observe the revision, so the write is visible to the next
/// request this server answers.
///
/// # Errors
/// Returns an internal error when either statement fails.
async fn commit_change(
    state: &AppState,
    caller: &Caller,
    mut conn: TenantConn<'_>,
) -> Result<(), WyrdErrorResponse> {
    let revision = advance_authorization_revision(&mut conn)
        .await
        .map_err(internal)?;
    conn.commit().await.map_err(internal)?;
    state
        .auth
        .authority
        .observe(caller.data_tenant_id, revision);
    Ok(())
}

/// List one page of roles with their operations and holder counts: in name
/// order, optionally only names starting with `q`, or exactly the role
/// `name`.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a malformed query, `name` beside
/// `q` or `after`, or a cursor this listing did not issue; the RBAC denial
/// without principal administration; and an internal error when a read fails
/// or a stored bundle is corrupt.
#[utoipa::path(
    get,
    path = "/access/roles",
    params(RoleQuery),
    responses(
        (status = 200, description = "One page of roles ordered by name", body = RoleList),
        (status = 400, description = "Malformed query, name beside q or after, or a foreign \
          cursor (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Tenant principal administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store read failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub(crate) async fn list_access_roles(
    State(state): State<AppState>,
    caller: Caller,
    query: Result<Query<RoleQuery>, QueryRejection>,
) -> Result<Json<RoleList>, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| {
        invalid(&rejection.body_text(), json!({ "reason": "query_invalid" }))
    })?;
    if query.name.is_some() && (query.q.is_some() || query.after.is_some()) {
        return Err(invalid(
            "name selects one role and excludes q and after",
            json!({ "field": "name" }),
        ));
    }
    let prefix = query.q.as_deref().map(str::to_lowercase);
    let listing = format!("roles:{}", prefix.as_deref().unwrap_or_default());
    let mut conn = authorize(&state, &caller, "list roles", "auth.role.list", "roles").await?;
    let tenant = conn.data_tenant_id().as_uuid();
    let after = query
        .after
        .as_deref()
        .map(|raw| ListingCursor::decode(raw, tenant, &listing))
        .transpose()?;
    let selection = RoleSelection {
        prefix: prefix.as_deref(),
        name: query.name.as_deref(),
        after: after.as_deref(),
    };
    let mut rows = role_page(
        &mut conn,
        selection,
        i64::try_from(ROLE_PAGE_SIZE + 1).expect("the Role page size fits a SQL limit"),
    )
    .await
    .map_err(internal)?;
    let more = rows.len() > ROLE_PAGE_SIZE;
    rows.truncate(ROLE_PAGE_SIZE);
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let counts = if ids.is_empty() {
        Vec::new()
    } else {
        role_holder_counts(&mut conn, &ids)
            .await
            .map_err(internal)?
    };
    conn.commit().await.map_err(internal)?;
    let next_cursor = rows
        .last()
        .filter(|_| more)
        .map(|last| ListingCursor::encode(tenant, &listing, &last.name));
    let roles = rows
        .into_iter()
        .map(|row| {
            let held = counts
                .iter()
                .find(|(id, _)| *id == row.id)
                .map_or(0, |(_, count)| *count);
            role_view(row, held)
        })
        .collect::<Result<_, WyrdErrorResponse>>()?;
    Ok(Json(RoleList { roles, next_cursor }))
}

/// Count the tenant's Users and Service accounts by status, and its roles,
/// for the Settings shell.
///
/// # Errors
/// Returns the RBAC denial without principal administration and an internal
/// error when a read fails.
#[utoipa::path(
    get,
    path = "/access/counts",
    responses(
        (status = 200, description = "Account counts by status and the role total",
         body = AccessCounts),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Tenant principal administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store read failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub(crate) async fn read_access_counts(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<AccessCounts>, WyrdErrorResponse> {
    let mut conn = authorize(
        &state,
        &caller,
        "read access counts",
        "auth.access.counts",
        "principals",
    )
    .await?;
    let accounts = access_counts(&mut conn).await.map_err(internal)?;
    let roles = role_total(&mut conn).await.map_err(internal)?;
    conn.commit().await.map_err(internal)?;
    let count = |n: i64| u64::try_from(n).map_err(internal);
    Ok(Json(AccessCounts {
        people: PrincipalStatusCounts {
            active: count(accounts.users_active)?,
            suspended: count(accounts.users_suspended)?,
        },
        services: PrincipalStatusCounts {
            active: count(accounts.services_active)?,
            suspended: count(accounts.services_suspended)?,
        },
        roles: count(roles)?,
    }))
}

/// Longest accepted listing cursor, in bytes.
const CURSOR_MAX_BYTES: usize = 512;

/// Where a page of a role or grant listing resumes, bound to the tenant and
/// to the listing it continues: the role search, or the account whose grants
/// are listed.
#[derive(Serialize, Deserialize)]
struct ListingCursor {
    /// Tenant the page was read in.
    t: Uuid,
    /// Listing the page belongs to.
    l: String,
    /// Sort key of the last returned row.
    k: String,
}

impl ListingCursor {
    /// The opaque cursor resuming `listing` after `key`.
    fn encode(tenant: Uuid, listing: &str, key: &str) -> String {
        let cursor = Self {
            t: tenant,
            l: listing.to_owned(),
            k: key.to_owned(),
        };
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&cursor).unwrap_or_default())
    }

    /// The sort key `raw` resumes after, when it continues `listing` in
    /// `tenant`.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` for an empty, oversized or
    /// malformed cursor, or one issued for another tenant or listing.
    fn decode(raw: &str, tenant: Uuid, listing: &str) -> Result<String, WyrdErrorResponse> {
        (!raw.is_empty() && raw.len() <= CURSOR_MAX_BYTES)
            .then(|| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(raw)
                    .ok()
            })
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .filter(|cursor| cursor.t == tenant && cursor.l == listing)
            .map(|cursor| cursor.k)
            .ok_or_else(|| {
                invalid(
                    "cursor is not a continuation of this listing",
                    json!({ "field": "after" }),
                )
            })
    }
}

/// Longest custom role description, in characters.
const ROLE_DESCRIPTION_MAX_CHARS: usize = 200;

/// Project one stored role and its holder count onto its wire view.
///
/// # Errors
/// Returns an internal error when the stored bundle or count is corrupt.
fn role_view(row: RoleRow, member_count: i64) -> Result<RoleView, WyrdErrorResponse> {
    Ok(RoleView {
        builtin: is_builtin(&row.name),
        operations: serde_json::from_value(row.permissions).map_err(internal)?,
        id: row.id,
        name: row.name,
        description: row.description,
        member_count: u64::try_from(member_count).map_err(internal)?,
    })
}

/// Create or replace one custom role's operations and description.
///
/// Built-in roles are read-only. Every binding of the role follows the new
/// bundle at the next authority confirmation. An omitted description clears
/// the stored one.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a malformed name, a built-in name,
/// an empty bundle, or a description over 200 characters, the RBAC denial
/// without `*`, and an internal error.
#[utoipa::path(
    put,
    path = "/access/roles/{role}",
    params(("role" = String, Path, description = "Custom role name")),
    request_body = PutRoleRequest,
    responses(
        (status = 200, description = "The stored role", body = RoleView),
        (status = 400, description = "Malformed or built-in name, no operations, or a \
          description over 200 characters (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 403, description = "Tenant administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store write failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub(crate) async fn put_access_role(
    State(state): State<AppState>,
    caller: Caller,
    role: Result<Path<(TenantKey, String)>, PathRejection>,
    request: Result<Json<PutRoleRequest>, JsonRejection>,
) -> Result<Json<RoleView>, WyrdErrorResponse> {
    let Path((_, role)) = role.map_err(|rejection| path_rejection(&rejection))?;
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    let mut conn = administer(&state, &caller, "auth.role.put", &format!("role:{role}")).await?;
    let refused = |message: &str| invalid(message, json!({ "role": role }));
    let name = RoleRef::new(&role).map_err(|_| refused("role name is not valid"))?;
    if is_builtin(&role) {
        return Err(refused("built-in roles are read-only"));
    }
    if request.operations.is_empty() {
        return Err(refused("a role needs at least one operation"));
    }
    if let Some(op) = request
        .operations
        .iter()
        .find(|op| !wyrd_spec::auth::is_custom_role_operation(op))
    {
        return Err(invalid(
            "operation is not eligible for a custom role",
            json!({
                "role": role,
                "resource": op.resource,
                "action": op.action,
            }),
        ));
    }
    let description = request
        .description
        .as_deref()
        .map(str::trim)
        .filter(|description| !description.is_empty());
    if description.is_some_and(|text| text.chars().count() > ROLE_DESCRIPTION_MAX_CHARS) {
        return Err(refused("a role description is at most 200 characters"));
    }
    let id = role_by_name(&mut conn, &role)
        .await
        .map_err(internal)?
        .map_or_else(Uuid::now_v7, |row| row.id);
    insert_role(
        &mut conn,
        id,
        &name,
        &serde_json::to_value(&request.operations).map_err(internal)?,
        false,
    )
    .await
    .map_err(internal)?;
    set_role_description(&mut conn, id, description)
        .await
        .map_err(internal)?;
    let stored = role_by_id(&mut conn, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal("the stored role was not found"))?;
    let held = role_holder_counts(&mut conn, &[id])
        .await
        .map_err(internal)?
        .first()
        .map_or(0, |(_, count)| *count);
    commit_change(&state, &caller, conn).await?;
    role_view(stored, held).map(Json)
}

/// Delete one custom role that no binding references.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a built-in, unknown, or still-bound
/// role, the RBAC denial without `*`, and an internal error.
#[utoipa::path(
    delete,
    path = "/access/roles/{role}",
    params(("role" = String, Path, description = "Custom role name")),
    responses(
        (status = 200, description = "The deleted role", body = RoleView),
        (status = 400, description = "Built-in, unknown, or still-bound role \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 403, description = "Tenant administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store write failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub(crate) async fn delete_access_role(
    State(state): State<AppState>,
    caller: Caller,
    role: Result<Path<(TenantKey, String)>, PathRejection>,
) -> Result<Json<RoleView>, WyrdErrorResponse> {
    let Path((_, role)) = role.map_err(|rejection| path_rejection(&rejection))?;
    let mut conn = administer(&state, &caller, "auth.role.delete", &format!("role:{role}")).await?;
    let refused = |message: &str| invalid(message, json!({ "role": role }));
    if is_builtin(&role) {
        return Err(refused("built-in roles are read-only"));
    }
    let row = role_by_name(&mut conn, &role)
        .await
        .map_err(internal)?
        .ok_or_else(|| refused("role does not exist in this tenant"))?;
    let bound = list_role_bindings(&mut conn)
        .await
        .map_err(internal)?
        .iter()
        .filter(|binding| binding.role_id == row.id)
        .count();
    if bound > 0 {
        return Err(invalid(
            "remove the role's bindings before deleting it",
            json!({ "role": role, "bindings": bound }),
        ));
    }
    delete_role(&mut conn, &role).await.map_err(internal)?;
    commit_change(&state, &caller, conn).await?;
    Ok(Json(RoleView {
        id: row.id,
        name: row.name,
        operations: serde_json::from_value(row.permissions).map_err(internal)?,
        builtin: false,
        description: row.description,
        member_count: 0,
    }))
}

/// List role bindings, optionally for one account, group, or role.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a malformed query, the RBAC denial
/// without principal administration, and an internal error.
#[utoipa::path(
    get,
    path = "/access/bindings",
    params(RoleBindingQuery),
    responses(
        (status = 200, description = "Bindings ordered by id", body = RoleBindingList),
        (status = 400, description = "Malformed filter (WYRD_SPEC_400_VALIDATION)",
         body = WyrdProblem),
        (status = 403, description = "Tenant principal administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store read failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub(crate) async fn list_access_bindings(
    State(state): State<AppState>,
    caller: Caller,
    query: Result<Query<RoleBindingQuery>, QueryRejection>,
) -> Result<Json<RoleBindingList>, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| {
        invalid(&rejection.body_text(), json!({ "reason": "query_invalid" }))
    })?;
    let mut conn = authorize(
        &state,
        &caller,
        "list role bindings",
        "auth.binding.list",
        "bindings",
    )
    .await?;
    let rows = list_role_bindings(&mut conn).await.map_err(internal)?;
    let kinds = account_kinds(&mut conn, &rows).await?;
    conn.commit().await.map_err(internal)?;
    let bindings = rows
        .into_iter()
        .filter(|row| {
            query.principal_id.is_none_or(|id| {
                row.subject.user_id.or(row.subject.service_account_id) == Some(id.as_uuid())
            }) && query
                .group_id
                .is_none_or(|id| row.subject.group_id == Some(id.as_uuid()))
                && query
                    .role
                    .as_ref()
                    .is_none_or(|role| *role == row.role_name)
        })
        .map(|row| binding_view(row, &kinds))
        .collect::<Result<_, _>>()?;
    Ok(Json(RoleBindingList { bindings }))
}

/// Bind one role to one account or group at one explicit scope.
///
/// Idempotent: an identical binding is returned unchanged. The grant reaches
/// the subject's existing credentials at the next authority confirmation,
/// still bounded by every credential ceiling.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for an unknown role, an invalid scope,
/// or a role with no operation applicable to it,
/// `WYRD_AUTH_404_PRINCIPAL_NOT_FOUND` for an unassignable account or a kind
/// that does not match it, the RBAC denial without `*`, and an internal error.
#[utoipa::path(
    post,
    path = "/access/bindings",
    request_body = CreateRoleBindingRequest,
    responses(
        (status = 200, description = "The binding", body = RoleBindingView),
        (status = 400, description = "Unknown role, invalid or inapplicable scope, or \
          unknown group (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 403, description = "Tenant administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No assignable account with this id and kind \
          (WYRD_AUTH_404_PRINCIPAL_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store write failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub(crate) async fn create_access_binding(
    State(state): State<AppState>,
    caller: Caller,
    request: Result<Json<CreateRoleBindingRequest>, JsonRejection>,
) -> Result<Json<RoleBindingView>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    let mut conn = administer(
        &state,
        &caller,
        "auth.binding.create",
        &format!("role:{}", request.role),
    )
    .await?;
    let subject = subject_columns(&mut conn, &request.subject).await?;
    let assignment = ScopedRoleAssignment {
        role: request.role,
        scope: request.scope,
    };
    let role_id =
        wyrd_auth::roles::validate_assignments(&mut conn, std::slice::from_ref(&assignment))
            .await?
            .remove(0);
    insert_role_binding(
        &mut conn,
        Uuid::now_v7(),
        role_id,
        subject,
        &assignment.scope,
        RoleSource::Direct,
    )
    .await
    .map_err(internal)?;
    let rows = list_role_bindings(&mut conn).await.map_err(internal)?;
    let row = rows
        .into_iter()
        .find(|row| {
            row.role_id == role_id
                && row.subject == subject
                && row.source == RoleSource::Direct
                && serde_json::from_value::<PermissionScope>(row.scope.clone())
                    .ok()
                    .as_ref()
                    == Some(&assignment.scope)
        })
        .ok_or_else(|| internal("the inserted binding is not visible"))?;
    let kinds = account_kinds(&mut conn, std::slice::from_ref(&row)).await?;
    commit_change(&state, &caller, conn).await?;
    Ok(Json(binding_view(row, &kinds)?))
}

/// Remove one directly administered binding.
///
/// Authority another binding still grants remains. A provider binding is
/// replaced only by its provider's login.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for an unknown or provider binding, the
/// RBAC denial without `*`, and an internal error.
#[utoipa::path(
    delete,
    path = "/access/bindings/{binding_id}",
    params(("binding_id" = Uuid, Path, description = "Binding to remove")),
    responses(
        (status = 200, description = "The removed binding", body = RoleBindingView),
        (status = 400, description = "Unknown or provider-administered binding \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 403, description = "Tenant administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store write failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub(crate) async fn delete_access_binding(
    State(state): State<AppState>,
    caller: Caller,
    binding_id: Result<Path<(TenantKey, RoleBindingId)>, PathRejection>,
) -> Result<Json<RoleBindingView>, WyrdErrorResponse> {
    let Path((_, binding_id)) = binding_id.map_err(|rejection| path_rejection(&rejection))?;
    let mut conn = administer(
        &state,
        &caller,
        "auth.binding.delete",
        &format!("binding:{binding_id}"),
    )
    .await?;
    let refused = |message: &str| invalid(message, json!({ "binding_id": binding_id }));
    let row = list_role_bindings(&mut conn)
        .await
        .map_err(internal)?
        .into_iter()
        .find(|row| row.id == binding_id.as_uuid())
        .ok_or_else(|| refused("binding does not exist in this tenant"))?;
    if row.source != RoleSource::Direct {
        return Err(refused(
            "a provider binding is replaced only by its provider's login",
        ));
    }
    if let Some(account) = row.subject.service_account_id {
        require_assignable(&mut conn, account).await.map_err(|_| {
            refused("the tenant administrative account's bindings are not administered here")
        })?;
    }
    let kinds = account_kinds(&mut conn, std::slice::from_ref(&row)).await?;
    delete_role_binding(&mut conn, row.id)
        .await
        .map_err(internal)?;
    commit_change(&state, &caller, conn).await?;
    Ok(Json(binding_view(row, &kinds)?))
}

/// List every local group with its members.
///
/// # Errors
/// Returns the RBAC denial without principal administration and an internal
/// error.
#[utoipa::path(
    get,
    path = "/access/groups",
    responses(
        (status = 200, description = "Groups ordered by name", body = GroupList),
        (status = 403, description = "Tenant principal administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store read failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub(crate) async fn list_access_groups(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<GroupList>, WyrdErrorResponse> {
    let mut conn = authorize(&state, &caller, "list groups", "auth.group.list", "groups").await?;
    let groups = groups(&mut conn).await?;
    conn.commit().await.map_err(internal)?;
    Ok(Json(GroupList { groups }))
}

/// Create one empty local group.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for an empty or duplicate name, the RBAC
/// denial without `*`, and an internal error.
#[utoipa::path(
    post,
    path = "/access/groups",
    request_body = CreateGroupRequest,
    responses(
        (status = 200, description = "The group", body = GroupView),
        (status = 400, description = "Empty or duplicate name (WYRD_SPEC_400_VALIDATION)",
         body = WyrdProblem),
        (status = 403, description = "Tenant administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store write failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub(crate) async fn create_access_group(
    State(state): State<AppState>,
    caller: Caller,
    request: Result<Json<CreateGroupRequest>, JsonRejection>,
) -> Result<Json<GroupView>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    let mut conn = administer(
        &state,
        &caller,
        "auth.group.create",
        &format!("group:{}", request.name),
    )
    .await?;
    let name = request.name.trim();
    let refused = |message: &str| invalid(message, json!({ "name": request.name }));
    if name.is_empty() {
        return Err(refused("group name must not be empty"));
    }
    if list_groups(&mut conn)
        .await
        .map_err(internal)?
        .iter()
        .any(|(_, existing)| existing == name)
    {
        return Err(refused("a group with this name already exists"));
    }
    let id = AccessGroupId::new_v7();
    insert_group(&mut conn, id.as_uuid(), name)
        .await
        .map_err(internal)?;
    commit_change(&state, &caller, conn).await?;
    Ok(Json(GroupView {
        id,
        name: name.to_owned(),
        members: Vec::new(),
    }))
}

/// Delete one group with its memberships and bindings.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for an unknown group, the RBAC denial
/// without `*`, and an internal error.
#[utoipa::path(
    delete,
    path = "/access/groups/{group_id}",
    params(("group_id" = Uuid, Path, description = "Group to delete")),
    responses(
        (status = 200, description = "The deleted group", body = GroupView),
        (status = 400, description = "Unknown group (WYRD_SPEC_400_VALIDATION)",
         body = WyrdProblem),
        (status = 403, description = "Tenant administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A tenant store write failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub(crate) async fn delete_access_group(
    State(state): State<AppState>,
    caller: Caller,
    group_id: Result<Path<(TenantKey, AccessGroupId)>, PathRejection>,
) -> Result<Json<GroupView>, WyrdErrorResponse> {
    let Path((_, group_id)) = group_id.map_err(|rejection| path_rejection(&rejection))?;
    let mut conn = administer(
        &state,
        &caller,
        "auth.group.delete",
        &format!("group:{group_id}"),
    )
    .await?;
    let group = group(&mut conn, group_id).await?;
    delete_group(&mut conn, group_id.as_uuid())
        .await
        .map_err(internal)?;
    commit_change(&state, &caller, conn).await?;
    Ok(Json(group))
}

/// Add one account to a group; idempotent.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for an unknown group,
/// `WYRD_AUTH_404_PRINCIPAL_NOT_FOUND` for an unassignable account, the RBAC
/// denial without `*`, and an internal error.
#[utoipa::path(
    put,
    path = "/access/groups/{group_id}/members/{principal_id}",
    params(
        ("group_id" = Uuid, Path, description = "Group"),
        ("principal_id" = Uuid, Path, description = "Account to add")
    ),
    responses(
        (status = 200, description = "The group after the change", body = GroupView),
        (status = 400, description = "Unknown group (WYRD_SPEC_400_VALIDATION)",
         body = WyrdProblem),
        (status = 403, description = "Tenant administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No assignable account with this id \
          (WYRD_AUTH_404_PRINCIPAL_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store write failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub(crate) async fn add_access_group_member(
    State(state): State<AppState>,
    caller: Caller,
    target: Result<Path<(TenantKey, AccessGroupId, Uuid)>, PathRejection>,
) -> Result<Json<GroupView>, WyrdErrorResponse> {
    change_membership(&state, &caller, target, true).await
}

/// Remove one account from a group; idempotent.
///
/// # Errors
/// Returns the errors documented on [`add_access_group_member`].
#[utoipa::path(
    delete,
    path = "/access/groups/{group_id}/members/{principal_id}",
    params(
        ("group_id" = Uuid, Path, description = "Group"),
        ("principal_id" = Uuid, Path, description = "Account to remove")
    ),
    responses(
        (status = 200, description = "The group after the change", body = GroupView),
        (status = 400, description = "Unknown group (WYRD_SPEC_400_VALIDATION)",
         body = WyrdProblem),
        (status = 403, description = "Tenant administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No assignable account with this id \
          (WYRD_AUTH_404_PRINCIPAL_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store write failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Access"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub(crate) async fn remove_access_group_member(
    State(state): State<AppState>,
    caller: Caller,
    target: Result<Path<(TenantKey, AccessGroupId, Uuid)>, PathRejection>,
) -> Result<Json<GroupView>, WyrdErrorResponse> {
    change_membership(&state, &caller, target, false).await
}

/// Add (`add`) or remove one membership and return the group afterwards.
///
/// # Errors
/// Returns the errors documented on [`add_access_group_member`].
async fn change_membership(
    state: &AppState,
    caller: &Caller,
    target: Result<Path<(TenantKey, AccessGroupId, Uuid)>, PathRejection>,
    add: bool,
) -> Result<Json<GroupView>, WyrdErrorResponse> {
    let Path((_, group_id, principal_id)) =
        target.map_err(|rejection| path_rejection(&rejection))?;
    let operation = if add {
        "auth.group.member.add"
    } else {
        "auth.group.member.remove"
    };
    let mut conn = administer(
        state,
        caller,
        operation,
        &format!("group:{group_id}/principal:{principal_id}"),
    )
    .await?;
    group(&mut conn, group_id).await?;
    let (_, kind) = require_assignable(&mut conn, principal_id).await?;
    let member = account_columns(principal_id, kind);
    if add {
        insert_group_membership(&mut conn, group_id.as_uuid(), member).await
    } else {
        delete_group_membership(&mut conn, group_id.as_uuid(), member).await
    }
    .map_err(internal)?;
    let group = group(&mut conn, group_id).await?;
    commit_change(state, caller, conn).await?;
    Ok(Json(group))
}

/// One account's current access: one page of the direct, group and
/// provider bindings that reach it, with their sources, and the combined
/// scoped permissions of every such binding.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a malformed id, query or a cursor
/// not issued for this account, the RBAC denial without principal
/// administration, the non-enumerating not-found error, and an internal
/// error.
#[utoipa::path(
    get,
    path = "/principals/{principal_id}/access",
    params(
        ("principal_id" = Uuid, Path, description = "Account whose access to summarize"),
        AccessQuery
    ),
    responses(
        (status = 200, description = "The account's current access", body = AccessSummary),
        (status = 400, description = "A path identifier is not a valid UUID, the query is \
          malformed, or after is not a cursor of this account's grants \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 403, description = "Tenant principal administration required \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No assignable principal with this id in the caller's \
          tenant (WYRD_AUTH_404_PRINCIPAL_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store read failed (WYRD_SPEC_500_INTERNAL)",
         body = WyrdProblem)
    ),
    tag = "Principals"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub(crate) async fn principal_access(
    State(state): State<AppState>,
    caller: Caller,
    principal_id: Result<Path<(TenantKey, Uuid)>, PathRejection>,
    query: Result<Query<AccessQuery>, QueryRejection>,
) -> Result<Json<AccessSummary>, WyrdErrorResponse> {
    let Path((_, principal_id)) = principal_id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| {
        invalid(&rejection.body_text(), json!({ "reason": "query_invalid" }))
    })?;
    let mut conn = authorize(
        &state,
        &caller,
        "read principal access",
        "auth.principal.access.read",
        &format!("principal:{principal_id}"),
    )
    .await?;
    let tenant = conn.data_tenant_id().as_uuid();
    let listing = principal_id.to_string();
    let after = query
        .after
        .as_deref()
        .map(|raw| {
            ListingCursor::decode(raw, tenant, &listing)?
                .parse::<Uuid>()
                .map_err(|_| {
                    invalid(
                        "cursor is not a continuation of this listing",
                        json!({ "field": "after" }),
                    )
                })
        })
        .transpose()?;
    let (row, kind) = require_assignable(&mut conn, principal_id).await?;
    let account = account_columns(principal_id, kind);
    let contributions = account_contributions(&mut conn, account)
        .await
        .map_err(internal)?;
    let mut rows = account_grant_page(
        &mut conn,
        account,
        after,
        i64::try_from(ACCESS_GRANT_PAGE_SIZE + 1).expect("the grant page size fits a SQL limit"),
    )
    .await
    .map_err(internal)?;
    conn.commit().await.map_err(internal)?;
    let more = rows.len() > ACCESS_GRANT_PAGE_SIZE;
    rows.truncate(ACCESS_GRANT_PAGE_SIZE);
    let next_cursor = rows
        .last()
        .filter(|_| more)
        .map(|last| ListingCursor::encode(tenant, &listing, &last.id.to_string()));
    let mut permissions: Vec<Permission> = Vec::new();
    for (scope, operations) in contributions {
        for permission in compiled(scope, operations)?.1 {
            if !permissions.contains(&permission) {
                permissions.push(permission);
            }
        }
    }
    let grants = rows
        .into_iter()
        .map(|grant| {
            let source = match (grant.group, grant.source) {
                (Some((id, name)), _) => GrantSource::Group {
                    id: AccessGroupId::new(id).map_err(internal)?,
                    name,
                },
                (None, RoleSource::Direct) => GrantSource::Direct,
                (None, RoleSource::Idp) => GrantSource::Provider,
            };
            let (scope, permissions) = compiled(grant.scope, grant.role_operations)?;
            Ok(AccessGrant {
                binding_id: RoleBindingId::new(grant.id).map_err(internal)?,
                role: grant.role,
                scope,
                source,
                permissions,
            })
        })
        .collect::<Result<_, WyrdErrorResponse>>()?;
    let status = principal_status(&row.status)?;
    let workload_restriction = match kind {
        PrincipalKindTag::Service => Some(row.workload_family().map_err(internal)?.into()),
        _ => None,
    };
    Ok(Json(AccessSummary {
        principal_id: PrincipalId::new(principal_id),
        kind,
        status,
        workload_restriction,
        grants,
        next_cursor,
        permissions,
    }))
}

/// True for a role name the server seeds and keeps read-only.
fn is_builtin(name: &str) -> bool {
    BUILTIN_ROLES.iter().any(|role| role.name == name)
}

/// The binding columns of an assignable account of `kind`.
fn account_columns(id: Uuid, kind: PrincipalKindTag) -> SubjectColumns {
    match kind {
        PrincipalKindTag::User => SubjectColumns {
            user_id: Some(id),
            ..SubjectColumns::default()
        },
        _ => SubjectColumns {
            service_account_id: Some(id),
            ..SubjectColumns::default()
        },
    }
}

/// Resolve a binding subject in the caller's tenant into its columns.
///
/// # Errors
/// Returns the non-enumerating not-found error for an unassignable account
/// or a kind that does not match it, and a validation error for an unknown
/// group.
pub(crate) async fn subject_columns(
    conn: &mut TenantConn<'_>,
    subject: &BindingSubject,
) -> Result<SubjectColumns, WyrdErrorResponse> {
    match subject {
        BindingSubject::Principal { id, kind } => {
            let (_, found) = require_assignable(conn, id.as_uuid()).await?;
            if found != *kind {
                return Err(WyrdErrorResponse::from(WyrdError::PrincipalNotFound {
                    message: "principal not found in this tenant".to_owned(),
                    details: json!({ "id": id.to_string() }),
                }));
            }
            Ok(account_columns(id.as_uuid(), found))
        }
        BindingSubject::Group { id } => {
            group(conn, *id).await?;
            Ok(SubjectColumns {
                group_id: Some(id.as_uuid()),
                ..SubjectColumns::default()
            })
        }
    }
}

/// The scope and compiled permissions of one stored binding's scope and
/// role operations.
///
/// # Errors
/// Returns an internal error for a corrupt stored scope or bundle.
fn compiled(
    scope: serde_json::Value,
    operations: serde_json::Value,
) -> Result<(PermissionScope, Vec<Permission>), WyrdErrorResponse> {
    let scope: PermissionScope = serde_json::from_value(scope).map_err(internal)?;
    let operations: Vec<Operation> = serde_json::from_value(operations).map_err(internal)?;
    let permissions = compile_binding(&operations, &scope).unwrap_or_default();
    Ok((scope, permissions))
}

/// The account kind of every account a binding row names.
///
/// # Errors
/// Returns an internal error when a lookup fails.
pub(crate) async fn account_kinds(
    conn: &mut TenantConn<'_>,
    rows: &[RoleBindingRow],
) -> Result<Vec<(Uuid, PrincipalKindTag)>, WyrdErrorResponse> {
    let mut kinds = Vec::new();
    for row in rows {
        if let Some(id) = row.subject.user_id {
            kinds.push((id, PrincipalKindTag::User));
        } else if let Some(id) = row.subject.service_account_id
            && !kinds.iter().any(|(known, _)| *known == id)
        {
            let kind = wyrd_sql::queries::auth::service_account_by_id(conn, id)
                .await
                .map_err(internal)?
                .map_or(PrincipalKindTag::Service, |account| {
                    if account.principal_kind == "tenant_admin" {
                        PrincipalKindTag::TenantAdmin
                    } else {
                        PrincipalKindTag::Service
                    }
                });
            kinds.push((id, kind));
        }
    }
    Ok(kinds)
}

/// Project one stored binding onto its wire view.
///
/// # Errors
/// Returns an internal error for a corrupt row.
pub(crate) fn binding_view(
    row: RoleBindingRow,
    kinds: &[(Uuid, PrincipalKindTag)],
) -> Result<RoleBindingView, WyrdErrorResponse> {
    let (scope, permissions) = compiled(row.scope, row.role_operations)?;
    let subject = if let Some(group) = row.subject.group_id {
        BindingSubject::Group {
            id: AccessGroupId::new(group).map_err(internal)?,
        }
    } else {
        let id = row
            .subject
            .user_id
            .or(row.subject.service_account_id)
            .ok_or_else(|| internal("a binding names no subject"))?;
        let kind = kinds
            .iter()
            .find(|(known, _)| *known == id)
            .map_or(PrincipalKindTag::Service, |(_, kind)| *kind);
        BindingSubject::Principal {
            id: PrincipalId::new(id),
            kind,
        }
    };
    Ok(RoleBindingView {
        id: RoleBindingId::new(row.id).map_err(internal)?,
        subject,
        role: row.role_name,
        scope,
        source: row.source,
        permissions,
    })
}

/// Every group with its members, ordered by name.
///
/// # Errors
/// Returns an internal error when a read fails.
async fn groups(conn: &mut TenantConn<'_>) -> Result<Vec<GroupView>, WyrdErrorResponse> {
    let names = list_groups(conn).await.map_err(internal)?;
    let memberships = list_group_memberships(conn).await.map_err(internal)?;
    names
        .into_iter()
        .map(|(id, name)| {
            Ok(GroupView {
                id: AccessGroupId::new(id).map_err(internal)?,
                name,
                members: members(&memberships, id),
            })
        })
        .collect()
}

/// One group with its members.
///
/// # Errors
/// Returns a validation error for an unknown group and an internal error.
async fn group(
    conn: &mut TenantConn<'_>,
    id: AccessGroupId,
) -> Result<GroupView, WyrdErrorResponse> {
    groups(conn)
        .await?
        .into_iter()
        .find(|group| group.id == id)
        .ok_or_else(|| {
            invalid(
                "group does not exist in this tenant",
                json!({ "group_id": id }),
            )
        })
}

/// The members of group `id`.
fn members(memberships: &[MembershipRow], id: Uuid) -> Vec<GroupMember> {
    memberships
        .iter()
        .filter(|membership| membership.group_id == id)
        .filter_map(
            |membership| match (membership.user_id, membership.service_account_id) {
                (Some(user), None) => Some(GroupMember {
                    principal_id: PrincipalId::new(user),
                    kind: PrincipalKindTag::User,
                }),
                (None, Some(service)) => Some(GroupMember {
                    principal_id: PrincipalId::new(service),
                    kind: PrincipalKindTag::Service,
                }),
                _ => None,
            },
        )
        .collect()
}

/// Postgres-backed paging, cursor and statement-budget checks of the role
/// list, the Settings counts and one account's access.
#[cfg(test)]
mod pg_tests {
    use axum::Json;
    use axum::extract::{Path, Query, State};
    use serde_json::json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_runtime::RoleRef;
    use wyrd_spec::auth::{
        AccessQuery, AccessSummary, Attribution, PermissionScope, PrincipalId, RoleList, RoleQuery,
        RoleSource,
    };
    use wyrd_sql::TenantConn;
    use wyrd_sql::queries::auth::{
        SubjectColumns, insert_group, insert_group_membership, insert_role, insert_role_binding,
        insert_service_account, insert_user,
    };

    use super::{list_access_roles, principal_access, read_access_counts};
    use crate::components::auth::Caller;
    use crate::components::principals::routes::pg_tests::{administrator, state};
    use crate::state::AppState;
    use crate::test_support::StatementLog;

    /// The data reads in `log`: statements reading an auth table.
    fn reads(log: &StatementLog) -> Vec<&str> {
        log.naming(&["wyrd.auth_"])
            .into_iter()
            .filter(|text| {
                let text = text.trim_start().to_ascii_uppercase();
                text.starts_with("SELECT") || text.starts_with("WITH")
            })
            .collect()
    }

    /// Insert custom role `name` granting Card reads.
    async fn role(conn: &mut TenantConn<'_>, name: &str) -> Uuid {
        let id = Uuid::now_v7();
        insert_role(
            conn,
            id,
            &RoleRef::new(name).expect("role name is valid"),
            &json!([{ "resource": "cards", "action": "read" }]),
            false,
        )
        .await
        .expect("role inserts");
        id
    }

    /// The Prompt family `name` as a binding scope.
    fn family(name: &str) -> PermissionScope {
        serde_json::from_value(json!({ "card": { "family": { "kind": "Prompt", "name": name } } }))
            .expect("scope parses")
    }

    /// Read one role page as `caller`, with the statements it ran.
    async fn roles(
        state: &AppState,
        caller: &Caller,
        query: RoleQuery,
    ) -> (Result<RoleList, String>, StatementLog) {
        let (result, log) = StatementLog::capture(list_access_roles(
            State(state.clone()),
            caller.clone(),
            Ok(Query(query)),
        ))
        .await;
        (
            result
                .map(|Json(list)| list)
                .map_err(|error| error.0.code().to_owned()),
            log,
        )
    }

    /// Read one access page as `caller`, with the statements it ran.
    async fn access(
        state: &AppState,
        caller: &Caller,
        principal: Uuid,
        after: Option<String>,
    ) -> (Result<AccessSummary, String>, StatementLog) {
        let (result, log) = StatementLog::capture(principal_access(
            State(state.clone()),
            caller.clone(),
            Ok(Path((serde::de::IgnoredAny, principal))),
            Ok(Query(AccessQuery { after })),
        ))
        .await;
        (
            result
                .map(|Json(summary)| summary)
                .map_err(|error| error.0.code().to_owned()),
            log,
        )
    }

    /// A role page costs two data reads whether one or sixty custom roles
    /// exist: 50 shown in name order, continuation through the rest, prefix
    /// search, exact selection beyond the first page with its holder count,
    /// and refusal of a cursor from another search or tenant.
    #[tokio::test]
    async fn role_pages_cost_two_reads_and_continue_only_their_own_search() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let neighbor = fixture
            .seed_additional_tenant("role-page-neighbor")
            .await
            .expect("neighbor tenant");
        let state = state(&fixture).await;
        let caller = administrator(tenant);

        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        role(&mut conn, "zz_only").await;
        conn.commit().await.expect("commits");
        let (small, log) = roles(&state, &caller, RoleQuery::default()).await;
        let small = small.expect("small page");
        assert_eq!(reads(&log).len(), 2, "{:?}", log.0);
        assert!(small.next_cursor.is_none());

        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        for index in 0..60 {
            role(&mut conn, &format!("zz_{index:02}")).await;
        }
        let user = Uuid::now_v7();
        insert_user(&mut conn, user, Some("holder@roles.test"), "oidc", None)
            .await
            .expect("user inserts");
        let last = role(&mut conn, "zzz_last").await;
        insert_role_binding(
            &mut conn,
            Uuid::now_v7(),
            last,
            SubjectColumns {
                user_id: Some(user),
                ..SubjectColumns::default()
            },
            &PermissionScope::All,
            RoleSource::Direct,
        )
        .await
        .expect("binding inserts");
        conn.commit().await.expect("commits");
        let mut conn = fixture.tenant_conn_for(neighbor).await.expect("neighbor");
        role(&mut conn, "zz_neighbor").await;
        conn.commit().await.expect("commits");

        let (first, log) = roles(&state, &caller, RoleQuery::default()).await;
        let first = first.expect("first page");
        assert_eq!(reads(&log).len(), 2, "{:?}", log.0);
        assert_eq!(first.roles.len(), 50);
        let names: Vec<&str> = first.roles.iter().map(|role| role.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "roles are in name order");
        let mut seen: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        let mut after = first.next_cursor;
        while let Some(cursor) = after {
            let (page, log) = roles(
                &state,
                &caller,
                RoleQuery {
                    after: Some(cursor),
                    ..RoleQuery::default()
                },
            )
            .await;
            let page = page.expect("next page");
            assert_eq!(reads(&log).len(), 2, "{:?}", log.0);
            seen.extend(page.roles.into_iter().map(|role| role.name));
            after = page.next_cursor;
        }
        assert!(seen.contains(&"zzz_last".to_owned()), "every page reached");
        assert!(
            !seen.contains(&"zz_neighbor".to_owned()),
            "no neighbor role"
        );
        let unique: std::collections::BTreeSet<&String> = seen.iter().collect();
        assert_eq!(unique.len(), seen.len(), "each role once");

        let (search, _) = roles(
            &state,
            &caller,
            RoleQuery {
                q: Some("ZZ_".to_owned()),
                ..RoleQuery::default()
            },
        )
        .await;
        let search = search.expect("search page");
        assert_eq!(search.roles.len(), 50);
        assert!(search.roles.iter().all(|role| role.name.starts_with("zz_")));
        let (literal, _) = roles(
            &state,
            &caller,
            RoleQuery {
                q: Some("zz%".to_owned()),
                ..RoleQuery::default()
            },
        )
        .await;
        assert!(
            literal.expect("literal search").roles.is_empty(),
            "% matches itself, not any text"
        );
        let (cross, _) = roles(
            &state,
            &caller,
            RoleQuery {
                q: Some("zzz".to_owned()),
                after: search.next_cursor.clone(),
                ..RoleQuery::default()
            },
        )
        .await;
        assert!(
            cross
                .expect_err("cursor of another search")
                .contains("WYRD_SPEC_400"),
            "a changed search refuses the old cursor"
        );

        let (exact, log) = roles(
            &state,
            &caller,
            RoleQuery {
                name: Some("zzz_last".to_owned()),
                ..RoleQuery::default()
            },
        )
        .await;
        let exact = exact.expect("exact role");
        assert_eq!(reads(&log).len(), 2, "{:?}", log.0);
        assert_eq!(exact.roles.len(), 1);
        assert_eq!(
            exact.roles[0].member_count, 1,
            "holder counted beyond page one"
        );
        assert!(exact.next_cursor.is_none());
        let (missing, log) = roles(
            &state,
            &caller,
            RoleQuery {
                name: Some("no-such-role".to_owned()),
                ..RoleQuery::default()
            },
        )
        .await;
        assert!(missing.expect("missing role").roles.is_empty());
        assert_eq!(reads(&log).len(), 1, "no count read for no role");
        let (both, _) = roles(
            &state,
            &caller,
            RoleQuery {
                name: Some("zzz_last".to_owned()),
                q: Some("zz".to_owned()),
                ..RoleQuery::default()
            },
        )
        .await;
        assert!(both.expect_err("name with q").contains("WYRD_SPEC_400"));

        let neighbor_caller = administrator(neighbor);
        let (foreign, _) = roles(
            &state,
            &neighbor_caller,
            RoleQuery {
                after: search.next_cursor.clone(),
                q: Some("zz_".to_owned()),
                ..RoleQuery::default()
            },
        )
        .await;
        assert!(
            foreign
                .expect_err("cursor of another tenant")
                .contains("WYRD_SPEC_400"),
            "a cursor never crosses tenants"
        );
        let (malformed, _) = roles(
            &state,
            &caller,
            RoleQuery {
                after: Some("not-a-cursor".to_owned()),
                ..RoleQuery::default()
            },
        )
        .await;
        assert!(
            malformed
                .expect_err("malformed cursor")
                .contains("WYRD_SPEC_400")
        );
    }

    /// The Settings shell counts cost two data reads with one or many
    /// accounts and count Users and Service accounts by status.
    #[tokio::test]
    async fn settings_counts_cost_two_reads() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = state(&fixture).await;
        let caller = administrator(tenant);
        let count = || async {
            let (result, log) =
                StatementLog::capture(read_access_counts(State(state.clone()), caller.clone()))
                    .await;
            let Json(counts) = result.expect("counts read");
            assert_eq!(reads(&log).len(), 2, "{:?}", log.0);
            counts
        };
        let before = count().await;
        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        for index in 0..30 {
            insert_user(
                &mut conn,
                Uuid::now_v7(),
                Some(&format!("u{index}@counts.test")),
                "oidc",
                None,
            )
            .await
            .expect("user inserts");
            insert_service_account(
                &mut conn,
                Uuid::now_v7(),
                "service",
                None,
                &format!("counts-{index}"),
                None,
                Attribution::direct(PrincipalId::new(Uuid::nil())),
            )
            .await
            .expect("service inserts");
        }
        role(&mut conn, "counted").await;
        conn.commit().await.expect("commits");
        let after = count().await;
        assert_eq!(after.people.active, before.people.active + 30);
        assert_eq!(after.services.active, before.services.active + 30);
        assert_eq!(after.roles, before.roles + 1);
    }

    /// One account's access costs three data reads with one grant or with
    /// sixty-one: grants page 50 at a time in binding order with direct and
    /// Group sources, every page carries the complete permissions, and the
    /// cursor refuses another account.
    #[tokio::test]
    async fn access_pages_grants_with_complete_permissions_in_three_reads() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let state = state(&fixture).await;
        let caller = administrator(tenant);
        let (user, other) = (Uuid::now_v7(), Uuid::now_v7());
        let account = SubjectColumns {
            user_id: Some(user),
            ..SubjectColumns::default()
        };
        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        for (id, email) in [(user, "paged@access.test"), (other, "other@access.test")] {
            insert_user(&mut conn, id, Some(email), "oidc", None)
                .await
                .expect("user inserts");
        }
        let reader = role(&mut conn, "family_reader").await;
        insert_role_binding(
            &mut conn,
            Uuid::now_v7(),
            reader,
            account,
            &family("first"),
            RoleSource::Direct,
        )
        .await
        .expect("binding inserts");
        conn.commit().await.expect("commits");

        let (single, log) = access(&state, &caller, user, None).await;
        let single = single.expect("single grant");
        assert_eq!(reads(&log).len(), 3, "{:?}", log.0);
        assert_eq!(single.grants.len(), 1);
        assert!(single.next_cursor.is_none());

        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        for index in 0..59 {
            insert_role_binding(
                &mut conn,
                Uuid::now_v7(),
                reader,
                account,
                &family(&format!("f{index:02}")),
                RoleSource::Direct,
            )
            .await
            .expect("binding inserts");
        }
        let group = Uuid::now_v7();
        insert_group(&mut conn, group, "readers")
            .await
            .expect("group inserts");
        insert_group_membership(&mut conn, group, account)
            .await
            .expect("member joins");
        insert_role_binding(
            &mut conn,
            Uuid::now_v7(),
            reader,
            SubjectColumns {
                group_id: Some(group),
                ..SubjectColumns::default()
            },
            &family("grouped"),
            RoleSource::Direct,
        )
        .await
        .expect("group binding inserts");
        conn.commit().await.expect("commits");

        let (first, log) = access(&state, &caller, user, None).await;
        let first = first.expect("first page");
        assert_eq!(reads(&log).len(), 3, "{:?}", log.0);
        assert_eq!(first.grants.len(), 50);
        let (second, log) = access(&state, &caller, user, first.next_cursor.clone()).await;
        let second = second.expect("second page");
        assert_eq!(reads(&log).len(), 3, "{:?}", log.0);
        assert_eq!(second.grants.len(), 11);
        assert!(second.next_cursor.is_none());
        let ids: Vec<_> = first
            .grants
            .iter()
            .chain(&second.grants)
            .map(|grant| grant.binding_id)
            .collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(ids, sorted, "binding order, each grant once");
        assert!(
            second
                .grants
                .iter()
                .any(|grant| matches!(&grant.source, wyrd_spec::auth::GrantSource::Group { name, .. } if name == "readers")),
            "the Group grant names its Group"
        );
        assert_eq!(
            first.permissions, second.permissions,
            "permissions are not paged"
        );
        let grouped = family("grouped");
        assert!(
            first
                .permissions
                .iter()
                .any(|permission| permission.scope == grouped),
            "page one carries a permission only a later grant contributes"
        );

        let (foreign, _) = access(&state, &caller, other, first.next_cursor.clone()).await;
        assert!(
            foreign
                .expect_err("cursor of another account")
                .contains("WYRD_SPEC_400"),
            "a cursor continues only its own account"
        );
        let (malformed, _) = access(&state, &caller, user, Some("%%".to_owned())).await;
        assert!(
            malformed
                .expect_err("malformed cursor")
                .contains("WYRD_SPEC_400")
        );
    }
}
