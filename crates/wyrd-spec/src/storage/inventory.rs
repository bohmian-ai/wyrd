//! The stored-object listing a workspace administrator frees storage from.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::reference::CardRef;
use crate::storage::UploadId;

/// Largest page of a stored-object listing, and its size when none is named.
pub const MAX_STORED_OBJECT_PAGE: u32 = 100;

/// What a listed stored object is, which decides how it is deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StoredObjectKind {
    /// A standalone verification File bound to no Card.
    File {
        /// The id that deletes the File.
        upload_id: UploadId,
        /// The content's SHA-256 as lowercase hex.
        sha256: String,
    },
    /// A file a Card declared, deleted only with that Card.
    CardFile {
        /// The path the file has inside its Card.
        path: String,
        /// The owning Card; `None` once it is no longer registered.
        owner: Option<CardRef>,
    },
    /// A Card's stored definition, deleted only with that Card.
    CardDefinition {
        /// The owning Card; `None` once it is no longer registered.
        owner: Option<CardRef>,
    },
}

/// One stored standalone object the caller may see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct StoredObject {
    /// What the object is, with what only that kind has.
    #[serde(flatten)]
    pub kind: StoredObjectKind,
    /// The content type, when recorded.
    pub content_type: Option<String>,
    /// Stored bytes.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    pub size_bytes: u64,
    /// The instant the object was confirmed stored.
    pub recorded_at: DateTime<Utc>,
}

/// Position and size of one stored-object page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct StoredObjectQuery {
    /// Page size from 1 to 100; 100 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The previous page's `next_cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One page of the stored objects the caller may see, newest first.
///
/// A page reads a bounded span of history, so it can hold fewer objects than
/// its limit, or none, while `next_cursor` still names older ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct StoredObjectPage {
    /// The page's objects, newest first.
    pub items: Vec<StoredObject>,
    /// The page holds every visible object stored from this instant up to
    /// where the page began.
    pub searched_from: DateTime<Utc>,
    /// Whether standalone Files are listed, which needs an explicit
    /// `storage:delete` grant.
    pub files_included: bool,
    /// Capacity measured at or before this instant may still count a deleted
    /// object: the latest deletion of an object the caller may see, among
    /// those since `searched_from`, plus the most a server's clock and the
    /// measuring clock can differ by. `None` when none was deleted.
    pub capacity_pending_until: Option<DateTime<Utc>>,
    /// Continues with older objects; `None` once all of them were searched.
    pub next_cursor: Option<String>,
}
