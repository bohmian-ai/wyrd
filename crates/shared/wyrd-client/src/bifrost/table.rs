//! The table a Bifrost writer binds to, and the optional correlation one row
//! carries.
//!
//! [`TableConfig`] is the single client-side description of one Bifrost table:
//! its `<namespace>.<name>` identity, the user columns the caller declares, and
//! the physical layout it asks the server to create. Every language SDK builds
//! one of these and hands it to [`crate::bifrost::Bifrost`]; none of them re-derive the
//! schema mapping, which belongs to `wyrd-queue`, or the table identity, which
//! belongs to the server.

use std::sync::Arc;

use crate::WyrdClient;
use arrow_schema::SchemaRef;
use serde::{Deserialize, Serialize};
use wyrd_spec::ids::CardUid;
use wyrd_spec::vala::api::{
    BifrostTableDescription, CompactionTypeWire, FieldSpec, PhysicalLayoutWire,
    RegisterTableRequest, RegisterTableResponse,
};
use wyrd_spec::vala::ids::{RunId, TableVersion};

use crate::bifrost::query::BifrostClientError;

/// The server-authoritative identity of a registered table.
///
/// Minted by the server on register and echoed by describe. The client never
/// computes either half: a client-side fingerprint would be a second authority
/// for one identity and would drift the moment the schema mapping changes on
/// either side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedTable {
    /// Lower-case hex of the 16-byte table uid.
    pub table_uid: String,
    /// Lower-case hex of the 32-byte user-schema fingerprint.
    pub fingerprint: String,
    /// The table version the server answered with; every batch written
    /// through this binding names it.
    pub table_version: TableVersion,
}

/// One Bifrost table a writer is bound to.
///
/// A config is inert until [`crate::bifrost::Bifrost::register`] or
/// [`TableConfig::describe`] resolves it against the server; until then
/// [`TableConfig::resolved`] is `None`.
///
/// The declared schema holds **user columns only**. Correlation inputs
/// (`subject_card_uid`, `run_id`) and managed columns (`wyrd_*`, `sub_principal_id`,
/// `act_principal_id`) are appended by the producer and the server
/// respectively, so declaring one here is a reserved name error rather than a
/// way to control it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(into = "TableConfigWire", try_from = "TableConfigWire")]
pub struct TableConfig {
    /// Target namespace, the half of the FQN before the final dot.
    namespace: String,
    /// Table name, the half of the FQN after the final dot.
    name: String,
    /// The user columns this config declares, in declaration order.
    user_schema: SchemaRef,
    /// The layout to request at register time; `None` takes the server default.
    physical_layout: Option<PhysicalLayoutWire>,
    /// Explicit Forge compaction file target; `None` follows the deployment
    /// default.
    compaction_target_file_size_bytes: Option<u64>,
    /// Explicit Forge compaction type; `None` compacts with the `small-files`
    /// default.
    compaction_type: Option<CompactionTypeWire>,
    /// Server-assigned once registered or described; `None` while inert.
    resolved: Option<ResolvedTable>,
    /// The current table version a bind-time describe found for this
    /// declaration, without claiming the server's identity for its columns.
    ///
    /// Local to this process and never serialized: a declaration whose
    /// columns differ from the registered ones still writes at this version
    /// and the server refuses its batches, while [`Self::resolved`] stays
    /// `None` until register or describe answers this exact declaration.
    bound_version: Option<TableVersion>,
}

impl TableConfig {
    /// Build a config from an explicit Arrow schema.
    ///
    /// The precision path: a caller who needs `Int32`, `Decimal128`, or
    /// `FixedSizeBinary` supplies Arrow directly, exactly as
    /// [`wyrd_types::arrow_schema_to_fieldspec`] documents.
    ///
    /// # Arguments
    /// * `fqn` - The table's `<namespace>.<name>`.
    /// * `schema` - The user columns, excluding reserved and correlation columns.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostClientError::Queue`] with code `WYRD_VALA_400_SCHEMA_PARSE`
    /// when `fqn` is not `<namespace>.<name>`, and
    /// `WYRD_VALA_400_BIFROST_RESERVED_COLUMN` when a column uses a reserved
    /// `wyrd_*`, `subject_card_uid`, or `run_id` name, and
    /// `WYRD_VALA_400_BIFROST_UNSUPPORTED_TYPE` naming the field and type when
    /// a column's Arrow type has no wire form or no Iceberg column
    /// ([`wyrd_types::schema::check_supported`]) — before any request is sent.
    pub fn from_arrow(fqn: &str, schema: SchemaRef) -> Result<Self, BifrostClientError> {
        let (namespace, name) = split_fqn(fqn)?;
        reject_reserved_columns(&schema)?;
        wyrd_types::arrow_schema_to_fieldspec(&schema)?;
        Ok(Self {
            namespace,
            name,
            user_schema: schema,
            physical_layout: None,
            compaction_target_file_size_bytes: None,
            compaction_type: None,
            resolved: None,
            bound_version: None,
        })
    }

