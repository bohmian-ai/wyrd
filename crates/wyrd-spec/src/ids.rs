//! Newtype identifiers used across Wyrd specs.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::fmt::{self, Display, Formatter, Result as FmtResult};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::gateway::BUILTIN_PROVIDER_IDS;

macro_rules! id_type {
    ($name:ident, $doc:literal, $validator:ident) => {
        #[doc = $doc]
        #[derive(
            Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, schemars::JsonSchema,
        )]
        #[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
        pub struct $name(String);

        impl $name {
            /// Build a validated identifier.
            ///
            /// # Errors
            /// Returns an error when the identifier is not canonical for this type.
            pub fn new(value: impl Into<String>) -> Result<Self, IdError> {
                let value = value.into();
                $validator(&value)?;
                Ok(Self(value))
            }

            /// Borrow the identifier as a string.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::new(value).map_err(serde::de::Error::custom)
            }
        }
    };
}

id_type!(CardName, "Human-visible Card name.", validate_token);
id_type!(CardUid, "Resolved immutable Card UID.", validate_uuid7);
id_type!(
    RumApplicationName,
    "Tenant-unique name of one browser RUM application.",
    validate_token
);

impl CardUid {
    /// Build a [`CardUid`] from a UUIDv7 value.
    ///
    /// The UUID must be version 7; any other version returns [`IdError::InvalidUuid7`].
    ///
    /// # Errors
    /// Returns [`IdError`] when the UUID is not version 7.
    pub fn from_uuid(uuid: uuid::Uuid) -> Result<Self, IdError> {
        Self::new(uuid.to_string())
    }

    /// Parse the underlying string back to a [`uuid::Uuid`].
    ///
    /// # Panics
    /// Never: the constructor guarantees the string is a valid UUID.
    #[must_use]
    pub fn as_uuid(&self) -> uuid::Uuid {
        uuid::Uuid::parse_str(self.as_str()).expect("CardUid was validated at construction")
    }
}

id_type!(
    ProfileName,
    "Named execution or configuration profile.",
    validate_token
);
id_type!(
    ExperimentUid,
    "Resolved immutable Experiment UID.",
    validate_uuid7
);
id_type!(ApiToken, "Opaque API token identifier.", validate_opaque);
id_type!(
    IdempotencyKey,
    "Idempotency key for write operations.",
    validate_opaque
);
id_type!(ArtifactKey, "Artifact storage key.", validate_token);
id_type!(RoleName, "RBAC role identifier.", validate_token);
id_type!(
    ConnectionName,
    "Immutable tenant-scoped Operator connection name, unique per provider.",
    validate_token
);
id_type!(
    DestinationName,
    "Immutable tenant-scoped notification destination name.",
    validate_token
);
id_type!(ColumnName, "DataCard column name.", validate_card_token);
id_type!(
    FeatureName,
    "Feature column name referenced by a drift Verifier signal.",
    validate_card_token
);
id_type!(
    MediaBindingId,
    "Name of a `${media:id}` binding slot in a resolved judge Prompt.",
    validate_card_token
);
id_type!(
    SlotName,
    "Bare name of one Verifier input slot, such as `order`, never prefixed with `inputs.`; expressions address it as `inputs.<slot>`.",
    validate_identifier
);
id_type!(
    GroupId,
    "Caller-chosen opaque group identity, such as a conversation or order ID, scoped to the tenant and owner Service.",
    validate_group_id
);
id_type!(SplitName, "DataCard split label.", validate_card_token);
id_type!(
    RepositoryId,
    "Stable provider repository id: a positive decimal integer, as a string, that survives repository renames and transfers.",
    validate_positive_decimal
);
id_type!(QueryName, "DataCard SQL query key.", validate_card_token);
id_type!(
    TenantSlug,
    "Human-visible tenant slug resolved to a DataTenantId at the auth boundary.",
    validate_tenant_slug
);
id_type!(
    PodId,
    "Bifrost pod identifier for multi-pod seal coordination.",
    validate_token
);
id_type!(
    ProviderId,
    "Tenant-visible gateway provider identifier: a canonical Wyrd name or one of the reserved `builtin:` identities.",
    validate_provider
);
id_type!(
    ModelId,
    "Provider-native gateway model identifier: 1..=255 UTF-8 bytes without control characters.",
    validate_model_id
);
id_type!(
    ProviderCredentialName,
    "Tenant-unique gateway provider credential name.",
    validate_token
);
id_type!(
    ProviderDeploymentName,
    "Tenant-unique gateway provider deployment name.",
    validate_token
);
id_type!(
    CredentialBindingName,
    "Operator-configured gateway credential binding name.",
    validate_token
);
id_type!(
    SecretBackendName,
    "Operator-configured external secret backend identity.",
    validate_token
);

