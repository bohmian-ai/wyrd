//! Reads of the server diagnostics self-collected under the system owner.
//!
//! Every read is one fixed, parameterized statement over
//! `bifrost.traces.spans`, run through Oracle under a
//! [`SystemReadAuthority`] for [`DataTenantId::SYSTEM_OWNER`] whose only grant
//! is that one table. No caller supplies SQL, an owner or a table: a request
//! chooses only a window, catalog filters, a cursor and a page size. Each row
//! is decoded and revalidated through [`DiagnosticPolicy`] into the safe
//! [`ServerSpan`] DTO; a row that fails is left out, so it shows up as a
//! missing parent rather than leaking.
//!
//! Reads see only the last [`RETENTION_DAYS`] days, whatever physical cleanup
//! has done. Their HTTP request carries no span sink (`http::router`) and the
//! Oracle work runs inside [`wyrd_telemetry::diagnostic_work`], so reading
//! diagnostics records no diagnostics of itself, from its root down, and at most
//! [`TRACE_READ_CONCURRENCY`] run per server; another is refused as retryable
//! rather than queued.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::time::Duration;

use arrow::array::{Array as _, AsArray as _};
use arrow::record_batch::RecordBatch;
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Map, Value};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;
use wyrd_client::bifrost::rows::{attribute_column, bytes, instant, int32, text};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::platform_telemetry::{
    ATTR_ERROR_CODE, ATTR_HTTP_METHOD, ATTR_HTTP_STATUS, ATTR_PROJECTION_VERSION, DIAGNOSTIC_SCOPE,
    DiagnosticPolicy, OPERATIONS, PROJECTION_VERSION, RECORD_BYTES, RESOURCE_ROLE,
    RESPONSE_MAX_BYTES, RETENTION_DAYS, SERVER_ROLES, SERVER_SERVICE_NAME, ServerSpan,
    ServerTraceDetail, ServerTraceSummary, SpanOutcome, TRACE_DETAIL_MAX_SPANS,
    TRACE_SEARCH_DEFAULT_LIMIT, TRACE_SEARCH_DEFAULT_MINUTES, TRACE_SEARCH_MAX_HOURS,
    TRACE_SEARCH_MAX_LIMIT, TraceCoverage, TraceOrder, TraceSearchRequest, TraceSearchResponse,
};
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam};
use wyrd_spec::vala::ids::{SpanId, TraceId};

use crate::state::PlatformState;
use wyrd_server_auth::PlatformCaller;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};

/// Diagnostic reads one server runs at once.
pub(crate) const TRACE_READ_CONCURRENCY: usize = 2;
/// Deadline of one diagnostic read.
const TRACE_READ_DEADLINE: Duration = Duration::from_secs(5);
/// OTLP span flags marking a parent that is remote: `HAS_IS_REMOTE | IS_REMOTE`.
const REMOTE_PARENT_FLAGS: i64 = 0x300;
/// OTLP status code of a failed span.
const STATUS_ERROR: i32 = 2;
/// The columns every diagnostic read selects.
const COLUMNS: &str = "trace_id, span_id, parent_span_id, name, start_time_unix_nano, \
     end_time_unix_nano, status_code, attributes, service_name, service_version, \
     service_instance_id, resource_attributes";

// A full detail page fits the response bound: every safe record is capped
// at `RECORD_BYTES` and its DTO is smaller than its record.
const _: () = assert!(TRACE_DETAIL_MAX_SPANS as usize * RECORD_BYTES <= RESPONSE_MAX_BYTES);

/// The bounded read path over the system owner's diagnostic spans.
pub(crate) struct TraceReads {
    /// Reads in flight.
    permits: Semaphore,
}

impl Default for TraceReads {
    /// A reader admitting [`TRACE_READ_CONCURRENCY`] reads.
    fn default() -> Self {
        Self {
            permits: Semaphore::new(TRACE_READ_CONCURRENCY),
        }
    }
}

/// An opaque page position: a start instant and the id that breaks its ties.
struct Cursor {
    /// Start time in Unix nanoseconds.
    start: i64,
    /// Trace or span id, lowercase hex.
    id: String,
}

