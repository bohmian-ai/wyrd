//! Card read and list contracts.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use wyrd_semver::VersionBlock;

use crate::envelope::{Card, CardKind};
use crate::ids::{CardName, CardUid};
use crate::query::MetadataQuery;
use crate::reference::CardRef;
use crate::registry::{CardLifecycleStatus, RelativeArtifactPath};

/// Full card response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct GetCardResponse {
    /// Card envelope.
    pub card: Card,
    /// Creation time.
    pub created_at: DateTime<Utc>,
    /// Last update time.
    pub updated_at: DateTime<Utc>,
}

/// Soft-delete response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct DeleteCardResponse {
    /// Card UID.
    pub card_uid: CardUid,
    /// True only on the first delete.
    pub deleted: bool,
}

/// Metadata-only card list item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct CardSummary {
    /// Card UID.
    pub card_uid: CardUid,
    /// Card kind.
    pub kind: CardKind,
    /// Card name.
    pub name: CardName,
    /// Resolved version.
    pub version: VersionBlock,
    /// BLAKE3-hex spec hash.
    pub spec_hash: String,
    /// Optional BLAKE3-hex artifact hash.
    #[serde(default)]
    pub artifact_hash: Option<String>,
    /// A Service Card's `spec.description`, projected so a list can name
    /// what each Service is without reading every Card; `None` for every
    /// other kind and for a Service without one.
    #[serde(default)]
    pub description: Option<String>,
    /// Lifecycle status.
    pub status: CardLifecycleStatus,
    /// Creation time.
    pub created_at: DateTime<Utc>,
    /// Last update time.
    pub updated_at: DateTime<Utc>,
}

/// Order of a [`ListCardsRequest`] page.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum CardListOrder {
    /// Registration order, oldest first. The default, and the inventory's order.
    #[default]
    RegistrationAsc,
    /// One Card family's versions, highest SemVer precedence first. Versions
    /// of equal precedence (differing only in build metadata) keep a stable
    /// order. Requires `kind` and `name`.
    VersionDesc,
}

/// Query parameters for card listing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct ListCardsRequest {
    /// Optional kind filter.
    pub kind: Option<CardKind>,
    /// Optional name filter.
    pub name: Option<CardName>,
    /// Optional semver range filter.
    pub version_range: Option<String>,
    /// Optional lifecycle filter.
    pub status: Option<CardLifecycleStatus>,
    /// Optional metadata query encoded as its canonical query-language string.
    #[serde(
        default,
        serialize_with = "metadata_query_option::serialize",
        deserialize_with = "metadata_query_option::deserialize"
    )]
    #[schemars(with = "Option<String>")]
    pub filter: Option<MetadataQuery>,
    /// Include prerelease versions.
    #[serde(default)]
    pub include_prerelease: bool,
    /// Maximum result count.
    pub limit: Option<i32>,
    /// Opaque continuation cursor. A cursor continues only the order that
    /// issued it.
    pub cursor: Option<String>,
    /// Page order; absent means [`CardListOrder::RegistrationAsc`].
    #[serde(default)]
    pub order: Option<CardListOrder>,
}

mod metadata_query_option {
    use super::MetadataQuery;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[expect(
        clippy::ref_option,
        reason = "serde's serialize_with passes the field by reference"
    )]
    pub fn serialize<S>(value: &Option<MetadataQuery>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        value
            .as_ref()
            .map(ToString::to_string)
            .serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<MetadataQuery>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<String>::deserialize(deserializer)?
            .map(|value| MetadataQuery::parse(&value).map_err(serde::de::Error::custom))
            .transpose()
    }
}

/// A page of card summaries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct ListCardsResponse {
    /// Page items.
    pub items: Vec<CardSummary>,
    /// Opaque continuation cursor.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// How many listed Card versions of one kind the caller may read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct CardKindCount {
    /// Card kind.
    pub kind: CardKind,
    /// Readable, non-deleted versions of this kind, prereleases included.
    pub count: i64,
}

/// The caller's readable Card inventory at a glance.
///
/// Counts and the newest registrations cover exactly the versions the
/// caller's `cards:read` grants make visible, the same ones a Card listing
/// returns: deleted versions are absent and prereleases are present.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct CardInventoryResponse {
    /// One count per kind holding at least one readable version, in display
    /// order: Verifier, Service, Agent, Prompt, Model, Data, then any other
    /// kind by kind name.
    pub counts: Vec<CardKindCount>,
    /// The most recently registered readable versions, newest first.
    pub recent: Vec<CardSummary>,
}

/// Versions available for one card identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct ListVersionsResponse {
    /// Resolved versions.
    pub versions: Vec<VersionBlock>,
}

