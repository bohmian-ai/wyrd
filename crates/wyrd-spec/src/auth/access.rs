//! Wire contract for scoped tenant access administration.
//!
//! A role says *what* an account can do: a bundle of [`Operation`]s from the
//! closed resource/action vocabulary, with no object selection. A role
//! binding says *where*: it assigns one role to one account or optional local
//! group at one explicit [`PermissionScope`]. The server compiles bindings
//! into scoped [`Permission`]s; credentials and delegation can only restrict
//! that authority.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::{
    Action, Permission, PermissionScope, PrincipalId, PrincipalKindTag, PrincipalStatus, Resource,
    RoleSource, WorkloadRestriction,
};
use crate::ids::{AccessGroupId, RoleBindingId};

/// One operation a reusable role grants, without an object selection.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Operation {
    /// Resource the operation acts on.
    pub resource: Resource,
    /// Action the operation performs.
    pub action: Action,
}

impl Operation {
    /// The operation of `permission`, dropping its scope.
    #[must_use]
    pub fn of(permission: &Permission) -> Self {
        Self {
            resource: permission.resource.clone(),
            action: permission.action.clone(),
        }
    }

    /// This operation at `scope`, or `None` when the operation catalog does
    /// not apply it to that kind of object.
    #[must_use]
    pub fn at(&self, scope: &PermissionScope) -> Option<Permission> {
        let permission = Permission {
            resource: self.resource.clone(),
            action: self.action.clone(),
            scope: scope.clone(),
        };
        permission.validate().ok().map(|()| permission)
    }
}

/// The account or optional local group a role binding assigns to.
///
/// Users and Services are the managed principals; a group is a roster, never
/// a principal, and never logs in.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BindingSubject {
    /// One tenant account, with the kind its id resolves under.
    Principal {
        /// Account id.
        id: PrincipalId,
        /// Account kind: `user` or `service`.
        kind: PrincipalKindTag,
    },
    /// One local access group.
    Group {
        /// Group id.
        id: AccessGroupId,
    },
}

/// One role assigned at one explicit scope, before it has a subject.
///
/// Used by invitations, account creation, and binding creation. The scope is
/// required: a missing scope is refused, never read as tenant-wide.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ScopedRoleAssignment {
    /// Role name.
    pub role: String,
    /// Objects the role's operations reach.
    pub scope: PermissionScope,
}

impl ScopedRoleAssignment {
    /// `role` bound explicitly at tenant scope.
    #[must_use]
    pub fn tenant(role: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            scope: PermissionScope::All,
        }
    }
}

/// Request to bind one role to one account or group at one scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CreateRoleBindingRequest {
    /// Account or group receiving the grant.
    pub subject: BindingSubject,
    /// Role name.
    pub role: String,
    /// Objects the role's operations reach.
    pub scope: PermissionScope,
}

/// One stored role binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RoleBindingView {
    /// Binding id.
    pub id: RoleBindingId,
    /// Account or group the binding assigns to.
    pub subject: BindingSubject,
    /// Role name.
    pub role: String,
    /// Objects the role's operations reach.
    pub scope: PermissionScope,
    /// Who administers the binding: a tenant administrator or an identity
    /// provider's login projection.
    pub source: RoleSource,
    /// The scoped permissions this binding compiles to.
    pub permissions: Vec<Permission>,
}

/// One page of role bindings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RoleBindingList {
    /// Bindings, ordered by id.
    pub bindings: Vec<RoleBindingView>,
}

/// Filter for listing role bindings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct RoleBindingQuery {
    /// Only bindings of this account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal_id: Option<PrincipalId>,
    /// Only bindings of this group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<AccessGroupId>,
    /// Only bindings of this role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// One role: a reusable operation bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RoleView {
    /// Role id.
    pub id: Uuid,
    /// Role name.
    pub name: String,
    /// Operations the role grants at a binding's scope.
    pub operations: Vec<Operation>,
    /// Built-in roles are read-only.
    pub builtin: bool,
    /// One-line summary: server-set for a built-in role, administrator-set
    /// for a custom role; `null` when it has none.
    #[serde(default)]
    pub description: Option<String>,
    /// Distinct Users and Service accounts holding the role at any scope,
    /// directly or through a Group, each counted once.
    pub member_count: u64,
}

/// Roles returned per page of `GET /v1/tenants/{tenantKey}/access/roles`.
pub const ROLE_PAGE_SIZE: usize = 50;

