//! Pre-DataFusion SQL safety floor.
//!
//! Runs before any provider is built or any durable job row is written: a purely
//! syntactic gate over the SQL text that rejects anything that is not a single
//! `SELECT` and any function call outside the allowlist. It maps violations to the
//! stable public `WYRD_VALA_*` query codes through the one `WyrdError::Vala`
//! delegate — it never touches the database, the catalog, or a tenant.

use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::time::Duration;

use chrono::{DateTime, Utc};
use datafusion::sql::parser::{DFParser, Statement as DfStatement};
use datafusion::sql::sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName,
    ObjectNamePart, Statement as SqlStatement, UnaryOperator, Value, Visit, Visitor,
};
use datafusion::sql::sqlparser::dialect::GenericDialect;
use datafusion::sql::sqlparser::parser::Parser;
use datafusion::sql::sqlparser::tokenizer::{Token, Tokenizer, Whitespace};
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::BifrostError as ValaError;
use wyrd_spec::vala::api::MAX_PREDICATE_BYTES;

/// Wall-clock budget for a sync query before the floor rejects it with 504.
pub const SYNC_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum rows a sync query may return before the floor rejects it with 413.
pub const MAX_SYNC_RESULT_ROWS: usize = 1_000_000;

/// Maximum serialized Arrow IPC bytes a sync query may return before 413.
pub const MAX_SYNC_RESULT_BYTES: usize = 256 * 1024 * 1024;

/// Scalar, aggregate, and window functions the floor permits. Any function whose
/// bare (last-segment) name is absent is rejected as unsupported SQL. Kept
/// deliberately broad for analytics while excluding arbitrary/side-effecting UDFs.
const ALLOWED_FUNCTIONS: &[&str] = &[
    // aggregates
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "median",
    "mode",
    "variance",
    "var_pop",
    "var_samp",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "corr",
    "covar_pop",
    "covar_samp",
    "array_agg",
    "string_agg",
    "bit_and",
    "bit_or",
    "bit_xor",
    "bool_and",
    "bool_or",
    "first_value",
    "last_value",
    "approx_distinct",
    "approx_median",
    "approx_percentile_cont",
    "approx_percentile_cont_with_weight",
    "grouping",
    // window
    "row_number",
    "rank",
    "dense_rank",
    "percent_rank",
    "cume_dist",
    "ntile",
    "lag",
    "lead",
    "nth_value",
    // math
    "abs",
    "acos",
    "acosh",
    "asin",
    "asinh",
    "atan",
    "atan2",
    "atanh",
    "cbrt",
    "ceil",
    "ceiling",
    "cos",
    "cosh",
    "cot",
    "degrees",
    "exp",
    "factorial",
    "floor",
    "gcd",
    "isnan",
    "iszero",
    "lcm",
    "ln",
    "log",
    "log10",
    "log2",
    "nanvl",
    "pi",
    "power",
    "pow",
    "radians",
    "random",
    "round",
    "signum",
    "sign",
    "sin",
    "sinh",
    "sqrt",
    "tan",
    "tanh",
    "trunc",
    "mod",
    // string
    "ascii",
    "bit_length",
    "btrim",
    "char_length",
    "character_length",
    "chr",
    "concat",
    "concat_ws",
    "ends_with",
    "initcap",
    "instr",
    "left",
    "length",
    "levenshtein",
    "lower",
    "lpad",
    "ltrim",
    "md5",
    "octet_length",
    "overlay",
    "position",
    "repeat",
    "replace",
    "reverse",
    "right",
    "rpad",
    "rtrim",
    "sha224",
    "sha256",
    "sha384",
    "sha512",
    "split_part",
    "starts_with",
    "strpos",
    "substr",
    "substring",
    "to_hex",
    "translate",
    "trim",
    "upper",
    "uuid",
    "regexp_like",
    "regexp_match",
    "regexp_replace",
    // conditional / null
    "coalesce",
    "greatest",
    "ifnull",
    "least",
    "nullif",
    "nvl",
    "nvl2",
    // date / time
    "current_date",
    "current_time",
    "current_timestamp",
    "date_bin",
    "date_part",
    "date_trunc",
    "datepart",
    "datetrunc",
    "extract",
    "from_unixtime",
    "make_date",
    "now",
    "to_char",
    "to_date",
    "to_local_time",
    "to_timestamp",
    "to_timestamp_micros",
    "to_timestamp_millis",
    "to_timestamp_nanos",
    "to_timestamp_seconds",
    "to_unixtime",
    // conversion / typing
    "arrow_cast",
    "arrow_typeof",
    "cast",
    "try_cast",
    // array / struct / map / variant
    "array_element",
    "array_length",
    "array_position",
    "array_slice",
    "cardinality",
    "get_field",
    "make_array",
    "named_struct",
    "struct",
    "unnest",
    "range",
    "variant_get",
    "variant_get_text",
    "variant_array_length",
    "to_json",
    "parse_json",
    "try_parse_json",
];

/// Scalar-only functions permitted inside typed `WHERE` predicates.
///
/// Strictly a subset of [`ALLOWED_FUNCTIONS`]: aggregates, window functions,
/// set-returning `unnest`/`range`, and non-deterministic functions are excluded.
const ALLOWED_PREDICATE_SCALARS: &[&str] = &[
    // math
    "abs",
    "ceil",
    "ceiling",
    "floor",
    "isnan",
    "iszero",
    "ln",
    "log",
    "log10",
    "log2",
    "mod",
    "round",
    "sign",
    "signum",
    "sqrt",
    "trunc",
    // string
    "ascii",
    "bit_length",
    "btrim",
    "char_length",
    "character_length",
    "concat",
    "concat_ws",
    "ends_with",
    "initcap",
    "instr",
    "left",
    "length",
    "lower",
    "lpad",
    "ltrim",
    "octet_length",
    "position",
    "regexp_like",
    "regexp_match",
    "replace",
    "reverse",
    "right",
    "rpad",
    "rtrim",
    "split_part",
    "starts_with",
    "strpos",
    "substr",
    "substring",
    "to_hex",
    "translate",
    "trim",
    "upper",
    // conditional / null
    "coalesce",
    "greatest",
    "ifnull",
    "least",
    "nullif",
    "nvl",
    "nvl2",
    // date / time pure extractors
    "date_part",
    "date_trunc",
    "datepart",
    "datetrunc",
    "extract",
    "to_timestamp",
    "to_timestamp_micros",
    "to_timestamp_millis",
    "to_timestamp_nanos",
    "to_timestamp_seconds",
    "to_unixtime",
    // array / struct / variant pure readers
    "array_element",
    "array_length",
    "array_position",
    "cardinality",
    "get_field",
    "variant_get",
    "variant_get_text",
    "to_json",
    "try_parse_json",
];

/// Classification of one column exposed to a typed domain predicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    /// Text / string identifier column (e.g. `status`, `service_name`, `execution_id`).
    Text,
    /// Numeric scalar column (e.g. `duration_ms`, `status_code`, `double_value`).
    Number,
    /// Timestamp column (e.g. `recorded_at`, `started_at`, `time_unix_nano`).
    Timestamp,
    /// Boolean column usable directly as a boolean predicate operand.
    Bool,
    /// Bifrost Variant/JSON column supporting literal `->` and `->>` path access.
    Variant,
}

/// Domain column allowlist for [`compile_predicate`].
///
/// Each domain (Verify, Observe Logs, Observe Traces/Spans, Observe Metrics)
/// constructs one [`PredicateSchema`] naming only the columns the caller is
/// authorized to inspect. Unknown or denied columns fail before Oracle execution
/// with `WYRD_VALA_400_QUERY_INVALID_SQL`.
#[derive(Debug, Clone)]
pub struct PredicateSchema {
    columns: Vec<(String, ColumnKind)>,
}

impl PredicateSchema {
    /// Construct a predicate schema from `(column_name, kind)` pairs.
    #[must_use]
    pub fn new(columns: impl IntoIterator<Item = (impl Into<String>, ColumnKind)>) -> Self {
        Self {
            columns: columns
                .into_iter()
                .map(|(name, kind)| (name.into(), kind))
                .collect(),
        }
    }

