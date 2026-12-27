//! Bounded complete-result Bifrost queries for agent tools.
//!
//! [`BoundedQuery`] serves the MCP `bifrost.query` tool. It parses nothing protocol-specific: it takes closed
//! [`QueryArguments`], runs them through [`super::service::stream_query`]
//! as the verified caller, and collects the stream into one
//! `{columns, rows, terminal}` value under the caller's row and byte
//! ceilings. Authorization, tenancy, audit, SQL admission, execution,
//! cancellation, and terminal settlement stay with the query service and the
//! Oracle controls it calls; each surface keeps only its own argument parsing
//! and error projection.

use std::collections::{BTreeMap, HashSet};
use std::pin::pin;
use std::sync::Arc;

use arrow::datatypes::{Schema, SchemaRef};
use arrow::json::writer::{EncoderOptions, make_encoder};
use arrow::record_batch::RecordBatch;
use bifrost_oracle::oracle::{OracleQueryStream, QueryIpcDecoder};
use futures_util::StreamExt as _;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use tokio_util::sync::CancellationToken;
use wyrd_queue::json_result::{JsonResultBuilder, STRUCTURED_OVERHEAD_BYTES};
use wyrd_queue::variant::WyrdJsonEncoderFactory;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::BifrostError as ValaError;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam};
use wyrd_spec::vala::api::{QueryStreamFrame, QueryTerminalFrame, QueryTerminalOutcome};

use crate::state::AnalyticsState;
use wyrd_server_auth::Caller;
#[cfg(any(test, feature = "test-support"))]
use wyrd_server_bifrost::QueryStreamStall;
use wyrd_server_bifrost::{AuthorizedQueryRunner, arrow_decode_error, terminal_error};

/// Wire name of the bounded read-only query tool on every agent surface.
pub const QUERY: &str = "bifrost.query";

/// Largest SQL text `bifrost.query` accepts, in UTF-8 bytes.
///
/// This is an agent-tool input bound, not a Wyrd query contract: it exists so
/// a runaway agent prompt is refused before it reaches the SQL floor at all.
pub const MAX_SQL_BYTES: usize = 65_536;

pub use wyrd_queue::json_result::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_ROWS, MAX_BYTES_CEILING, MAX_ROWS_CEILING,
};

/// JSON Schema of [`QueryArguments`] as every agent surface advertises it.
///
/// The schema is advice a client may ignore; [`QueryArguments::validate`]
/// enforces the same bounds.
pub fn input_schema() -> JsonValue {
    serde_json::json!({
        "type": "object",
        "properties": {
            "sql": {
                "type": "string",
                "description": "A single read-only SELECT statement.",
                "minLength": 1,
                "maxLength": MAX_SQL_BYTES
            },
            "params": {
                "type": "array",
                "items": {"type": ["null", "boolean", "number", "string"]},
                "description": "Optional ordered bind values for the $1..$n placeholders in sql. Values are bound as data, never spliced into the SQL."
            },
            "deadline_ms": {
                "type": "integer",
                "minimum": 1,
                "maximum": u32::MAX,
                "description": "Optional caller deadline in milliseconds."
            },
            "max_rows": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_ROWS_CEILING,
                "default": DEFAULT_MAX_ROWS,
                "description": "Row ceiling for the complete result. Exceeding it fails; results are never truncated."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_BYTES_CEILING,
                "default": DEFAULT_MAX_BYTES,
                "description": "Serialized JSON byte ceiling for the complete result. Exceeding it fails; results are never truncated."
            },
            "profile": {
                "type": "boolean",
                "default": false,
                "description": "Return this run's executed profile under terminal.profile and record it in query history for bifrost.query_profile. The query still runs once."
            }
        },
        "required": ["sql"],
        "additionalProperties": false
    })
}

/// Out-of-range [`QueryArguments`], with the safe details of the bound it
/// violates.
#[derive(Debug)]
pub struct InvalidQueryArguments {
    /// Fixed reason naming the offending field.
    pub reason: &'static str,
    /// The offending value and its bound.
    pub details: JsonValue,
}

/// Closed arguments of one bounded `bifrost.query` request.
///
/// Every field is either the SQL itself or the optional bind values and
/// deadline the public request already carries, plus the two response
/// ceilings. There is no
/// path, class, tenant, or principal field to omit.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryArguments {
    /// A single read-only SELECT statement.
    pub sql: String,
    /// Ordered bind values for the `$1..$n` placeholders in `sql`; omitted,
    /// the query binds nothing.
    #[serde(default)]
    pub params: Vec<QueryParam>,
    /// Optional caller deadline in milliseconds.
    #[serde(default)]
    pub deadline_ms: Option<u32>,
    /// Row ceiling for the complete result.
    #[serde(default = "default_max_rows")]
    pub max_rows: u32,
    /// Serialized JSON byte ceiling for the complete result.
    #[serde(default = "default_max_bytes")]
    pub max_bytes: usize,
    /// Exact Service population the server resolved for a Service-scoped
    /// read; never accepted from tool arguments.
    #[serde(skip)]
    pub population: Option<wyrd_spec::analytics::ResolvedPopulation>,
    /// Whether the result's terminal carries this run's executed profile.
    #[serde(default)]
    pub profile: bool,
}

/// Default row ceiling for an omitted `max_rows`.
fn default_max_rows() -> u32 {
    DEFAULT_MAX_ROWS
}

/// Default byte ceiling for an omitted `max_bytes`.
fn default_max_bytes() -> usize {
    DEFAULT_MAX_BYTES
}

