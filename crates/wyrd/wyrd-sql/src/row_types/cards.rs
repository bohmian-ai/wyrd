//! Row mirrors for `wyrd.cards`.
#![deny(missing_docs)]

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;
use wyrd_semver::VersionBlock;

use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::envelope::{CardKind, Spec};
use wyrd_spec::ids::{CardName, CardUid};
use wyrd_spec::metadata::{Annotations, Labels};

use crate::error::SqlError;

/// Shared SELECT column list for `wyrd.cards` queries.
///
/// Must stay in lockstep with the positional `FromRow` decode order on [`CardRow`].
pub const CARD_ROW_COLUMNS: &str = "card_uid, data_tenant_id, kind, name, version, \
     spec, spec_hash, artifact_hash, labels, annotations, \
     status, sub_principal_id, act_principal_id, created_at, updated_at, card_blob_uri";

/// SELECT list of a Card summary: the summary fields and a Service's string
/// `spec.description`, never the spec, metadata, principals or blob URI.
///
/// Must stay in lockstep with the `FromRow` decode of [`CardSummaryRow`].
pub const CARD_SUMMARY_COLUMNS: &str = "card_uid, kind, name, version, spec_hash, artifact_hash, \
     CASE WHEN kind = 'Service' AND jsonb_typeof(spec -> 'description') = 'string' \
          THEN spec ->> 'description' END AS description, \
     status, created_at, updated_at";