/// Immutable tenant isolation key used by tenant-scoped Wyrd and Vala rows.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, schemars::JsonSchema,
)]
#[serde(transparent)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct DataTenantId(uuid::Uuid);

impl DataTenantId {
    /// Fixed `UUIDv7` of the platform system tenant (`wyrd-system`).
    ///
    /// It owns system-attributed data such as audit decisions that cannot be
    /// attributed to a caller's tenant. It is an ordinary valid tenant id, so
    /// every decoder accepts it without a special case.
    pub const SYSTEM_OWNER: DataTenantId = DataTenantId(uuid::Uuid::from_u128(
        0x0000_0000_0000_7000_8000_0000_0000_0000,
    ));

    /// Generate a UUIDv7-backed tenant isolation key.
    #[must_use]
    pub fn new_v7() -> Self {
        Self(uuid::Uuid::now_v7())
    }

    /// Build a tenant isolation key from a UUIDv7 value.
    ///
    /// # Errors
    /// Returns an error when the UUID is not version 7.
    pub fn new(value: uuid::Uuid) -> Result<Self, IdError> {
        if value.get_version_num() == 7 {
            Ok(Self(value))
        } else {
            Err(IdError::InvalidUuid7)
        }
    }

    /// Borrow the underlying UUID.
    #[must_use]
    pub fn as_uuid(&self) -> uuid::Uuid {
        self.0
    }
}

impl fmt::Display for DataTenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl FromStr for DataTenantId {
    type Err = IdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let uuid = uuid::Uuid::parse_str(value).map_err(|_| IdError::InvalidUuid7)?;
        Self::new(uuid)
    }
}

impl TryFrom<uuid::Uuid> for DataTenantId {
    type Error = IdError;

    fn try_from(value: uuid::Uuid) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<DataTenantId> for uuid::Uuid {
    fn from(value: DataTenantId) -> Self {
        value.0
    }
}

impl<'de> Deserialize<'de> for DataTenantId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = uuid::Uuid::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

/// Define a server-minted `UUIDv7` identity newtype.
///
/// Every generated type serializes as the canonical hyphenated UUID, mints
/// fresh values with [`Uuid::now_v7`], and refuses any non-v7 UUID on
/// construction, parsing, and deserialization, so a stored or submitted
/// identity of another version never becomes a typed value.
macro_rules! uuid7_id_type {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize,
            schemars::JsonSchema,
        )]
        #[serde(transparent)]
        #[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
        pub struct $name(Uuid);

        impl $name {
            /// Mint a fresh identity.
            #[must_use]
            pub fn new_v7() -> Self {
                Self(uuid::Uuid::now_v7())
            }

            /// Build an identity from a stored or decoded UUID.
            ///
            /// # Errors
            /// Returns [`IdError::InvalidUuid7`] when the UUID is not version 7.
            pub fn new(value: Uuid) -> Result<Self, IdError> {
                if value.get_version_num() == 7 {
                    Ok(Self(value))
                } else {
                    Err(IdError::InvalidUuid7)
                }
            }

            /// Return the underlying UUID.
            #[must_use]
            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl Display for $name {
            /// Render the canonical hyphenated UUID form used on the wire.
            fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
                Display::fmt(&self.0, f)
            }
        }

        impl FromStr for $name {
            /// The identifier refusal a malformed or non-v7 identity produces.
            type Err = IdError;

            /// Parse a path or query value, refusing a malformed or non-v7 UUID.
            ///
            /// # Errors
            /// Returns [`IdError::InvalidUuid7`] when `value` is not a UUID or
            /// is a UUID of any version other than 7.
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let uuid = uuid::Uuid::parse_str(value).map_err(|_| IdError::InvalidUuid7)?;
                Self::new(uuid)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            /// Decode a UUID and refuse any version other than 7.
            ///
            /// # Errors
            /// Returns the deserializer's error when the value is not a UUID,
            /// or a custom error carrying [`IdError::InvalidUuid7`] for a
            /// non-v7 UUID.
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = uuid::Uuid::deserialize(deserializer)?;
                Self::new(value).map_err(serde::de::Error::custom)
            }
        }
    };
}

