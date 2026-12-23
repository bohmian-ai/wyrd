//! The Bifrost statements behind every Observe, Trace detail and Home Services
//! read, and their page cursors.
//!
//! [`ObserveSql`] owns one signal's range and checked structured filters:
//! every population statement binds the range as `$1` and `$2`, then the
//! filters, then whatever the read adds. [`TraceSql`] owns the reads of one
//! trace, which no search range bounds. Lists read one row past the shown page
//! and continue strictly after its last row through an [`ObserveCursor`] bound
//! to the tenant and to the exact selection it was issued for.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use wyrd_spec::error::WyrdError;
use wyrd_spec::observe::{
    HOME_SERVICES_MAX, ObserveFilter, ObserveMetricAggregation, ObserveMetricIdentity,
    ObserveSignalKind, ObserveSortDirection, ObserveTraceSortField,
};
use wyrd_spec::vala::api::QueryParam;

use crate::query::executions::NAMED_OPERATIONS_PREDICATE;
use crate::query::floor::{ColumnKind, PredicateSchema, compile_predicate, invalid_sql};
use crate::query::{
    Statement, bind_bool, bind_i64, bind_i64_list, bind_in_list, bind_str, bind_ts, validate_range,
};

/// Fully qualified name of the log table.
const LOGS: &str = "bifrost.logs.records";

/// Fully qualified name of the span table.
const SPANS: &str = "bifrost.traces.spans";

/// Fully qualified name of the metric point table.
const POINTS: &str = "bifrost.metrics.points";

/// Maximum cursor bytes accepted.
const MAX_CURSOR_BYTES: usize = 8 * 1024;

/// Longest attribute key a facet or grouping key may name, in bytes.
const MAX_ATTRIBUTE_KEY_BYTES: usize = 256;

/// Recent failing spans the Overview shows.
pub(super) const FAILURE_ROWS: u32 = 20;

/// Values one Overview selector offers.
pub(super) const SELECTOR_ROWS: u32 = 200;

/// Groups a grouped metric selection reads: one past the most it plots.
pub(super) const GROUP_ROWS: u32 = 21;

/// Displayed severity: the upper-cased text, or `UNSET` when none was
/// recorded. Filtering, faceting and the timeline share it.
const SEVERITY: &str = "coalesce(nullif(upper(severity_text), ''), 'UNSET')";

/// Summary columns of one log record.
const LOG_SUMMARY: &str = "encode(wyrd_row_id, 'hex') AS row_hex, time_unix_nano, severity_text, \
     severity_number, service_name, \
     CASE WHEN trace_id IS NOT NULL THEN encode(trace_id, 'hex') END AS trace_hex, \
     CASE WHEN span_id IS NOT NULL THEN encode(span_id, 'hex') END AS span_hex";

/// Summary columns of one span. Identities project under their own aliases so
/// ordering and paging keep comparing the native binary columns.
const SPAN_SUMMARY: &str = "encode(trace_id, 'hex') AS trace_hex, \
     encode(span_id, 'hex') AS span_hex, \
     CASE WHEN parent_span_id IS NOT NULL THEN encode(parent_span_id, 'hex') END AS parent_hex, \
     name, service_name, kind, coalesce(status_code, 0) AS status_code, status_message, \
     start_time_unix_nano, duration_nano, gen_ai_operation_name";

/// Columns the Trace detail views read beyond [`SPAN_SUMMARY`].
const WATERFALL: &str = "end_time_unix_nano, gen_ai_request_model, http_request_method, \
     attributes ->> 'db.system' AS db_system";

/// Root span first, then the earliest, for a trace's name and Service.
const ROOT_ORDER: &str = "CASE WHEN s.parent_span_id IS NULL THEN 0 ELSE 1 END, \
     s.start_time_unix_nano, s.span_id";

/// Exact whole-trace duration in integer nanoseconds.
const TRACE_DURATION: &str = "CAST(max(s.end_time_unix_nano) AS BIGINT) \
     - CAST(min(s.start_time_unix_nano) AS BIGINT)";

/// Recorded number of a gauge or sum point.
const SCALAR: &str = "coalesce(double_value, CAST(int_value AS DOUBLE))";

/// Lowest and highest metric identity of each aggregated row.
const IDENTITY_BOUNDS: &str = "min(metric_type) AS type_low, max(metric_type) AS type_high, \
     min(unit) AS unit_low, max(unit) AS unit_high, \
     min(coalesce(aggregation_temporality, -1)) AS temporality_low, \
     max(coalesce(aggregation_temporality, -1)) AS temporality_high, \
     min(CASE WHEN is_monotonic IS NULL THEN -1 WHEN is_monotonic THEN 1 ELSE 0 END) AS monotonic_low, \
     max(CASE WHEN is_monotonic IS NULL THEN -1 WHEN is_monotonic THEN 1 ELSE 0 END) AS monotonic_high";

/// [`IDENTITY_BOUNDS`] widened to the whole aggregated population, before any
/// row limit applies, so one row proves whether one identity produced it.
const POPULATION_IDENTITY: &str = "min(type_low) OVER () AS type_low, \
     max(type_high) OVER () AS type_high, \
     min(unit_low) OVER () AS unit_low, max(unit_high) OVER () AS unit_high, \
     min(temporality_low) OVER () AS temporality_low, \
     max(temporality_high) OVER () AS temporality_high, \
     min(monotonic_low) OVER () AS monotonic_low, \
     max(monotonic_high) OVER () AS monotonic_high";

/// A validation refusal naming the request `field` at fault.
pub(crate) fn invalid(field: &str, message: impl Into<String>) -> WyrdError {
    WyrdError::Validation {
        message: message.into(),
        details: serde_json::json!({ "field": field }),
    }
}

/// Validate a hex identity of exactly `bytes` bytes (16 for trace and row
/// IDs, 8 for span IDs) and return it in lowercase.
///
/// # Errors
/// Returns [`WyrdError::Validation`] naming `field` when `hex` is malformed.
pub(super) fn validate_hex_id(field: &str, hex: &str, bytes: usize) -> Result<String, WyrdError> {
    let lower = hex.trim().to_ascii_lowercase();
    if lower.len() != bytes * 2 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid(
            field,
            format!("{field} must be {} hex characters", bytes * 2),
        ));
    }
    Ok(lower)
}

/// Predicate column schema for `bifrost.traces.spans`.
fn spans_schema() -> PredicateSchema {
    PredicateSchema::new([
        ("trace_id", ColumnKind::Text),
        ("span_id", ColumnKind::Text),
        ("parent_span_id", ColumnKind::Text),
        ("name", ColumnKind::Text),
        ("kind", ColumnKind::Number),
        ("start_time_unix_nano", ColumnKind::Timestamp),
        ("end_time_unix_nano", ColumnKind::Timestamp),
        ("duration_nano", ColumnKind::Number),
        ("status_code", ColumnKind::Number),
        ("status_message", ColumnKind::Text),
        ("service_name", ColumnKind::Text),
        ("service_version", ColumnKind::Text),
        ("deployment_environment", ColumnKind::Text),
        ("gen_ai_operation_name", ColumnKind::Text),
        ("gen_ai_provider_name", ColumnKind::Text),
        ("gen_ai_request_model", ColumnKind::Text),
        ("gen_ai_conversation_id", ColumnKind::Text),
        ("gen_ai_usage_input_tokens", ColumnKind::Number),
        ("gen_ai_usage_output_tokens", ColumnKind::Number),
        ("http_request_method", ColumnKind::Text),
        ("http_route", ColumnKind::Text),
        ("http_response_status_code", ColumnKind::Number),
        ("url_full", ColumnKind::Text),
        ("url_path", ColumnKind::Text),
        ("exception_type", ColumnKind::Text),
        ("exception_message", ColumnKind::Text),
        ("is_exception", ColumnKind::Bool),
        ("scope_name", ColumnKind::Text),
        ("run_id", ColumnKind::Text),
        ("subject_card_uid", ColumnKind::Text),
        ("workload_card_uid", ColumnKind::Text),
        ("attributes", ColumnKind::Variant),
        ("resource_attributes", ColumnKind::Variant),
        ("scope_attributes", ColumnKind::Variant),
    ])
}