/// Exact card lookup discriminator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum CardLocator {
    /// Lookup by kind-qualified UID.
    Uid {
        /// Card kind owning the UID.
        kind: CardKind,
        /// Card UID.
        uid: CardUid,
    },
    /// Lookup by exact reference.
    Ref(CardRef),
}

/// Stored artifact inventory response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct ArtifactInventoryResponse {
    /// Stored artifacts.
    pub artifacts: Vec<StoredArtifactEntry>,
}

/// One stored artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct StoredArtifactEntry {
    /// Relative artifact path.
    pub relative_path: RelativeArtifactPath,
    /// Base64-encoded SHA-256.
    pub sha256: String,
    /// Stored byte length.
    pub size_bytes: i64,
    /// Optional MIME type.
    pub content_type: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{
        ArtifactInventoryResponse, CardListOrder, CardLocator, ListCardsRequest,
        StoredArtifactEntry,
    };
    use crate::envelope::CardKind;
    use crate::ids::CardUid;
    use crate::query::{FieldRef, MetadataQuery, Operator, Predicate, Value};
    use crate::registry::RelativeArtifactPath;
    use serde_json::json;

    #[test]
    fn card_locator_uid_variant_uses_snake_case_tag() {
        let uid = CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b00").unwrap();
        let encoded = serde_json::to_value(CardLocator::Uid {
            kind: CardKind::Service,
            uid: uid.clone(),
        })
        .unwrap();
        assert_eq!(encoded["uid"]["kind"], "Service");
        assert_eq!(
            encoded["uid"]["uid"],
            "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b00"
        );
        let decoded: CardLocator =
            serde_json::from_value(encoded).expect("locator round-trips through JSON");
        assert!(matches!(
            decoded,
            CardLocator::Uid {
                kind: CardKind::Service,
                uid: back,
            } if back == uid
        ));
    }

    #[test]
    fn card_locator_uid_requires_kind() {
        let payload = serde_json::json!({
            "uid": { "uid": "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b00" }
        });
        assert!(serde_json::from_value::<CardLocator>(payload).is_err());
    }

    #[test]
    fn artifact_inventory_response_round_trips() {
        let payload = json!({
            "artifacts": [
                {
                    "relative_path": "weights/model.bin",
                    "sha256": "abc",
                    "size_bytes": 42,
                    "content_type": "application/octet-stream",
                }
            ]
        });
        let decoded: ArtifactInventoryResponse =
            serde_json::from_value(payload).expect("inventory deserializes");
        assert_eq!(decoded.artifacts.len(), 1);
        assert_eq!(
            decoded.artifacts[0].relative_path.as_str(),
            "weights/model.bin"
        );
        let re_encoded = serde_json::to_value(&decoded).unwrap();
        assert_eq!(re_encoded["artifacts"][0]["size_bytes"], 42);
    }

    #[test]
    fn stored_artifact_entry_denies_unknown_fields() {
        let payload = json!({
            "relative_path": "weights/model.bin",
            "sha256": "abc",
            "size_bytes": 42,
            "content_type": null,
            "server_id": "1"
        });
        serde_json::from_value::<StoredArtifactEntry>(payload)
            .expect_err("unknown stored-artifact fields must be rejected");
    }

    #[test]
    fn relative_artifact_path_via_stored_entry_rejects_absolute_paths() {
        let bad = json!({
            "relative_path": "/etc/passwd",
            "sha256": "abc",
            "size_bytes": 42,
            "content_type": null,
        });
        serde_json::from_value::<StoredArtifactEntry>(bad)
            .expect_err("absolute paths must be rejected in wire values");

        let path = RelativeArtifactPath::new("weights/model.bin")
            .expect("well-formed relative path is accepted");
        assert_eq!(path.as_str(), "weights/model.bin");
    }

    #[test]
    fn list_filter_serializes_as_canonical_query_string() {
        let request = ListCardsRequest {
            kind: None,
            name: None,
            version_range: None,
            status: None,
            filter: Some(MetadataQuery::Predicate(Predicate {
                field: FieldRef::Label("stage".to_owned()),
                op: Operator::Eq(Value::String("prod".to_owned())),
            })),
            include_prerelease: false,
            limit: Some(20),
            cursor: None,
            order: Some(CardListOrder::VersionDesc),
        };
        let encoded = serde_urlencoded::to_string(&request).unwrap();
        assert!(encoded.contains("filter=labels.stage+%3D+%22prod%22"));
        assert!(encoded.contains("order=version_desc"));
        assert_eq!(
            serde_urlencoded::from_str::<ListCardsRequest>(&encoded).unwrap(),
            request
        );
    }
}