    /// Build a config from a JSON Schema document.
    ///
    /// This is the Pydantic (`model_json_schema()`) and Zod
    /// (`z.toJSONSchema()`) door. Mapping is delegated verbatim to
    /// [`wyrd_types::json_schema_to_arrow`], the single owner of the
    /// JSON-Schema-to-Arrow table, so all three languages agree on the columns
    /// one model produces.
    ///
    /// # Arguments
    /// * `fqn` - The table's `<namespace>.<name>`.
    /// * `schema` - A JSON Schema object document describing the user columns.
    ///
    /// # Errors
    ///
    /// As [`TableConfig::from_arrow`], plus a schema-parse failure for a
    /// model allowing undeclared keys beside its declared properties, an
    /// unsupported JSON-Schema type, or an unresolvable `$ref`.
    pub fn from_json_schema(
        fqn: &str,
        schema: &serde_json::Value,
    ) -> Result<Self, BifrostClientError> {
        let arrow = wyrd_types::json_schema_to_arrow(schema)?;
        Self::from_arrow(fqn, Arc::new(arrow))
    }

    /// Build a config from a Rust type that derives [`schemars::JsonSchema`].
    ///
    /// The Rust twin of the Pydantic and Zod doors: `from_model::<Prediction>`
    /// is [`TableConfig::from_json_schema`] over `schemars::schema_for!(T)`, so
    /// a Rust struct, a Pydantic model, and a Zod object that describe the same
    /// columns reach the same Arrow schema through the same single mapper.
    ///
    /// The declared type must be a struct; a nested struct becomes a Struct
    /// column, a `Vec<T>` a List, and `serde_json::Value` or
    /// `HashMap<String, T>` a Variant.
    ///
    /// # Arguments
    /// * `fqn` - The table's `<namespace>.<name>`.
    ///
    /// # Errors
    ///
    /// As [`TableConfig::from_json_schema`].
    pub fn from_model<T: schemars::JsonSchema>(fqn: &str) -> Result<Self, BifrostClientError> {
        let schema = serde_json::to_value(schemars::schema_for!(T)).map_err(|error| {
            wyrd_queue::WyrdQueueError::SchemaParse(format!(
                "model schema is not representable as JSON: {error}"
            ))
        })?;
        Self::from_json_schema(fqn, &schema)
    }

    /// Fetch an already-registered table's config by name.
    ///
    /// Reads `GET /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}` and takes the schema
    /// from the description's `user_fields`, so a writer joining an existing
    /// table never restates a schema it does not own. The returned config is
    /// already resolved and carries the server's own physical layout.
    ///
    /// # Arguments
    /// * `client` - The client the describe request is sent as, used as given.
    /// * `fqn` - The registered table's `<namespace>.<name>`.
    ///
    /// # Errors
    ///
    /// Returns the stable not-found, authentication, authorization,
    /// availability, or protocol error the server reported, or a schema-parse
    /// error when the description cannot be mapped back to Arrow.
    ///
    /// # Cancellation
    ///
    /// Abandoning the future leaves no server state behind; describe is a read.
    pub async fn describe_with(client: &WyrdClient, fqn: &str) -> Result<Self, BifrostClientError> {
        let (namespace, name) = split_fqn(fqn)?;
        let description = crate::bifrost::query::QueryClient::new(client)
            .describe_table(&namespace, &name)
            .await?;
        Self::from_description(&description)
    }

    /// As [`TableConfig::describe_with`], acting as the ambient client
    /// [`WyrdClient::from_global`] resolves.
    ///
    /// # Arguments
    /// * `fqn` - The registered table's `<namespace>.<name>`.
    ///
    /// # Errors
    ///
    /// As [`TableConfig::describe_with`], plus the configuration error or the
    /// stable no-credentials error when the ambient client cannot be resolved.
    pub async fn describe(fqn: &str) -> Result<Self, BifrostClientError> {
        let client = WyrdClient::from_global().map_err(BifrostClientError::from)?;
        Self::describe_with(&client, fqn).await
    }