impl Cursor {
    /// Parse `value`, which is `<nanos>.<hex id>` of `id_len` hex digits.
    ///
    /// # Errors
    /// Returns a validation error for any other shape.
    fn parse(value: &str, id_len: usize) -> Result<Self, WyrdError> {
        value
            .split_once('.')
            .and_then(|(start, id)| {
                let start = start.parse().ok()?;
                (id.len() == id_len && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| Self {
                    start,
                    id: id.to_ascii_lowercase(),
                })
            })
            .ok_or_else(|| WyrdError::Validation {
                message: "cursor is not one this server issued".to_owned(),
                details: serde_json::json!({ "field": "cursor" }),
            })
    }

    /// The cursor after an item starting at `start` with `id`.
    fn after(start: DateTime<Utc>, id: &str) -> String {
        format!("{}.{id}", start.timestamp_nanos_opt().unwrap_or(i64::MAX))
    }

    /// The cursor's start instant as a bind value.
    fn start_param(&self) -> QueryParam {
        QueryParam::String(DateTime::from_timestamp_nanos(self.start).to_rfc3339())
    }
}

impl TraceReads {
    /// Search retained server traces, newest first by default or slowest
    /// first in one page. Each trace answers once: newest first by its newest
    /// matching entry span, slowest first by its first entry span, when that
    /// span matches. A subsystem matches any span of the trace in the window.
    ///
    /// # Errors
    /// Returns a validation error for a bad window, cursor, limit or replica,
    /// or a cursor on a slowest-first search,
    /// and `WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE` when the read is
    /// refused for load, times out or fails.
    pub(crate) async fn search(
        &self,
        state: &PlatformState,
        caller: &PlatformCaller,
        request: &TraceSearchRequest,
    ) -> Result<TraceSearchResponse, WyrdError> {
        let SearchQuery {
            sql,
            params,
            slowest,
            limit,
            from,
            to,
        } = SearchQuery::of(request, Utc::now())?;
        let rows = self.read(state, caller, sql, params).await?;
        let more = !slowest && rows.len() > limit as usize;
        let traces: Vec<ServerTraceSummary> = rows
            .into_iter()
            .take(limit as usize)
            .map(|span| ServerTraceSummary {
                trace_id: span.trace_id,
                operation: span.operation,
                subsystem: span.subsystem,
                replica: span.replica,
                start_time: span.start_time,
                duration_ns: span.duration_ns,
                outcome: span.outcome,
            })
            .collect();
        let next_cursor = more
            .then(|| traces.last())
            .flatten()
            .map(|last| Cursor::after(last.start_time, &last.trace_id.to_hex()));
        Ok(TraceSearchResponse {
            from,
            to,
            traces,
            next_cursor,
        })
    }