/// Predicate column schema for `bifrost.logs.records`.
fn logs_schema() -> PredicateSchema {
    PredicateSchema::new([
        ("time_unix_nano", ColumnKind::Timestamp),
        ("observed_time_unix_nano", ColumnKind::Timestamp),
        ("severity_number", ColumnKind::Number),
        ("severity_text", ColumnKind::Text),
        ("event_name", ColumnKind::Text),
        ("body", ColumnKind::Variant),
        ("trace_id", ColumnKind::Text),
        ("span_id", ColumnKind::Text),
        ("service_name", ColumnKind::Text),
        ("service_version", ColumnKind::Text),
        ("deployment_environment", ColumnKind::Text),
        ("scope_name", ColumnKind::Text),
        ("exception_type", ColumnKind::Text),
        ("run_id", ColumnKind::Text),
        ("subject_card_uid", ColumnKind::Text),
        ("workload_card_uid", ColumnKind::Text),
        ("attributes", ColumnKind::Variant),
        ("resource_attributes", ColumnKind::Variant),
        ("scope_attributes", ColumnKind::Variant),
    ])
}

/// Predicate column schema for `bifrost.metrics.points`.
fn metrics_schema() -> PredicateSchema {
    PredicateSchema::new([
        ("metric_name", ColumnKind::Text),
        ("metric_type", ColumnKind::Text),
        ("unit", ColumnKind::Text),
        ("time_unix_nano", ColumnKind::Timestamp),
        ("double_value", ColumnKind::Number),
        ("int_value", ColumnKind::Number),
        ("service_name", ColumnKind::Text),
        ("service_version", ColumnKind::Text),
        ("deployment_environment", ColumnKind::Text),
        ("attributes", ColumnKind::Variant),
        ("resource_attributes", ColumnKind::Variant),
    ])
}

/// Structured filters checked for one signal, in the one form both SQL and
/// cursor fingerprints use: aliases resolved, lists sorted and deduplicated,
/// identities lowercase and the predicate compiled.
///
/// Every supplied value is checked whatever the signal. A field the signal has
/// no column for is then dropped, so it neither constrains nor fingerprints.
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct ObserveSelection {
    /// Service names.
    services: Vec<String>,
    /// Deployment environments.
    environments: Vec<String>,
    /// OTel status codes.
    statuses: Vec<i64>,
    /// Displayed severities.
    severities: Vec<String>,
    /// Span operation names.
    operations: Vec<String>,
    /// OTel span kinds.
    span_kinds: Vec<i64>,
    /// GenAI request models.
    gen_ai_models: Vec<String>,
    /// HTTP request methods.
    http_methods: Vec<String>,
    /// Exact trace identity.
    trace_id: Option<String>,
    /// Exact span identity.
    span_id: Option<String>,
    /// Shortest duration, in nanoseconds.
    min_duration_nano: Option<i64>,
    /// Longest duration, in nanoseconds.
    max_duration_nano: Option<i64>,
    /// Compiled predicate, empty when none was given.
    predicate: String,
}

impl ObserveSelection {
    /// Check every supplied value of `filter` for `signal`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for an unknown status or kind, a blank
    /// severity, a malformed identity, a negative, overflowing or inverted
    /// duration, or an identity filter on metrics, which record none, and
    /// `WYRD_VALA_400_QUERY_INVALID_SQL` when `where_sql` does not compile.
    pub(crate) fn parse(
        signal: ObserveSignalKind,
        filter: &ObserveFilter,
    ) -> Result<Self, WyrdError> {
        let statuses = codes(&filter.statuses, "statuses", |text| match text {
            "UNSET" | "0" => Some(0),
            "OK" | "1" => Some(1),
            "ERROR" | "2" => Some(2),
            _ => None,
        })?;
        let span_kinds = codes(&filter.span_kinds, "span_kinds", |text| match text {
            "INTERNAL" | "1" => Some(1),
            "SERVER" | "2" => Some(2),
            "CLIENT" | "3" => Some(3),
            "PRODUCER" | "4" => Some(4),
            "CONSUMER" | "5" => Some(5),
            _ => None,
        })?;
        if filter.severities.iter().any(|text| text.trim().is_empty()) {
            return Err(invalid("severities", "a severity must not be blank"));
        }
        let severities = distinct(
            filter
                .severities
                .iter()
                .map(|text| text.to_ascii_uppercase()),
        );
        let trace_id = filter
            .trace_id
            .as_deref()
            .map(|hex| validate_hex_id("trace_id", hex, 16))
            .transpose()?;
        let span_id = filter
            .span_id
            .as_deref()
            .map(|hex| validate_hex_id("span_id", hex, 8))
            .transpose()?;
        let min_duration_nano = duration_nano("min_duration_ms", filter.min_duration_ms)?;
        let max_duration_nano = duration_nano("max_duration_ms", filter.max_duration_ms)?;
        if let (Some(min), Some(max)) = (min_duration_nano, max_duration_nano)
            && min > max
        {
            return Err(invalid(
                "min_duration_ms",
                "`min_duration_ms` must not exceed `max_duration_ms`",
            ));
        }
        let schema = match signal {
            ObserveSignalKind::Logs => logs_schema(),
            ObserveSignalKind::Traces | ObserveSignalKind::Spans => spans_schema(),
            ObserveSignalKind::Metrics => metrics_schema(),
        };
        let common = Self {
            services: distinct(filter.services.iter().cloned()),
            environments: distinct(filter.environments.iter().cloned()),
            predicate: filter
                .where_sql
                .as_deref()
                .map(|sql| compile_predicate(sql, &schema))
                .transpose()?
                .unwrap_or_default(),
            ..Self::default()
        };
        match signal {
            ObserveSignalKind::Logs => Ok(Self {
                severities,
                trace_id,
                span_id,
                ..common
            }),
            ObserveSignalKind::Traces | ObserveSignalKind::Spans => Ok(Self {
                statuses,
                operations: distinct(filter.operations.iter().cloned()),
                span_kinds,
                gen_ai_models: distinct(filter.gen_ai_models.iter().cloned()),
                http_methods: distinct(filter.http_methods.iter().cloned()),
                trace_id,
                span_id,
                min_duration_nano,
                max_duration_nano,
                ..common
            }),
            ObserveSignalKind::Metrics => {
                if trace_id.is_some() || span_id.is_some() {
                    return Err(invalid(
                        if trace_id.is_some() {
                            "trace_id"
                        } else {
                            "span_id"
                        },
                        "metric points record no trace or span identity",
                    ));
                }
                Ok(common)
            }
        }
    }

    /// This selection without facet `field`'s own structured values, which
    /// keeps a facet's other choices visible. The predicate always stays.
    fn without(mut self, field: &str) -> Self {
        match field {
            "service_name" => self.services.clear(),
            "deployment_environment" => self.environments.clear(),
            "severity_text" => self.severities.clear(),
            "status_code" => self.statuses.clear(),
            "name" => self.operations.clear(),
            "kind" => self.span_kinds.clear(),
            "gen_ai_request_model" => self.gen_ai_models.clear(),
            "http_request_method" => self.http_methods.clear(),
            _ => {}
        }
        self
    }

    /// Bind this selection onto `params` and return its conjuncts.
    fn build_observe_where(&self, params: &mut Vec<QueryParam>) -> Vec<String> {
        let mut clauses = Vec::new();
        for (column, values) in [
            ("service_name", &self.services),
            ("deployment_environment", &self.environments),
            (SEVERITY, &self.severities),
            ("name", &self.operations),
            ("gen_ai_request_model", &self.gen_ai_models),
            ("http_request_method", &self.http_methods),
        ] {
            if !values.is_empty() {
                clauses.push(format!("{column} IN ({})", bind_in_list(params, values)));
            }
        }
        if !self.statuses.is_empty() {
            let listed = format!("status_code IN ({})", bind_i64_list(params, &self.statuses));
            // A span that recorded no status reads as UNSET everywhere.
            clauses.push(if self.statuses.contains(&0) {
                format!("({listed} OR status_code IS NULL)")
            } else {
                listed
            });
        }
        if !self.span_kinds.is_empty() {
            clauses.push(format!(
                "kind IN ({})",
                bind_i64_list(params, &self.span_kinds)
            ));
        }
        if let Some(min) = self.min_duration_nano {
            clauses.push(format!("duration_nano >= {}", bind_i64(params, min)));
        }
        if let Some(max) = self.max_duration_nano {
            clauses.push(format!("duration_nano <= {}", bind_i64(params, max)));
        }
        if let Some(hex) = &self.trace_id {
            clauses.push(format!("trace_id = {}", bind_hex(params, hex)));
        }
        if let Some(hex) = &self.span_id {
            clauses.push(format!("span_id = {}", bind_hex(params, hex)));
        }
        if !self.predicate.is_empty() {
            clauses.push(format!("({})", self.predicate));
        }
        clauses
    }
}