impl QueryArguments {
    /// Check the input bounds the JSON schema advertises.
    ///
    /// The advertised schema is advice a client may ignore, so the same bounds
    /// are enforced here. Everything about the SQL itself beyond its size —
    /// single statement, SELECT-only, allowed functions, known tables, tenant
    /// authorization — belongs to the server's SQL floor and query service and
    /// is deliberately not repeated.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidQueryArguments`] when the SQL is blank or oversized,
    /// the deadline is zero, or either ceiling is zero or above its maximum.
    pub fn validate(&self) -> Result<(), InvalidQueryArguments> {
        let invalid =
            |reason: &'static str, details: JsonValue| InvalidQueryArguments { reason, details };
        if self.sql.trim().is_empty() {
            return Err(invalid("sql must not be blank", serde_json::json!({})));
        }
        if self.sql.len() > MAX_SQL_BYTES {
            return Err(invalid(
                "sql exceeds the input ceiling",
                serde_json::json!({ "bytes": self.sql.len(), "max_bytes": MAX_SQL_BYTES }),
            ));
        }
        if self.deadline_ms == Some(0) {
            return Err(invalid(
                "deadline_ms must be positive",
                serde_json::json!({ "deadline_ms": 0 }),
            ));
        }
        if self.max_rows == 0 || self.max_rows > MAX_ROWS_CEILING {
            return Err(invalid(
                "max_rows is outside the allowed range",
                serde_json::json!({ "max_rows": self.max_rows, "ceiling": MAX_ROWS_CEILING }),
            ));
        }
        if self.max_bytes == 0 || self.max_bytes > MAX_BYTES_CEILING {
            return Err(invalid(
                "max_bytes is outside the allowed range",
                serde_json::json!({ "max_bytes": self.max_bytes, "ceiling": MAX_BYTES_CEILING }),
            ));
        }
        Ok(())
    }

    /// Project the SQL, its ordered bind values, and the optional deadline
    /// onto the public query request unchanged.
    pub fn to_request(&self) -> BifrostQueryRequest {
        BifrostQueryRequest {
            params: self.params.clone(),
            sql: self.sql.clone(),
            deadline_ms: self.deadline_ms.map(i64::from),
            profile: self.profile,
            row_limit: None,
        }
    }
}

/// One bounded complete-result query run as a verified caller.
///
/// Cloning is cheap; the owned state lets a query run on tracked server work
/// that outlives the request or step waiting for it.
#[derive(Clone)]
pub struct BoundedQuery {
    /// Server state whose query service and Oracle controls serve the query.
    state: AnalyticsState,
    /// Whether the statements are Wyrd's own discovery reads.
    discovery: bool,
}

impl BoundedQuery {
    /// Bind a query runner to `state`.
    pub fn new(state: AnalyticsState) -> Self {
        Self {
            state,
            discovery: false,
        }
    }

    /// Mark the statements this runner is given as ones Wyrd wrote to discover
    /// verification executions; see
    /// [`AuthorizedQueryContext::discovering`]. Never set it for a statement a
    /// caller supplied.
    ///
    /// [`AuthorizedQueryContext::discovering`]: bifrost_oracle::oracle::AuthorizedQueryContext::discovering
    #[must_use]
    pub const fn discovering(mut self, discovery: bool) -> Self {
        self.discovery = discovery;
        self
    }

    /// Run `arguments` as `caller` and collect the complete positional result.
    ///
    /// Cancelling `cancel` signals the query immediately, while its stream is
    /// still opening or afterwards, and then awaits the Oracle controls'
    /// settlement under the query's original deadline before returning, so a
    /// returned error never leaves an unsettled query behind.
    ///
    /// # Errors
    /// Returns `RunningQueryControlUnavailable` when this process has no query
    /// controls, every error of [`super::service::stream_query`], and the
    /// stream, protocol, execution, cancellation, and result-ceiling errors
    /// of the collection, with no partial rows.
    pub async fn run(
        &self,
        caller: Caller,
        arguments: &QueryArguments,
        cancel: &CancellationToken,
    ) -> Result<JsonValue, WyrdError> {
        let max_rows = usize::try_from(arguments.max_rows).unwrap_or(usize::MAX);
        let spec = ExecutionSpec {
            request: arguments.to_request(),
            population: arguments.population.clone(),
            deadline_ms: arguments.deadline_ms.map(i64::from),
        };
        self.execute_stream(
            caller,
            spec,
            cancel,
            JsonResultBuilder::new(max_rows, arguments.max_bytes),
        )
        .await
    }

    /// Run one server-constructed SQL query as `caller` and return each row
    /// keyed by column name, preserving full authorization, row visibility,
    /// sensitive-column gating, and Oracle stream-drop cancellation.
    ///
    /// # Errors
    /// Returns every error of [`super::service::stream_scoped_query`], stream
    /// protocol validation, duplicate-column rejection, result-ceiling
    /// enforcement, cancellation, or settlement.
    pub async fn run_keyed(
        &self,
        caller: Caller,
        sql: String,
        params: Vec<QueryParam>,
        max_rows: usize,
        row_limit: Option<u32>,
        cancel: &CancellationToken,
    ) -> Result<Vec<BTreeMap<String, JsonValue>>, WyrdError> {
        let spec = ExecutionSpec {
            request: BifrostQueryRequest {
                sql,
                params,
                deadline_ms: None,
                profile: false,
                row_limit,
            },
            population: None,
            deadline_ms: None,
        };
        self.execute_stream(
            caller,
            spec,
            cancel,
            KeyedResultBuilder::new(max_rows, MAX_BYTES_CEILING),
        )
        .await
    }

    /// Stream authorized Arrow [`RecordBatch`]es from one server-constructed
    /// SQL query into `fold` without serializing rows to JSON, preserving the
    /// exact same admission, cancellation, terminal validation, and settlement
    /// path as [`Self::run`] and [`Self::run_keyed`].
    ///
    /// # Errors
    /// Returns every error of [`super::service::stream_scoped_query`],
    /// stream protocol validation, cancellation, settlement, or `fold`.
    pub async fn fold_batches<F>(
        &self,
        caller: Caller,
        sql: String,
        params: Vec<QueryParam>,
        row_limit: Option<u32>,
        cancel: &CancellationToken,
        fold: F,
    ) -> Result<(), WyrdError>
    where
        F: FnMut(&RecordBatch) -> Result<(), WyrdError>,
    {
        let spec = ExecutionSpec {
            request: BifrostQueryRequest {
                sql,
                params,
                deadline_ms: None,
                profile: false,
                row_limit,
            },
            population: None,
            deadline_ms: None,
        };
        self.execute_stream(caller, spec, cancel, BatchFolder(fold))
            .await
    }