    /// One page of a retained server trace's safe spans, oldest first.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_404_NOT_FOUND` when no retained span of the trace
    /// is visible, the same for an id that never existed and one past
    /// retention; a validation error for a bad cursor; and the unavailable
    /// error when the read is refused for load, times out or fails.
    pub(crate) async fn detail(
        &self,
        state: &PlatformState,
        caller: &PlatformCaller,
        trace_id: TraceId,
        cursor: Option<&str>,
    ) -> Result<ServerTraceDetail, WyrdError> {
        let mut sql = format!(
            "SELECT {COLUMNS} FROM bifrost.traces.spans \
             WHERE trace_id = X'{}' AND start_time_unix_nano >= $1::timestamptz",
            trace_id.to_hex()
        );
        let mut params = vec![QueryParam::String(retained_since(Utc::now()).to_rfc3339())];
        let first_page = cursor.is_none();
        if let Some(cursor) = cursor {
            let cursor = Cursor::parse(cursor, 16)?;
            params.push(cursor.start_param());
            {
                let _ = write!(
                    sql,
                    " AND (start_time_unix_nano > $2::timestamptz OR \
                 (start_time_unix_nano = $2::timestamptz AND span_id > X'{}'))",
                    cursor.id
                );
            };
        }
        {
            let _ = write!(
                sql,
                " ORDER BY start_time_unix_nano, span_id LIMIT {}",
                TRACE_DETAIL_MAX_SPANS + 1
            );
        };
        let rows = self.read(state, caller, sql, params).await?;
        if rows.is_empty() && first_page {
            return Err(WyrdError::NotFound {
                message: "no retained server trace has this id".to_owned(),
                details: serde_json::json!({ "resource": "server_trace" }),
            });
        }
        let more = rows.len() > TRACE_DETAIL_MAX_SPANS as usize;
        let mut seen = HashSet::new();
        let spans: Vec<ServerSpan> = rows
            .into_iter()
            .take(TRACE_DETAIL_MAX_SPANS as usize)
            .filter(|span| seen.insert(span.span_id))
            .collect();
        let missing_parents = spans
            .iter()
            .filter_map(|span| span.parent_span_id)
            .filter(|parent| !seen.contains(parent))
            .count();
        let next_cursor = more
            .then(|| spans.last())
            .flatten()
            .map(|last| Cursor::after(last.start_time, &last.span_id.to_hex()));
        Ok(ServerTraceDetail {
            trace_id,
            coverage: TraceCoverage {
                missing_parents: u32::try_from(missing_parents).unwrap_or(u32::MAX),
                paged: more || !first_page,
            },
            spans,
            next_cursor,
        })
    }

    /// The plans Oracle selects for `request`'s search, explained through
    /// the same system-owner authority and query path as the search itself,
    /// on behalf of platform principal `principal`: one `logical_plan` and
    /// one `physical_plan` row of `plan_type` and `plan` text.
    ///
    /// # Errors
    /// Returns the search's validation errors, and the unavailable error
    /// when the read is refused, times out or fails.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn explain_search(
        &self,
        state: &PlatformState,
        principal: PrincipalId,
        request: &TraceSearchRequest,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        let search = SearchQuery::of(request, Utc::now())?;
        self.batches(
            state,
            Some(principal),
            format!("EXPLAIN {}", search.sql),
            search.params,
        )
        .await
    }

    /// Run one fixed statement under the system owner's span-table read
    /// authority and decode its rows.
    ///
    /// # Errors
    /// Returns the unavailable error when no permit is free, the authority
    /// cannot form, the read exceeds its deadline or fails.
    async fn read(
        &self,
        state: &PlatformState,
        caller: &PlatformCaller,
        sql: String,
        params: Vec<QueryParam>,
    ) -> Result<Vec<ServerSpan>, WyrdError> {
        let principal = caller.context.platform().map(|principal| principal.id);
        let batches = self.batches(state, principal, sql, params).await?;
        let mut rows = Vec::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                rows.extend(decode(batch, row));
            }
        }
        Ok(rows)
    }

    /// Run one fixed statement for `principal` under the system owner's
    /// span-table read authority and collect its batches.
    ///
    /// # Errors
    /// Returns the unavailable error when no permit is free, the authority
    /// cannot form, the read exceeds its deadline or fails.
    async fn batches(
        &self,
        state: &PlatformState,
        principal: Option<PrincipalId>,
        sql: String,
        params: Vec<QueryParam>,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        let _permit = self
            .permits
            .try_acquire()
            .map_err(|_| unavailable("busy"))?;
        let spans = TableRef::new(BifrostNamespace::Traces, "spans");
        let read = async {
            let authority = SystemReadAuthority::resolve(
                &state.bifrost,
                &state.postgres,
                DataTenantId::SYSTEM_OWNER,
                principal,
                std::slice::from_ref(&spans),
            )
            .await
            .map_err(|_| unavailable("authority"))?;
            Self::collect(state, authority, sql, params).await
        }
        .instrument(wyrd_telemetry::diagnostic_work());
        tokio::time::timeout(TRACE_READ_DEADLINE, read)
            .await
            .map_err(|_| unavailable("deadline"))?
    }

    /// Run one fixed statement under `authority` and collect its batches; an
    /// unregistered span table reads as no rows.
    ///
    /// # Errors
    /// Returns the unavailable error when the read is refused or fails.
    async fn collect(
        state: &PlatformState,
        authority: SystemReadAuthority,
        sql: String,
        params: Vec<QueryParam>,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        let query = AuthorizedQueryRunner::new(
            std::sync::Arc::clone(&state.bifrost),
            authority.into_context(),
            CancellationToken::new(),
        );
        let mut batches: Vec<RecordBatch> = Vec::new();
        let request = BifrostQueryRequest {
            sql,
            params,
            deadline_ms: i64::try_from(TRACE_READ_DEADLINE.as_millis()).ok(),
            profile: false,
            row_limit: None,
        };
        match query
            .run_with(request, |batch| {
                batches.push(batch);
                Ok(())
            })
            .await
        {
            Ok(_) => Ok(batches),
            Err(error) if error.code() == TABLE_NOT_FOUND => Ok(Vec::new()),
            Err(_) => Err(unavailable("query")),
        }
    }

    /// Run `request`'s search under `authority` instead of the one the
    /// production read resolves.
    ///
    /// # Errors
    /// Returns the search's validation errors, and the unavailable error when
    /// the read is refused or fails.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn search_under(
        state: &PlatformState,
        authority: SystemReadAuthority,
        request: &TraceSearchRequest,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        let search = SearchQuery::of(request, Utc::now())?;
        Self::collect(state, authority, search.sql, search.params).await
    }
}