/// `values` sorted, each once.
fn distinct(values: impl Iterator<Item = String>) -> Vec<String> {
    values.collect::<BTreeSet<_>>().into_iter().collect()
}

/// Resolve each of `values` through `code`, sorted and each once.
///
/// # Errors
/// Returns [`WyrdError::Validation`] naming `field` for the first unknown value.
fn codes(
    values: &[String],
    field: &str,
    code: impl Fn(&str) -> Option<i64>,
) -> Result<Vec<i64>, WyrdError> {
    values
        .iter()
        .map(|value| {
            code(value.trim().to_ascii_uppercase().as_str())
                .ok_or_else(|| invalid(field, format!("`{value}` is not an accepted value")))
        })
        .collect::<Result<BTreeSet<_>, _>>()
        .map(|codes| codes.into_iter().collect())
}

/// Convert a duration bound from milliseconds to nanoseconds.
///
/// # Errors
/// Returns [`WyrdError::Validation`] naming `field` for a negative bound or
/// one outside 64-bit nanoseconds.
fn duration_nano(field: &str, ms: Option<i64>) -> Result<Option<i64>, WyrdError> {
    ms.map(|ms| {
        ms.checked_mul(1_000_000)
            .filter(|nano| *nano >= 0)
            .ok_or_else(|| invalid(field, format!("`{field}` is outside the supported range")))
    })
    .transpose()
}

/// Bind a hex identity as the native binary value it names.
fn bind_hex(params: &mut Vec<QueryParam>, hex: &str) -> String {
    format!("decode({}, 'hex')", bind_str(params, hex))
}

/// A single-quoted SQL string literal of `text`.
fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A `LIKE` pattern matching `needle` anywhere, with its wildcards literal.
fn containing(needle: &str) -> String {
    let escaped = needle
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

/// The Variant column and key a dotted attribute field names, such as
/// `attributes.http.method`.
fn attribute_path(field: &str) -> Option<(&'static str, &str)> {
    ["attributes", "resource_attributes"]
        .into_iter()
        .find_map(|column| {
            let key = field.strip_prefix(column)?.strip_prefix('.')?;
            (!key.is_empty() && key.len() <= MAX_ATTRIBUTE_KEY_BYTES).then_some((column, key))
        })
}

/// The SQL expression reading facet `field` of `signal` as text: a listed
/// column, or a Variant key such as `attributes.http.method`.
///
/// # Errors
/// Returns `WYRD_VALA_400_QUERY_INVALID_SQL` when the field is not eligible.
pub(super) fn facet_sql_expr(signal: ObserveSignalKind, field: &str) -> Result<String, WyrdError> {
    let allowed: &[&str] = match signal {
        ObserveSignalKind::Logs => &[
            "service_name",
            "deployment_environment",
            "severity_text",
            "scope_name",
            "event_name",
            "exception_type",
        ],
        ObserveSignalKind::Traces | ObserveSignalKind::Spans => &[
            "service_name",
            "deployment_environment",
            "status_code",
            "name",
            "kind",
            "gen_ai_operation_name",
            "gen_ai_provider_name",
            "gen_ai_request_model",
            "http_request_method",
            "http_route",
            "exception_type",
            "scope_name",
        ],
        ObserveSignalKind::Metrics => &[
            "metric_name",
            "metric_type",
            "service_name",
            "deployment_environment",
            "unit",
        ],
    };
    if allowed.contains(&field) {
        return Ok(match field {
            "severity_text" => SEVERITY.to_owned(),
            "status_code" => "CAST(coalesce(status_code, 0) AS VARCHAR)".to_owned(),
            _ => format!("CAST({field} AS VARCHAR)"),
        });
    }
    attribute_path(field)
        .map(|(column, key)| format!("{column} ->> {}", literal(key)))
        .ok_or_else(|| invalid_sql(format!("`{field}` is not an eligible facet field")))
}

/// Opaque continuation bound to its tenant, its exact selection and the last
/// shown row. It grants nothing: each page is authorized anew.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ObserveCursor {
    /// Tenant UUID.
    pub(super) t: String,
    /// Fingerprint of the read's selection and order.
    pub(super) ctx: String,
    /// Primary sort key: nanoseconds, or a facet's count.
    pub(super) k1: i64,
    /// Tie-breaker: the row, trace or span identity, or a facet's value.
    pub(super) k2: String,
    /// Span identity when `k2` is its trace's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) k3: Option<String>,
}

impl ObserveCursor {
    /// Encode as URL-safe base64 JSON.
    ///
    /// # Errors
    /// Returns [`WyrdError::Internal`] when serialization fails.
    pub(super) fn encode(&self) -> Result<String, WyrdError> {
        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(encoded(self)?))
    }

    /// Decode `raw` and require that it continues `(tenant, ctx)`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] when malformed or issued for another
    /// tenant, selection or order.
    pub(super) fn decode(raw: &str, tenant: &str, ctx: &str) -> Result<Self, WyrdError> {
        let malformed = || invalid("cursor", "invalid pagination cursor");
        if raw.is_empty() || raw.len() > MAX_CURSOR_BYTES {
            return Err(malformed());
        }
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(raw)
            .map_err(|_| malformed())?;
        let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| malformed())?;
        if cursor.t != tenant || cursor.ctx != ctx {
            return Err(invalid(
                "cursor",
                "cursor does not match the current query context",
            ));
        }
        Ok(cursor)
    }

    /// Bind the primary key as a timestamp.
    fn bind_instant(&self, params: &mut Vec<QueryParam>) -> String {
        format!(
            "{}::timestamptz",
            bind_ts(params, DateTime::from_timestamp_nanos(self.k1))
        )
    }

    /// Bind the tie-breaker as a native identity of `bytes` bytes.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] when it is not such an identity.
    fn bind_id(&self, params: &mut Vec<QueryParam>, bytes: usize) -> Result<String, WyrdError> {
        Ok(bind_hex(
            params,
            &validate_hex_id("cursor", &self.k2, bytes)?,
        ))
    }
}

/// Serialize an internal value to JSON bytes.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when serialization fails.
fn encoded(value: &impl Serialize) -> Result<Vec<u8>, WyrdError> {
    serde_json::to_vec(value).map_err(|error| WyrdError::Internal {
        message: format!("failed to encode a pagination cursor: {error}"),
        details: serde_json::json!({}),
    })
}

/// Stable digest of everything a cursor must agree with.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when serialization fails.
fn fingerprint(selection: &impl Serialize) -> Result<String, WyrdError> {
    use sha2::{Digest as _, Sha256};
    Ok(hex::encode(&Sha256::digest(encoded(selection)?)[..16]))
}

/// The SQL ordering keyword and strict continuation comparison of `direction`.
const fn ordering(direction: ObserveSortDirection) -> (&'static str, &'static str) {
    match direction {
        ObserveSortDirection::Asc => ("ASC", ">"),
        ObserveSortDirection::Desc => ("DESC", "<"),
    }
}

/// The rows strictly past `keys` in lexicographic `compare` order.
fn continuation(compare: &str, keys: &[(&str, String)]) -> String {
    let alternatives = keys
        .iter()
        .enumerate()
        .map(|(index, (column, bound))| {
            let mut ties = String::new();
            for (tie_column, tie_bound) in &keys[..index] {
                let _ = write!(ties, "{tie_column} = {tie_bound} AND ");
            }
            format!("({ties}{column} {compare} {bound})")
        })
        .collect::<Vec<_>>();
    format!("({})", alternatives.join(" OR "))
}

/// Which observed values an Overview selector lists.
#[derive(Debug, Clone, Copy)]
pub(super) enum OverviewSelector {
    /// Service names.
    Service,
    /// Deployment environments.
    Environment,
}

/// Compute only the aggregate `aggregation` names over `value`.
fn aggregate(aggregation: ObserveMetricAggregation, value: &str) -> String {
    match aggregation {
        ObserveMetricAggregation::Avg => format!("avg({value})"),
        ObserveMetricAggregation::Sum => format!("sum({value})"),
        ObserveMetricAggregation::Min => format!("min({value})"),
        ObserveMetricAggregation::Max => format!("max({value})"),
        ObserveMetricAggregation::P50 => format!("approx_percentile_cont({value}, 0.50)"),
        ObserveMetricAggregation::P95 => format!("approx_percentile_cont({value}, 0.95)"),
        ObserveMetricAggregation::P99 => format!("approx_percentile_cont({value}, 0.99)"),
    }
}

/// The wire spelling of a recorded OTel temporality code.
pub(super) const fn temporality_label(code: i64) -> Option<&'static str> {
    match code {
        0 => Some("unspecified"),
        1 => Some("delta"),
        2 => Some("cumulative"),
        _ => None,
    }
}