uuid7_id_type!(
    /// Server-minted identity of one uploaded RUM source artifact.
    ///
    /// Keys the artifact's `wyrd.rum_source_artifacts` row and its private
    /// object; replacing the map for the same identity mints a new one.
    RumSourceArtifactId
);

uuid7_id_type!(
    /// Server-minted identity of one immutable tenant policy revision.
    ///
    /// The effective revision pins the tenant's complete evaluated policy,
    /// including protected operator rules, so a change from either source
    /// mints a new one. Distinct from the document's `schema_version`.
    TenantPolicyRevisionId
);

uuid7_id_type!(
    /// Server-minted identity of one immutable tenant resource-pricing
    /// revision.
    ///
    /// A usage estimate names the one revision pinned for its UTC calendar
    /// month. Distinct from the document's `schema_version` and from Gateway
    /// model-price versions.
    UsagePricingRevisionId
);

uuid7_id_type!(
    /// Server-minted identity of one subscription change.
    ///
    /// Reserved before the billing authority is asked to charge, and reused by
    /// every retry, so one change is charged and applied once.
    SubscriptionOperationId
);

uuid7_id_type!(
    /// Durable identity of one projected verification binding.
    ///
    /// A binding is an inline `verified_by` entry on a Service, one of its
    /// component occurrences, or a standalone Agent; it is never authored with
    /// its own name or identifier. Registration mints this `UUIDv7` on the
    /// first projection of the binding's natural key — tenant, exact owner
    /// Card UID, subject occurrence, and exact Verifier UID — and every later
    /// projection of that same key keeps it, so status, runs, and results
    /// address the binding stably.
    BindingId
);

uuid7_id_type!(
    /// Durable identity of one canonical Verification Result.
    ///
    /// Minted for a completed execution's result: its row in
    /// `bifrost.verification.executions` and its output in
    /// `bifrost.verification.execution_history` join on (`data_tenant_id`,
    /// `result_id`), and the settled execution points at it.
    VerificationResultId
);

uuid7_id_type!(
    /// Server-issued identity of one exact Verifier execution.
    ///
    /// The server mints it for every real-time or queued execution. One
    /// application Run can own many executions; scheduled executions have no
    /// Run. It keys the execution's `wyrd.verification_queue` row, its
    /// published lifecycle and history, and its Operator dispatches. Retries and
    /// lease reclaims keep it.
    ExecutionId
);

uuid7_id_type!(
    /// Identity of one piece of published deferred evidence.
    ///
    /// Named by its source repository, commit, input name, and content, so
    /// publishing the same content again for the same source answers the
    /// same id, and every subscriber that accepted it holds the same id.
    EvidenceId
);

uuid7_id_type!(
    /// Server-issued identity of one approval occurrence.
    ///
    /// Derived from the execution and the approval step's logical
    /// occurrence (step, fanout item, repeat iteration), so every attempt
    /// and recovery of the same execution reaching the same occurrence names
    /// the same approval, a fanout item or repeat iteration names another,
    /// and another execution, such as a newer pull request head, never
    /// shares one.
    ApprovalId
);

uuid7_id_type!(
    /// Durable identity of one Operator dispatch in `wyrd.operator_dispatches`.
    ///
    /// Settlement of a failed binding-created run mints one per distinct
    /// configured reaction. Every delivery retry keeps it, so it is also the
    /// idempotency key an external destination may honor.
    OperatorDispatchId
);

uuid7_id_type!(
    /// Durable identity of one tenant Operator connection.
    ///
    /// The server mints it on create; secret rotation, metadata updates,
    /// disable, and re-enable keep it, so destinations and HTTP reactions name the connection by its
    /// immutable name while management surfaces address it by this ID.
    OperatorConnectionId
);

