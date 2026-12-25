//! Wire contract for tenant provisioning on the platform control plane.

use serde::{Deserialize, Serialize};

use chrono::{DateTime, Utc};

use crate::DataTenantId;
use crate::auth::{InvitationDelivery, LoginSettings, PrincipalId, SecretBearer};
use crate::ids::TenantSlug;

/// Request to provision a new tenant.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CreateTenantRequest {
    /// URL-safe tenant identifier, unique across the deployment.
    pub slug: TenantSlug,
    /// Human-readable tenant name.
    pub display_name: String,
    /// A named local human administrator to create beside the administrative
    /// service account. Setup requires it; machine-only administrative
    /// creation omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_admin: Option<TenantHumanAdmin>,
}

/// A tenant's first local human administrator, signing in with a password
/// and needing neither SMTP nor an identity provider.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TenantHumanAdmin {
    /// The tenant-local username, canonicalized by the server.
    pub username: String,
    /// The password, held to the tenant password policy. Never returned.
    #[schemars(with = "String")]
    pub password: SecretBearer,
    /// An optional profile email. It stays unverified and is not a contact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

/// The local human administrator provisioning created or kept.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ProvisionedHumanAdmin {
    /// The administrator User's principal id.
    pub principal_id: PrincipalId,
    /// Its canonical username.
    pub username: String,
    /// Where the administrator signs in with that username and password.
    pub login_url: String,
}

/// The tenant that was provisioned.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ProvisionedTenant {
    /// Server-assigned tenant isolation key.
    pub id: DataTenantId,
    /// URL-safe tenant identifier.
    pub slug: TenantSlug,
    /// Human-readable tenant name.
    pub display_name: String,
    /// Lifecycle state. `active` once the tenant is usable.
    pub status: String,
    /// Whether this is the deployment's own system tenant, which can never be
    /// suspended.
    #[serde(default)]
    pub protected: bool,
    /// The invitation a reserved tenant is waiting on: its first administrator
    /// activates it by accepting. Absent for every other tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_invitation: Option<OwnerInvitationView>,
}

/// The pending first-administrator invitation of a reserved tenant, without
/// its link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct OwnerInvitationView {
    /// The email address it is for. It names whom the operator invited and
    /// proves nothing about who accepts.
    pub recipient: String,
    /// What became of emailing its current link.
    pub delivery: InvitationDelivery,
    /// When its current link was issued.
    pub created_at: DateTime<Utc>,
    /// When its current link stops working. An expired invitation can still be
    /// replaced.
    pub expires_at: DateTime<Utc>,
}

/// Body of `POST /platform/tenants/reservations`: reserve a workspace key and
/// invite its first administrator.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ReserveTenantRequest {
    /// URL-safe tenant identifier, unique across the deployment.
    pub slug: TenantSlug,
    /// Human-readable tenant name.
    pub display_name: String,
    /// Email address of the first administrator.
    pub owner_email: String,
}

/// Body of `POST /platform/tenants/{tenant_id}/owner-invitation`: replace the
/// pending first-administrator invitation's link.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ReplaceOwnerInvitationRequest {
    /// Invite this address instead; the current one is kept when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_email: Option<String>,
}

/// A reserved tenant and the one disclosure of its first administrator's
/// link.
///
/// The reservation confers no credential and no membership on the operator:
/// the tenant becomes active only when the invited person enrolls.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ReservedTenant {
    /// The reserved tenant.
    pub id: DataTenantId,
    /// Its URL-safe identifier.
    pub slug: TenantSlug,
    /// Its pending invitation, with the outcome of emailing it.
    pub invitation: OwnerInvitationView,
    /// The single-use enrollment link, shown once so it can be handed over
    /// when no relay emailed it.
    #[schemars(with = "String")]
    pub invitation_link: SecretBearer,
}

/// The lifecycle states a tenant directory page can be filtered by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TenantStatusFilter {
    /// Usable tenants.
    Active,
    /// Frozen tenants.
    Suspended,
    /// Tenants being created or waiting for their first administrator.
    Provisioning,
    /// Tenants whose creation did not complete.
    Failed,
}

impl TenantStatusFilter {
    /// The stored status label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended => "suspended",
            Self::Provisioning => "provisioning",
            Self::Failed => "failed",
        }
    }
}

/// The tenant's administrative principal and its one-time credential.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ProvisionedTenantAdmin {
    /// Durable principal id. It survives credential rotation and loss.
    pub principal_id: PrincipalId,
    /// The credential, returned exactly once and never retrievable again.
    #[schemars(with = "String")]
    pub credential: SecretBearer,
}

/// Result of provisioning a tenant.
///
/// Carries the administrative credential exactly once. The server stores only
/// its verifier, so a caller that discards this response must recover through
/// the platform plane rather than by reading it back.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct CreateTenantResponse {
    /// The provisioned tenant.
    pub tenant: ProvisionedTenant,
    /// Its administrative principal and one-time credential.
    pub admin: ProvisionedTenantAdmin,
    /// The named human administrator, when the request asked for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_admin: Option<ProvisionedHumanAdmin>,
}

/// Request to restore administrative access to a tenant.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RecoverTenantAdminRequest {
    /// Tenant whose administration is being restored.
    pub tenant_id: DataTenantId,
}

/// The live tenant directory.
///
/// Every lifecycle state is listed, soft-deleted rows excluded: an operator's
/// first question about a tenant is usually why it is not active, so filtering
/// to `active` would hide exactly the rows worth looking at.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TenantListResponse {
    /// Tenants newest first.
    pub tenants: Vec<ProvisionedTenant>,
    /// `after` for the next page; `null` when no further tenant exists.
    #[serde(default)]
    pub next: Option<DataTenantId>,
}

/// Query of `GET /platform/tenants`: keyset paging, newest first. Without
/// `limit` every live tenant is listed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct TenantListQuery {
    /// Page size between 1 and 200; every row when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 200))]
    #[cfg_attr(feature = "server", param(minimum = 1, maximum = 200))]
    pub limit: Option<u32>,
    /// Last tenant `id` of the previous page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", param(value_type = Option<String>))]
    pub after: Option<DataTenantId>,
    /// Keep tenants whose slug or display name contains this text, ignoring
    /// case. At most 128 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 128))]
    #[cfg_attr(feature = "server", param(max_length = 128))]
    pub q: Option<String>,
    /// Keep tenants in this lifecycle state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", param(inline))]
    pub status: Option<TenantStatusFilter>,
}

/// Response of `GET /platform/overview`: the deployment at a glance, without
/// any directory rows.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PlatformOverview {
    /// Live tenants whose status is `active`.
    pub active_workspaces: u64,
    /// Shared sign-in providers currently enabled.
    pub providers_enabled: u64,
    /// Shared sign-in providers the deployment offers.
    pub providers_total: u64,
    /// Whether an application-mail relay is configured.
    pub mail_relay_configured: bool,
    /// The deployment login settings.
    pub login_settings: LoginSettings,
}

/// Request to move a tenant between `active` and `suspended`.
///
/// Suspension is reversible and destroys nothing: the tenant's rows, grants,
/// and credentials survive, so resuming restores exactly what was there. The
/// states a tenant reaches on its own — `provisioning`, `failed` — are not
/// settable here, because an operator declaring them would contradict what
/// provisioning observed.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SetTenantStatusRequest {
    /// Either `active` or `suspended`.
    pub status: String,
}