/// The recorded OTel code of a temporality spelling or numeric alias.
fn temporality_code(text: &str) -> Option<i64> {
    match text.to_ascii_uppercase().as_str() {
        "UNSPECIFIED" | "0" => Some(0),
        "DELTA" | "1" => Some(1),
        "CUMULATIVE" | "2" => Some(2),
        _ => None,
    }
}

/// The metric population a read selects.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) enum MetricTarget {
    /// Every metric.
    Any,
    /// One name, whose points must all share one identity.
    Named(String),
    /// One exact measurement identity, in normalized form.
    Exact(ObserveMetricIdentity),
}

impl MetricTarget {
    /// Resolve the requested name and identity, normalizing the temporality
    /// and treating a blank unit as none.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a blank name, a name the identity
    /// contradicts, or an unknown metric type or temporality.
    pub(crate) fn resolve(
        name: Option<&str>,
        identity: Option<&ObserveMetricIdentity>,
    ) -> Result<Self, WyrdError> {
        if name.is_some_and(|name| name.trim().is_empty()) {
            return Err(invalid("metric_name", "`metric_name` must not be blank"));
        }
        let Some(identity) = identity else {
            return Ok(name.map_or(Self::Any, |name| Self::Named(name.to_owned())));
        };
        if identity.metric_name.trim().is_empty()
            || name.is_some_and(|name| name != identity.metric_name)
        {
            return Err(invalid(
                "identity.metric_name",
                "`identity.metric_name` must be the requested metric name",
            ));
        }
        if !matches!(
            identity.metric_type.as_str(),
            "gauge" | "sum" | "histogram" | "exponential_histogram" | "summary"
        ) {
            return Err(invalid(
                "identity.metric_type",
                format!("`{}` is not a metric type", identity.metric_type),
            ));
        }
        let temporality = identity
            .temporality
            .as_deref()
            .map(|text| {
                temporality_code(text)
                    .and_then(temporality_label)
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        invalid(
                            "identity.temporality",
                            format!("`{text}` is not an aggregation temporality"),
                        )
                    })
            })
            .transpose()?;
        Ok(Self::Exact(ObserveMetricIdentity {
            unit: identity.unit.clone().filter(|unit| !unit.is_empty()),
            temporality,
            ..identity.clone()
        }))
    }

    /// Bind this target onto `params` and return its conjuncts. An absent
    /// optional part of an exact identity matches only points without it.
    fn clauses(&self, params: &mut Vec<QueryParam>) -> Vec<String> {
        match self {
            Self::Any => Vec::new(),
            Self::Named(name) => vec![format!("metric_name = {}", bind_str(params, name))],
            Self::Exact(identity) => vec![
                format!("metric_name = {}", bind_str(params, &identity.metric_name)),
                format!("metric_type = {}", bind_str(params, &identity.metric_type)),
                format!(
                    "unit = {}",
                    bind_str(params, identity.unit.as_deref().unwrap_or_default())
                ),
                match identity.temporality.as_deref().and_then(temporality_code) {
                    Some(code) => {
                        format!("aggregation_temporality = {}", bind_i64(params, code))
                    }
                    None => "aggregation_temporality IS NULL".to_owned(),
                },
                match identity.is_monotonic {
                    Some(flag) => format!("is_monotonic = {}", bind_bool(params, flag)),
                    None => "is_monotonic IS NULL".to_owned(),
                },
            ],
        }
    }
}

/// One group's exact recorded values, one per grouping key in request order.
/// `None` is SQL null.
pub(super) type GroupTuple = Vec<Option<String>>;

/// One validated metric grouping key.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GroupKey {
    /// Requested key name.
    pub(super) name: String,
    /// SQL expression reading the key as text.
    expression: String,
    /// Whether the text is JSON, which keeps `1`, `"1"` and `true` distinct
    /// for attributes; a column is plain text.
    json: bool,
}

impl GroupKey {
    /// Validate the ordered keys of a grouping.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a repeated key and
    /// `WYRD_VALA_400_QUERY_INVALID_SQL` for an ineligible one.
    pub(crate) fn parse_all(names: &[String]) -> Result<Vec<Self>, WyrdError> {
        let mut seen = BTreeSet::new();
        names
            .iter()
            .map(|name| {
                let text = facet_sql_expr(ObserveSignalKind::Metrics, name)?;
                if !seen.insert(name) {
                    return Err(invalid("group_by", format!("`{name}` is grouped twice")));
                }
                let path = attribute_path(name);
                Ok(Self {
                    name: name.clone(),
                    json: path.is_some(),
                    expression: path.map_or(text, |(column, key)| {
                        format!(
                            "nullif(to_json(variant_get({column}, {})), 'null')",
                            literal(key)
                        )
                    }),
                })
            })
            .collect()
    }

    /// The typed value of one recorded group text. A container, or a number
    /// outside the scalar parameter types, keeps its JSON text.
    ///
    /// # Errors
    /// Returns [`WyrdError::Internal`] when an attribute's text is not JSON.
    pub(super) fn value(&self, recorded: Option<&str>) -> Result<QueryParam, WyrdError> {
        let Some(text) = recorded else {
            return Ok(QueryParam::Null);
        };
        if !self.json {
            return Ok(QueryParam::String(text.to_owned()));
        }
        let value = serde_json::from_str::<Value>(text).map_err(|_| WyrdError::Internal {
            message: "a metric group value is not JSON".to_owned(),
            details: serde_json::json!({ "key": self.name }),
        })?;
        Ok(match value {
            Value::String(text) => QueryParam::String(text),
            Value::Bool(flag) => QueryParam::Bool(flag),
            Value::Number(number) => match (number.as_i64(), number.as_f64()) {
                (Some(int), _) => QueryParam::Int(int),
                (None, Some(float)) if number.is_f64() => QueryParam::Float(float),
                _ => QueryParam::String(text.to_owned()),
            },
            _ => QueryParam::String(text.to_owned()),
        })
    }
}

/// `keys` projected as `group_0`, `group_1`, …, each followed by a comma.
fn group_projection(keys: &[GroupKey]) -> String {
    let mut out = String::new();
    for (index, key) in keys.iter().enumerate() {
        let _ = write!(out, "{} AS group_{index}, ", key.expression);
    }
    out
}

/// `count` group column names, each followed by a comma.
fn group_names(count: usize) -> String {
    let mut out = String::new();
    for index in 0..count {
        let _ = write!(out, "group_{index}, ");
    }
    out
}

/// Require one of the `selected` tuples, comparing nulls as equal.
fn selected_groups(
    keys: &[GroupKey],
    selected: &[GroupTuple],
    params: &mut Vec<QueryParam>,
) -> Option<String> {
    if keys.is_empty() {
        return None;
    }
    let tuples = selected
        .iter()
        .map(|tuple| {
            let columns = keys
                .iter()
                .zip(tuple)
                .map(|(key, value)| {
                    params.push(value.clone().map_or(QueryParam::Null, QueryParam::String));
                    format!("{} IS NOT DISTINCT FROM ${}", key.expression, params.len())
                })
                .collect::<Vec<_>>();
            format!("({})", columns.join(" AND "))
        })
        .collect::<Vec<_>>();
    Some(format!("({})", tuples.join(" OR ")))
}

/// The statements over one signal's filtered population in one range.
pub(super) struct ObserveSql {
    /// Inclusive start.
    from: DateTime<Utc>,
    /// Exclusive end.
    to: DateTime<Utc>,
    /// Signal read.
    signal: ObserveSignalKind,
    /// Checked filters.
    selection: ObserveSelection,
}

impl ObserveSql {
    /// Statements over `signal` in `[from, to)` under `filter`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for an empty or inverted range and
    /// every refusal of [`ObserveSelection::parse`].
    pub(super) fn new(
        signal: ObserveSignalKind,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        filter: &ObserveFilter,
    ) -> Result<Self, WyrdError> {
        validate_range(from, to)?;
        Ok(Self {
            from,
            to,
            signal,
            selection: ObserveSelection::parse(signal, filter)?,
        })
    }

    /// The table and event-time column of this signal.
    const fn source(&self) -> (&'static str, &'static str) {
        match self.signal {
            ObserveSignalKind::Logs => (LOGS, "time_unix_nano"),
            ObserveSignalKind::Traces | ObserveSignalKind::Spans => (SPANS, "start_time_unix_nano"),
            ObserveSignalKind::Metrics => (POINTS, "time_unix_nano"),
        }
    }