    /// Project one server description onto a resolved config.
    ///
    /// Only `user_fields` become the declared schema: the correlation and
    /// managed classes are what the write path appends, and re-declaring them
    /// here would double them in the sealed batch.
    ///
    /// # Errors
    ///
    /// Returns a schema-parse error when a described column's type cannot be
    /// mapped back onto Arrow.
    pub(crate) fn from_description(
        description: &BifrostTableDescription,
    ) -> Result<Self, BifrostClientError> {
        let user_schema = wyrd_types::fieldspec_to_arrow(&description.user_fields)?;
        Ok(Self {
            namespace: description.entry.namespace.clone(),
            name: description.entry.name.clone(),
            user_schema: Arc::new(user_schema),
            physical_layout: Some(description.physical_layout.clone()),
            compaction_target_file_size_bytes: description.compaction_target_file_size_bytes,
            compaction_type: description.compaction_type,
            resolved: Some(ResolvedTable {
                table_uid: description.entry.table_uid.clone(),
                fingerprint: description.entry.fingerprint.clone(),
                table_version: description.table_version,
            }),
            bound_version: None,
        })
    }

    /// Declare the physical layout the register call should request.
    ///
    /// Omitted, the server resolves `hour(wyrd_ingested_at)`,
    /// `wyrd_ingested_at` descending nulls-last, and no Bloom columns.
    /// A layout's `time_column` names the non-null timestamp column that
    /// partitions the table and leads its default sort order.
    ///
    /// # Arguments
    /// * `layout` - The partitioning, sort, and Bloom layout to request at register.
    #[must_use]
    pub fn with_layout(mut self, layout: PhysicalLayoutWire) -> Self {
        self.physical_layout = Some(layout);
        self
    }

    /// Declare the soft file target Forge compacts this table toward, in bytes.
    ///
    /// Omitted, the table follows the Forge deployment default (1 GiB unless
    /// the operator moved it). The server refuses a target below the 128 MiB
    /// row-group target with `WYRD_VALA_400_BIFROST_INVALID_COMPACTION_TARGET`,
    /// and a re-register whose target differs from the stored one with
    /// `WYRD_VALA_409_BIFROST_COMPACTION_TARGET_MISMATCH`.
    ///
    /// # Arguments
    /// * `bytes` - The soft compaction file target, in bytes; at least 128 MiB.
    #[must_use]
    pub fn with_compaction_target_file_size_bytes(mut self, bytes: u64) -> Self {
        self.compaction_target_file_size_bytes = Some(bytes);
        self
    }

    /// The explicit compaction file target, when declared or described.
    #[must_use]
    pub fn compaction_target_file_size_bytes(&self) -> Option<u64> {
        self.compaction_target_file_size_bytes
    }

    /// Declare the physical compaction type Forge applies to this table.
    ///
    /// Omitted, the table stores no type and Forge compacts it `small-files`. A
    /// copy-on-write table compacts `full` whatever it declares. The server
    /// refuses a re-register whose type differs from the stored one with
    /// `WYRD_VALA_409_BIFROST_COMPACTION_TYPE_MISMATCH`.
    ///
    /// # Arguments
    /// * `compaction_type` - The compaction type Forge applies to this table.
    #[must_use]
    pub fn with_compaction_type(mut self, compaction_type: CompactionTypeWire) -> Self {
        self.compaction_type = Some(compaction_type);
        self
    }

    /// The explicit compaction type, when declared or described.
    #[must_use]
    pub fn compaction_type(&self) -> Option<CompactionTypeWire> {
        self.compaction_type
    }

    /// `<namespace>.<name>` — the name SQL and `SealedBatch.table` both use.
    #[must_use]
    pub fn fqn(&self) -> String {
        format!("{}.{}", self.namespace, self.name)
    }

    /// The namespace half of the identity.
    #[must_use]
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// The name half of the identity.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The user columns this config declares, without correlation or managed
    /// columns. The producer appends those itself.
    #[must_use]
    pub fn user_schema(&self) -> &SchemaRef {
        &self.user_schema
    }