uuid7_id_type!(
    /// Durable identity of one tenant notification destination.
    ///
    /// Bindings name a destination by its immutable name; declaration pins
    /// this ID, and grants and dispatch provenance address it.
    DestinationId
);

uuid7_id_type!(
    /// Durable identity of one notification destination test send.
    ///
    /// The server mints it before sending; it is the PagerDuty dedup key of
    /// the test event and the batch identity of the retained test record.
    DestinationTestId
);

uuid7_id_type!(
    /// Stable identity of a tenant's GitHub connection slot.
    ///
    /// Minted when the tenant first associates an installation and kept
    /// across disconnects and reconnects, so a GitHub-configuration grant
    /// names the same connection for the tenant's lifetime.
    GithubConnectionId
);

uuid7_id_type!(
    /// Durable identity of one scoped role binding.
    RoleBindingId
);

uuid7_id_type!(
    /// Durable identity of one optional local access group.
    AccessGroupId
);

uuid7_id_type!(
    /// Durable identity of one saved analytics asset: a saved query, chart,
    /// or dashboard. Revisions share it; a copy gets a new one.
    AnalyticsAssetId
);

/// Generate a UUIDv7 string for Wyrd-owned identifiers.
#[must_use]
pub fn uuid7() -> String {
    uuid::Uuid::new_v7(uuid::Timestamp::now(uuid::NoContext)).to_string()
}

fn validate_token(value: &str) -> Result<(), IdError> {
    validate_token_with_min(value, 3)
}

/// Accepts a canonical Wyrd name or an exact
/// [reserved identity](BUILTIN_PROVIDER_IDS).
///
/// The colon of a `builtin:` identity lies outside the name grammar, so a
/// tenant's own provider can never carry one and no other prefixed value is
/// accepted.
///
/// # Errors
///
/// Returns [`IdError::InvalidToken`] for any other value.
fn validate_provider(value: &str) -> Result<(), IdError> {
    if BUILTIN_PROVIDER_IDS.contains(&value) {
        Ok(())
    } else {
        validate_token(value)
    }
}

fn validate_card_token(value: &str) -> Result<(), IdError> {
    validate_token_with_min(value, 1)
}

fn validate_token_with_min(value: &str, min_len: usize) -> Result<(), IdError> {
    if value.len() < min_len || value.len() > 64 {
        return Err(IdError::InvalidToken);
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err(IdError::InvalidToken);
    };
    if !first.is_ascii_lowercase() {
        return Err(IdError::InvalidToken);
    }
    if chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-') {
        Ok(())
    } else {
        Err(IdError::InvalidToken)
    }
}

/// Accepts a positive decimal integer of at most 20 digits without a sign or
/// leading zero.
///
/// # Errors
///
/// Returns [`IdError::InvalidPositiveDecimal`] for any other value.
fn validate_positive_decimal(value: &str) -> Result<(), IdError> {
    if (1..=20).contains(&value.len())
        && !value.starts_with('0')
        && value.bytes().all(|byte| byte.is_ascii_digit())
    {
        Ok(())
    } else {
        Err(IdError::InvalidPositiveDecimal)
    }
}

/// Returns true when `value` matches the ASCII identifier grammar
/// `[a-zA-Z_][a-zA-Z0-9_]*` with no length cap.
///
/// Shared by [`validate_identifier`] (which adds the 64-byte identifier
/// ceiling) and [`crate::card::prompt::is_valid_parameter_name`] (which
/// permits arbitrary length), keeping `ids` free of any `card::prompt`
/// dependency.
#[must_use]
pub(crate) fn is_ascii_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Accepts an identifier matching `[a-zA-Z_][a-zA-Z0-9_]{0,63}`.
///
/// # Errors
///
/// Returns [`IdError::InvalidIdentifier`] for an empty, over-long, or
/// non-identifier value.
fn validate_identifier(value: &str) -> Result<(), IdError> {
    if value.len() <= 64 && is_ascii_identifier(value) {
        Ok(())
    } else {
        Err(IdError::InvalidIdentifier)
    }
}

/// Minimum character length of a [`TenantSlug`], shared with generated browser validation.
pub const TENANT_SLUG_MIN_LEN: usize = 1;

