//! Workspace deletion contracts: what an administrator confirms and sees while
//! a workspace is being deleted, and the holds an operator places on it.
//!
//! Requesting a deletion never proves one. Only [`WorkspaceDeletionState::Removed`]
//! says that no live store still holds the workspace's data, and copies in
//! backups expire later, on their own date.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ids::DataTenantId;

/// Days an administrator can undo a requested deletion.
pub const RECOVERY_DAYS: u32 = 30;

/// Where a workspace's deletion stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDeletionState {
    /// Work has stopped; nothing is removed yet.
    Pending,
    /// An administrator undid it, or the workspace paid before an
    /// operator-approved erasure began, which withdrew the approval.
    Restored,
    /// Its data is being removed; this cannot be undone.
    Removing,
    /// Every live store was checked and holds none of its data.
    Removed,
}

/// One workspace's latest deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDeletion {
    /// Where it stands.
    pub state: WorkspaceDeletionState,
    /// When it was requested.
    pub requested_at: DateTime<Utc>,
    /// Until when an administrator can undo it; absent for an erasure an
    /// operator approved, which has no undo.
    pub recover_until: Option<DateTime<Utc>>,
    /// Whether it can still be undone now, by the server's clock.
    pub recoverable: bool,
    /// When it was undone.
    pub restored_at: Option<DateTime<Utc>>,
    /// When removal began.
    pub removing_at: Option<DateTime<Utc>>,
    /// When no live store held its data any longer.
    pub removed_at: Option<DateTime<Utc>>,
    /// When the last backup that may hold its data expires; absent until it is
    /// removed, and while the deployment has not said how long backups keep
    /// data.
    pub copies_expire_at: Option<DateTime<Utc>>,
}

/// What an administrator needs to delete the workspace or undo it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDeletionStatus {
    /// The workspace's permanent id, which a request must name.
    pub tenant_id: DataTenantId,
    /// Its current name, which a request must repeat.
    pub workspace_name: String,
    /// Days a requested deletion can be undone.
    pub recovery_days: u32,
    /// Whether this session signed in recently enough to request a deletion
    /// now. Informational only; the request checks again.
    pub recent_login: bool,
    /// Whether the deployment can email the other administrators about a
    /// deletion. Without it they learn of one only when they open the
    /// workspace.
    pub emails_administrators: bool,
    /// The latest deletion; absent when none was ever requested.
    pub deletion: Option<WorkspaceDeletion>,
}

/// An administrator's confirmation that the workspace is to be deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RequestWorkspaceDeletion {
    /// The workspace's permanent id, as last read.
    pub tenant_id: DataTenantId,
    /// The workspace's name, as typed; it must match exactly.
    pub workspace_name: String,
}

/// Why removal has not started although its recovery ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDeletionBlock {
    /// An operator's hold is in force.
    Hold,
    /// A plan is still inside the period it was paid for.
    Subscription,
    /// A checkout, invoice, correction or payment is outstanding.
    Payment,
}

/// One hold that keeps a workspace's data from being removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceHold {
    /// The hold.
    pub hold_id: Uuid,
    /// Why it was placed.
    pub reason: String,
    /// The platform principal that placed it.
    pub placed_by: Uuid,
    /// When it was placed.
    pub placed_at: DateTime<Utc>,
}

/// An operator's view of one workspace's deletion and holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct OperatorWorkspaceDeletion {
    /// The workspace.
    pub tenant_id: DataTenantId,
    /// Its latest deletion; absent when none was ever requested.
    pub deletion: Option<WorkspaceDeletion>,
    /// What kept removal from starting when it was last due.
    pub blocked_by: Vec<WorkspaceDeletionBlock>,
    /// Holds in force, oldest first.
    pub holds: Vec<WorkspaceHold>,
}

/// Why an operator places a hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PlaceWorkspaceHoldRequest {
    /// Why, in 1 to 500 characters.
    pub reason: String,
}