    /// The server-assigned identity, present only after register or describe.
    #[must_use]
    pub fn resolved(&self) -> Option<&ResolvedTable> {
        self.resolved.as_ref()
    }

    /// The register-call body this config asks the server to create.
    ///
    /// # Panics
    ///
    /// Panics only if the schema is not wire-representable, which every
    /// constructor refuses.
    pub(crate) fn register_request(&self) -> RegisterTableRequest {
        RegisterTableRequest {
            namespace: self.namespace.clone(),
            name: self.name.clone(),
            fields: wyrd_types::arrow_schema_to_fieldspec(&self.user_schema)
                .expect("every TableConfig constructor admits only a wire-representable schema"),
            physical_layout: self.physical_layout.clone(),
            compaction_target_file_size_bytes: self.compaction_target_file_size_bytes,
            compaction_type: self.compaction_type,
        }
    }

    /// Record the identity the server minted for this table.
    pub(crate) fn resolve(&mut self, response: &RegisterTableResponse) {
        self.resolved = Some(ResolvedTable {
            table_uid: response.table_uid.clone(),
            fingerprint: response.fingerprint.clone(),
            table_version: response.table_version,
        });
    }

    /// Write at the table version `described` carries, keeping this
    /// config's declared columns and leaving [`Self::resolved`] untouched.
    pub(crate) fn bind_version(&mut self, described: &Self) {
        self.bound_version = described
            .resolved
            .as_ref()
            .map(|resolved| resolved.table_version);
    }

    /// The write destination this binding names, once register, describe,
    /// or a bind-time describe gave it a table version; a config with none
    /// has no version to write at.
    #[must_use]
    pub(crate) fn writer_table(&self) -> Option<WriterTable> {
        let table_version = self
            .resolved
            .as_ref()
            .map(|resolved| resolved.table_version)
            .or(self.bound_version)?;
        Some(WriterTable::new(
            &self.fqn(),
            Arc::clone(&self.user_schema),
            table_version,
        ))
    }
}

/// The serializable projection of [`TableConfig`].
///
/// Declared columns travel as [`FieldSpec`] rather than an Arrow schema because
/// that is already the register wire shape, so a config crossing a language
/// boundary and coming back is the same config — including the server identity
/// a described table already carries.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TableConfigWire {
    /// Target namespace.
    namespace: String,
    /// Table name.
    name: String,
    /// The declared user columns, in declaration order.
    fields: Vec<FieldSpec>,
    /// The layout to request at register time, when one was declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    physical_layout: Option<PhysicalLayoutWire>,
    /// The explicit compaction file target, when one was declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compaction_target_file_size_bytes: Option<u64>,
    /// The explicit compaction type, when one was declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compaction_type: Option<CompactionTypeWire>,
    /// The server-minted identity, when the config is already resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolved: Option<ResolvedTable>,
}

impl From<TableConfig> for TableConfigWire {
    /// Project one config onto its wire form for a language boundary.
    ///
    /// # Panics
    ///
    /// Panics only if the schema is not wire-representable, which every
    /// constructor refuses.
    fn from(config: TableConfig) -> Self {
        Self {
            namespace: config.namespace,
            name: config.name,
            fields: wyrd_types::arrow_schema_to_fieldspec(&config.user_schema)
                .expect("every TableConfig constructor admits only a wire-representable schema"),
            physical_layout: config.physical_layout,
            compaction_target_file_size_bytes: config.compaction_target_file_size_bytes,
            compaction_type: config.compaction_type,
            resolved: config.resolved,
        }
    }
}

impl TryFrom<TableConfigWire> for TableConfig {
    type Error = BifrostClientError;

    /// Rebuild one config from its wire form.
    ///
    /// # Errors
    ///
    /// Returns a schema-parse error when a declared column's type cannot be
    /// mapped onto Arrow.
    fn try_from(wire: TableConfigWire) -> Result<Self, Self::Error> {
        Ok(Self {
            namespace: wire.namespace,
            name: wire.name,
            user_schema: Arc::new(wyrd_types::fieldspec_to_arrow(&wire.fields)?),
            physical_layout: wire.physical_layout,
            compaction_target_file_size_bytes: wire.compaction_target_file_size_bytes,
            compaction_type: wire.compaction_type,
            resolved: wire.resolved,
            bound_version: None,
        })
    }
}