    /// Single private execution owner backing [`Self::run`],
    /// [`Self::run_keyed`], and [`Self::fold_batches`].
    ///
    /// Enforces pre-dispatch cancellation, Oracle query-control acquisition,
    /// cancellable stream open, test fault injection, protocol-validated stream
    /// consumption, and authoritative `cancel_and_settle` on every error path.
    ///
    /// # Errors
    /// Returns control-unavailability, query admission, stream protocol,
    /// accumulator, cancellation, or settlement failures.
    async fn execute_stream<A: StreamAccumulator>(
        &self,
        caller: Caller,
        spec: ExecutionSpec,
        cancel: &CancellationToken,
        accumulator: A,
    ) -> Result<A::Output, WyrdError> {
        if cancel.is_cancelled() {
            return Err(ValaError::QueryStreamIncomplete.into());
        }
        let controls = self
            .state
            .bifrost
            .query_controls()
            .ok_or(ValaError::RunningQueryControlUnavailable)?
            .clone();
        let tenant = caller.data_tenant_id;
        let request_id = caller.request_id.clone();
        let mut stream = {
            let open = pin!(super::service::stream_scoped_query(
                self.state.clone(),
                caller,
                spec.request,
                None,
                spec.population,
                self.discovery,
            ));
            controls
                .open_cancellable(open, tenant, &request_id, spec.deadline_ms, cancel)
                .await?
        };
        #[cfg(any(test, feature = "test-support"))]
        let stall = self.state.bifrost.query_stream_fault().apply(&mut stream);
        let mut terminal = None;
        match consume_stream(
            &mut stream,
            cancel,
            &mut terminal,
            #[cfg(any(test, feature = "test-support"))]
            stall,
            accumulator,
        )
        .await
        {
            Ok(value) => Ok(value),
            Err(error) => {
                controls
                    .cancel_and_settle(tenant, request_id, stream, terminal)
                    .await?;
                Err(error)
            }
        }
    }
}

/// Closed stream-accumulator abstraction shared by positional collection
/// ([`JsonResultBuilder`]), direct keyed collection ([`KeyedResultBuilder`]),
/// and zero-JSON Arrow batch folding ([`BatchFolder`]).
trait StreamAccumulator {
    /// Final output returned after Arrow EOS and clean EOF.
    type Output;

    /// Accept the stream's Arrow schema once before any batches arrive.
    ///
    /// # Errors
    /// Returns schema validation or budget-ceiling errors.
    fn accept_schema(&mut self, schema: &Schema) -> Result<(), WyrdError>;

    /// Accept one decoded Arrow [`RecordBatch`].
    ///
    /// # Errors
    /// Returns encoding, budget-ceiling, or caller folding errors.
    fn accept_batch(&mut self, batch: &RecordBatch) -> Result<(), WyrdError>;

    /// Finalize the accumulated output after a validated successful terminal frame.
    ///
    /// # Errors
    /// Returns finalization or budget-ceiling errors.
    fn finish(self, terminal: &QueryTerminalFrame) -> Result<Self::Output, WyrdError>;
}

impl StreamAccumulator for JsonResultBuilder {
    type Output = JsonValue;

    fn accept_schema(&mut self, schema: &Schema) -> Result<(), WyrdError> {
        Self::accept_schema(self, schema)
    }

    fn accept_batch(&mut self, batch: &RecordBatch) -> Result<(), WyrdError> {
        Self::accept_batch(self, batch)
    }

    fn finish(self, terminal: &QueryTerminalFrame) -> Result<Self::Output, WyrdError> {
        Self::finish(self, terminal)
    }
}

impl StreamAccumulator for KeyedResultBuilder {
    type Output = Vec<BTreeMap<String, JsonValue>>;

    fn accept_schema(&mut self, schema: &Schema) -> Result<(), WyrdError> {
        Self::accept_schema(self, schema)
    }

    fn accept_batch(&mut self, batch: &RecordBatch) -> Result<(), WyrdError> {
        Self::accept_batch(self, batch)
    }

    fn finish(self, terminal: &QueryTerminalFrame) -> Result<Self::Output, WyrdError> {
        Self::finish(self, terminal)
    }
}

/// [`StreamAccumulator`] adapter that folds Arrow batches directly into a
/// caller-supplied closure without JSON serialization.
struct BatchFolder<F>(F);

impl<F> StreamAccumulator for BatchFolder<F>
where
    F: FnMut(&RecordBatch) -> Result<(), WyrdError>,
{
    type Output = ();

    fn accept_schema(&mut self, _schema: &Schema) -> Result<(), WyrdError> {
        Ok(())
    }

    fn accept_batch(&mut self, batch: &RecordBatch) -> Result<(), WyrdError> {
        (self.0)(batch)
    }

    fn finish(self, _terminal: &QueryTerminalFrame) -> Result<Self::Output, WyrdError> {
        Ok(())
    }
}

/// Run one server-constructed statement on an already-authorized `runner` and
/// return each row keyed by column name, exactly as [`BoundedQuery::run_keyed`]
/// does for a verified caller.
///
/// # Errors
/// Returns every error of [`AuthorizedQueryRunner::run_with`], a
/// duplicate-column error, and [`ValaError::QueryResultTooLarge`] past
/// `max_rows` rows or the result byte ceiling.
pub async fn run_keyed_authorized(
    runner: &AuthorizedQueryRunner,
    statement: super::Statement,
    max_rows: usize,
) -> Result<Vec<BTreeMap<String, JsonValue>>, WyrdError> {
    let mut rows = KeyedResultBuilder::new(max_rows, MAX_BYTES_CEILING);
    let request = BifrostQueryRequest {
        sql: statement.sql,
        params: statement.params,
        deadline_ms: None,
        profile: false,
        row_limit: None,
    };
    runner
        .run_with(request, |batch| {
            if rows.columns.is_empty() {
                rows.accept_schema(&batch.schema())?;
            }
            rows.accept_batch(&batch)
        })
        .await?;
    Ok(rows.rows)
}