    /// Look up the [`ColumnKind`] for `name`, if permitted by this domain.
    #[must_use]
    pub fn kind_of(&self, name: &str) -> Option<ColumnKind> {
        self.columns
            .iter()
            .find(|(col, _)| col == name)
            .map(|(_, kind)| *kind)
    }
}

/// Resolved chart bucket interval targeting ~120 human-readable buckets across
/// an absolute half-open time range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BucketInterval {
    /// SQL interval literal (for example `"5 minutes"`), safe for `date_bin($n::interval, ...)`.
    pub sql_interval: &'static str,
    /// Bucket width in milliseconds.
    pub width_ms: i64,
}

/// Standard human-readable bucket steps, ascending by width.
const BUCKET_STEPS: &[BucketInterval] = &[
    BucketInterval {
        sql_interval: "1 second",
        width_ms: 1_000,
    },
    BucketInterval {
        sql_interval: "5 seconds",
        width_ms: 5_000,
    },
    BucketInterval {
        sql_interval: "10 seconds",
        width_ms: 10_000,
    },
    BucketInterval {
        sql_interval: "15 seconds",
        width_ms: 15_000,
    },
    BucketInterval {
        sql_interval: "30 seconds",
        width_ms: 30_000,
    },
    BucketInterval {
        sql_interval: "1 minute",
        width_ms: 60_000,
    },
    BucketInterval {
        sql_interval: "2 minutes",
        width_ms: 120_000,
    },
    BucketInterval {
        sql_interval: "5 minutes",
        width_ms: 300_000,
    },
    BucketInterval {
        sql_interval: "10 minutes",
        width_ms: 600_000,
    },
    BucketInterval {
        sql_interval: "15 minutes",
        width_ms: 900_000,
    },
    BucketInterval {
        sql_interval: "30 minutes",
        width_ms: 1_800_000,
    },
    BucketInterval {
        sql_interval: "1 hour",
        width_ms: 3_600_000,
    },
    BucketInterval {
        sql_interval: "2 hours",
        width_ms: 7_200_000,
    },
    BucketInterval {
        sql_interval: "3 hours",
        width_ms: 10_800_000,
    },
    BucketInterval {
        sql_interval: "6 hours",
        width_ms: 21_600_000,
    },
    BucketInterval {
        sql_interval: "12 hours",
        width_ms: 43_200_000,
    },
    BucketInterval {
        sql_interval: "1 day",
        width_ms: 86_400_000,
    },
    BucketInterval {
        sql_interval: "7 days",
        width_ms: 604_800_000,
    },
];

/// Resolve one human-readable [`BucketInterval`] for `[from, to)` targeting
/// approximately 120 buckets. Shared across Verify and Observe so synchronized
/// charts align on the exact same bucket grid.
#[must_use]
pub fn resolve_bucket_interval(from: DateTime<Utc>, to: DateTime<Utc>) -> BucketInterval {
    let span_ms = (to - from).num_milliseconds().max(1);
    let target_ms = (span_ms + 119) / 120;
    for step in BUCKET_STEPS {
        if step.width_ms >= target_ms {
            return *step;
        }
    }
    BUCKET_STEPS[BUCKET_STEPS.len() - 1]
}

/// Maximum grid buckets permitted by [`BucketInterval::starts`] before explicit refusal.
pub const MAX_BUCKET_GRID_POINTS: usize = 2_048;

impl BucketInterval {
    /// Generate the ordered inclusive UTC bucket start instants covering
    /// `[from, to)` anchored at `from` — matching `date_bin($interval, col, $from::timestamptz)`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] when `from >= to`, the bucket width
    /// is non-positive, timestamp arithmetic overflows, or the resulting grid
    /// would exceed [`MAX_BUCKET_GRID_POINTS`].
    pub fn starts(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<DateTime<Utc>>, WyrdError> {
        if from >= to {
            return Err(WyrdError::Validation {
                message: "`from` must precede `to`".to_owned(),
                details: serde_json::json!({ "field": "from" }),
            });
        }
        if self.width_ms <= 0 {
            return Err(WyrdError::Validation {
                message: "bucket interval width must be positive".to_owned(),
                details: serde_json::json!({ "width_ms": self.width_ms }),
            });
        }
        let step = chrono::Duration::try_milliseconds(self.width_ms).ok_or_else(|| {
            WyrdError::Validation {
                message: "bucket interval width overflows duration".to_owned(),
                details: serde_json::json!({ "width_ms": self.width_ms }),
            }
        })?;
        let mut starts = Vec::new();
        let mut cur = from;
        while cur < to {
            if starts.len() >= MAX_BUCKET_GRID_POINTS {
                return Err(WyrdError::Validation {
                    message: format!(
                        "bucket grid exceeds the maximum of {MAX_BUCKET_GRID_POINTS} buckets"
                    ),
                    details: serde_json::json!({ "max_buckets": MAX_BUCKET_GRID_POINTS }),
                });
            }
            starts.push(cur);
            cur = cur
                .checked_add_signed(step)
                .ok_or_else(|| WyrdError::Validation {
                    message: "bucket grid timestamp overflow".to_owned(),
                    details: serde_json::json!({ "width_ms": self.width_ms }),
                })?;
        }
        Ok(starts)
    }
}

/// Validated canonical SQL predicate and the exact set of authorized schema
/// column identifiers referenced by it during the single validation traversal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompiledPredicate {
    /// Canonical SQL expression (empty when input was blank).
    pub sql: String,
    /// Resolved schema column identifiers referenced in the expression.
    pub columns: BTreeSet<String>,
}

/// Validate and compile one domain-scoped `WHERE` predicate into a
/// [`CompiledPredicate`] containing both canonical SQL and exact referenced
/// column identifiers in one parse and validation pass.
///
/// # Errors
/// Returns [`WyrdError::Vala`] carrying `WYRD_VALA_400_QUERY_INVALID_SQL` when
/// `expression` exceeds [`MAX_PREDICATE_BYTES`], fails to parse as one boolean
/// expression, references a column outside `schema`, or uses a refused
/// construct.
pub fn compile_predicate_with_columns(
    expression: &str,
    schema: &PredicateSchema,
) -> Result<CompiledPredicate, WyrdError> {
    let Some(parsed) = parse_predicate_expr(expression)? else {
        return Ok(CompiledPredicate::default());
    };
    let mut columns = BTreeSet::new();
    let ty = check_expr(&parsed, PredicateMode::Domain(schema), &mut columns)?;
    if ty != ExprType::Bool {
        return Err(invalid_sql(
            "a predicate must evaluate to a boolean expression".to_owned(),
        ));
    }
    Ok(CompiledPredicate {
        sql: parsed.to_string(),
        columns,
    })
}

/// Validate and compile one domain-scoped `WHERE` predicate into
/// canonical SQL without concatenating unvalidated user text.
///
/// Delegates to [`compile_predicate_with_columns`].
///
/// # Errors
/// Returns [`WyrdError::Vala`] carrying `WYRD_VALA_400_QUERY_INVALID_SQL` when
/// `expression` exceeds [`MAX_PREDICATE_BYTES`], fails to parse as one boolean
/// expression, references a column outside `schema`, or uses a refused
/// construct.
pub fn compile_predicate(expression: &str, schema: &PredicateSchema) -> Result<String, WyrdError> {
    compile_predicate_with_columns(expression, schema).map(|compiled| compiled.sql)
}

