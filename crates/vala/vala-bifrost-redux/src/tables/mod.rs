//! Canonical Redux built-in table definitions and pure table-layer transforms.

use std::sync::Arc;

use arrow::array::{Array, AsArray};
use arrow::datatypes::{
    DataType, Field, FieldRef, Fields, Schema, SchemaRef, TimeUnit as ArrowTimeUnit,
};
use arrow::record_batch::RecordBatch;
use arrow_schema::extension::ExtensionType;
use iceberg::spec::{self, NestedField, Type};
use parquet_variant_compute::VariantType;
use sha2::{Digest, Sha256};
use thiserror::Error;
use wyrd_queue::variant::EncodedVariant;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{
    NullOrderWire, PartitionFieldWire, PartitionTransformWire, PhysicalLayoutWire,
    SortDirectionWire, SortKeyWire,
};
pub use wyrd_spec::vala::expiration::ExpirationDeclaration;
use wyrd_spec::vala::managed_columns::{
    DEPLOYMENT_ENVIRONMENT, RUN_ID, SERVICE_NAME, SERVICE_VERSION, SUBJECT_CARD_UID, SUBJECT_KIND,
    SUBJECT_NAME, SUBJECT_VERSION, WORKLOAD_CARD_UID, WYRD_INGESTED_AT,
};
use wyrd_types::is_extension_key;
use wyrd_types::variant::is_variant;

pub mod audit;
pub mod drift;
pub mod experiments;
pub mod fields;
pub mod gateway;
pub mod github;
pub mod logs;
pub mod managed_columns;
pub mod metrics;
pub mod rum;
pub mod signal;
pub mod staged;
pub mod storage;
pub mod traces;
pub mod verification;

pub use audit::{
    AuditLogTable, QUERY_PROFILE_DEFAULT_HORIZON, QueryProfilesTable, StorageHourlyTable,
    UsageHourlyTable,
};
pub use drift::ObservationsTable;
pub use drift::ObservationsTable as DriftObservationsTable;
pub use experiments::{
    ArtifactsTable, HardwareTable, MetricsTable, ParametersTable, RunCardsTable, RunsTable,
};
pub use gateway::CallsTable;
pub use github::PullRequestReviewsTable;
pub use logs::RecordsTable;
pub use metrics::{PointsTable, SeriesTable};
pub use rum::EventsTable as RumEventsTable;
pub use storage::ObjectsTable;
pub use traces::SpansTable;
pub use verification::{
    ApprovalsTable, EvidenceTable, ExecutionEventsTable, ExecutionInputsTable,
    ExecutionOutputsTable, ResultsTable,
};

/// Errors from pure table schema and projection operations.
#[derive(Debug, Error)]
pub enum TableError {
    /// The source batch is missing a required field or uses an unexpected type.
    #[error("table projection error: {0}")]
    Internal(String),
    /// Projected canonical output grew past the request's expanded-data limit.
    ///
    /// Raised while rows accumulate, before the batch is assembled, so an
    /// oversized request is refused without building its Arrow output.
    #[error("projected output of {bytes} bytes exceeds the {limit}-byte expanded-data limit")]
    OutputTooLarge {
        /// Output bytes accounted when the limit was crossed.
        bytes: usize,
        /// Expanded-data limit in bytes.
        limit: usize,
    },
}

/// Payload handling classification for a built-in table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadClass {
    /// No sensitive-default columns.
    Standard,
    /// Sensitive columns require the elevated read/write handling.
    Sensitive,
}

/// Builds one ascending built-in sort key with nulls last.
#[must_use]
pub fn sort_asc(column: &str) -> SortKeyWire {
    SortKeyWire {
        column: column.to_owned(),
        direction: SortDirectionWire::Asc,
        null_order: NullOrderWire::Last,
    }
}

/// Builds one ascending built-in sort key with nulls first.
///
/// Used where the declared column is nullable and the built-in wants the
/// unknown group grouped ahead of the known values.
#[must_use]
pub fn sort_asc_nulls_first(column: &str) -> SortKeyWire {
    SortKeyWire {
        column: column.to_owned(),
        direction: SortDirectionWire::Asc,
        null_order: NullOrderWire::First,
    }
}

/// Builds one descending built-in sort key with nulls last.
#[must_use]
pub fn sort_desc(column: &str) -> SortKeyWire {
    SortKeyWire {
        column: column.to_owned(),
        direction: SortDirectionWire::Desc,
        null_order: NullOrderWire::Last,
    }
}

/// Builds one built-in physical-layout declaration partitioned daily on
/// `time_column`.
///
/// The verification tables and the audit log partition by UTC day rather than
/// by hour: a Drift analysis window is chosen by a schedule rather than by
/// ingest rate, and a Verification Result's detail rows are read by
/// `result_id`, so an hourly partition would only fragment the objects a
/// windowed scan reads. `bloom_columns` is the table's complete default Bloom
/// set.
#[must_use]
pub fn daily_layout(
    time_column: &str,
    sort_keys: Vec<SortKeyWire>,
    bloom_columns: &[&str],
) -> PhysicalLayoutWire {
    PhysicalLayoutWire {
        time_column: Some(time_column.to_owned()),
        partition_by: vec![PartitionFieldWire::new(
            time_column,
            PartitionTransformWire::Day,
        )],
        sort_keys,
        bloom_columns: bloom_columns.iter().map(|c| (*c).to_owned()).collect(),
    }
}

/// Builds one built-in physical-layout declaration partitioned hourly on
/// `time_column`.
///
/// The catalog resolves the result through the one
/// [`crate::catalog::PhysicalLayout::resolve`] entry point a caller
/// registration uses. `bloom_columns` is the table's complete default Bloom
/// set; nothing is added to it.
#[must_use]
pub fn hourly_layout(
    time_column: &str,
    sort_keys: Vec<SortKeyWire>,
    bloom_columns: &[&str],
) -> PhysicalLayoutWire {
    PhysicalLayoutWire {
        time_column: Some(time_column.to_owned()),
        partition_by: vec![PartitionFieldWire::new(
            time_column,
            PartitionTransformWire::Hour,
        )],
        sort_keys,
        bloom_columns: bloom_columns.iter().map(|c| (*c).to_owned()).collect(),
    }
}

/// The six nullable Utf8 Service and subject dimensions every system table
/// but `bifrost.system.usage_hourly` declares once, in ledger order; the
/// usage projector's rows have no Service or subject.
///
/// They are domain columns, not managed ones: a dynamic table never carries
/// them, and the canonical signals already declare the three Service
/// columns among their resource fields.
pub const SHARED_DIMENSIONS: [&str; 6] = [
    SERVICE_NAME,
    SERVICE_VERSION,
    DEPLOYMENT_ENVIRONMENT,
    SUBJECT_KIND,
    SUBJECT_NAME,
    SUBJECT_VERSION,
];

/// Appends the [`SHARED_DIMENSIONS`] to a system table's own fields.
#[must_use]
pub fn with_shared_dimensions(mut fields: Vec<Field>) -> Vec<Field> {
    fields.extend(
        SHARED_DIMENSIONS
            .iter()
            .map(|name| Field::new(*name, DataType::Utf8, true)),
    );
    fields
}

/// The registered identity one Card UID names.
///
/// A Card UID never changes kind, name, or version, so a descriptor read once
/// from the tenant registry stays true for that UID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardDescriptor {
    /// The Card's kind.
    pub kind: wyrd_spec::envelope::CardKind,
    /// The Card's registered name.
    pub name: String,
    /// The Card's registered version.
    pub version: String,
}

/// The accepted context a frame's [`SHARED_DIMENSIONS`] are stamped from.
///
/// It is resolved once per frame, before Scribe admits the rows: Gate
/// resolves a public frame's from its validated workload, request
/// environment, and authorized subjects; a trusted row-attributed frame's
/// comes from the workloads and subjects its producer carried. Labels in the
/// rows never contribute to it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameDimensions {
    /// The accepted request environment; `None` keeps each row's own.
    pub environment: Option<String>,
    /// Descriptors of the Cards the frame's rows may name as workload or
    /// subject. A row whose workload has none keeps its observed Service
    /// values.
    pub cards: Vec<(wyrd_spec::ids::CardUid, CardDescriptor)>,
}

impl FrameDimensions {
    /// Returns the descriptor of the Card `uid` names, if the frame holds it.
    #[must_use]
    pub fn describe(&self, uid: &str) -> Option<&CardDescriptor> {
        self.cards
            .iter()
            .find(|(owned, _)| owned.as_str() == uid)
            .map(|(_, descriptor)| descriptor)
    }
}

/// The attribution Bloom columns every attributable system table's creation
/// default starts with.
pub const ATTRIBUTION_BLOOMS: [&str; 5] = [
    SERVICE_NAME,
    SUBJECT_NAME,
    WORKLOAD_CARD_UID,
    SUBJECT_CARD_UID,
    RUN_ID,
];

/// Builds an attributable system table's creation-default layout.
///
/// `granularity` is [`hourly_layout`] or [`daily_layout`] on `time_column`.
/// Rows sort by environment, Service name, and Service version, nulls first,
/// then newest first on the time column; the Bloom set is
/// [`ATTRIBUTION_BLOOMS`] followed by the table's own `lookup` keys. It is a
/// complete, replaceable default, never a validation floor.
#[must_use]
pub fn attributed_layout(
    granularity: fn(&str, Vec<SortKeyWire>, &[&str]) -> PhysicalLayoutWire,
    time_column: &str,
    lookup: &[&str],
) -> PhysicalLayoutWire {
    let blooms: Vec<&str> = ATTRIBUTION_BLOOMS.iter().chain(lookup).copied().collect();
    granularity(
        time_column,
        vec![
            sort_asc_nulls_first(DEPLOYMENT_ENVIRONMENT),
            sort_asc_nulls_first(SERVICE_NAME),
            sort_asc_nulls_first(SERVICE_VERSION),
            sort_desc(time_column),
        ],
        &blooms,
    )
}

/// The one hourly layout Scribe's unit fixtures encode under.
///
/// Fixture schemas carry a non-null `event_time` timestamp as their time
/// column; the layout is resolved through [`PhysicalLayout::resolve`], the
/// path every registered table takes.
///
/// # Panics
///
/// Panics when `schema` has no non-null `event_time` timestamp column, which
/// is a fixture bug.
#[cfg(test)]
pub(crate) fn hourly_test_layout(
    schema: &arrow::datatypes::Schema,
) -> crate::catalog::PhysicalLayout {
    crate::catalog::PhysicalLayout::resolve(
        "bifrost.bifrost.test",
        schema,
        Some(&hourly_layout(
            "event_time",
            vec![sort_asc("event_time")],
            &[],
        )),
    )
    .expect("fixture schema carries a non-null event_time time column")
}

/// A table-owned value validator: Scribe's one validation seam for built-ins.
///
/// Every built-in carries one, so the registry enforces the rules its storage
/// fingerprint alone cannot express — the Variant contract, a canonical
/// signal's exact ledger, and for metrics the kind/column agreement — without
/// any caller matching on a table name. A refusal is the catalogued error the
/// caller receives unchanged.
pub type CanonicalBatchValidator = fn(&RecordBatch) -> Result<RecordBatch, BifrostError>;

/// Canonical immutable definition for one built-in table.
#[derive(Debug, Clone, Copy)]
pub struct BuiltinTableDefinition {
    /// Logical namespace segment.
    pub namespace: &'static str,
    /// Logical table name.
    pub name: &'static str,
    /// Payload classification.
    pub payload_class: PayloadClass,
    /// Sensitive payload columns.
    pub sensitive_payload_columns: &'static [&'static str],
    /// User schema constructor.
    pub arrow_fields: fn() -> Vec<Field>,
    /// User schema fingerprint constructor.
    pub schema_fingerprint: fn() -> [u8; 32],
    /// Full physical schema constructor.
    pub schema: fn() -> SchemaRef,
    /// Canonical signal ledger constructor, `None` for a pre-declared table.
    pub canonical_fields: fn() -> Option<&'static [fields::CanonicalField]>,
    /// Canonical physical fingerprint constructor, `None` when not canonical.
    pub canonical_physical_fingerprint: fn() -> Option<CanonicalPhysicalFingerprint>,
    /// Value validator Scribe runs over every supplied user block.
    pub canonical_validator: CanonicalBatchValidator,
    /// User columns the validator recomputes from each row's other fields.
    ///
    /// Scribe admits the validator's value for each and discards the
    /// writer's, so a raw Arrow writer can never set one.
    pub derived_columns: &'static [&'static str],
    /// Engine-owned physical-layout declaration.
    ///
    /// This is the built-in's single statement of partition granularity, sort
    /// intent, and Bloom intent. The catalog resolves it once and every
    /// downstream representation — Iceberg spec and sort order, the control
    /// row, the Parquet Bloom recipe, and every partition identity — is derived
    /// from that one canonical layout.
    pub physical_layout: fn() -> PhysicalLayoutWire,
    /// Declared expiration eligibility; see [`DomainTable::EXPIRATION`].
    pub expiration: ExpirationDeclaration,
}

/// Enforce the Variant contract over one supplied batch at the trust boundary.
///
/// Clients prepare Variant values before sending, but a raw Arrow IPC writer
/// can skip that. Variant identity — the `arrow.parquet.variant` extension
/// that storage types drop — is enforced before this by Scribe, which
/// conforms every batch to the table's registered Iceberg schema. `declared`
/// is the trusted logical declaration — a built-in's own fields, or a dynamic
/// table's registered Iceberg schema converted to Arrow — never the supplied
/// schema. Every present value of a declared field that is or nests a Variant
/// must pass [`EncodedVariant::from_bytes`], row by row in input order and
/// field order, so the first failure follows the locked precedence. A
/// declared field the batch does not supply is left to the fingerprint check.
/// It reads the batch only and has no side effects.
///
/// # Errors
///
/// Returns [`BifrostError::UnsupportedType`] naming the field when a declared
/// Variant's stored column is not the canonical storage struct, and the
/// catalogued Variant error (size, encoding or canonical form, numeric range,
/// or depth, in that order) for the first stored value that fails.
pub(crate) fn validate_declared_variants(
    declared: &[Field],
    batch: &RecordBatch,
) -> Result<(), BifrostError> {
    let schema = batch.schema();
    let mut variant_columns = Vec::new();
    for declared in declared.iter().filter(|declared| holds_variant(declared)) {
        if let Ok(index) = schema.index_of(declared.name()) {
            variant_columns.push((declared, Arc::clone(batch.column(index))));
        }
    }
    for index in 0..batch.num_rows() {
        let row = u64::try_from(index).unwrap_or(u64::MAX);
        for (declared, column) in &variant_columns {
            validate_variant_values(declared, declared.name(), column.as_ref(), index, row)?;
        }
    }
    Ok(())
}

/// The value validator of a pre-declared built-in: its schema, then its
/// Variant contract.
///
/// Checks run in the locked write order, so a request with several defects
/// reports the earliest. An undeclared column is refused first. A user block
/// that otherwise differs from the declaration — a missing, reordered, or
/// differently nullable column, or a non-Variant storage type — is returned
/// unwalked, so the later schema fingerprint refuses it before any Variant
/// value is read. Only a block whose names, order, nullability, and storage
/// types all match goes through [`validate_declared_variants`] and then
/// [`refuse_partial_structs`] over the table's [`DomainTable::WHOLE_STRUCTS`].
/// The batch is returned unchanged.
///
/// # Errors
///
/// Returns [`BifrostError::UndeclaredField`] for an undeclared column and the
/// refusals of [`validate_declared_variants`] and [`refuse_partial_structs`].
fn validate_predeclared<T: DomainTable + ?Sized>(
    batch: &RecordBatch,
) -> Result<RecordBatch, BifrostError> {
    let declared = T::arrow_fields();
    let schema = batch.schema();
    refuse_undeclared(&declared, &schema)?;
    let shaped = schema.fields().len() == declared.len()
        && schema
            .fields()
            .iter()
            .zip(&declared)
            .all(|(supplied, declared)| {
                supplied.name() == declared.name()
                    && supplied.is_nullable() == declared.is_nullable()
                    && supplied.data_type().equals_datatype(declared.data_type())
            });
    if shaped {
        validate_declared_variants(&declared, batch)?;
        refuse_partial_structs(batch, T::WHOLE_STRUCTS)?;
    }
    Ok(batch.clone())
}

