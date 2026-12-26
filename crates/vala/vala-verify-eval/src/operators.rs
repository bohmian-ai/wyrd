//! Runtime semantics for every frozen variant of
//! [`wyrd_spec::verification::ComparisonOperator`].
//!
//! This module is the deterministic core of native checks: one pure function over
//! `(left, op, right)` with typed failures and no side effects.
//!
//! ## Inputs
//!
//! - `left: &serde_json::Value` - the observed value extracted from a record,
//!   trace, or workflow record.
//! - `op: &ComparisonOperator` - the operator declared by the spec task.
//! - `right: &serde_json::Value` - the expected payload. For parameterless
//!   operators (`IsNull`, `IsPositive`, `IsTruthy`, etc.) the caller passes
//!   [`serde_json::Value::Null`].
//!
//! ## Output
//!
//! [`OperatorVerdict`] always carries the boolean pass/fail. `observed` and
//! `expected` mirror the spec's assertion-result fields and are populated with
//! the values the operator actually compared against.
//!
//! ## Errors
//!
//! Type mismatches produce [`ExecError::OperatorMismatch`]. Operator
//! parameters that are well-formed at the wire layer but nonsense at runtime
//! produce [`ExecError::OperatorInvalidConfig`]. Regex compile failure
//! produces [`ExecError::OperatorRegexInvalid`]. Operators never panic.
//!
//! ## Determinism
//!
//! No clocks, no env, no RNG. NaN comparisons fall through as `passed = false`.

use std::borrow::Cow;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use regex::Regex;
use serde_json::Value;
use uuid::Uuid;

use wyrd_spec::verification::{ComparisonOperator, DivergenceMetric, JsonValueType};

use crate::error::ExecError;

/// Verdict produced by one operator evaluation.
///
/// `observed` and `expected` are populated with the values the operator
/// actually compared, so result rendering can treat every operator family
/// consistently. A compared operand is borrowed, so judging copies no input;
/// only derived values, such as a normalized number or a length, are owned.
#[derive(Debug, Clone, PartialEq)]
pub struct OperatorVerdict<'a> {
    /// Whether the comparison held.
    pub passed: bool,
    /// The observed value the operator compared.
    pub observed: Option<Cow<'a, Value>>,
    /// The expected value, absent for a one-sided test.
    pub expected: Option<Cow<'a, Value>>,
}

impl<'a> OperatorVerdict<'a> {
    /// Verdict of a comparison, keeping both compared values.
    fn outcome(passed: bool, observed: Cow<'a, Value>, expected: Cow<'a, Value>) -> Self {
        Self {
            passed,
            observed: Some(observed),
            expected: Some(expected),
        }
    }

    /// Verdict of a one-sided test, which has no expected value.
    fn type_test(passed: bool, observed: Cow<'a, Value>) -> Self {
        Self {
            passed,
            observed: Some(observed),
            expected: None,
        }
    }
}