/// Grants returned per page of `GET /v1/tenants/{tenantKey}/principals/{id}/access`.
pub const ACCESS_GRANT_PAGE_SIZE: usize = 50;

/// Which roles `GET /v1/tenants/{tenantKey}/access/roles` returns: a name-ordered page, a page
/// of names starting with `q`, or exactly the role `name`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct RoleQuery {
    /// Only roles whose name starts with this text, compared literally and
    /// case-insensitively.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
    /// Exactly the role with this name, or none; excludes `q` and `after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The previous page's `next_cursor`, issued for the same `q`; the first
    /// page when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// One page of the tenant's roles, ordered by name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RoleList {
    /// At most [`ROLE_PAGE_SIZE`] roles, ordered by name.
    pub roles: Vec<RoleView>,
    /// Pass as `after` for the next page; `null` on the last page.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// How many accounts are in each status, for the Settings shell.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AccessCounts {
    /// Users by status.
    pub people: crate::auth::PrincipalStatusCounts,
    /// Service accounts by status.
    pub services: crate::auth::PrincipalStatusCounts,
    /// Every role, built-in and custom.
    pub roles: u64,
}

/// Which page of an account's grants `GET /v1/tenants/{tenantKey}/principals/{id}/access`
/// returns.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct AccessQuery {
    /// The previous page's `next_cursor` for the same account; the first
    /// page when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// Request to create or replace a custom role's operations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PutRoleRequest {
    /// Operations from the closed catalog; never empty.
    pub operations: Vec<Operation>,
    /// One-line summary; omitted or `null` clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One optional local access group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GroupView {
    /// Group id.
    pub id: AccessGroupId,
    /// Tenant-unique group name.
    pub name: String,
    /// Member accounts.
    pub members: Vec<GroupMember>,
}

/// One account in a group's roster.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GroupMember {
    /// Account id.
    pub principal_id: PrincipalId,
    /// Account kind: `user` or `service`.
    pub kind: PrincipalKindTag,
}

/// Every group of the tenant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GroupList {
    /// Groups, ordered by name.
    pub groups: Vec<GroupView>,
}

/// Request to create a group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CreateGroupRequest {
    /// Tenant-unique group name.
    pub name: String,
}

/// Where one of an account's grants comes from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", tag = "kind", deny_unknown_fields)]
pub enum GrantSource {
    /// A binding on the account itself, administered in Wyrd.
    Direct,
    /// A binding on a group the account belongs to.
    Group {
        /// Group id.
        id: AccessGroupId,
        /// Group name.
        name: String,
    },
    /// A binding an identity provider's login projected onto the account.
    Provider,
}

/// One binding contributing to an account's access.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AccessGrant {
    /// Binding id; remove it at its source to remove this grant.
    pub binding_id: RoleBindingId,
    /// Role name.
    pub role: String,
    /// Objects the role's operations reach.
    pub scope: PermissionScope,
    /// Where the binding comes from.
    pub source: GrantSource,
    /// The scoped permissions it contributes.
    pub permissions: Vec<Permission>,
}

/// One account's current access, as the server enforces it.
///
/// Grants are additive: removing one binding does not remove authority that
/// another binding still grants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AccessSummary {
    /// Account id.
    pub principal_id: PrincipalId,
    /// Account kind.
    pub kind: PrincipalKindTag,
    /// Account status.
    pub status: PrincipalStatus,
    /// The Service family a runtime account may run as, separate from its
    /// operation grants; absent for Users and unrestricted automation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<WorkloadRestriction>")]
    pub workload_restriction: Option<WorkloadRestriction>,
    /// One page of at most [`ACCESS_GRANT_PAGE_SIZE`] contributing
    /// bindings with their sources, in binding order.
    pub grants: Vec<AccessGrant>,
    /// Pass as `after` for the next page of grants; `null` on the last page.
    #[serde(default)]
    pub next_cursor: Option<String>,
    /// The combined scoped permissions of every contributing binding, on
    /// every page.
    pub permissions: Vec<Permission>,
}

/// Kind of object scope a catalog operation accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PermissionScopeKind {
    /// Tenant-wide scope (`all`).
    All,
    /// Any registrable Card family or exact Card version.
    Card,
    /// A Verifier Card family or exact Verifier Card version.
    VerifierCard,
    /// A Service Card family or exact Service Card version.
    ServiceCard,
    /// One Bifrost schema or table.
    Bifrost,
    /// One gateway deployment or exact deployment/model pair.
    Gateway,
    /// One exact Agent tool.
    Tool,
    /// One saved analytics asset.
    Analytics,
    /// One notification destination.
    Destination,
    /// One delivery connection.
    Connection,
    /// One GitHub connection.
    GithubConnection,
}