/// Tokenize and parse a single predicate expression after enforcing the raw
/// UTF-8 byte limit and rejecting comments, placeholders, semicolons, and
/// trailing tokens.
///
/// # Errors
/// Returns [`ValaError::QueryInvalidSql`] when the input exceeds
/// [`MAX_PREDICATE_BYTES`], fails tokenization or expression parsing, contains
/// comments, placeholders, or semicolons, or has trailing tokens.
fn parse_predicate_expr(expression: &str) -> Result<Option<Expr>, WyrdError> {
    if expression.len() > MAX_PREDICATE_BYTES {
        return Err(invalid_sql(format!(
            "the predicate is {} bytes; the limit is {MAX_PREDICATE_BYTES}",
            expression.len()
        )));
    }
    if expression.trim().is_empty() {
        return Ok(None);
    }
    let dialect = GenericDialect {};
    let tokens = Tokenizer::new(&dialect, expression)
        .tokenize()
        .map_err(|error| invalid_sql(format!("parse error: {error}")))?;
    for token in &tokens {
        match token {
            Token::Whitespace(
                Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_),
            ) => {
                return Err(invalid_sql(
                    "a predicate cannot contain comments".to_owned(),
                ));
            }
            Token::Placeholder(_) => {
                return Err(invalid_sql(
                    "a predicate cannot contain parameters".to_owned(),
                ));
            }
            Token::SemiColon => {
                return Err(invalid_sql(
                    "a predicate is one expression, not a statement".to_owned(),
                ));
            }
            _ => {}
        }
    }
    let mut parser = Parser::new(&dialect).with_tokens(tokens);
    let parsed = parser
        .parse_expr()
        .map_err(|error| invalid_sql(format!("parse error: {error}")))?;
    let rest = parser.peek_token();
    if rest.token != Token::EOF {
        return Err(invalid_sql(format!(
            "unexpected `{}` after the predicate",
            rest.token
        )));
    }
    Ok(Some(parsed))
}

/// Static type class inferred for a predicate AST expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExprType {
    /// Boolean truth value.
    Bool,
    /// Textual string value.
    Text,
    /// Exact integer scalar value (e.g. integer literal or count/index result).
    Int,
    /// General numeric value (including fractional literals and numeric columns).
    Number,
    /// Timestamp value.
    Timestamp,
    /// Raw JSON/Variant container (must be extracted with `->` / `->>` before comparisons).
    Variant,
    /// Array of text values (e.g. returned by `regexp_match`).
    TextArray,
    /// SQL `NULL` literal.
    Null,
    /// Polymorphic non-container scalar returned only by generic null/struct extractors
    /// or caller-authorized columns in [`PredicateMode::Generic`].
    AnyScalar,
}

/// Column authorization and grammar mode for the shared predicate validator.
#[derive(Clone, Copy)]
enum PredicateMode<'a> {
    /// Typed domain predicate allowing allowlisted scalar functions and Variant paths.
    Domain(&'a PredicateSchema),
    /// Generic table predicate allowing only caller-admitted columns and base boolean operators.
    Generic(&'a dyn Fn(&str) -> bool),
}

impl ExprType {
    /// Whether this expression is a container type that cannot be compared directly as a scalar.
    const fn is_container(self) -> bool {
        matches!(self, Self::Variant | Self::TextArray)
    }

    /// Whether this expression can serve as a text argument.
    const fn is_text_like(self) -> bool {
        matches!(self, Self::Text | Self::AnyScalar | Self::Null)
    }

    /// Whether this expression can serve as an exact integer argument.
    const fn is_int_like(self) -> bool {
        matches!(self, Self::Int | Self::Null)
    }

    /// Whether this expression can serve as a numeric argument.
    const fn is_numeric_like(self) -> bool {
        matches!(
            self,
            Self::Int | Self::Number | Self::AnyScalar | Self::Null
        )
    }

    /// Whether this expression can serve as a timestamp argument.
    const fn is_timestamp_like(self) -> bool {
        matches!(
            self,
            Self::Timestamp | Self::Text | Self::AnyScalar | Self::Null
        )
    }

    /// Whether two expressions can be compared with `=`, `!=`, `<`, `<=`, `>`, `>=`.
    const fn comparable_with(self, other: Self) -> bool {
        if self.is_container() || other.is_container() {
            return false;
        }
        if matches!(self, Self::Null | Self::AnyScalar)
            || matches!(other, Self::Null | Self::AnyScalar)
        {
            return true;
        }
        matches!(
            (self, other),
            (Self::Bool, Self::Bool)
                | (Self::Int | Self::Number, Self::Int | Self::Number)
                | (Self::Text | Self::Timestamp, Self::Text | Self::Timestamp)
        )
    }

    /// Unify two branch types of a polymorphic conditional/null function
    /// (`coalesce`, `greatest`, `least`, `ifnull`, `nvl`, `nvl2`), preserving
    /// concrete scalar types instead of erasing to `AnyScalar`.
    const fn unify_branch(self, other: Self) -> Option<Self> {
        if self.is_container() || other.is_container() {
            return None;
        }
        match (self, other) {
            (Self::Null | Self::AnyScalar, x) | (x, Self::Null | Self::AnyScalar) => Some(x),
            (Self::Bool, Self::Bool) => Some(Self::Bool),
            (Self::Int, Self::Int) => Some(Self::Int),
            (Self::Int | Self::Number, Self::Int | Self::Number) => Some(Self::Number),
            (Self::Text, Self::Text) => Some(Self::Text),
            (Self::Timestamp | Self::Text, Self::Timestamp) | (Self::Timestamp, Self::Text) => {
                Some(Self::Timestamp)
            }
            _ => None,
        }
    }
}

/// Whether `ty` is an admissible boolean operand under `mode`.
///
/// Domain mode requires a concrete `Bool` expression; generic mode also admits
/// an untyped authorized column (`AnyScalar`) so boolean columns compose with
/// `NOT`, `AND`, `OR`, and `IS [NOT] TRUE/FALSE`, while still rejecting
/// non-boolean literals such as strings and numbers.
const fn is_bool_operand(ty: ExprType, mode: PredicateMode<'_>) -> bool {
    matches!(ty, ExprType::Bool)
        || (matches!(mode, PredicateMode::Generic(_)) && matches!(ty, ExprType::AnyScalar))
}

/// Resolve an identifier's normalized name: unquoted names fold to lowercase,
/// quoted names stay exact.
fn normalized_ident_name(ident: &Ident) -> String {
    if ident.quote_style.is_some() {
        ident.value.clone()
    } else {
        ident.value.to_ascii_lowercase()
    }
}

/// Validate one AST node under `mode`, recording every resolved authorized
/// column identifier into `columns` and returning the inferred [`ExprType`].
///
/// # Errors
/// Returns [`ValaError::QueryInvalidSql`] for any disallowed construct, unknown
/// column, or incompatible operand type.
fn check_expr(
    expr: &Expr,
    mode: PredicateMode<'_>,
    columns: &mut BTreeSet<String>,
) -> Result<ExprType, WyrdError> {
    match expr {
        Expr::Identifier(ident) => match mode {
            PredicateMode::Domain(schema) => {
                let kind = lookup_schema_column(ident, schema, columns)?;
                Ok(match kind {
                    ColumnKind::Text => ExprType::Text,
                    ColumnKind::Number => ExprType::Number,
                    ColumnKind::Timestamp => ExprType::Timestamp,
                    ColumnKind::Bool => ExprType::Bool,
                    ColumnKind::Variant => ExprType::Variant,
                })
            }
            PredicateMode::Generic(column) => {
                let name = normalized_ident_name(ident);
                if column(&name) {
                    columns.insert(name);
                    Ok(ExprType::AnyScalar)
                } else {
                    Err(invalid_sql(format!(
                        "`{name}` is not a column of this table"
                    )))
                }
            }
        },
        Expr::Value(value) if matches!(value.value, Value::Placeholder(_)) => Err(invalid_sql(
            "a predicate cannot contain parameters".to_owned(),
        )),
        Expr::Value(value) => Ok(match &value.value {
            Value::Boolean(_) => ExprType::Bool,
            Value::SingleQuotedString(_)
            | Value::DoubleQuotedString(_)
            | Value::DollarQuotedString(_)
            | Value::EscapedStringLiteral(_)
            | Value::SingleQuotedByteStringLiteral(_)
            | Value::DoubleQuotedByteStringLiteral(_)
            | Value::NationalStringLiteral(_)
            | Value::HexStringLiteral(_) => ExprType::Text,
            Value::Number(raw, _) => {
                if !raw.contains('.')
                    && !raw.contains('e')
                    && !raw.contains('E')
                    && raw.parse::<i64>().is_ok()
                {
                    ExprType::Int
                } else {
                    ExprType::Number
                }
            }
            Value::Null => ExprType::Null,
            _ => ExprType::AnyScalar,
        }),
        Expr::TypedString(_) => Ok(ExprType::Timestamp),
        Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And | BinaryOperator::Or => {
                if !is_bool_operand(check_expr(left, mode, columns)?, mode)
                    || !is_bool_operand(check_expr(right, mode, columns)?, mode)
                {
                    return Err(invalid_sql(format!("`{op}` requires boolean operands")));
                }
                Ok(ExprType::Bool)
            }
            BinaryOperator::Eq | BinaryOperator::NotEq => {
                let lt = check_expr(left, mode, columns)?;
                let rt = check_expr(right, mode, columns)?;
                if !lt.comparable_with(rt) {
                    return Err(invalid_sql(format!(
                        "incompatible operand types for `{op}` in `{expr}`"
                    )));
                }
                Ok(ExprType::Bool)
            }
            BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq => {
                let lt = check_expr(left, mode, columns)?;
                let rt = check_expr(right, mode, columns)?;
                if lt == ExprType::Bool || rt == ExprType::Bool || !lt.comparable_with(rt) {
                    return Err(invalid_sql(format!(
                        "incompatible operand types for ordering `{op}` in `{expr}`"
                    )));
                }
                Ok(ExprType::Bool)
            }
            BinaryOperator::Arrow => match mode {
                PredicateMode::Domain(schema) => {
                    check_variant_chain(left, schema, columns)?;
                    check_variant_key(right)?;
                    Ok(ExprType::Variant)
                }
                PredicateMode::Generic(_) => Err(refused(expr)),
            },
            BinaryOperator::LongArrow => match mode {
                PredicateMode::Domain(schema) => {
                    check_variant_chain(left, schema, columns)?;
                    check_variant_key(right)?;
                    Ok(ExprType::Text)
                }
                PredicateMode::Generic(_) => Err(refused(expr)),
            },
            _ => Err(refused(expr)),
        },
        Expr::UnaryOp { op, expr: operand } => match op {
            UnaryOperator::Not => {
                if !is_bool_operand(check_expr(operand, mode, columns)?, mode) {
                    return Err(invalid_sql("`NOT` requires a boolean operand".to_owned()));
                }
                Ok(ExprType::Bool)
            }
            UnaryOperator::Minus | UnaryOperator::Plus => {
                let ty = check_expr(operand, mode, columns)?;
                if !ty.is_numeric_like() {
                    return Err(invalid_sql(format!(
                        "unary `{op}` requires a numeric operand"
                    )));
                }
                Ok(if ty == ExprType::Int {
                    ExprType::Int
                } else {
                    ExprType::Number
                })
            }
            _ => Err(refused(expr)),
        },
        Expr::Nested(inner) => check_expr(inner, mode, columns),
        Expr::IsNull(inner) | Expr::IsNotNull(inner) => {
            check_expr(inner, mode, columns)?;
            Ok(ExprType::Bool)
        }
        Expr::IsTrue(inner)
        | Expr::IsNotTrue(inner)
        | Expr::IsFalse(inner)
        | Expr::IsNotFalse(inner) => {
            if !is_bool_operand(check_expr(inner, mode, columns)?, mode) {
                return Err(invalid_sql(format!("`{expr}` requires a boolean operand")));
            }
            Ok(ExprType::Bool)
        }
        Expr::InList {
            expr: tested, list, ..
        } => {
            let tt = check_expr(tested, mode, columns)?;
            if tt.is_container() {
                return Err(invalid_sql(format!(
                    "`IN` cannot compare non-scalar `{tested}` directly"
                )));
            }
            for item in list {
                if !is_literal(item) {
                    return Err(invalid_sql(format!(
                        "`IN` lists hold literals only, not `{item}`"
                    )));
                }
                let it = check_expr(item, mode, columns)?;
                if !tt.comparable_with(it) {
                    return Err(invalid_sql(format!(
                        "`IN` item `{item}` does not match the type of `{tested}`"
                    )));
                }
            }
            Ok(ExprType::Bool)
        }
        Expr::Between {
            expr: tested,
            low,
            high,
            ..
        } => {
            let tt = check_expr(tested, mode, columns)?;
            let lt = check_expr(low, mode, columns)?;
            let ht = check_expr(high, mode, columns)?;
            if tt == ExprType::Bool
                || !tt.comparable_with(lt)
                || !tt.comparable_with(ht)
                || !lt.comparable_with(ht)
            {
                return Err(invalid_sql(format!(
                    "`BETWEEN` operand types are incompatible in `{expr}`"
                )));
            }
            Ok(ExprType::Bool)
        }
        Expr::Like {
            any: false,
            expr: tested,
            pattern,
            escape_char,
            ..
        }
        | Expr::ILike {
            any: false,
            expr: tested,
            pattern,
            escape_char,
            ..
        } => {
            let tt = check_expr(tested, mode, columns)?;
            let pt = check_expr(pattern, mode, columns)?;
            if !tt.is_text_like() || !pt.is_text_like() {
                return Err(invalid_sql(format!(
                    "`LIKE`/`ILIKE` requires text operands in `{expr}`"
                )));
            }
            if let Some(escape) = escape_char.as_deref()
                && !check_expr(escape, mode, columns)?.is_text_like()
            {
                return Err(invalid_sql(
                    "`ESCAPE` clause must be a text expression".to_owned(),
                ));
            }
            Ok(ExprType::Bool)
        }
        Expr::Function(function) => match mode {
            PredicateMode::Domain(schema) => check_domain_function(function, schema, columns),
            PredicateMode::Generic(_) => Err(refused(expr)),
        },
        _ => Err(refused(expr)),
    }
}

