use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::error::derive::WyrdError;

/// Public Bifrost error variants exchanged across HTTP, MCP, and the Python SDK.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Error,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    WyrdError,
    strum::EnumCount,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "variant", content = "data", rename_all = "snake_case")]
pub enum BifrostError {
    /// This server has no ready local Oracle role.
    #[error("Oracle role unavailable")]
    #[wyrd_error(
        code = "WYRD_VALA_503_ORACLE_ROLE_UNAVAILABLE",
        status = 503,
        title = "Oracle role unavailable",
        remediation = "Retry through an Oracle-ready query endpoint."
    )]
    OracleRoleUnavailable,

    /// No running query is visible for the authenticated tenant and request.
    #[error("running query not found")]
    #[wyrd_error(
        code = "WYRD_VALA_404_RUNNING_QUERY_NOT_FOUND",
        status = 404,
        title = "Running query not found",
        remediation = "Verify the request identity or list currently running queries for the authenticated tenant."
    )]
    RunningQueryNotFound,

    /// No executed profile is retained for the authenticated tenant and
    /// request: the query was not profiled, its recording was lost, or it
    /// aged past the deployment's profile retention.
    #[error("query profile not found")]
    #[wyrd_error(
        code = "WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND",
        status = 404,
        title = "Query profile not found",
        remediation = "Run the query again with profiling requested; a profile is retained only for the deployment's retention window and is not recorded when recording fails."
    )]
    QueryProfileNotFound,

    /// The caller may not reopen this executed profile: it neither created
    /// the query nor holds query-history authority, or it no longer holds
    /// every source permission the query relied on.
    #[error("query profile forbidden")]
    #[wyrd_error(
        code = "WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN",
        status = 403,
        title = "Query profile forbidden",
        remediation = "Reopen a profile you created, or ask for audit:read history authority; either way you must still hold read access to every table, Card, and payload the query read."
    )]
    QueryProfileForbidden,

    /// Current Oracle owners reported contradictory lifecycle authority.
    #[error("running query ownership conflict")]
    #[wyrd_error(
        code = "WYRD_VALA_409_RUNNING_QUERY_CONFLICT",
        status = 409,
        title = "Running query ownership conflict",
        remediation = "Do not retry cancellation automatically; investigate the contradictory Oracle owners."
    )]
    RunningQueryConflict,

    /// At least one current-ready Oracle could not answer lifecycle control.
    #[error("running query control unavailable")]
    #[wyrd_error(
        code = "WYRD_VALA_503_RUNNING_QUERY_CONTROL_UNAVAILABLE",
        status = 503,
        title = "Running query control unavailable",
        remediation = "Restore every current-ready Oracle lifecycle endpoint before retrying the logical operation."
    )]
    RunningQueryControlUnavailable,

    /// This server has no WAL-ready local Scribe role.
    #[error("Scribe role unavailable")]
    #[wyrd_error(
        code = "WYRD_VALA_503_SCRIBE_ROLE_UNAVAILABLE",
        status = 503,
        title = "Scribe role unavailable",
        remediation = "Retry ingest through a WAL-ready Scribe endpoint."
    )]
    ScribeRoleUnavailable,

    /// Query admission capacity was unavailable.
    #[error("query admission rejected")]
    #[wyrd_error(
        code = "WYRD_VALA_429_QUERY_ADMISSION_REJECTED",
        status = 429,
        title = "Query admission rejected",
        remediation = "Retry after the supplied bounded delay or reduce demand."
    )]
    QueryAdmissionRejected,

    /// Every waiting place in this pod's Oracle query queue is taken.
    ///
    /// Retryable overload: the query was refused immediately and holds no
    /// place, so a retry after capacity returns can succeed.
    #[error("query queue full")]
    #[wyrd_error(
        code = "WYRD_VALA_429_QUERY_QUEUE_FULL",
        status = 429,
        title = "Query queue full",
        remediation = "Retry after capacity becomes available."
    )]
    QueryQueueFull,

    /// An admitted query could not obtain the execution memory it needed.
    ///
    /// Not retryable as-is: the query failed inside its own ceiling and the
    /// shared Bifrost cap, so an unchanged retry meets the same limit.
    #[error("query resources exhausted")]
    #[wyrd_error(
        code = "WYRD_VALA_503_QUERY_RESOURCES_EXHAUSTED",
        status = 503,
        title = "Query resources exhausted",
        remediation = "Narrow the query or add capacity; retrying unchanged will not succeed."
    )]
    QueryResourcesExhausted,

    /// One indivisible query memory request exceeds its governing ceiling.
    #[error("query memory request too large")]
    #[wyrd_error(
        code = "WYRD_VALA_422_QUERY_MEMORY_REQUEST_TOO_LARGE",
        status = 422,
        title = "Query memory request too large",
        remediation = "Reduce the requested range or query memory footprint; retrying unchanged will not succeed."
    )]
    QueryMemoryRequestTooLarge,

    /// A required published query source could not be pinned or read.
    #[error("query visibility unavailable")]
    #[wyrd_error(
        code = "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE",
        status = 503,
        title = "Query visibility unavailable",
        remediation = "Retry when the published query source is available."
    )]
    QueryVisibilityUnavailable,

    /// A row violated the authenticated tenant boundary.
    #[error("query tenant invariant violated")]
    #[wyrd_error(
        code = "WYRD_VALA_500_QUERY_TENANT_INVARIANT",
        status = 500,
        title = "Query tenant invariant violated",
        remediation = "Stop and investigate tenant isolation; never retry as caller input."
    )]
    QueryTenantInvariant,

    /// Cross-tier rows with one identity contained inconsistent values.
    #[error("query reconciliation invariant violated")]
    #[wyrd_error(
        code = "WYRD_VALA_500_QUERY_RECONCILIATION_INVARIANT",
        status = 500,
        title = "Query reconciliation invariant violated",
        remediation = "Stop and investigate cross-tier row corruption."
    )]
    QueryReconciliationInvariant,

    /// A peer credential, fence, or replay check failed.
    #[error("query peer security validation failed")]
    #[wyrd_error(
        code = "WYRD_VALA_403_QUERY_PEER_SECURITY",
        status = 403,
        title = "Query peer security validation failed",
        remediation = "Reject the peer attempt and investigate credential/fence/replay state."
    )]
    QueryPeerSecurity,

    /// A query stream violated the closed frame protocol.
    #[error("query stream protocol violation")]
    #[wyrd_error(
        code = "WYRD_VALA_502_QUERY_STREAM_PROTOCOL",
        status = 502,
        title = "Query stream protocol violation",
        remediation = "Discard partial output and retry through a healthy server."
    )]
    QueryStreamProtocol,

    /// A query stream ended without a terminal frame.
    #[error("query stream incomplete")]
    #[wyrd_error(
        code = "WYRD_VALA_502_QUERY_STREAM_INCOMPLETE",
        status = 502,
        title = "Query stream incomplete",
        remediation = "Discard partial output; retry because no terminal was observed."
    )]
    QueryStreamIncomplete,

    /// Query execution failed after the public stream began.
    #[error("query execution failed")]
    #[wyrd_error(
        code = "WYRD_VALA_500_QUERY_EXECUTION_FAILED",
        status = 500,
        title = "Query execution failed",
        remediation = "Inspect the scrubbed terminal error and server diagnostics before retrying."
    )]
    QueryExecutionFailed,

    /// The ingest authentication credentials were missing or rejected.
    #[error("ingest authentication failed: {message}")]
    #[wyrd_error(
        code = "WYRD_VALA_401_INGEST_AUTH",
        status = 401,
        title = "Ingest authentication failed",
        remediation = "Provide a valid Wyrd access token with permission to write the target ingest surface."
    )]
    IngestAuthentication {
        /// Human-readable authentication failure detail.
        message: String,
    },

    /// The ingest request violated the native protocol contract.
    #[error("ingest request validation failed: {message}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_INGEST_PROTO",
        status = 400,
        title = "Invalid ingest request",
        remediation = "Fix the ingest request fields and retry with a valid Wyrd ingest payload."
    )]
    IngestProtocol {
        /// Human-readable protocol validation detail.
        message: String,
    },

    /// A Bifrost schema, or a row value measured against it, failed to map.
    #[error("schema parse failed: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_SCHEMA_PARSE",
        status = 400,
        title = "Bifrost schema parse failed",
        remediation = "Correct the column type or the row value so it satisfies the table's declared DataTypeSpec; declare a Variant field for open data."
    )]
    SchemaParse {
        /// Human-readable schema or value validation detail.
        detail: String,
    },

    /// A Variant input value, or `parse_json` query text, is not valid JSON or
    /// not a valid Variant encoding.
    #[error("invalid Variant JSON in field {field} row {row} at {path}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_VARIANT_INVALID_JSON",
        status = 400,
        title = "Invalid Variant JSON",
        remediation = "Supply valid JSON text or a valid arrow.parquet.variant value for the Variant field; use try_parse_json in SQL to map invalid text to null."
    )]
    VariantInvalidJson {
        /// Logical field (or SQL function) whose value failed to convert.
        field: String,
        /// Zero-based input row of the failing value.
        row: u64,
        /// RFC 6901 JSON Pointer to the failing value inside the row value.
        path: String,
    },

    /// A JSON number fits no Variant numeric type.
    #[error("Variant {numeric_kind} value out of range in field {field} row {row} at {path}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_VARIANT_NUMERIC_OUT_OF_RANGE",
        status = 400,
        title = "Variant numeric value out of range",
        remediation = "Send integers within the signed 64-bit or Variant decimal range, or send the number as a string."
    )]
    VariantNumericOutOfRange {
        /// Logical field whose value failed to convert.
        field: String,
        /// Zero-based input row of the failing value.
        row: u64,
        /// RFC 6901 JSON Pointer to the failing number inside the row value.
        path: String,
        /// Numeric family that could not hold the value, such as `integer`.
        numeric_kind: String,
    },

    /// A Variant value nests deeper than the fixed Variant depth limit.
    #[error(
        "Variant value in field {field} row {row} nests {depth} levels, limit {limit} at {path}"
    )]
    #[wyrd_error(
        code = "WYRD_VALA_400_VARIANT_TOO_DEEP",
        status = 400,
        title = "Variant value too deep",
        remediation = "Flatten the value so it nests at most 64 levels, counting the root container as one."
    )]
    VariantTooDeep {
        /// Logical field whose value is too deep.
        field: String,
        /// Zero-based input row of the failing value.
        row: u64,
        /// RFC 6901 JSON Pointer to the first container past the limit.
        path: String,
        /// Depth reached at `path`, counting the root container as one.
        depth: u32,
        /// Fixed maximum Variant depth.
        limit: u32,
    },

    /// A Variant value encodes to more bytes than the fixed Variant size limit.
    #[error("Variant value in field {field} row {row} encodes {bytes} bytes, limit {limit}")]
    #[wyrd_error(
        code = "WYRD_VALA_413_VARIANT_TOO_LARGE",
        status = 413,
        title = "Variant value too large",
        remediation = "Keep each Variant value at most 8388608 encoded bytes (metadata plus value); split large payloads across rows."
    )]
    VariantTooLarge {
        /// Logical field whose value is too large.
        field: String,
        /// Zero-based input row of the failing value.
        row: u64,
        /// Canonical encoded Variant bytes, metadata plus value.
        bytes: u64,
        /// Fixed maximum encoded Variant bytes.
        limit: u64,
    },

    /// A write row names a key the table does not declare.
    #[error("undeclared field {field} in row {row}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_BIFROST_UNDECLARED_FIELD",
        status = 400,
        title = "Undeclared Bifrost field",
        remediation = "Remove the key or declare it on the table; store open data in a Variant field."
    )]
    UndeclaredField {
        /// Key the table does not declare.
        field: String,
        /// Zero-based input row that carried the key.
        row: u64,
    },

    /// A table field uses a type Bifrost cannot store, or a write supplies a
    /// type that does not match the declared field.
    #[error("unsupported type {data_type} for field {field}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_BIFROST_UNSUPPORTED_TYPE",
        status = 400,
        title = "Unsupported Bifrost type",
        remediation = "Use a supported Bifrost column type; store open data in a Variant field."
    )]
    UnsupportedType {
        /// Field whose type is unsupported.
        field: String,
        /// Rendered Arrow or declared type that was refused.
        data_type: String,
    },

    /// A user-supplied schema field uses a reserved system column name.
    #[error("reserved system column: {column}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_BIFROST_RESERVED_COLUMN",
        status = 400,
        title = "Reserved system column name",
        remediation = "Rename the column — workload_card_uid, subject_card_uid, run_id, sub_principal_id, act_principal_id, and every wyrd_ name are reserved."
    )]
    ReservedColumn {
        /// The reserved column name that was supplied.
        column: String,
    },

    /// A caller attempted to write a server-managed built-in table.
    #[error("write to reserved built-in table denied: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE",
        status = 403,
        title = "Reserved built-in write denied",
        remediation = "Write through the supported observation or audit API instead of directly targeting a reserved built-in table."
    )]
    ReservedBuiltinWriteDenied {
        /// Fully-qualified table name that was refused.
        table: String,
    },

    /// A physical table schema is missing the required tenant isolation column.
    #[error("table missing data_tenant_id managed column: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_BIFROST_TENANT_ISOLATION_COLUMN_MISSING",
        status = 400,
        title = "Tenant isolation column missing",
        remediation = "Add the server-managed data_tenant_id Utf8 column to the physical table schema."
    )]
    TenantIsolationColumnMissing {
        /// Fully-qualified table name that is missing the tenant column.
        table: String,
    },

    /// No tenant binding was present when attempting an OLAP write or query.
    #[error("no tenant binding for OLAP operation")]
    #[wyrd_error(
        code = "WYRD_VALA_403_BIFROST_TENANT_BINDING_MISSING",
        status = 403,
        title = "No tenant binding for OLAP operation",
        remediation = "Acquire a TenantConn for a valid tenant before writing or querying Bifrost tables."
    )]
    TenantBindingMissing,

    /// The Card the caller attributed a write or call to is not within the
    /// authenticated principal's card scope, so it is refused.
    ///
    /// Gateway calls and observation writes share this denial; the caller
    /// already holds the `card_ref` or `card_uid` it sent.
    #[error("Card outside principal card scope")]
    #[wyrd_error(
        code = "WYRD_VALA_403_BIFROST_CARD_SCOPE",
        status = 403,
        title = "Card outside principal card scope",
        remediation = "Attribute the write or call to a Card the authenticated principal is authorized to tag, or add the target Card to the Service card's components."
    )]
    CardScopeDenied,

    /// A card reference could not be resolved to a tenant-local card UID.
    #[error("card_ref cannot be resolved: {card_ref}")]
    #[wyrd_error(
        code = "WYRD_VALA_403_CARD_UNRESOLVED",
        status = 403,
        title = "Card reference unresolved",
        remediation = "Use a card_ref that resolves to a declared card in the current tenant."
    )]
    CardUnresolved {
        /// Canonical card reference that could not be resolved.
        card_ref: String,
    },

    /// The authenticated subject/actor pair could not be stamped onto the ingest row.
    #[error("sub_principal_id and act_principal_id cannot be stamped for authenticated write")]
    #[wyrd_error(
        code = "WYRD_VALA_401_PRINCIPAL_UNRESOLVED",
        status = 401,
        title = "Ingest principal unresolved",
        remediation = "Authenticate with a token containing a valid principal identity and retry."
    )]
    PrincipalUnresolved,

    /// The requested Bifrost table does not exist in the catalog.
    #[error("bifrost table not found: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND",
        status = 404,
        title = "Bifrost table not found",
        remediation = "Create the table via the catalog API before writing or querying."
    )]
    TableNotFound {
        /// Fully-qualified table name that was not found.
        table: String,
    },

    /// The table declares no expiration, so it accepts no policy.
    #[error("table does not support expiration: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED",
        status = 400,
        title = "Table does not support expiration",
        remediation = "List expirable tables with GET /v1/tenants/{tenantKey}/bifrost/expiration; this table is retained and accepts no policy."
    )]
    ExpirationNotSupported {
        /// Fully-qualified table name.
        table: String,
    },

    /// The table's horizon is owned by deployment configuration.
    #[error("table expiration is deployment-owned: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_403_EXPIRATION_DEPLOYMENT_OWNED",
        status = 403,
        title = "Table expiration is deployment-owned",
        remediation = "This table's horizon is set by deployment configuration; ask the deployment operator to change it."
    )]
    ExpirationDeploymentOwned {
        /// Fully-qualified table name.
        table: String,
    },

    /// The horizon amount is outside its unit's accepted range.
    #[error("expiration horizon out of range for table: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_EXPIRATION_HORIZON_INVALID",
        status = 400,
        title = "Expiration horizon out of range",
        remediation = "Send an amount from 1 to 36500 days or 1 to 1200 months."
    )]
    ExpirationHorizonInvalid {
        /// Fully-qualified table name.
        table: String,
    },

    /// The horizon is shorter than the table's declared minimum.
    #[error("expiration horizon below the table minimum: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_EXPIRATION_BELOW_MINIMUM",
        status = 400,
        title = "Expiration horizon below minimum",
        remediation = "Send a horizon at least as long as the minimum reported for this table."
    )]
    ExpirationBelowMinimum {
        /// Fully-qualified table name.
        table: String,
        /// Shortest horizon the table accepts.
        minimum: crate::vala::expiration::ExpirationHorizon,
    },

    /// The Arrow schema fingerprint does not match the registered table schema.
    #[error("schema fingerprint mismatch for table: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH",
        status = 409,
        title = "Schema fingerprint mismatch",
        remediation = "The Arrow schema does not match the registered table schema. Evolve the schema explicitly."
    )]
    FingerprintMismatch {
        /// Fully-qualified table name whose schema does not match.
        table: String,
    },

    /// A concurrent writer committed to the same table at the same time.
    #[error("concurrent commit conflict for table: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_409_BIFROST_COMMIT_CONFLICT",
        status = 409,
        title = "Concurrent OLAP commit conflict",
        remediation = "Retry the write — another writer committed to the same table concurrently."
    )]
    CommitConflict {
        /// Fully-qualified table name where the conflict occurred.
        table: String,
    },

    /// A new batch names a table version other than the table's current one.
    ///
    /// The batch was refused before any durable work. An accepted retry is
    /// never refused this way: it keeps the version it was accepted under.
    #[error("table version conflict for table: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_409_BIFROST_TABLE_VERSION_CONFLICT",
        status = 409,
        title = "Stale table version",
        remediation = "The table's definition changed. Describe the table again and build a new batch from the returned table_version."
    )]
    TableVersionConflict {
        /// Fully-qualified table name the batch was written to.
        table: String,
        /// The table's current version, which a new batch must name.
        table_version: crate::vala::ids::TableVersion,
    },

    /// A table edit names a version the domain cannot advance past.
    ///
    /// The table is at the maximum version, so no further edit can commit;
    /// nothing changed and versions never wrap.
    #[error("table version exhausted for table: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_409_BIFROST_TABLE_VERSION_EXHAUSTED",
        status = 409,
        title = "Table version exhausted",
        remediation = "The table is at version 9223372036854775807 and accepts no further edits. Register a new table for the changed definition."
    )]
    TableVersionExhausted {
        /// Fully-qualified table name that cannot be edited.
        table: String,
    },

    /// A table edit is outside the safe-edit contract or changes nothing.
    ///
    /// Reported before any durable change; the table keeps its version.
    #[error("invalid table edit for table {table}: {violation:?}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_BIFROST_INVALID_TABLE_EDIT",
        status = 400,
        title = "Invalid Bifrost table edit",
        remediation = "Describe the table and send at least one effective change: nullable top-level custom columns to add, existing top-level custom columns to rename to unused names, or partition, sort, and Bloom lists."
    )]
    InvalidTableEdit {
        /// Canonical `<namespace>.<name>` of the table being edited.
        table: String,
        /// Why the edit was refused.
        violation: TableEditViolation,
        /// Offending column when the refusal names one.
        column: Option<String>,
    },

    /// The batch id is already durable with different rows under the same
    /// table version.
    ///
    /// The first batch keeps the id; no row of this batch was accepted or
    /// will ever become visible.
    #[error("batch identity conflict for table: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_409_BIFROST_BATCH_CONFLICT",
        status = 409,
        title = "Batch id already committed with different rows",
        remediation = "Another batch already committed this batch_id with different rows. Read the table to learn what was accepted; send new rows under a new batch_id."
    )]
    BatchConflict {
        /// Fully-qualified table name the refused batch targeted.
        table: String,
    },

    /// A batch with this ID was previously attempted but failed permanently.
    #[error("duplicate failed batch: {batch_id}")]
    #[wyrd_error(
        code = "WYRD_VALA_409_BIFROST_DUPLICATE_FAILED_BATCH",
        status = 409,
        title = "Duplicate batch previously failed",
        remediation = "This batch_id was committed but the write failed. Use a new batch_id to retry."
    )]
    DuplicateFailedBatch {
        /// The idempotency batch ID that previously failed.
        batch_id: String,
    },

    /// The tail-fetch request targets a `(node_id, writer_epoch)` that does not
    /// match this Scribe's current writer stream (pod was replaced or restarted).
    #[error("live-tail stream mismatch: requested={requested}, actual={actual}")]
    #[wyrd_error(
        code = "WYRD_VALA_409_STREAM_MISMATCH",
        status = 409,
        title = "Live-tail stream identity mismatch",
        remediation = "Refresh the Scribe stream identity from the cluster catalog and retry the tail-fetch against the current writer stream."
    )]
    StreamMismatch {
        /// The stream identity the caller requested (e.g. "node:epoch").
        requested: String,
        /// The stream identity this Scribe actually owns.
        actual: String,
    },

    /// Registered catalog metadata is inconsistent with the actual catalog state.
    #[error("catalog metadata inconsistency: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_500_BIFROST_METADATA_MISMATCH",
        status = 500,
        title = "Bifrost table metadata mismatch",
        remediation = "Investigate table metadata integrity; possible mid-flight schema-evolution race."
    )]
    MetadataMismatch {
        /// Human-readable description of the inconsistency.
        detail: String,
    },

    /// The OLAP catalog database is unreachable.
    #[error("OLAP catalog unreachable: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_503_BIFROST_CATALOG_UNREACHABLE",
        status = 503,
        title = "OLAP catalog unreachable",
        remediation = "Check the catalog database connection and retry."
    )]
    CatalogUnreachable {
        /// Underlying connectivity error detail.
        detail: String,
    },

    /// The OLAP object storage backend is unreachable.
    #[error("OLAP object storage unreachable: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_503_BIFROST_STORAGE_UNREACHABLE",
        status = 503,
        title = "OLAP object storage unreachable",
        remediation = "Check the object storage configuration and credentials, then retry."
    )]
    StorageUnreachable {
        /// Underlying connectivity error detail.
        detail: String,
    },

    /// The Bifrost writer actor for this table is not running.
    #[error("writer unavailable for table: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE",
        status = 503,
        title = "Bifrost writer unavailable",
        remediation = "The writer actor for this table is not running. Restart the write operation."
    )]
    WriterUnavailable {
        /// Fully-qualified table name whose writer is unavailable.
        table: String,
    },

    /// The submitted query SQL was not valid or not a supported `SELECT`.
    #[error("invalid or unsupported query SQL: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_QUERY_INVALID_SQL",
        status = 400,
        title = "Invalid or unsupported query SQL",
        remediation = "Submit a single SELECT statement, or one EXPLAIN [ANALYZE] of it; DDL/DML and unsupported constructs are rejected."
    )]
    QueryInvalidSql {
        /// Human-readable parse/validation detail.
        detail: String,
    },

    /// The query exceeded the configured execution time budget.
    #[error("query execution timed out")]
    #[wyrd_error(
        code = "WYRD_VALA_504_QUERY_TIMEOUT",
        status = 504,
        title = "Query execution timed out",
        remediation = "Narrow the query by adding filters or reducing scanned partitions."
    )]
    QueryTimeout,

    /// The query result exceeded the configured size limit.
    #[error("query result too large")]
    #[wyrd_error(
        code = "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE",
        status = 413,
        title = "Query result too large",
        remediation = "Add a LIMIT or narrower filters for large result sets."
    )]
    QueryResultTooLarge,

    /// A client attempted a Bifrost write with no table bound as its target.
    ///
    /// Client-raised rather than server-raised: the SDK refuses the row before
    /// it can be routed anywhere. The metadata still lives in this catalog
    /// because it crosses the Rust, Python, and TypeScript boundaries, and a
    /// second hand-written copy per SDK is how the four fields drift apart.
    #[error("no active Bifrost table")]
    #[wyrd_error(
        code = "WYRD_VALA_412_NO_ACTIVE_TABLE",
        status = 412,
        title = "No active Bifrost table",
        remediation = "Bind a registered table with register or use_table_by_name before inserting rows."
    )]
    NoActiveTable,

    /// The decompressed canonical ingest payload exceeded the Scribe limit.
    ///
    /// Both bounds are public data: `bytes` is what the server measured and
    /// `limit` is the ceiling it actually enforced for this request. The limit
    /// is configured rather than universal, so callers must read it from the
    /// problem document instead of assuming a fixed transport ceiling.
    #[error("ingest payload too large: {bytes} bytes exceeds the {limit} byte limit")]
    #[wyrd_error(
        code = "WYRD_VALA_413_PAYLOAD_TOO_LARGE",
        status = 413,
        title = "Ingest payload too large",
        remediation = "Reduce the request below the enforced limit reported in this problem and retry."
    )]
    PayloadTooLarge {
        /// Server-measured canonical transport bytes.
        bytes: usize,
        /// Canonical transport byte ceiling enforced for this request.
        limit: usize,
    },

    /// An unexpected internal Bifrost failure occurred.
    #[error("internal bifrost failure: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_500_BIFROST_INTERNAL",
        status = 500,
        title = "Internal Bifrost failure",
        remediation = "Check server logs for details and contact support if the issue persists."
    )]
    Internal {
        /// Human-readable detail about the internal failure.
        detail: String,
    },

    /// A pre-declared domain table's schema fingerprint does not match the
    /// registered fingerprint — schema evolution happened without a coordinated
    /// migration. Operator action required.
    #[error("domain table schema fingerprint drift: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_500_SCHEMA_DRIFT",
        status = 500,
        title = "Domain table schema fingerprint drift",
        remediation = "A domain table schema changed without a coordinated migration. Restore the previous schema or run the migration runbook."
    )]
    SchemaDrift {
        /// Human-readable detail naming the table and the drift.
        detail: String,
    },

    /// A pre-declared domain table's physical Iceberg schema does not match the
    /// declared schema despite the fingerprint saying clean.
    #[error("domain table physical schema drift: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_500_PHYSICAL_DRIFT",
        status = 500,
        title = "Domain table physical schema drift",
        remediation = "The Iceberg table physical schema drifted from the declared schema. Run the repair runbook."
    )]
    PhysicalDrift {
        /// Human-readable detail naming the table and the drift.
        detail: String,
    },

    /// A pre-declared domain table's control row is present but the Iceberg
    /// table is missing — the table was dropped or is otherwise unreachable.
    #[error("domain table Iceberg table missing: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_500_ICEBERG_MISSING",
        status = 500,
        title = "Domain table Iceberg table missing",
        remediation = "The Iceberg table for a pre-declared domain table is missing. Run the restore runbook."
    )]
    IcebergMissing {
        /// Human-readable detail naming the affected table.
        detail: String,
    },

    /// The write-path redaction pass failed on a sensitive-payload table.
    /// The commit was refused; no raw secrets were written.
    #[error("write-path redaction failed: {0}")]
    #[wyrd_error(
        code = "WYRD_VALA_500_REDACTION_FAILED",
        status = 500,
        title = "Write-path redaction failed",
        remediation = "The redaction classifier failed on this batch. Retry; if it persists, check the classifier installation."
    )]
    RedactionFailed(String),

    /// The requested trace id was not found within the queried window.
    #[error("trace not found: {trace_id}")]
    #[wyrd_error(
        code = "WYRD_VALA_404_TRACE_NOT_FOUND",
        status = 404,
        title = "Trace not found",
        remediation = "Confirm the trace_id and that it falls within the queried time window."
    )]
    TraceNotFound {
        /// Trace id that was not found.
        trace_id: String,
    },

    /// A query was submitted without a time window.
    #[error("query time window required")]
    #[wyrd_error(
        code = "WYRD_VALA_400_WINDOW_REQUIRED",
        status = 400,
        title = "Query time window required",
        remediation = "Supply `since` and/or `until` on the query request."
    )]
    WindowRequired,

    /// A query filter value was invalid.
    #[error("query filter invalid: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_FILTER_INVALID",
        status = 400,
        title = "Query filter invalid",
        remediation = "Correct the filter value; see the error detail for the offending field."
    )]
    FilterInvalid {
        /// Description of the offending filter.
        detail: String,
    },

    /// The supplied page token failed verification.
    #[error("page token invalid")]
    #[wyrd_error(
        code = "WYRD_VALA_400_PAGE_TOKEN_INVALID",
        status = 400,
        title = "Page token invalid",
        remediation = "Restart the query from page 1 without a page_token."
    )]
    PageTokenInvalid,

    /// The Iceberg snapshot pinned by the page token has expired.
    #[error("page snapshot expired")]
    #[wyrd_error(
        code = "WYRD_VALA_410_PAGE_SNAPSHOT_EXPIRED",
        status = 410,
        title = "Page snapshot expired",
        remediation = "restart the query from page 1"
    )]
    PageSnapshotExpired,

    /// The principal lacks query permission for the table.
    #[error("query forbidden")]
    #[wyrd_error(
        code = "WYRD_VALA_403_QUERY_FORBIDDEN",
        status = 403,
        title = "Query forbidden",
        remediation = "The principal lacks bifrost_query:read for this table."
    )]
    QueryForbidden,

    /// A Service-scoped query reads a table that carries neither Service
    /// population column, so its rows cannot be restricted to the Service.
    #[error("query population unsupported")]
    #[wyrd_error(
        code = "WYRD_VALA_400_QUERY_POPULATION_UNSUPPORTED",
        status = 400,
        title = "Query cannot be scoped to the Service",
        remediation = "In a Service-scoped query read only tables with a workload_card_uid or subject_card_uid column, or run the query without Service scope."
    )]
    QueryPopulationUnsupported,

    /// The ingest writer's local buffer is full; the caller must retry.
    ///
    /// This is **local buffer backpressure only** — the per-physical-table
    /// coordinator's bounded channel is saturated. It does NOT indicate a
    /// partial success: no row from this request was written. Callers should
    /// back off and retry the full request.
    ///
    /// The OTLP ingest path maps overload to HTTP `429` and gRPC
    /// `RESOURCE_EXHAUSTED`, never to `partial_success`; no rows from the
    /// request are written.
    #[error("ingest writer busy: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_429_INGEST_BUSY",
        status = 429,
        title = "Ingest writer busy",
        remediation = "The per-table ingest buffer is full. Back off and retry the full request — no rows were written."
    )]
    IngestBusy {
        /// Fully-qualified table name whose writer buffer is saturated.
        table: String,
    },

    /// The WAL disk is full and cannot accept additional writes.
    ///
    /// This is a capacity error at the Scribe WAL layer. The operator must expand
    /// WAL storage capacity or trigger a seal to free space. No rows from this
    /// request were written.
    #[error("WAL disk full")]
    #[wyrd_error(
        code = "WYRD_VALA_507_WAL_DISK_FULL",
        status = 507,
        title = "WAL disk full",
        remediation = "The Scribe WAL disk is at capacity. Expand storage or wait for seal to free space, then retry."
    )]
    WalDiskFull,

    /// The OTLP request body was malformed and could not be decoded.
    ///
    /// Covers both protobuf decode failures and JSON parse errors on the
    /// OTLP/HTTP path. The request must be fixed before retrying — no rows
    /// were written and no retry will succeed with the same payload.
    #[error("OTLP request body malformed for table {table}: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_OTLP_REQUEST_MALFORMED",
        status = 400,
        title = "OTLP request body malformed",
        remediation = "The OTLP request body could not be decoded. Verify the Content-Type matches the encoding (application/x-protobuf or application/json) and that the payload is a valid OTLP ExportRequest."
    )]
    OtlpRequestMalformed {
        /// Fully-qualified table name the request was targeting.
        table: String,
        /// Human-readable decode error detail.
        detail: String,
    },

    /// A register request declared a physical layout Bifrost cannot canonicalize.
    ///
    /// The fault is reported before any SQL transaction, Iceberg call, or audit
    /// append, so no durable state changed. The triple
    /// (`field`, `violation`, `column`) names the exact declaration at fault.
    #[error("invalid physical layout for table {table}: {field:?}/{violation:?}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_BIFROST_INVALID_PHYSICAL_LAYOUT",
        status = 400,
        title = "Invalid Bifrost physical layout",
        remediation = "Declare a non-null UTC timestamp time column partitioned by hour or day plus at most two identity, bucket (2 to 1024), or truncate dimensions over string or integer columns, at most five unique scalar sort keys, and at most sixteen string, integer, or binary Bloom columns."
    )]
    InvalidPhysicalLayout {
        /// Canonical `<namespace>.<name>` of the table being registered.
        table: String,
        /// Declaration slot that failed validation.
        field: PhysicalLayoutField,
        /// Why the declaration in `field` is not acceptable.
        violation: PhysicalLayoutViolation,
        /// Offending bounded schema/layout identifier when the fault names one.
        column: Option<String>,
    },

    /// A register retry supplied a valid layout that differs from the layout the
    /// table is already registered with.
    ///
    /// Fingerprint equality is checked first, so this variant means the schema
    /// matched and only the canonical physical layout diverged. Nothing was
    /// mutated.
    #[error("physical layout mismatch for table: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_409_BIFROST_LAYOUT_MISMATCH",
        status = 409,
        title = "Bifrost physical layout mismatch",
        remediation = "Retry with the table's registered physical layout or register a different table."
    )]
    PhysicalLayoutMismatch {
        /// Canonical `<namespace>.<name>` of the conflicting table.
        table: String,
    },

    /// A register call supplied a compaction file target Forge could not honor.
    ///
    /// The target must be representable on the server, safe under Forge's
    /// oversized-file arithmetic, above the default small-file threshold, and
    /// at least the table's row-group target. Reported before any durable
    /// state changes.
    #[error("invalid compaction target file size {bytes} for table {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_BIFROST_INVALID_COMPACTION_TARGET",
        status = 400,
        title = "Invalid Bifrost compaction target",
        remediation = "Omit compaction_target_file_size_bytes to follow the deployment default, or supply at least 134217728 bytes."
    )]
    InvalidCompactionTarget {
        /// Canonical `<namespace>.<name>` of the table being registered.
        table: String,
        /// The rejected byte count.
        bytes: u64,
    },

    /// A register retry supplied a compaction file target that differs from
    /// the table's existing explicit target, or supplied one for a table that
    /// follows the deployment default.
    #[error("compaction target mismatch for table: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_409_BIFROST_COMPACTION_TARGET_MISMATCH",
        status = 409,
        title = "Bifrost compaction target mismatch",
        remediation = "Retry with the table's registered compaction target, omit it, or register a different table."
    )]
    CompactionTargetMismatch {
        /// Canonical `<namespace>.<name>` of the conflicting table.
        table: String,
    },

    /// A register retry supplied a compaction type that differs from the
    /// table's existing explicit type, or supplied one for a table that
    /// compacts with the default `small-files` type without declaring it.
    #[error("compaction type mismatch for table: {table}")]
    #[wyrd_error(
        code = "WYRD_VALA_409_BIFROST_COMPACTION_TYPE_MISMATCH",
        status = 409,
        title = "Bifrost compaction type mismatch",
        remediation = "Retry with the table's registered compaction type, omit it, or register a different table."
    )]
    CompactionTypeMismatch {
        /// Canonical `<namespace>.<name>` of the conflicting table.
        table: String,
    },

    /// A bulk-load request carried a malformed or truncated Arrow IPC stream,
    /// an unsupported content type, a missing or invalid UUID
    /// `Idempotency-Key`, or a schema mismatch against the target table.
    #[error("invalid bulk load stream: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM",
        status = 400,
        title = "Invalid bulk load stream",
        remediation = "Send a valid Arrow IPC stream with Content-Type application/vnd.apache.arrow.stream, a valid UUID Idempotency-Key header, and columns matching the target table schema."
    )]
    BulkLoadInvalidStream {
        /// Human-readable validation or stream decode detail.
        detail: String,
    },

    /// The target table declares a physical policy that bulk load does not
    /// support (for example, non-empty `sort_keys`).
    #[error("bulk load unsupported policy for table {table}: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_422_BIFROST_BULK_LOAD_UNSUPPORTED_POLICY",
        status = 422,
        title = "Bulk load unsupported table policy",
        remediation = "Use the streaming ingest API for tables with unsupported bulk-load policies, or alter the table definition to remove the unsupported policy."
    )]
    BulkLoadUnsupportedPolicy {
        /// Canonical `<namespace>.<name>` of the target table.
        table: String,
        /// Human-readable explanation of the unsupported table policy.
        detail: String,
    },

    /// The server timed out waiting for the next Arrow IPC frame from the
    /// bulk-load client stream.
    #[error("bulk load stream timed out: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_408_BIFROST_BULK_LOAD_TIMEOUT",
        status = 408,
        title = "Bulk load stream timed out",
        remediation = "Send Arrow IPC frames continuously within the server idle-read timeout, or split the transfer and retry with a new Idempotency-Key."
    )]
    BulkLoadTimeout {
        /// Human-readable idle-read timeout detail.
        detail: String,
    },

    /// The server reached its process-wide bulk-load concurrency limit,
    /// per-load open partition writer cap, or shared memory pool ceiling.
    #[error("bulk load capacity exceeded: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_429_BIFROST_BULK_LOAD_CAPACITY",
        status = 429,
        title = "Bulk load capacity exceeded",
        remediation = "Retry after a bounded delay, reduce concurrent bulk loads, or narrow the number of partitions per stream."
    )]
    BulkLoadCapacityExceeded {
        /// Human-readable description of the exceeded capacity bound.
        detail: String,
    },

    /// The Iceberg snapshot commit for a bulk load ended with an ambiguous or
    /// indeterminate outcome; uncommitted objects are retained until
    /// reconciliation resolves whether the snapshot committed.
    #[error("bulk load commit outcome indeterminate for operation {bulk_op_id}: {detail}")]
    #[wyrd_error(
        code = "WYRD_VALA_503_BIFROST_BULK_LOAD_COMMIT_INDETERMINATE",
        status = 503,
        title = "Bulk load commit outcome indeterminate",
        remediation = "Retry the bulk load with the same Idempotency-Key so the server can reconcile whether the snapshot committed."
    )]
    BulkLoadCommitIndeterminate {
        /// Caller-supplied `bulk_op_id` UUID string.
        bulk_op_id: String,
        /// Human-readable detail of the ambiguous commit failure.
        detail: String,
    },
}

