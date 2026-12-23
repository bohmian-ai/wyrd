//! Shared tenant principal access and assignment resolution helpers.
//!
//! Used by both principal administration routes (platform) and Bifrost table
//! grant/analytics operations without coupling analytics to platform routes.

use std::fmt::Display;

use serde_json::json;
use uuid::Uuid;
use wyrd_runtime::Permission;
use wyrd_server_foundation::ServerPostgres;
use wyrd_spec::auth::{
    BindingSubject, GroupMember, GroupView, Operation, PermissionScope, PrincipalId,
    PrincipalKindTag, RoleBindingView, compile_binding,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{AccessGroupId, RoleBindingId};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::{
    AssignablePrincipalRow, MembershipRow, RoleBindingRow, SubjectColumns, assignable_principal,
    list_group_memberships, list_groups,
};

use crate::caller::Caller;
use crate::errors::internal_failure;

/// Open a tenant-scoped PostgreSQL connection for `caller`'s verified tenant.
///
/// # Errors
/// Returns an internal error when the connection cannot be opened.
pub async fn tenant_conn<'a>(
    postgres: &'a ServerPostgres,
    caller: &Caller,
) -> Result<TenantConn<'a>, WyrdError> {
    postgres
        .tenant_conn(caller.data_tenant_id)
        .await
        .map_err(|error| internal_failure("tenant connection unavailable", &error))
}

/// Decode an assignable principal's stored kind label.
///
/// # Errors
/// Returns an internal error for a label the directory query cannot produce.
pub fn assignable_kind(kind: &str) -> Result<PrincipalKindTag, WyrdError> {
    match kind {
        "user" => Ok(PrincipalKindTag::User),
        "service" => Ok(PrincipalKindTag::Service),
        other => Err(internal(format!("unexpected principal kind {other:?}"))),
    }
}

/// Refuse a principal id that names no assignable principal in `conn`'s tenant.
///
/// Unknown, deleted, foreign-tenant, tenant-administrator, and `system` ids
/// all answer with the same non-enumerating not-found error.
///
/// # Errors
/// Returns [`WyrdError::PrincipalNotFound`] when no assignable principal has
/// this id, and an internal error when the lookup fails.
pub async fn require_assignable(
    conn: &mut TenantConn<'_>,
    principal_id: Uuid,
) -> Result<(AssignablePrincipalRow, PrincipalKindTag), WyrdError> {
    let principal = assignable_principal(conn, principal_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| WyrdError::PrincipalNotFound {
            message: "principal not found in this tenant".to_owned(),
            details: json!({ "id": principal_id.to_string() }),
        })?;
    let kind = assignable_kind(&principal.kind)?;
    Ok((principal, kind))
}

/// The binding columns of an assignable account of `kind`.
#[must_use]
pub fn account_columns(id: Uuid, kind: PrincipalKindTag) -> SubjectColumns {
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
pub async fn subject_columns(
    conn: &mut TenantConn<'_>,
    subject: &BindingSubject,
) -> Result<SubjectColumns, WyrdError> {
    match subject {
        BindingSubject::Principal { id, kind } => {
            let (_, found) = require_assignable(conn, id.as_uuid()).await?;
            if found != *kind {
                return Err(WyrdError::PrincipalNotFound {
                    message: "principal not found in this tenant".to_owned(),
                    details: json!({ "id": id.to_string() }),
                });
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

/// The account kind of every account a binding row names.
///
/// # Errors
/// Returns an internal error when a lookup fails.
pub async fn account_kinds(
    conn: &mut TenantConn<'_>,
    rows: &[RoleBindingRow],
) -> Result<Vec<(Uuid, PrincipalKindTag)>, WyrdError> {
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
pub fn binding_view(
    row: RoleBindingRow,
    kinds: &[(Uuid, PrincipalKindTag)],
) -> Result<RoleBindingView, WyrdError> {
    let (scope, permissions) = compiled_binding(row.scope, row.role_operations)?;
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

/// The scope and compiled permissions of one stored binding's scope and
/// role operations.
///
/// # Errors
/// Returns an internal error for a corrupt stored scope or bundle.
pub fn compiled_binding(
    scope: serde_json::Value,
    operations: serde_json::Value,
) -> Result<(PermissionScope, Vec<Permission>), WyrdError> {
    let scope: PermissionScope = serde_json::from_value(scope).map_err(internal)?;
    let operations: Vec<Operation> = serde_json::from_value(operations).map_err(internal)?;
    let permissions = compile_binding(&operations, &scope).unwrap_or_default();
    Ok((scope, permissions))
}

/// Every group with its members, ordered by name.
///
/// # Errors
/// Returns an internal error when a read fails.
pub async fn groups(conn: &mut TenantConn<'_>) -> Result<Vec<GroupView>, WyrdError> {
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
pub async fn group(conn: &mut TenantConn<'_>, id: AccessGroupId) -> Result<GroupView, WyrdError> {
    groups(conn)
        .await?
        .into_iter()
        .find(|group| group.id == id)
        .ok_or_else(|| WyrdError::Validation {
            message: "group does not exist in this tenant".to_owned(),
            details: json!({ "group_id": id }),
        })
}

/// The members of group `id`.
#[must_use]
pub fn members(memberships: &[MembershipRow], id: Uuid) -> Vec<GroupMember> {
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

/// Map any internal failure onto the stable catalog without leaking detail.
fn internal(error: impl Display) -> WyrdError {
    internal_failure("tenant principal administration failed", &error)
}
