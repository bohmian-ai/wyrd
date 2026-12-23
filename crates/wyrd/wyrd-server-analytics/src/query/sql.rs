//! Shared parameterized SQL primitives and checked keyed-row extraction for
//! product analytical queries (`Verify`, `Observe`, `Home`).
//!
//! All product SQL builders emit [`Statement`] values with positional
//! `$1..$n` binds and nanosecond-precision UTC timestamps. Row decoding fails
//! closed on missing required values, malformed timestamps, negative unsigned
//! counts, or unexpected JSON shapes rather than defaulting to zero or empty.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use serde_json::Value;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::api::QueryParam;

/// One keyed row returned by [`super::collect::BoundedQuery::run_keyed`].
pub type RowMap = BTreeMap<String, Value>;

/// One parameterized read-only SQL statement and its ordered `$1..$n` binds.
#[derive(Debug, Clone, PartialEq)]
pub struct Statement {
    /// Parameterized SQL text.
    pub sql: String,
    /// Ordered positional binds (`$1` at index 0).
    pub params: Vec<QueryParam>,
}

impl Statement {
    /// Construct a statement from SQL text and positional binds.
    #[must_use]
    pub const fn new(sql: String, params: Vec<QueryParam>) -> Self {
        Self { sql, params }
    }
}

/// Validate a half-open `[from, to)` absolute UTC time range.
///
/// # Errors
/// Returns [`WyrdError::Validation`] when `from >= to`.
pub fn validate_range(from: DateTime<Utc>, to: DateTime<Utc>) -> Result<(), WyrdError> {
    if from >= to {
        return Err(WyrdError::Validation {
            message: "`from` must precede `to`".to_owned(),
            details: serde_json::json!({ "field": "from" }),
        });
    }
    Ok(())
}

/// Format an instant with nanosecond precision for `$n::timestamptz` binds.
#[must_use]
pub fn ts_param(at: DateTime<Utc>) -> QueryParam {
    QueryParam::String(at.to_rfc3339_opts(SecondsFormat::Nanos, true))
}

/// Bind a UTC timestamp parameter and return its `$n` placeholder.
pub fn bind_ts(params: &mut Vec<QueryParam>, at: DateTime<Utc>) -> String {
    params.push(ts_param(at));
    format!("${}", params.len())
}

/// Bind a string parameter and return its `$n` placeholder.
pub fn bind_str(params: &mut Vec<QueryParam>, value: impl Into<String>) -> String {
    params.push(QueryParam::String(value.into()));
    format!("${}", params.len())
}

/// Bind a list of strings as `$k, $k+1, ...` placeholders appended to `params`.
pub fn bind_in_list(params: &mut Vec<QueryParam>, values: &[String]) -> String {
    values
        .iter()
        .map(|v| {
            params.push(QueryParam::String(v.clone()));
            format!("${}", params.len())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Bind an `i64` parameter and return its `$n` placeholder.
pub fn bind_i64(params: &mut Vec<QueryParam>, value: i64) -> String {
    params.push(QueryParam::Int(value));
    format!("${}", params.len())
}

/// Bind a list of `i64` values as `$k, $k+1, ...` placeholders appended to `params`.
pub fn bind_i64_list(params: &mut Vec<QueryParam>, values: &[i64]) -> String {
    values
        .iter()
        .map(|v| bind_i64(params, *v))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Bind an `f64` parameter and return its `$n` placeholder.
pub fn bind_f64(params: &mut Vec<QueryParam>, value: f64) -> String {
    params.push(QueryParam::Float(value));
    format!("${}", params.len())
}

/// Bind a `bool` parameter and return its `$n` placeholder.
pub fn bind_bool(params: &mut Vec<QueryParam>, value: bool) -> String {
    params.push(QueryParam::Bool(value));
    format!("${}", params.len())
}

/// Construct a typed internal projection error for an unexpected analytical row value.
#[must_use]
pub fn projection_error(column: &str, expected: &str, actual: Option<&Value>) -> WyrdError {
    let kind = match actual {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "bool",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    };
    WyrdError::Internal {
        message: format!("analytical projection expected {expected} for `{column}`, got {kind}"),
        details: serde_json::json!({ "column": column, "expected": expected, "actual": kind }),
    }
}

/// Extract a required string value from `row[col]`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the column is absent, null, or not a scalar string.
pub fn req_str(row: &RowMap, col: &str) -> Result<String, WyrdError> {
    opt_str(row, col)?.ok_or_else(|| projection_error(col, "non-null string", row.get(col)))
}

/// Extract an optional string value from `row[col]`.
///
/// Missing columns and JSON `null` return `Ok(None)`. Non-string JSON types
/// fail closed with a projection error.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the present non-null value is not a string.
pub fn opt_str(row: &RowMap, col: &str) -> Result<Option<String>, WyrdError> {
    match row.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        other => Err(projection_error(col, "string", other)),
    }
}

/// Extract a required unsigned 64-bit integer from `row[col]`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the column is absent, null, negative, or non-integer.
pub fn req_u64(row: &RowMap, col: &str) -> Result<u64, WyrdError> {
    opt_u64(row, col)?.ok_or_else(|| projection_error(col, "non-null u64", row.get(col)))
}

/// Extract an optional unsigned 64-bit integer from `row[col]`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a non-null value is negative, overflows `u64`, or is non-integer.
pub fn opt_u64(row: &RowMap, col: &str) -> Result<Option<u64>, WyrdError> {
    match row.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_i64().and_then(|v| u64::try_from(v).ok()))
            .map(Some)
            .ok_or_else(|| projection_error(col, "u64", Some(&Value::Number(n.clone())))),
        Some(Value::String(s)) => s
            .parse::<u64>()
            .map(Some)
            .map_err(|_| projection_error(col, "u64", Some(&Value::String(s.clone())))),
        other => Err(projection_error(col, "u64", other)),
    }
}

/// Extract a required signed 64-bit integer from `row[col]`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the column is absent, null, or non-integer.
pub fn req_i64(row: &RowMap, col: &str) -> Result<i64, WyrdError> {
    opt_i64(row, col)?.ok_or_else(|| projection_error(col, "non-null i64", row.get(col)))
}

/// Extract an optional signed 64-bit integer from `row[col]`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a non-null value overflows `i64` or is non-integer.
pub fn opt_i64(row: &RowMap, col: &str) -> Result<Option<i64>, WyrdError> {
    match row.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .map(Some)
            .ok_or_else(|| projection_error(col, "i64", Some(&Value::Number(n.clone())))),
        Some(Value::String(s)) => s
            .parse::<i64>()
            .map(Some)
            .map_err(|_| projection_error(col, "i64", Some(&Value::String(s.clone())))),
        other => Err(projection_error(col, "i64", other)),
    }
}