    /// The range as `$1` and `$2`, then `selection`, with their conjunction.
    fn bind(&self, selection: &ObserveSelection) -> (Vec<QueryParam>, String) {
        let (_, time) = self.source();
        let mut params = Vec::new();
        let from = bind_ts(&mut params, self.from);
        let to = bind_ts(&mut params, self.to);
        let mut clauses = vec![format!(
            "{time} >= {from}::timestamptz AND {time} < {to}::timestamptz"
        )];
        clauses.extend(selection.build_observe_where(&mut params));
        (params, clauses.join(" AND "))
    }

    /// This read's filtered population.
    fn population(&self) -> (Vec<QueryParam>, String) {
        self.bind(&self.selection)
    }

    /// This read's filtered population within `target`.
    fn metric_population(&self, target: &MetricTarget) -> (Vec<QueryParam>, String) {
        let (mut params, mut population) = self.population();
        for clause in target.clauses(&mut params) {
            population.push_str(" AND ");
            population.push_str(&clause);
        }
        (params, population)
    }

    /// The bucket start expression over this signal's event time.
    fn bucket(&self, params: &mut Vec<QueryParam>, interval: &str) -> String {
        let (_, time) = self.source();
        format!(
            "date_bin({}::interval, {time}, $1::timestamptz)",
            bind_str(params, interval)
        )
    }

    /// Fingerprint binding a cursor to this selection and `detail`, the
    /// read's own order, limit or target.
    ///
    /// # Errors
    /// Returns [`WyrdError::Internal`] when serialization fails.
    pub(super) fn context(&self, read: &str, detail: impl Serialize) -> Result<String, WyrdError> {
        fingerprint(&(
            read,
            self.signal,
            self.from,
            self.to,
            &self.selection,
            detail,
        ))
    }

    /// Named operations and their errors per `interval` bucket.
    pub(super) fn operation_counts(&self, interval: &str) -> Statement {
        let (mut params, population) = self.population();
        let bucket = self.bucket(&mut params, interval);
        Statement::new(
            format!(
                "SELECT {bucket} AS at, count(*) AS operations, \
                        count(*) FILTER (WHERE status_code = 2) AS errors \
                 FROM {SPANS} WHERE {population} AND {NAMED_OPERATIONS_PREDICATE} \
                 GROUP BY 1 ORDER BY at"
            ),
            params,
        )
    }

    /// Named operations' approximate p50, p95 and p99 milliseconds per
    /// `interval` bucket.
    pub(super) fn operation_latency(&self, interval: &str) -> Statement {
        let (mut params, population) = self.population();
        let bucket = self.bucket(&mut params, interval);
        Statement::new(
            format!(
                "SELECT {bucket} AS at, \
                        approx_percentile_cont(duration_nano, 0.50) / 1000000.0 AS p50_ms, \
                        approx_percentile_cont(duration_nano, 0.95) / 1000000.0 AS p95_ms, \
                        approx_percentile_cont(duration_nano, 0.99) / 1000000.0 AS p99_ms \
                 FROM {SPANS} WHERE {population} AND {NAMED_OPERATIONS_PREDICATE} \
                 GROUP BY 1 ORDER BY at"
            ),
            params,
        )
    }

    /// Matching spans, their distinct traces and their errors.
    pub(super) fn span_totals(&self) -> Statement {
        let (params, population) = self.population();
        Statement::new(
            format!(
                "SELECT count(*) AS spans, count(DISTINCT trace_id) AS traces, \
                        count(*) FILTER (WHERE status_code = 2) AS errors \
                 FROM {SPANS} WHERE {population}"
            ),
            params,
        )
    }

    /// Matching logs and those at error severity or above.
    pub(super) fn log_totals(&self) -> Statement {
        let (params, population) = self.population();
        Statement::new(
            format!(
                "SELECT count(*) AS logs, \
                        count(*) FILTER (WHERE {SEVERITY} IN ('ERROR', 'FATAL') \
                                            OR severity_number >= 17) AS errors \
                 FROM {LOGS} WHERE {population}"
            ),
            params,
        )
    }

    /// Distinct nonempty Service names.
    pub(super) fn service_count(&self) -> Statement {
        let (params, population) = self.population();
        Statement::new(
            format!(
                "SELECT count(DISTINCT service_name) AS services FROM {SPANS} \
                 WHERE {population} AND service_name <> ''"
            ),
            params,
        )
    }

    /// The most failing, then busiest, Services by named operations.
    pub(super) fn ranked_services(&self) -> Statement {
        let (params, population) = self.population();
        Statement::new(
            format!(
                "SELECT service_name, count(*) AS operations, \
                        count(*) FILTER (WHERE status_code = 2) AS errors, \
                        approx_percentile_cont(duration_nano, 0.95) / 1000000.0 AS p95_ms \
                 FROM {SPANS} WHERE {population} AND {NAMED_OPERATIONS_PREDICATE} \
                 GROUP BY service_name \
                 ORDER BY errors DESC, operations DESC, service_name ASC \
                 LIMIT {HOME_SERVICES_MAX}"
            ),
            params,
        )
    }

    /// Named operations per `interval` bucket of each of `services`.
    pub(super) fn service_trends(&self, services: &[String], interval: &str) -> Statement {
        let (mut params, population) = self.population();
        let bucket = self.bucket(&mut params, interval);
        let services = bind_in_list(&mut params, services);
        Statement::new(
            format!(
                "SELECT service_name, {bucket} AS at, count(*) AS operations \
                 FROM {SPANS} WHERE {population} AND {NAMED_OPERATIONS_PREDICATE} \
                   AND service_name IN ({services}) \
                 GROUP BY 1, 2 ORDER BY service_name, at"
            ),
            params,
        )
    }

    /// The latest failing spans.
    pub(super) fn failures(&self) -> Statement {
        let (params, population) = self.population();
        Statement::new(
            format!(
                "SELECT {SPAN_SUMMARY} FROM {SPANS} WHERE {population} AND status_code = 2 \
                 ORDER BY start_time_unix_nano DESC, trace_id DESC, span_id DESC \
                 LIMIT {FAILURE_ROWS}"
            ),
            params,
        )
    }

    /// The observed nonempty values of `selector`, as `selected`.
    pub(super) fn selector(&self, selector: OverviewSelector) -> Statement {
        let column = match selector {
            OverviewSelector::Service => "service_name",
            OverviewSelector::Environment => "deployment_environment",
        };
        let (params, population) = self.population();
        Statement::new(
            format!(
                "SELECT DISTINCT {column} AS selected FROM {SPANS} \
                 WHERE {population} AND {column} <> '' \
                 ORDER BY selected ASC LIMIT {SELECTOR_ROWS}"
            ),
            params,
        )
    }

    /// `rows` logs by time in `direction`, after `after`. A structured body
    /// is left to [`Self::log`].
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a cursor position that is no log.
    pub(super) fn logs(
        &self,
        direction: ObserveSortDirection,
        after: Option<&ObserveCursor>,
        rows: u32,
    ) -> Result<Statement, WyrdError> {
        let (order, compare) = ordering(direction);
        let (mut params, mut population) = self.population();
        if let Some(cursor) = after {
            let at = cursor.bind_instant(&mut params);
            let id = cursor.bind_id(&mut params, 16)?;
            population = format!(
                "{population} AND {}",
                continuation(compare, &[("time_unix_nano", at), ("wyrd_row_id", id)])
            );
        }
        Ok(Statement::new(
            format!(
                "SELECT {LOG_SUMMARY}, body_text FROM {LOGS} WHERE {population} \
                 ORDER BY time_unix_nano {order}, wyrd_row_id {order} LIMIT {rows}"
            ),
            params,
        ))
    }

    /// Logs per `interval` bucket and displayed severity.
    pub(super) fn logs_timeline(&self, interval: &str) -> Statement {
        let (mut params, population) = self.population();
        let bucket = self.bucket(&mut params, interval);
        Statement::new(
            format!(
                "SELECT {bucket} AS at, {SEVERITY} AS severity, count(*) AS records \
                 FROM {LOGS} WHERE {population} GROUP BY 1, 2 ORDER BY at, severity"
            ),
            params,
        )
    }

    /// The one log recorded at exactly `at` as row `row_id`.
    pub(super) fn log(at: DateTime<Utc>, row_id: &str) -> Statement {
        let mut params = Vec::new();
        let at = bind_ts(&mut params, at);
        let id = bind_hex(&mut params, row_id);
        Statement::new(
            format!(
                "SELECT {LOG_SUMMARY}, coalesce(body_text, to_json(body)) AS body_text, \
                        to_json(attributes) AS attributes_json, \
                        to_json(resource_attributes) AS resource_attributes_json, \
                        scope_name, run_id, subject_card_uid \
                 FROM {LOGS} \
                 WHERE time_unix_nano = {at}::timestamptz AND wyrd_row_id = {id} LIMIT 1"
            ),
            params,
        )
    }