/// Whether every row of a peer-submitted diagnostic frame `ipc` is inside the
/// closed projection: each decodes through [`DiagnosticPolicy`], carries the
/// current [`PROJECTION_VERSION`] marker and the bare [`DIAGNOSTIC_SCOPE`],
/// holds no trace state, status description, event, link, scope or resource
/// metadata, and fits [`RECORD_BYTES`].
///
/// The private peer ingress checks this before writing a frame under the
/// system owner, so a pod without Scribe cannot widen what diagnostics hold.
pub fn admits_diagnostic_frame(ipc: &[u8]) -> bool {
    let Ok(reader) = arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(ipc), None)
    else {
        return false;
    };
    reader.into_iter().all(|batch| {
        batch.is_ok_and(|batch| {
            (0..batch.num_rows()).all(|row| {
                let empty = |name: &str| {
                    batch.column_by_name(name).is_some_and(|column| {
                        column
                            .as_list_opt::<i32>()
                            .is_some_and(|list| list.is_null(row) || list.value_length(row) == 0)
                    })
                };
                let blank = |name: &str| {
                    text(&batch, name, row).is_ok_and(|v| v.unwrap_or_default().is_empty())
                };
                let marked = attribute_column(&batch, "attributes", row).is_ok_and(|attributes| {
                    attributes
                        .get(ATTR_PROJECTION_VERSION)
                        .and_then(Value::as_i64)
                        == Some(PROJECTION_VERSION)
                });
                let size: usize = batch
                    .columns()
                    .iter()
                    .map(|column| {
                        column
                            .slice(row, 1)
                            .to_data()
                            .get_slice_memory_size()
                            .unwrap_or(usize::MAX)
                    })
                    .fold(0, usize::saturating_add);
                decode(&batch, row).is_some()
                    && marked
                    && size <= RECORD_BYTES
                    && text(&batch, "scope_name", row)
                        .is_ok_and(|v| v.as_deref() == Some(DIAGNOSTIC_SCOPE))
                    && attribute_column(&batch, "scope_attributes", row).is_ok_and(|v| v.is_empty())
                    && [
                        "trace_state",
                        "status_message",
                        "scope_version",
                        "scope_schema_url",
                        "resource_schema_url",
                    ]
                    .into_iter()
                    .all(blank)
                    && ["events", "links", "resource_entity_refs"]
                        .into_iter()
                        .all(empty)
            })
        })
    })
}

