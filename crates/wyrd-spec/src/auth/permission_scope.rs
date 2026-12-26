//! Typed object half of one Wyrd operation/object RBAC grant.
//!
//! Wyrd RBAC is `(resource, action, scope)`. This module owns the `scope` axis:
//! the closed, domain-tagged union naming *which objects* a grant reaches. It
//! lives in the contract layer because the shape is persisted in role
//! bindings, credential ceilings, and accepted execution authority, projected
//! into generated schemas, and read by clients.
//!
//! Scope is required on every permission. A grant that targets no object uses
//! [`PermissionScope::All`], which covers every object of the permission's own
//! resource and action inside the verified tenant and never widens either of
//! those axes.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::card::agent::ToolId;
use crate::envelope::CardKind;
use crate::ids::{
    AnalyticsAssetId, CardName, CardUid, DestinationId, GithubConnectionId, ModelId,
    OperatorConnectionId, ProviderDeploymentName,
};

/// Longest accepted catalog or schema identifier segment.
const MAX_IDENTIFIER_LEN: usize = 63;

/// Why one permission scope is not a valid object identity.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PermissionScopeError {
    /// A catalog or schema segment is empty, over-long, or carries characters
    /// that are not valid in a Bifrost namespace segment.
    #[error("permission scope {field} is not a valid identifier: {value:?}")]
    InvalidIdentifier {
        /// Which component of the scope failed validation.
        field: &'static str,
        /// The rejected value, retained so the operator can see what was stored.
        value: String,
    },
    /// A Card scope names a kind that can never be registered.
    #[error("permission scope names Card kind {kind}, which is not registrable")]
    UnregistrableCardKind {
        /// The rejected kind, as its wire spelling.
        kind: String,
    },
}

/// Objects one permission grant reaches.
///
/// Domain-tagged rather than a shared string object language: a future Wyrd
/// domain that needs object scope adds its own typed variant instead of
/// overloading someone else's identity spelling.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PermissionScope {
    /// Every object of the covered resource and action.
    All,
    /// One Bifrost schema or table.
    Bifrost(BifrostPermissionScope),
    /// One gateway deployment or exact deployment/model pair.
    Gateway(GatewayAccess),
    /// One Card family, or one exact version of it.
    Card(CardPermissionScope),
    /// One workspace notification destination, by its stable ID.
    Destination(DestinationId),
    /// One credential-bearing delivery connection, by its stable ID.
    Connection(OperatorConnectionId),
    /// The tenant's GitHub connection, by its stable connection id.
    GithubConnection(GithubConnectionId),
    /// One exact Agent tool, never a prefix or path: a built-in, or an
    /// external tool by its exact `Mcp` Card UID and upstream name.
    Tool(ToolId),
    /// One saved analytics asset, every revision of it.
    Analytics(AnalyticsAssetId),
}

/// The Card objects one grant reaches.
///
/// Family identity is tenant + kind + name, so a family grant covers every
/// existing and future version and the retained history of deleted ones. An
/// exact version follows its UID and never a replacement version. The exact
/// variant carries its trusted family so family coverage is a pure
/// comparison; the server derives that family from its own Card state or
/// retained admission metadata, never from a caller's assertion.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CardPermissionScope {
    /// Every version of one Card family.
    Family {
        /// Card kind of the family.
        kind: CardKind,
        /// Card name of the family.
        name: CardName,
    },
    /// One exact Card version, with its trusted family.
    Version {
        /// Card kind of the version's family.
        kind: CardKind,
        /// Card name of the version's family.
        name: CardName,
        /// Exact immutable version UID.
        uid: CardUid,
    },
}

impl CardPermissionScope {
    /// The exact-version scope of `uid` in family `kind`/`name`.
    #[must_use]
    pub const fn version(kind: CardKind, name: CardName, uid: CardUid) -> Self {
        Self::Version { kind, name, uid }
    }

    /// The family scope of `kind`/`name`.
    #[must_use]
    pub const fn family(kind: CardKind, name: CardName) -> Self {
        Self::Family { kind, name }
    }

    /// The exact-version scope of `uid` in the trusted family `reference`
    /// names. Callers pass a reference the server resolved, never one a
    /// caller supplied.
    #[must_use]
    pub fn exact(reference: &crate::reference::CardRef, uid: CardUid) -> Self {
        Self::version(reference.kind.clone(), reference.name.clone(), uid)
    }

    /// The family kind this scope names.
    #[must_use]
    pub const fn kind(&self) -> &CardKind {
        match self {
            Self::Family { kind, .. } | Self::Version { kind, .. } => kind,
        }
    }