    /// The `qualifying` relation: each trace with a matching span, its
    /// matches and the first of them.
    fn qualifying(population: &str) -> String {
        format!(
            "WITH qualifying AS ( \
               SELECT trace_id, count(*) AS matching_spans, \
                      min(start_time_unix_nano) AS first_match \
               FROM {SPANS} WHERE {population} GROUP BY trace_id)"
        )
    }

    /// `rows` whole traces with a matching span, by `sort` in `direction`,
    /// after `after`. Spans outside the range count towards their trace.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a cursor position that is no trace.
    pub(super) fn traces(
        &self,
        sort: ObserveTraceSortField,
        direction: ObserveSortDirection,
        after: Option<&ObserveCursor>,
        rows: u32,
    ) -> Result<Statement, WyrdError> {
        let (order, compare) = ordering(direction);
        let (mut params, population) = self.population();
        let qualifying = Self::qualifying(&population);
        let column = match sort {
            ObserveTraceSortField::StartTime => "started_at",
            ObserveTraceSortField::Duration => "duration_nano",
        };
        let page = match after {
            None => String::new(),
            Some(cursor) => {
                let key = match sort {
                    ObserveTraceSortField::StartTime => cursor.bind_instant(&mut params),
                    ObserveTraceSortField::Duration => bind_i64(&mut params, cursor.k1),
                };
                let id = cursor.bind_id(&mut params, 16)?;
                format!(
                    " WHERE {}",
                    continuation(compare, &[(column, key), ("trace_id", id)])
                )
            }
        };
        Ok(Statement::new(
            format!(
                "{qualifying}, whole AS ( \
                   SELECT s.trace_id, q.matching_spans, \
                          min(s.start_time_unix_nano) AS started_at, \
                          max(s.end_time_unix_nano) AS ended_at, \
                          {TRACE_DURATION} AS duration_nano, \
                          count(*) AS spans, \
                          count(*) FILTER (WHERE s.status_code = 2) AS errors, \
                          first_value(s.name ORDER BY {ROOT_ORDER}) AS root_name, \
                          first_value(s.service_name ORDER BY {ROOT_ORDER}) AS root_service, \
                          array_agg(DISTINCT s.service_name) \
                            FILTER (WHERE s.service_name <> '') AS services \
                   FROM {SPANS} s JOIN qualifying q ON q.trace_id = s.trace_id \
                   GROUP BY s.trace_id, q.matching_spans) \
                 SELECT encode(trace_id, 'hex') AS trace_hex, matching_spans, started_at, \
                        ended_at, spans, errors, root_name, root_service, services \
                 FROM whole{page} \
                 ORDER BY {column} {order}, trace_id {order} LIMIT {rows}"
            ),
            params,
        ))
    }

    /// Matching spans and their errors per `interval` bucket.
    pub(super) fn span_buckets(&self, interval: &str) -> Statement {
        let (mut params, population) = self.population();
        let bucket = self.bucket(&mut params, interval);
        Statement::new(
            format!(
                "SELECT {bucket} AS at, count(*) AS spans, \
                        count(*) FILTER (WHERE status_code = 2) AS errors \
                 FROM {SPANS} WHERE {population} GROUP BY 1 ORDER BY at"
            ),
            params,
        )
    }

    /// Approximate whole-trace duration percentiles in milliseconds, each
    /// qualifying trace once: per `interval` bucket of its first match, and
    /// overall in the row whose `at` is null.
    pub(super) fn trace_durations(&self, interval: &str) -> Statement {
        let (mut params, population) = self.population();
        let interval = bind_str(&mut params, interval);
        let qualifying = Self::qualifying(&population);
        Statement::new(
            format!(
                "{qualifying}, durations AS ( \
                   SELECT s.trace_id, \
                          date_bin({interval}::interval, q.first_match, $1::timestamptz) AS at, \
                          {TRACE_DURATION} AS duration_nano \
                   FROM {SPANS} s JOIN qualifying q ON q.trace_id = s.trace_id \
                   GROUP BY s.trace_id, q.first_match) \
                 SELECT at, \
                        approx_percentile_cont(duration_nano, 0.50) / 1000000.0 AS p50_ms, \
                        approx_percentile_cont(duration_nano, 0.95) / 1000000.0 AS p95_ms, \
                        approx_percentile_cont(duration_nano, 0.99) / 1000000.0 AS p99_ms \
                 FROM durations GROUP BY GROUPING SETS ((at), ())"
            ),
            params,
        )
    }

    /// `rows` matching spans by `sort` in `direction`, after `after`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a cursor position that is no span.
    pub(super) fn spans(
        &self,
        sort: ObserveTraceSortField,
        direction: ObserveSortDirection,
        after: Option<&ObserveCursor>,
        rows: u32,
    ) -> Result<Statement, WyrdError> {
        let (order, compare) = ordering(direction);
        let (mut params, mut population) = self.population();
        let column = match sort {
            ObserveTraceSortField::StartTime => "start_time_unix_nano",
            ObserveTraceSortField::Duration => "duration_nano",
        };
        if let Some(cursor) = after {
            let key = match sort {
                ObserveTraceSortField::StartTime => cursor.bind_instant(&mut params),
                ObserveTraceSortField::Duration => bind_i64(&mut params, cursor.k1),
            };
            let trace = cursor.bind_id(&mut params, 16)?;
            let span = validate_hex_id("cursor", cursor.k3.as_deref().unwrap_or_default(), 8)?;
            let span = bind_hex(&mut params, &span);
            population = format!(
                "{population} AND {}",
                continuation(
                    compare,
                    &[(column, key), ("trace_id", trace), ("span_id", span)]
                )
            );
        }
        Ok(Statement::new(
            format!(
                "SELECT {SPAN_SUMMARY} FROM {SPANS} WHERE {population} \
                 ORDER BY {column} {order}, trace_id {order}, span_id {order} LIMIT {rows}"
            ),
            params,
        ))
    }

    /// Fingerprint of `field`'s facet cursor: its self-excluded selection,
    /// search and limit.
    ///
    /// # Errors
    /// Returns [`WyrdError::Internal`] when serialization fails.
    pub(super) fn facet_context(
        &self,
        field: &str,
        search: Option<&str>,
        limit: u32,
    ) -> Result<String, WyrdError> {
        fingerprint(&(
            "facet",
            self.signal,
            self.from,
            self.to,
            self.selection.clone().without(field),
            (field, search, limit, "frequency desc, value asc"),
        ))
    }

    /// `rows` nonempty values of `field`, most frequent first, after `after`.
    /// `field`'s own structured selection does not narrow its values.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_400_QUERY_INVALID_SQL` for an ineligible field.
    pub(super) fn facet(
        &self,
        field: &str,
        search: Option<&str>,
        after: Option<&ObserveCursor>,
        rows: u32,
    ) -> Result<Statement, WyrdError> {
        let expression = facet_sql_expr(self.signal, field)?;
        let (table, _) = self.source();
        let (mut params, mut population) = self.bind(&self.selection.clone().without(field));
        if let Some(needle) = search {
            let pattern = bind_str(&mut params, containing(needle));
            population = format!("{population} AND ({expression}) ILIKE {pattern}");
        }
        let page = after.map_or_else(String::new, |cursor| {
            let frequency = bind_i64(&mut params, cursor.k1);
            let value = bind_str(&mut params, &cursor.k2);
            format!(
                " WHERE frequency < {frequency} \
                   OR (frequency = {frequency} AND facet_value > {value})"
            )
        });
        Ok(Statement::new(
            format!(
                "SELECT facet_value, frequency FROM ( \
                   SELECT {expression} AS facet_value, count(*) AS frequency \
                   FROM {table} WHERE {population} AND ({expression}) <> '' \
                   GROUP BY 1) AS buckets{page} \
                 ORDER BY frequency DESC, facet_value ASC LIMIT {rows}"
            ),
            params,
        ))
    }