/// One validated trace search: its statement, binds, order, page size and
/// served window.
struct SearchQuery {
    /// The statement, ending in its order and limit.
    sql: String,
    /// Its binds.
    params: Vec<QueryParam>,
    /// Whether it is slowest first, which pages no further.
    slowest: bool,
    /// The page size.
    limit: u32,
    /// The served window start, clamped to retention.
    from: DateTime<Utc>,
    /// The served window end.
    to: DateTime<Utc>,
}

impl SearchQuery {
    /// Validate `request` at `now` and build its statement.
    ///
    /// # Errors
    /// Returns a validation error for a bad window, cursor, limit, operation
    /// or replica, or a cursor on a slowest-first search.
    fn of(request: &TraceSearchRequest, now: DateTime<Utc>) -> Result<Self, WyrdError> {
        let invalid = |message: &str, field: &str| WyrdError::Validation {
            message: message.to_owned(),
            details: serde_json::json!({ "field": field }),
        };
        let to = request.to.unwrap_or(now).min(now);
        let from = request
            .from
            .unwrap_or(to - TimeDelta::minutes(TRACE_SEARCH_DEFAULT_MINUTES));
        if from >= to {
            return Err(invalid("from must be before to", "from"));
        }
        if to - from > TimeDelta::hours(TRACE_SEARCH_MAX_HOURS) {
            return Err(invalid("the range is longer than seven days", "from"));
        }
        let limit = request.limit.unwrap_or(TRACE_SEARCH_DEFAULT_LIMIT);
        if !(1..=TRACE_SEARCH_MAX_LIMIT).contains(&limit) {
            return Err(invalid("limit must be between 1 and 200", "limit"));
        }
        let from = from.max(retained_since(now));
        let slowest = request.order == Some(TraceOrder::Slowest);
        if slowest && request.cursor.is_some() {
            return Err(invalid("a slowest-first search has no cursor", "cursor"));
        }
        let order = if slowest {
            "duration_nano DESC, trace_id DESC"
        } else {
            "start_time_unix_nano DESC, trace_id DESC"
        };
        let (mut sql, mut params) = search_statement(request, from, to, slowest)?;
        if let Some(cursor) = &request.cursor {
            let cursor = Cursor::parse(cursor, 32)?;
            let start = cursor.start_param();
            params.push(start);
            let at = params.len();
            {
                let _ = write!(
                    sql,
                    " AND (start_time_unix_nano < ${at}::timestamptz OR \
                 (start_time_unix_nano = ${at}::timestamptz AND trace_id < X'{}'))",
                    cursor.id
                );
            };
        }
        // A newest-first page reads one row past the limit to know more follow.
        let _ = write!(
            sql,
            " ORDER BY {order} LIMIT {}",
            limit + u32::from(!slowest)
        );
        Ok(Self {
            sql,
            params,
            slowest,
            limit,
            from,
            to,
        })
    }
}