/// One table this connected writer has described, with its cached user schema.
///
/// Holding this value is the proof that the table was described once for this
/// writer's lifetime, which is what lets `Bifrost::insert_into`
/// stay a synchronous, IO-free enqueue: there is no way to name a destination
/// the writer has not already resolved, so no insert path can smuggle in a
/// per-observation describe or a caller-supplied schema.
///
/// One schema is authoritative per table name for that lifetime. A server-side
/// schema change therefore requires a new writer after shutdown; the existing
/// fingerprint fence refuses a stale batch rather than silently replacing a
/// live producer's schema.
#[derive(Debug, Clone)]
pub struct WriterTable {
    /// Fully-qualified `<namespace>.<name>` destination.
    fqn: Arc<str>,
    /// The user schema the server described for this table.
    schema: SchemaRef,
    /// The table version that description named.
    table_version: TableVersion,
}

impl WriterTable {
    /// Test-support constructor for a [`WriterTable`] with an explicit schema
    /// and version.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn new_for_test(fqn: &str, schema: SchemaRef, table_version: TableVersion) -> Self {
        Self::new(fqn, schema, table_version)
    }

    /// Build a described destination from its resolved config.
    #[must_use]
    pub(crate) fn new(fqn: &str, schema: SchemaRef, table_version: TableVersion) -> Self {
        Self {
            fqn: Arc::from(fqn),
            schema,
            table_version,
        }
    }

    /// The fully-qualified table name rows are routed to.
    #[must_use]
    pub fn fqn(&self) -> &str {
        &self.fqn
    }

    /// The described user schema rows are parsed against when a batch seals.
    #[must_use]
    pub fn user_schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// The table version every batch written to this destination names.
    #[must_use]
    pub const fn table_version(&self) -> TableVersion {
        self.table_version
    }

    /// The same destination and table version, with rows checked against
    /// `schema` at seal instead of the described user schema.
    ///
    /// The server still matches every batch to the table's own schema.
    #[must_use]
    pub fn with_schema(&self, schema: SchemaRef) -> Self {
        Self {
            fqn: Arc::clone(&self.fqn),
            schema,
            table_version: self.table_version,
        }
    }
}

/// Optional per-row correlation.
///
/// Both fields are optional on the wire: the server stores an uncorrelated row
/// against the authenticated `sub_principal_id`/`act_principal_id` pair with a
/// null `subject_card_uid`, so the default is a valid write rather than a degraded one.
#[derive(Debug, Clone, Default)]
pub struct Correlation {
    /// The UID of the Card this row belongs to, which the server stores as
    /// `subject_card_uid` once it confirms the writer may correlate to that Card.
    pub subject_card_uid: Option<CardUid>,
    /// The run that produced this row.
    pub run_id: Option<RunId>,
}

/// Split `<namespace>.<name>` on its final dot.
///
/// The final dot rather than the first, so a dotted namespace stays intact and
/// the table name is always the trailing segment SQL addresses.
///
/// # Errors
///
/// Returns a schema-parse error when either half is empty or the dot is absent.
pub(crate) fn split_fqn(fqn: &str) -> Result<(String, String), BifrostClientError> {
    let (namespace, name) = fqn.rsplit_once('.').ok_or_else(|| {
        wyrd_queue::WyrdQueueError::SchemaParse(format!(
            "table `{fqn}` is not `<namespace>.<name>`"
        ))
    })?;
    if namespace.is_empty() || name.is_empty() {
        return Err(wyrd_queue::WyrdQueueError::SchemaParse(format!(
            "table `{fqn}` is not `<namespace>.<name>`"
        ))
        .into());
    }
    Ok((namespace.to_owned(), name.to_owned()))
}

/// Refuse a declared column the write path already owns.
///
/// The server rejects these at register time too; catching them here names the
/// offending column before a round trip, and keeps a config that cannot be
/// registered from ever being bound as the active table.
///
/// # Errors
///
/// Returns a reserved-column error naming the first offending column.
fn reject_reserved_columns(schema: &SchemaRef) -> Result<(), BifrostClientError> {
    for field in schema.fields() {
        let name = field.name().as_str();
        if wyrd_queue::is_reserved_column(name) {
            return Err(wyrd_queue::WyrdQueueError::ReservedColumn(format!(
                "column `{name}` is server-owned and must not be declared"
            ))
            .into());
        }
    }
    Ok(())
}