/// Maximum character length of a [`TenantSlug`], shared with generated browser validation.
pub const TENANT_SLUG_MAX_LEN: usize = 63;

/// Anchored regular expression grammar of [`TenantSlug`], shared with generated browser validation.
pub const TENANT_SLUG_PATTERN: &str = "^[a-z0-9][a-z0-9_-]{0,62}$";

fn validate_tenant_slug(value: &str) -> Result<(), IdError> {
    if !(TENANT_SLUG_MIN_LEN..=TENANT_SLUG_MAX_LEN).contains(&value.len()) {
        return Err(IdError::InvalidTenantSlug);
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err(IdError::InvalidTenantSlug);
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return Err(IdError::InvalidTenantSlug);
    }
    if chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-') {
        Ok(())
    } else {
        Err(IdError::InvalidTenantSlug)
    }
}

fn validate_uuid7(value: &str) -> Result<(), IdError> {
    let uuid = uuid::Uuid::parse_str(value).map_err(|_| IdError::InvalidUuid7)?;
    if uuid.get_version_num() == 7 {
        Ok(())
    } else {
        Err(IdError::InvalidUuid7)
    }
}

/// Accepts a provider-native model identifier.
///
/// Provider catalogs are open-ended, so the grammar only bounds the value to
/// 1..=255 UTF-8 bytes and rejects control characters; slashes are allowed.
///
/// # Errors
///
/// Returns [`IdError::InvalidModelId`] for an empty, over-long, or
/// control-character-bearing value.
fn validate_model_id(value: &str) -> Result<(), IdError> {
    if value.is_empty() || value.len() > 255 || value.chars().any(char::is_control) {
        return Err(IdError::InvalidModelId);
    }
    Ok(())
}

/// Accepts a caller group identity of 1..=256 UTF-8 bytes without whitespace
/// or control characters; slashes and other punctuation are allowed.
///
/// # Errors
///
/// Returns [`IdError::InvalidGroupId`] for an empty, over-long, whitespace- or
/// control-character-bearing value.
fn validate_group_id(value: &str) -> Result<(), IdError> {
    if value.is_empty()
        || value.len() > 256
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(IdError::InvalidGroupId);
    }
    Ok(())
}

fn validate_opaque(value: &str) -> Result<(), IdError> {
    if value.len() < 8 || value.len() > 256 || value.chars().any(char::is_whitespace) {
        return Err(IdError::InvalidOpaque);
    }
    Ok(())
}

/// Identifier validation failures.
#[derive(Debug, thiserror::Error)]
pub enum IdError {
    /// Human-readable token did not match `[a-z][a-z0-9_-]{2,63}`.
    #[error("identifier must match [a-z][a-z0-9_-]{{2,63}}")]
    InvalidToken,
    /// UID was not a UUIDv7.
    #[error("identifier must be a UUIDv7")]
    InvalidUuid7,
    /// Tenant slug did not match `[a-z0-9][a-z0-9_-]{0,62}`.
    #[error("tenant slug must match [a-z0-9][a-z0-9_-]{{0,62}}")]
    InvalidTenantSlug,
    /// Opaque identifier was empty, too long, too short, or contained whitespace.
    #[error("opaque identifier is invalid")]
    InvalidOpaque,
    /// Model identifier was empty, longer than 255 bytes, or held a control character.
    #[error("model identifier must be 1..=255 UTF-8 bytes without control characters")]
    InvalidModelId,
    /// Identifier did not match `[a-zA-Z_][a-zA-Z0-9_]{0,63}`.
    #[error("identifier must match [a-zA-Z_][a-zA-Z0-9_]{{0,63}}")]
    InvalidIdentifier,
    /// Group identity was empty, longer than 256 bytes, or held whitespace or
    /// a control character.
    #[error("group_id must be 1..=256 UTF-8 bytes without whitespace or control characters")]
    InvalidGroupId,
    /// Provider repository id was not a positive decimal integer.
    #[error("repository_id must be a positive decimal integer string without a leading zero")]
    InvalidPositiveDecimal,
}

#[cfg(test)]
mod tests {
    //! Identifier grammar acceptance and refusal.