/// Extract a required finite `f64` value from `row[col]`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the column is absent, null, non-numeric, or non-finite.
pub fn req_f64(row: &RowMap, col: &str) -> Result<f64, WyrdError> {
    opt_f64(row, col)?.ok_or_else(|| projection_error(col, "non-null finite f64", row.get(col)))
}

/// Extract an optional finite `f64` value from `row[col]`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a non-null value is non-numeric or non-finite.
pub fn opt_f64(row: &RowMap, col: &str) -> Result<Option<f64>, WyrdError> {
    match row.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map(Some)
            .ok_or_else(|| projection_error(col, "finite f64", Some(&Value::Number(n.clone())))),
        Some(Value::String(s)) => s
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(Some)
            .ok_or_else(|| projection_error(col, "finite f64", Some(&Value::String(s.clone())))),
        other => Err(projection_error(col, "finite f64", other)),
    }
}

/// Extract a required boolean value from `row[col]`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the column is absent, null, or non-boolean.
pub fn req_bool(row: &RowMap, col: &str) -> Result<bool, WyrdError> {
    opt_bool(row, col)?.ok_or_else(|| projection_error(col, "non-null bool", row.get(col)))
}

/// Extract an optional boolean value from `row[col]`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a non-null value is not a boolean.
pub fn opt_bool(row: &RowMap, col: &str) -> Result<Option<bool>, WyrdError> {
    match row.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        other => Err(projection_error(col, "bool", other)),
    }
}

/// Parse an Arrow-encoded timestamp JSON value (RFC 3339, naive UTC ISO-8601,
/// or nanosecond integer) into a UTC [`DateTime`].
///
/// # Errors
/// Returns [`WyrdError::Internal`] via [`projection_error`] when `value` is not
/// a valid RFC 3339 timestamp, naive UTC timestamp, or nanosecond integer.
fn parse_ts_value(col: &str, value: &Value) -> Result<DateTime<Utc>, WyrdError> {
    match value {
        Value::String(s) => {
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                return Ok(dt.with_timezone(&Utc));
            }
            if let Ok(naive) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
                return Ok(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
            }
            if let Ok(naive) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f") {
                return Ok(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
            }
            if let Ok(nanos) = s.parse::<i64>() {
                return Ok(DateTime::from_timestamp_nanos(nanos));
            }
            Err(projection_error(col, "timestamp", Some(value)))
        }
        Value::Number(n) => n
            .as_i64()
            .map(DateTime::from_timestamp_nanos)
            .ok_or_else(|| projection_error(col, "timestamp", Some(value))),
        _ => Err(projection_error(col, "timestamp", Some(value))),
    }
}

/// Extract a required UTC timestamp from `row[col]`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the column is absent, null, or malformed.
pub fn req_ts(row: &RowMap, col: &str) -> Result<DateTime<Utc>, WyrdError> {
    opt_ts(row, col)?.ok_or_else(|| projection_error(col, "non-null timestamp", row.get(col)))
}

/// Extract an optional UTC timestamp from `row[col]`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a non-null value cannot be parsed as a UTC timestamp.
pub fn opt_ts(row: &RowMap, col: &str) -> Result<Option<DateTime<Utc>>, WyrdError> {
    match row.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse_ts_value(col, value).map(Some),
    }
}