/// Refuse a row in which a nullable Struct is only partly present.
///
/// A nullable built-in Struct's children are physically nullable so a Parquet
/// read keeps an absent parent's children null, yet the domain value it stores
/// is wholly present or wholly absent. So in each named Struct column every
/// child must be valid exactly where the parent is. Callers run this after the
/// schema check, so a named column that is missing or not a Struct is left to
/// the schema refusal.
///
/// # Errors
///
/// Returns [`BifrostError::SchemaParse`] naming the first row, column, and
/// child whose validity differs from its parent's.
pub(crate) fn refuse_partial_structs(
    batch: &RecordBatch,
    columns: &[&str],
) -> Result<(), BifrostError> {
    for &name in columns {
        let Some(parent) = batch.column_by_name(name).and_then(|c| c.as_struct_opt()) else {
            continue;
        };
        for row in 0..parent.len() {
            let present = parent.is_valid(row);
            if let Some((child, _)) = parent
                .fields()
                .iter()
                .zip(parent.columns())
                .find(|(_, values)| values.is_valid(row) != present)
            {
                return Err(BifrostError::SchemaParse {
                    detail: format!(
                        "row {row}: {name}.{} must be null exactly when {name} is null",
                        child.name()
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Refuse the first supplied column a built-in does not declare.
///
/// Every built-in validator runs this first, because an undeclared field
/// outranks every other write refusal.
///
/// # Errors
///
/// Returns [`BifrostError::UndeclaredField`] naming the first such column.
pub(crate) fn refuse_undeclared(declared: &[Field], schema: &Schema) -> Result<(), BifrostError> {
    match schema
        .fields()
        .iter()
        .find(|supplied| !declared.iter().any(|field| field.name() == supplied.name()))
    {
        Some(undeclared) => Err(BifrostError::UndeclaredField {
            field: undeclared.name().clone(),
            row: 0,
        }),
        None => Ok(()),
    }
}

/// Report whether a declared field is or nests a Variant.
pub(crate) fn holds_variant(field: &Field) -> bool {
    is_variant(field)
        || match field.data_type() {
            DataType::Struct(children) => children.iter().any(|child| holds_variant(child)),
            DataType::List(element) => holds_variant(element),
            _ => false,
        }
}

/// The refusal for a declared Variant supplied in another wire type.
fn unsupported_variant(field: &str, data_type: &DataType) -> BifrostError {
    BifrostError::UnsupportedType {
        field: field.to_owned(),
        data_type: data_type.to_string(),
    }
}

/// Validate every Variant value one input row holds under one declaration.
///
/// `index` is the position of the value inside `column`: a list descends into
/// the element range the value owns and a struct into each child at the same
/// position, so a nested Variant is checked with its own input row. A null at
/// any level holds no value, which also skips the empty placeholder a Variant
/// child keeps under a null parent. `label` is the top-level field a refusal
/// names and `row` the input row.
///
/// # Errors
///
/// Returns the catalogued Variant error for the first value that cannot be
/// stored, and [`BifrostError::UnsupportedType`] when a value's storage is not
/// the declared layout.
fn validate_variant_values(
    declared: &Field,
    label: &str,
    column: &dyn Array,
    index: usize,
    row: u64,
) -> Result<(), BifrostError> {
    if column.is_null(index) {
        return Ok(());
    }
    let malformed = || unsupported_variant(label, column.data_type());
    if is_variant(declared) {
        let storage = column.as_struct_opt().ok_or_else(malformed)?;
        let child = |name: &str| {
            storage
                .column_by_name(name)
                .and_then(|bytes| bytes.as_binary_opt::<i32>())
                .map(|bytes| bytes.value(index))
        };
        let (Some(metadata), Some(value)) = (child("metadata"), child("value")) else {
            return Err(malformed());
        };
        return EncodedVariant::validate_bytes(metadata, value)
            .map_err(|violation| violation.into_error(label, row));
    }
    match declared.data_type() {
        DataType::Struct(children) => {
            let nested = column.as_struct_opt().ok_or_else(malformed)?;
            children
                .iter()
                .zip(nested.columns())
                .filter(|(child, _)| holds_variant(child))
                .try_for_each(|(child, values)| {
                    validate_variant_values(child, label, values.as_ref(), index, row)
                })
        }
        DataType::List(element) => {
            let list = column.as_list_opt::<i32>().ok_or_else(malformed)?;
            let offsets = list.value_offsets();
            let start = usize::try_from(offsets[index]).map_err(|_| malformed())?;
            let end = usize::try_from(offsets[index + 1]).map_err(|_| malformed())?;
            (start..end).try_for_each(|item| {
                validate_variant_values(element, label, list.values().as_ref(), item, row)
            })
        }
        _ => Ok(()),
    }
}

/// A table definition implemented by the canonical registry.
pub trait DomainTable: Send + Sync + 'static {
    /// Logical namespace segment.
    const NAMESPACE: &'static str;
    /// Logical table name.
    const NAME: &'static str;
    /// Payload classification.
    const PAYLOAD_CLASS: PayloadClass = PayloadClass::Standard;
    /// Sensitive payload fields.
    const SENSITIVE_PAYLOAD_COLUMNS: &'static [&'static str] = &[];

    /// The canonical signal ledger, when this table owns an `OTel` signal.
    ///
    /// Returning `Some` makes the table canonical: its physical schema,
    /// field classes, and canonical physical fingerprint are all derived
    /// from the returned declaration rather than from a separately maintained
    /// Arrow field list. Pre-declared tables return `None` and keep their
    /// user-schema fingerprint. Field ids are never declared here: every table
    /// takes them from its registered Iceberg schema.
    fn canonical_fields() -> Option<&'static [fields::CanonicalField]> {
        None
    }

    /// The table-owned value validator Scribe runs over every user block.
    ///
    /// A canonical signal table sets this to the function that enforces its
    /// ledger and value-level rules; a pre-declared table keeps the Variant
    /// contract over its declared Arrow fields.
    const CANONICAL_VALIDATOR: CanonicalBatchValidator = validate_predeclared::<Self>;

    /// User columns [`Self::CANONICAL_VALIDATOR`] recomputes from each row's
    /// other fields.
    ///
    /// Scribe replaces each supplied column with the validator's output before
    /// admission, so the stored value is always the derived one. Empty for
    /// every table whose columns are all writer-owned.
    const DERIVED_COLUMNS: &'static [&'static str] = &[];

    /// Nullable Struct columns whose value is wholly present or wholly absent.
    ///
    /// The pre-declared validator refuses a row that sets only some children
    /// of one of these columns; see [`refuse_partial_structs`].
    const WHOLE_STRUCTS: &'static [&'static str] = &[];

    /// Whether, and under whose horizon, Forge may expire this table's whole
    /// UTC time partitions.
    ///
    /// Retained by default: Wyrd makes no retention decision for a tenant. A
    /// table opts in by declaring [`ExpirationDeclaration::Tenant`] (tenant
    /// administrators set the horizon, optionally bounded below and
    /// defaulted) or [`ExpirationDeclaration::Deployment`] (deployment
    /// configuration sets it and tenants cannot write it).
    const EXPIRATION: ExpirationDeclaration = ExpirationDeclaration::Retained;

    /// User-owned fields, excluding correlation and system fields.
    fn arrow_fields() -> Vec<Field>;

    /// Full physical schema.
    ///
    /// A canonical table derives its whole physical schema, including the
    /// Observation envelope, from its ledger. Every other table
    /// keeps the existing managed-column append.
    fn schema() -> SchemaRef {
        match Self::canonical_fields() {
            Some(declared) => SchemaRef::new(Schema::new(
                managed_columns::canonical_physical_fields(declared),
            )),
            None => SchemaRef::new(Schema::new(managed_columns::ensure_managed_columns(
                Self::arrow_fields(),
            ))),
        }
    }

    /// The canonical physical fingerprint, when this table owns an `OTel` signal.
    ///
    /// This is a different identity from [`Self::schema_fingerprint`], which
    /// keeps its user-schema meaning for catalog rows. The canonical physical
    /// fingerprint covers the complete physical schema — envelope included —
    /// with every ordered name, type, nested child, nullability, and metadata
    /// entry other than a registered field id, and is what the Arrow validator, the Gate validation
    /// proof, the Parquet/Iceberg checks, and recovery compare.
    ///
    /// # Panics
    ///
    /// Panics when a canonical ledger cannot be fingerprinted, which would mean
    /// the declaration escaped the closed canonical type set.
    fn canonical_physical_fingerprint() -> Option<CanonicalPhysicalFingerprint> {
        Self::canonical_fields().map(|_| {
            CanonicalPhysicalFingerprint::from_physical_fields(Self::schema().fields())
                .expect("a canonical ledger is always fingerprintable")
        })
    }

    /// User-schema fingerprint.
    fn schema_fingerprint() -> [u8; 32] {
        fingerprint_fields(&Self::arrow_fields())
    }

    /// Engine-owned physical-layout declaration.
    ///
    /// Defaults to hourly `wyrd_ingested_at` with no Bloom column, which
    /// resolves to `wyrd_ingested_at DESC NULLS LAST`.
    fn physical_layout() -> PhysicalLayoutWire {
        hourly_layout(WYRD_INGESTED_AT, Vec::new(), &[])
    }
}

/// Versioned recursive fingerprint over one complete canonical physical schema.
///
/// This is a distinct identity from [`crate::schema::SchemaFingerprint`], which
/// keeps its existing user-schema meaning for `BifrostTableEntry.fingerprint`
/// and dynamic-table catalog rows. A canonical physical fingerprint commits to
/// the *whole* physical schema — envelope fields included — plus every ordered
/// name, physical type, nested child, nullability, and semantic metadata
/// entry, so a canonical built-in cannot drift in any of those
/// dimensions without the fingerprint changing. Numeric field ids are not part
/// of the identity: the registered Iceberg table assigns them, so a schema
/// stamped with those ids fingerprints the same as the bare declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CanonicalPhysicalFingerprint(pub [u8; 32]);

impl CanonicalPhysicalFingerprint {
    /// Compute the fingerprint of one complete canonical physical schema.
    ///
    /// # Errors
    ///
    /// Returns [`TableError::Internal`] when a field carries an Arrow type
    /// outside the closed canonical set.
    pub fn from_physical_fields(fields: &Fields) -> Result<Self, TableError> {
        let mut hasher = Sha256::new();
        hasher.update(canonical_physical_fingerprint_bytes(fields)?);
        Ok(Self(hasher.finalize().into()))
    }

    /// Render the fingerprint as lowercase hexadecimal.
    #[must_use]
    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }
}

/// The two schema identities a resolved table registration carries.
///
/// `catalog_fingerprint` is the existing user-schema fingerprint every table
/// has, and is what `BifrostTableEntry.fingerprint` and the dynamic-table
/// catalog rows mean. `canonical_physical_fingerprint` is present only for a
/// canonical signal built-in and covers its complete physical schema. Keeping
/// both on one value is what stops a caller from comparing one meaning against
/// the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedSchemaIdentity {
    /// User-schema fingerprint stored in the catalog control row.
    pub catalog_fingerprint: crate::schema::SchemaFingerprint,
    /// Complete physical fingerprint, present only for a canonical built-in.
    pub canonical_physical_fingerprint: Option<CanonicalPhysicalFingerprint>,
}

impl ResolvedSchemaIdentity {
    /// Resolve both identities for one built-in definition.
    #[must_use]
    pub fn for_builtin(definition: &BuiltinTableDefinition) -> Self {
        Self {
            catalog_fingerprint: crate::schema::SchemaFingerprint::from_arrow_schema(&Schema::new(
                (definition.arrow_fields)(),
            )),
            canonical_physical_fingerprint: (definition.canonical_physical_fingerprint)(),
        }
    }

    /// Resolve the identity of a caller-registered dynamic table.
    ///
    /// A dynamic table never has a canonical physical fingerprint: its catalog
    /// fingerprint is the only identity its registration contract commits to.
    #[must_use]
    pub fn for_dynamic(user_fields: &[Field]) -> Self {
        Self {
            catalog_fingerprint: crate::schema::SchemaFingerprint::from_arrow_schema(&Schema::new(
                user_fields.to_vec(),
            )),
            canonical_physical_fingerprint: None,
        }
    }
}

/// Convert one physical Arrow schema into its Iceberg schema.
///
/// No table declares field ids, so creating a physical table always lets
/// Iceberg assign them. A schema Scribe stamped from a registered table
/// already carries that table's ids on every field, nested children included,
/// and adopts them unchanged, which is what keeps Scribe's footer evidence in
/// the table's own numbering. The distinction is read from the schema itself,
/// so no consumer needs to know which table it holds.
///
/// # Errors
///
/// Propagates the Iceberg conversion error when the schema has no Iceberg
/// projection.
pub fn iceberg_schema_for(schema: &Schema) -> Result<iceberg::spec::Schema, iceberg::Error> {
    if declares_stable_field_ids(schema) {
        iceberg::arrow::arrow_schema_to_schema(schema)
    } else {
        iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(schema)
    }
}

/// Returns `field` as Bifrost stores it, or `None` when no column stores it.
///
/// Every zoned timestamp, nested ones included, is relabelled with the
/// stored `+00:00` zone: Arrow stores a zoned timestamp as UTC epoch time
/// whatever its label, so the label only says how to display it and the
/// relabelled column holds the same instants. A naive timestamp keeps no
/// zone; it is a different Iceberg type. A field naming the Variant
/// extension with parameters is not the canonical Variant, which iceberg-rust
/// would still accept by name, so it is refused here. Registration
/// ([`iceberg_form`]) and Scribe's write-path type comparison both convert
/// through this, so a declaration and a write agree on every zone label.
pub(crate) fn as_stored(field: &Field) -> Option<Field> {
    if field.extension_type_name() == Some(VariantType::NAME) && !is_variant(field) {
        return None;
    }
    let child = |child: &FieldRef| as_stored(child).map(Arc::new);
    let data_type = match field.data_type() {
        DataType::Timestamp(unit, Some(_)) => {
            DataType::Timestamp(*unit, Some(iceberg::arrow::UTC_TIME_ZONE.into()))
        }
        DataType::List(item) => DataType::List(child(item)?),
        DataType::LargeList(item) => DataType::LargeList(child(item)?),
        DataType::FixedSizeList(item, len) => DataType::FixedSizeList(child(item)?, *len),
        DataType::Struct(children) => {
            DataType::Struct(children.iter().map(child).collect::<Option<_>>()?)
        }
        DataType::Map(entries, sorted) => DataType::Map(child(entries)?, *sorted),
        other => other.clone(),
    };
    Some(field.clone().with_data_type(data_type))
}

/// Reports whether two Arrow fields convert to the same Iceberg column type.
///
/// Each field is converted alone by iceberg-rust with fresh field ids, and
/// only the column's Iceberg type is compared: nesting, nested nullability,
/// and Variant identity count, while either side's ids, docs, and top-level
/// nullability do not. The sent field first goes through [`as_stored`], so a
/// writer's display zone never decides the column and a parameterized
/// Variant marker matches nothing. A field Iceberg cannot represent matches
/// nothing. Scribe's write path and the catalog's physical-table check both
/// compare through this one function.
pub(crate) fn same_iceberg_type(sent: &Field, registered: &Field) -> bool {
    let iceberg = |field: Field| {
        let schema =
            iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&Schema::new(vec![field]))
                .ok()?;
        schema
            .as_struct()
            .fields()
            .first()
            .map(|column| column.field_type.clone())
    };
    match (
        as_stored(sent).and_then(iceberg),
        iceberg(registered.clone()),
    ) {
        (Some(sent), Some(registered)) => sent == registered,
        _ => false,
    }
}

/// Return the one Arrow form Bifrost stores for a declared column.
///
/// Iceberg is the schema authority: the declaration is converted to its
/// Iceberg column and back with iceberg-rust's own conversions, so every
/// spelling of one Iceberg type — `Int8` and `Int32`, any zone and `+00:00`,
/// `LargeUtf8` and `Utf8`, a list element named `item` and `element` — leaves
/// as the single Arrow type Iceberg reads it as. Registration stores, describes,
/// and fingerprints only this form, so a table cannot carry a declared type
/// that differs from its physical one. The ids the round trip assigns are
/// dropped, because the registered table, not a declaration, owns field ids;
/// every other metadata entry Iceberg keeps, such as a Variant's extension
/// type, stays.
///
/// # Errors
///
/// Returns the Iceberg conversion error when the column has no Iceberg type,
/// including a Variant extension marker with parameters.
pub fn iceberg_form(declared: &Field) -> Result<Field, iceberg::Error> {
    let declared = as_stored(declared).ok_or_else(|| {
        iceberg::Error::new(
            iceberg::ErrorKind::DataInvalid,
            format!(
                "`{}` names the Variant extension with parameters",
                declared.name()
            ),
        )
    })?;
    let stored = iceberg::arrow::schema_to_arrow_schema(
        &iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&Schema::new(vec![declared]))?,
    )?;
    Ok(without_field_id(&stored.fields()[0]))
}

/// Strip `PARQUET:field_id` from `field` and from every nested child.
///
/// Every other metadata entry and the field's name, type, and nullability are
/// kept, so only the id assignment is removed.
fn without_field_id(field: &Field) -> Field {
    let data_type = match field.data_type() {
        DataType::List(element) => DataType::List(Arc::new(without_field_id(element))),
        DataType::Map(entries, sorted) => {
            DataType::Map(Arc::new(without_field_id(entries)), *sorted)
        }
        DataType::Struct(children) => DataType::Struct(
            children
                .iter()
                .map(|child| without_field_id(child))
                .collect(),
        ),
        other => other.clone(),
    };
    let mut metadata = field.metadata().clone();
    metadata.remove(fields::PARQUET_FIELD_ID);
    field
        .clone()
        .with_data_type(data_type)
        .with_metadata(metadata)
}

/// Report whether every top-level field carries a registered field id.
///
/// An empty schema carries none, which keeps the automatic assignment for the
/// degenerate case.
fn declares_stable_field_ids(schema: &Schema) -> bool {
    !schema.fields().is_empty()
        && schema
            .fields()
            .iter()
            .all(|field| field.metadata().contains_key(fields::PARQUET_FIELD_ID))
}