    use super::*;

    /// Slot names use the identifier grammar so every SDK can pass them as
    /// named arguments and references can address them as dotted fields.
    ///
    /// # Panics
    /// Panics when the identifier grammar accepts or refuses the wrong names.
    #[test]
    fn slot_name_uses_identifier_grammar() {
        for valid in ["answer", "Policy_2", "_x"] {
            SlotName::new(valid).expect(valid);
        }
        for invalid in ["", "2x", "a-b", "a.b", "a b", &"x".repeat(65)] {
            assert!(SlotName::new(invalid).is_err(), "{invalid}");
        }
        assert!(serde_json::from_str::<SlotName>("\"a.b\"").is_err());
    }

    /// Group identities accept caller-chosen opaque values and refuse empty,
    /// over-long or whitespace-bearing ones.
    ///
    /// # Panics
    /// Panics when the group grammar accepts or refuses the wrong values.
    #[test]
    fn group_id_accepts_opaque_caller_values() {
        for valid in ["door-42", "order-123/chat-7", "x", &"g".repeat(256)] {
            GroupId::new(valid).expect(valid);
        }
        for invalid in ["", "a b", "a\nb", &"g".repeat(257)] {
            assert!(GroupId::new(invalid).is_err(), "{invalid:?}");
        }
    }

    /// Tenant slugs accept 1..=63 lowercase ASCII alphanumeric, underscore, or
    /// hyphen characters starting with an alphanumeric character and match the
    /// exported declarative constants.
    ///
    /// # Panics
    /// Panics when `TenantSlug` validation diverges from the declarative bounds.
    #[test]
    fn tenant_slug_grammar_matches_declarative_constants() {
        assert_eq!(TENANT_SLUG_MIN_LEN, 1);
        assert_eq!(TENANT_SLUG_MAX_LEN, 63);
        assert_eq!(TENANT_SLUG_PATTERN, "^[a-z0-9][a-z0-9_-]{0,62}$");
        for valid in [
            "a",
            "0",
            "acme",
            "team_1-a",
            &"a".repeat(TENANT_SLUG_MAX_LEN),
        ] {
            TenantSlug::new(valid).expect(valid);
        }
        for invalid in [
            "",
            "Acme",
            "-acme",
            "_acme",
            "acme!",
            "a/b",
            "a b",
            &"a".repeat(TENANT_SLUG_MAX_LEN + 1),
        ] {
            assert!(TenantSlug::new(invalid).is_err(), "{invalid}");
        }
    }

    /// Execution identities are server-minted `UUIDv7` values.
    ///
    /// # Panics
    /// Panics when a non-v7 UUID is accepted.
    #[test]
    fn execution_id_requires_uuid7() {
        let minted = ExecutionId::new_v7();
        assert_eq!(
            minted
                .to_string()
                .parse::<ExecutionId>()
                .expect("round trip"),
            minted
        );
        assert!(Uuid::nil().to_string().parse::<ExecutionId>().is_err());
    }

    /// Both `validate_identifier` and `is_valid_parameter_name` reject the same
    /// invalid characters, while only the ID path enforces the 64-byte cap.
    ///
    /// # Panics
    /// Panics when an invalid identifier is accepted or the 64-byte cap
    /// diverges from contract.
    #[test]
    fn identifier_and_parameter_name_share_grammar_with_id_length_cap() {
        use crate::card::prompt::is_valid_parameter_name;

        for valid in ["a", "_", "_a1", "Foo_Bar_9", &"a".repeat(64)] {
            assert!(is_valid_parameter_name(valid), "{valid}");
            validate_identifier(valid).expect(valid);
        }

        for invalid in ["", "0abc", "a-b", "a.b", "a b", "é", "a/b"] {
            assert!(!is_valid_parameter_name(invalid), "{invalid}");
            assert!(validate_identifier(invalid).is_err(), "{invalid}");
        }

        let long = "a".repeat(65);
        assert!(
            is_valid_parameter_name(&long),
            "prompt parameter names are not capped at 64 bytes"
        );
        assert!(
            matches!(validate_identifier(&long), Err(IdError::InvalidIdentifier)),
            "identifiers enforce the 64-byte ceiling"
        );
    }
}