    /// The family name this scope names.
    #[must_use]
    pub const fn name(&self) -> &CardName {
        match self {
            Self::Family { name, .. } | Self::Version { name, .. } => name,
        }
    }

    /// True when this Card scope's objects include every object `required` names.
    ///
    /// A family covers itself and every exact version of that family; an
    /// exact version covers only the same UID in the same family and never
    /// the family.
    #[must_use]
    pub fn covers(&self, required: &Self) -> bool {
        match (self, required) {
            (Self::Family { .. }, _) => {
                self.kind() == required.kind() && self.name() == required.name()
            }
            (Self::Version { .. }, Self::Version { .. }) => self == required,
            (Self::Version { .. }, Self::Family { .. }) => false,
        }
    }

    /// Rejects a Card scope naming a kind that can never be registered.
    ///
    /// # Errors
    ///
    /// Returns [`PermissionScopeError::UnregistrableCardKind`] for
    /// [`CardKind::External`].
    pub fn validate(&self) -> Result<(), PermissionScopeError> {
        if *self.kind() == CardKind::External {
            return Err(PermissionScopeError::UnregistrableCardKind {
                kind: self.kind().wire_name().to_owned(),
            });
        }
        Ok(())
    }
}

/// The gateway deployment objects one invoke grant reaches.
///
/// A deployment grant covers every model that deployment permits; a model
/// grant covers only the exact deployment/model pair. Identities are the same
/// typed values call addressing uses. Unlike the unscoped `all` grant, either
/// variant also reaches a `granted` deployment.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum GatewayAccess {
    /// Every model one deployment permits.
    Deployment {
        /// Covered deployment.
        deployment: ProviderDeploymentName,
    },
    /// One exact model addressed through one deployment.
    Model {
        /// Deployment serving the model.
        deployment: ProviderDeploymentName,
        /// Provider-native model identifier.
        model: ModelId,
    },
}

impl GatewayAccess {
    /// True when this gateway grant's objects include every object `required` names.
    #[must_use]
    pub fn covers(&self, required: &Self) -> bool {
        match (self, required) {
            (
                Self::Deployment { deployment },
                Self::Deployment {
                    deployment: required,
                }
                | Self::Model {
                    deployment: required,
                    ..
                },
            ) => deployment == required,
            (Self::Model { .. }, Self::Model { .. }) => self == required,
            (Self::Model { .. }, Self::Deployment { .. }) => false,
        }
    }
}

/// The Bifrost objects one grant reaches.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum BifrostPermissionScope {
    /// Every table currently or later resolved beneath one catalog/schema pair.
    Schema(BifrostSchemaScope),
    /// Exactly one registered table, identified by its stable server-managed UID.
    Table(BifrostTableScope),
}

/// One canonical Bifrost catalog and schema pair.
///
/// These are the *logical* names a caller writes in SQL — catalog `bifrost`,
/// schema `logs` — not the flattened internal namespace (`bifrost.logs`) and not
/// the physical Iceberg catalog name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct BifrostSchemaScope {
    /// Logical catalog, `vala` for every table Bifrost serves today.
    pub catalog: String,
    /// Logical schema beneath the catalog, such as `logs` or `traces`.
    pub schema: String,
}

/// One exact registered Bifrost table.
///
/// The UID is the authority: it is assigned at registration and never reused,
/// so a grant does not follow a dropped-and-recreated table of the same name.
/// The catalog and schema ride alongside it so the synchronous checker can
/// evaluate schema containment without a catalog lookup.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct BifrostTableScope {
    /// Logical catalog the table resolves under.
    pub catalog: String,
    /// Logical schema the table resolves under.
    pub schema: String,
    /// Stable server-managed table UID.
    pub table_uid: Uuid,
}

impl PermissionScope {
    /// True when this scope's objects include every object `required` names.
    ///
    /// [`Self::All`] covers everything; an object scope never covers `All`,
    /// because "all objects" is strictly wider than any single object. A Card
    /// family covers its versions; a destination, connection, or tool scope
    /// covers only that same object.
    #[must_use]
    pub fn covers(&self, required: &Self) -> bool {
        match (self, required) {
            (Self::All, _) => true,
            (Self::Bifrost(granted), Self::Bifrost(required)) => granted.covers(required),
            (Self::Gateway(granted), Self::Gateway(required)) => granted.covers(required),
            (Self::Card(granted), Self::Card(required)) => granted.covers(required),
            (Self::Destination(granted), Self::Destination(required)) => granted == required,
            (Self::Connection(granted), Self::Connection(required)) => granted == required,
            (Self::GithubConnection(granted), Self::GithubConnection(required)) => {
                granted == required
            }
            (Self::Tool(granted), Self::Tool(required)) => granted == required,
            (Self::Analytics(granted), Self::Analytics(required)) => granted == required,
            (
                Self::Bifrost(_)
                | Self::Gateway(_)
                | Self::Card(_)
                | Self::Destination(_)
                | Self::Connection(_)
                | Self::GithubConnection(_)
                | Self::Tool(_)
                | Self::Analytics(_),
                _,
            ) => false,
        }
    }