/// Argument expectation for one allowlisted predicate scalar function parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgExpectation {
    Text,
    Int,
    Number,
    Timestamp,
    Variant,
    TextArray,
    Struct,
    AnyScalar,
}

impl ArgExpectation {
    const fn matches(self, ty: ExprType) -> bool {
        match self {
            Self::Text => ty.is_text_like(),
            Self::Int => ty.is_int_like(),
            Self::Number => ty.is_numeric_like(),
            Self::Timestamp => ty.is_timestamp_like(),
            Self::Variant => matches!(ty, ExprType::Variant | ExprType::Null),
            Self::TextArray => matches!(ty, ExprType::TextArray | ExprType::Null),
            Self::Struct => matches!(ty, ExprType::Null),
            Self::AnyScalar => !ty.is_container(),
        }
    }
}

/// Positional or uniform argument type shape for an allowlisted scalar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgShape {
    /// Every argument satisfies the same expectation.
    Uniform(ArgExpectation),
    /// Exact per-position expectations (`args[i]` matches `slice[i]`).
    Positional(&'static [ArgExpectation]),
    /// Fixed prefix expectations followed by a uniform variadic tail.
    PrefixVariadic(&'static [ArgExpectation], ArgExpectation),
}

impl ArgShape {
    const fn expectation_at(self, index: usize) -> ArgExpectation {
        match self {
            Self::Uniform(exp) => exp,
            Self::Positional(slice) => slice[index],
            Self::PrefixVariadic(prefix, tail) => {
                if index < prefix.len() {
                    prefix[index]
                } else {
                    tail
                }
            }
        }
    }
}

/// Closed signature `(min_args, max_args, arg_shape, return_type)` for every
/// scalar in [`ALLOWED_PREDICATE_SCALARS`].
fn predicate_scalar_signature(name: &str) -> Option<(usize, usize, ArgShape, ExprType)> {
    const TEXT_NUM: &[ArgExpectation] = &[ArgExpectation::Text, ArgExpectation::Number];
    const TEXT_NUM_TEXT: &[ArgExpectation] = &[
        ArgExpectation::Text,
        ArgExpectation::Number,
        ArgExpectation::Text,
    ];
    const TEXT_NUM_NUM: &[ArgExpectation] = &[
        ArgExpectation::Text,
        ArgExpectation::Number,
        ArgExpectation::Number,
    ];
    const TEXT_TEXT_NUM: &[ArgExpectation] = &[
        ArgExpectation::Text,
        ArgExpectation::Text,
        ArgExpectation::Number,
    ];
    const TEXT_TS: &[ArgExpectation] = &[ArgExpectation::Text, ArgExpectation::Timestamp];
    const TEXT_PREFIX: &[ArgExpectation] = &[ArgExpectation::Text];
    const VARIANT_TEXT: &[ArgExpectation] = &[ArgExpectation::Variant, ArgExpectation::Text];
    const TEXT_ARRAY_INT: &[ArgExpectation] = &[ArgExpectation::TextArray, ArgExpectation::Int];
    const TEXT_ARRAY_TEXT_INT: &[ArgExpectation] = &[
        ArgExpectation::TextArray,
        ArgExpectation::Text,
        ArgExpectation::Int,
    ];
    const STRUCT_TEXT: &[ArgExpectation] = &[ArgExpectation::Struct, ArgExpectation::Text];

    Some(match name {
        // 1-arg math -> Number
        "abs" | "ceil" | "ceiling" | "floor" | "ln" | "log10" | "log2" | "sign" | "signum"
        | "sqrt" => (
            1,
            1,
            ArgShape::Uniform(ArgExpectation::Number),
            ExprType::Number,
        ),
        // 1..=2-arg math -> Number
        "log" | "round" | "trunc" => (
            1,
            2,
            ArgShape::Uniform(ArgExpectation::Number),
            ExprType::Number,
        ),
        // 2-arg math -> Number
        "mod" => (
            2,
            2,
            ArgShape::Uniform(ArgExpectation::Number),
            ExprType::Number,
        ),
        // 1-arg numeric predicate -> Bool
        "isnan" | "iszero" => (
            1,
            1,
            ArgShape::Uniform(ArgExpectation::Number),
            ExprType::Bool,
        ),
        // 1-arg string -> Text
        "initcap" | "lower" | "reverse" | "upper" => (
            1,
            1,
            ArgShape::Uniform(ArgExpectation::Text),
            ExprType::Text,
        ),
        // 1-arg string -> Number
        "ascii" | "bit_length" | "char_length" | "character_length" | "length" | "octet_length" => {
            (
                1,
                1,
                ArgShape::Uniform(ArgExpectation::Text),
                ExprType::Number,
            )
        }
        // 1..=2-arg trim -> Text
        "btrim" | "ltrim" | "rtrim" | "trim" => (
            1,
            2,
            ArgShape::Uniform(ArgExpectation::Text),
            ExprType::Text,
        ),
        // 2-arg string predicates -> Bool
        "starts_with" | "ends_with" => (
            2,
            2,
            ArgShape::Uniform(ArgExpectation::Text),
            ExprType::Bool,
        ),
        // 2..=3-arg regex predicate -> Bool
        "regexp_like" => (
            2,
            3,
            ArgShape::Uniform(ArgExpectation::Text),
            ExprType::Bool,
        ),
        // 2..=3-arg regex match -> TextArray
        "regexp_match" => (
            2,
            3,
            ArgShape::Uniform(ArgExpectation::Text),
            ExprType::TextArray,
        ),
        // 2-arg string search -> Number
        "instr" | "position" | "strpos" => (
            2,
            2,
            ArgShape::Uniform(ArgExpectation::Text),
            ExprType::Number,
        ),
        // Positional string slicing & padding
        "left" | "right" => (2, 2, ArgShape::Positional(TEXT_NUM), ExprType::Text),
        "lpad" | "rpad" => (2, 3, ArgShape::Positional(TEXT_NUM_TEXT), ExprType::Text),
        "substr" | "substring" => (2, 3, ArgShape::Positional(TEXT_NUM_NUM), ExprType::Text),
        "replace" | "translate" => (
            3,
            3,
            ArgShape::Uniform(ArgExpectation::Text),
            ExprType::Text,
        ),
        "split_part" => (3, 3, ArgShape::Positional(TEXT_TEXT_NUM), ExprType::Text),
        "to_hex" => (
            1,
            1,
            ArgShape::Uniform(ArgExpectation::Number),
            ExprType::Text,
        ),
        "concat" => (
            1,
            32,
            ArgShape::Uniform(ArgExpectation::AnyScalar),
            ExprType::Text,
        ),
        "concat_ws" => (
            2,
            32,
            ArgShape::PrefixVariadic(TEXT_PREFIX, ArgExpectation::AnyScalar),
            ExprType::Text,
        ),
        // Conditional / null functions
        "coalesce" | "greatest" | "least" => (
            2,
            32,
            ArgShape::Uniform(ArgExpectation::AnyScalar),
            ExprType::AnyScalar,
        ),
        "ifnull" | "nullif" | "nvl" => (
            2,
            2,
            ArgShape::Uniform(ArgExpectation::AnyScalar),
            ExprType::AnyScalar,
        ),
        "nvl2" => (
            3,
            3,
            ArgShape::Uniform(ArgExpectation::AnyScalar),
            ExprType::AnyScalar,
        ),
        // Date/time pure extractors
        "date_part" | "datepart" | "extract" => {
            (2, 2, ArgShape::Positional(TEXT_TS), ExprType::Number)
        }
        "date_trunc" | "datetrunc" => (2, 2, ArgShape::Positional(TEXT_TS), ExprType::Timestamp),
        "to_timestamp"
        | "to_timestamp_micros"
        | "to_timestamp_millis"
        | "to_timestamp_nanos"
        | "to_timestamp_seconds" => (
            1,
            1,
            ArgShape::Uniform(ArgExpectation::AnyScalar),
            ExprType::Timestamp,
        ),
        "to_unixtime" => (
            1,
            1,
            ArgShape::Uniform(ArgExpectation::Timestamp),
            ExprType::Number,
        ),
        // Array / struct / variant pure readers
        "array_element" => (2, 2, ArgShape::Positional(TEXT_ARRAY_INT), ExprType::Text),
        "get_field" => (2, 2, ArgShape::Positional(STRUCT_TEXT), ExprType::AnyScalar),
        "array_length" => (1, 2, ArgShape::Positional(TEXT_ARRAY_INT), ExprType::Int),
        "cardinality" => (
            1,
            1,
            ArgShape::Uniform(ArgExpectation::TextArray),
            ExprType::Int,
        ),
        "array_position" => (
            2,
            3,
            ArgShape::Positional(TEXT_ARRAY_TEXT_INT),
            ExprType::Int,
        ),
        "variant_get" => (2, 2, ArgShape::Positional(VARIANT_TEXT), ExprType::Variant),
        "variant_get_text" => (2, 2, ArgShape::Positional(VARIANT_TEXT), ExprType::Text),
        "to_json" => (
            1,
            1,
            ArgShape::Uniform(ArgExpectation::Variant),
            ExprType::Text,
        ),
        "try_parse_json" => (
            1,
            1,
            ArgShape::Uniform(ArgExpectation::Text),
            ExprType::Variant,
        ),
        _ => return None,
    })
}

/// Validate a scalar function call inside a typed domain predicate: checks
/// allowlist membership, exact argument count, positional operand types, and return type.
///
/// # Errors
/// Returns [`ValaError::QueryInvalidSql`] when the function uses window or
/// aggregate clauses, is outside [`ALLOWED_PREDICATE_SCALARS`], or receives
/// disallowed or mistyped arguments.
fn check_domain_function(
    function: &datafusion::sql::sqlparser::ast::Function,
    schema: &PredicateSchema,
    columns: &mut BTreeSet<String>,
) -> Result<ExprType, WyrdError> {
    if function.over.is_some() || function.filter.is_some() || !function.within_group.is_empty() {
        return Err(invalid_sql(format!(
            "window or aggregate clause on `{}` is not permitted in a predicate",
            function.name
        )));
    }
    let full = object_name_to_string(&function.name).to_ascii_lowercase();
    let name = full.rsplit('.').next().unwrap_or(full.as_str()).to_owned();
    if !ALLOWED_PREDICATE_SCALARS.contains(&name.as_str()) {
        return Err(invalid_sql(format!(
            "function `{name}` is not permitted in a predicate"
        )));
    }
    let Some((min_args, max_args, arg_shape, return_type)) = predicate_scalar_signature(&name)
    else {
        return Err(invalid_sql(format!(
            "function `{name}` is not permitted in a predicate"
        )));
    };
    let FunctionArguments::List(arg_list) = &function.args else {
        return Err(invalid_sql(format!(
            "arguments of `{name}` are not permitted in a predicate"
        )));
    };
    if arg_list.duplicate_treatment.is_some() || !arg_list.clauses.is_empty() {
        return Err(invalid_sql(format!(
            "modifier on `{name}` is not permitted in a predicate"
        )));
    }
    let argc = arg_list.args.len();
    if !(min_args..=max_args).contains(&argc) {
        return Err(invalid_sql(format!(
            "function `{name}` expects between {min_args} and {max_args} argument(s), got {argc}"
        )));
    }
    let mut arg_types = Vec::with_capacity(argc);
    for (idx, arg) in arg_list.args.iter().enumerate() {
        let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = arg else {
            return Err(invalid_sql(format!(
                "argument `{arg}` of `{name}` is not permitted in a predicate"
            )));
        };
        let arg_ty = check_expr(expr, PredicateMode::Domain(schema), columns)?;
        if !arg_shape.expectation_at(idx).matches(arg_ty) {
            return Err(invalid_sql(format!(
                "argument `{expr}` at position {} has incompatible type for `{name}`",
                idx + 1
            )));
        }
        arg_types.push(arg_ty);
    }
    let resolved_return = match name.as_str() {
        "coalesce" | "greatest" | "least" | "ifnull" | "nvl" => {
            let mut acc = ExprType::Null;
            for ty in arg_types {
                acc = acc.unify_branch(ty).ok_or_else(|| {
                    invalid_sql(format!("arguments of `{name}` have incompatible types"))
                })?;
            }
            acc
        }
        "nullif" => {
            if !arg_types[0].comparable_with(arg_types[1]) {
                return Err(invalid_sql(
                    "arguments of `nullif` have incompatible types".to_owned(),
                ));
            }
            arg_types[0]
        }
        "nvl2" => arg_types[1].unify_branch(arg_types[2]).ok_or_else(|| {
            invalid_sql("branch arguments of `nvl2` have incompatible types".to_owned())
        })?,
        _ => return_type,
    };
    Ok(resolved_return)
}

/// Validate the left-hand side of a Variant extraction (`->` or `->>`): must be
/// either an authorized [`ColumnKind::Variant`] column or another `->` chain.
///
/// # Errors
/// Returns [`ValaError::QueryInvalidSql`] when the base expression is not an
/// authorized Variant column or valid `->` path chain.
fn check_variant_chain(
    expr: &Expr,
    schema: &PredicateSchema,
    columns: &mut BTreeSet<String>,
) -> Result<(), WyrdError> {
    match expr {
        Expr::Identifier(ident) => {
            if lookup_schema_column(ident, schema, columns)? != ColumnKind::Variant {
                return Err(invalid_sql(format!(
                    "`{ident}` is not a Variant column and cannot be indexed with `->` or `->>`"
                )));
            }
            Ok(())
        }
        Expr::Nested(inner) => check_variant_chain(inner, schema, columns),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Arrow,
            right,
        } => {
            check_variant_chain(left, schema, columns)?;
            check_variant_key(right)
        }
        _ => Err(invalid_sql(format!(
            "`{expr}` is not a valid Variant path base"
        ))),
    }
}