/// The representative-selection statement of a trace search over
/// `[from, to)`, ending in its `WHERE` clause, and its binds.
///
/// Each trace has one representative entry span, chosen before any order,
/// cursor and limit so no page repeats a trace. Newest first takes the newest
/// entry that passes the request's operation, replica, outcome and duration
/// filters. Slowest first takes the first entry retained in the window,
/// whatever its duration, and then filters it, so a trace is never ranked by
/// a later entry. A subsystem search reads the window's spans once: every
/// span of a trace counts toward its subsystem membership, while only
/// entries compete to represent it.
///
/// # Errors
/// Returns a validation error for an unregistered operation or a replica
/// outside the bounded label vocabulary.
fn search_statement(
    request: &TraceSearchRequest,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    slowest: bool,
) -> Result<(String, Vec<QueryParam>), WyrdError> {
    let invalid = |message: &str, field: &str| WyrdError::Validation {
        message: message.to_owned(),
        details: serde_json::json!({ "field": field }),
    };
    let mut params = vec![
        QueryParam::String(from.to_rfc3339()),
        QueryParam::String(to.to_rfc3339()),
    ];
    let mut filters = String::new();
    let mut bind = |sql: &mut String, clause: &str, param: QueryParam| {
        params.push(param);
        sql.push_str(&clause.replace('?', &format!("${}", params.len())));
    };
    if let Some(operation) = &request.operation {
        let operation = DiagnosticPolicy::operation(operation).ok_or_else(|| {
            invalid(
                "operation is not a registered server operation",
                "operation",
            )
        })?;
        bind(
            &mut filters,
            " AND name = ?",
            QueryParam::String(operation.name.to_owned()),
        );
    }
    if let Some(replica) = &request.replica {
        if !DiagnosticPolicy::bounded_label(replica) {
            return Err(invalid("replica is not a server replica id", "replica"));
        }
        bind(
            &mut filters,
            " AND service_instance_id = ?",
            QueryParam::String(replica.clone()),
        );
    }
    match request.outcome {
        Some(SpanOutcome::Error) => {
            let _ = write!(filters, " AND status_code = {STATUS_ERROR}");
        }
        Some(SpanOutcome::Ok) => {
            let _ = write!(
                filters,
                " AND (status_code IS NULL OR status_code <> {STATUS_ERROR})"
            );
        }
        None => {}
    }
    if let Some(min) = request.min_duration_ms {
        let nanos = i64::try_from(min).unwrap_or(i64::MAX / 1_000_000) * 1_000_000;
        bind(
            &mut filters,
            " AND duration_nano >= ?",
            QueryParam::Int(nanos),
        );
    }
    let entry = format!(
        "(parent_span_id IS NULL OR (flags & {REMOTE_PARENT_FLAGS}) = {REMOTE_PARENT_FLAGS})"
    );
    let (qualifies, rank, filters) = if slowest {
        (entry, "start_time_unix_nano, span_id", filters)
    } else {
        (
            entry + &filters,
            "start_time_unix_nano DESC, span_id DESC",
            String::new(),
        )
    };
    let window = "FROM bifrost.traces.spans \
         WHERE start_time_unix_nano >= $1::timestamptz \
         AND start_time_unix_nano < $2::timestamptz";
    let sql = match request.subsystem {
        None => format!(
            "SELECT {COLUMNS} FROM (SELECT {COLUMNS}, duration_nano, \
             row_number() OVER (PARTITION BY trace_id ORDER BY {rank}) AS position \
             {window} AND {qualifies}) WHERE position = 1{filters}"
        ),
        Some(subsystem) => {
            // Catalog names are static server constants, never caller text.
            // Any span of the trace in the window may be the subsystem's work:
            // a request's local Bifrost or Gateway spans sit under its HTTP root.
            let names: Vec<String> = OPERATIONS
                .iter()
                .filter(|operation| operation.subsystem == subsystem)
                .map(|operation| format!("'{}'", operation.name))
                .collect();
            format!(
                "SELECT {COLUMNS} FROM (SELECT {COLUMNS}, duration_nano, qualifies, \
                 bool_or(name IN ({names})) OVER (PARTITION BY trace_id) AS touches, \
                 row_number() OVER (PARTITION BY trace_id, qualifies ORDER BY {rank}) \
                 AS position \
                 FROM (SELECT {COLUMNS}, duration_nano, {qualifies} AS qualifies {window})) \
                 WHERE qualifies AND touches AND position = 1{filters}",
                names = names.join(", ")
            )
        }
    };
    Ok((sql, params))
}

/// The oldest start a platform read may see at `now`.
fn retained_since(now: DateTime<Utc>) -> DateTime<Utc> {
    now - TimeDelta::days(i64::from(RETENTION_DAYS))
}