/// One listed Card version: what a Card summary shows.
#[derive(Debug, Clone, FromRow)]
pub struct CardSummaryRow {
    /// Stable per-card UUID (PK).
    pub card_uid: Uuid,
    /// Wire-name kind string.
    pub kind: String,
    /// Card name slug.
    pub name: String,
    /// Canonical version block string.
    pub version: String,
    /// BLAKE3-256 of the canonical spec bytes.
    pub spec_hash: String,
    /// BLAKE3-256 of the artifact blob, when present.
    pub artifact_hash: Option<String>,
    /// A Service's string `spec.description`; `None` for every other kind.
    pub description: Option<String>,
    /// Lifecycle status literal.
    pub status: String,
    /// Row creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Row update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Project a full row onto its summary, as [`CARD_SUMMARY_COLUMNS`] does.
impl From<&CardRow> for CardSummaryRow {
    fn from(row: &CardRow) -> Self {
        Self {
            card_uid: row.card_uid,
            kind: row.kind.clone(),
            name: row.name.clone(),
            version: row.version.clone(),
            spec_hash: row.spec_hash.clone(),
            artifact_hash: row.artifact_hash.clone(),
            description: (row.kind == "Service")
                .then(|| {
                    row.spec
                        .get("description")
                        .and_then(serde_json::Value::as_str)
                })
                .flatten()
                .map(str::to_owned),
            status: row.status.clone(),
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

/// Live `wyrd.cards` row, decoded for handler return.
///
/// `spec`, `labels`, and `annotations` decode lazily through [`serde_json::Value`]
/// so metadata-only queries skip per-kind deserialization. Convert via
/// [`ParsedCardRow::try_from`] when the typed [`Spec`] is needed.
#[derive(Debug, Clone, FromRow, Serialize)]
pub struct CardRow {
    /// Stable per-card UUID (PK).
    pub card_uid: Uuid,
    /// Tenant isolation key.
    pub data_tenant_id: Uuid,
    /// Wire-name kind string (`"Data"`, `"Model"`, …).
    pub kind: String,
    /// Card name slug.
    pub name: String,
    /// Canonical version block string (resolved semver pin).
    pub version: String,
    /// Raw JSONB spec payload (lazy decode).
    #[sqlx(json)]
    pub spec: serde_json::Value,
    /// BLAKE3-256 of the canonical spec bytes (lowercase hex, 64 chars).
    pub spec_hash: String,
    /// BLAKE3-256 of the artifact blob, when present.
    pub artifact_hash: Option<String>,
    /// Display labels JSONB (lazy decode).
    #[sqlx(json)]
    pub labels: serde_json::Value,
    /// Free-form annotations JSONB (lazy decode).
    #[sqlx(json)]
    pub annotations: serde_json::Value,
    /// Lifecycle status literal from the card registration state machine.
    pub status: String,
    /// Subject the Card was created for.
    pub sub_principal_id: Uuid,
    /// Actor that created the Card.
    pub act_principal_id: Uuid,
    /// Row creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Row update timestamp.
    pub updated_at: DateTime<Utc>,
    /// URI of the hydrated card blob, when it has been written.
    pub card_blob_uri: Option<String>,
}

impl CardRow {
    /// Borrow the raw JSON spec without materializing the typed [`Spec`].
    #[must_use]
    pub fn spec_value(&self) -> &serde_json::Value {
        &self.spec
    }
}

/// Owned, typed representation of a parsed `wyrd.cards` row.
///
/// Returned from `get_card_by_uid` / `get_card_by_ref` after kind-discriminated
/// [`Spec`] deserialization runs. Use [`CardRow`] for metadata-only paths.
#[derive(Debug, Clone)]
pub struct ParsedCardRow {
    /// Typed Card UID.
    pub card_uid: CardUid,
    /// Tenant isolation key.
    pub data_tenant_id: Uuid,
    /// Card kind discriminator.
    pub kind: CardKind,
    /// Typed card name slug.
    pub name: CardName,
    /// Parsed version block.
    pub version: VersionBlock,
    /// Typed kind-specific spec.
    pub spec: Spec,
    /// BLAKE3-256 of the canonical spec bytes.
    pub spec_hash: String,
    /// BLAKE3-256 of the artifact blob, when present.
    pub artifact_hash: Option<String>,
    /// Display labels.
    pub labels: Labels,
    /// Free-form annotations.
    pub annotations: Annotations,
    /// Lifecycle status.
    pub status: CardStatus,
    /// Subject and actor that created the Card; later updates keep it.
    pub attribution: Attribution,
    /// Row creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Row update timestamp.
    pub updated_at: DateTime<Utc>,
    /// URI of the hydrated card blob, when it has been written.
    pub card_blob_uri: Option<String>,
}

impl TryFrom<CardRow> for ParsedCardRow {
    type Error = SqlError;

    /// Parse a raw `wyrd.cards` row into its typed Card fields.
    ///
    /// Decodes the kind, name, version, kind-specific spec, labels,
    /// annotations, status, and UID, and pairs the stored subject and actor
    /// into the Card's creation [`Attribution`] unchanged. Pure: no IO.
    ///
    /// # Errors
    /// Returns [`SqlError::InvariantViolation`] when any stored value does not
    /// decode, such as an unknown kind or status, an invalid name,
    /// version, or UID, or a spec, labels, or annotations document that does
    /// not match its type; the database then holds a row Wyrd never writes.
    fn try_from(row: CardRow) -> Result<Self, Self::Error> {
        let kind =
            CardKind::from_wire_name(&row.kind).ok_or_else(|| SqlError::InvariantViolation {
                detail: format!("cards.kind has invalid value {:?}", row.kind),
            })?;
        let name = CardName::new(row.name).map_err(SqlError::from_id_error)?;
        let version: VersionBlock = row.version.parse().map_err(SqlError::from_version)?;
        let spec =
            Spec::from_kind_and_value(&kind, row.spec).map_err(SqlError::from_spec_decode)?;
        let labels: Labels =
            serde_json::from_value(row.labels).map_err(|e| SqlError::InvariantViolation {
                detail: format!("cards.labels decode failed: {e}"),
            })?;
        let annotations: Annotations =
            serde_json::from_value(row.annotations).map_err(|e| SqlError::InvariantViolation {
                detail: format!("cards.annotations decode failed: {e}"),
            })?;
        let status = CardStatus::from_db_str(&row.status)?;
        let card_uid = CardUid::from_uuid(row.card_uid).map_err(SqlError::from_id_error)?;
        let attribution = Attribution::new(
            PrincipalId::new(row.sub_principal_id),
            PrincipalId::new(row.act_principal_id),
        );
        Ok(Self {
            card_uid,
            data_tenant_id: row.data_tenant_id,
            kind,
            name,
            version,
            spec,
            spec_hash: row.spec_hash,
            artifact_hash: row.artifact_hash,
            labels,
            annotations,
            status,
            attribution,
            created_at: row.created_at,
            updated_at: row.updated_at,
            card_blob_uri: row.card_blob_uri,
        })
    }
}

/// `wyrd.cards.status` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardStatus {
    /// Card is waiting for artifact upload and verification.
    Pending,
    /// Card is registered and discoverable.
    Active,
    /// Card is retained but hidden from default queries.
    Deprecated,
    /// Card is tombstoned for audit retention.
    Deleted,
    /// Registration failed and is terminal for this card UID.
    Failed,
    /// Registration expired and is terminal for this card UID.
    Expired,
}

impl CardStatus {
    /// Return the DB CHECK literal for this status.
    #[must_use]
    pub fn as_db_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Deprecated => "deprecated",
            Self::Deleted => "deleted",
            Self::Failed => "failed",
            Self::Expired => "expired",
        }
    }

    /// Parse a DB CHECK literal into a status.
    ///
    /// # Errors
    /// Returns [`SqlError::InvariantViolation`] when the literal does not match a known variant.
    pub fn from_db_str(value: &str) -> Result<Self, SqlError> {
        match value {
            "pending" => Ok(Self::Pending),
            "active" => Ok(Self::Active),
            "deprecated" => Ok(Self::Deprecated),
            "deleted" => Ok(Self::Deleted),
            "failed" => Ok(Self::Failed),
            "expired" => Ok(Self::Expired),
            other => Err(SqlError::InvariantViolation {
                detail: format!("cards.status has invalid value {other:?}"),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_status_db_roundtrip() {
        for (variant, literal) in [
            (CardStatus::Pending, "pending"),
            (CardStatus::Active, "active"),
            (CardStatus::Deprecated, "deprecated"),
            (CardStatus::Deleted, "deleted"),
            (CardStatus::Failed, "failed"),
            (CardStatus::Expired, "expired"),
        ] {
            assert_eq!(variant.as_db_str(), literal);
            assert_eq!(CardStatus::from_db_str(literal).unwrap(), variant);
        }
        assert!(CardStatus::from_db_str("unknown").is_err());
    }
}