/// One entry in the shared permission catalog served by
/// `GET /v1/access/permissions`.
///
/// Describes an operation in the closed vocabulary without granting it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PermissionCatalogEntry {
    /// Resource the operation acts on.
    pub resource: Resource,
    /// Action performed on the resource.
    pub action: Action,
    /// Short human-readable label for the operation.
    pub label: String,
    /// Concise explanation of what the operation permits.
    pub description: String,
    /// Object scope kinds this operation accepts in a role binding.
    pub compatible_scopes: Vec<PermissionScopeKind>,
    /// Whether this operation may be placed in a tenant custom role.
    pub custom_role_eligible: bool,
}

/// The complete shared permission catalog returned by
/// `GET /v1/access/permissions`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PermissionCatalog {
    /// Catalog entries derived from the same definitions as [`compile_binding`].
    pub permissions: Vec<PermissionCatalogEntry>,
}

/// Static definition of one concrete catalog operation.
struct OperationDef {
    /// Resource the operation acts on.
    resource: Resource,
    /// Action performed on the resource.
    action: Action,
    /// Short human-readable label.
    label: &'static str,
    /// Concise description of what the operation allows.
    description: &'static str,
    /// Object scope kinds accepted by this operation.
    compatible_scopes: &'static [PermissionScopeKind],
    /// Whether custom roles may include this operation.
    custom_role_eligible: bool,
}

const ALL_ONLY: &[PermissionScopeKind] = &[PermissionScopeKind::All];
const ALL_OR_CARD: &[PermissionScopeKind] = &[PermissionScopeKind::All, PermissionScopeKind::Card];
const ALL_OR_VERIFIER_CARD: &[PermissionScopeKind] =
    &[PermissionScopeKind::All, PermissionScopeKind::VerifierCard];
const ALL_OR_SERVICE_CARD: &[PermissionScopeKind] =
    &[PermissionScopeKind::All, PermissionScopeKind::ServiceCard];
const ALL_OR_BIFROST: &[PermissionScopeKind] =
    &[PermissionScopeKind::All, PermissionScopeKind::Bifrost];
const ALL_OR_GATEWAY: &[PermissionScopeKind] =
    &[PermissionScopeKind::All, PermissionScopeKind::Gateway];
const ALL_OR_TOOL: &[PermissionScopeKind] = &[PermissionScopeKind::All, PermissionScopeKind::Tool];
const ALL_OR_ANALYTICS: &[PermissionScopeKind] =
    &[PermissionScopeKind::All, PermissionScopeKind::Analytics];
const ALL_OR_DESTINATION: &[PermissionScopeKind] =
    &[PermissionScopeKind::All, PermissionScopeKind::Destination];
const ALL_OR_CONNECTION: &[PermissionScopeKind] =
    &[PermissionScopeKind::All, PermissionScopeKind::Connection];
const ALL_OR_GITHUB_CONNECTION: &[PermissionScopeKind] = &[
    PermissionScopeKind::All,
    PermissionScopeKind::GithubConnection,
];

/// Returns the object scope kinds accepted by `(resource, action)` from
/// [`TENANT_OPERATION_CATALOG`].
///
/// Operations outside the tenant catalog (wildcards, composites, platform-plane
/// resources, and peer-only operations) are tenant/plane-wide only
/// ([`PermissionScopeKind::All`]).
#[must_use]
pub fn compatible_scopes(resource: &Resource, action: &Action) -> &'static [PermissionScopeKind] {
    TENANT_OPERATION_CATALOG
        .iter()
        .find(|def| def.resource == *resource && def.action == *action)
        .map_or(ALL_ONLY, |def| def.compatible_scopes)
}

/// Whether `operation` is in [`TENANT_OPERATION_CATALOG`] and eligible for a
/// tenant custom role.
#[must_use]
pub fn is_custom_role_operation(operation: &Operation) -> bool {
    TENANT_OPERATION_CATALOG.iter().any(|def| {
        def.resource == operation.resource
            && def.action == operation.action
            && def.custom_role_eligible
    })
}