    /// The Card scope this object scope names, if it names Cards.
    #[must_use]
    pub const fn card(&self) -> Option<&CardPermissionScope> {
        match self {
            Self::Card(scope) => Some(scope),
            _ => None,
        }
    }

    /// True when this scope names a Bifrost object rather than every object.
    #[must_use]
    pub const fn is_bifrost(&self) -> bool {
        matches!(self, Self::Bifrost(_))
    }

    /// True when this scope names a gateway deployment or model.
    #[must_use]
    pub const fn is_gateway(&self) -> bool {
        matches!(self, Self::Gateway(_))
    }

    /// Rejects a scope whose object identity is malformed.
    ///
    /// # Errors
    ///
    /// Returns [`PermissionScopeError::InvalidIdentifier`] when a catalog or
    /// schema segment is empty, longer than 63 characters, or contains anything
    /// other than ASCII alphanumerics, `_`, or `-`, and
    /// [`PermissionScopeError::UnregistrableCardKind`] for a Card scope on a
    /// kind that is never registered. Gateway, GitHub connection, Card name,
    /// and UID identities are validated when their typed ids decode.
    pub fn validate(&self) -> Result<(), PermissionScopeError> {
        match self {
            Self::All
            | Self::Gateway(_)
            | Self::Destination(_)
            | Self::Connection(_)
            | Self::GithubConnection(_)
            | Self::Tool(_)
            | Self::Analytics(_) => Ok(()),
            Self::Bifrost(scope) => scope.validate(),
            Self::Card(scope) => scope.validate(),
        }
    }
}

impl BifrostPermissionScope {
    /// True when this Bifrost scope's objects include every object `required` names.
    #[must_use]
    pub fn covers(&self, required: &Self) -> bool {
        match (self, required) {
            (Self::Schema(granted), Self::Schema(required)) => granted == required,
            (Self::Schema(granted), Self::Table(required)) => {
                granted.catalog == required.catalog && granted.schema == required.schema
            }
            (Self::Table(granted), Self::Table(required)) => granted == required,
            (Self::Table(_), Self::Schema(_)) => false,
        }
    }

    /// Rejects a Bifrost scope whose catalog or schema identity is malformed.
    ///
    /// # Errors
    ///
    /// Returns [`PermissionScopeError::InvalidIdentifier`] for an empty,
    /// over-long, or non-identifier catalog or schema segment.
    pub fn validate(&self) -> Result<(), PermissionScopeError> {
        let (catalog, schema) = match self {
            Self::Schema(scope) => (&scope.catalog, &scope.schema),
            Self::Table(scope) => (&scope.catalog, &scope.schema),
        };
        validate_identifier("catalog", catalog)?;
        validate_identifier("schema", schema)
    }

    /// Borrows the logical catalog this scope names.
    #[must_use]
    pub fn catalog(&self) -> &str {
        match self {
            Self::Schema(scope) => &scope.catalog,
            Self::Table(scope) => &scope.catalog,
        }
    }

    /// Borrows the logical schema this scope names.
    #[must_use]
    pub fn schema(&self) -> &str {
        match self {
            Self::Schema(scope) => &scope.schema,
            Self::Table(scope) => &scope.schema,
        }
    }
}