/// Evaluate `op` against `(left, right)`.
///
/// See module docs for the semantic contract.
///
/// # Errors
/// Returns [`ExecError::OperatorMismatch`] when `op` is not defined on the
/// operands' JSON kinds, [`ExecError::OperatorInvalidConfig`] when its
/// parameters or vector operands are unusable, such as inverted bounds or
/// vectors of different lengths, and [`ExecError::OperatorRegexInvalid`] when
/// its pattern does not compile.
pub fn evaluate_operator<'a>(
    left: &'a Value,
    op: &ComparisonOperator,
    right: &'a Value,
) -> Result<OperatorVerdict<'a>, ExecError> {
    use ComparisonOperator::{
        AllOf, AnyOf, ApproximatelyEquals, BetweenPercentiles, Contains, ContainsIgnoreCase,
        CosineSimilarityAtLeast, DivergenceLessThan, EndsWith, Equals, GreaterThan,
        GreaterThanOrEquals, HasMaxLength, HasMinLength, In, InRange, IsBoolean, IsDisjoint,
        IsEmail, IsEmpty, IsFalsy, IsIpv4, IsIpv6, IsJson, IsNegative, IsNonEmpty, IsNotNull,
        IsNull, IsNumber, IsObject, IsPositive, IsString, IsSubset, IsSuperset, IsTruthy, IsType,
        IsUrl, IsUuid, IsZero, Length, LengthGreaterThan, LengthLessThan, LessThan,
        LessThanOrEquals, MatchesRegex, NoneOf, NotContains, NotEquals, NotIn, NotInRange,
        NotMatchesRegex, StartsWith, UniqueValues, WithinAbsTolerance, WithinPctTolerance,
        WithinStdDev,
    };

    match op {
        Equals => Ok(OperatorVerdict::outcome(
            json_equals(left, right),
            Cow::Borrowed(left),
            Cow::Borrowed(right),
        )),
        NotEquals => Ok(OperatorVerdict::outcome(
            !json_equals(left, right),
            Cow::Borrowed(left),
            Cow::Borrowed(right),
        )),
        GreaterThan => {
            let (l, r) = require_numbers(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                l > r,
                Cow::Owned(json_num(l)),
                Cow::Owned(json_num(r)),
            ))
        }
        GreaterThanOrEquals => {
            let (l, r) = require_numbers(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                l >= r,
                Cow::Owned(json_num(l)),
                Cow::Owned(json_num(r)),
            ))
        }
        LessThan => {
            let (l, r) = require_numbers(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                l < r,
                Cow::Owned(json_num(l)),
                Cow::Owned(json_num(r)),
            ))
        }
        LessThanOrEquals => {
            let (l, r) = require_numbers(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                l <= r,
                Cow::Owned(json_num(l)),
                Cow::Owned(json_num(r)),
            ))
        }
        InRange {
            min,
            max,
            inclusive,
        } => {
            check_range_bounds(op, *min, *max)?;
            let l = require_number_left(op, left)?;
            let passed = if *inclusive {
                l >= *min && l <= *max
            } else {
                l > *min && l < *max
            };
            Ok(OperatorVerdict::outcome(
                passed,
                Cow::Owned(json_num(l)),
                Cow::Owned(
                    serde_json::json!({ "min": *min, "max": *max, "inclusive": *inclusive }),
                ),
            ))
        }
        NotInRange {
            min,
            max,
            inclusive,
        } => {
            check_range_bounds(op, *min, *max)?;
            let l = require_number_left(op, left)?;
            let inside = if *inclusive {
                l >= *min && l <= *max
            } else {
                l > *min && l < *max
            };
            Ok(OperatorVerdict::outcome(
                !inside,
                Cow::Owned(json_num(l)),
                Cow::Owned(
                    serde_json::json!({ "min": *min, "max": *max, "inclusive": *inclusive }),
                ),
            ))
        }
        ApproximatelyEquals { tolerance } => {
            let (l, r) = require_numbers(op, left, right)?;
            let passed = (l - r).abs() <= *tolerance;
            Ok(OperatorVerdict::outcome(
                passed,
                Cow::Owned(json_num(l)),
                Cow::Owned(json_num(r)),
            ))
        }
        IsPositive => {
            let l = require_number_left(op, left)?;
            Ok(OperatorVerdict::type_test(l > 0.0, Cow::Owned(json_num(l))))
        }
        IsNegative => {
            let l = require_number_left(op, left)?;
            Ok(OperatorVerdict::type_test(l < 0.0, Cow::Owned(json_num(l))))
        }
        IsZero => {
            let l = require_number_left(op, left)?;
            Ok(OperatorVerdict::type_test(
                l == 0.0,
                Cow::Owned(json_num(l)),
            ))
        }
        Contains => {
            let (l, r) = require_strings(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                l.contains(r),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        NotContains => {
            let (l, r) = require_strings(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                !l.contains(r),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        ContainsIgnoreCase => {
            let (l, r) = require_strings(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                l.to_lowercase().contains(&r.to_lowercase()),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        StartsWith => {
            let (l, r) = require_strings(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                l.starts_with(r),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        EndsWith => {
            let (l, r) = require_strings(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                l.ends_with(r),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        MatchesRegex { pattern } => {
            let l = require_string_left(op, left)?;
            let re = compile_regex(op, pattern)?;
            Ok(OperatorVerdict::outcome(
                re.is_match(l),
                Cow::Borrowed(left),
                Cow::Owned(Value::String(pattern.clone())),
            ))
        }
        NotMatchesRegex { pattern } => {
            let l = require_string_left(op, left)?;
            let re = compile_regex(op, pattern)?;
            Ok(OperatorVerdict::outcome(
                !re.is_match(l),
                Cow::Borrowed(left),
                Cow::Owned(Value::String(pattern.clone())),
            ))
        }
        IsEmail => {
            let l = require_string_left(op, left)?;
            Ok(OperatorVerdict::type_test(
                validate_email_lite(l),
                Cow::Borrowed(left),
            ))
        }
        IsUrl => {
            let l = require_string_left(op, left)?;
            Ok(OperatorVerdict::type_test(
                validate_url_lite(l),
                Cow::Borrowed(left),
            ))
        }
        IsUuid => {
            let l = require_string_left(op, left)?;
            Ok(OperatorVerdict::type_test(
                Uuid::parse_str(l).is_ok(),
                Cow::Borrowed(left),
            ))
        }
        IsIpv4 => {
            let l = require_string_left(op, left)?;
            Ok(OperatorVerdict::type_test(
                Ipv4Addr::from_str(l).is_ok(),
                Cow::Borrowed(left),
            ))
        }
        IsIpv6 => {
            let l = require_string_left(op, left)?;
            Ok(OperatorVerdict::type_test(
                Ipv6Addr::from_str(l).is_ok(),
                Cow::Borrowed(left),
            ))
        }
        HasMinLength { min } => {
            let l = require_string_left(op, left)?;
            Ok(OperatorVerdict::outcome(
                l.chars().count() >= *min,
                Cow::Borrowed(left),
                Cow::Owned(serde_json::json!({ "min": *min })),
            ))
        }
        HasMaxLength { max } => {
            let l = require_string_left(op, left)?;
            Ok(OperatorVerdict::outcome(
                l.chars().count() <= *max,
                Cow::Borrowed(left),
                Cow::Owned(serde_json::json!({ "max": *max })),
            ))
        }
        IsJson => {
            let l = require_string_left(op, left)?;
            Ok(OperatorVerdict::type_test(
                serde_json::from_str::<Value>(l).is_ok(),
                Cow::Borrowed(left),
            ))
        }
        In => {
            let arr = require_array_right(op, right)?;
            Ok(OperatorVerdict::outcome(
                arr.iter().any(|v| json_equals(left, v)),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        NotIn => {
            let arr = require_array_right(op, right)?;
            Ok(OperatorVerdict::outcome(
                !arr.iter().any(|v| json_equals(left, v)),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        IsSubset => {
            let (l, r) = require_arrays(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                l.iter()
                    .all(|item| r.iter().any(|other| json_equals(item, other))),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        IsSuperset => {
            let (l, r) = require_arrays(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                r.iter()
                    .all(|item| l.iter().any(|other| json_equals(item, other))),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        IsDisjoint => {
            let (l, r) = require_arrays(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                !l.iter()
                    .any(|item| r.iter().any(|other| json_equals(item, other))),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        AllOf => {
            let (l, r) = require_arrays(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                r.iter()
                    .all(|item| l.iter().any(|other| json_equals(item, other))),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        AnyOf => {
            let (l, r) = require_arrays(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                r.iter()
                    .any(|item| l.iter().any(|other| json_equals(item, other))),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        NoneOf => {
            let (l, r) = require_arrays(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                !r.iter()
                    .any(|item| l.iter().any(|other| json_equals(item, other))),
                Cow::Borrowed(left),
                Cow::Borrowed(right),
            ))
        }
        IsEmpty => {
            let len = container_length(op, left)?;
            Ok(OperatorVerdict::type_test(len == 0, Cow::Borrowed(left)))
        }
        IsNonEmpty => {
            let len = container_length(op, left)?;
            Ok(OperatorVerdict::type_test(len > 0, Cow::Borrowed(left)))
        }
        Length { expected } => {
            let len = container_length(op, left)?;
            Ok(OperatorVerdict::outcome(
                len == *expected,
                Cow::Owned(serde_json::json!(len)),
                Cow::Owned(serde_json::json!(*expected)),
            ))
        }
        LengthGreaterThan { min } => {
            let len = container_length(op, left)?;
            Ok(OperatorVerdict::outcome(
                len > *min,
                Cow::Owned(serde_json::json!(len)),
                Cow::Owned(serde_json::json!({ "min": *min })),
            ))
        }
        LengthLessThan { max } => {
            let len = container_length(op, left)?;
            Ok(OperatorVerdict::outcome(
                len < *max,
                Cow::Owned(serde_json::json!(len)),
                Cow::Owned(serde_json::json!({ "max": *max })),
            ))
        }
        UniqueValues => {
            let arr = require_array_left(op, left)?;
            let mut seen: Vec<&Value> = Vec::with_capacity(arr.len());
            let mut unique = true;
            for v in arr {
                if seen.iter().any(|other| json_equals(v, other)) {
                    unique = false;
                    break;
                }
                seen.push(v);
            }
            Ok(OperatorVerdict::type_test(unique, Cow::Borrowed(left)))
        }
        IsTruthy => Ok(OperatorVerdict::type_test(
            is_truthy(left),
            Cow::Borrowed(left),
        )),
        IsFalsy => Ok(OperatorVerdict::type_test(
            !is_truthy(left),
            Cow::Borrowed(left),
        )),
        IsNull => Ok(OperatorVerdict::type_test(
            left.is_null(),
            Cow::Borrowed(left),
        )),
        IsNotNull => Ok(OperatorVerdict::type_test(
            !left.is_null(),
            Cow::Borrowed(left),
        )),
        IsType { expected } => Ok(OperatorVerdict::outcome(
            json_kind_matches(left, *expected),
            Cow::Borrowed(left),
            Cow::Owned(serde_json::json!(json_value_type_str(*expected))),
        )),
        IsString => Ok(OperatorVerdict::type_test(
            left.is_string(),
            Cow::Borrowed(left),
        )),
        IsNumber => Ok(OperatorVerdict::type_test(
            left.is_number(),
            Cow::Borrowed(left),
        )),
        IsBoolean => Ok(OperatorVerdict::type_test(
            left.is_boolean(),
            Cow::Borrowed(left),
        )),
        IsObject => Ok(OperatorVerdict::type_test(
            left.is_object(),
            Cow::Borrowed(left),
        )),
        WithinAbsTolerance { tolerance } => {
            let (l, r) = require_numbers(op, left, right)?;
            Ok(OperatorVerdict::outcome(
                (l - r).abs() <= *tolerance,
                Cow::Owned(json_num(l)),
                Cow::Owned(json_num(r)),
            ))
        }
        WithinPctTolerance { pct } => {
            let (l, r) = require_numbers(op, left, right)?;
            let passed = if r == 0.0 {
                l == 0.0
            } else {
                (l - r).abs() <= r.abs() * *pct
            };
            Ok(OperatorVerdict::outcome(
                passed,
                Cow::Owned(json_num(l)),
                Cow::Owned(json_num(r)),
            ))
        }
        WithinStdDev {
            sigma,
            mean,
            std_dev,
        } => {
            let l = require_number_left(op, left)?;
            if *std_dev < 0.0 {
                return Err(ExecError::OperatorInvalidConfig {
                    op: op.discriminator().to_string(),
                    message: format!("std_dev must be non-negative, got {std_dev}"),
                });
            }
            let passed = (l - *mean).abs() <= *sigma * *std_dev;
            Ok(OperatorVerdict::outcome(
                passed,
                Cow::Owned(json_num(l)),
                Cow::Owned(
                    serde_json::json!({ "sigma": *sigma, "mean": *mean, "std_dev": *std_dev }),
                ),
            ))
        }
        BetweenPercentiles {
            lower_pct,
            upper_pct,
        } => {
            if !(0.0..=1.0).contains(lower_pct)
                || !(0.0..=1.0).contains(upper_pct)
                || lower_pct > upper_pct
            {
                return Err(ExecError::OperatorInvalidConfig {
                    op: op.discriminator().to_string(),
                    message: format!(
                        "percentile bounds must satisfy 0 <= lower_pct ({lower_pct}) \
                         <= upper_pct ({upper_pct}) <= 1"
                    ),
                });
            }
            let l = require_number_left(op, left)?;
            let passed = l >= *lower_pct && l <= *upper_pct;
            Ok(OperatorVerdict::outcome(
                passed,
                Cow::Owned(json_num(l)),
                Cow::Owned(serde_json::json!({ "lower_pct": *lower_pct, "upper_pct": *upper_pct })),
            ))
        }
        DivergenceLessThan { metric, threshold } => {
            let (p, q) = require_distribution_pair(op, left, right)?;
            let value = match metric {
                DivergenceMetric::Kl => kl_divergence(&p, &q),
                DivergenceMetric::Js => js_divergence(&p, &q),
                DivergenceMetric::Wasserstein => wasserstein_1d(&p, &q),
            };
            Ok(OperatorVerdict::outcome(
                value < *threshold,
                Cow::Owned(json_num(value)),
                Cow::Owned(
                    serde_json::json!({ "metric": metric_str(*metric), "threshold": *threshold }),
                ),
            ))
        }
        CosineSimilarityAtLeast { threshold } => {
            let (l, r) = require_vector_pair(op, left, right)?;
            let value = cosine_similarity(&l, &r);
            Ok(OperatorVerdict::outcome(
                value >= *threshold,
                Cow::Owned(json_num(value)),
                Cow::Owned(serde_json::json!({ "threshold": *threshold })),
            ))
        }
    }
}

/// Whether `left` satisfies a step condition's `op` against `right`.
///
/// Unlike [`evaluate_operator`], an equality between values of different
/// JSON types, such as a `null` decision against `true`, cannot be evaluated
/// rather than being false.
///
/// # Errors
/// Returns [`ExecError::OperatorMismatch`] for such an equality and
/// [`evaluate_operator`]'s errors otherwise.
pub fn evaluate_condition(
    left: &Value,
    op: &ComparisonOperator,
    right: &Value,
) -> Result<bool, ExecError> {
    if matches!(
        op,
        ComparisonOperator::Equals | ComparisonOperator::NotEquals
    ) && json_kind(left) != json_kind(right)
    {
        return Err(mismatch(op, left, right));
    }
    evaluate_operator(left, op, right).map(|verdict| verdict.passed)
}

/// The error of comparing `left` and `right` with `op` when their JSON
/// types cannot be compared.
fn mismatch(op: &ComparisonOperator, left: &Value, right: &Value) -> ExecError {
    ExecError::OperatorMismatch {
        op: op.discriminator().to_string(),
        left_kind: json_kind(left),
        right_kind: json_kind(right),
    }
}

/// The JSON type name of `v`.
const fn json_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `n` as a JSON number, or `null` when it is not finite.
fn json_num(n: f64) -> Value {
    serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
}

/// Whether two values are equal, comparing numbers by value across their
/// integer and float representations.
#[expect(
    clippy::float_cmp,
    reason = "JSON number equality is exact by contract: 1 and 1.0 match, 0.1 + 0.2 does not equal 0.3"
)]
fn json_equals(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(_), Value::Number(_)) => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        },
        _ => a == b,
    }
}

/// Both operands as numbers.
///
/// # Errors
/// Returns [`ExecError::OperatorMismatch`] when either is not a number.
fn require_numbers(
    op: &ComparisonOperator,
    left: &Value,
    right: &Value,
) -> Result<(f64, f64), ExecError> {
    match (left.as_f64(), right.as_f64()) {
        (Some(l), Some(r)) => Ok((l, r)),
        _ => Err(mismatch(op, left, right)),
    }
}

/// The observed operand as a number.
///
/// # Errors
/// Returns [`ExecError::OperatorMismatch`] when it is not a number.
fn require_number_left(op: &ComparisonOperator, left: &Value) -> Result<f64, ExecError> {
    left.as_f64().ok_or_else(|| ExecError::OperatorMismatch {
        op: op.discriminator().to_string(),
        left_kind: json_kind(left),
        right_kind: "null",
    })
}

/// Check that an authored range is ordered.
///
/// # Errors
/// Returns [`ExecError::OperatorInvalidConfig`] when `min` exceeds `max`.
fn check_range_bounds(op: &ComparisonOperator, min: f64, max: f64) -> Result<(), ExecError> {
    if min > max {
        Err(ExecError::OperatorInvalidConfig {
            op: op.discriminator().to_string(),
            message: format!("range bounds invalid: min ({min}) > max ({max})"),
        })
    } else {
        Ok(())
    }
}

/// Both operands as strings.
///
/// # Errors
/// Returns [`ExecError::OperatorMismatch`] when either is not a string.
fn require_strings<'a>(
    op: &ComparisonOperator,
    left: &'a Value,
    right: &'a Value,
) -> Result<(&'a str, &'a str), ExecError> {
    match (left.as_str(), right.as_str()) {
        (Some(l), Some(r)) => Ok((l, r)),
        _ => Err(mismatch(op, left, right)),
    }
}

/// The observed operand as a string.
///
/// # Errors
/// Returns [`ExecError::OperatorMismatch`] when it is not a string.
fn require_string_left<'a>(op: &ComparisonOperator, left: &'a Value) -> Result<&'a str, ExecError> {
    left.as_str().ok_or_else(|| ExecError::OperatorMismatch {
        op: op.discriminator().to_string(),
        left_kind: json_kind(left),
        right_kind: "null",
    })
}

/// Compile an authored pattern.
///
/// # Errors
/// Returns [`ExecError::OperatorRegexInvalid`] when `pattern` does not compile.
fn compile_regex(op: &ComparisonOperator, pattern: &str) -> Result<Regex, ExecError> {
    Regex::new(pattern).map_err(|source| ExecError::OperatorRegexInvalid {
        op: op.discriminator().to_string(),
        pattern: pattern.to_string(),
        source,
    })
}

/// Whether `s` has a local part and a dotted domain without whitespace. This
/// is a shape check, not address validation.
fn validate_email_lite(s: &str) -> bool {
    let mut parts = s.splitn(2, '@');
    let local = parts.next().unwrap_or("");
    let domain = parts.next().unwrap_or("");
    if local.is_empty() || domain.is_empty() {
        return false;
    }
    if local.contains(char::is_whitespace) || domain.contains(char::is_whitespace) {
        return false;
    }
    domain.contains('.')
}

/// Whether `s` is a well-formed scheme followed by `://` and anything else.
fn validate_url_lite(s: &str) -> bool {
    let Some((scheme, rest)) = s.split_once("://") else {
        return false;
    };
    if scheme.is_empty() || rest.is_empty() {
        return false;
    }
    scheme
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
}

/// The observed operand as an array.
///
/// # Errors
/// Returns [`ExecError::OperatorMismatch`] when it is not an array.
fn require_array_left<'a>(
    op: &ComparisonOperator,
    left: &'a Value,
) -> Result<&'a Vec<Value>, ExecError> {
    left.as_array().ok_or_else(|| ExecError::OperatorMismatch {
        op: op.discriminator().to_string(),
        left_kind: json_kind(left),
        right_kind: "null",
    })
}

/// The expected operand as an array.
///
/// # Errors
/// Returns [`ExecError::OperatorMismatch`] when it is not an array.
fn require_array_right<'a>(
    op: &ComparisonOperator,
    right: &'a Value,
) -> Result<&'a Vec<Value>, ExecError> {
    right.as_array().ok_or_else(|| ExecError::OperatorMismatch {
        op: op.discriminator().to_string(),
        left_kind: "null",
        right_kind: json_kind(right),
    })
}

/// Both operands as arrays.
///
/// # Errors
/// Returns [`ExecError::OperatorMismatch`] when either is not an array.
fn require_arrays<'a>(
    op: &ComparisonOperator,
    left: &'a Value,
    right: &'a Value,
) -> Result<(&'a Vec<Value>, &'a Vec<Value>), ExecError> {
    match (left.as_array(), right.as_array()) {
        (Some(l), Some(r)) => Ok((l, r)),
        _ => Err(mismatch(op, left, right)),
    }
}

/// The number of items, members, or characters in `left`.
///
/// # Errors
/// Returns [`ExecError::OperatorMismatch`] when it is not an array, object, or string.
fn container_length(op: &ComparisonOperator, left: &Value) -> Result<usize, ExecError> {
    match left {
        Value::Array(a) => Ok(a.len()),
        Value::Object(o) => Ok(o.len()),
        Value::String(s) => Ok(s.chars().count()),
        _ => Err(ExecError::OperatorMismatch {
            op: op.discriminator().to_string(),
            left_kind: json_kind(left),
            right_kind: "null",
        }),
    }
}

/// Whether `v` is neither `null`, `false`, zero, nor empty.
fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Whether `v` has the JSON type `expected`.
fn json_kind_matches(v: &Value, expected: JsonValueType) -> bool {
    matches!(
        (v, expected),
        (Value::Null, JsonValueType::Null)
            | (Value::Bool(_), JsonValueType::Bool)
            | (Value::Number(_), JsonValueType::Number)
            | (Value::String(_), JsonValueType::String)
            | (Value::Array(_), JsonValueType::Array)
            | (Value::Object(_), JsonValueType::Object)
    )
}

/// The JSON type name reported as an expected value.
fn json_value_type_str(t: JsonValueType) -> &'static str {
    match t {
        JsonValueType::Null => "null",
        JsonValueType::Bool => "bool",
        JsonValueType::Number => "number",
        JsonValueType::String => "string",
        JsonValueType::Array => "array",
        JsonValueType::Object => "object",
    }
}

/// Both operands as numeric vectors of one length.
///
/// # Errors
/// Returns [`ExecError::OperatorMismatch`] when either is not an array, and
/// [`ExecError::OperatorInvalidConfig`] when the lengths differ or an entry is
/// not a number.
fn require_vector_pair(
    op: &ComparisonOperator,
    left: &Value,
    right: &Value,
) -> Result<(Vec<f64>, Vec<f64>), ExecError> {
    let (la, ra) = require_arrays(op, left, right)?;
    if la.len() != ra.len() {
        return Err(ExecError::OperatorInvalidConfig {
            op: op.discriminator().to_string(),
            message: format!(
                "vector lengths differ: observed {}, expected {}",
                la.len(),
                ra.len()
            ),
        });
    }
    let l = to_float_vec(op, la, "observed")?;
    let r = to_float_vec(op, ra, "expected")?;
    Ok((l, r))
}

/// Both operands as non-empty numeric vectors of one length.
///
/// # Errors
/// Returns the errors of [`require_vector_pair`], and
/// [`ExecError::OperatorInvalidConfig`] when the vectors are empty.
fn require_distribution_pair(
    op: &ComparisonOperator,
    left: &Value,
    right: &Value,
) -> Result<(Vec<f64>, Vec<f64>), ExecError> {
    let (l, r) = require_vector_pair(op, left, right)?;
    if l.is_empty() {
        return Err(ExecError::OperatorInvalidConfig {
            op: op.discriminator().to_string(),
            message: "distribution vectors must be non-empty".to_string(),
        });
    }
    Ok((l, r))
}

/// `values` as numbers, naming `side` when one is not.
///
/// # Errors
/// Returns [`ExecError::OperatorInvalidConfig`] when an entry is not a number.
fn to_float_vec(
    op: &ComparisonOperator,
    values: &[Value],
    side: &str,
) -> Result<Vec<f64>, ExecError> {
    values
        .iter()
        .map(|v| {
            v.as_f64().ok_or_else(|| ExecError::OperatorInvalidConfig {
                op: op.discriminator().to_string(),
                message: format!("{side} vector contains non-numeric entry: {v}"),
            })
        })
        .collect()
}

/// Added to every probability so an empty bucket keeps the logarithm finite.
const DIVERGENCE_EPSILON: f64 = 1e-12;

/// Kullback-Leibler divergence of `p` from `q`, in nats.
fn kl_divergence(p: &[f64], q: &[f64]) -> f64 {
    p.iter()
        .zip(q.iter())
        .map(|(pi, qi)| {
            let pi = pi + DIVERGENCE_EPSILON;
            let qi = qi + DIVERGENCE_EPSILON;
            pi * (pi / qi).ln()
        })
        .sum()
}

/// Jensen-Shannon divergence of `p` and `q`, in nats.
fn js_divergence(p: &[f64], q: &[f64]) -> f64 {
    let m: Vec<f64> = p
        .iter()
        .zip(q.iter())
        .map(|(pi, qi)| 0.5 * (pi + qi))
        .collect();
    0.5 * kl_divergence(p, &m) + 0.5 * kl_divergence(q, &m)
}

/// One-dimensional Wasserstein distance over unit-spaced buckets.
fn wasserstein_1d(p: &[f64], q: &[f64]) -> f64 {
    let mut cp = 0.0f64;
    let mut cq = 0.0f64;
    let mut total = 0.0f64;
    for (pi, qi) in p.iter().zip(q.iter()) {
        cp += pi;
        cq += qi;
        total += (cp - cq).abs();
    }
    total
}

/// Cosine similarity of `a` and `b`, or zero when either has no magnitude.
fn cosine_similarity(a: &[f64], b: &[f64]) -> f64 {
    let dot: f64 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let nb: f64 = b.iter().map(|x| x * x).sum::<f64>().sqrt();
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na * nb)
}

/// The metric's name in a reported value.
fn metric_str(m: DivergenceMetric) -> &'static str {
    match m {
        DivergenceMetric::Kl => "kl",
        DivergenceMetric::Js => "js",
        DivergenceMetric::Wasserstein => "wasserstein",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wyrd_spec::verification::ComparisonOperator as Op;

    /// Evaluate `op` and take ownership of its verdict.
    ///
    /// # Panics
    /// Panics when the operator returns an error.
    fn run(left: Value, op: Op, right: Value) -> OperatorVerdict<'static> {
        let owned =
            |value: Option<Cow<'_, Value>>| value.map(|value| Cow::Owned(value.into_owned()));
        let verdict =
            evaluate_operator(&left, &op, &right).expect("operator evaluation should succeed");
        OperatorVerdict {
            passed: verdict.passed,
            observed: owned(verdict.observed),
            expected: owned(verdict.expected),
        }
    }

    /// Integer and float forms of one number are equal.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn equals_matches_across_numeric_types() {
        assert!(run(json!(1), Op::Equals, json!(1.0)).passed);
        assert!(!run(json!(1), Op::NotEquals, json!(1.0)).passed);
    }

    /// Ordering a string names the operator and both operand types.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn greater_than_rejects_non_numeric_with_typed_error() {
        let err = evaluate_operator(&json!("seven"), &Op::GreaterThan, &json!(3)).unwrap_err();
        assert!(matches!(
            err,
            ExecError::OperatorMismatch {
                op,
                left_kind: "string",
                right_kind: "number",
            } if op == "greater_than"
        ));
    }

    /// A NaN bound never passes.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn nan_operator_parameter_never_satisfies_threshold() {
        let v = run(
            json!(0.5),
            Op::InRange {
                min: f64::NAN,
                max: 1.0,
                inclusive: true,
            },
            Value::Null,
        );
        assert!(!v.passed);
    }

    /// An inverted range is a configuration error, not a failed comparison.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn in_range_rejects_inverted_bounds() {
        let err = evaluate_operator(
            &json!(0.5),
            &Op::InRange {
                min: 1.0,
                max: 0.0,
                inclusive: true,
            },
            &Value::Null,
        )
        .unwrap_err();
        assert!(matches!(err, ExecError::OperatorInvalidConfig { .. }));
    }

    /// Values inside the tolerance pass and values outside it fail.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn approximately_equals_respects_tolerance() {
        let op = Op::ApproximatelyEquals { tolerance: 0.05 };
        assert!(run(json!(1.02), op.clone(), json!(1.0)).passed);
        assert!(!run(json!(1.10), op, json!(1.0)).passed);
    }

    /// Case does not affect a case-insensitive search.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn contains_ignore_case_matches_lower_case_needle() {
        let v = run(json!("Hello World"), Op::ContainsIgnoreCase, json!("world"));
        assert!(v.passed);
    }

    /// A pattern that does not compile is its own error.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn matches_regex_compile_failure_is_typed_error() {
        let err = evaluate_operator(
            &json!("abc"),
            &Op::MatchesRegex {
                pattern: "[".to_string(),
            },
            &Value::Null,
        )
        .unwrap_err();
        assert!(matches!(err, ExecError::OperatorRegexInvalid { .. }));
    }

    /// A matching pattern passes.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn matches_regex_passes_on_match() {
        let v = run(
            json!("user-1234"),
            Op::MatchesRegex {
                pattern: r"^user-\d+$".to_string(),
            },
            Value::Null,
        );
        assert!(v.passed);
    }

    /// A canonical UUID passes and other text fails.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn is_uuid_validates_canonical_form() {
        assert!(
            run(
                json!("550e8400-e29b-41d4-a716-446655440000"),
                Op::IsUuid,
                Value::Null
            )
            .passed
        );
        assert!(!run(json!("not-a-uuid"), Op::IsUuid, Value::Null).passed);
    }

    /// Membership compares numbers by value.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn in_membership_uses_json_equality() {
        let v = run(json!(2), Op::In, json!([1, 2.0, 3]));
        assert!(v.passed);
    }

    /// The empty set is a subset of any set.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn is_subset_handles_empty_left() {
        let v = run(json!([]), Op::IsSubset, json!([1, 2, 3]));
        assert!(v.passed);
    }

    /// A repeated item fails uniqueness.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn unique_values_detects_duplicates() {
        assert!(run(json!([1, 2, 3]), Op::UniqueValues, Value::Null).passed);
        assert!(!run(json!([1, 2, 1]), Op::UniqueValues, Value::Null).passed);
    }

    /// Only an array without items is empty.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn empty_array_is_empty() {
        assert!(run(json!([]), Op::IsEmpty, Value::Null).passed);
        assert!(!run(json!([1]), Op::IsEmpty, Value::Null).passed);
    }

    /// An object has the declared object type.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn is_type_matches_declared_kind() {
        let v = run(
            json!({ "a": 1 }),
            Op::IsType {
                expected: JsonValueType::Object,
            },
            Value::Null,
        );
        assert!(v.passed);
    }

    /// Empty text, zero, and `null` are not truthy.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn is_truthy_matches_runtime_semantics() {
        assert!(run(json!("non-empty"), Op::IsTruthy, Value::Null).passed);
        assert!(!run(json!(""), Op::IsTruthy, Value::Null).passed);
        assert!(!run(json!(0), Op::IsTruthy, Value::Null).passed);
        assert!(!run(Value::Null, Op::IsTruthy, Value::Null).passed);
    }

    /// A zero baseline accepts only zero.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn within_pct_tolerance_handles_zero_baseline() {
        let op = Op::WithinPctTolerance { pct: 0.10 };
        assert!(run(json!(0.0), op.clone(), json!(0.0)).passed);
        assert!(!run(json!(0.01), op, json!(0.0)).passed);
    }

    /// Inverted percentiles are a configuration error.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn between_percentiles_rejects_invalid_bounds() {
        let err = evaluate_operator(
            &json!(0.5),
            &Op::BetweenPercentiles {
                lower_pct: 0.8,
                upper_pct: 0.2,
            },
            &Value::Null,
        )
        .unwrap_err();
        assert!(matches!(err, ExecError::OperatorInvalidConfig { .. }));
    }

    /// Identical distributions have no measurable divergence.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn divergence_kl_identical_distributions_below_threshold() {
        let v = run(
            json!([0.25, 0.25, 0.25, 0.25]),
            Op::DivergenceLessThan {
                metric: DivergenceMetric::Kl,
                threshold: 1e-6,
            },
            json!([0.25, 0.25, 0.25, 0.25]),
        );
        assert!(v.passed);
    }

    /// Identical vectors reach the highest similarity.
    ///
    /// # Panics
    /// Panics when a verdict or error differs.
    #[test]
    fn cosine_similarity_at_least_one_for_identical_vectors() {
        let v = run(
            json!([1.0, 0.0, 0.0]),
            Op::CosineSimilarityAtLeast { threshold: 0.99 },
            json!([1.0, 0.0, 0.0]),
        );
        assert!(v.passed);
    }
}