/// Validates that `scope` is compatible with `(resource, action)` using
/// [`TENANT_OPERATION_CATALOG`] as the single source of truth.
///
/// # Errors
/// Returns the scope's own identity error, or
/// [`crate::auth::PermissionScopeError::InvalidIdentifier`] with field:
/// - `"scope"` when a `Card` scope names a kind other than `Verifier` (for
///   [`Resource::Verifier`]) or `Service` (for [`Resource::Services`]);
/// - `"action"` when `resource` accepts that scope variant for another action;
/// - `"resource"` when `resource` accepts no non-`All` scope of that variant.
pub fn validate_operation_scope(
    resource: &Resource,
    action: &Action,
    scope: &PermissionScope,
) -> Result<(), crate::auth::PermissionScopeError> {
    scope.validate()?;
    if *scope == PermissionScope::All {
        return Ok(());
    }
    let refuse = |field: &'static str, value: &str| {
        Err(crate::auth::PermissionScopeError::InvalidIdentifier {
            field,
            value: value.to_owned(),
        })
    };
    let matches_variant = |kind: PermissionScopeKind| {
        matches!(
            (scope, kind),
            (PermissionScope::Bifrost(_), PermissionScopeKind::Bifrost)
                | (PermissionScope::Gateway(_), PermissionScopeKind::Gateway)
                | (PermissionScope::Tool(_), PermissionScopeKind::Tool)
                | (
                    PermissionScope::Destination(_),
                    PermissionScopeKind::Destination
                )
                | (
                    PermissionScope::Connection(_),
                    PermissionScopeKind::Connection
                )
                | (
                    PermissionScope::GithubConnection(_),
                    PermissionScopeKind::GithubConnection
                )
                | (
                    PermissionScope::Analytics(_),
                    PermissionScopeKind::Analytics
                )
                | (
                    PermissionScope::Card(_),
                    PermissionScopeKind::Card
                        | PermissionScopeKind::VerifierCard
                        | PermissionScopeKind::ServiceCard,
                )
        )
    };
    let mut owns_variant = false;
    for def in TENANT_OPERATION_CATALOG
        .iter()
        .filter(|def| def.resource == *resource)
    {
        for &kind in def.compatible_scopes {
            if !matches_variant(kind) {
                continue;
            }
            owns_variant = true;
            if let PermissionScope::Card(card) = scope {
                let wrong_kind = match kind {
                    PermissionScopeKind::VerifierCard => {
                        *card.kind() != crate::envelope::CardKind::Verifier
                    }
                    PermissionScopeKind::ServiceCard => {
                        *card.kind() != crate::envelope::CardKind::Service
                    }
                    _ => false,
                };
                if wrong_kind {
                    return refuse("scope", card.kind().wire_name());
                }
            }
            if def.action == *action {
                return Ok(());
            }
        }
    }
    if owns_variant {
        refuse("action", action.as_str().unwrap_or("any_of"))
    } else {
        refuse("resource", resource.as_str().unwrap_or("any_of"))
    }
}