/// Decode row `row` and revalidate it against [`DiagnosticPolicy`], or
/// `None` when any field is outside the closed projection.
fn decode(batch: &RecordBatch, row: usize) -> Option<ServerSpan> {
    let trace_id =
        TraceId::from_bytes(bytes(batch, "trace_id", row).ok()??.try_into().ok()?).ok()?;
    let span_id = SpanId::from_bytes(bytes(batch, "span_id", row).ok()??.try_into().ok()?).ok()?;
    let parent_span_id = match bytes(batch, "parent_span_id", row).ok()? {
        Some(parent) => Some(SpanId::from_bytes(parent.try_into().ok()?).ok()?),
        None => None,
    };
    let operation = DiagnosticPolicy::operation(&text(batch, "name", row).ok()??)?;
    if text(batch, "service_name", row).ok()?.as_deref() != Some(SERVER_SERVICE_NAME) {
        return None;
    }
    let attributes = attribute_column(batch, "attributes", row).ok()?;
    if !attributes
        .iter()
        .all(|(key, value)| DiagnosticPolicy::span_attribute(key, value))
    {
        return None;
    }
    let resource = attribute_column(batch, "resource_attributes", row).ok()?;
    if !resource
        .iter()
        .all(|(key, value)| DiagnosticPolicy::resource_attribute(key, value))
    {
        return None;
    }
    let label =
        |value: Option<String>| value.filter(|value| DiagnosticPolicy::bounded_label(value));
    let replica = label(text(batch, "service_instance_id", row).ok()?)?;
    let version = label(text(batch, "service_version", row).ok()?)?;
    let role =
        string(&resource, RESOURCE_ROLE).filter(|role| SERVER_ROLES.contains(&role.as_str()))?;
    let start_time = instant(batch, "start_time_unix_nano", row).ok()??;
    let end_time = instant(batch, "end_time_unix_nano", row).ok()??;
    let failed = int32(batch, "status_code", row).ok()? == Some(STATUS_ERROR);
    Some(ServerSpan {
        trace_id,
        span_id,
        parent_span_id,
        operation: operation.name.to_owned(),
        subsystem: operation.subsystem,
        start_time,
        end_time,
        duration_ns: (end_time - start_time)
            .num_nanoseconds()
            .unwrap_or(i64::MAX)
            .max(0),
        outcome: if failed {
            SpanOutcome::Error
        } else {
            SpanOutcome::Ok
        },
        error_code: string(&attributes, ATTR_ERROR_CODE),
        http_method: string(&attributes, ATTR_HTTP_METHOD),
        http_status_code: attributes.get(ATTR_HTTP_STATUS).and_then(Value::as_i64),
        replica,
        role,
        version,
    })
}

/// The string attribute `key` of `attributes`.
fn string(attributes: &Map<String, Value>, key: &str) -> Option<String> {
    attributes
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The one error every diagnostic read failure becomes; `cause` is a closed
/// word, never query text.
fn unavailable(cause: &'static str) -> WyrdError {
    WyrdError::PlatformTelemetryUnavailable {
        message: "platform server traces are unavailable; retry shortly".to_owned(),
        details: serde_json::json!({ "source": "traces", "cause": cause }),
    }
}

#[cfg(test)]
mod tests {
    //! The search statement's shape; its answers are pinned by the platform
    //! telemetry journeys against a real server.

    use chrono::{TimeDelta, Utc};
    use wyrd_spec::platform_telemetry::{Subsystem, TraceSearchRequest};

    use super::search_statement;

    /// Every search, a subsystem search included, reads the span table once:
    /// subsystem membership is computed over the same time-pruned input that
    /// selects each trace's entry, not by a second scan of the window.
    #[test]
    fn a_search_reads_the_span_window_once() {
        let to = Utc::now();
        let from = to - TimeDelta::days(7);
        for (subsystem, slowest) in [
            (None, false),
            (None, true),
            (Some(Subsystem::Bifrost), false),
            (Some(Subsystem::Gateway), true),
            (Some(Subsystem::Verification), true),
        ] {
            let request = TraceSearchRequest {
                subsystem,
                operation: Some("request".to_owned()),
                replica: Some("wyrd-0".to_owned()),
                min_duration_ms: Some(5),
                ..TraceSearchRequest::default()
            };
            let (sql, params) =
                search_statement(&request, from, to, slowest).expect("a valid search");
            assert_eq!(
                sql.matches("bifrost.traces.spans").count(),
                1,
                "{subsystem:?}: {sql}"
            );
            assert_eq!(
                sql.matches("start_time_unix_nano >= $1").count(),
                1,
                "{sql}"
            );
            assert_eq!(
                params.len(),
                5,
                "window, operation, replica and duration binds"
            );
        }
    }
}