/// Request parameters bundled for [`BoundedQuery::execute_stream`].
struct ExecutionSpec {
    /// Wire query request passed to `stream_scoped_query`.
    request: BifrostQueryRequest,
    /// Optional resolved Service population scope.
    population: Option<wyrd_spec::analytics::ResolvedPopulation>,
    /// Optional caller deadline in milliseconds.
    deadline_ms: Option<i64>,
}

/// Direct Arrow-to-keyed-row accumulator that decodes column names once,
/// rejects duplicate column names, and charges the exact same compact-JSON
/// positional envelope byte budget as [`JsonResultBuilder`] without
/// constructing the positional `{columns, rows, terminal}` envelope or cloning
/// cell values.
struct KeyedResultBuilder {
    /// Maximum rows permitted before returning `QueryResultTooLarge`.
    max_rows: usize,
    /// Maximum exact compact-JSON bytes permitted before returning `QueryResultTooLarge`.
    max_bytes: usize,
    /// Running compact-JSON byte count starting at [`STRUCTURED_OVERHEAD_BYTES`].
    bytes: usize,
    /// Ordered unique column names from the accepted Arrow schema.
    columns: Vec<String>,
    /// Accumulated keyed rows in arrival order.
    rows: Vec<BTreeMap<String, JsonValue>>,
}

impl KeyedResultBuilder {
    /// Start an empty keyed accumulator bounded by `max_rows` rows and `max_bytes` bytes.
    fn new(max_rows: usize, max_bytes: usize) -> Self {
        Self {
            max_rows,
            max_bytes,
            bytes: STRUCTURED_OVERHEAD_BYTES,
            columns: Vec::new(),
            rows: Vec::new(),
        }
    }

    /// Charge an exact byte count against `max_bytes`, failing closed on overflow.
    ///
    /// # Errors
    /// Returns [`ValaError::QueryResultTooLarge`] when the running byte count
    /// would overflow or exceed `max_bytes`.
    fn charge_bytes(&mut self, amount: usize) -> Result<(), WyrdError> {
        let charged = self
            .bytes
            .checked_add(amount)
            .ok_or(ValaError::QueryResultTooLarge)?;
        if charged > self.max_bytes {
            return Err(ValaError::QueryResultTooLarge.into());
        }
        self.bytes = charged;
        Ok(())
    }

    /// Measure and charge one JSON value's exact compact-JSON byte length.
    ///
    /// # Errors
    /// Returns [`WyrdError::Internal`] when measurement fails and
    /// [`ValaError::QueryResultTooLarge`] when charging exceeds `max_bytes`.
    fn charge_value(&mut self, value: &JsonValue) -> Result<(), WyrdError> {
        let measured = serde_json::to_vec(value)
            .map_err(|error| WyrdError::Internal {
                message: format!("bounded keyed query could not measure its result: {error}"),
                details: serde_json::json!({}),
            })?
            .len();
        self.charge_bytes(measured)
    }

    /// Record schema column names, reject duplicate column names, and charge
    /// the exact positional schema metadata bytes matching [`JsonResultBuilder`].
    ///
    /// # Errors
    /// Returns [`ValaError::QueryResultTooLarge`] when structural overhead plus
    /// schema metadata exceeds `max_bytes`, and [`WyrdError::Internal`] when
    /// the schema contains duplicate column names or fails measurement.
    fn accept_schema(&mut self, schema: &Schema) -> Result<(), WyrdError> {
        let mut seen = HashSet::with_capacity(schema.fields().len());
        let mut columns = Vec::with_capacity(schema.fields().len());
        for field in schema.fields() {
            let name = field.name();
            if !seen.insert(name.as_str()) {
                return Err(WyrdError::Internal {
                    message: format!(
                        "bounded keyed query result contains duplicate column `{name}`"
                    ),
                    details: serde_json::json!({ "column": name }),
                });
            }
            columns.push(name.clone());
        }
        let columns_meta: JsonValue = schema
            .fields()
            .iter()
            .map(|field| {
                serde_json::json!({
                    "name": field.name(),
                    "data_type": field.data_type().to_string(),
                    "nullable": field.is_nullable(),
                })
            })
            .collect();
        self.charge_value(&columns_meta)?;
        self.columns = columns;
        Ok(())
    }