/// Rejects a catalog or schema segment that is not a safe namespace identifier.
///
/// # Errors
///
/// Returns [`PermissionScopeError::InvalidIdentifier`] naming `field` when
/// `value` is empty, longer than 63 characters, or carries a character outside
/// ASCII alphanumerics, `_`, and `-`.
fn validate_identifier(field: &'static str, value: &str) -> Result<(), PermissionScopeError> {
    let valid = !value.is_empty()
        && value.len() <= MAX_IDENTIFIER_LEN
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '-'
        });
    if valid {
        Ok(())
    } else {
        Err(PermissionScopeError::InvalidIdentifier {
            field,
            value: value.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BifrostPermissionScope, BifrostSchemaScope, BifrostTableScope, PermissionScope,
        PermissionScopeError,
    };
    use uuid::Uuid;

    /// Builds one table scope under `bifrost` for the supplied schema and UID.
    fn table(schema: &str, uid: Uuid) -> PermissionScope {
        PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
            catalog: "bifrost".to_owned(),
            schema: schema.to_owned(),
            table_uid: uid,
        }))
    }

    /// Builds one schema scope under `bifrost` for the supplied schema.
    fn schema(schema: &str) -> PermissionScope {
        PermissionScope::Bifrost(BifrostPermissionScope::Schema(BifrostSchemaScope {
            catalog: "bifrost".to_owned(),
            schema: schema.to_owned(),
        }))
    }

    /// Proves `All` is the top of the object lattice: it covers every scope and
    /// no narrower scope can ever satisfy an object-wide requirement.
    #[test]
    fn all_covers_every_object_and_is_covered_by_nothing_narrower() {
        let uid = Uuid::from_u128(1);

        assert!(PermissionScope::All.covers(&PermissionScope::All));
        assert!(PermissionScope::All.covers(&schema("logs")));
        assert!(PermissionScope::All.covers(&table("logs", uid)));
        assert!(!schema("logs").covers(&PermissionScope::All));
        assert!(!table("logs", uid).covers(&PermissionScope::All));
    }

    /// Proves a schema grant reaches current and future tables beneath exactly
    /// that catalog/schema pair, and never another schema.
    #[test]
    fn schema_scope_covers_every_table_in_that_exact_schema() {
        let one = Uuid::from_u128(1);
        let two = Uuid::from_u128(2);

        assert!(schema("logs").covers(&table("logs", one)));
        assert!(schema("logs").covers(&table("logs", two)));
        assert!(!schema("logs").covers(&table("traces", one)));
        assert!(!schema("logs").covers(&schema("traces")));
    }

    /// Proves a table grant follows the stable UID alone: it covers no sibling
    /// table and never widens back to its own schema.
    #[test]
    fn table_scope_covers_only_the_exact_uid() {
        let one = Uuid::from_u128(1);
        let two = Uuid::from_u128(2);

        assert!(table("traces", one).covers(&table("traces", one)));
        assert!(!table("traces", one).covers(&table("traces", two)));
        assert!(!table("traces", one).covers(&schema("traces")));
    }

    /// Proves the persisted scope JSON is exactly the approved domain-tagged
    /// projection, so the wire form cannot drift from the spec.
    ///
    /// # Panics
    /// Panics when a scope fails to serialize or the `all`, schema, or table
    /// scope JSON differs from its approved projection.
    #[test]
    fn scope_json_matches_the_approved_projection() {
        let uid = Uuid::from_u128(0x1234);

        assert_eq!(
            serde_json::to_value(PermissionScope::All).expect("all serializes"),
            serde_json::json!("all")
        );
        assert_eq!(
            serde_json::to_value(schema("logs")).expect("schema scope serializes"),
            serde_json::json!({"bifrost": {"schema": {"catalog": "bifrost", "schema": "logs"}}})
        );
        assert_eq!(
            serde_json::to_value(table("traces", uid)).expect("table scope serializes"),
            serde_json::json!({
                "bifrost": {"table": {
                    "catalog": "bifrost",
                    "schema": "traces",
                    "table_uid": uid.to_string(),
                }}
            })
        );
    }

    /// Proves object identities are validated, not merely parsed: an empty or
    /// over-long segment and a flattened namespace are all refused.
    ///
    /// # Panics
    /// Panics when `all` or a valid schema scope fails validation, an empty
    /// schema is not refused as an invalid `schema` identifier, or a flattened
    /// catalog or 64-character schema segment validates.
    #[test]
    fn malformed_identities_are_rejected() {
        assert!(PermissionScope::All.validate().is_ok());
        assert!(schema("logs").validate().is_ok());
        assert_eq!(
            schema("").validate(),
            Err(PermissionScopeError::InvalidIdentifier {
                field: "schema",
                value: String::new(),
            })
        );
        assert!(
            PermissionScope::Bifrost(BifrostPermissionScope::Schema(BifrostSchemaScope {
                catalog: "bifrost.logs".to_owned(),
                schema: "logs".to_owned(),
            }))
            .validate()
            .is_err(),
            "a flattened namespace is not a catalog identifier"
        );
        assert!(
            schema(&"x".repeat(64)).validate().is_err(),
            "an over-long schema segment is rejected"
        );
    }

    /// Proves a deployment grant covers that deployment's models and a model
    /// grant covers only its exact pair, with the approved wire projection.
    ///
    /// # Panics
    /// Panics when a fixture name is invalid or a scope covers another set of
    /// models.
    #[test]
    fn gateway_scope_covers_deployment_models_and_exact_pairs() {
        use super::GatewayAccess;
        use crate::ids::{ModelId, ProviderDeploymentName};
        let provider = |name: &str| {
            PermissionScope::Gateway(GatewayAccess::Deployment {
                deployment: ProviderDeploymentName::new(name).expect("valid deployment"),
            })
        };
        let model = |name: &str, model: &str| {
            PermissionScope::Gateway(GatewayAccess::Model {
                deployment: ProviderDeploymentName::new(name).expect("valid deployment"),
                model: ModelId::new(model).expect("valid model"),
            })
        };

        assert!(provider("openai").covers(&model("openai", "gpt-4o")));
        assert!(provider("openai").covers(&provider("openai")));
        assert!(!provider("openai").covers(&model("anthropic", "claude")));
        assert!(model("openai", "gpt-4o").covers(&model("openai", "gpt-4o")));
        assert!(!model("openai", "gpt-4o").covers(&model("openai", "gpt-4.1")));
        assert!(!model("openai", "gpt-4o").covers(&provider("openai")));
        assert!(!provider("openai").covers(&PermissionScope::All));
        assert!(!provider("openai").covers(&schema("logs")));
        assert!(!schema("logs").covers(&provider("openai")));
        assert!(PermissionScope::All.covers(&model("openai", "gpt-4o")));
        assert_eq!(
            serde_json::to_value(model("openai", "gpt-4o")).expect("scope serializes"),
            serde_json::json!({"gateway": {"model": {"deployment": "openai", "model": "gpt-4o"}}})
        );
        assert!(
            serde_json::from_value::<PermissionScope>(
                serde_json::json!({"gateway": {"deployment": {"deployment": "OpenAI"}}})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<PermissionScope>(
                serde_json::json!({"gateway": {"provider": {"provider": "openai"}}})
            )
            .is_err(),
            "the retired provider scope does not decode"
        );
    }

    /// Proves an external tool grant covers only its exact Card UID and
    /// upstream name, never another version's UID, another tool, or a
    /// built-in, while `All` covers it, with the approved wire projection.
    ///
    /// # Panics
    /// Panics when a scope covers another tool or the wire form differs.
    #[test]
    fn external_tool_scope_covers_only_its_exact_card_and_tool() {
        use crate::card::agent::{BuiltinTool, ExternalTool, ToolId};
        use crate::ids::CardUid;
        let uid = |text: &str| CardUid::new(text).expect("a UUIDv7");
        let first = uid("01890a5d-ac96-774b-bcce-b302099a8057");
        let second = uid("01890a5d-ac96-774b-bcce-b302099a8058");
        let external = |uid: &CardUid, tool: &str| {
            PermissionScope::Tool(ToolId::External(ExternalTool {
                mcp_card_uid: uid.clone(),
                tool: tool.to_owned(),
            }))
        };
        let builtin = PermissionScope::Tool(BuiltinTool::CardsGet.into());

        assert!(external(&first, "get_run").covers(&external(&first, "get_run")));
        assert!(!external(&first, "get_run").covers(&external(&second, "get_run")));
        assert!(!external(&first, "get_run").covers(&external(&first, "list_runs")));
        assert!(!external(&first, "cards.get").covers(&builtin));
        assert!(!builtin.covers(&external(&first, "cards.get")));
        assert!(PermissionScope::All.covers(&external(&first, "get_run")));
        let wire = serde_json::json!({
            "tool": {"mcp_card_uid": first.to_string(), "tool": "get_run"}
        });
        assert_eq!(
            serde_json::to_value(external(&first, "get_run")).expect("scope serializes"),
            wire
        );
        assert_eq!(
            serde_json::from_value::<PermissionScope>(wire).expect("scope decodes"),
            external(&first, "get_run")
        );
        assert_eq!(
            serde_json::to_value(&builtin).expect("scope serializes"),
            serde_json::json!({"tool": "cards.get"})
        );
    }

    /// Proves a non-UUID table identity fails at decode, so no unresolvable
    /// object identity can reach the synchronous checker.
    ///
    /// # Panics
    /// Panics when the non-UUID table identity decodes or its decode error
    /// does not name the UUID.
    #[test]
    fn malformed_table_identity_is_rejected_at_decode() {
        let error = serde_json::from_value::<PermissionScope>(serde_json::json!({
            "bifrost": {"table": {"catalog": "bifrost", "schema": "traces", "table_uid": "not-a-uid"}}
        }))
        .expect_err("a non-UUID table identity does not decode");

        assert!(error.to_string().contains("UUID") || error.to_string().contains("uuid"));
    }
}
