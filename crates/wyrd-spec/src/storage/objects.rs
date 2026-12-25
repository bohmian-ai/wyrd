//! Confirmed physical object lifecycle facts, the rows of
//! `bifrost.storage.objects`.
//!
//! The shared storage recorder builds one [`ObjectFact`] for each confirmed
//! physical creation or deletion of a Wyrd-managed object; the server
//! projects it as one inventory row. The vocabularies here are descriptive
//! only and never grant anything.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::auth::Attribution;
use crate::ids::CardUid;
use crate::storage::StorageBackendKind;

/// Where a recorded object came from.
///
/// Trusted composition derives it from the object's server-built path;
/// a caller can never select it. Bifrost origins count toward physical
/// storage but never toward standalone-object storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObjectOrigin {
    /// A declared Card artifact file.
    CardFile,
    /// A standalone verification File.
    FileUpload,
    /// A server-written immutable Card envelope.
    CardEnvelope,
    /// A private browser RUM source map.
    RumSource,
    /// Binary content a Gateway capture policy retained from a call.
    GatewayCapture,
    /// A Bifrost Parquet data or delete file.
    BifrostData,
    /// A Bifrost Iceberg metadata file or manifest.
    BifrostMetadata,
}

impl ObjectOrigin {
    /// Every origin, in stored-spelling order.
    pub const ALL: [Self; 7] = [
        Self::CardFile,
        Self::FileUpload,
        Self::CardEnvelope,
        Self::RumSource,
        Self::GatewayCapture,
        Self::BifrostData,
        Self::BifrostMetadata,
    ];

    /// The stored `origin` spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CardFile => "card_file",
            Self::FileUpload => "file_upload",
            Self::CardEnvelope => "card_envelope",
            Self::RumSource => "rum_source",
            Self::GatewayCapture => "gateway_capture",
            Self::BifrostData => "bifrost_data",
            Self::BifrostMetadata => "bifrost_metadata",
        }
    }

    /// Parse a stored `origin` spelling; `None` for any other text.
    #[must_use]
    pub fn parse(stored: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|origin| origin.as_str() == stored)
    }

    /// Whether the object is a Bifrost file, whose storage is included in
    /// Bifrost ingress rather than charged as a standalone object.
    #[must_use]
    pub const fn is_bifrost(self) -> bool {
        matches!(self, Self::BifrostData | Self::BifrostMetadata)
    }
}

/// Whether a fact records a confirmed creation or a confirmed deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectState {
    /// The object was confirmed written at its path.
    Completed,
    /// The object at its path was confirmed deleted.
    Deleted,
}

impl ObjectState {
    /// The stored `state` spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Deleted => "deleted",
        }
    }

    /// Parse a stored `state` spelling; `None` for any other text.
    #[must_use]
    pub fn parse(stored: &str) -> Option<Self> {
        [Self::Completed, Self::Deleted]
            .into_iter()
            .find(|state| state.as_str() == stored)
    }
}

/// When one object mutation happened, by the clock that stamped it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EffectTime {
    /// The recording server stamps the effect when it confirms it.
    #[default]
    Confirmed,
    /// The recording server's clock stamped the effect at this instant, which
    /// its owner already holds.
    At(DateTime<Utc>),
    /// The database stamped both ends of the mutation, such as an upload
    /// session's creation and completion, so every replay of the fact is
    /// identical whichever server records it.
    Database {
        /// The instant before which the mutation cannot have happened.
        began_at: DateTime<Utc>,
        /// The effect's durable commit instant.
        recorded_at: DateTime<Utc>,
    },
}

/// Descriptive metadata a trusted server writer attaches to one object
/// mutation, beyond what the path and backend already say.
///
/// Every field is optional: an absent value is recorded as null, and the
/// default `time` is the instant the effect was confirmed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectDetail {
    /// The subject and actor the row is stamped with; `None` is unresolved.
    pub attribution: Option<Attribution>,
    /// The upload session or artifact identity that produced the object.
    pub upload_id: Option<String>,
    /// The declared SHA-256 digest, standard base64.
    pub sha256: Option<String>,
    /// The content type, when known.
    pub content_type: Option<String>,
    /// The server-side-encryption marker, when known.
    pub sse_marker: Option<String>,
    /// The stable identity of the one logical intake that accepted the
    /// object; every retry of that intake carries the same identity.
    pub intake_id: Option<String>,
    /// When the effect happened, and whose clock says so.
    pub time: EffectTime,
}

/// One confirmed physical lifecycle effect on one managed object.
///
/// `storage_path` and `backend` identify the physical object. A fact exists
/// only for an effect its backend confirmed: a failed or uncertain
/// operation records nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectFact {
    /// The backend-relative object path.
    pub storage_path: String,
    /// The backend holding the object.
    pub backend: StorageBackendKind,
    /// Bytes stored; zero for a deletion.
    pub size_bytes: u64,
    /// Where the object came from.
    pub origin: ObjectOrigin,
    /// Creation or deletion.
    pub state: ObjectState,
    /// The confirmed-effect instant, preserved when the same effect is
    /// recorded again.
    pub recorded_at: DateTime<Utc>,
    /// The recorder whose clock stamped the effect, nil for the database's:
    /// only effects on one clock are ordered by their instants alone.
    pub recorder_id: Uuid,
    /// When the mutation was issued, never after `recorded_at`: the backend
    /// applied it somewhere between the two.
    pub began_at: DateTime<Utc>,
    /// The owning Card, for a Card file or envelope.
    pub card_uid: Option<CardUid>,
    /// The Card-relative path of a Card file.
    pub relative_path: Option<String>,
    /// Writer-supplied descriptive metadata.
    pub detail: ObjectDetail,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every origin and state round-trips through its stored spelling, and
    /// only the two Bifrost origins are Bifrost files.
    ///
    /// # Panics
    /// Panics when a spelling does not parse back to its variant.
    #[test]
    fn vocabularies_round_trip() {
        for origin in ObjectOrigin::ALL {
            assert_eq!(ObjectOrigin::parse(origin.as_str()), Some(origin));
        }
        for state in [ObjectState::Completed, ObjectState::Deleted] {
            assert_eq!(ObjectState::parse(state.as_str()), Some(state));
        }
        let bifrost: Vec<_> = ObjectOrigin::ALL
            .into_iter()
            .filter(|origin| origin.is_bifrost())
            .collect();
        assert_eq!(
            bifrost,
            [ObjectOrigin::BifrostData, ObjectOrigin::BifrostMetadata]
        );
        assert_eq!(ObjectOrigin::parse("artifact"), None);
        assert_eq!(ObjectState::parse("pending"), None);
    }
}