/// Why [`BifrostError::InvalidTableEdit`] refused an edit.
///
/// The set is closed so SDKs can branch on it without parsing prose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TableEditViolation {
    /// The edit would leave the definition exactly as it is.
    NoEffectiveChange,
    /// The column is a system, managed, or correlation column, or belongs to
    /// a built-in table's canonical schema.
    ProtectedColumn,
    /// A rename names a column the table does not have at the top level.
    UnknownColumn,
    /// An added or renamed name is already used by another column.
    NameCollision,
    /// One column is renamed twice, or a rename's target is another rename's
    /// source.
    AmbiguousRename,
    /// An added column is not nullable.
    RequiredColumn,
}

/// Declaration slot named by [`BifrostError::InvalidPhysicalLayout`].
///
/// Each variant maps one-to-one onto a field of the public
/// `PhysicalLayoutWire` request shape so a client can point at the exact
/// declaration it must correct.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PhysicalLayoutField {
    /// An entry of `partition_by`, identified by its `column`, including the
    /// one required `hour` or `day` time field.
    Partition,
    /// A partition field's `transform`, or the `buckets` or `width` parameter
    /// it requires.
    PartitionTransform,
    /// An entry of `sort_keys`, identified by its `column`.
    SortKey,
    /// A sort key's `direction` token.
    SortDirection,
    /// A sort key's `null_order` token.
    NullOrder,
    /// An entry of `bloom_columns`.
    BloomColumn,
    /// The `time_column` the table partitions and sorts on.
    TimeColumn,
}