/// Validate the right-hand side of a Variant extraction (`->` or `->>`): must be
/// a literal string key or non-negative integer array index.
///
/// # Errors
/// Returns [`ValaError::QueryInvalidSql`] when the key is not a string literal
/// or non-negative integer literal.
fn check_variant_key(expr: &Expr) -> Result<(), WyrdError> {
    match expr {
        Expr::Value(value) => match &value.value {
            Value::SingleQuotedString(_) => Ok(()),
            Value::Number(num, _) if num.parse::<usize>().is_ok() => Ok(()),
            _ => Err(invalid_sql(format!(
                "Variant path key `{expr}` must be a string literal or non-negative integer"
            ))),
        },
        _ => Err(invalid_sql(format!(
            "Variant path key `{expr}` must be a literal"
        ))),
    }
}

/// Look up `ident` in `schema`, folding unquoted names to lowercase, and record
/// the resolved column identifier into `columns`.
///
/// # Errors
/// Returns [`ValaError::QueryInvalidSql`] when the column is absent from `schema`.
fn lookup_schema_column(
    ident: &Ident,
    schema: &PredicateSchema,
    columns: &mut BTreeSet<String>,
) -> Result<ColumnKind, WyrdError> {
    let name = normalized_ident_name(ident);
    let kind = schema
        .kind_of(&name)
        .ok_or_else(|| invalid_sql(format!("`{name}` is not a column of this table")))?;
    columns.insert(name);
    Ok(kind)
}