    /// The Variant attribute columns of this signal.
    pub(super) const fn attribute_columns(&self) -> &'static [&'static str] {
        match self.signal {
            ObserveSignalKind::Metrics => &["attributes", "resource_attributes"],
            _ => &["attributes", "resource_attributes", "scope_attributes"],
        }
    }

    /// Every attribute object in the population within `target`, for
    /// discovery to fold as it streams. A [`MetricTarget::Named`] read also
    /// carries `identity_count`; see [`Self::ambiguity`].
    pub(super) fn attributes(&self, target: &MetricTarget) -> Statement {
        let (table, _) = self.source();
        let (params, population) = self.metric_population(target);
        let (relation, count, join) = Self::ambiguity(target, &population);
        let columns = self.attribute_columns().join(", ");
        Statement::new(
            format!("{relation}SELECT {columns}{count} FROM {table}{join} WHERE {population}"),
            params,
        )
    }

    /// Metric identities, most points first, optionally with `search` in
    /// their name.
    pub(super) fn metric_names(&self, search: Option<&str>, rows: u32) -> Statement {
        let (mut params, mut population) = self.population();
        if let Some(needle) = search {
            let pattern = bind_str(&mut params, containing(needle));
            population = format!("{population} AND metric_name ILIKE {pattern}");
        }
        Statement::new(
            format!(
                "SELECT metric_name, metric_type, unit, aggregation_temporality, is_monotonic, \
                        count(*) AS point_count \
                 FROM {POINTS} WHERE {population} \
                 GROUP BY metric_name, metric_type, unit, aggregation_temporality, is_monotonic \
                 ORDER BY point_count DESC, metric_name, metric_type, unit, \
                          aggregation_temporality, is_monotonic \
                 LIMIT {rows}"
            ),
            params,
        )
    }

    /// The leading relation, projected column and join that put the distinct
    /// identities of a name-only `population`, counted up to two, on each of
    /// its rows. Every other target needs none.
    fn ambiguity(target: &MetricTarget, population: &str) -> (String, &'static str, &'static str) {
        if !matches!(target, MetricTarget::Named(_)) {
            return (String::new(), "", "");
        }
        (
            format!(
                "WITH identities AS ( \
                   SELECT DISTINCT metric_type, unit, aggregation_temporality, is_monotonic \
                   FROM {POINTS} WHERE {population} LIMIT 2), \
                 ambiguity AS (SELECT count(*) AS identity_count FROM identities) "
            ),
            ", identity_count",
            " CROSS JOIN ambiguity",
        )
    }

    /// `rows` recorded points of `target`, latest first, after `after`. A
    /// [`MetricTarget::Named`] read also carries `identity_count`; see
    /// [`Self::ambiguity`].
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a cursor position that is no point.
    pub(super) fn metric_points(
        &self,
        target: &MetricTarget,
        after: Option<&ObserveCursor>,
        rows: u32,
    ) -> Result<Statement, WyrdError> {
        let (mut params, population) = self.metric_population(target);
        let (relation, count, join) = Self::ambiguity(target, &population);
        let page = match after {
            None => String::new(),
            Some(cursor) => {
                let at = cursor.bind_instant(&mut params);
                let id = cursor.bind_id(&mut params, 16)?;
                format!(
                    " AND {}",
                    continuation("<", &[("time_unix_nano", at), ("wyrd_row_id", id)])
                )
            }
        };
        Ok(Statement::new(
            format!(
                "{relation}SELECT encode(wyrd_row_id, 'hex') AS row_hex, \
                        encode(series_id, 'hex') AS series_hex, time_unix_nano, metric_name, \
                        metric_type, unit, aggregation_temporality, is_monotonic, service_name, \
                        int_value, double_value, histogram_count, histogram_sum{count} \
                 FROM {POINTS}{join} WHERE {population}{page} \
                 ORDER BY time_unix_nano DESC, wyrd_row_id DESC LIMIT {rows}"
            ),
            params,
        ))
    }

    /// The most populated groups of `target` by `keys`, up to
    /// [`GROUP_ROWS`], each row carrying the identity bounds of the whole
    /// population, the groups past the limit included.
    pub(super) fn metric_groups(&self, target: &MetricTarget, keys: &[GroupKey]) -> Statement {
        let (params, population) = self.metric_population(target);
        let positions = (1..=keys.len())
            .map(|position| position.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let mut order = String::new();
        for index in 0..keys.len() {
            let _ = write!(order, ", group_{index} ASC");
        }
        Statement::new(
            format!(
                "WITH candidates AS ( \
                   SELECT {}count(*) AS population, {IDENTITY_BOUNDS} \
                   FROM {POINTS} WHERE {population} GROUP BY {positions}) \
                 SELECT {}population, {POPULATION_IDENTITY} FROM candidates \
                 ORDER BY population DESC{order} LIMIT {GROUP_ROWS}",
                group_projection(keys),
                group_names(keys.len()),
            ),
            params,
        )
    }

    /// The requested aggregate of `target`'s numbers per `interval` bucket
    /// and `selected` group, as `plotted`.
    ///
    /// A cumulative sum first becomes the difference from its series'
    /// previous point, whose first point is a baseline adding nothing; a
    /// falling monotonic sum restarted, so it adds its new value. A
    /// [`MetricTarget::Named`] read decides that per point and carries the
    /// identity bounds of its whole population; its kind is unknown until it
    /// runs, and a histogram has no number, so it plots only nulls.
    pub(super) fn metric_scalars(
        &self,
        target: &MetricTarget,
        keys: &[GroupKey],
        selected: &[GroupTuple],
        aggregation: ObserveMetricAggregation,
        interval: &str,
    ) -> Statement {
        let (mut params, mut population) = self.metric_population(target);
        let bucket = self.bucket(&mut params, interval);
        if let Some(groups) = selected_groups(keys, selected, &mut params) {
            population = format!("{population} AND {groups}");
        }
        let groups = group_names(keys.len());
        let named = matches!(target, MetricTarget::Named(_));
        let cumulative = named
            || matches!(target, MetricTarget::Exact(identity)
                if identity.temporality.as_deref() == Some("cumulative"));
        let (previous, value) = if cumulative {
            (
                format!(
                    ", metric_type, unit, aggregation_temporality, is_monotonic, \
                      lag({SCALAR}) OVER ( \
                        PARTITION BY metric_type, unit, aggregation_temporality, is_monotonic, \
                                     series_id \
                        ORDER BY time_unix_nano, wyrd_row_id) AS previous"
                ),
                "CASE WHEN aggregation_temporality = 2 THEN \
                   CASE WHEN previous IS NULL THEN NULL \
                        WHEN is_monotonic AND sampled < previous THEN sampled \
                        ELSE sampled - previous END \
                 ELSE sampled END",
            )
        } else {
            (String::new(), "sampled")
        };
        let plotted = aggregate(aggregation, value);
        let sql = if named {
            format!(
                "WITH identity AS ( \
                   SELECT {IDENTITY_BOUNDS} FROM {POINTS} WHERE {population} HAVING count(*) > 0), \
                 samples AS ( \
                   SELECT {bucket} AS at, {}{SCALAR} AS sampled{previous} \
                   FROM {POINTS} WHERE {population} AND metric_type != 'histogram'), \
                 plots AS ( \
                   SELECT at, {groups}{plotted} AS plotted FROM samples GROUP BY {groups}at) \
                 SELECT p.at, {groups}p.plotted, \
                        i.type_low, i.type_high, i.unit_low, i.unit_high, \
                        i.temporality_low, i.temporality_high, \
                        i.monotonic_low, i.monotonic_high \
                 FROM identity i LEFT JOIN plots p ON TRUE ORDER BY p.at",
                group_projection(keys),
            )
        } else {
            format!(
                "WITH samples AS ( \
                   SELECT {bucket} AS at, {}{SCALAR} AS sampled{previous} \
                   FROM {POINTS} WHERE {population}) \
                 SELECT at, {groups}{plotted} AS plotted \
                 FROM samples GROUP BY {groups}at ORDER BY at",
                group_projection(keys),
            )
        };
        Statement::new(sql, params)
    }

    /// `target`'s recorded histograms in the `selected` groups, each series
    /// in recorded order.
    pub(super) fn metric_histograms(
        &self,
        target: &MetricTarget,
        keys: &[GroupKey],
        selected: &[GroupTuple],
        interval: &str,
    ) -> Statement {
        let (mut params, mut population) = self.metric_population(target);
        let bucket = self.bucket(&mut params, interval);
        if let Some(groups) = selected_groups(keys, selected, &mut params) {
            population = format!("{population} AND {groups}");
        }
        Statement::new(
            format!(
                "SELECT {bucket} AS at, {}encode(series_id, 'hex') AS series_hex, \
                        explicit_bounds, bucket_counts, histogram_count, histogram_sum \
                 FROM {POINTS} WHERE {population} \
                 ORDER BY series_id, time_unix_nano, wyrd_row_id",
                group_projection(keys),
            ),
            params,
        )
    }
}

