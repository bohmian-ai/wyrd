//! Batch Card reads by exact identity, and the Repository family listing.

use serde::{Deserialize, Serialize};
use wyrd_semver::VersionBlock;

use crate::ids::{CardName, CardUid};
use crate::reference::CardRef;
use crate::registry::CardSummary;

/// The most refs and UIDs one [`CardLookupRequest`] may name together.
pub const MAX_CARD_LOOKUP: u32 = 1000;

/// Read many Cards by exact identity in one request.
///
/// Each ref names one exact `kind`/`name`/`version`; a ref that also names a
/// UID matches only the Card holding that UID. Each UID names one Card of
/// any kind. A Card that is absent, deleted or outside the caller's Card read
/// grants is omitted, never refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct CardLookupRequest {
    /// Exact Card references.
    #[serde(default)]
    pub refs: Vec<CardRef>,
    /// Card UIDs.
    #[serde(default)]
    pub uids: Vec<CardUid>,
    /// Return each Card's stored spec.
    #[serde(default)]
    pub include_spec: bool,
    /// Return the live Cards whose relationships point at each Card.
    #[serde(default)]
    pub include_inbound: bool,
}

/// One Card a [`CardLookupRequest`] matched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct CardLookupItem {
    /// The Card's summary, as a Card listing returns it.
    pub card: CardSummary,
    /// The stored spec, when `include_spec` was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<serde_json::Value>,
    /// The live Cards pointing at this one, UID-bearing and ordered by kind,
    /// name and version, when `include_inbound` was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbound_refs: Option<Vec<CardRef>>,
}

/// The Cards a [`CardLookupRequest`] matched, each once, ordered by kind,
/// name and version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct CardLookupResponse {
    /// Matched Cards.
    pub items: Vec<CardLookupItem>,
}

/// Whether a repository's pull requests start verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RepositoryReadiness {
    /// The selected version binds at least one Verifier and the connection
    /// reaches the repository.
    Ready,
    /// A version is selected but the connection does not reach the
    /// repository.
    Inactive,
    /// The selected version binds no Verifier.
    None,
    /// No version of the family is selected.
    Unselected,
    /// A reachable repository no Repository Card names.
    Undeclared,
}

/// Which repositories a [`ListRepositoriesRequest`] keeps.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RepositoryShow {
    /// Every repository.
    #[default]
    All,
    /// Readiness `ready`.
    Ready,
    /// Readiness `inactive`, `none` or `unselected`.
    Inactive,
    /// Readiness `undeclared`.
    Undeclared,
}

/// List the tenant's Repository Card families, and the reachable GitHub
/// repositories no Card names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct ListRepositoriesRequest {
    /// Keep rows whose family name or `owner/name` contains this text,
    /// ignoring case.
    pub query: Option<String>,
    /// Keep rows of this readiness group; `all` when omitted.
    pub show: Option<RepositoryShow>,
    /// Keep only the row of this provider repository id.
    pub repository_id: Option<String>,
    /// Keep only rows the GitHub connection currently reaches.
    #[serde(default)]
    pub reachable: bool,
    /// Maximum rows, `1..=200`; 50 when omitted.
    pub limit: Option<i32>,
    /// Opaque continuation cursor.
    pub cursor: Option<String>,
}

/// One Repository Card family, or one reachable repository without a Card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct RepositoryEntry {
    /// The Card family name; absent for an undeclared repository.
    #[serde(default)]
    pub name: Option<CardName>,
    /// The provider repository id.
    #[serde(default)]
    pub repository_id: Option<String>,
    /// The connected `owner/name`; absent when the connection does not reach
    /// the repository.
    #[serde(default)]
    pub full_name: Option<String>,
    /// Readable versions of the family.
    pub versions: i64,
    /// The family's selected version.
    #[serde(default)]
    pub selected_version: Option<VersionBlock>,
    /// The version a reader opens: the selected one, else the newest.
    #[serde(default)]
    pub opens: Option<VersionBlock>,
    /// Bindings the selected version declares; 0 without one.
    pub bindings: i64,
    /// Whether pull requests start verification.
    pub readiness: RepositoryReadiness,
}

/// One page of repositories: Card families by name, then undeclared
/// repositories by `owner/name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct ListRepositoriesResponse {
    /// Page rows.
    pub items: Vec<RepositoryEntry>,
    /// Opaque continuation cursor.
    #[serde(default)]
    pub next_cursor: Option<String>,
    /// Every row before the `query`, `show`, `repository_id` and `reachable`
    /// filters.
    pub total: i64,
    /// Whether undeclared repositories are listed: only for a caller who may
    /// read the GitHub connection. When false, a repository without a row
    /// may still be reachable.
    pub undeclared_included: bool,
}