/// Enforce the syntactic query floor: exactly one statement, a `SELECT`, and only
/// allowlisted functions.
///
/// # Errors
/// Returns [`WyrdError::Vala`] carrying `WYRD_VALA_400_QUERY_INVALID_SQL` when the
/// SQL fails to parse, is not a single `SELECT`, or calls a non-allowlisted
/// function.
pub fn validate_query_sql(sql: &str) -> Result<(), WyrdError> {
    let statement = parse_single_select(sql)?;
    let mut visitor = FunctionFloor { violation: None };
    let _ = statement.visit(&mut visitor);
    if let Some(function) = visitor.violation {
        return Err(invalid_sql(format!(
            "function `{function}` is not permitted by the query floor"
        )));
    }
    Ok(())
}

/// Validate one `WHERE` predicate and return it in canonical SQL.
///
/// The predicate is parsed by the same SQL parser queries use, as exactly one
/// expression ending the input. It may hold only column references `column`
/// admits, literals, comparisons, `AND`/`OR`/`NOT`, `IS [NOT] NULL` and the
/// boolean `IS` tests, literal `IN` lists, `BETWEEN`, and `[NOT] LIKE`/`ILIKE`.
/// Comments, placeholders, statements, subqueries, functions, casts, and every
/// other construct are refused, so the predicate can neither reach another
/// relation nor carry its own parameters. Blank input is no predicate and
/// normalizes to the empty string.
///
/// `column` receives each referenced name as the engine resolves it: unquoted
/// names lowercased, quoted names exact.
///
/// # Errors
/// Returns [`WyrdError::Vala`] carrying `WYRD_VALA_400_QUERY_INVALID_SQL` when
/// the predicate exceeds [`MAX_PREDICATE_BYTES`], does not parse as one
/// expression, uses a refused construct, or names a column `column` refuses.
pub fn normalize_predicate(
    expression: &str,
    column: impl Fn(&str) -> bool,
) -> Result<String, WyrdError> {
    let Some(parsed) = parse_predicate_expr(expression)? else {
        return Ok(String::new());
    };
    let mut columns = BTreeSet::new();
    let mode = PredicateMode::Generic(&column);
    let ty = check_expr(&parsed, mode, &mut columns)?;
    if !is_bool_operand(ty, mode) {
        return Err(invalid_sql(
            "a predicate must evaluate to a boolean expression".to_owned(),
        ));
    }
    Ok(parsed.to_string())
}

/// Whether `expr` is a literal, optionally signed.
fn is_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Value(value) => !matches!(value.value, Value::Placeholder(_)),
        Expr::TypedString(_) => true,
        Expr::UnaryOp {
            op: UnaryOperator::Minus | UnaryOperator::Plus,
            expr,
        } => is_literal(expr),
        _ => false,
    }
}

/// The refusal for a construct a predicate may not hold.
fn refused(expr: &Expr) -> WyrdError {
    invalid_sql(format!("`{expr}` is not permitted in a predicate"))
}

/// Best-effort list of the fully-qualified table names referenced by an
/// already-validated query, used by the sync handler to build only the providers
/// the query needs. Names that are not resolvable Bifrost tables (CTEs, aliases,
/// `information_schema`) are handled by the caller: it skips any it cannot resolve
/// and lets DataFusion planning surface a genuine unknown-table error.
#[must_use]
pub fn referenced_tables(sql: &str) -> Vec<String> {
    let Ok(statement) = parse_single_select(sql) else {
        return Vec::new();
    };
    let mut visitor = RelationCollector {
        relations: Vec::new(),
    };
    let _ = statement.visit(&mut visitor);
    visitor.relations
}

/// Public constructor for the invalid-SQL floor error, reused by the sync handler
/// when DataFusion planning rejects the (floor-valid) statement.
#[must_use]
pub fn invalid_sql(detail: String) -> WyrdError {
    ValaError::QueryInvalidSql { detail }.into()
}

/// Public constructor for the 413 result-too-large floor error.
#[must_use]
pub fn result_too_large() -> WyrdError {
    ValaError::QueryResultTooLarge.into()
}

/// Public constructor for the 504 query-timeout floor error.
#[must_use]
pub fn query_timeout() -> WyrdError {
    ValaError::QueryTimeout.into()
}