/// Stamp a registered Iceberg table's field ids onto one stamped batch.
///
/// The registered table is the sole field-id authority. Every field of
/// `batch` — user, correlation, and managed, at every nesting depth — takes
/// the id of the registered field at the same path under `PARQUET:field_id`,
/// matched by name for top-level and struct children and by position for a
/// list element or map entry. The batch keeps its own types, names, and every
/// other metadata entry, so the canonical physical identity is unchanged; a
/// nested column is re-typed in place by [`restamp_field_identity`] and no
/// buffer is copied.
///
/// # Errors
///
/// Returns [`TableError::Internal`] when a batch field has no registered
/// counterpart, a registered field's nesting differs from the batch's, or the
/// re-typed batch fails Arrow validation.
pub fn stamp_registered_field_ids(
    batch: &RecordBatch,
    registered: &spec::Schema,
) -> Result<RecordBatch, TableError> {
    let schema = batch.schema();
    let mut fields = Vec::with_capacity(schema.fields().len());
    let mut columns = Vec::with_capacity(batch.num_columns());
    for (field, column) in schema.fields().iter().zip(batch.columns()) {
        let nested = registered.field_by_name(field.name()).ok_or_else(|| {
            TableError::Internal(format!(
                "field {} has no registered Iceberg field",
                field.name()
            ))
        })?;
        let stamped = with_registered_id(field, nested)?;
        columns.push(if stamped.data_type() == field.data_type() {
            Arc::clone(column)
        } else {
            restamp_field_identity(column.as_ref(), stamped.data_type())
                .map_err(|error| TableError::Internal(error.to_string()))?
        });
        fields.push(stamped);
    }
    let stamped_schema = Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()));
    RecordBatch::try_new_with_options(
        stamped_schema,
        columns,
        &arrow::record_batch::RecordBatchOptions::new().with_row_count(Some(batch.num_rows())),
    )
    .map_err(|error| TableError::Internal(error.to_string()))
}

/// Return `field` carrying `registered`'s id, its children stamped recursively.
///
/// # Errors
///
/// Returns [`TableError::Internal`] when a child has no registered counterpart
/// or the registered nesting differs from the Arrow nesting.
fn with_registered_id(field: &Field, registered: &NestedField) -> Result<Field, TableError> {
    let mismatch = || {
        TableError::Internal(format!(
            "field {} does not match its registered Iceberg nesting",
            field.name()
        ))
    };
    let data_type = match (field.data_type(), registered.field_type.as_ref()) {
        // A Variant's `metadata`/`value` storage children carry no Iceberg
        // field ids: the Variant is one logical Iceberg field.
        (DataType::Struct(_), Type::Variant(_)) if is_variant(field) => field.data_type().clone(),
        (DataType::List(element), Type::List(list)) => {
            DataType::List(Arc::new(with_registered_id(element, &list.element_field)?))
        }
        (DataType::LargeList(element), Type::List(list)) => {
            DataType::LargeList(Arc::new(with_registered_id(element, &list.element_field)?))
        }
        (DataType::Struct(children), Type::Struct(registered_children)) => DataType::Struct(
            children
                .iter()
                .map(|child| {
                    registered_children
                        .field_by_name(child.name())
                        .ok_or_else(mismatch)
                        .and_then(|nested| with_registered_id(child, nested))
                })
                .collect::<Result<Fields, _>>()?,
        ),
        (DataType::Map(entries, sorted), Type::Map(map)) => {
            let DataType::Struct(pair) = entries.data_type() else {
                return Err(mismatch());
            };
            let [key, value] = pair.iter().collect::<Vec<_>>()[..] else {
                return Err(mismatch());
            };
            let pair = Fields::from(vec![
                with_registered_id(key, &map.key_field)?,
                with_registered_id(value, &map.value_field)?,
            ]);
            DataType::Map(
                Arc::new(
                    entries
                        .as_ref()
                        .clone()
                        .with_data_type(DataType::Struct(pair)),
                ),
                *sorted,
            )
        }
        (
            DataType::List(_) | DataType::LargeList(_) | DataType::Struct(_) | DataType::Map(..),
            _,
        )
        | (_, Type::List(_) | Type::Struct(_) | Type::Map(_) | Type::Variant(_)) => {
            return Err(mismatch());
        }
        (scalar, _) => scalar.clone(),
    };
    let mut metadata = field.metadata().clone();
    metadata.insert(
        fields::PARQUET_FIELD_ID.to_owned(),
        registered.id.to_string(),
    );
    Ok(field
        .clone()
        .with_data_type(data_type)
        .with_metadata(metadata))
}

/// Re-stamp one column's declared type with the table's own field identity.
///
/// A writer supplies buffers; nested element names and the `PARQUET:field_id`
/// tags are the table layer's, assigned at registration
/// and re-derived on every stamp. When the two agree in shape, this replaces
/// the array's declared type - recursively, because a list or struct array's
/// child data carries its own declared type - so the assembled batch is
/// identical to one the server built itself. No buffer is copied.
///
/// # Errors
///
/// Returns the Arrow validation error when the retyped data does not describe
/// its own buffers, which a preceding shape check should have prevented.
pub fn restamp_field_identity(
    column: &dyn arrow::array::Array,
    target: &arrow::datatypes::DataType,
) -> Result<arrow::array::ArrayRef, arrow::error::ArrowError> {
    Ok(arrow::array::make_array(retype(column.to_data(), target)?))
}

/// Recursively retype one array's data to `target`, children included.
///
/// A `List` element and a `Map`'s entries struct are each the single child, so
/// both recurse through the same arm.
///
/// # Errors
///
/// Returns the Arrow validation error when the retyped data does not describe
/// its own buffers.
fn retype(
    data: arrow::array::ArrayData,
    target: &arrow::datatypes::DataType,
) -> Result<arrow::array::ArrayData, arrow::error::ArrowError> {
    use arrow::datatypes::DataType;

    let children = match target {
        DataType::List(element) | DataType::Map(element, _) => data
            .child_data()
            .iter()
            .map(|child| retype(child.clone(), element.data_type()))
            .collect::<Result<Vec<_>, _>>()?,
        DataType::Struct(fields) => data
            .child_data()
            .iter()
            .zip(fields)
            .map(|(child, field)| retype(child.clone(), field.data_type()))
            .collect::<Result<Vec<_>, _>>()?,
        _ => return data.into_builder().data_type(target.clone()).build(),
    };
    data.into_builder()
        .data_type(target.clone())
        .child_data(children)
        .build()
}

/// Version byte prefixing every canonical physical fingerprint encoding.
///
/// Any change to the encoding below must take the next unused version byte so
/// an old and a new encoding can never collide. Version 3 dropped the
/// per-field sensitivity byte: field classes live in the ledger, not on the
/// Arrow schema.
const CANONICAL_FINGERPRINT_VERSION: u8 = 3;

/// Encode one canonical physical schema into its pre-hash fingerprint bytes.
///
/// The encoding is a version byte, the top-level field count, and then each
/// field in declared order as: length-prefixed name, type bytes, nullability,
/// its metadata entries other than `PARQUET:field_id` and the
/// Arrow extension keys in ascending raw key-byte order, and finally its
/// nested child count followed depth-first by the same record for each child.
/// A Variant field writes the single tag `0x0d` and a zero child count, so
/// only the logical schema is committed. Every count and length is an
/// unsigned big-endian `u32`; fixed-binary widths are signed big-endian `i32`.
/// Field ids are excluded because the registered Iceberg table, not the
/// declaration, owns them.
///
/// The bytes are exposed separately from the hash so a golden test can pin the
/// exact encoding rather than only its digest.
///
/// # Errors
///
/// Returns [`TableError::Internal`] for an Arrow type with no pinned type tag.
pub fn canonical_physical_fingerprint_bytes(fields: &Fields) -> Result<Vec<u8>, TableError> {
    let mut bytes = vec![CANONICAL_FINGERPRINT_VERSION];
    encode_field_sequence(fields, &mut bytes)?;
    Ok(bytes)
}

/// Encode one ordered field sequence as a count followed by each field record.
///
/// # Errors
///
/// Propagates every [`encode_field`] failure.
fn encode_field_sequence(fields: &Fields, out: &mut Vec<u8>) -> Result<(), TableError> {
    out.extend_from_slice(&count_u32(fields.len())?.to_be_bytes());
    for field in fields {
        encode_field(field, out)?;
    }
    Ok(())
}

/// Encode one field record, then recurse depth-first into its children.
///
/// # Errors
///
/// Returns [`TableError::Internal`] when the field's type has no pinned tag.
fn encode_field(field: &Field, out: &mut Vec<u8>) -> Result<(), TableError> {
    let variant = is_variant(field);
    encode_len_prefixed(field.name().as_bytes(), out)?;
    if variant {
        out.push(VARIANT_TYPE_TAG);
    } else {
        encode_data_type(field.data_type(), out)?;
    }
    out.push(u8::from(field.is_nullable()));

    let mut entries: Vec<(&String, &String)> = field
        .metadata()
        .iter()
        .filter(|(key, _)| key.as_str() != fields::PARQUET_FIELD_ID && !is_extension_key(key))
        .collect();
    out.extend_from_slice(&count_u32(entries.len())?.to_be_bytes());
    entries.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    for (key, value) in entries {
        encode_len_prefixed(key.as_bytes(), out)?;
        encode_len_prefixed(value.as_bytes(), out)?;
    }

    let children = if variant {
        None
    } else {
        child_fields(field.data_type())
    };
    match children {
        Some(children) => encode_field_sequence(&children, out)?,
        None => out.extend_from_slice(&0_u32.to_be_bytes()),
    }
    Ok(())
}

/// Fingerprint tag of a Variant field.
///
/// A Variant commits only this byte: no storage children and no extension
/// metadata, so per-file shredding layouts and the storage spelling of the
/// `metadata`/`value` struct never change a table's fingerprint.
const VARIANT_TYPE_TAG: u8 = 0x0d;

/// Encode one pinned type tag and its inline parameters.
///
/// List and struct parameters are deliberately absent here: they exist only in
/// the following child records, so a nested type's shape is committed exactly
/// once.
///
/// # Errors
///
/// Returns [`TableError::Internal`] for any Arrow type outside the closed
/// canonical set.
fn encode_data_type(data_type: &DataType, out: &mut Vec<u8>) -> Result<(), TableError> {
    match data_type {
        DataType::Boolean => out.push(0x01),
        DataType::Int32 => out.push(0x02),
        DataType::Int64 => out.push(0x03),
        DataType::UInt32 => out.push(0x04),
        DataType::UInt64 => out.push(0x05),
        DataType::Float64 => out.push(0x06),
        DataType::Utf8 => out.push(0x07),
        DataType::Binary => out.push(0x08),
        DataType::FixedSizeBinary(width) => {
            out.push(0x09);
            out.extend_from_slice(&width.to_be_bytes());
        }
        DataType::Timestamp(unit, zone) => {
            out.push(0x0a);
            out.push(match unit {
                ArrowTimeUnit::Second => 0x00,
                ArrowTimeUnit::Millisecond => 0x01,
                ArrowTimeUnit::Microsecond => 0x02,
                ArrowTimeUnit::Nanosecond => 0x03,
            });
            match zone {
                None => out.push(0x00),
                Some(zone) => {
                    out.push(0x01);
                    encode_len_prefixed(zone.as_bytes(), out)?;
                }
            }
        }
        DataType::List(_) => out.push(0x0b),
        DataType::Struct(_) => out.push(0x0c),
        other => {
            return Err(TableError::Internal(format!(
                "canonical schema has no fingerprint tag for {other}"
            )));
        }
    }
    Ok(())
}

/// Return the ordered child fields of a nested Arrow type.
///
/// `None` marks a scalar, which encodes a zero child count.
fn child_fields(data_type: &DataType) -> Option<Fields> {
    match data_type {
        DataType::List(child) => Some(Fields::from(vec![child.as_ref().clone()])),
        DataType::Struct(children) => Some(children.clone()),
        _ => None,
    }
}

/// Encode one byte string as an unsigned big-endian `u32` length plus bytes.
///
/// # Errors
///
/// Returns [`TableError::Internal`] when the length exceeds `u32`.
fn encode_len_prefixed(value: &[u8], out: &mut Vec<u8>) -> Result<(), TableError> {
    out.extend_from_slice(&count_u32(value.len())?.to_be_bytes());
    out.extend_from_slice(value);
    Ok(())
}

/// Narrow one count to the encoding's unsigned big-endian `u32` width.
///
/// # Errors
///
/// Returns [`TableError::Internal`] when the count exceeds `u32`.
fn count_u32(value: usize) -> Result<u32, TableError> {
    u32::try_from(value)
        .map_err(|_| TableError::Internal("canonical schema count exceeds u32".to_owned()))
}

/// Fingerprint one built-in's declared fields for catalog registration.
///
/// Delegates to [`crate::schema::fingerprint::SchemaFingerprint`] so a
/// registered table and an ingested batch of the same shape always agree.
pub(crate) fn fingerprint_fields(fields: &[Field]) -> [u8; 32] {
    let owned: Vec<std::sync::Arc<Field>> =
        fields.iter().cloned().map(std::sync::Arc::new).collect();
    crate::schema::fingerprint::SchemaFingerprint::from_fields(owned.iter()).0
}

const fn definition<T: DomainTable>() -> BuiltinTableDefinition {
    BuiltinTableDefinition {
        namespace: T::NAMESPACE,
        name: T::NAME,
        payload_class: T::PAYLOAD_CLASS,
        sensitive_payload_columns: T::SENSITIVE_PAYLOAD_COLUMNS,
        arrow_fields: T::arrow_fields,
        schema_fingerprint: T::schema_fingerprint,
        schema: T::schema,
        canonical_fields: T::canonical_fields,
        canonical_physical_fingerprint: T::canonical_physical_fingerprint,
        canonical_validator: T::CANONICAL_VALIDATOR,
        derived_columns: T::DERIVED_COLUMNS,
        physical_layout: T::physical_layout,
        expiration: T::EXPIRATION,
    }
}

/// The single canonical list of twenty-five server-owned built-in tables.
pub static BUILTIN_TABLES: [BuiltinTableDefinition; 25] = [
    definition::<SpansTable>(),
    definition::<PointsTable>(),
    definition::<SeriesTable>(),
    definition::<RecordsTable>(),
    definition::<DriftObservationsTable>(),
    definition::<ResultsTable>(),
    definition::<ExecutionInputsTable>(),
    definition::<ExecutionOutputsTable>(),
    definition::<ExecutionEventsTable>(),
    definition::<EvidenceTable>(),
    definition::<ApprovalsTable>(),
    definition::<AuditLogTable>(),
    definition::<QueryProfilesTable>(),
    definition::<CallsTable>(),
    definition::<ObjectsTable>(),
    definition::<RunsTable>(),
    definition::<ParametersTable>(),
    definition::<MetricsTable>(),
    definition::<HardwareTable>(),
    definition::<ArtifactsTable>(),
    definition::<RunCardsTable>(),
    definition::<RumEventsTable>(),
    definition::<UsageHourlyTable>(),
    definition::<StorageHourlyTable>(),
    definition::<PullRequestReviewsTable>(),
];

/// Return all immutable built-in definitions.
#[must_use]
pub const fn builtin_tables() -> &'static [BuiltinTableDefinition; 25] {
    &BUILTIN_TABLES
}

/// Resolve a canonical built-in by logical namespace and table name.
#[must_use]
pub fn builtin_table(namespace: &str, name: &str) -> Option<&'static BuiltinTableDefinition> {
    BUILTIN_TABLES
        .iter()
        .find(|definition| definition.namespace == namespace && definition.name == name)
}

/// Resolve the declared expiration eligibility of one logical table.
///
/// A built-in answers its own [`DomainTable::EXPIRATION`]; every
/// caller-registered `bifrost.datasets` table is tenant-owned with no bound or
/// default, so it is retained until a tenant administrator stores a horizon;
/// any other name is retained.
#[must_use]
pub fn table_expiration(
    namespace: crate::namespaces::BifrostNamespace,
    name: &str,
) -> ExpirationDeclaration {
    let builtin = BUILTIN_TABLES.iter().find(|definition| {
        definition.name == name
            && crate::namespaces::BifrostNamespace::from_domain_namespace(definition.namespace)
                == Some(namespace)
    });
    match builtin {
        Some(definition) => definition.expiration,
        None if namespace == crate::namespaces::BifrostNamespace::Datasets => {
            ExpirationDeclaration::TENANT
        }
        None => ExpirationDeclaration::Retained,
    }
}

/// The system owner's private platform diagnostics binding,
/// `bifrost.traces.spans` under [`wyrd_spec::DataTenantId::SYSTEM_OWNER`].
///
/// The table definition itself is retained, so every tenant's own spans keep
/// their existing retention; only this one binding carries a horizon.
pub const PLATFORM_DIAGNOSTICS: (crate::namespaces::BifrostNamespace, &str) =
    (crate::namespaces::BifrostNamespace::Traces, "spans");

/// The deployment-owned expiration of the [`PLATFORM_DIAGNOSTICS`] binding:
/// the fixed platform trace visibility window,
/// [`wyrd_spec::platform_telemetry::RETENTION_DAYS`], which no tenant can
/// write or clear.
pub const PLATFORM_DIAGNOSTICS_EXPIRATION: ExpirationDeclaration =
    ExpirationDeclaration::Deployment {
        horizon: wyrd_spec::vala::expiration::ExpirationHorizon::days(
            wyrd_spec::platform_telemetry::RETENTION_DAYS,
        ),
    };