/// The statements over one trace's spans, which no search range bounds.
pub(super) struct TraceSql {
    /// Trace identity in lowercase hex.
    pub(super) trace_id: String,
    /// Window whose spans are highlighted.
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    /// Filters whose spans are highlighted.
    highlight: ObserveSelection,
}

impl TraceSql {
    /// Statements over trace `trace_id`, highlighting the spans `filter`
    /// matches between `from` and `to`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a malformed trace identity, a
    /// one-sided or inverted highlight window, and every refusal of
    /// [`ObserveSelection::parse`].
    pub(super) fn new(
        trace_id: &str,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
        filter: &ObserveFilter,
    ) -> Result<Self, WyrdError> {
        let window = match (from, to) {
            (None, None) => None,
            (Some(from), Some(to)) if from < to => Some((from, to)),
            _ => {
                return Err(invalid(
                    "highlight_from",
                    "`highlight_from` and `highlight_to` are given together, in order",
                ));
            }
        };
        Ok(Self {
            trace_id: validate_hex_id("trace_id", trace_id, 16)?,
            window,
            highlight: ObserveSelection::parse(ObserveSignalKind::Spans, filter)?,
        })
    }

    /// Fingerprint binding a page cursor to this trace and highlight.
    ///
    /// # Errors
    /// Returns [`WyrdError::Internal`] when serialization fails.
    pub(super) fn context(&self) -> Result<String, WyrdError> {
        fingerprint(&("trace", &self.trace_id, self.window, &self.highlight))
    }

    /// `rows` spans in start order after `after`, each marked `matched` when
    /// highlighted, with the whole trace's bounds whichever page this is.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a cursor position that is no span.
    pub(super) fn page(
        &self,
        after: Option<&ObserveCursor>,
        rows: u32,
    ) -> Result<Statement, WyrdError> {
        let mut params = Vec::new();
        let trace = bind_hex(&mut params, &self.trace_id);
        let mut matches = Vec::new();
        if let Some((from, to)) = self.window {
            let from = bind_ts(&mut params, from);
            let to = bind_ts(&mut params, to);
            matches.push(format!(
                "start_time_unix_nano >= {from}::timestamptz \
                 AND start_time_unix_nano < {to}::timestamptz"
            ));
        }
        matches.extend(self.highlight.build_observe_where(&mut params));
        let matched = if matches.is_empty() {
            "false".to_owned()
        } else {
            format!(
                "CASE WHEN {} THEN true ELSE false END",
                matches.join(" AND ")
            )
        };
        let page = match after {
            None => String::new(),
            Some(cursor) => {
                let at = cursor.bind_instant(&mut params);
                let id = cursor.bind_id(&mut params, 8)?;
                format!(
                    " WHERE {}",
                    continuation(">", &[("start_time_unix_nano", at), ("span_id", id)])
                )
            }
        };
        Ok(Statement::new(
            format!(
                "SELECT trace_hex, span_hex, parent_hex, name, service_name, kind, status_code, \
                        status_message, start_time_unix_nano, end_time_unix_nano, duration_nano, \
                        gen_ai_operation_name, gen_ai_request_model, http_request_method, \
                        db_system, matched, trace_start, trace_end \
                 FROM ( \
                   SELECT span_id, {SPAN_SUMMARY}, {WATERFALL}, {matched} AS matched, \
                          min(start_time_unix_nano) OVER () AS trace_start, \
                          max(end_time_unix_nano) OVER () AS trace_end \
                   FROM {SPANS} WHERE trace_id = {trace}) AS trace{page} \
                 ORDER BY start_time_unix_nano ASC, span_id ASC LIMIT {rows}"
            ),
            params,
        ))
    }

    /// The one span `span_id` of trace `trace_id`, both in lowercase hex.
    /// Span identities repeat across traces, so both select it.
    pub(super) fn span(trace_id: &str, span_id: &str) -> Statement {
        let mut params = Vec::new();
        let trace = bind_hex(&mut params, trace_id);
        let span = bind_hex(&mut params, span_id);
        Statement::new(
            format!(
                "SELECT {SPAN_SUMMARY}, {WATERFALL}, false AS matched, \
                        to_json(attributes) AS attributes_json, \
                        to_json(resource_attributes) AS resource_attributes_json, \
                        events, links, scope_name, run_id, subject_card_uid \
                 FROM {SPANS} WHERE trace_id = {trace} AND span_id = {span} LIMIT 1"
            ),
            params,
        )
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone as _;

    use super::*;

    /// One hour of `signal` under `filter`.
    fn sql(signal: ObserveSignalKind, filter: &ObserveFilter) -> Result<ObserveSql, WyrdError> {
        let at = |hour| {
            Utc.with_ymd_and_hms(2026, 12, 1, hour, 0, 0)
                .single()
                .expect("valid instant")
        };
        ObserveSql::new(signal, at(1), at(2), filter)
    }

    /// Proves an unknown structured value refuses the read, whichever signal
    /// or self-excluded facet carries it, instead of widening it.
    ///
    /// # Panics
    /// Panics when an invalid value is accepted.
    #[test]
    fn invalid_structured_values_refuse_the_read() {
        let invalid = [
            ObserveFilter {
                statuses: vec!["OK".to_owned(), "BROKEN".to_owned()],
                ..ObserveFilter::default()
            },
            ObserveFilter {
                span_kinds: vec!["6".to_owned()],
                ..ObserveFilter::default()
            },
            ObserveFilter {
                min_duration_ms: Some(i64::MAX),
                ..ObserveFilter::default()
            },
            ObserveFilter {
                trace_id: Some("zz".to_owned()),
                ..ObserveFilter::default()
            },
        ];
        for filter in &invalid {
            for signal in [ObserveSignalKind::Spans, ObserveSignalKind::Logs] {
                assert!(
                    matches!(sql(signal, filter), Err(WyrdError::Validation { .. })),
                    "{filter:?}"
                );
            }
        }
    }

    /// Proves aliases of one selection share a cursor, another selection does
    /// not, and a facet's cursor ignores only that facet's own values.
    ///
    /// # Panics
    /// Panics when equivalent selections diverge or different ones collide.
    #[test]
    fn cursor_contexts_follow_the_normalized_selection() {
        let statuses = |values: &[&str]| {
            let filter = ObserveFilter {
                statuses: values.iter().map(|value| (*value).to_owned()).collect(),
                ..ObserveFilter::default()
            };
            sql(ObserveSignalKind::Spans, &filter).expect("valid filter")
        };
        let context = |sql: &ObserveSql| sql.context("spans", ()).expect("context");
        let (named, coded, other) = (
            statuses(&["error", "OK"]),
            statuses(&["1", "2"]),
            statuses(&["OK"]),
        );
        assert_eq!(context(&named), context(&coded));
        assert_ne!(context(&named), context(&other));

        let facet = |sql: &ObserveSql, field| sql.facet_context(field, None, 10).expect("context");
        assert_eq!(facet(&named, "status_code"), facet(&other, "status_code"));
        assert_ne!(facet(&named, "kind"), facet(&other, "kind"));

        let cursor = ObserveCursor {
            t: "tenant".to_owned(),
            ctx: context(&named),
            k1: 1,
            k2: "a".to_owned(),
            k3: None,
        }
        .encode()
        .expect("encodes");
        assert!(ObserveCursor::decode(&cursor, "tenant", &context(&coded)).is_ok());
        assert!(ObserveCursor::decode(&cursor, "tenant", &context(&other)).is_err());
        assert!(ObserveCursor::decode(&cursor, "other", &context(&named)).is_err());
        assert!(ObserveCursor::decode("10", "tenant", &context(&named)).is_err());
    }

    /// Proves grouping keeps null, the text `(none)`, and equal-looking
    /// values of different types apart, and refuses a repeated key.
    ///
    /// # Panics
    /// Panics when distinct recorded values collapse.
    #[test]
    fn group_values_stay_typed_and_nullable() {
        let keys = GroupKey::parse_all(&["attributes.region".to_owned()]).expect("eligible key");
        let value = |text| keys[0].value(text).expect("typed value");
        assert_eq!(value(None), QueryParam::Null);
        assert_eq!(
            value(Some("\"(none)\"")),
            QueryParam::String("(none)".to_owned())
        );
        assert_eq!(value(Some("1")), QueryParam::Int(1));
        assert_eq!(value(Some("\"1\"")), QueryParam::String("1".to_owned()));
        assert!(GroupKey::parse_all(&["unit".to_owned(), "unit".to_owned()]).is_err());
    }
}