/// Parse `sql` and require it to be exactly one `SELECT` statement.
///
/// # Errors
/// Returns [`ValaError::QueryInvalidSql`] when parsing fails, more or fewer
/// than one statement is present, or the statement is not a `SELECT` query.
fn parse_single_select(sql: &str) -> Result<SqlStatement, WyrdError> {
    let statements =
        DFParser::parse_sql(sql).map_err(|error| invalid_sql(format!("parse error: {error}")))?;
    if statements.len() != 1 {
        return Err(invalid_sql(format!(
            "exactly one statement is required; found {}",
            statements.len()
        )));
    }
    match statements.into_iter().next() {
        Some(DfStatement::Statement(inner)) if matches!(*inner, SqlStatement::Query(_)) => {
            Ok(*inner)
        }
        _ => Err(invalid_sql(
            "only a single SELECT statement is supported".to_owned(),
        )),
    }
}

/// Reconstruct the dot-joined, unquoted name of a relation `ObjectName`.
fn object_name_to_string(name: &ObjectName) -> String {
    name.0
        .iter()
        .filter_map(|part| match part {
            ObjectNamePart::Identifier(ident) => Some(ident.value.clone()),
            ObjectNamePart::Function(_) => None,
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// Rejects the first function call whose bare name is not allowlisted.
struct FunctionFloor {
    violation: Option<String>,
}

impl Visitor for FunctionFloor {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        if let Expr::Function(function) = expr {
            let full = object_name_to_string(&function.name).to_ascii_lowercase();
            let bare = full.rsplit('.').next().unwrap_or(full.as_str());
            if !ALLOWED_FUNCTIONS.contains(&bare) {
                self.violation = Some(bare.to_owned());
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }
}

/// Collects every relation name that appears in the statement.
struct RelationCollector {
    relations: Vec<String>,
}

impl Visitor for RelationCollector {
    type Break = ();

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<Self::Break> {
        self.relations.push(object_name_to_string(relation));
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Proves the query floor admits a grouped `SELECT` that calls only
    /// allowlisted aggregates such as `count` and `sum`.
    ///
    /// # Panics
    ///
    /// Panics when the floor refuses the allowlisted `SELECT`.
    #[test]
    fn query_floor_accepts_select_with_allowlisted_functions() {
        validate_query_sql("SELECT count(*), sum(n) FROM \"bifrost.bifrost.t\" GROUP BY model")
            .expect("select with count/sum passes the floor");
    }

    /// Proves the read-only query floor refuses every mutating or DDL statement
    /// before it can reach the engine.
    ///
    /// # Panics
    ///
    /// Panics when the floor admits a `DELETE`, `INSERT`, `DROP`, or `UPDATE`, or
    /// refuses one with anything but 400 `WYRD_VALA_400_QUERY_INVALID_SQL`.
    #[test]
    fn query_floor_rejects_non_select() {
        for sql in [
            "DELETE FROM \"bifrost.bifrost.t\"",
            "INSERT INTO \"bifrost.bifrost.t\" VALUES (1)",
            "DROP TABLE \"bifrost.bifrost.t\"",
            "UPDATE \"bifrost.bifrost.t\" SET n = 1",
        ] {
            let err = validate_query_sql(sql).expect_err("non-SELECT rejected");
            assert_eq!(err.status(), 400);
            assert_eq!(err.code(), "WYRD_VALA_400_QUERY_INVALID_SQL");
        }
    }

    /// Proves the read-only query floor refuses multi-statement SQL strings.
    ///
    /// # Panics
    /// Panics if more than one statement is accepted or returns a non-400 status.
    #[test]
    fn query_floor_rejects_multiple_statements() {
        let err = validate_query_sql("SELECT 1; SELECT 2").expect_err("multi-statement rejected");
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), "WYRD_VALA_400_QUERY_INVALID_SQL");
    }

    /// Proves a function outside the allowlist, such as an unknown UDF, is
    /// refused even inside an otherwise valid `SELECT`.
    ///
    /// # Panics
    ///
    /// Panics when the floor admits `evil_udf` or refuses it with anything but
    /// 400 `WYRD_VALA_400_QUERY_INVALID_SQL`.
    #[test]
    fn query_floor_rejects_disallowed_function() {
        let err = validate_query_sql("SELECT evil_udf(payload) FROM \"bifrost.bifrost.t\"")
            .expect_err("unknown function rejected");
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), "WYRD_VALA_400_QUERY_INVALID_SQL");
    }

    /// Proves the read-only query floor rejects syntactically invalid SQL with 400.
    ///
    /// # Panics
    /// Panics if unparseable input is accepted or returns a non-400 status.
    #[test]
    fn query_floor_rejects_unparseable_sql() {
        let err = validate_query_sql("not valid sql at all").expect_err("garbage rejected");
        assert_eq!(err.status(), 400);
    }

    /// Proves table extraction returns the quoted Bifrost relation a query
    /// reads, which authorization scopes are checked against.
    ///
    /// # Panics
    ///
    /// Panics when `bifrost.bifrost.events` is missing from the extracted tables.
    #[test]
    fn query_referenced_tables_extracts_relation_names() {
        let tables = referenced_tables("SELECT payload FROM \"bifrost.bifrost.events\"");
        assert!(
            tables.contains(&"bifrost.bifrost.events".to_owned()),
            "extracted: {tables:?}"
        );
    }

    /// Proves table extraction returns an empty list for tableless `SELECT` queries.
    ///
    /// # Panics
    /// Panics if any relation name is returned for `SELECT 1`.
    #[test]
    fn query_referenced_tables_empty_for_tableless_select() {
        assert!(referenced_tables("SELECT 1").is_empty());
    }

    /// The columns the predicate tests below may reference.
    fn span_column(name: &str) -> bool {
        [
            "name",
            "status_code",
            "duration_nano",
            "service_name",
            "enabled",
            "Mixed",
        ]
        .contains(&name)
    }

    /// Proves every permitted construct is accepted and comes back in the
    /// parser's canonical spelling.
    ///
    /// # Panics
    ///
    /// Panics when a permitted predicate is refused or normalizes differently.
    #[test]
    fn predicate_accepts_and_normalizes_permitted_constructs() {
        for (expression, canonical) in [
            ("name='a'", "name = 'a'"),
            (
                "(status_code = 2 OR duration_nano >= 1e6) and not service_name is null",
                "(status_code = 2 OR duration_nano >= 1e6) AND NOT service_name IS NULL",
            ),
            ("NAME in ('a', 'b') ", "NAME IN ('a', 'b')"),
            ("status_code not in (-1, 0)", "status_code NOT IN (-1, 0)"),
            (
                "duration_nano between 1 and 2",
                "duration_nano BETWEEN 1 AND 2",
            ),
            ("name ilike 'GET %'", "name ILIKE 'GET %'"),
            (
                "name not like 'a\\_%' escape '\\'",
                "name NOT LIKE 'a\\_%' ESCAPE '\\'",
            ),
            ("\"Mixed\" is not null", "\"Mixed\" IS NOT NULL"),
            (
                "(service_name = 'x') is true",
                "(service_name = 'x') IS TRUE",
            ),
            ("enabled", "enabled"),
            ("not enabled", "NOT enabled"),
            ("enabled and true", "enabled AND true"),
        ] {
            assert_eq!(
                normalize_predicate(expression, span_column).expect(expression),
                canonical
            );
        }
        assert_eq!(normalize_predicate("  \n", span_column).expect("blank"), "");
    }

    /// Proves statements, injection, comments, parameters, subqueries,
    /// functions, unknown columns, and oversized input are each refused with the
    /// invalid-SQL code.
    ///
    /// # Panics
    ///
    /// Panics when any refused predicate is accepted or refused with another code.
    #[test]
    fn predicate_refuses_everything_else() {
        let oversized = format!("name = '{}'", "x".repeat(MAX_PREDICATE_BYTES));
        for expression in [
            "name = 'a'; DROP TABLE t",
            "name = 'a' -- trailing",
            "name = 'a' /* hidden */",
            "name = $1",
            "name = ?",
            "name IN (SELECT name FROM \"bifrost.traces.spans\")",
            "EXISTS (SELECT 1)",
            "lower(name) = 'a'",
            "CAST(status_code AS VARCHAR) = '2'",
            "status_code + 1 = 2",
            "name IN (service_name)",
            "secret = 1",
            "\"mixed\" = 1",
            "spans.name = 'a'",
            "name = 'a' ORDER BY name",
            "name = 'a') OR (1 = 1",
            "SELECT 1",
            "'literal'",
            "123",
            "NOT 'literal'",
            "'literal' AND TRUE",
            oversized.as_str(),
        ] {
            let error = normalize_predicate(expression, span_column)
                .expect_err(&expression[..expression.len().min(60)]);
            assert_eq!(
                error.code(),
                "WYRD_VALA_400_QUERY_INVALID_SQL",
                "{expression}"
            );
        }
    }

    /// Proves typed domain predicate compilation enforces Variant path syntax,
    /// scalar signatures, raw UTF-8 byte bounds, column dependency extraction,
    /// and strict boolean operand typing.
    ///
    /// # Panics
    /// Panics when a valid predicate is refused or an invalid predicate passes.
    #[test]
    fn compile_predicate_supports_variant_paths_scalars_and_enforces_raw_utf8_limit() {
        let schema = PredicateSchema::new([
            ("name", ColumnKind::Text),
            ("service_name", ColumnKind::Text),
            ("status", ColumnKind::Text),
            ("status_code", ColumnKind::Number),
            ("recorded_at", ColumnKind::Timestamp),
            ("attributes", ColumnKind::Variant),
            ("is_root", ColumnKind::Bool),
        ]);

        // Dotted single OTel key stays distinct from nested path.
        assert_eq!(
            compile_predicate("attributes ->> 'http.method' = 'GET'", &schema).expect("dotted"),
            "attributes ->> 'http.method' = 'GET'"
        );
        assert_eq!(
            compile_predicate("attributes -> 'http' ->> 'method' = 'GET'", &schema)
                .expect("nested"),
            "attributes -> 'http' ->> 'method' = 'GET'"
        );
        // Allowed scalar functions, positional signatures, concrete numeric/timestamp ops & grouped boolean logic.
        assert_eq!(
            compile_predicate(
                "(lower(service_name) = 'checkout' OR regexp_like(name, '^GET')) AND left(status, 2) = 'ok' AND sqrt(status_code) >= 1 AND is_root",
                &schema
            )
            .expect("scalars"),
            "(lower(service_name) = 'checkout' OR regexp_like(name, '^GET')) AND left(status, 2) = 'ok' AND sqrt(status_code) >= 1 AND is_root"
        );
        assert!(compile_predicate("date_part('hour', recorded_at) >= 0", &schema).is_ok());
        // Exact 8,192-byte multibyte UTF-8 succeeds; 8,193-byte (even with trailing space) fails before trim.
        // "name = '" (8) + 2727 * 3 (8181) + "ab'" (3) = 8192 bytes.
        let exact_max = format!("name = '{}ab'", "界".repeat(2727));
        assert_eq!(exact_max.len(), MAX_PREDICATE_BYTES);
        assert!(compile_predicate(&exact_max, &schema).is_ok());

        let over_by_space = format!("{exact_max} ");
        assert_eq!(over_by_space.len(), MAX_PREDICATE_BYTES + 1);
        let err = compile_predicate(&over_by_space, &schema).expect_err("8193 must fail");
        assert_eq!(err.code(), "WYRD_VALA_400_QUERY_INVALID_SQL");

        // Aggregates, window functions, non-Variant arrow, non-boolean top-level,
        // bad scalar arity/operand/positional types, raw Variant comparisons, and unknown columns fail.
        for bad in [
            "count(*) > 1",
            "row_number() OVER () = 1",
            "name ->> 'k' = 'v'",
            "attributes ->> service_name = 'v'",
            "attributes ->> 'a' ->> 'b' = 'v'",
            "lower(name)",
            "lower(name, service_name) = 'x'",
            "starts_with(name)",
            "coalesce(name) = 'x'",
            "attributes = 'x'",
            "attributes IN ('x')",
            "abs('x') = 1",
            "sqrt(status) > 0",
            "sqrt(coalesce(status, 'bad')) > 0",
            "sqrt(nullif(status, 'ok')) > 0",
            "sqrt(nvl2(status, 'a', 'b')) > 0",
            "coalesce(status, 123) = 'x'",
            "left(status, 'bad') = 'ok'",
            "substr(status, 'x', 2) = 'ok'",
            "split_part(status, '-', 'two') = 'a'",
            "status = 123",
            "NOT status",
            "status AND TRUE",
            "secret = 'x'",
            "name = $1",
            "array_length(status) > 0",
            "array_element(status, 1) = 'x'",
            "cardinality(status) > 0",
            "array_position(status, 'x') > 0",
            "get_field(status, 'k') = 'x'",
            "variant_array_length(attributes) > 0",
            "array_element(regexp_match(name, 'a'), 1.5) = 'a'",
            "array_length(regexp_match(name, 'a'), 1.5) > 0",
            "array_position(regexp_match(name, 'a'), 123) > 0",
            "array_position(regexp_match(name, 'a'), 'a', 1.5) > 0",
        ] {
            let err = compile_predicate(bad, &schema).expect_err(bad);
            assert_eq!(err.code(), "WYRD_VALA_400_QUERY_INVALID_SQL", "{bad}");
        }
        assert!(
            compile_predicate("array_element(regexp_match(name, 'a'), 1) = 'a'", &schema).is_ok()
        );
        assert!(
            compile_predicate(
                "array_position(regexp_match(name, 'a'), 'a', 1) > 0",
                &schema
            )
            .is_ok()
        );

        // Columns collected from identifiers only; string literals never become dependencies.
        let compiled = compile_predicate_with_columns(
            "status = 'head' AND attributes ->> 'http.method' = 'GET'",
            &schema,
        )
        .expect("compiled with columns");
        assert_eq!(
            compiled.columns,
            BTreeSet::from(["attributes".to_owned(), "status".to_owned()])
        );
        assert!(
            validate_query_sql(
                "SELECT variant_array_length(inputs) FROM \"bifrost.verification.execution_history\""
            )
            .is_ok()
        );
    }

    /// Proves [`BucketInterval::starts`] aligns exactly to the UTC `from`
    /// origin with nanosecond precision and refuses inverted or oversized grids.
    ///
    /// # Panics
    /// Panics if bucket timestamps drift or invalid grids are accepted.
    #[test]
    fn bucket_interval_starts_generates_exact_half_open_grid_and_refuses_overflow() {
        let from = DateTime::parse_from_rfc3339("2026-12-01T00:00:00.250000123Z")
            .expect("valid")
            .with_timezone(&Utc);
        let to = from + chrono::Duration::seconds(90);
        let interval = BucketInterval {
            sql_interval: "30 seconds",
            width_ms: 30_000,
        };
        let starts = interval.starts(from, to).expect("3 buckets");
        assert_eq!(starts.len(), 3);
        assert_eq!(starts[0], from);
        assert_eq!(starts[1], from + chrono::Duration::seconds(30));
        assert_eq!(starts[2], from + chrono::Duration::seconds(60));
        assert!(interval.starts(to, from).is_err());
        let huge = from + chrono::Duration::days(365);
        assert!(interval.starts(from, huge).is_err());
    }

    /// Proves [`resolve_bucket_interval`] selects human-readable steps targeting
    /// approximately 120 buckets across representative window widths.
    ///
    /// # Panics
    /// Panics if the selected SQL interval drifts from the expected step.
    #[test]
    fn resolve_bucket_interval_targets_approximately_120_human_buckets() {
        let start = chrono::DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .expect("valid start")
            .with_timezone(&chrono::Utc);
        let one_hour = start + chrono::Duration::hours(1);
        assert_eq!(
            resolve_bucket_interval(start, one_hour).sql_interval,
            "30 seconds"
        );
        let six_hours = start + chrono::Duration::hours(6);
        assert_eq!(
            resolve_bucket_interval(start, six_hours).sql_interval,
            "5 minutes"
        );
        let seven_days = start + chrono::Duration::days(7);
        assert_eq!(
            resolve_bucket_interval(start, seven_days).sql_interval,
            "2 hours"
        );
    }
}