    /// Decode one Arrow batch directly into keyed rows while charging the exact
    /// positional row compact-JSON bytes matching [`JsonResultBuilder`] before
    /// retaining each row.
    ///
    /// # Errors
    /// Returns [`ValaError::QueryResultTooLarge`] when adding the batch would
    /// exceed `max_rows` or `max_bytes`, and [`WyrdError::Internal`] when an
    /// Arrow column fails JSON encoding.
    fn accept_batch(&mut self, batch: &RecordBatch) -> Result<(), WyrdError> {
        if self.rows.len().saturating_add(batch.num_rows()) > self.max_rows {
            return Err(ValaError::QueryResultTooLarge.into());
        }
        let schema = batch.schema();
        let options =
            EncoderOptions::default().with_encoder_factory(Arc::new(WyrdJsonEncoderFactory));
        let mut encoders = Vec::with_capacity(batch.num_columns());
        for (field, array) in schema.fields().iter().zip(batch.columns()) {
            encoders.push(
                make_encoder(field, array.as_ref(), &options).map_err(|error| {
                    WyrdError::Internal {
                        message: format!(
                            "bounded query result cannot encode column {}: {error}",
                            field.name()
                        ),
                        details: serde_json::json!({}),
                    }
                })?,
            );
        }
        let mut buffer = Vec::new();
        for index in 0..batch.num_rows() {
            let mut row = BTreeMap::new();
            let mut row_bytes = 2_usize; // positional `[]`
            for (col_idx, encoder) in encoders.iter_mut().enumerate() {
                if col_idx > 0 {
                    row_bytes = row_bytes
                        .checked_add(1)
                        .ok_or(ValaError::QueryResultTooLarge)?;
                }
                let (value, value_len) = if encoder.is_null(index) {
                    (JsonValue::Null, 4_usize) // `null`
                } else {
                    buffer.clear();
                    encoder.encode(index, &mut buffer);
                    let parsed: JsonValue =
                        serde_json::from_slice(&buffer).map_err(|error| WyrdError::Internal {
                            message: format!(
                                "bounded query result produced an unreadable Arrow JSON value: {error}"
                            ),
                            details: serde_json::json!({}),
                        })?;
                    let exact_len = serde_json::to_vec(&parsed)
                        .map_err(|error| WyrdError::Internal {
                            message: format!(
                                "bounded query result could not measure encoded cell: {error}"
                            ),
                            details: serde_json::json!({}),
                        })?
                        .len();
                    (parsed, exact_len)
                };
                row_bytes = row_bytes
                    .checked_add(value_len)
                    .ok_or(ValaError::QueryResultTooLarge)?;
                row.insert(self.columns[col_idx].clone(), value);
            }
            if !self.rows.is_empty() {
                row_bytes = row_bytes
                    .checked_add(1)
                    .ok_or(ValaError::QueryResultTooLarge)?;
            }
            self.charge_bytes(row_bytes)?;
            self.rows.push(row);
        }
        Ok(())
    }

    /// Charge the projected terminal frame matching [`JsonResultBuilder::finish`]
    /// and return the accumulated keyed rows.
    ///
    /// # Errors
    /// Returns [`ValaError::QueryResultTooLarge`] when the complete encoded
    /// budget exceeds `max_bytes`, and [`WyrdError::Internal`] when profile
    /// projection fails.
    fn finish(
        mut self,
        terminal: &QueryTerminalFrame,
    ) -> Result<Vec<BTreeMap<String, JsonValue>>, WyrdError> {
        let mut projected = serde_json::json!({
            "outcome": terminal.outcome,
            "query_class": terminal.query_class,
            "row_count": terminal.row_count,
            "warnings": terminal.warnings,
            "source_completion": terminal.source_completion,
        });
        if let Some(profile) = &terminal.profile {
            projected["profile"] =
                serde_json::to_value(profile).map_err(|error| WyrdError::Internal {
                    message: format!("bounded keyed query could not project its profile: {error}"),
                    details: serde_json::json!({}),
                })?;
        }
        self.charge_value(&projected)?;
        Ok(self.rows)
    }
}

/// Shared stream protocol consumer enforcing schema-first framing, Arrow IPC
/// decoding, cancellation, terminal validation, Arrow EOS, and clean EOF while
/// threading one owned [`StreamAccumulator`] through schema, batch, and
/// terminal phases.
///
/// # Errors
/// Returns protocol, Arrow decode, terminal failure, accumulator, or
/// cancellation errors. Signals cancellation on `stream` before returning any
/// pre-terminal error.
async fn consume_stream<A: StreamAccumulator>(
    stream: &mut OracleQueryStream,
    cancel: &CancellationToken,
    observed: &mut Option<QueryTerminalFrame>,
    #[cfg(any(test, feature = "test-support"))] mut stall: Option<Arc<QueryStreamStall>>,
    mut accumulator: A,
) -> Result<A::Output, WyrdError> {
    let mut ipc = QueryIpcDecoder::new();
    let mut schema: Option<SchemaRef> = None;
    let mut decoded_rows = 0_u64;
    let mut terminal: Option<QueryTerminalFrame> = None;
    loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                stream.request_cancel();
                return Err(ValaError::QueryStreamIncomplete.into());
            }
            frame = stream.frames.next() => frame,
        };
        let Some(frame) = next else { break };
        let frame = match frame {
            Ok(frame) => frame,
            Err(error) => {
                *observed = None;
                stream.request_cancel();
                return Err(WyrdError::from(error));
            }
        };
        match frame {
            QueryStreamFrame::Schema(accepted) if schema.is_none() && terminal.is_none() => {
                match ipc.accept_schema(&accepted.arrow_ipc_schema) {
                    Ok(accepted) => {
                        if let Err(error) = accumulator.accept_schema(&accepted) {
                            stream.request_cancel();
                            return Err(error);
                        }
                        schema = Some(accepted);
                        #[cfg(any(test, feature = "test-support"))]
                        if let Some(stall) = stall.take() {
                            stall.mark_entered();
                            cancel.cancelled().await;
                        }
                    }
                    Err(error) => {
                        stream.request_cancel();
                        return Err(arrow_decode_error(error));
                    }
                }
            }
            QueryStreamFrame::Batch(batch) if schema.is_some() && terminal.is_none() => {
                let decoded = match ipc.accept_batch(&batch.arrow_ipc_batch) {
                    Ok(decoded) => decoded,
                    Err(error) => {
                        stream.request_cancel();
                        return Err(arrow_decode_error(error));
                    }
                };
                let count = u64::try_from(decoded.num_rows())
                    .ok()
                    .and_then(|count| decoded_rows.checked_add(count));
                let Some(count) = count else {
                    stream.request_cancel();
                    return Err(ValaError::QueryStreamProtocol.into());
                };
                decoded_rows = count;
                if let Err(error) = accumulator.accept_batch(&decoded) {
                    stream.request_cancel();
                    return Err(error);
                }
            }
            QueryStreamFrame::Terminal(frame) if schema.is_some() && terminal.is_none() => {
                if frame
                    .validate()
                    .and_then(|()| frame.validate_emitted_rows(decoded_rows))
                    .is_err()
                {
                    stream.request_cancel();
                    return Err(ValaError::QueryStreamProtocol.into());
                }
                if frame.outcome == QueryTerminalOutcome::Failed {
                    *observed = Some(frame.clone());
                    return Err(terminal_error(frame.error.as_deref()));
                }
                if let Err(error) = ipc.accept_eos(&frame.arrow_ipc_eos) {
                    stream.request_cancel();
                    return Err(arrow_decode_error(error));
                }
                terminal = Some(frame.clone());
                *observed = Some(frame);
            }
            _ => {
                *observed = None;
                stream.request_cancel();
                return Err(ValaError::QueryStreamProtocol.into());
            }
        }
    }
    let Some(terminal) = terminal else {
        stream.request_cancel();
        return Err(ValaError::QueryStreamIncomplete.into());
    };
    accumulator
        .finish(&terminal)
        .inspect_err(|_| stream.request_cancel())
}