/// Extract an optional array of non-null strings (e.g. from `array_agg(DISTINCT ...)`).
///
/// Returns `Ok(None)` when the column is absent or JSON `null`. Rejects
/// non-array values and any null or non-string array element.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a non-null value is not an array of
/// non-null strings.
pub fn opt_str_list(row: &RowMap, col: &str) -> Result<Option<Vec<String>>, WyrdError> {
    match row.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    other => {
                        return Err(projection_error(
                            col,
                            "array of non-null strings",
                            Some(other),
                        ));
                    }
                }
            }
            Ok(Some(out))
        }
        other => Err(projection_error(col, "array of non-null strings", other)),
    }
}

/// Extract an optional structured JSON value from `row[col]`.
///
/// Accepts either already-structured JSON or a JSON-encoded string (such as
/// `to_json(variant)`), failing closed on invalid JSON text.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a string value is not valid JSON.
pub fn opt_json_value(row: &RowMap, col: &str) -> Result<Option<Value>, WyrdError> {
    match row.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => serde_json::from_str::<Value>(s)
            .map(Some)
            .map_err(|_| projection_error(col, "valid JSON", Some(&Value::String(s.clone())))),
        Some(other) => Ok(Some(other.clone())),
    }
}

/// Extract an optional list of finite `f64` values (e.g. histogram explicit bounds).
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a non-null value is not an array of finite numbers.
pub fn opt_f64_list(row: &RowMap, col: &str) -> Result<Option<Vec<f64>>, WyrdError> {
    match row.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let n = match item {
                    Value::Number(num) => num.as_f64().filter(|f| f.is_finite()),
                    Value::String(s) => s.parse::<f64>().ok().filter(|f| f.is_finite()),
                    _ => None,
                }
                .ok_or_else(|| projection_error(col, "array of finite f64", Some(item)))?;
                out.push(n);
            }
            Ok(Some(out))
        }
        other => Err(projection_error(col, "array of finite f64", other)),
    }
}

/// Extract an optional list of unsigned 64-bit integers (e.g. histogram bucket counts).
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a non-null value is not an array of `u64` values.
pub fn opt_u64_list(row: &RowMap, col: &str) -> Result<Option<Vec<u64>>, WyrdError> {
    match row.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let n = match item {
                    Value::Number(num) => num
                        .as_u64()
                        .or_else(|| num.as_i64().and_then(|v| u64::try_from(v).ok())),
                    Value::String(s) => s.parse::<u64>().ok(),
                    _ => None,
                }
                .ok_or_else(|| projection_error(col, "array of u64", Some(item)))?;
                out.push(n);
            }
            Ok(Some(out))
        }
        other => Err(projection_error(col, "array of u64", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Proves checked extractors fail closed on missing required values,
    /// negative unsigned counts, malformed timestamps/numbers/booleans, and
    /// null elements inside string lists while mapping SQL null to `None`.
    ///
    /// # Panics
    /// Panics if any invalid cell is accepted or valid cell is rejected.
    #[test]
    fn checked_extractors_reject_missing_negative_and_malformed_values() {
        let mut row = RowMap::new();
        row.insert("count".to_owned(), json!(-1));
        row.insert("ts".to_owned(), json!("not-a-timestamp"));
        row.insert("num".to_owned(), json!("abc"));
        row.insert("flag".to_owned(), json!("true"));
        row.insert("null_col".to_owned(), Value::Null);

        assert!(req_u64(&row, "count").is_err());
        assert!(req_u64(&row, "missing").is_err());
        assert!(req_ts(&row, "ts").is_err());
        assert!(req_f64(&row, "num").is_err());
        assert!(req_bool(&row, "flag").is_err());
        assert_eq!(opt_u64(&row, "null_col").expect("null ok"), None);
        assert_eq!(opt_str(&row, "missing").expect("missing ok"), None);
        assert_eq!(opt_str_list(&row, "null_col").expect("null list ok"), None);
        assert_eq!(
            opt_str_list(&row, "missing").expect("missing list ok"),
            None
        );
        row.insert("list_with_null".to_owned(), json!(["ok", null]));
        assert!(opt_str_list(&row, "list_with_null").is_err());
        row.insert("list_ok".to_owned(), json!(["a", "b"]));
        assert_eq!(
            opt_str_list(&row, "list_ok").expect("valid list"),
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
    }

    /// Proves [`ts_param`] serializes instants with full nanosecond precision.
    ///
    /// # Panics
    /// Panics if fractional nanoseconds are truncated.
    #[test]
    fn ts_param_preserves_nanosecond_precision() {
        let ts = DateTime::parse_from_rfc3339("2026-12-01T00:00:00.123456789Z")
            .expect("valid")
            .with_timezone(&Utc);
        assert_eq!(
            ts_param(ts),
            QueryParam::String("2026-12-01T00:00:00.123456789Z".to_owned())
        );
    }
}