/// Every built-in table that declares expiration, as `(namespace, name,
/// declaration)`.
///
/// Forge reads this to find tables whose horizon applies without any tenant
/// policy row: deployment-owned tables and tenant tables with a default.
pub fn expirable_builtins() -> impl Iterator<
    Item = (
        crate::namespaces::BifrostNamespace,
        &'static str,
        ExpirationDeclaration,
    ),
> {
    BUILTIN_TABLES.iter().filter_map(|definition| {
        let namespace =
            crate::namespaces::BifrostNamespace::from_domain_namespace(definition.namespace)?;
        (definition.expiration != ExpirationDeclaration::Retained).then_some((
            namespace,
            definition.name,
            definition.expiration,
        ))
    })
}

/// Return the twenty-three built-in logical FQNs in canonical order.
#[must_use]
pub fn builtin_fqns() -> Vec<String> {
    BUILTIN_TABLES
        .iter()
        .map(|definition| format!("bifrost.{}.{}", definition.namespace, definition.name))
        .collect()
}

#[cfg(test)]
mod tests {
    use arrow::array::{
        ArrayRef, BinaryArray, BooleanArray, Int64Array, StringArray, StructArray, make_array,
        new_null_array,
    };
    use arrow::buffer::NullBuffer;
    use arrow::datatypes::{DataType, TimeUnit as ArrowTimeUnit};
    use arrow::record_batch::RecordBatch;
    use std::collections::HashMap;
    use std::sync::Arc;
    use wyrd_tonic::otlp::common::v1::any_value::Value;
    use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue};

    use super::*;
    use fields::{boolean, float64, int64, ts_us_utc, utf8};
    use wyrd_queue::variant::VariantViolation;
    use wyrd_spec::vala::api::{VARIANT_MAX_DEPTH, VARIANT_MAX_ENCODED_BYTES};
    use wyrd_spec::vala::{ACT_PRINCIPAL_ID, SUB_PRINCIPAL_ID};
    use wyrd_types::variant::variant_field;

    /// Usage history keeps 13 calendar months by default and at least, every
    /// other built-in is retained, every dataset is tenant-owned with no bound
    /// or default, and an unknown name is retained.
    ///
    /// # Panics
    ///
    /// Panics when a resolved declaration differs from its table's.
    #[test]
    fn table_expiration_resolves_declarations() {
        use crate::namespaces::BifrostNamespace;
        for definition in &BUILTIN_TABLES {
            let namespace = BifrostNamespace::from_domain_namespace(definition.namespace)
                .expect("built-in namespace resolves");
            assert_eq!(
                table_expiration(namespace, definition.name),
                definition.expiration
            );
        }
        let thirteen_months = Some(wyrd_spec::vala::expiration::ExpirationHorizon::months(13));
        assert_eq!(
            table_expiration(BifrostNamespace::Audit, UsageHourlyTable::NAME),
            ExpirationDeclaration::Tenant {
                minimum: thirteen_months,
                default: thirteen_months,
            }
        );
        assert_eq!(
            table_expiration(BifrostNamespace::Datasets, "events"),
            ExpirationDeclaration::TENANT
        );
        assert_eq!(
            table_expiration(BifrostNamespace::Rum, RumEventsTable::NAME),
            ExpirationDeclaration::TENANT,
            "browser events retain until a tenant administrator sets a horizon"
        );
        assert_eq!(
            table_expiration(BifrostNamespace::Traces, "not_a_table"),
            ExpirationDeclaration::Retained
        );
        assert_eq!(
            expirable_builtins().count(),
            BUILTIN_TABLES
                .iter()
                .filter(|definition| definition.expiration != ExpirationDeclaration::Retained)
                .count()
        );
    }

    /// The registry owns three `OTel` signal tables and no removed physical name.
    ///
    /// The trace-child and `GenAI` tables were registered physical schemas
    /// that no writer ever filled; a canonical span now carries its own
    /// events, links, and `GenAI` promotions. Absence is enforced here by the
    /// closed registry itself: a removed name cannot resolve, so nothing
    /// downstream can create, query, or maintain it.
    ///
    /// # Panics
    ///
    /// Panics when a canonical signal table stops resolving or a removed
    /// physical name resolves again.
    #[test]
    fn canonical_otel_registry_has_no_child_or_genai_tables() {
        for (namespace, name) in [
            ("traces", "spans"),
            ("logs", "records"),
            ("metrics", "points"),
        ] {
            assert!(
                builtin_table(namespace, name).is_some(),
                "the canonical {namespace}.{name} signal table resolves"
            );
        }
        for (namespace, name) in [
            ("traces", "events"),
            ("traces", "links"),
            ("genai", "messages"),
            ("genai", "embeddings"),
            ("genai", "tool_calls"),
            ("genai", "memory"),
            ("eval", "runs"),
            ("eval", "assertions"),
            ("eval", "result_items"),
            ("eval", "observations"),
        ] {
            assert!(
                builtin_table(namespace, name).is_none(),
                "the removed bifrost.{namespace}.{name} table must not resolve"
            );
        }
        let fqns = builtin_fqns();
        assert_eq!(BUILTIN_TABLES.len(), fqns.len());
        assert!(
            !fqns.iter().any(|fqn| fqn.starts_with("bifrost.genai.")),
            "no GenAI namespace table remains: {fqns:?}"
        );
    }

    #[test]
    fn registry_definition_and_trait_schema_match() {
        let spans = builtin_table("traces", "spans").expect("spans definition");
        assert_eq!(
            (spans.schema_fingerprint)(),
            SpansTable::schema_fingerprint()
        );
        assert_eq!((spans.schema)(), SpansTable::schema());
    }

    /// The wire zone clients and the server spell stored timestamps with is
    /// the one iceberg-rust reads a `timestamptz` back with.
    ///
    /// # Panics
    ///
    /// Panics when the two spellings differ.
    #[test]
    fn the_wire_utc_zone_is_icebergs() {
        assert_eq!(
            wyrd_spec::vala::api::UTC_TIME_ZONE,
            iceberg::arrow::UTC_TIME_ZONE
        );
    }

    /// Every built-in keeps its managed columns and a stable fingerprint, and
    /// carries no tenant row column.
    ///
    /// # Panics
    ///
    /// Panics when a built-in's fingerprint is unset or unstable, or its
    /// physical schema lacks `wyrd_ingested_at` or carries a tenant column.
    #[test]
    fn every_builtin_has_stable_schema_fingerprint_and_physical_columns() {
        for definition in builtin_tables() {
            let fields = (definition.arrow_fields)();
            let fingerprint = (definition.schema_fingerprint)();
            assert_ne!(
                fingerprint, [0; 32],
                "{}.{}",
                definition.namespace, definition.name
            );
            assert_eq!(fingerprint, fingerprint_fields(&fields));
            let schema = (definition.schema)();
            assert!(schema.field_with_name(WYRD_INGESTED_AT).is_ok());
            assert!(schema.field_with_name("data_tenant_id").is_err());
        }
    }

    /// Every built-in matches the storage ledger: its pinned time column is a
    /// non-null zoned timestamp, partitioned alone at the ledger granularity;
    /// attributable tables sort environment, Service name, and Service version
    /// nulls first, then time newest first, while audit sorts on time alone;
    /// each Bloom default is exactly the ledger's; and every table but usage
    /// declares the six shared dimensions once. Usage sorts hour then source,
    /// blooms its delivery id, and declares none of them.
    ///
    /// # Panics
    ///
    /// Panics when a built-in drifts from its ledger row.
    #[test]
    fn every_builtin_partitions_and_sorts_on_its_time_column() {
        const ATTRIBUTION: [&str; 5] = [
            "service_name",
            "subject_name",
            "workload_card_uid",
            "subject_card_uid",
            "run_id",
        ];
        let otlp_instant = DataType::Timestamp(ArrowTimeUnit::Nanosecond, Some("+00:00".into()));
        for definition in builtin_tables() {
            let fqn = format!("bifrost.{}.{}", definition.namespace, definition.name);
            let (column, transform, lookup): (_, _, &[&str]) =
                match (definition.namespace, definition.name) {
                    ("traces", "spans") => (
                        "start_time_unix_nano",
                        PartitionTransformWire::Hour,
                        &["trace_id"],
                    ),
                    ("logs", "records") => (
                        "time_unix_nano",
                        PartitionTransformWire::Hour,
                        &["trace_id"],
                    ),
                    ("metrics", "points") => (
                        "time_unix_nano",
                        PartitionTransformWire::Hour,
                        &["metric_name", "series_id"],
                    ),
                    ("metrics", "series") => (
                        "hour_unix_nano",
                        PartitionTransformWire::Hour,
                        &["series_id", "metric_name"],
                    ),
                    ("gateway", "calls") => (
                        "started_at",
                        PartitionTransformWire::Hour,
                        &["call_id", "requested_deployment"],
                    ),
                    ("drift", "observations") => {
                        ("created_at", PartitionTransformWire::Day, &["series"])
                    }
                    ("verification", "results") => (
                        "ended_at",
                        PartitionTransformWire::Day,
                        &[
                            "result_id",
                            "execution_id",
                            "verifier_card_uid",
                            "binding_id",
                            "group_id",
                        ],
                    ),
                    ("verification", "execution_inputs") => (
                        "recorded_at",
                        PartitionTransformWire::Day,
                        &[
                            "execution_id",
                            "verifier_card_uid",
                            "binding_id",
                            "group_id",
                        ],
                    ),
                    ("verification", "execution_outputs") => (
                        "ended_at",
                        PartitionTransformWire::Day,
                        &["result_id", "execution_id"],
                    ),
                    ("verification", "execution_events") => (
                        "occurred_at",
                        PartitionTransformWire::Day,
                        &["event_id", "execution_id", "verifier_card_uid"],
                    ),
                    ("verification", "evidence") => (
                        "recorded_at",
                        PartitionTransformWire::Day,
                        &["evidence_id", "commit", "verifier_card_uid"],
                    ),
                    ("verification", "approvals") => (
                        "decided_at",
                        PartitionTransformWire::Day,
                        &["approval_id", "execution_id"],
                    ),
                    ("storage", "objects") => (
                        "recorded_at",
                        PartitionTransformWire::Day,
                        &["storage_path", "sha256"],
                    ),
                    ("experiments", "runs") => ("started_at", PartitionTransformWire::Day, &[]),
                    ("experiments", "parameters" | "artifacts" | "run_cards") => {
                        ("run_started_at", PartitionTransformWire::Day, &[])
                    }
                    ("experiments", "metrics" | "hardware") => {
                        ("observed_at", PartitionTransformWire::Day, &[])
                    }
                    ("rum", "events") => (
                        "wyrd_ingested_at",
                        PartitionTransformWire::Hour,
                        &["application_id", "session_id", "event_id", "trace_id"],
                    ),
                    ("system", "audit_log") => ("created_at", PartitionTransformWire::Day, &[]),
                    ("system", "query_profiles") => (
                        "recorded_at",
                        PartitionTransformWire::Day,
                        &["wyrd_request_id"],
                    ),
                    ("system", "usage_hourly") => {
                        ("hour_start", PartitionTransformWire::Day, &["delivery_id"])
                    }
                    ("system", "storage_hourly") => {
                        ("hour_start", PartitionTransformWire::Day, &["origin"])
                    }
                    ("github", "pull_request_reviews") => (
                        "observed_at",
                        PartitionTransformWire::Day,
                        &[
                            "host",
                            "repository_id",
                            "pr_number",
                            "head_sha",
                            "generation",
                            "request_key",
                            "delivery_id",
                            "execution_id",
                            "verifier_card_uid",
                        ],
                    ),
                    _ => panic!("{fqn} declares no pinned time column"),
                };
            let usage = definition.name == "usage_hourly";
            let storage_hourly = definition.name == "storage_hourly";
            let audit = matches!(definition.name, "audit_log" | "query_profiles");
            // Tracking sorts and Blooms are their own approved layouts, pinned
            // by `tables::experiments`' layout test.
            let tracking = definition.namespace == "experiments";
            let declared = (definition.physical_layout)();
            assert_eq!(declared.time_column.as_deref(), Some(column), "{fqn}");
            assert_eq!(
                declared.partition_by,
                vec![PartitionFieldWire::new(column, transform)],
                "{fqn} partitions only on its time column"
            );
            let sort = if usage {
                vec![sort_asc(column), sort_asc("source")]
            } else if storage_hourly {
                vec![sort_asc(column), sort_asc("origin")]
            } else if definition.namespace == "github" {
                vec![
                    sort_asc("host"),
                    sort_asc("repository_id"),
                    sort_asc("pr_number"),
                    sort_desc(column),
                    sort_desc("generation"),
                ]
            } else if audit {
                vec![sort_desc(column)]
            } else {
                vec![
                    sort_asc_nulls_first("deployment_environment"),
                    sort_asc_nulls_first("service_name"),
                    sort_asc_nulls_first("service_version"),
                    sort_desc(column),
                ]
            };
            if !tracking {
                assert_eq!(declared.sort_keys, sort, "{fqn} sort keys");
            }
            let blooms: Vec<&str> =
                if usage || storage_hourly || definition.name == "query_profiles" {
                    lookup.to_vec()
                } else if audit {
                    vec![
                        "sub_principal_id",
                        "act_principal_id",
                        "wyrd_request_id",
                        "resource",
                    ]
                } else {
                    ATTRIBUTION.iter().chain(lookup).copied().collect()
                };
            if !tracking {
                assert_eq!(declared.bloom_columns, blooms, "{fqn} Bloom defaults");
            }
            let schema = (definition.schema)();
            for dimension in SHARED_DIMENSIONS {
                let declared: Vec<_> = schema
                    .fields()
                    .iter()
                    .filter(|field| field.name() == dimension)
                    .collect();
                if usage || storage_hourly {
                    assert!(declared.is_empty(), "{fqn} declares no {dimension}");
                    continue;
                }
                assert_eq!(declared.len(), 1, "{fqn} declares {dimension} once");
                assert_eq!(
                    declared[0].data_type(),
                    &DataType::Utf8,
                    "{fqn}.{dimension}"
                );
                assert!(declared[0].is_nullable(), "{fqn}.{dimension} is nullable");
            }
            let field = schema
                .field_with_name(column)
                .unwrap_or_else(|_| panic!("{fqn} has its time column {column}"));
            assert!(!field.is_nullable(), "{fqn}.{column} is non-null");
            assert!(
                crate::catalog::TimePrecision::of(field.data_type()).is_some(),
                "{fqn}.{column} is a µs or ns timestamp"
            );
            if definition.namespace == "traces"
                || definition.namespace == "metrics"
                || definition.namespace == "logs"
            {
                assert_eq!(field.data_type(), &otlp_instant, "{fqn}.{column}");
            }
            let resolved =
                crate::catalog::layout::PhysicalLayout::resolve(&fqn, &schema, Some(&declared))
                    .unwrap_or_else(|error| panic!("{fqn} resolves: {error}"));
            assert_eq!(resolved.time_column(), column, "{fqn}");
        }
    }

    /// One verification table's complete approved physical contract.
    struct VerificationContract {
        /// The Bifrost namespace, e.g. `drift`.
        namespace: &'static str,
        /// The table name within `namespace`.
        name: &'static str,
        /// Authored columns in their exact declared order.
        columns: Vec<Field>,
        /// The table's complete default Bloom set.
        blooms: &'static [&'static str],
    }

    /// The approved contract for all eight verification tables.
    fn verification_contracts() -> Vec<VerificationContract> {
        vec![
            VerificationContract {
                namespace: "drift",
                name: "observations",
                columns: vec![
                    utf8("record_id", false),
                    utf8("series", false),
                    float64("num_value", true),
                    utf8("str_value", true),
                    utf8("session_id", true),
                    ts_us_utc("created_at", false),
                    utf8("service_name", true),
                    utf8("service_version", true),
                    utf8("deployment_environment", true),
                    utf8("subject_kind", true),
                    utf8("subject_name", true),
                    utf8("subject_version", true),
                ],
                blooms: &[
                    "service_name",
                    "subject_name",
                    WORKLOAD_CARD_UID,
                    SUBJECT_CARD_UID,
                    RUN_ID,
                    "series",
                ],
            },
            verification_results_contract(),
            VerificationContract {
                namespace: "verification",
                name: "execution_inputs",
                columns: vec![
                    utf8("execution_id", false),
                    utf8("verifier_card_uid", false),
                    utf8("binding_id", true),
                    utf8("group_id", true),
                    utf8("origin", false),
                    boolean("queue_execution", false),
                    variant_field("inputs", false),
                    variant_field("activation", true),
                    ts_us_utc("recorded_at", false),
                    utf8("service_name", true),
                    utf8("service_version", true),
                    utf8("deployment_environment", true),
                    utf8("subject_kind", true),
                    utf8("subject_name", true),
                    utf8("subject_version", true),
                ],
                blooms: &[
                    "service_name",
                    "subject_name",
                    WORKLOAD_CARD_UID,
                    SUBJECT_CARD_UID,
                    RUN_ID,
                    "execution_id",
                    "verifier_card_uid",
                    "binding_id",
                    "group_id",
                ],
            },
            VerificationContract {
                namespace: "verification",
                name: "execution_outputs",
                columns: vec![
                    utf8("result_id", false),
                    utf8("execution_id", false),
                    ts_us_utc("ended_at", false),
                    variant_field("output", false),
                    utf8("service_name", true),
                    utf8("service_version", true),
                    utf8("deployment_environment", true),
                    utf8("subject_kind", true),
                    utf8("subject_name", true),
                    utf8("subject_version", true),
                ],
                blooms: &[
                    "service_name",
                    "subject_name",
                    WORKLOAD_CARD_UID,
                    SUBJECT_CARD_UID,
                    RUN_ID,
                    "result_id",
                    "execution_id",
                ],
            },
            VerificationContract {
                namespace: "verification",
                name: "execution_events",
                columns: vec![
                    utf8("event_id", false),
                    utf8("execution_id", false),
                    int64("sequence", false),
                    utf8("event", false),
                    utf8("status", true),
                    utf8("verifier_card_uid", false),
                    utf8("step_id", true),
                    int64("item_index", true),
                    int64("iteration_index", true),
                    int64("attempt", true),
                    utf8("publication_name", true),
                    utf8("publication_kind", true),
                    int64("size_bytes", true),
                    int64("file_count", true),
                    utf8("sha256", true),
                    utf8("reason", true),
                    variant_field("value", true),
                    ts_us_utc("occurred_at", false),
                    utf8("service_name", true),
                    utf8("service_version", true),
                    utf8("deployment_environment", true),
                    utf8("subject_kind", true),
                    utf8("subject_name", true),
                    utf8("subject_version", true),
                ],
                blooms: &[
                    "service_name",
                    "subject_name",
                    WORKLOAD_CARD_UID,
                    SUBJECT_CARD_UID,
                    RUN_ID,
                    "event_id",
                    "execution_id",
                    "verifier_card_uid",
                ],
            },
            VerificationContract {
                namespace: "verification",
                name: "evidence",
                columns: vec![
                    utf8("evidence_id", false),
                    utf8("host", false),
                    utf8("repository_id", false),
                    utf8("commit", false),
                    utf8("input", false),
                    utf8("verifier_card_uid", false),
                    utf8("sha256", false),
                    variant_field("value", false),
                    ts_us_utc("recorded_at", false),
                    utf8("service_name", true),
                    utf8("service_version", true),
                    utf8("deployment_environment", true),
                    utf8("subject_kind", true),
                    utf8("subject_name", true),
                    utf8("subject_version", true),
                ],
                blooms: &[
                    "service_name",
                    "subject_name",
                    WORKLOAD_CARD_UID,
                    SUBJECT_CARD_UID,
                    RUN_ID,
                    "evidence_id",
                    "commit",
                    "verifier_card_uid",
                ],
            },
            VerificationContract {
                namespace: "verification",
                name: "approvals",
                columns: vec![
                    utf8("approval_id", false),
                    utf8("execution_id", false),
                    utf8("verifier_card_uid", false),
                    utf8("decision", false),
                    utf8("actor_id", false),
                    utf8("reason", true),
                    ts_us_utc("decided_at", false),
                    utf8("service_name", true),
                    utf8("service_version", true),
                    utf8("deployment_environment", true),
                    utf8("subject_kind", true),
                    utf8("subject_name", true),
                    utf8("subject_version", true),
                ],
                blooms: &[
                    "service_name",
                    "subject_name",
                    WORKLOAD_CARD_UID,
                    SUBJECT_CARD_UID,
                    RUN_ID,
                    "approval_id",
                    "execution_id",
                ],
            },
        ]
    }

    /// The approved contract for `verification.results`, the payload-free
    /// result summary.
    fn verification_results_contract() -> VerificationContract {
        VerificationContract {
            namespace: "verification",
            name: "results",
            columns: vec![
                utf8("result_id", false),
                utf8("execution_id", false),
                utf8("execution_status", false),
                utf8("verdict", false),
                utf8("verifier_version", false),
                utf8("verifier_card_uid", false),
                utf8("binding_id", true),
                utf8("group_id", true),
                utf8("trigger_identity", true),
                ts_us_utc("window_start", true),
                ts_us_utc("window_end", true),
                ts_us_utc("started_at", false),
                ts_us_utc("ended_at", false),
                utf8("service_name", true),
                utf8("service_version", true),
                utf8("deployment_environment", true),
                utf8("subject_kind", true),
                utf8("subject_name", true),
                utf8("subject_version", true),
            ],
            blooms: &[
                "service_name",
                "subject_name",
                WORKLOAD_CARD_UID,
                SUBJECT_CARD_UID,
                RUN_ID,
                "result_id",
                "execution_id",
                "verifier_card_uid",
                "binding_id",
                "group_id",
            ],
        }
    }

    /// The managed envelope Bifrost appends after a verification table's
    /// authored columns, in physical order.
    ///
    /// This is the eight-field envelope the Bifrost design fixes for every
    /// table: nullable `workload_card_uid`, `subject_card_uid`, and `run_id`,
    /// the required `sub_principal_id`/`act_principal_id` pair, the required
    /// request and ingestion-time columns, and the required server-stamped
    /// UUIDv7 `wyrd_row_id`. The tenant is a property of the physical table and
    /// of each Parquet footer, never a row column.
    fn verification_managed_envelope() -> Vec<Field> {
        vec![
            utf8(WORKLOAD_CARD_UID, true),
            utf8(SUBJECT_CARD_UID, true),
            utf8(RUN_ID, true),
            utf8(SUB_PRINCIPAL_ID, false),
            utf8(ACT_PRINCIPAL_ID, false),
            utf8(wyrd_spec::vala::WYRD_REQUEST_ID, false),
            ts_us_utc(WYRD_INGESTED_AT, false),
            Field::new(
                wyrd_spec::vala::WYRD_ROW_ID,
                DataType::FixedSizeBinary(16),
                false,
            ),
        ]
    }

    /// The five verification tables carry exactly their approved physical
    /// contract: authored columns, the appended managed envelope, order, types,
    /// nullability, daily partition, and the resolved
    /// Bloom-column union.
    ///
    /// These schemas are a published contract — three SDKs project rows into
    /// them and dashboards query them — so a reordered, retyped, renamed, or
    /// newly nullable column is a breaking change rather than an
    /// implementation detail. Pinning the whole physical list here, including
    /// the shared dimensions and the Variant payloads, is what makes that break
    /// fail in this crate instead of at a caller's insert.
    ///
    /// # Panics
    ///
    /// Panics when any verification table drifts from that contract.
    #[test]
    fn verification_tables_match_their_approved_schemas() {
        for contract in verification_contracts() {
            let VerificationContract {
                namespace,
                name,
                columns,
                blooms,
            } = contract;
            let definition = builtin_table(namespace, name)
                .unwrap_or_else(|| panic!("bifrost.{namespace}.{name} is a registered built-in"));
            assert_eq!(
                (definition.arrow_fields)(),
                columns,
                "bifrost.{namespace}.{name} authored columns, order, types, and nullability"
            );
            let mut physical = columns.clone();
            physical.extend(verification_managed_envelope());
            assert_eq!(
                (definition.schema)()
                    .fields()
                    .iter()
                    .map(|field| field.as_ref().clone())
                    .collect::<Vec<_>>(),
                physical,
                "bifrost.{namespace}.{name} complete physical schema"
            );

            let layout = (definition.physical_layout)();
            assert_eq!(
                crate::catalog::TimeAxis::of_wire(&layout).granularity(),
                crate::catalog::layout::TimeGranularity::Day,
                "bifrost.{namespace}.{name} partitions by UTC day"
            );
            let canonical = crate::catalog::layout::PhysicalLayout::resolve(
                &format!("bifrost.{namespace}.{name}"),
                &(definition.schema)(),
                Some(&layout),
            )
            .expect("verification layout resolves");
            assert_eq!(
                canonical.bloom_columns(),
                blooms.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>(),
                "bifrost.{namespace}.{name} resolves exactly its declared Bloom set"
            );
        }
    }

    /// A raw observation names its subject Card and never a Verifier, a
    /// binding, or a user-authored correlation column.
    ///
    /// `drift_ref` is the retired Verifier pointer, and
    /// the workload, subject, and Run columns are managed correlation. Any of
    /// them reappearing as an authored payload column would let one raw input
    /// be attributed to, or duplicated per, a Verifier binding.
    ///
    /// # Panics
    ///
    /// Panics when the observation table authors a forbidden column.
    #[test]
    fn observation_tables_author_no_verifier_or_correlation_columns() {
        for (namespace, forbidden) in [(
            "drift",
            ["drift_ref", RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID],
        )] {
            let authored: Vec<String> = (builtin_table(namespace, "observations")
                .expect("observation table")
                .arrow_fields)()
            .iter()
            .map(|field| field.name().clone())
            .collect();
            for column in forbidden {
                assert!(
                    !authored.iter().any(|name| name == column),
                    "bifrost.{namespace}.observations authors no {column}: {authored:?}"
                );
            }
        }
    }

    /// Every built-in declares a layout that resolves through the one entry
    /// point a caller uses and is a fixed point of resolution. The dynamic
    /// declaration matrix is owned by `catalog::layout`.
    #[test]
    fn physical_layout_contract_all_builtins() {
        assert_builtin_layouts_are_canonical_fixed_points();
    }

    /// Proves every built-in table declares a layout that resolves and is a
    /// fixed point of resolution.
    ///
    /// Each built-in must resolve through the same
    /// [`crate::catalog::layout::PhysicalLayout::resolve`] entry point a caller
    /// uses, resolve exactly its declared Bloom set, and name only columns
    /// that exist. Re-resolving the stored wire form must reproduce it byte
    /// for byte.
    ///
    /// # Panics
    ///
    /// Panics when any built-in violates one of those invariants.
    fn assert_builtin_layouts_are_canonical_fixed_points() {
        for definition in builtin_tables() {
            let fqn = format!("bifrost.{}.{}", definition.namespace, definition.name);
            let schema = (definition.schema)();
            let declared = (definition.physical_layout)();
            let canonical =
                crate::catalog::layout::PhysicalLayout::resolve(&fqn, &schema, Some(&declared))
                    .unwrap_or_else(|error| panic!("{fqn} declares a canonical layout: {error}"));

            assert_eq!(
                canonical.time_axis(),
                crate::catalog::TimeAxis::of_wire(&declared),
                "{fqn} partitions at its declared granularity"
            );
            // Nothing is injected: the canonical order is exactly what the
            // built-in declared, in its declared order.
            assert_eq!(
                canonical
                    .sort_keys()
                    .iter()
                    .map(|key| key.column().to_owned())
                    .collect::<Vec<_>>(),
                declared
                    .sort_keys
                    .iter()
                    .map(|key| key.column.clone())
                    .collect::<Vec<_>>(),
                "{fqn} canonical sort order must equal its declaration"
            );
            assert_eq!(
                canonical.bloom_columns(),
                declared.bloom_columns.as_slice(),
                "{fqn} resolves exactly its declared Bloom set"
            );
            for key in canonical.sort_keys() {
                assert!(
                    schema.field_with_name(key.column()).is_ok(),
                    "{fqn} sort column {} is absent from its schema",
                    key.column()
                );
            }
            // Resolution is a fixed point: the stored form of a canonical
            // layout re-resolves to itself.
            let stored = canonical.to_wire();
            let round_tripped =
                crate::catalog::layout::PhysicalLayout::from_stored_wire(&fqn, &schema, &stored)
                    .unwrap_or_else(|error| panic!("{fqn} stored layout re-resolves: {error}"));
            assert_eq!(round_tripped.to_wire(), stored);
        }
    }

    /// One attribute entry used by the round-trip fixtures.
    fn attribute(key: &str, value: Value) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue { value: Some(value) }),
        }
    }

    /// One span carrying a nested event, a link, and an entity reference.
    fn span_fixture() -> Vec<wyrd_tonic::otlp::trace::v1::ResourceSpans> {
        use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, span};
        vec![ResourceSpans {
            resource: Some(wyrd_tonic::otlp::resource::v1::Resource {
                attributes: vec![attribute(
                    "service.name",
                    Value::StringValue("wyrd".to_owned()),
                )],
                dropped_attributes_count: 0,
                entity_refs: Vec::new(),
            }),
            scope_spans: vec![ScopeSpans {
                scope: None,
                spans: vec![Span {
                    trace_id: vec![1; 16],
                    span_id: vec![2; 8],
                    trace_state: String::new(),
                    parent_span_id: Vec::new(),
                    flags: 0,
                    name: "round-trip".to_owned(),
                    kind: span::SpanKind::Internal as i32,
                    start_time_unix_nano: 1,
                    end_time_unix_nano: 2,
                    attributes: vec![attribute("k", Value::IntValue(1))],
                    dropped_attributes_count: 0,
                    events: vec![span::Event {
                        time_unix_nano: 1,
                        name: "event".to_owned(),
                        attributes: Vec::new(),
                        dropped_attributes_count: 0,
                    }],
                    dropped_events_count: 0,
                    links: vec![span::Link {
                        trace_id: vec![3; 16],
                        span_id: vec![4; 8],
                        trace_state: String::new(),
                        attributes: Vec::new(),
                        dropped_attributes_count: 0,
                        flags: 0,
                    }],
                    dropped_links_count: 0,
                    status: None,
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }]
    }

    /// One log record carrying a body and an attribute payload.
    fn log_fixture() -> Vec<wyrd_tonic::otlp::logs::v1::ResourceLogs> {
        use wyrd_tonic::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
        vec![ResourceLogs {
            resource: None,
            scope_logs: vec![ScopeLogs {
                scope: None,
                log_records: vec![LogRecord {
                    body: Some(AnyValue {
                        value: Some(Value::StringValue("round-trip".to_owned())),
                    }),
                    attributes: vec![attribute("k", Value::BoolValue(true))],
                    ..LogRecord::default()
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }]
    }

    /// One histogram point carrying nested buckets and bounds.
    fn metric_fixture() -> Vec<wyrd_tonic::otlp::metrics::v1::ResourceMetrics> {
        use wyrd_tonic::otlp::metrics::v1::{
            Histogram, HistogramDataPoint, Metric, ResourceMetrics, ScopeMetrics, metric,
        };
        vec![ResourceMetrics {
            resource: None,
            scope_metrics: vec![ScopeMetrics {
                scope: None,
                metrics: vec![Metric {
                    name: "round.trip".to_owned(),
                    description: String::new(),
                    unit: String::new(),
                    metadata: Vec::new(),
                    data: Some(metric::Data::Histogram(Histogram {
                        data_points: vec![HistogramDataPoint {
                            attributes: Vec::new(),
                            start_time_unix_nano: 1,
                            time_unix_nano: 2,
                            count: 3,
                            sum: Some(1.0),
                            bucket_counts: vec![1, 2],
                            explicit_bounds: vec![0.5],
                            exemplars: Vec::new(),
                            flags: 0,
                            min: None,
                            max: None,
                        }],
                        aggregation_temporality: 1,
                    })),
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }]
    }

    /// The four resource shapes the promotion test repeats on every signal:
    /// absent, present but empty, final-occurrence and wrong-type edges, and
    /// correctly typed values with an older environment key.
    fn promotion_resources() -> [Option<wyrd_tonic::otlp::resource::v1::Resource>; 4] {
        let resource = |attributes| {
            Some(wyrd_tonic::otlp::resource::v1::Resource {
                attributes,
                dropped_attributes_count: 0,
                entity_refs: Vec::new(),
            })
        };
        let text = |value: &str| Value::StringValue(value.to_owned());
        [
            None,
            resource(Vec::new()),
            resource(vec![
                attribute("service.namespace", text("first")),
                attribute("service.namespace", text("final")),
                attribute("service.instance.id", text("pod-1")),
                attribute("service.instance.id", Value::IntValue(9)),
                attribute("process.pid", text("42")),
                attribute("telemetry.sdk.name", text("")),
                attribute("telemetry.sdk.language", Value::BoolValue(true)),
            ]),
            resource(vec![
                attribute("service.instance.id", text("pod-2")),
                attribute("process.pid", Value::IntValue(9_007_199_254_740_993)),
                attribute("telemetry.sdk.name", text("opentelemetry")),
                attribute("telemetry.sdk.language", text("python")),
                attribute("telemetry.sdk.version", text("1.38.0")),
                attribute("deployment.environment.name", Value::IntValue(1)),
                attribute("deployment.environment", text("staging")),
            ]),
        ]
    }

    /// Assert one signal batch's promoted resource columns for the four
    /// [`promotion_resources`] rows, in order.
    ///
    /// # Panics
    ///
    /// Panics when a presence bit, promoted value, or retained raw attribute
    /// differs from the final typed occurrence.
    fn assert_resource_promotions(batch: &RecordBatch, signal: &str) {
        let text = |name: &str| -> Vec<Option<String>> {
            let values = batch
                .column_by_name(name)
                .and_then(|column| column.as_any().downcast_ref::<StringArray>())
                .unwrap_or_else(|| panic!("{signal} has text column {name}"));
            (0..values.len())
                .map(|row| values.is_valid(row).then(|| values.value(row).to_owned()))
                .collect()
        };
        let owned = |values: [Option<&str>; 4]| values.map(|value| value.map(str::to_owned));
        assert_eq!(batch.num_rows(), 4, "{signal} accepts every resource shape");
        let present = batch
            .column_by_name("resource_present")
            .and_then(|column| column.as_any().downcast_ref::<BooleanArray>())
            .expect("resource presence");
        assert_eq!(
            (0..4).map(|row| present.value(row)).collect::<Vec<_>>(),
            [false, true, true, true],
            "{signal} keeps absent apart from present-empty"
        );
        for (name, expected) in [
            ("service_namespace", [None, None, Some("final"), None]),
            ("service_instance_id", [None, None, None, Some("pod-2")]),
            (
                "telemetry_sdk_name",
                [None, None, Some(""), Some("opentelemetry")],
            ),
            ("telemetry_sdk_language", [None, None, None, Some("python")]),
            ("telemetry_sdk_version", [None, None, None, Some("1.38.0")]),
            (
                "deployment_environment",
                [None, None, None, Some("staging")],
            ),
            ("subject_kind", [None; 4]),
            ("subject_name", [None; 4]),
            ("subject_version", [None; 4]),
        ] {
            assert_eq!(text(name), owned(expected), "{signal} {name}");
        }
        let pid = batch
            .column_by_name("process_pid")
            .and_then(|column| column.as_any().downcast_ref::<Int64Array>())
            .expect("process_pid is Int64");
        assert_eq!(
            (0..4)
                .map(|row| pid.is_valid(row).then(|| pid.value(row)))
                .collect::<Vec<_>>(),
            [None, None, None, Some(9_007_199_254_740_993)],
            "{signal} promotes only an integer pid, exactly"
        );
        let raw = batch
            .column_by_name("resource_attributes")
            .expect("resource attributes");
        let raw = |row| {
            wyrd_queue::variant::variant_cell_to_json(raw.as_ref(), row).expect("raw decodes")
        };
        assert_eq!(raw(1), serde_json::json!({}));
        assert_eq!(raw(2)["service.instance.id"], serde_json::json!(9));
        assert_eq!(raw(2)["process.pid"], serde_json::json!("42"));
        assert_eq!(raw(3)["deployment.environment.name"], serde_json::json!(1));
        assert_eq!(
            raw(3)["deployment.environment"],
            serde_json::json!("staging")
        );
    }

    /// Every signal promotes the same final typed resource values and keeps
    /// the raw attributes, and each ledger has its approved width.
    ///
    /// # Panics
    ///
    /// Panics when a promotion parses, stringifies, or reads an earlier
    /// occurrence, when absent and present-empty resources merge, when a raw
    /// value is lost, or when a signal's complete column count differs.
    #[test]
    fn resource_promotions_preserve_final_typed_values() {
        let [spans, logs, metrics] = promotion_batches();
        assert_resource_promotions(&spans, "spans");
        assert_resource_promotions(&logs, "logs");
        assert_resource_promotions(&metrics, "metrics");

        for (fields, width) in [
            (traces::spans::SPAN_FIELDS, 66),
            (logs::records::LOG_FIELDS, 47),
            (metrics::points::METRIC_FIELDS, 60),
        ] {
            assert_eq!(
                managed_columns::canonical_physical_fields(fields).len(),
                width
            );
        }
    }

    /// The span, log, and metric batches projected from every
    /// [`promotion_resources`] shape, with correlation columns.
    ///
    /// # Panics
    ///
    /// Panics when a fixture does not project.
    fn promotion_batches() -> [RecordBatch; 3] {
        let resources = promotion_resources();
        let template = span_fixture().remove(0);
        let spans: Vec<_> = resources
            .iter()
            .cloned()
            .map(|resource| wyrd_tonic::otlp::trace::v1::ResourceSpans {
                resource,
                ..template.clone()
            })
            .collect();
        let template = log_fixture().remove(0);
        let logs: Vec<_> = resources
            .iter()
            .cloned()
            .map(|resource| wyrd_tonic::otlp::logs::v1::ResourceLogs {
                resource,
                ..template.clone()
            })
            .collect();
        let template = metric_fixture().remove(0);
        let metrics: Vec<_> = resources
            .iter()
            .cloned()
            .map(|resource| wyrd_tonic::otlp::metrics::v1::ResourceMetrics {
                resource,
                ..template.clone()
            })
            .collect();
        [
            traces::project_resource_spans(&spans, None, usize::MAX)
                .expect("spans project")
                .0,
            logs::project_resource_logs(&logs, None, usize::MAX)
                .expect("logs project")
                .0,
            metrics::project_resource_metrics(&metrics, None, usize::MAX)
                .expect("metrics project")
                .0,
        ]
    }

    /// Every OTLP table's rows, nanosecond instants and 16-byte ids
    /// included, round-trip through a sealed Vortex run unchanged.
    ///
    /// # Panics
    ///
    /// Panics when a table's batch does not write, open, or decode back to
    /// the rows written.
    #[test]
    fn otlp_rows_round_trip_through_a_sealed_vortex_run() {
        let directory = tempfile::tempdir().expect("run directory");
        for (name, batch) in ["spans", "logs", "metrics"]
            .into_iter()
            .zip(promotion_batches())
        {
            let registered =
                iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&batch.schema())
                    .expect("the batch has an Iceberg projection");
            let stamped =
                stamp_registered_field_ids(&batch, &registered).expect("the batch stamps");
            let path = directory.path().join(format!("{name}.vortex"));
            std::fs::write(
                &path,
                crate::vortex::tests::write_sealed(
                    &stamped,
                    &[],
                    wyrd_spec::DataTenantId::new_v7(),
                ),
            )
            .expect("the run is stored");
            let decoded: Vec<RecordBatch> = crate::vortex::SealedRun::open_recovered(&path)
                .expect("the run opens")
                .into_batches(None, 8192)
                .expect("the run decodes")
                .collect::<Result<_, _>>()
                .expect("every batch decodes");
            let decoded = arrow::compute::concat_batches(&stamped.schema(), &decoded)
                .expect("decoded batches share the sealed schema");
            assert_eq!(decoded, stamped, "{name} rows round-trip");
        }
    }

    /// Replace every row of `name` with a value no source field derives.
    ///
    /// # Panics
    ///
    /// Panics when the column is missing or of an unforgeable type.
    fn forged(batch: &RecordBatch, name: &str) -> RecordBatch {
        let index = batch.schema().index_of(name).expect("the column exists");
        let rows = batch.num_rows();
        let column = batch.column(index);
        let forged: ArrayRef = match column.data_type() {
            DataType::Utf8 => Arc::new(StringArray::from(vec![Some("forged"); rows])),
            DataType::Int64 => Arc::new(Int64Array::from(vec![424_242_i64; rows])),
            DataType::Boolean => Arc::new(
                arrow::compute::not(
                    column
                        .as_any()
                        .downcast_ref::<BooleanArray>()
                        .expect("bool"),
                )
                .expect("negation"),
            ),
            other => panic!("{name} has unforgeable type {other}"),
        };
        let mut columns = batch.columns().to_vec();
        columns[index] = forged;
        RecordBatch::try_new(batch.schema(), columns).expect("the forged batch assembles")
    }

    /// A native canonical signal batch is accepted only when every derived
    /// column equals what the projection derives from the row's own source
    /// fields; one forged filter value refuses the whole batch, and a
    /// wrongly typed `GenAI` source refuses as it rejects an OTLP span.
    ///
    /// # Panics
    ///
    /// Panics when a projected batch is refused, a forged derived column is
    /// accepted, or a refusal is not the catalogued schema-parse error.
    #[test]
    fn native_canonical_signals_refuse_forged_derivations() {
        let resource = [
            "service_name",
            "service_version",
            "deployment_environment",
            "service_namespace",
            "service_instance_id",
            "process_pid",
            "telemetry_sdk_name",
            "telemetry_sdk_language",
            "telemetry_sdk_version",
            "subject_kind",
            "subject_name",
            "subject_version",
        ];
        let span_only = [
            "duration_nano",
            "gen_ai_operation_name",
            "gen_ai_provider_name",
            "gen_ai_request_model",
            "gen_ai_conversation_id",
            "gen_ai_usage_input_tokens",
            "gen_ai_usage_output_tokens",
            "http_request_method",
            "http_route",
            "http_response_status_code",
            "url_full",
            "url_path",
            "url_query",
            "exception_type",
            "exception_message",
            "exception_stacktrace",
            "is_exception",
        ];
        let log_only = [
            "exception_type",
            "exception_message",
            "exception_stacktrace",
            "is_exception",
        ];
        let [spans, logs, metrics] = promotion_batches();
        for (signal, batch, validate, derived) in [
            (
                "spans",
                spans,
                traces::SpansTable::CANONICAL_VALIDATOR,
                [&resource[..], &span_only[..]].concat(),
            ),
            (
                "logs",
                logs,
                logs::records::RecordsTable::CANONICAL_VALIDATOR,
                [&resource[..], &log_only[..]].concat(),
            ),
            (
                "metrics",
                metrics,
                metrics::points::PointsTable::CANONICAL_VALIDATOR,
                resource.to_vec(),
            ),
        ] {
            let native = signal::without_correlation_columns(&batch).expect("user block");
            validate(&native)
                .unwrap_or_else(|error| panic!("{signal} projection is native: {error}"));
            for name in derived {
                let refusal = validate(&forged(&native, name))
                    .err()
                    .unwrap_or_else(|| panic!("{signal} refuses a forged {name}"));
                assert!(
                    matches!(&refusal, BifrostError::SchemaParse { detail } if detail.contains(name)),
                    "{signal} {name} refusal names the column: {refusal:?}"
                );
            }
        }

        let [spans, ..] = promotion_batches();
        let native = signal::without_correlation_columns(&spans).expect("user block");
        let index = native.schema().index_of("attributes").expect("attributes");
        let wrong = signal::attributes_variant(
            "attributes",
            &[attribute("gen_ai.operation.name", Value::IntValue(5))],
        )
        .expect("encodes");
        let mut columns = native.columns().to_vec();
        columns[index] =
            signal::variant_column(std::iter::repeat_n(Some(&wrong), native.num_rows()));
        let wrongly_typed = RecordBatch::try_new(native.schema(), columns).expect("assembles");
        let refusal = (traces::SpansTable::CANONICAL_VALIDATOR)(&wrongly_typed)
            .expect_err("a wrongly typed GenAI source refuses");
        assert!(
            matches!(&refusal, BifrostError::SchemaParse { detail } if detail.contains("gen_ai")),
            "{refusal:?}"
        );
    }

    /// A native log batch stores a string body once, in `body_text`: a string
    /// in the `body` Variant, or a `body_text` beside a non-null `body`, is
    /// refused, and a structured body alone is accepted.
    ///
    /// # Panics
    ///
    /// Panics when a duplicated body is accepted, a refusal is not the
    /// catalogued schema-parse error naming `body`, or a canonical batch is
    /// refused.
    #[test]
    fn native_logs_refuse_a_string_body_stored_twice() {
        let [_, logs, _] = promotion_batches();
        let native = signal::without_correlation_columns(&logs).expect("user block");
        let validate = logs::records::RecordsTable::CANONICAL_VALIDATOR;
        let with_body = |body: Value, text: Option<&str>| {
            let schema = native.schema();
            let rows = native.num_rows();
            let body = signal::any_value_variant("body", &AnyValue { value: Some(body) })
                .expect("encodes");
            let mut columns = native.columns().to_vec();
            columns[schema.index_of("body").expect("body")] =
                signal::variant_column(std::iter::repeat_n(Some(&body), rows));
            columns[schema.index_of("body_text").expect("body_text")] =
                Arc::new(StringArray::from(vec![text; rows]));
            RecordBatch::try_new(schema, columns).expect("assembles")
        };

        validate(&with_body(Value::IntValue(7), None)).expect("a structured body is canonical");
        for (case, batch) in [
            (
                "a string in body",
                with_body(Value::StringValue("twice".to_owned()), Some("twice")),
            ),
            (
                "body_text beside a body",
                with_body(Value::IntValue(7), Some("7")),
            ),
        ] {
            let refusal = validate(&batch)
                .err()
                .unwrap_or_else(|| panic!("{case} is refused"));
            assert!(
                matches!(&refusal, BifrostError::SchemaParse { detail } if detail.contains("body")),
                "{case}: {refusal:?}"
            );
        }
    }

    /// Assert two field lists have one exact Arrow layout.
    ///
    /// Built-ins declare Iceberg's own Arrow form, so every storage leg must
    /// return exactly the declared names, order, nullability, and types at
    /// every depth. Metadata is ignored because it changes no buffer.
    ///
    /// # Panics
    ///
    /// Panics when any name, position, nullability, or type differs.
    fn assert_same_layout(expected: &Fields, actual: &Fields, context: &str) {
        assert_eq!(
            crate::schema::SchemaFingerprint::from_arrow_schema_exact(&Schema::new(
                expected.clone()
            )),
            crate::schema::SchemaFingerprint::from_arrow_schema_exact(&Schema::new(actual.clone())),
            "{context} keeps its exact layout: {expected:#?} became {actual:#?}"
        );
    }

    /// Round-trip one canonical batch through Arrow IPC and read it back.
    ///
    /// # Panics
    ///
    /// Panics when the batch cannot be written or read back.
    fn ipc_round_trip(batch: &RecordBatch) -> RecordBatch {
        let mut buffer: Vec<u8> = Vec::new();
        let mut writer = arrow::ipc::writer::StreamWriter::try_new(&mut buffer, &batch.schema())
            .expect("canonical schema is IPC writable");
        writer
            .write(batch)
            .expect("canonical batch is IPC writable");
        writer.finish().expect("the IPC stream finishes");
        let mut reader =
            arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(buffer), None)
                .expect("the IPC stream is readable");
        reader
            .next()
            .expect("the IPC stream carries one batch")
            .expect("the IPC batch decodes")
    }

    /// Round-trip one canonical batch through Parquet and read it back.
    ///
    /// # Panics
    ///
    /// Panics when the batch cannot be written or read back.
    fn parquet_round_trip(batch: &RecordBatch) -> RecordBatch {
        let mut buffer: Vec<u8> = Vec::new();
        let mut writer = parquet::arrow::ArrowWriter::try_new(&mut buffer, batch.schema(), None)
            .expect("canonical schema is Parquet writable");
        writer
            .write(batch)
            .expect("canonical batch is Parquet writable");
        writer.close().expect("the Parquet footer writes");
        let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
            bytes::Bytes::from(buffer),
        )
        .expect("the Parquet object is readable")
        .build()
        .expect("the Parquet reader builds");
        arrow::compute::concat_batches(
            &Arc::new(Schema::new(batch.schema().fields().clone())),
            &reader
                .map(|batch| batch.expect("the Parquet batch decodes"))
                .collect::<Vec<_>>(),
        )
        .expect("the Parquet batches concatenate")
    }

    /// Each OTLP projector charges its running output within a factor of two
    /// of the batch it builds and refuses once the charge crosses its limit.
    ///
    /// # Panics
    ///
    /// Panics when a projector accepts output above half its actual size or
    /// refuses a limit of twice its actual size.
    #[test]
    fn otlp_projectors_refuse_running_output_above_limit() {
        let project = |label: &str, limit: usize| match label {
            "spans" => crate::tables::traces::project_resource_spans(&span_fixture(), None, limit)
                .map(|(batch, _)| batch),
            "logs" => crate::tables::logs::project_resource_logs(&log_fixture(), None, limit)
                .map(|(batch, _)| batch),
            _ => crate::tables::metrics::project_resource_metrics(&metric_fixture(), None, limit)
                .map(|(batch, _)| batch),
        };
        for label in ["spans", "logs", "points"] {
            let actual = wyrd_queue::retained_bytes(
                &project(label, usize::MAX).expect("unbounded projection"),
            )
            .expect("retained bytes");
            assert!(
                matches!(
                    project(label, actual / 2),
                    Err(TableError::OutputTooLarge { .. })
                ),
                "{label} refuses output above half its actual size"
            );
            project(label, actual * 2).expect("twice the actual output fits");
        }
    }

    /// The canonical schemas survive Arrow, IPC, Parquet, and Iceberg intact.
    ///
    /// # Panics
    ///
    /// Panics when a name, nested type, nullability, or value is lost by any
    /// leg of the round trip.
    #[test]
    fn canonical_signal_schemas_round_trip_arrow_parquet_and_iceberg() {
        let (spans, _) =
            crate::tables::traces::project_resource_spans(&span_fixture(), None, usize::MAX)
                .expect("the span fixture projects");
        let (logs, _) =
            crate::tables::logs::project_resource_logs(&log_fixture(), None, usize::MAX)
                .expect("the log fixture projects");
        let (points, _) =
            crate::tables::metrics::project_resource_metrics(&metric_fixture(), None, usize::MAX)
                .expect("the metric fixture projects");

        for (label, projected) in [("spans", spans), ("logs", logs), ("points", points)] {
            // The appended correlation columns are Scribe's stamping contract,
            // not declared ledger fields, so the canonical identity round trip
            // reads the ledger projection.
            let batch = crate::tables::signal::without_correlation_columns(&projected)
                .expect("the correlation columns split off cleanly");
            let declared = batch.schema().fields().clone();
            assert!(batch.num_rows() > 0, "{label} fixture produces rows");

            let ipc = ipc_round_trip(&batch);
            assert_same_layout(&declared, ipc.schema().fields(), label);
            assert_eq!(ipc, batch, "{label} keeps every value through IPC");

            let parquet = parquet_round_trip(&batch);
            assert_same_layout(&declared, parquet.schema().fields(), label);
            assert_eq!(
                parquet.columns(),
                batch.columns(),
                "{label} keeps every value through Parquet"
            );

            let iceberg = iceberg_schema_for(&Schema::new(declared.clone()))
                .expect("the canonical schema converts to Iceberg");
            let restored = iceberg::arrow::schema_to_arrow_schema(&iceberg)
                .expect("the Iceberg schema converts back to Arrow");
            assert_same_layout(&declared, restored.fields(), label);
        }
    }

    /// No canonical physical schema, stamped or not, carries sensitivity
    /// metadata at any depth, and each still fingerprints.
    ///
    /// Sensitivity is a permission class the table definition owns: each
    /// canonical table's sensitive payload columns are exactly its ledger's
    /// sensitive declarations.
    ///
    /// # Panics
    ///
    /// Panics when any field or nested child of a canonical schema carries a
    /// `wyrd:sensitive` entry, a schema does not fingerprint, or a table's
    /// sensitive columns differ from its ledger's.
    #[test]
    fn canonical_schemas_do_not_carry_sensitivity_metadata() {
        /// Asserts `field` of `table`, and every nested child, carries no
        /// `wyrd:sensitive` metadata.
        ///
        /// # Panics
        ///
        /// Panics when `field` or any descendant carries that entry.
        fn assert_untagged(field: &Field, table: &str) {
            assert!(
                !field.metadata().contains_key("wyrd:sensitive"),
                "{table}.{} carries sensitivity metadata",
                field.name()
            );
            for child in child_fields(field.data_type()).iter().flatten() {
                assert_untagged(child, table);
            }
        }

        for (namespace, name) in [
            ("traces", "spans"),
            ("logs", "records"),
            ("metrics", "points"),
        ] {
            let definition = builtin_table(namespace, name).expect("canonical definition");
            let physical = (definition.schema)();
            let registered = iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&physical)
                .expect("the physical schema has an Iceberg projection");
            let stamped = stamp_registered_field_ids(
                &RecordBatch::new_empty(Arc::clone(&physical)),
                &registered,
            )
            .expect("every physical field is registered")
            .schema();
            for schema in [&physical, &stamped] {
                for field in schema.fields() {
                    assert_untagged(field, name);
                }
                CanonicalPhysicalFingerprint::from_physical_fields(schema.fields())
                    .expect("an untagged canonical schema fingerprints");
            }

            let ledger = (definition.canonical_fields)().expect("canonical ledger");
            let mut sensitive = ledger
                .iter()
                .filter(|field| field.class.is_sensitive())
                .map(|field| field.name)
                .collect::<Vec<_>>();
            let mut declared = definition.sensitive_payload_columns.to_vec();
            sensitive.sort_unstable();
            declared.sort_unstable();
            assert_eq!(declared, sensitive, "{name} sensitive payload columns");
        }
    }

    /// The canonical fingerprint encoding is byte-stable and ignores field ids.
    ///
    /// The fixture carries `PARQUET:field_id` entries, as a schema stamped
    /// from a registered table does, to pin that the ids contribute nothing,
    /// and semantic metadata entries, to pin their sorted encoding.
    ///
    /// # Panics
    ///
    /// Panics when the pre-hash encoding or its digest differs from the pinned
    /// golden, which would silently change every canonical table's identity,
    /// or when stripping the ids changes the encoding.
    #[test]
    fn canonical_physical_fingerprint_bytes_are_stable() {
        let field_id =
            |id: &str| HashMap::from([(fields::PARQUET_FIELD_ID.to_owned(), id.to_owned())]);
        let child = Field::new("item", DataType::Utf8, true).with_metadata(field_id("3"));
        let naive = Field::new(
            "naive",
            DataType::Timestamp(ArrowTimeUnit::Microsecond, None),
            false,
        )
        .with_metadata(field_id("2"));
        let zoned = Field::new(
            "zoned",
            DataType::Timestamp(ArrowTimeUnit::Microsecond, Some("".into())),
            true,
        )
        .with_metadata(HashMap::from([
            ("b".to_owned(), "2".to_owned()),
            (fields::PARQUET_FIELD_ID.to_owned(), "4".to_owned()),
            ("a".to_owned(), "1".to_owned()),
        ]));
        let nested = Field::new(
            "nested",
            DataType::Struct(Fields::from(vec![
                Field::new("values", DataType::List(Arc::new(child)), false)
                    .with_metadata(field_id("5")),
            ])),
            true,
        )
        .with_metadata(field_id("1"));

        let schema = Fields::from(vec![nested, naive, zoned]);
        let bytes = canonical_physical_fingerprint_bytes(&schema).expect("the schema encodes");
        assert_eq!(
            canonical_physical_fingerprint_bytes(
                &schema.iter().map(|field| without_field_id(field)).collect()
            )
            .expect("the id-free schema encodes"),
            bytes,
            "field ids contribute nothing to the encoding"
        );
        let hex = bytes.iter().fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        });
        assert_eq!(
            hex,
            "0300000003000000066e65737465640c0100000000000000010000000676616c7565730b000000000000000001000000046974656d07010000000000000000000000056e616976650a0200000000000000000000000000057a6f6e65640a0201000000000100000002000000016100000001310000000162000000013200000000"
        );
        assert_eq!(
            CanonicalPhysicalFingerprint::from_physical_fields(&schema)
                .expect("the schema fingerprints")
                .to_hex(),
            "f7a36a07c324e57f61d58c8a274a24cdc1066684d925807c2aa425471c5cfbeb"
        );
    }

    /// Stamping adopts the registered table's ids without changing identity.
    ///
    /// The registry is Iceberg's own automatic assignment over each canonical
    /// physical schema, as table creation produces it.
    ///
    /// # Panics
    ///
    /// Panics when a stamped schema does not convert back to exactly the
    /// registered Iceberg struct, when stamping changes the canonical physical
    /// fingerprint, or when a field the table lacks is stamped.
    #[test]
    fn stamped_batches_carry_the_registered_field_ids() {
        for (namespace, name) in [
            ("traces", "spans"),
            ("logs", "records"),
            ("metrics", "points"),
        ] {
            let definition = builtin_table(namespace, name).expect("canonical definition");
            let physical = (definition.schema)();
            let registered = iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&physical)
                .expect("the physical schema has an Iceberg projection");
            let stamped = stamp_registered_field_ids(
                &RecordBatch::new_empty(Arc::clone(&physical)),
                &registered,
            )
            .expect("every physical field is registered");
            let adopted = iceberg::arrow::arrow_schema_to_schema(&stamped.schema())
                .expect("every stamped field carries an id");
            assert_eq!(
                adopted.as_struct(),
                registered.as_struct(),
                "{name} adopts the table ids"
            );
            assert_eq!(
                CanonicalPhysicalFingerprint::from_physical_fields(stamped.schema().fields())
                    .expect("the stamped schema fingerprints"),
                (definition.canonical_physical_fingerprint)().expect("canonical fingerprint"),
                "{name} keeps its canonical identity"
            );

            let mut extra: Vec<Field> = physical
                .fields()
                .iter()
                .map(|field| field.as_ref().clone())
                .collect();
            extra.push(Field::new("unregistered", DataType::Utf8, true));
            assert!(
                stamp_registered_field_ids(
                    &RecordBatch::new_empty(Arc::new(Schema::new(extra))),
                    &registered
                )
                .is_err(),
                "{name} refuses a field its table does not register"
            );
        }
    }

    /// Stamping a populated Map column re-types its entries in place.
    ///
    /// The key and value take their registered ids and the stamped column
    /// keeps every entry, null map, and null value it arrived with.
    ///
    /// # Panics
    ///
    /// Panics when stamping refuses the Map, a key or value lacks its
    /// registered id, or a value changes.
    #[test]
    fn stamped_map_columns_carry_registered_entry_ids() {
        use arrow::array::{
            Array, ArrayRef, AsArray, Int64Array, MapArray, StringArray, StructArray,
        };
        use arrow::buffer::{NullBuffer, OffsetBuffer};

        let entries = StructArray::new(
            Fields::from(vec![
                Field::new("key", DataType::Utf8, false),
                Field::new("value", DataType::Int64, true),
            ]),
            vec![
                Arc::new(StringArray::from(vec!["a", "b", "c"])) as ArrayRef,
                Arc::new(Int64Array::from(vec![Some(1), None, Some(3)])),
            ],
            None,
        );
        let map = MapArray::new(
            Arc::new(Field::new("key_value", entries.data_type().clone(), false)),
            OffsetBuffer::from_lengths([2, 0, 1]),
            entries,
            Some(NullBuffer::from(vec![true, false, true])),
            false,
        );
        let schema = Arc::new(Schema::new(vec![Field::new(
            "attrs",
            map.data_type().clone(),
            true,
        )]));
        let registered = iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&schema)
            .expect("the map has an Iceberg projection");
        let batch =
            RecordBatch::try_new(schema, vec![Arc::new(map) as ArrayRef]).expect("valid map batch");

        let stamped =
            stamp_registered_field_ids(&batch, &registered).expect("the map is registered");

        let adopted = iceberg::arrow::arrow_schema_to_schema(&stamped.schema())
            .expect("every stamped field carries an id");
        assert_eq!(adopted.as_struct(), registered.as_struct());
        let (before, after) = (batch.column(0).as_map(), stamped.column(0).as_map());
        assert_eq!(after.offsets(), before.offsets());
        assert_eq!(after.nulls(), before.nulls());
        assert_eq!(after.keys(), before.keys());
        assert_eq!(after.values(), before.values());
    }

    /// Every built-in declares exactly the Arrow form Iceberg stores for it.
    ///
    /// Iceberg is the one schema authority, so a built-in's physical schema
    /// must already be a fixed point of [`iceberg_form`]: no timezone,
    /// element-name, or width spelling may differ from what the registered
    /// table reads back. The comparison is the exact-layout fingerprint, which
    /// commits names, order, nullability, and exact types at every depth and
    /// ignores metadata.
    ///
    /// # Panics
    ///
    /// Panics when a built-in column has no Iceberg type or its declaration
    /// differs from its Iceberg form.
    #[test]
    fn every_builtin_declares_its_iceberg_form() {
        let exact = |field: &Field| {
            crate::schema::SchemaFingerprint::from_arrow_schema_exact(&Schema::new(vec![
                field.clone(),
            ]))
        };
        let mut differing = Vec::new();
        for definition in builtin_tables() {
            for declared in (definition.schema)().fields() {
                let stored =
                    iceberg_form(declared).expect("every built-in column has an Iceberg type");
                if exact(declared) != exact(&stored) {
                    differing.push(format!(
                        "{}.{}.{}: declared {} but Iceberg stores {}",
                        definition.namespace,
                        definition.name,
                        declared.name(),
                        declared.data_type(),
                        stored.data_type(),
                    ));
                }
            }
        }
        assert!(differing.is_empty(), "{}", differing.join("\n"));
    }

    /// Every spelling of one Iceberg type, a timestamp in any zone included,
    /// registers as Iceberg's single Arrow form, and a type with no Iceberg
    /// column is refused.
    ///
    /// The stored form carries no field id at any depth, keeps a Variant's
    /// extension type, and is its own form, so registering a stored or described
    /// schema again cannot change it. Each refused type is refused nested in a
    /// struct and as a map value as well as top level.
    ///
    /// # Panics
    ///
    /// Panics when a spelling stores as another type, an id survives, the form
    /// is not a fixed point, or an unstorable type is accepted.
    #[test]
    fn declared_columns_register_as_their_one_iceberg_form() {
        let map = |key_nullable: bool, value: DataType| {
            DataType::Map(
                Arc::new(Field::new(
                    "entries",
                    DataType::Struct(Fields::from(vec![
                        Field::new("k", DataType::Utf8, key_nullable),
                        Field::new("v", value, true),
                    ])),
                    false,
                )),
                false,
            )
        };
        let element = |data_type: DataType| Arc::new(Field::new("element", data_type, true));
        for (declared, stored) in [
            (DataType::Int8, DataType::Int32),
            (DataType::UInt16, DataType::Int32),
            (DataType::UInt32, DataType::Int64),
            (
                DataType::Timestamp(ArrowTimeUnit::Microsecond, Some("UTC".into())),
                DataType::Timestamp(ArrowTimeUnit::Microsecond, Some("+00:00".into())),
            ),
            (
                DataType::Timestamp(ArrowTimeUnit::Microsecond, Some("America/New_York".into())),
                DataType::Timestamp(ArrowTimeUnit::Microsecond, Some("+00:00".into())),
            ),
            (DataType::LargeUtf8, DataType::Utf8),
            (DataType::Binary, DataType::LargeBinary),
            (
                DataType::List(Arc::new(Field::new("item", DataType::Int16, true))),
                DataType::List(element(DataType::Int32)),
            ),
            (
                map(true, DataType::Int8),
                DataType::Map(
                    Arc::new(Field::new(
                        "key_value",
                        DataType::Struct(Fields::from(vec![
                            Field::new("key", DataType::Utf8, false),
                            Field::new("value", DataType::Int32, true),
                        ])),
                        false,
                    )),
                    false,
                ),
            ),
        ] {
            let form = iceberg_form(&Field::new("c", declared.clone(), true))
                .unwrap_or_else(|error| panic!("{declared} is storable: {error}"));
            assert_eq!(form, Field::new("c", stored, true), "{declared}");
            assert_eq!(iceberg_form(&form).expect("the form is storable"), form);
        }
        let variant = variant_field("payload", true);
        let form = iceberg_form(&variant).expect("a Variant is storable");
        assert!(is_variant(&form), "the Variant keeps its extension type");
        assert_eq!(iceberg_form(&form).expect("the form is storable"), form);

        for unstorable in [
            DataType::UInt64,
            DataType::Date64,
            DataType::Time32(ArrowTimeUnit::Second),
            DataType::Time64(ArrowTimeUnit::Nanosecond),
            DataType::Timestamp(ArrowTimeUnit::Second, None),
            DataType::Timestamp(ArrowTimeUnit::Millisecond, Some("UTC".into())),
        ] {
            for declared in [
                unstorable.clone(),
                DataType::Struct(Fields::from(vec![Field::new(
                    "inner",
                    unstorable.clone(),
                    true,
                )])),
                map(false, unstorable.clone()),
            ] {
                assert!(
                    iceberg_form(&Field::new("c", declared.clone(), true)).is_err(),
                    "{declared} must be refused"
                );
            }
        }
    }

    /// The registry dispatches one canonical value validator per signal table,
    /// and each signal definition refuses invalid Variant bytes with the
    /// catalogued error through the shared Variant pass.
    ///
    /// # Panics
    ///
    /// Panics when a canonical built-in carries no validator, when invalid
    /// Variant bytes or a foreign metric kind column are admitted, or when a
    /// pre-declared built-in claims a canonical validator it cannot own.
    #[test]
    fn builtin_registry_dispatches_canonical_value_validation() {
        let (spans, _) =
            crate::tables::traces::project_resource_spans(&span_fixture(), None, usize::MAX)
                .expect("the span fixture projects");
        let (logs, _) =
            crate::tables::logs::project_resource_logs(&log_fixture(), None, usize::MAX)
                .expect("the log fixture projects");
        let (points, _) =
            crate::tables::metrics::project_resource_metrics(&metric_fixture(), None, usize::MAX)
                .expect("the metric fixture projects");

        for (namespace, name, projected) in [
            ("traces", "spans", spans),
            ("logs", "records", logs),
            ("metrics", "points", points),
        ] {
            let definition = builtin_table(namespace, name).expect("canonical built-in");
            let validate = definition.canonical_validator;
            let batch = crate::tables::signal::without_correlation_columns(&projected)
                .expect("the correlation columns split off cleanly");
            validate(&batch).expect("the table's own projection validates");

            let corrupted = RecordBatch::try_new(
                batch.schema(),
                batch
                    .schema()
                    .fields()
                    .iter()
                    .zip(batch.columns())
                    .map(|(field, column)| {
                        if field.name() == "attributes" {
                            let invalid = || {
                                Arc::new(BinaryArray::from_iter_values(std::iter::repeat_n(
                                    [0xff_u8].as_slice(),
                                    batch.num_rows(),
                                ))) as Arc<dyn Array>
                            };
                            let DataType::Struct(children) =
                                wyrd_types::variant::variant_storage_type()
                            else {
                                panic!("Variant storage is a struct");
                            };
                            Arc::new(StructArray::new(children, vec![invalid(), invalid()], None))
                                as Arc<dyn Array>
                        } else {
                            Arc::clone(column)
                        }
                    })
                    .collect(),
            )
            .expect("the corrupted batch still assembles");
            let refusal = validate(&corrupted).expect_err("invalid Variant bytes are refused");
            assert_eq!(
                refusal.code(),
                "WYRD_VALA_400_VARIANT_INVALID_JSON",
                "{namespace}.{name} refuses invalid Variant bytes with the catalogued code"
            );
        }

        // A summary point may not populate a numeric kind's column, which the
        // ledger schema alone cannot express.
        let (points, _) =
            crate::tables::metrics::project_resource_metrics(&metric_fixture(), None, usize::MAX)
                .expect("the metric fixture projects");
        let points = crate::tables::signal::without_correlation_columns(&points)
            .expect("the correlation columns split off cleanly");
        let kind_violation = RecordBatch::try_new(
            points.schema(),
            points
                .schema()
                .fields()
                .iter()
                .zip(points.columns())
                .map(|(field, column)| {
                    if field.name() == "int_value" {
                        Arc::new(Int64Array::from(vec![Some(1_i64); points.num_rows()]))
                            as Arc<dyn Array>
                    } else {
                        Arc::clone(column)
                    }
                })
                .collect(),
        )
        .expect("the kind-violating batch still assembles");
        let validate = builtin_table("metrics", "points")
            .expect("points definition")
            .canonical_validator;
        assert!(
            validate(&kind_violation).is_err(),
            "a point may not populate a foreign kind's column"
        );

        let drift = builtin_table("drift", "observations").expect("drift observations definition");
        let empty = RecordBatch::new_empty(Arc::new(Schema::new((drift.arrow_fields)())));
        assert_eq!(
            (drift.canonical_validator)(&empty).expect("a declared batch validates"),
            empty,
            "a pre-declared built-in's validator returns its batch unchanged"
        );
    }

    /// Assert every widened or re-spelled physical type drifts the identity.
    ///
    /// `Utf8`/`LargeUtf8`, `Binary`/`LargeBinary`, and Iceberg's `+00:00` zone
    /// re-spelled as Arrow's `UTC` are the normalizations an Arrow-normalizing
    /// intermediary would silently apply, so each one is walked over the real
    /// physical schema.
    ///
    /// # Panics
    ///
    /// Panics when a widened field leaves the fingerprint unchanged, or when
    /// the schema exercises fewer than three drift dimensions.
    fn assert_widening_and_timezone_drift(
        physical: &Schema,
        baseline: CanonicalPhysicalFingerprint,
    ) {
        let widen = |data_type: &DataType| match data_type {
            DataType::Utf8 => Some(DataType::LargeUtf8),
            DataType::Binary => Some(DataType::LargeBinary),
            DataType::Timestamp(unit, Some(_)) => {
                Some(DataType::Timestamp(*unit, Some("UTC".into())))
            }
            _ => None,
        };
        let mut widened = 0_usize;
        for (index, field) in physical.fields().iter().enumerate() {
            let Some(data_type) = widen(field.data_type()) else {
                continue;
            };
            widened += 1;
            let mut fields: Vec<Arc<Field>> = physical.fields().iter().map(Arc::clone).collect();
            fields[index] = Arc::new(
                Field::new(field.name(), data_type, field.is_nullable())
                    .with_metadata(field.metadata().clone()),
            );
            // A widened type may be refused outright rather than fingerprinted;
            // either way it never resolves back to the baseline identity.
            assert!(
                !CanonicalPhysicalFingerprint::from_physical_fields(&Fields::from(fields))
                    .is_ok_and(|drifted| drifted == baseline),
                "a widened or re-spelled {} drifts the canonical physical identity",
                field.name()
            );
        }
        assert!(
            widened >= 3,
            "the physical schema must exercise string, binary, and timestamp drift"
        );
    }

    /// The canonical physical identity rejects every normalized drift dimension.
    ///
    /// # Panics
    ///
    /// Panics when a widened type, a changed timezone spelling, a gained nested
    /// metadata entry, an unknown `wyrd_*` field, or a duplicated reserved
    /// field leaves the canonical physical fingerprint unchanged, or when a
    /// registered field id changes it.
    #[test]
    fn resolved_identity_rejects_normalized_physical_drift() {
        let definition = builtin_table("traces", "spans").expect("spans definition");
        let identity = ResolvedSchemaIdentity::for_builtin(definition);
        let baseline = identity
            .canonical_physical_fingerprint
            .expect("a canonical built-in resolves a physical fingerprint");
        let physical = (definition.schema)();

        assert_widening_and_timezone_drift(&physical, baseline);

        let mutate_first = |predicate: fn(&Field) -> bool, mutate: &dyn Fn(&Field) -> Field| {
            let mut fields: Vec<Arc<Field>> = physical.fields().iter().map(Arc::clone).collect();
            let index = fields
                .iter()
                .position(|field| predicate(field))
                .expect("the physical schema carries the drift target");
            fields[index] = Arc::new(mutate(&fields[index]));
            Fields::from(fields)
        };

        let nested_metadata_gained = mutate_first(
            |field| matches!(field.data_type(), DataType::List(_)),
            &|field| match field.data_type() {
                DataType::List(element) => Field::new(
                    field.name(),
                    DataType::List(Arc::new(element.as_ref().clone().with_metadata(
                        std::collections::HashMap::from([(
                            "fixture:note".to_owned(),
                            "drift".to_owned(),
                        )]),
                    ))),
                    field.is_nullable(),
                )
                .with_metadata(field.metadata().clone()),
                other => Field::new(field.name(), other.clone(), field.is_nullable()),
            },
        );
        assert!(
            !CanonicalPhysicalFingerprint::from_physical_fields(&nested_metadata_gained)
                .is_ok_and(|drifted| drifted == baseline),
            "a nested child that gains semantic metadata drifts the canonical physical identity"
        );

        let field_id_stamped = mutate_first(|_| true, &|field| {
            let mut metadata = field.metadata().clone();
            metadata.insert(fields::PARQUET_FIELD_ID.to_owned(), "9999".to_owned());
            Field::new(field.name(), field.data_type().clone(), field.is_nullable())
                .with_metadata(metadata)
        });
        assert_eq!(
            CanonicalPhysicalFingerprint::from_physical_fields(&field_id_stamped)
                .expect("a stamped field still fingerprints"),
            baseline,
            "a registered field id is not part of the canonical physical identity"
        );

        let mut unknown: Vec<Arc<Field>> = physical.fields().iter().map(Arc::clone).collect();
        unknown.push(Arc::new(Field::new("wyrd_unknown", DataType::Utf8, true)));
        assert_ne!(
            CanonicalPhysicalFingerprint::from_physical_fields(&Fields::from(unknown))
                .expect("an extra field still fingerprints"),
            baseline,
            "an unknown wyrd_* field drifts the canonical physical identity"
        );

        let mut duplicated: Vec<Arc<Field>> = physical.fields().iter().map(Arc::clone).collect();
        let reserved = physical
            .fields()
            .iter()
            .find(|field| field.name() == WYRD_INGESTED_AT)
            .expect("the physical schema carries the reserved envelope")
            .clone();
        duplicated.push(reserved);
        assert_ne!(
            CanonicalPhysicalFingerprint::from_physical_fields(&Fields::from(duplicated))
                .expect("a duplicated field still fingerprints"),
            baseline,
            "a duplicated reserved field drifts the canonical physical identity"
        );
    }

    /// A nullable Struct is admitted only wholly present or wholly absent.
    ///
    /// The helper is driven through all four parent/child validity states,
    /// then the Calls validator is shown to refuse a partial
    /// value in its declared Struct column.
    ///
    /// # Panics
    ///
    /// Panics when a complete or absent value is refused, or a partial value
    /// reaches a table's durable path.
    #[test]
    fn partial_nullable_structs_are_refused() {
        let children = Fields::from(vec![utf8("deployment", true), utf8("model", true)]);
        let model = |parent: Vec<bool>, child: Vec<Option<&str>>| {
            let child = Arc::new(StringArray::from(child)) as ArrayRef;
            let column = StructArray::new(
                children.clone(),
                vec![Arc::clone(&child), child],
                Some(NullBuffer::from(parent)),
            );
            RecordBatch::try_from_iter([("m", Arc::new(column) as ArrayRef)]).expect("batch")
        };
        refuse_partial_structs(&model(vec![true, false], vec![Some("a"), None]), &["m"])
            .expect("complete-present and null-absent rows are admitted");
        for (parent, child) in [(true, None), (false, Some("a"))] {
            let refusal = refuse_partial_structs(&model(vec![parent], vec![child]), &["m"])
                .expect_err("a partial value is refused");
            assert_eq!(
                refusal.code(),
                "WYRD_VALA_400_SCHEMA_PARSE",
                "{parent} {child:?}"
            );
        }

        // One declared row: nullable columns null, required ones filled.
        let filled = |data_type: &DataType| {
            let data = new_null_array(data_type, 1).to_data();
            make_array(data.into_builder().nulls(None).build().expect("unmasked"))
        };
        let refuses_partial = |namespace: &str, name: &str, column: &str, partial: ArrayRef| {
            let definition = builtin_table(namespace, name).expect("built-in");
            let fields = (definition.arrow_fields)();
            let columns = fields
                .iter()
                .map(|field| match field.name() == column {
                    true => Arc::clone(&partial),
                    false if field.is_nullable() => new_null_array(field.data_type(), 1),
                    false => match field.data_type() {
                        DataType::Struct(nested) => Arc::new(StructArray::new(
                            nested.clone(),
                            nested.iter().map(|f| filled(f.data_type())).collect(),
                            None,
                        )) as ArrayRef,
                        data_type => filled(data_type),
                    },
                })
                .collect();
            let batch =
                RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("declared row");
            let refusal = (definition.canonical_validator)(&batch)
                .expect_err("a partial Struct is refused before durable work");
            assert_eq!(
                refusal.code(),
                "WYRD_VALA_400_SCHEMA_PARSE",
                "{namespace}.{name}"
            );
        };
        refuses_partial(
            "gateway",
            "calls",
            gateway::RESOLVED_MODEL,
            Arc::new(model(vec![true], vec![None]).column(0).as_struct().clone()),
        );
    }

    /// The metric points validator refuses a partly present bucket set.
    ///
    /// A projected point with no buckets gets its `offset` child set while the
    /// collection stays null; the validator must refuse it before durable work.
    ///
    /// # Panics
    ///
    /// Panics when the fixture stops projecting, its first point gains buckets,
    /// or the partial bucket set is admitted.
    #[test]
    fn partial_metric_buckets_are_refused() {
        let filled = |data_type: &DataType| {
            let data = new_null_array(data_type, 1).to_data();
            make_array(data.into_builder().nulls(None).build().expect("unmasked"))
        };
        let (points, _) =
            crate::tables::metrics::project_resource_metrics(&metric_fixture(), None, usize::MAX)
                .expect("the metric fixture projects");
        let points = crate::tables::signal::without_correlation_columns(&points)
            .expect("the correlation columns split off cleanly");
        let buckets = points
            .column_by_name("positive_buckets")
            .expect("bucket column")
            .as_struct();
        assert!(
            buckets.is_null(0),
            "the fixture's first point has no buckets"
        );
        let (bucket_fields, mut bucket_children, nulls) = buckets.clone().into_parts();
        bucket_children[0] = filled(bucket_fields[0].data_type());
        let bucket_children = bucket_children
            .into_iter()
            .map(|child| make_array(child.to_data().slice(0, 1)))
            .collect();
        let partial: ArrayRef = Arc::new(StructArray::new(
            bucket_fields,
            bucket_children,
            nulls.map(|nulls| nulls.slice(0, 1)),
        ));
        let points = points.slice(0, 1);
        let mut columns = points.columns().to_vec();
        let index = points
            .schema()
            .index_of("positive_buckets")
            .expect("bucket index");
        columns[index] = partial;
        let partial_points = RecordBatch::try_new(points.schema(), columns).expect("points");
        let refusal = crate::tables::metrics::validate_metric_points(&partial_points)
            .expect_err("a partial bucket set is refused");
        assert_eq!(refusal.code(), "WYRD_VALA_400_SCHEMA_PARSE");
    }

    /// Pins the revision-10 Variant contract and every built-in Variant/Struct layout.
    ///
    /// One test owns the persisted shapes a reader depends on: the `0x0d`
    /// fingerprint tag with no storage children, the fixed depth and size
    /// limits, each catalogued Variant error's code and detail fields, the
    /// exact `resource_entity_refs` layouts, and every built-in column
    /// revision 10 stores as Variant.
    ///
    /// # Panics
    ///
    /// Panics when any locked value, layout, code, or detail field drifts.
    #[test]
    fn variant_contract_and_builtin_schemas_are_stable() {
        assert_variant_identity_and_errors();
        assert_builtin_variant_columns();
    }

    /// Pins the Variant tag, limits, fingerprint bytes, and each catalogued
    /// Variant error's code and detail fields.
    ///
    /// # Panics
    ///
    /// Panics when any of those locked values drifts.
    fn assert_variant_identity_and_errors() {
        assert_eq!(VARIANT_TYPE_TAG, 0x0d);
        assert_eq!(VARIANT_MAX_DEPTH, 64);
        assert_eq!(VARIANT_MAX_ENCODED_BYTES, 8_388_608);

        // A Variant commits its name, tag, and zero children; neither the
        // storage children nor the extension keys enter the identity.
        let bytes = canonical_physical_fingerprint_bytes(&Fields::from(vec![variant_field(
            "payload", true,
        )]))
        .expect("a Variant schema encodes");
        let hex = bytes.iter().fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        });
        assert_eq!(hex, "0300000001000000077061796c6f61640d010000000000000000");

        for (violation, code, detail_keys) in [
            (
                VariantViolation::InvalidJson { path: "/a".into() },
                "WYRD_VALA_400_VARIANT_INVALID_JSON",
                &["field", "path", "row"][..],
            ),
            (
                VariantViolation::NumericOutOfRange {
                    path: "/n".into(),
                    numeric_kind: "integer",
                },
                "WYRD_VALA_400_VARIANT_NUMERIC_OUT_OF_RANGE",
                &["field", "numeric_kind", "path", "row"][..],
            ),
            (
                VariantViolation::TooDeep {
                    path: "/d".into(),
                    depth: 65,
                },
                "WYRD_VALA_400_VARIANT_TOO_DEEP",
                &["depth", "field", "limit", "path", "row"][..],
            ),
            (
                VariantViolation::TooLarge { bytes: 9_000_000 },
                "WYRD_VALA_413_VARIANT_TOO_LARGE",
                &["bytes", "field", "limit", "row"][..],
            ),
        ] {
            let error = violation.into_error("payload", 3);
            assert_eq!(error.code(), code);
            let wire = serde_json::to_value(&error).expect("the error serializes");
            let mut keys: Vec<&str> = wire["data"]
                .as_object()
                .expect("the error carries detail fields")
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(keys, detail_keys, "{code} detail fields");
        }
    }

    /// Pins every built-in column stored as Variant and the locked
    /// `resource_entity_refs` Struct list of each signal table.
    ///
    /// # Panics
    ///
    /// Panics when a column is not Variant or an entity-reference shape drifts.
    fn assert_builtin_variant_columns() {
        let entity_ref = DataType::List(Arc::new(Field::new(
            iceberg::spec::LIST_FIELD_NAME,
            DataType::Struct(Fields::from(vec![
                Field::new("type", DataType::Utf8, false),
                Field::new(
                    "id_keys",
                    DataType::List(Arc::new(Field::new(
                        iceberg::spec::LIST_FIELD_NAME,
                        DataType::Utf8,
                        false,
                    ))),
                    false,
                ),
                Field::new(
                    "description_keys",
                    DataType::List(Arc::new(Field::new(
                        iceberg::spec::LIST_FIELD_NAME,
                        DataType::Utf8,
                        false,
                    ))),
                    false,
                ),
                Field::new("schema_url", DataType::Utf8, false),
            ])),
            false,
        )));
        for (namespace, name, variants) in [
            (
                "traces",
                "spans",
                &["attributes", "resource_attributes", "scope_attributes"][..],
            ),
            (
                "logs",
                "records",
                &[
                    "body",
                    "attributes",
                    "resource_attributes",
                    "scope_attributes",
                ][..],
            ),
            (
                "metrics",
                "points",
                &[
                    "metadata",
                    "attributes",
                    "resource_attributes",
                    "scope_attributes",
                ][..],
            ),
            ("verification", "execution_outputs", &["output"][..]),
            ("verification", "execution_events", &["value"][..]),
            ("verification", "evidence", &["value"][..]),
            (
                "verification",
                "execution_inputs",
                &["inputs", "activation"][..],
            ),
            (
                "gateway",
                "calls",
                &["request_payload", "response_payload"][..],
            ),
            ("system", "audit_log", &["detail"][..]),
        ] {
            let schema = (builtin_table(namespace, name).expect("built-in").schema)();
            for column in variants {
                let field = schema
                    .field_with_name(column)
                    .unwrap_or_else(|_| panic!("bifrost.{namespace}.{name}.{column} exists"));
                assert!(
                    is_variant(field),
                    "bifrost.{namespace}.{name}.{column} is Variant"
                );
            }
            if matches!(namespace, "traces" | "logs" | "metrics") {
                let refs = schema
                    .field_with_name("resource_entity_refs")
                    .expect("signal tables carry entity references");
                assert!(!refs.is_nullable());
                assert_same_layout(
                    &Fields::from(vec![Field::new(
                        "resource_entity_refs",
                        entity_ref.clone(),
                        false,
                    )]),
                    &Fields::from(vec![refs.clone()]),
                    &format!("bifrost.{namespace}.{name}.resource_entity_refs"),
                );
                let DataType::List(element) = refs.data_type() else {
                    panic!("resource_entity_refs is a list");
                };
                let DataType::Struct(children) = element.data_type() else {
                    panic!("each entity reference is a Struct");
                };
                let order: Vec<&str> = children.iter().map(|child| child.name().as_str()).collect();
                assert_eq!(
                    order,
                    ["type", "id_keys", "description_keys", "schema_url"],
                    "entity reference field order"
                );
            }
        }
    }
}