/// Why the declaration named by [`PhysicalLayoutField`] was rejected.
///
/// The set is closed so SDKs can branch on it without parsing prose; no backend
/// or parser message crosses the public boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PhysicalLayoutViolation {
    /// A required declaration was absent.
    Missing,
    /// The same identifier was declared more than once in one list.
    Duplicate,
    /// A list declared more entries than the layout contract admits.
    TooManyKeys,
    /// The declaration referenced a name absent from the physical schema.
    UnknownColumn,
    /// The column exists but cannot serve this declaration slot.
    UnsupportedColumn,
    /// The token is outside the closed set this slot accepts.
    UnsupportedValue,
    /// A numeric parameter is outside its admitted range.
    OutOfRange,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every declaration slot in the public layout contract, in declaration order.
    const ALL_FIELDS: [PhysicalLayoutField; 7] = [
        PhysicalLayoutField::Partition,
        PhysicalLayoutField::PartitionTransform,
        PhysicalLayoutField::TimeColumn,
        PhysicalLayoutField::SortKey,
        PhysicalLayoutField::SortDirection,
        PhysicalLayoutField::NullOrder,
        PhysicalLayoutField::BloomColumn,
    ];

    /// Every rejection class in the public layout contract, in declaration order.
    const ALL_VIOLATIONS: [PhysicalLayoutViolation; 7] = [
        PhysicalLayoutViolation::Missing,
        PhysicalLayoutViolation::Duplicate,
        PhysicalLayoutViolation::TooManyKeys,
        PhysicalLayoutViolation::UnknownColumn,
        PhysicalLayoutViolation::UnsupportedColumn,
        PhysicalLayoutViolation::UnsupportedValue,
        PhysicalLayoutViolation::OutOfRange,
    ];

    /// Pins the generated code/status of both layout errors and proves every
    /// `(field, violation)` pair survives a public serde round trip carrying only
    /// bounded identifiers.
    #[test]
    fn physical_layout_error_contract() {
        let mismatch = BifrostError::PhysicalLayoutMismatch {
            table: "obs.events".to_owned(),
        };
        assert_eq!(mismatch.code(), "WYRD_VALA_409_BIFROST_LAYOUT_MISMATCH");
        assert_eq!(mismatch.status(), 409);

        for field in ALL_FIELDS {
            for violation in ALL_VIOLATIONS {
                for column in [None, Some("start_time_unix_nano".to_owned())] {
                    let error = BifrostError::InvalidPhysicalLayout {
                        table: "obs.events".to_owned(),
                        field,
                        violation,
                        column: column.clone(),
                    };
                    assert_eq!(
                        error.code(),
                        "WYRD_VALA_400_BIFROST_INVALID_PHYSICAL_LAYOUT"
                    );
                    assert_eq!(error.status(), 400);

                    let json = serde_json::to_string(&error).expect("layout error serializes");
                    let restored: BifrostError =
                        serde_json::from_str(&json).expect("layout error deserializes");
                    assert_eq!(restored, error);
                    assert!(
                        !json.contains("panic") && json.len() < 512,
                        "public layout error must stay bounded: {json}"
                    );
                }
            }
        }
    }

    /// Proves the ingest payload ceiling is carried as structured data rather than
    /// being frozen into prose: the enforced `limit` travels beside the measured
    /// `bytes` through the public catalog projection, so a caller reading only the
    /// problem document can compute how far over the configured ceiling it went.
    ///
    /// # Panics
    ///
    /// Panics when the code, status, structured details, or remediation drift from
    /// the durable public contract.
    #[test]
    fn payload_too_large_reports_the_enforced_limit() {
        let error = BifrostError::PayloadTooLarge {
            bytes: 41_943_040,
            limit: 8_388_608,
        };
        assert_eq!(error.code(), "WYRD_VALA_413_PAYLOAD_TOO_LARGE");
        assert_eq!(error.status(), 413);

        let details = serde_json::to_value(&error).expect("payload error serializes");
        assert_eq!(
            details["data"]["bytes"], 41_943_040,
            "measured transport bytes must survive the public projection: {details}"
        );
        assert_eq!(
            details["data"]["limit"], 8_388_608,
            "the enforced ceiling must survive the public projection: {details}"
        );

        let remediation = error.remediation();
        assert!(
            !remediation.contains("32 MiB"),
            "remediation must not assert a fixed ceiling that contradicts the \
             supplied limit: {remediation}"
        );
        assert!(
            remediation.contains("limit"),
            "remediation must point the caller at the supplied limit: {remediation}"
        );
    }

    /// Confirms the closed token vocabulary is snake_case on the wire so SDKs can
    /// branch on the exact strings the generated schemas publish.
    #[test]
    fn physical_layout_tokens_are_snake_case() {
        assert_eq!(
            serde_json::to_string(&PhysicalLayoutViolation::TooManyKeys)
                .expect("violation serializes"),
            "\"too_many_keys\""
        );
        assert_eq!(
            serde_json::to_string(&PhysicalLayoutField::SortDirection).expect("field serializes"),
            "\"sort_direction\""
        );
    }

    /// Pins the stable codes, HTTP statuses, and serde round-trips of the
    /// bulk-load error variants.
    #[test]
    fn bulk_load_error_variants_contract() {
        let cases = [
            (
                BifrostError::BulkLoadInvalidStream {
                    detail: "truncated IPC stream".to_owned(),
                },
                "WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM",
                400u16,
            ),
            (
                BifrostError::BulkLoadUnsupportedPolicy {
                    table: "obs.events".to_owned(),
                    detail: "non-empty sort_keys".to_owned(),
                },
                "WYRD_VALA_422_BIFROST_BULK_LOAD_UNSUPPORTED_POLICY",
                422u16,
            ),
            (
                BifrostError::BulkLoadTimeout {
                    detail: "idle read timeout".to_owned(),
                },
                "WYRD_VALA_408_BIFROST_BULK_LOAD_TIMEOUT",
                408u16,
            ),
            (
                BifrostError::BulkLoadCapacityExceeded {
                    detail: "open partition writer cap reached".to_owned(),
                },
                "WYRD_VALA_429_BIFROST_BULK_LOAD_CAPACITY",
                429u16,
            ),
            (
                BifrostError::BulkLoadCommitIndeterminate {
                    bulk_op_id: "01950000-0000-7000-8000-000000000001".to_owned(),
                    detail: "catalog response lost".to_owned(),
                },
                "WYRD_VALA_503_BIFROST_BULK_LOAD_COMMIT_INDETERMINATE",
                503u16,
            ),
        ];

        for (error, code, status) in cases {
            assert_eq!(error.code(), code);
            assert_eq!(error.status(), status);
            let json = serde_json::to_string(&error).expect("bulk-load error serializes");
            let restored: BifrostError =
                serde_json::from_str(&json).expect("bulk-load error deserializes");
            assert_eq!(restored, error);
        }
    }
}