#[cfg(test)]
mod tests {
    use super::{JsonResultBuilder, KeyedResultBuilder, MAX_BYTES_CEILING, consume_stream};
    use std::sync::Arc;

    use arrow::array::{ArrayRef, BinaryArray, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Fields, Schema};
    use arrow::record_batch::RecordBatch;
    use bifrost_oracle::oracle::OracleQueryStream;
    use futures_util::StreamExt as _;
    use tokio_util::sync::CancellationToken;
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::vala::BifrostError;
    use wyrd_spec::vala::api::{
        QueryBatchFrame, QueryClass, QuerySchemaFrame, QuerySource, QueryStreamFrame,
        QueryTerminalFrame, QueryTerminalOutcome, SourceCompletion, SourceCompletionOutcome,
    };

    /// One synthetic batch carrying every shape the projection must survive.
    ///
    /// Two columns share the name `value` so an object row model would lose
    /// one of them, the first column has a null slot, `payload` is binary, and
    /// `nested` is a struct: between them they cover the null, duplicate-name,
    /// opaque-bytes, and non-scalar cases the encoder handles differently.
    ///
    /// # Panics
    ///
    /// Panics when the fixture arrays do not match the fixture schema, which is
    /// a defect in this test rather than a runtime condition.
    fn projection_batch() -> RecordBatch {
        let nested_fields = Fields::from(vec![Field::new("depth", DataType::Int64, false)]);
        let schema = Arc::new(Schema::new(vec![
            Field::new("value", DataType::Int64, true),
            Field::new("value", DataType::Utf8, false),
            Field::new("payload", DataType::Binary, false),
            Field::new("nested", DataType::Struct(nested_fields.clone()), false),
        ]));
        let nested: ArrayRef = Arc::new(arrow::array::StructArray::new(
            nested_fields,
            vec![Arc::new(Int64Array::from(vec![7, 8]))],
            None,
        ));
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![None, Some(2)])),
                Arc::new(StringArray::from(vec!["first", "second"])),
                Arc::new(BinaryArray::from(vec![
                    b"\x00\xff".as_ref(),
                    b"ok".as_ref(),
                ])),
                nested,
            ],
        )
        .expect("the fixture arrays match the fixture schema")
    }

    /// Build one settled synthetic Oracle stream carrying `batch`.
    ///
    /// # Panics
    ///
    /// Panics when the Arrow IPC writer rejects the fixture batch.
    fn synthetic_stream(batch: &RecordBatch) -> (OracleQueryStream, CancellationToken) {
        let mut writer =
            arrow::ipc::writer::StreamWriter::try_new(Vec::new(), batch.schema().as_ref())
                .expect("the fixture schema writes");
        let prefix = std::mem::take(writer.get_mut());
        writer.write(batch).expect("the fixture batch writes");
        let fragment = std::mem::take(writer.get_mut());
        writer.finish().expect("the fixture writer finishes");
        let eos = std::mem::take(writer.get_mut());
        let frames = vec![
            Ok(QueryStreamFrame::Schema(QuerySchemaFrame {
                schema_fingerprint: "mcp-projection".to_owned(),
                arrow_ipc_schema: prefix,
            })),
            Ok(QueryStreamFrame::Batch(QueryBatchFrame {
                arrow_ipc_batch: fragment,
            })),
            Ok(QueryStreamFrame::Terminal(QueryTerminalFrame {
                outcome: QueryTerminalOutcome::Success,
                query_class: QueryClass::Interactive,
                row_count: u64::try_from(batch.num_rows()).expect("row count fits u64"),
                warnings: Vec::new(),
                source_completion: [
                    QuerySource::Iceberg,
                    QuerySource::HotSealed,
                    QuerySource::LiveTail,
                ]
                .into_iter()
                .map(|source| SourceCompletion {
                    source,
                    outcome: SourceCompletionOutcome::Complete,
                })
                .collect(),
                error: None,
                arrow_ipc_eos: eos,
                profile: None,
            })),
        ];
        let cancellation = CancellationToken::new();
        let stream = OracleQueryStream::test_new(
            "mcp-projection".to_owned(),
            Box::pin(async_stream::stream! {
                for frame in frames {
                    yield frame;
                }
            }),
            cancellation.clone(),
        );
        (stream, cancellation)
    }

    /// Reject malformed terminals and trailing frames while signaling cancellation.
    ///
    /// A valid failed terminal is already settled, so its error survives empty
    /// EOS and does not trigger a second cancellation.
    /// This pure decoder seam checks the original errors and signal; the real
    /// MCP and server journeys check authoritative settlement before return.
    ///
    /// # Panics
    /// Panics if a malformed stream is accepted, its error changes, or signaling is lost.
    #[test]
    fn query_rejects_untrustworthy_terminal_and_settles_stream() {
        wyrd_runtime::runtime().block_on(async {
            for (case, code, cancelled) in [
                ("missing EOF", "WYRD_VALA_502_QUERY_STREAM_INCOMPLETE", true),
                ("matrix", "WYRD_VALA_502_QUERY_STREAM_PROTOCOL", true),
                ("row count", "WYRD_VALA_502_QUERY_STREAM_PROTOCOL", true),
                ("EOS", "WYRD_SPEC_500_INTERNAL", true),
                ("failed", "WYRD_VALA_504_QUERY_TIMEOUT", false),
                ("duplicate", "WYRD_VALA_502_QUERY_STREAM_PROTOCOL", true),
                (
                    "trailing batch",
                    "WYRD_VALA_502_QUERY_STREAM_PROTOCOL",
                    true,
                ),
                ("trailing error", "WYRD_VALA_504_QUERY_TIMEOUT", true),
                (
                    "missing terminal",
                    "WYRD_VALA_502_QUERY_STREAM_INCOMPLETE",
                    true,
                ),
            ] {
                let (mut stream, token) = synthetic_stream(&projection_batch());
                let mut frames: Vec<_> = stream.frames.by_ref().collect().await;
                let Ok(QueryStreamFrame::Terminal(terminal)) = &mut frames[2] else {
                    panic!("fixture ends with a terminal");
                };
                match case {
                    "missing EOF" => {}
                    "matrix" => terminal.source_completion.clear(),
                    "row count" => terminal.row_count += 1,
                    "EOS" => terminal.arrow_ipc_eos = vec![1],
                    "failed" => {
                        terminal.outcome = QueryTerminalOutcome::Failed;
                        terminal.error = Some(Box::new(
                            WyrdError::from(BifrostError::QueryTimeout).problem(),
                        ));
                        terminal.arrow_ipc_eos.clear();
                    }
                    "duplicate" => frames.push(frames[2].clone()),
                    "trailing batch" => frames.push(frames[1].clone()),
                    "trailing error" => frames.push(Err(BifrostError::QueryTimeout)),
                    "missing terminal" => {
                        frames.pop();
                    }
                    _ => unreachable!("closed test cases"),
                }
                let cancel = CancellationToken::new();
                let cancel_at_eof = cancel.clone();
                stream.frames = Box::pin(futures_util::stream::iter(frames).chain(
                    futures_util::stream::poll_fn(move |_| {
                        if case == "missing EOF" {
                            cancel_at_eof.cancel();
                            std::task::Poll::Pending
                        } else {
                            std::task::Poll::Ready(None)
                        }
                    }),
                ));
                let error = consume_stream(
                    &mut stream,
                    &cancel,
                    &mut None,
                    #[cfg(any(test, feature = "test-support"))]
                    None,
                    JsonResultBuilder::new(10, MAX_BYTES_CEILING),
                )
                .await
                .expect_err(case);
                assert_eq!(error.code(), code, "{case}: {error}");
                assert_eq!(
                    token.is_cancelled(),
                    cancelled,
                    "{case}: cancellation signaled before return"
                );
            }
        });
    }

    /// The result is positional, Arrow-encoded, and charged to the exact byte.
    ///
    /// The byte ceiling is the only budget an agent cannot estimate for itself,
    /// so it has to mean exactly one thing: the compact JSON the tool actually
    /// returns. The test recomputes that length from the returned value, proves
    /// the exact length is accepted, and proves one byte less is refused as a
    /// canonical too-large error rather than a truncated success.
    ///
    /// # Panics
    /// Panics if projection changes ordering or values, the result leaves its
    /// advertised closed output schema, or byte accounting misses the ceiling.
    #[test]
    fn query_result_is_positional_and_counts_exact_structured_json_bytes() {
        wyrd_runtime::runtime().block_on(async {
            let batch = projection_batch();
            let collect_positional = |max_bytes: usize, mut stream: OracleQueryStream| async move {
                consume_stream(
                    &mut stream,
                    &CancellationToken::new(),
                    &mut None,
                    #[cfg(any(test, feature = "test-support"))]
                    None,
                    JsonResultBuilder::new(10, max_bytes),
                )
                .await
            };

            let (stream, _token) = synthetic_stream(&batch);
            let value = collect_positional(MAX_BYTES_CEILING, stream)
                .await
                .expect("an unconstrained projection succeeds");

            assert_eq!(
                value["columns"],
                serde_json::json!([
                    {"name": "value", "data_type": "Int64", "nullable": true},
                    {"name": "value", "data_type": "Utf8", "nullable": false},
                    {"name": "payload", "data_type": "Binary", "nullable": false},
                    {
                        "name": "nested",
                        "data_type": "Struct(\"depth\": non-null Int64)",
                        "nullable": false,
                    },
                ]),
                "columns are ordered triples that keep both `value` columns"
            );
            assert_eq!(
                value["rows"],
                serde_json::json!([
                    [null, "first", "00ff", {"depth": 7}],
                    [2, "second", "6f6b", {"depth": 8}],
                ]),
                "rows are positional arrays using Arrow's own JSON encoding"
            );

            let exact = serde_json::to_vec(&value)
                .expect("the projected value serializes")
                .len();

            let (stream, _token) = synthetic_stream(&batch);
            let exact_value = collect_positional(exact, stream)
                .await
                .expect("the exact serialized length is within budget");
            assert_eq!(
                exact_value, value,
                "the ceiling counts exactly the bytes the tool returns"
            );

            let (stream, token) = synthetic_stream(&batch);
            let refused = collect_positional(exact - 1, stream)
                .await
                .expect_err("one byte less than the result is refused");
            assert_eq!(
                refused.code(),
                "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE",
                "overflow is the canonical too-large error, never a truncation"
            );
            assert!(
                matches!(refused, WyrdError::Vala { .. }),
                "overflow keeps its Bifrost error identity: {refused:?}"
            );
            assert!(
                token.is_cancelled(),
                "an overflowing stream is settled before the tool returns"
            );
        });
    }

    /// Proves direct keyed collection produces identical typed cell values as
    /// positional collection, enforces the exact same positional encoded-byte
    /// boundary (including JSON-escaped column names and empty results) without
    /// building a positional envelope, and fails closed on duplicate column names.
    ///
    /// # Panics
    /// Panics if keyed values diverge, exact-limit/one-byte-under boundaries
    /// disagree between positional and keyed collectors, or duplicates pass.
    #[test]
    fn keyed_collection_matches_positional_values_and_enforces_exact_ceilings() {
        wyrd_runtime::runtime().block_on(async {
            let nested_fields = Fields::from(vec![Field::new("depth", DataType::Int64, false)]);
            let escaped_name = "a\"b\nc";
            let schema = Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int64, true),
                Field::new(escaped_name, DataType::Utf8, false),
                Field::new("payload", DataType::Binary, false),
                Field::new("nested", DataType::Struct(nested_fields.clone()), false),
            ]));
            let nested: ArrayRef = Arc::new(arrow::array::StructArray::new(
                nested_fields,
                vec![Arc::new(Int64Array::from(vec![7, 8]))],
                None,
            ));
            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(Int64Array::from(vec![None, Some(2)])),
                    Arc::new(StringArray::from(vec!["first", "second"])),
                    Arc::new(BinaryArray::from(vec![
                        b"\x00\xff".as_ref(),
                        b"ok".as_ref(),
                    ])),
                    nested,
                ],
            )
            .expect("valid batch");

            let collect_positional =
                |max_rows: usize, max_bytes: usize, mut stream: OracleQueryStream| async move {
                    consume_stream(
                        &mut stream,
                        &CancellationToken::new(),
                        &mut None,
                        #[cfg(any(test, feature = "test-support"))]
                        None,
                        JsonResultBuilder::new(max_rows, max_bytes),
                    )
                    .await
                };
            let collect_keyed =
                |max_rows: usize, max_bytes: usize, mut stream: OracleQueryStream| async move {
                    consume_stream(
                        &mut stream,
                        &CancellationToken::new(),
                        &mut None,
                        #[cfg(any(test, feature = "test-support"))]
                        None,
                        KeyedResultBuilder::new(max_rows, max_bytes),
                    )
                    .await
                };

            let (stream, _token) = synthetic_stream(&batch);
            let positional_value = collect_positional(10, MAX_BYTES_CEILING, stream)
                .await
                .expect("positional succeeds");
            let exact = serde_json::to_vec(&positional_value)
                .expect("serialize positional")
                .len();

            let (stream, _token) = synthetic_stream(&batch);
            assert_eq!(
                collect_positional(10, exact, stream)
                    .await
                    .expect("positional succeeds at exact budget with escaped column names"),
                positional_value
            );

            let (stream, _token) = synthetic_stream(&batch);
            let rows = collect_keyed(10, exact, stream)
                .await
                .expect("keyed collection succeeds at exact positional budget");
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["id"], serde_json::Value::Null);
            assert_eq!(rows[0][escaped_name], serde_json::json!("first"));
            assert_eq!(rows[0]["payload"], serde_json::json!("00ff"));
            assert_eq!(rows[0]["nested"], serde_json::json!({"depth": 7}));
            assert_eq!(rows[1]["id"], serde_json::json!(2));

            // Both collectors reject one byte under the exact shared boundary.
            let (stream, token) = synthetic_stream(&batch);
            let pos_err = collect_positional(10, exact - 1, stream)
                .await
                .expect_err("positional one byte under fails");
            assert_eq!(pos_err.code(), "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE");
            assert!(token.is_cancelled());

            let (stream, token) = synthetic_stream(&batch);
            let keyed_err = collect_keyed(10, exact - 1, stream)
                .await
                .expect_err("keyed one byte under fails");
            assert_eq!(keyed_err.code(), "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE");
            assert!(token.is_cancelled());

            // Row limit enforced.
            let (stream, token) = synthetic_stream(&batch);
            let err = collect_keyed(1, MAX_BYTES_CEILING, stream)
                .await
                .expect_err("row limit enforced");
            assert_eq!(err.code(), "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE");
            assert!(token.is_cancelled());

            // Empty result shares the exact positional envelope boundary down to 1 byte.
            let empty_batch = RecordBatch::new_empty(schema);
            let (stream, _token) = synthetic_stream(&empty_batch);
            let empty_positional = collect_positional(10, MAX_BYTES_CEILING, stream)
                .await
                .expect("empty positional succeeds");
            let empty_exact = serde_json::to_vec(&empty_positional)
                .expect("serialize empty positional")
                .len();
            let (stream, _token) = synthetic_stream(&empty_batch);
            assert_eq!(
                collect_positional(10, empty_exact, stream)
                    .await
                    .expect("empty positional succeeds at exact budget"),
                empty_positional
            );
            let (stream, token) = synthetic_stream(&empty_batch);
            let empty_pos_err = collect_positional(10, empty_exact - 1, stream)
                .await
                .expect_err("empty positional rejected one byte under budget");
            assert_eq!(empty_pos_err.code(), "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE");
            assert!(token.is_cancelled());
            let (stream, _token) = synthetic_stream(&empty_batch);
            assert!(
                collect_keyed(10, empty_exact, stream)
                    .await
                    .expect("empty keyed succeeds at exact positional budget")
                    .is_empty()
            );
            let (stream, token) = synthetic_stream(&empty_batch);
            let err = collect_keyed(10, empty_exact - 1, stream)
                .await
                .expect_err("empty keyed rejected one byte under positional budget");
            assert_eq!(err.code(), "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE");
            assert!(token.is_cancelled());

            // Duplicate column names fail closed in keyed mode (while positional keeps both).
            let (stream, token) = synthetic_stream(&projection_batch());
            let err = collect_keyed(10, MAX_BYTES_CEILING, stream)
                .await
                .expect_err("duplicate columns rejected in keyed mode");
            assert_eq!(err.code(), "WYRD_SPEC_500_INTERNAL");
            assert!(token.is_cancelled());
        });
    }
}