/// Closed list of tenant-plane catalog operations.
///
/// Single source of truth for [`permission_catalog`], [`compatible_scopes`],
/// [`is_custom_role_operation`], and [`validate_operation_scope`]. Excludes
/// wildcards, composites, platform-plane resources, and peer-only engine
/// operations.
const TENANT_OPERATION_CATALOG: &[OperationDef] = &[
    OperationDef {
        resource: Resource::Cards,
        action: Action::Read,
        label: "Read Cards",
        description: "Read Card definitions, metadata, and bindings without execution history.",
        compatible_scopes: ALL_OR_CARD,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Cards,
        action: Action::Write,
        label: "Write Cards",
        description: "Register and update Card versions and their bindings.",
        compatible_scopes: ALL_OR_CARD,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Cards,
        action: Action::Delete,
        label: "Delete Cards",
        description: "Delete Card versions within the granted scope.",
        compatible_scopes: ALL_OR_CARD,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Executions,
        action: Action::Read,
        label: "Read executions",
        description: "Read verification executions, reviews, findings, evidence, and publications under the recorded parent.",
        compatible_scopes: ALL_OR_CARD,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Executions,
        action: Action::Write,
        label: "Write execution feedback",
        description: "Record your own feedback on executions under the granted parent.",
        compatible_scopes: ALL_OR_CARD,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Artifacts,
        action: Action::Read,
        label: "Read artifacts",
        description: "Read artifact metadata and authorized bytes.",
        compatible_scopes: ALL_OR_CARD,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Artifacts,
        action: Action::Write,
        label: "Write artifacts",
        description: "Upload and attach artifacts.",
        compatible_scopes: ALL_OR_CARD,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Verifier,
        action: Action::Run,
        label: "Run Verifiers",
        description: "Execute Verifier Cards and submit manual runs.",
        compatible_scopes: ALL_OR_VERIFIER_CARD,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Verifier,
        action: Action::Approve,
        label: "Approve Verifiers",
        description: "Decide pending approvals on executions of the granted Verifiers.",
        compatible_scopes: ALL_OR_VERIFIER_CARD,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Services,
        action: Action::Install,
        label: "Install Services",
        description: "Install or deploy Service Cards.",
        compatible_scopes: ALL_OR_SERVICE_CARD,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Destinations,
        action: Action::Read,
        label: "Read destinations",
        description: "Read notification destinations: connection name, routing, and default message.",
        compatible_scopes: ALL_OR_DESTINATION,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Destinations,
        action: Action::Write,
        label: "Write destinations",
        description: "Create, change, enable, disable, and remove notification destinations.",
        compatible_scopes: ALL_OR_DESTINATION,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Destinations,
        action: Action::Invoke,
        label: "Invoke destinations",
        description: "Send through a destination and declare reactions that do. Workspace scope also covers HTTP reactions.",
        compatible_scopes: ALL_OR_DESTINATION,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Connections,
        action: Action::Read,
        label: "Read connections",
        description: "Read redacted delivery connection metadata, never secrets.",
        compatible_scopes: ALL_OR_CONNECTION,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Connections,
        action: Action::Write,
        label: "Write connections",
        description: "Create, update, rotate, and disable delivery connections.",
        compatible_scopes: ALL_OR_CONNECTION,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Connections,
        action: Action::Use,
        label: "Use connections",
        description: "Attach a delivery connection to a destination or an HTTP reaction.",
        compatible_scopes: ALL_OR_CONNECTION,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Policy,
        action: Action::Read,
        label: "Read policy",
        description: "Read tenant resource policy and its effective revision.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Policy,
        action: Action::Write,
        label: "Write policy",
        description: "Replace tenant resource policy rules.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Policy,
        action: Action::Lock,
        label: "Lock policy",
        description: "Lock Policy declarations.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Audit,
        action: Action::Read,
        label: "Read audit log",
        description: "Read retained permission audit decisions for the workspace.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::BifrostTable,
        action: Action::Read,
        label: "Read Bifrost tables",
        description: "List and describe Bifrost table schemas.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::BifrostTable,
        action: Action::Write,
        label: "Write Bifrost tables",
        description: "Create and alter Bifrost table definitions.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::TableExpiration,
        action: Action::Read,
        label: "Read table expiration",
        description: "Read per-table data expiration policies.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::TableExpiration,
        action: Action::Write,
        label: "Write table expiration",
        description: "Set or clear per-table data expiration policies.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::BifrostRecord,
        action: Action::Write,
        label: "Write Bifrost records",
        description: "Append records to Bifrost tables within the granted scope.",
        compatible_scopes: ALL_OR_BIFROST,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::BifrostQuery,
        action: Action::Read,
        label: "Query Bifrost",
        description: "Execute read queries over Bifrost tables within the granted scope.",
        compatible_scopes: ALL_OR_BIFROST,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Gateway,
        action: Action::Read,
        label: "Read Gateway",
        description: "Read Gateway deployments, redacted credentials, and policies.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Gateway,
        action: Action::Write,
        label: "Write Gateway",
        description: "Configure Gateway deployments, credentials, budgets, and policies.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Gateway,
        action: Action::Delete,
        label: "Delete Gateway",
        description: "Delete Gateway deployments, credentials, and policies.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Gateway,
        action: Action::Invoke,
        label: "Invoke Gateway",
        description: "Invoke Gateway deployments and models within the granted scope.",
        compatible_scopes: ALL_OR_GATEWAY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::GatewayPayload,
        action: Action::Read,
        label: "Read Gateway payloads",
        description: "Read captured Gateway request and response payload fields.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::RumSource,
        action: Action::Read,
        label: "Read RUM sources",
        description: "Read resolved browser RUM stack frames from uploaded source maps.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::RumSource,
        action: Action::Write,
        label: "Write RUM sources",
        description: "Upload and delete browser RUM source maps.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Tool,
        action: Action::Invoke,
        label: "Invoke Agent tools",
        description: "Invoke built-in or external Agent tools within the granted scope.",
        compatible_scopes: ALL_OR_TOOL,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Analytics,
        action: Action::Read,
        label: "Read analytics",
        description: "Read saved queries, charts, and dashboards.",
        compatible_scopes: ALL_OR_ANALYTICS,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Analytics,
        action: Action::Write,
        label: "Write analytics",
        description: "Save revisions and archive analytics assets.",
        compatible_scopes: ALL_OR_ANALYTICS,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Analytics,
        action: Action::ManageAccess,
        label: "Manage analytics access",
        description: "Grant, revoke, and reassign access to saved analytics assets.",
        compatible_scopes: ALL_OR_ANALYTICS,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::ServiceAccounts,
        action: Action::Write,
        label: "Administer Service accounts",
        description: "Create and administer Service accounts, credentials, and principal listings.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Users,
        action: Action::Write,
        label: "Administer Users",
        description: "Create, invite, suspend, and reset passwords for local Users.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::IdentityConnections,
        action: Action::Write,
        label: "Administer SSO connections",
        description: "Stage, test, activate, and deactivate the workspace OIDC connection.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::GithubConnections,
        action: Action::Read,
        label: "Read GitHub connections",
        description: "Read GitHub connection settings and installation inventory.",
        compatible_scopes: ALL_OR_GITHUB_CONNECTION,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::GithubConnections,
        action: Action::Write,
        label: "Write GitHub connections",
        description: "Configure the workspace GitHub connection and repository selection.",
        compatible_scopes: ALL_OR_GITHUB_CONNECTION,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Usage,
        action: Action::Read,
        label: "Read usage",
        description: "Read workspace accepted-ingress usage totals and current capacity.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
    OperationDef {
        resource: Resource::Storage,
        action: Action::Delete,
        label: "Delete standalone files",
        description: "Delete eligible unbound completed Files; requires an explicit grant.",
        compatible_scopes: ALL_ONLY,
        custom_role_eligible: true,
    },
];

/// Builds the typed shared permission catalog from [`TENANT_OPERATION_CATALOG`].
///
/// The catalog is static metadata only and conveys no grants.
#[must_use]
pub fn permission_catalog() -> PermissionCatalog {
    PermissionCatalog {
        permissions: TENANT_OPERATION_CATALOG
            .iter()
            .map(|def| PermissionCatalogEntry {
                resource: def.resource.clone(),
                action: def.action.clone(),
                label: def.label.to_owned(),
                description: def.description.to_owned(),
                compatible_scopes: def.compatible_scopes.to_vec(),
                custom_role_eligible: def.custom_role_eligible,
            })
            .collect(),
    }
}

/// Compiles one role's operations at one binding scope into the scoped
/// permissions the checker evaluates.
///
/// Each operation applies only where [`compatible_scopes`] and
/// [`Permission::validate`] accept the scope; inapplicable operations are
/// skipped, never promoted to [`PermissionScope::All`]. Operations are
/// independent: `cards:read` never implies `executions:read` or `audit:read`
/// at any scope.
///
/// # Errors
///
/// Returns [`NoApplicableOperation`] when no operation applies to `scope`,
/// which is how an administrative role at a resource scope is refused.
pub fn compile_binding(
    operations: &[Operation],
    scope: &PermissionScope,
) -> Result<Vec<Permission>, NoApplicableOperation> {
    let mut permissions: Vec<Permission> = Vec::new();
    for operation in operations {
        if let Some(permission) = operation.at(scope)
            && !permissions.contains(&permission)
        {
            permissions.push(permission);
        }
    }
    if permissions.is_empty() {
        return Err(NoApplicableOperation);
    }
    Ok(permissions)
}

/// A binding whose role grants nothing at its scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the role grants no operation applicable to this scope")]
pub struct NoApplicableOperation;

#[cfg(test)]
mod tests {
    use super::{NoApplicableOperation, Operation, compile_binding};
    use crate::auth::{
        Action, CardPermissionScope, GatewayAccess, Permission, PermissionScope, Resource,
    };
    use crate::envelope::CardKind;
    use crate::ids::CardName;

    fn op(resource: Resource, action: Action) -> Operation {
        Operation { resource, action }
    }

    fn payments() -> PermissionScope {
        PermissionScope::Card(CardPermissionScope::family(
            CardKind::Repository,
            CardName::new("payments").expect("name"),
        ))
    }

    /// Reading a definition must never reveal its executions through inheritance.
    ///
    /// # Panics
    /// Panics if an explicit read is lost or the compiler grants an implicit read.
    #[test]
    fn console_independent_reads() {
        let exact = PermissionScope::Card(CardPermissionScope::version(
            CardKind::Repository,
            CardName::new("payments").expect("name"),
            crate::ids::CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b00").expect("UUIDv7"),
        ));
        let mut mismatches = Vec::new();
        for scope in [payments(), exact, PermissionScope::All] {
            let cards = Permission::card_read();
            let executions = Permission::executions_read_any();
            for expected in [
                vec![cards.clone()],
                vec![executions.clone()],
                vec![cards, executions],
            ] {
                let operations = expected.iter().map(Operation::of).collect::<Vec<_>>();
                let wanted = expected
                    .into_iter()
                    .map(|p| p.at(scope.clone()))
                    .collect::<Vec<_>>();
                let actual = compile_binding(&operations, &scope).expect("read applies");
                if actual != wanted {
                    mismatches.push((wanted, actual));
                }
            }
            assert_eq!(compile_binding(&[], &scope), Err(NoApplicableOperation));
        }
        assert!(
            mismatches.is_empty(),
            "expected and actual grants: {mismatches:#?}"
        );
    }

    /// Proves a binding applies only its applicable operations at its scope,
    /// that explicit execution read stays at the same parent, and that a
    /// role with nothing applicable is refused rather than widened.
    ///
    /// # Panics
    /// Panics when compilation yields the wrong scoped permissions.
    /// Proves every catalog operation matches `compile_binding` across all
    /// scope kinds and rejects uncatalogued or non-custom-role-eligible ops.
    ///
    /// # Panics
    /// Panics on any mismatch between catalog metadata and compiler behavior.
    #[test]
    fn catalog_matches_compile_binding_and_custom_role_eligibility() {
        use super::{PermissionScopeKind, is_custom_role_operation, permission_catalog};
        use crate::auth::{BifrostPermissionScope, BifrostSchemaScope, PermissionScopeError};
        use crate::ids::{
            AnalyticsAssetId, DestinationId, GithubConnectionId, OperatorConnectionId,
        };

        let sample = |kind: PermissionScopeKind| match kind {
            PermissionScopeKind::All => PermissionScope::All,
            PermissionScopeKind::Card => payments(),
            PermissionScopeKind::VerifierCard => {
                PermissionScope::Card(CardPermissionScope::family(
                    CardKind::Verifier,
                    CardName::new("lint").expect("name"),
                ))
            }
            PermissionScopeKind::ServiceCard => PermissionScope::Card(CardPermissionScope::family(
                CardKind::Service,
                CardName::new("api").expect("name"),
            )),
            PermissionScopeKind::Bifrost => {
                PermissionScope::Bifrost(BifrostPermissionScope::Schema(BifrostSchemaScope {
                    catalog: "bifrost".to_owned(),
                    schema: "traces".to_owned(),
                }))
            }
            PermissionScopeKind::Gateway => PermissionScope::Gateway(GatewayAccess::Deployment {
                deployment: "chat".parse().expect("deployment"),
            }),
            PermissionScopeKind::Tool => PermissionScope::Tool(
                crate::card::agent::ToolId::Builtin(crate::card::agent::BuiltinTool::CodeRun),
            ),
            PermissionScopeKind::Analytics => {
                PermissionScope::Analytics(AnalyticsAssetId::new_v7())
            }
            PermissionScopeKind::Destination => {
                PermissionScope::Destination(DestinationId::new_v7())
            }
            PermissionScopeKind::Connection => {
                PermissionScope::Connection(OperatorConnectionId::new_v7())
            }
            PermissionScopeKind::GithubConnection => {
                PermissionScope::GithubConnection(GithubConnectionId::new_v7())
            }
        };
        let all_kinds = [
            PermissionScopeKind::All,
            PermissionScopeKind::Card,
            PermissionScopeKind::VerifierCard,
            PermissionScopeKind::ServiceCard,
            PermissionScopeKind::Bifrost,
            PermissionScopeKind::Gateway,
            PermissionScopeKind::Tool,
            PermissionScopeKind::Analytics,
            PermissionScopeKind::Destination,
            PermissionScopeKind::Connection,
            PermissionScopeKind::GithubConnection,
        ];
        for entry in permission_catalog().permissions {
            let operation = op(entry.resource.clone(), entry.action.clone());
            assert!(is_custom_role_operation(&operation), "{entry:?}");
            for kind in all_kinds {
                let compiled = compile_binding(std::slice::from_ref(&operation), &sample(kind));
                let card_compat = (entry.compatible_scopes.contains(&PermissionScopeKind::Card)
                    && matches!(
                        kind,
                        PermissionScopeKind::VerifierCard | PermissionScopeKind::ServiceCard
                    ))
                    || entry.compatible_scopes.contains(&kind);
                assert_eq!(compiled.is_ok(), card_compat, "{entry:?} at {kind:?}");
            }
        }
        assert!(matches!(
            Permission {
                resource: Resource::Verifier,
                action: Action::Run,
                scope: payments(),
            }
            .validate(),
            Err(PermissionScopeError::InvalidIdentifier { field: "scope", .. })
        ));
        assert!(matches!(
            Permission {
                resource: Resource::Services,
                action: Action::Install,
                scope: payments(),
            }
            .validate(),
            Err(PermissionScopeError::InvalidIdentifier { field: "scope", .. })
        ));
        for forbidden in [
            op(Resource::Wildcard, Action::Wildcard),
            op(Resource::PlatformTelemetry, Action::Read),
            op(Resource::Tenants, Action::Write),
            op(Resource::BifrostPeer, Action::Invoke),
            op(Resource::PersonalCredentials, Action::Write),
            op(Resource::Audit, Action::Delete),
        ] {
            assert!(!is_custom_role_operation(&forbidden), "{forbidden:?}");
        }
    }

    #[test]
    fn compile_applies_operations_at_the_binding_scope() {
        let viewer = [
            op(Resource::Cards, Action::Read),
            op(Resource::Executions, Action::Read),
            op(Resource::Destinations, Action::Read),
            op(Resource::Gateway, Action::Read),
            op(Resource::BifrostQuery, Action::Read),
        ];
        assert_eq!(
            compile_binding(&viewer, &payments()).expect("applies"),
            vec![
                Permission::card_read().at(payments()),
                Permission::executions_read_any().at(payments()),
            ]
        );
        assert_eq!(
            compile_binding(&viewer, &PermissionScope::All).expect("tenant scope"),
            vec![
                Permission::card_read(),
                Permission::executions_read_any(),
                Permission::destinations_read(),
                Permission::gateway_read(),
                Permission::bifrost_query_read(),
            ]
        );
        assert_eq!(
            compile_binding(&[op(Resource::Wildcard, Action::Wildcard)], &payments()),
            Err(NoApplicableOperation),
            "admin is tenant-scope only"
        );
        let gateway = PermissionScope::Gateway(GatewayAccess::Deployment {
            deployment: "chat".parse().expect("deployment"),
        });
        assert_eq!(
            compile_binding(&viewer, &gateway),
            Err(NoApplicableOperation),
            "no viewer operation applies to a deployment"
        );
        assert_eq!(
            compile_binding(&[op(Resource::Gateway, Action::Invoke)], &gateway)
                .expect("invoke applies"),
            vec![Permission::gateway_invoke_any().at(gateway)]
        );
    }
}

/// Empty input of the read-only MCP group listing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListAccessArgs {}

/// MCP input naming the account whose access summary to read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrincipalAccessArgs {
    /// Account whose access to summarize.
    pub principal_id: PrincipalId,
    /// The previous page's `next_cursor` for the same account; the first
    /// page of grants when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// MCP input creating or replacing one custom role: the HTTP path's role
/// name beside its [`PutRoleRequest`] body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PutRoleArgs {
    /// Custom role name; built-in roles are read-only.
    pub role: String,
    /// Operations from the closed catalog; never empty.
    pub operations: Vec<Operation>,
    /// One-line summary; omitted or `null` clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// MCP input naming one custom role to delete.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteRoleArgs {
    /// Custom role name no binding references.
    pub role: String,
}

/// MCP input naming one directly administered binding to remove.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnbindArgs {
    /// Binding to remove.
    pub binding_id: RoleBindingId,
}

/// MCP input naming one group to delete.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteGroupArgs {
    /// Group to delete with its memberships and bindings.
    pub group_id: AccessGroupId,
}

/// MCP input naming one group membership to add or remove.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupMemberArgs {
    /// Group whose roster changes.
    pub group_id: AccessGroupId,
    /// Account added or removed.
    pub principal_id: PrincipalId,
}
