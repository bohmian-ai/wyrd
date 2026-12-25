//! Saved analytics: tenant-owned queries, charts and dashboards.
//!
//! A saved analytics asset is an ordinary tenant resource, never a Card. It
//! has a stable [`AnalyticsAssetId`] and immutable numbered revisions; saving
//! names the base revision it edited, so a stale editor is refused instead of
//! overwriting someone else's revision. References always pin an exact
//! [`AssetRevisionRef`], so changing a library chart never changes the
//! dashboards that placed an earlier revision.
//!
//! A definition holds SQL, typed parameter declarations, visualization
//! settings and layout. It never holds results, credentials or rendered
//! output. Structural validation here is pure and never executes SQL;
//! execution checks the actual result schema and reports drift without
//! touching the stored definition. Every execution reads with the viewer's own
//! current data authority, never the author's.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::auth::{BindingSubject, PrincipalId};
use crate::error::WyrdProblem;
use crate::ids::{AnalyticsAssetId, CardName, CardUid, RoleBindingId};
use crate::reference::CardRef;
use crate::vala::api::QueryParam;

/// Largest SQL text one query definition accepts, in UTF-8 bytes.
pub const MAX_SQL_BYTES: usize = 65_536;
/// Most positional parameters one query definition declares.
pub const MAX_PARAMETERS: usize = 32;
/// Most panels one dashboard places, matching the view engine's bound.
pub const MAX_DASHBOARD_PANELS: usize = 24;
/// Most variables one dashboard declares.
pub const MAX_DASHBOARD_VARIABLES: usize = 16;
/// Columns of the dashboard grid.
pub const GRID_COLUMNS: u32 = 12;
/// Tallest panel, in grid rows.
pub const MAX_PANEL_ROWS: u32 = 48;
/// Longest asset title, in characters.
pub const MAX_TITLE_CHARS: usize = 200;
/// Longest asset description, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 2_000;
/// Longest string default or variable value, in UTF-8 bytes.
pub const MAX_STRING_VALUE_BYTES: usize = 1_024;
/// Most panel reads one dashboard execution runs at once.
pub const MAX_CONCURRENT_PANEL_READS: usize = 4;
/// Most rows one chart execution returns.
pub const MAX_RESULT_ROWS: u32 = 5_000;
/// Most assets one list page returns.
pub const LIST_PAGE_SIZE: usize = 100;
/// Most entries one revision or reference page returns.
pub const COLLECTION_PAGE_SIZE: usize = 50;
/// Most definitions one unsaved dashboard execution runs: `definition` plus
/// its `batches`.
pub const MAX_EXECUTION_DEFINITIONS: usize = 8;

/// Which of the three asset forms one asset is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsAssetKind {
    /// A saved query: SQL plus typed parameter declarations.
    Query,
    /// A saved chart: a visualization over an inline or saved query.
    Chart,
    /// A dashboard: placed read-only chart panels and common variables.
    Dashboard,
}

impl AnalyticsAssetKind {
    /// Stable wire and storage spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Chart => "chart",
            Self::Dashboard => "dashboard",
        }
    }
}

/// One exact immutable revision of one asset.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AssetRevisionRef {
    /// Asset identity.
    pub id: AnalyticsAssetId,
    /// Revision number, starting at 1.
    #[schemars(range(min = 1))]
    #[cfg_attr(feature = "server", schema(minimum = 1))]
    pub revision: u32,
}

/// Scalar type of one bound value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ScalarType {
    /// SQL `VARCHAR`.
    String,
    /// SQL `BIGINT`.
    Integer,
    /// SQL `DOUBLE`.
    Float,
    /// SQL `BOOLEAN`.
    Boolean,
}

impl ScalarType {
    /// The value `text` spells as this type, or `None` when it does not
    /// parse or falls outside [`Self::accepts`], as a URL selection reads.
    #[must_use]
    pub fn parse(self, text: &str) -> Option<QueryParam> {
        let value = match self {
            Self::String => QueryParam::String(text.to_owned()),
            Self::Integer => QueryParam::Int(text.trim().parse().ok()?),
            Self::Float => QueryParam::Float(text.trim().parse().ok()?),
            Self::Boolean => QueryParam::Bool(text.parse().ok()?),
        };
        self.accepts(&value).then_some(value)
    }

    /// True when `value` is a non-null value of this type within bounds.
    #[must_use]
    pub fn accepts(self, value: &QueryParam) -> bool {
        match (self, value) {
            (Self::String, QueryParam::String(text)) => text.len() <= MAX_STRING_VALUE_BYTES,
            (Self::Integer, QueryParam::Int(_)) | (Self::Boolean, QueryParam::Bool(_)) => true,
            (Self::Float, QueryParam::Float(number)) => number.is_finite(),
            _ => false,
        }
    }
}

/// What one positional parameter `$n` is bound to at execution.
///
/// Values are always bound as data, never spliced into SQL. The common roles
/// come from the execution context; a `variable` comes from the caller's
/// selection, then the declaration's default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "binding", rename_all = "snake_case", deny_unknown_fields)]
pub enum ParameterBinding {
    /// The resolved range start, as an RFC 3339 string.
    RangeStart,
    /// The resolved range end, as an RFC 3339 string.
    RangeEnd,
    /// The resolved bucket interval, such as `5 minutes`.
    Bucket,
    /// The selected environment name, as a string.
    Environment,
    /// The selected Service name, as a string.
    Service,
    /// One declared scalar variable.
    Variable {
        /// Variable name; unique within the query.
        name: VariableName,
        /// Declared scalar type.
        value_type: ScalarType,
        /// Value used when the caller selects none; never a credential.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<QueryParam>,
    },
}

/// A variable name: a lowercase identifier of at most 63 characters.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(transparent)]
pub struct VariableName(#[schemars(regex(pattern = r"^[a-z][a-z0-9_]{0,62}$"))] String);

impl VariableName {
    /// Validate one variable name.
    ///
    /// # Errors
    /// Returns [`DefinitionError`] when `value` is not a lowercase identifier.
    pub fn new(value: impl Into<String>) -> Result<Self, DefinitionError> {
        let value = value.into();
        let mut chars = value.chars();
        let valid = value.len() <= 63
            && chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if valid {
            Ok(Self(value))
        } else {
            Err(DefinitionError::new(
                "variable name",
                "must be a lowercase identifier",
            ))
        }
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A reusable query: one read-only statement and its positional bindings.
///
/// `parameters[i]` binds placeholder `$(i + 1)`. The statement's highest
/// placeholder must equal the number of declarations, so every placeholder is
/// bound and every declaration is used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct QueryDefinition {
    /// One read-only SQL statement.
    pub sql: String,
    /// Ordered bindings of `$1..$n`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<ParameterBinding>,
}

/// How a timeseries draws each bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TimeseriesMark {
    /// One line per numeric column or series.
    Line,
    /// One bar per bucket, stacked by series.
    Bar,
}

/// How a chart draws its result columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Visualization {
    /// Lines, or stacked bars, over a temporal `x`, optionally split by a
    /// string `series`.
    Timeseries {
        /// Temporal column.
        x: String,
        /// Numeric columns.
        y: Vec<String>,
        /// Optional string series column.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        series: Option<String>,
        /// How each bucket is drawn; absent draws lines.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mark: Option<TimeseriesMark>,
    },
    /// Bars over a string `x`.
    Bar {
        /// String category column.
        x: String,
        /// Numeric columns.
        y: Vec<String>,
    },
    /// One number: `y`, or the result's only column.
    Stat {
        /// Numeric column.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<String>,
    },
    /// The result as a table.
    Table,
}

impl Visualization {
    /// Every column this visualization names, in a stable order.
    #[must_use]
    pub fn columns(&self) -> Vec<&str> {
        match self {
            Self::Timeseries { x, y, series, .. } => std::iter::once(x.as_str())
                .chain(y.iter().map(String::as_str))
                .chain(series.as_deref())
                .collect(),
            Self::Bar { x, y } => std::iter::once(x.as_str())
                .chain(y.iter().map(String::as_str))
                .collect(),
            Self::Stat { y } => y.as_deref().into_iter().collect(),
            Self::Table => Vec::new(),
        }
    }
}

/// The query one chart draws: inline, or one exact saved query revision.
///
/// Both forms share [`QueryDefinition`] semantics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ChartQuery {
    /// A query carried in the chart itself.
    Inline(QueryDefinition),
    /// One exact saved query revision.
    Saved(AssetRevisionRef),
}

/// A chart: one visualization of one query, with an optional unit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ChartDefinition {
    /// How result columns are drawn.
    pub visualization: Visualization,
    /// Unit of the plotted values, such as `ms` or `requests`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// The query drawn.
    pub query: ChartQuery,
}

/// One panel's place on the 12-column grid, in whole grid units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PanelLayout {
    /// Column, 0–11.
    pub x: u32,
    /// Row.
    pub y: u32,
    /// Width in columns, 1–12; `x + w` is at most 12.
    pub w: u32,
    /// Height in rows, 1–48.
    pub h: u32,
}

/// The read-only chart one panel shows.
///
/// Panels are limited to the shared chart forms. A dashboard cannot embed
/// scripts, HTML, write actions or credential-bearing executors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PanelChart {
    /// One exact saved chart revision.
    Saved(AssetRevisionRef),
    /// A chart carried in the dashboard itself.
    Inline(ChartDefinition),
}

/// One placed dashboard panel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DashboardPanel {
    /// Panel identity, unique within the dashboard: 1–64 of `[a-z0-9_-]`.
    pub id: String,
    /// Panel title; a saved chart's title shows when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Grid placement.
    pub layout: PanelLayout,
    /// The chart shown.
    pub chart: PanelChart,
}

/// One dashboard-level scalar variable whose selection binds every panel
/// parameter of the same name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DashboardVariable {
    /// Variable name.
    pub name: VariableName,
    /// Declared scalar type.
    pub value_type: ScalarType,
    /// Value used when the viewer selects none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<QueryParam>,
}

/// A time range: absolute bounds, or relative to when it is resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum RangeSpec {
    /// Absolute bounds; `from` precedes `to`.
    Absolute {
        /// Inclusive start.
        from: DateTime<Utc>,
        /// Exclusive end.
        to: DateTime<Utc>,
    },
    /// The last `last` before resolution: 1–99999 of `m`, `h` or `d`, such as `6h`.
    Relative {
        /// Relative span.
        last: String,
    },
}

/// One absolute resolved range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ResolvedRange {
    /// Inclusive start.
    pub from: DateTime<Utc>,
    /// Exclusive end.
    pub to: DateTime<Utc>,
}

/// Bucket intervals a range binds, finest first, with their widths in seconds.
const BUCKETS: [(&str, i64); 6] = [
    ("1 minute", 60),
    ("5 minutes", 300),
    ("15 minutes", 900),
    ("1 hour", 3_600),
    ("6 hours", 21_600),
    ("1 day", 86_400),
];

impl RangeSpec {
    /// Resolve this range once, against `now` for a relative range.
    ///
    /// # Errors
    /// Returns [`DefinitionError`] for an empty or inverted absolute range or
    /// a malformed relative span.
    pub fn resolve(&self, now: DateTime<Utc>) -> Result<ResolvedRange, DefinitionError> {
        match self {
            Self::Absolute { from, to } if from < to => Ok(ResolvedRange {
                from: *from,
                to: *to,
            }),
            Self::Absolute { .. } => Err(DefinitionError::new("range", "from must precede to")),
            Self::Relative { last } => {
                let invalid = || {
                    DefinitionError::new("range.last", "must be 1-99999 of m, h or d, such as 6h")
                };
                // Minutes per unit; at most 99999 days stays far inside `Duration`.
                let (digits, minutes) = [('m', 1), ('h', 60), ('d', 1440)]
                    .into_iter()
                    .find_map(|(suffix, minutes)| {
                        last.strip_suffix(suffix).map(|digits| (digits, minutes))
                    })
                    .ok_or_else(invalid)?;
                let count: i64 = Some(digits)
                    .filter(|digits| {
                        (1..=5).contains(&digits.len())
                            && digits.bytes().all(|byte| byte.is_ascii_digit())
                            && !digits.starts_with('0')
                    })
                    .and_then(|digits| digits.parse().ok())
                    .ok_or_else(invalid)?;
                let span = chrono::Duration::minutes(count * minutes);
                Ok(ResolvedRange {
                    from: now - span,
                    to: now,
                })
            }
        }
    }
}

impl ResolvedRange {
    /// The finest bucket keeping this range at or under 200 points, matching
    /// the shared chart renderer.
    #[must_use]
    pub fn bucket(&self) -> &'static str {
        let span = (self.to - self.from).num_seconds();
        BUCKETS
            .iter()
            .find(|(_, width)| span / width <= 200)
            .map_or(BUCKETS[BUCKETS.len() - 1].0, |(name, _)| name)
    }
}

/// A dashboard: common variables and placed read-only chart panels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DashboardDefinition {
    /// Range shown when the viewer selects none.
    pub default_range: RangeSpec,
    /// Declared scalar variables.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<DashboardVariable>,
    /// Placed panels, at most 24.
    pub panels: Vec<DashboardPanel>,
}

/// One asset's definition, tagged by its kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", content = "spec", rename_all = "snake_case")]
pub enum AnalyticsDefinition {
    /// A saved query.
    Query(QueryDefinition),
    /// A saved chart.
    Chart(ChartDefinition),
    /// A dashboard.
    Dashboard(DashboardDefinition),
}

impl AnalyticsDefinition {
    /// The asset kind of this definition.
    #[must_use]
    pub const fn kind(&self) -> AnalyticsAssetKind {
        match self {
            Self::Query(_) => AnalyticsAssetKind::Query,
            Self::Chart(_) => AnalyticsAssetKind::Chart,
            Self::Dashboard(_) => AnalyticsAssetKind::Dashboard,
        }
    }

    /// Every exact revision this definition references directly, with the
    /// kind each one must be.
    #[must_use]
    pub fn references(&self) -> Vec<(AssetRevisionRef, AnalyticsAssetKind)> {
        let chart_query = |chart: &ChartDefinition| match &chart.query {
            ChartQuery::Saved(reference) => Some((*reference, AnalyticsAssetKind::Query)),
            ChartQuery::Inline(_) => None,
        };
        match self {
            Self::Query(_) => Vec::new(),
            Self::Chart(chart) => chart_query(chart).into_iter().collect(),
            Self::Dashboard(dashboard) => dashboard
                .panels
                .iter()
                .filter_map(|panel| match &panel.chart {
                    PanelChart::Saved(reference) => Some((*reference, AnalyticsAssetKind::Chart)),
                    PanelChart::Inline(chart) => chart_query(chart),
                })
                .collect(),
        }
    }

    /// Validate this definition's structure without executing anything.
    ///
    /// # Errors
    /// Returns the first structural [`DefinitionError`].
    pub fn validate(&self) -> Result<(), DefinitionError> {
        match self {
            Self::Query(query) => query.validate(),
            Self::Chart(chart) => chart.validate(),
            Self::Dashboard(dashboard) => dashboard.validate(),
        }
    }
}

/// Why one definition is structurally invalid.
#[derive(
    Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[error("{field} {reason}")]
pub struct DefinitionError {
    /// Field path that failed.
    pub field: String,
    /// What is wrong with it.
    pub reason: String,
}

impl DefinitionError {
    /// One refusal of `field` for `reason`.
    #[must_use]
    pub fn new(field: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            reason: reason.into(),
        }
    }

    /// The same refusal under `prefix`.
    #[must_use]
    fn within(self, prefix: &str) -> Self {
        Self {
            field: format!("{prefix}.{}", self.field),
            reason: self.reason,
        }
    }
}

impl From<DefinitionError> for crate::error::WyrdError {
    /// Refuse an invalid definition before anything executes or is saved.
    fn from(error: DefinitionError) -> Self {
        Self::AnalyticsInvalidDefinition {
            message: format!("analytics definition {error}; nothing was saved or executed"),
            details: serde_json::json!({ "field": error.field, "reason": error.reason }),
        }
    }
}

/// The highest `$n` placeholder `sql` names outside string literals,
/// quoted identifiers and comments; 0 when it names none.
#[must_use]
pub fn highest_placeholder(sql: &str) -> usize {
    let bytes = sql.as_bytes();
    let mut highest = 0;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            quote @ (b'\'' | b'"') => {
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    index += 1;
                }
            }
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index += 1;
            }
            b'$' => {
                let start = index + 1;
                let mut end = start;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
                if let Ok(number) = sql[start..end].parse::<usize>() {
                    highest = highest.max(number);
                }
                index = end.saturating_sub(1).max(index);
            }
            _ => {}
        }
        index += 1;
    }
    highest
}

/// True when `text` is non-empty after trimming and at most `max` characters.
fn bounded_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.chars().count() <= max
}

/// Validate one column name a visualization draws.
///
/// # Errors
/// A [`DefinitionError`] on `field` for an empty or over-long name.
fn column(field: &str, name: &str) -> Result<(), DefinitionError> {
    if bounded_text(name, 256) {
        Ok(())
    } else {
        Err(DefinitionError::new(field, "must name a result column"))
    }
}

impl QueryDefinition {
    /// Validate this query's structure without executing it.
    ///
    /// # Errors
    /// Returns [`DefinitionError`] for empty or oversized SQL, too many
    /// parameters, a placeholder/declaration mismatch, a duplicated variable
    /// name, or a default of the wrong type.
    pub fn validate(&self) -> Result<(), DefinitionError> {
        if self.sql.trim().is_empty() || self.sql.len() > MAX_SQL_BYTES {
            return Err(DefinitionError::new("sql", "must be 1-65536 bytes of SQL"));
        }
        if self.parameters.len() > MAX_PARAMETERS {
            return Err(DefinitionError::new(
                "parameters",
                "declares more than 32 parameters",
            ));
        }
        let highest = highest_placeholder(&self.sql);
        if highest != self.parameters.len() {
            return Err(DefinitionError::new(
                "parameters",
                format!(
                    "declares {} bindings but the SQL's highest placeholder is ${highest}",
                    self.parameters.len()
                ),
            ));
        }
        let mut names = std::collections::BTreeSet::new();
        for (index, parameter) in self.parameters.iter().enumerate() {
            if let ParameterBinding::Variable {
                name,
                value_type,
                default,
            } = parameter
            {
                let field = format!("parameters[{index}]");
                VariableName::new(name.as_str()).map_err(|error| error.within(&field))?;
                if !names.insert(name.as_str()) {
                    return Err(DefinitionError::new(field, "repeats a variable name"));
                }
                if default
                    .as_ref()
                    .is_some_and(|value| !value_type.accepts(value))
                {
                    return Err(DefinitionError::new(
                        format!("{field}.default"),
                        "does not match value_type",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Bind this query's positional parameters from one resolved context.
    ///
    /// # Errors
    /// Returns [`DefinitionError`] when a variable has neither a selected
    /// value nor a default, or a value of the wrong type, or when a common
    /// role the SQL binds was not supplied.
    pub fn bind(&self, context: &BindingContext<'_>) -> Result<Vec<QueryParam>, DefinitionError> {
        self.parameters
            .iter()
            .enumerate()
            .map(|(index, parameter)| {
                let field = format!("parameters[{index}]");
                let required = |value: Option<&str>, role: &str| {
                    value
                        .map(|value| QueryParam::String(value.to_owned()))
                        .ok_or_else(|| {
                            DefinitionError::new(
                                &field,
                                format!("binds the {role} but none was selected"),
                            )
                        })
                };
                match parameter {
                    ParameterBinding::RangeStart => {
                        Ok(QueryParam::String(context.range.from.to_rfc3339()))
                    }
                    ParameterBinding::RangeEnd => {
                        Ok(QueryParam::String(context.range.to.to_rfc3339()))
                    }
                    ParameterBinding::Bucket => {
                        Ok(QueryParam::String(context.range.bucket().to_owned()))
                    }
                    ParameterBinding::Environment => required(context.environment, "environment"),
                    ParameterBinding::Service => required(context.service, "service"),
                    ParameterBinding::Variable {
                        name,
                        value_type,
                        default,
                    } => {
                        let value = context
                            .variables
                            .get(name.as_str())
                            .or_else(|| context.defaults.get(name.as_str()).copied().flatten())
                            .or(default.as_ref())
                            .ok_or_else(|| {
                                DefinitionError::new(
                                    &field,
                                    format!("variable {} has no value", name.as_str()),
                                )
                            })?;
                        if value_type.accepts(value) {
                            Ok(value.clone())
                        } else {
                            Err(DefinitionError::new(
                                &field,
                                format!("variable {} is not a {value_type:?}", name.as_str()),
                            ))
                        }
                    }
                }
            })
            .collect()
    }
}

/// The resolved values one execution binds.
#[derive(Debug, Clone)]
pub struct BindingContext<'a> {
    /// The range resolved once for the whole execution.
    pub range: ResolvedRange,
    /// Selected environment.
    pub environment: Option<&'a str>,
    /// Selected Service name.
    pub service: Option<&'a str>,
    /// Viewer-selected variable values, by name.
    pub variables: &'a BTreeMap<String, QueryParam>,
    /// Dashboard-declared defaults, by name.
    pub defaults: BTreeMap<&'a str, Option<&'a QueryParam>>,
}

impl ChartDefinition {
    /// Validate this chart's structure without executing it.
    ///
    /// # Errors
    /// Returns [`DefinitionError`] for an empty column list, a blank column
    /// or unit, or an invalid inline query.
    pub fn validate(&self) -> Result<(), DefinitionError> {
        match &self.visualization {
            Visualization::Timeseries { y, .. } | Visualization::Bar { y, .. }
                if y.is_empty() || y.len() > 16 =>
            {
                return Err(DefinitionError::new(
                    "visualization.y",
                    "must name 1-16 columns",
                ));
            }
            _ => {}
        }
        for name in self.visualization.columns() {
            column("visualization", name)?;
        }
        if self
            .unit
            .as_deref()
            .is_some_and(|unit| !bounded_text(unit, 32))
        {
            return Err(DefinitionError::new("unit", "must be 1-32 characters"));
        }
        match &self.query {
            ChartQuery::Inline(query) => query
                .validate()
                .map_err(|error| error.within("query.inline")),
            ChartQuery::Saved(_) => Ok(()),
        }
    }
}

impl DashboardDefinition {
    /// Validate this dashboard's structure without executing it.
    ///
    /// # Errors
    /// Returns [`DefinitionError`] for more than 24 panels or 16 variables,
    /// a repeated or malformed panel id or variable name, a placement outside
    /// the grid, or an invalid inline chart.
    pub fn validate(&self) -> Result<(), DefinitionError> {
        self.default_range
            .resolve(DateTime::<Utc>::UNIX_EPOCH)
            .map_err(|error| error.within("default_range"))?;
        if self.panels.len() > MAX_DASHBOARD_PANELS {
            return Err(DefinitionError::new("panels", "places more than 24 panels"));
        }
        if self.variables.len() > MAX_DASHBOARD_VARIABLES {
            return Err(DefinitionError::new(
                "variables",
                "declares more than 16 variables",
            ));
        }
        let mut names = std::collections::BTreeSet::new();
        for (index, variable) in self.variables.iter().enumerate() {
            let field = format!("variables[{index}]");
            VariableName::new(variable.name.as_str()).map_err(|error| error.within(&field))?;
            if !names.insert(variable.name.as_str()) {
                return Err(DefinitionError::new(field, "repeats a variable name"));
            }
            if variable
                .default
                .as_ref()
                .is_some_and(|value| !variable.value_type.accepts(value))
            {
                return Err(DefinitionError::new(
                    format!("{field}.default"),
                    "does not match value_type",
                ));
            }
        }
        let mut ids = std::collections::BTreeSet::new();
        for (index, panel) in self.panels.iter().enumerate() {
            let field = format!("panels[{index}]");
            let valid_id = (1..=64).contains(&panel.id.len())
                && panel.id.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || byte == b'_'
                        || byte == b'-'
                });
            if !valid_id {
                return Err(DefinitionError::new(
                    format!("{field}.id"),
                    "must be 1-64 of [a-z0-9_-]",
                ));
            }
            if !ids.insert(panel.id.as_str()) {
                return Err(DefinitionError::new(
                    format!("{field}.id"),
                    "repeats a panel id",
                ));
            }
            if panel
                .title
                .as_deref()
                .is_some_and(|title| !bounded_text(title, MAX_TITLE_CHARS))
            {
                return Err(DefinitionError::new(
                    format!("{field}.title"),
                    "must be 1-200 characters",
                ));
            }
            let PanelLayout { x, y: _, w, h } = panel.layout;
            if x >= GRID_COLUMNS || w == 0 || x + w > GRID_COLUMNS || h == 0 || h > MAX_PANEL_ROWS {
                return Err(DefinitionError::new(
                    format!("{field}.layout"),
                    "must fit the 12-column grid with 1-48 rows",
                ));
            }
            if let PanelChart::Inline(chart) = &panel.chart {
                chart
                    .validate()
                    .map_err(|error| error.within(&format!("{field}.chart.inline")))?;
            }
        }
        Ok(())
    }
}

/// The Service family an asset is associated with.
///
/// Definition access and editing of an associated asset follow that Service
/// family's Card authority; association grants no telemetry access.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AnalyticsAssociation {
    /// Every version of one Service Card family.
    ServiceFamily {
        /// Service family name.
        name: CardName,
    },
}

/// Where an asset's definition came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AssetProvenance {
    /// Copied from one exact revision of another asset.
    Copy(AssetRevisionRef),
    /// Copied from one chart declared in one exact Service Card version.
    Declaration {
        /// Exact declaring Service.
        card: CardRef,
        /// Declared chart name.
        chart: String,
    },
}

/// What the caller may do with one asset, under current authority.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AssetAccess {
    /// May read the definition.
    pub read: bool,
    /// May save new revisions and archive.
    pub edit: bool,
    /// May grant and revoke access and reassign maintenance.
    pub manage: bool,
}

/// One asset without its definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AnalyticsAssetSummary {
    /// Asset identity.
    pub id: AnalyticsAssetId,
    /// Asset kind.
    pub kind: AnalyticsAssetKind,
    /// Current revision.
    pub revision: u32,
    /// Current title.
    pub title: String,
    /// Current description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Service family association, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub association: Option<AnalyticsAssociation>,
    /// Provenance, if copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<AssetProvenance>,
    /// Account that created the asset; history, not ownership.
    pub created_by: PrincipalId,
    /// Account that currently maintains a library asset.
    pub maintainer: PrincipalId,
    /// When the asset was created.
    pub created_at: DateTime<Utc>,
    /// When the current revision was saved.
    pub updated_at: DateTime<Utc>,
    /// When the asset was archived; archived assets accept no new placements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<DateTime<Utc>>,
    /// The caller's current access.
    pub access: AssetAccess,
}

/// One asset revision with its definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AnalyticsAsset {
    /// The asset, as of its current revision.
    pub summary: AnalyticsAssetSummary,
    /// The revision this definition belongs to.
    pub revision: u32,
    /// Title of this revision.
    pub title: String,
    /// Description of this revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The definition of this revision.
    pub definition: AnalyticsDefinition,
    /// Account that saved this revision.
    pub revision_created_by: PrincipalId,
    /// When this revision was saved.
    pub revision_created_at: DateTime<Utc>,
}

/// One saved query or chart at its current revision with the query it runs,
/// as an editor reopens it.
///
/// A query runs its own definition and a chart its inline query. A chart
/// that pins a saved query revision runs that exact revision, read and
/// authorized for the caller in the same request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AnalyticsAssetQuery {
    /// The query or chart at its current revision.
    pub asset: AnalyticsAsset,
    /// The query the asset runs.
    pub query: QueryDefinition,
}

/// Create one asset at revision 1.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CreateAnalyticsAssetRequest {
    /// Title, 1–200 characters.
    pub title: String,
    /// Description, at most 2000 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The definition.
    pub definition: AnalyticsDefinition,
    /// Service family association; requires that family's Card write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub association: Option<AnalyticsAssociation>,
    /// Declared-chart provenance; the server checks the declaration exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<AssetProvenance>,
    /// For a Service-associated chart: also place it, in the same
    /// transaction, on the family's most recently saved dashboard, or on a
    /// new family dashboard titled `<family> charts` when it has none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub place_on_family_dashboard: bool,
}

/// Save one new revision on top of `base_revision`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct UpdateAnalyticsAssetRequest {
    /// The revision the editor started from; a stale base is a conflict.
    pub base_revision: u32,
    /// Title, 1–200 characters.
    pub title: String,
    /// Description, at most 2000 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The new definition, of the asset's kind.
    pub definition: AnalyticsDefinition,
}

/// Copy one revision into a new independent asset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CopyAnalyticsAssetRequest {
    /// Revision copied; the current one when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    /// Title of the copy; the source title when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Association of the copy; none means a private library asset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub association: Option<AnalyticsAssociation>,
}

/// List filters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams, utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ListAnalyticsAssetsQuery {
    /// Only this kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AnalyticsAssetKind>,
    /// Only assets associated with this Service family.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_family: Option<CardName>,
    /// Only assets associated with this exact Service version's family, read
    /// as viewed in that version: a reader of the version alone sees them.
    ///
    /// Requires Card read on the version; with `service_family`, both must
    /// name the same family.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_uid: Option<CardUid>,
    /// Include archived assets.
    #[serde(default)]
    pub include_archived: bool,
    /// The previous page's `next_cursor`; the first page when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// One page of assets the caller may read, most recently saved first.
///
/// A page examines at most [`LIST_PAGE_SIZE`] assets and returns the
/// readable ones among them, so a page may hold fewer, even none, while
/// `next_cursor` is present.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AnalyticsAssetList {
    /// Readable assets.
    pub assets: Vec<AnalyticsAssetSummary>,
    /// Pass as `after` for the next page; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One revision without its definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AssetRevisionSummary {
    /// Revision number.
    pub revision: u32,
    /// Title of the revision.
    pub title: String,
    /// Account that saved it.
    pub created_by: PrincipalId,
    /// When it was saved.
    pub created_at: DateTime<Utc>,
}

/// Which page of one asset's revisions or references to read.
///
/// A cursor continues only the collection and asset that returned it, and
/// grants nothing: every page is authorized again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams, utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AssetPageQuery {
    /// The previous page's `next_cursor`; the first page when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// One page of at most [`COLLECTION_PAGE_SIZE`] of an asset's revisions,
/// newest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AssetRevisionList {
    /// Revisions.
    pub revisions: Vec<AssetRevisionSummary>,
    /// Pass as `after` for the next page; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One current revision of an asset that references the requested asset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AssetReference {
    /// The referencing asset's current revision.
    pub from: AssetRevisionRef,
    /// Its kind.
    pub kind: AnalyticsAssetKind,
    /// Its title.
    pub title: String,
    /// The pinned revision it references.
    pub pinned: AssetRevisionRef,
}

/// One page of at most [`COLLECTION_PAGE_SIZE`] readable references to the
/// requested asset from current revisions, by referencing asset id and
/// pinned revision.
///
/// Only readable references fill a page, so unreadable ones never shorten
/// it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AssetReferenceList {
    /// Visible references on this page.
    pub references: Vec<AssetReference>,
    /// References, over the whole collection and whatever the page, in
    /// assets the caller cannot read; one per pinned revision.
    pub hidden: u32,
    /// Pass as `after` for the next page; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Definition access one grant confers.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AccessLevel {
    /// Read the definition (built-in role `analytics_reader`).
    Read,
    /// Read and save revisions (built-in role `analytics_editor`).
    Edit,
    /// Read, save and manage access (built-in role `analytics_manager`).
    Manage,
}

impl AccessLevel {
    /// The built-in role whose binding at the asset's scope confers this level.
    #[must_use]
    pub const fn role(self) -> &'static str {
        match self {
            Self::Read => "analytics_reader",
            Self::Edit => "analytics_editor",
            Self::Manage => "analytics_manager",
        }
    }

    /// The level a built-in analytics role confers, if `role` is one.
    #[must_use]
    pub fn of_role(role: &str) -> Option<Self> {
        [Self::Read, Self::Edit, Self::Manage]
            .into_iter()
            .find(|level| level.role() == role)
    }
}

/// One explicit grant on one asset: an ordinary role binding at its scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AssetAccessGrant {
    /// Underlying role binding.
    pub binding_id: RoleBindingId,
    /// Account or group granted.
    pub subject: BindingSubject,
    /// Level granted.
    pub level: AccessLevel,
}

/// Which page of one asset's explicit grants to read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams, utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ListAssetAccessQuery {
    /// The previous page's `next_cursor`; the first page when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// Who may use one asset's definition: its maintainer, association and one
/// page of at most [`LIST_PAGE_SIZE`] explicit grants in grant order.
///
/// A grant or revoke answers the first page as it stands after the change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AssetAccessList {
    /// Maintainer of a library asset.
    pub maintainer: PrincipalId,
    /// Service family whose authority governs an associated asset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub association: Option<AnalyticsAssociation>,
    /// This page of explicit grants, oldest first.
    pub grants: Vec<AssetAccessGrant>,
    /// Pass as `after` for the next page of grants; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Grant one account or group access to one library asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GrantAssetAccessRequest {
    /// Account or group.
    pub subject: BindingSubject,
    /// Level.
    pub level: AccessLevel,
    /// Also grant read on every private dependency the caller manages.
    /// Without it, an ungranted dependency refuses the share.
    #[serde(default)]
    pub include_dependencies: bool,
}

/// Reassign maintenance of one library asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SetMaintainerRequest {
    /// New maintainer: a User or Service account of the tenant.
    pub maintainer: PrincipalId,
}

/// The exact Service population an execution reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ServiceScope {
    /// Exact selected Service version.
    pub service_uid: CardUid,
}

/// What one execution runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionTarget {
    /// One exact saved query or chart revision.
    Asset(AssetRevisionRef),
    /// An unsaved query or chart definition, as for a preview.
    Definition(AnalyticsDefinition),
}

/// Common execution selections.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExecutionSelections {
    /// Range; a dashboard's default range, else the last hour, when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<RangeSpec>,
    /// Selected environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Selected Service name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Selected variable values, by name; never stored.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<String, QueryParam>,
    /// Restrict every scan to one exact Service version's population.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ServiceScope>,
}

/// Execute one query or chart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExecuteAnalyticsRequest {
    /// What runs.
    pub target: ExecutionTarget,
    /// Common selections.
    #[serde(default)]
    pub selections: ExecutionSelections,
    /// With `selections.service` and no `selections.scope`: restrict every
    /// scan to rows recorded under that Service name, across its versions,
    /// as a Service family chart reads. Never set with `scope`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub family: bool,
}

/// Execute one dashboard revision's panels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExecuteDashboardRequest {
    /// Revision; the current one when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    /// Only these visible panels; every panel when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panels: Option<Vec<String>>,
    /// Common selections.
    #[serde(default)]
    pub selections: ExecutionSelections,
    /// Variable values as text, as a URL carries them, typed by the
    /// dashboard's declarations; a text that names no declared variable or
    /// does not parse as its type is ignored. A typed value in
    /// `selections.variables` wins.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variable_text: BTreeMap<String, String>,
}

/// Named built-in dashboard presets executed by Rust without sending raw SQL
/// from the browser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum DashboardPreset {
    /// Home's two starter charts: operation counts across all named Services
    /// and selected verification completions by verdict across the authorized
    /// population.
    HomeStarters,
    /// The charts of one exact Service version: those the version declares, in
    /// order and with their declared names as panel ids, then as `family` the
    /// Service family's latest saved dashboard, or four starter charts when
    /// the family has saved none. Every scan reads the family's population:
    /// rows recorded under the Service name, across its versions. The range
    /// defaults to the last 24 hours.
    Service(ServiceScope),
}

/// Execute one unsaved dashboard definition's panels, or one named Rust-owned
/// built-in [`DashboardPreset`].
///
/// The definition is validated and run, never stored, as a page runs its
/// built-in or Card-declared charts in one request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExecuteDashboardDefinitionRequest {
    /// The dashboard run; its saved panel pins are read-checked for the caller.
    /// Required unless `preset` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<DashboardDefinition>,
    /// Named Rust-owned built-in preset to execute instead of an authored
    /// `definition`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<DashboardPreset>,
    /// Further definitions run in the same execution, each validated like
    /// `definition`; their panels follow its panels in the response, so panel
    /// ids must be unique across all of them. At most
    /// [`MAX_EXECUTION_DEFINITIONS`] definitions in all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub batches: Vec<DashboardDefinition>,
    /// Common selections.
    #[serde(default)]
    pub selections: ExecutionSelections,
    /// Run as the Service family `selections.service` names, with no
    /// `selections.scope`: restrict every scan of every definition to rows
    /// recorded under that Service name, across its versions, and also run
    /// the family's most recently saved dashboard, returned as `family`.
    /// Every read shares one deduplication and concurrency bound.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub family: bool,
}

/// The Service population a scoped execution read: one exact version, or
/// a Service family by its recorded name across versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResolvedPopulation {
    /// One exact Service version and its directly declared components.
    Exact {
        /// Selected exact Service.
        service: CardRef,
        /// Exact selected Service UID, matched against `workload_card_uid`.
        service_uid: CardUid,
        /// Directly declared exact component UIDs, matched against `subject_card_uid`.
        component_uids: Vec<CardUid>,
    },
    /// Every row recorded under one Service name, whatever its version,
    /// matched against `service_name`.
    Family {
        /// Recorded Service name.
        service_name: String,
    },
}

/// The exact statement and binds one execution ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExecutedQuery {
    /// SQL run unchanged.
    pub sql: String,
    /// Bound values, in order.
    pub params: Vec<QueryParam>,
    /// Population restriction applied at every scan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub population: Option<ResolvedPopulation>,
}

/// How one chart or panel execution ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionOutcome {
    /// The bounded result `{columns, rows, terminal}`.
    Populated {
        /// Result value.
        result: serde_json::Value,
    },
    /// The result no longer fits the chart's columns; the definition is kept.
    SchemaMismatch {
        /// Each mismatch, such as `y column "p95" is not in the result`.
        problems: Vec<String>,
    },
    /// The viewer lacks definition or data authority.
    Denied {
        /// Stable problem.
        problem: WyrdProblem,
    },
    /// The read failed or was refused as invalid.
    Failed {
        /// Stable problem.
        problem: WyrdProblem,
    },
}

/// One chart or query execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AnalyticsExecution {
    /// Range resolved for this execution.
    pub range: ResolvedRange,
    /// Bucket bound for the range.
    pub bucket: String,
    /// Chart drawn, when the target was a chart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chart: Option<ChartDefinition>,
    /// What ran, when binding succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed: Option<ExecutedQuery>,
    /// Outcome.
    pub outcome: ExecutionOutcome,
}

/// One dashboard panel's execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PanelExecution {
    /// Panel id.
    pub id: String,
    /// Title shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Chart drawn, when readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chart: Option<ChartDefinition>,
    /// What ran, when binding succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed: Option<ExecutedQuery>,
    /// Outcome; one panel's failure never fails another.
    pub outcome: ExecutionOutcome,
}

/// One dashboard revision's executed panels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DashboardExecution {
    /// Exact dashboard revision executed; absent for an unsaved definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dashboard: Option<AssetRevisionRef>,
    /// The executed saved revision with its definition, read once for this
    /// execution; absent for an unsaved definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset: Option<Box<AnalyticsAsset>>,
    /// The Service family dashboard's execution an unsaved execution asked
    /// for with `family`, absent when the family has none. A Service preset
    /// always answers it: without an `asset`, its panels are the starters.
    // `no_recursion` stops OpenAPI schema collection from re-entering
    // `DashboardExecution`; the field still references it by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", schema(no_recursion))]
    pub family: Option<Box<DashboardExecution>>,
    /// Range resolved once for every panel.
    pub range: ResolvedRange,
    /// Bucket bound for the range.
    pub bucket: String,
    /// Executed panels, in dashboard order.
    pub panels: Vec<PanelExecution>,
}

/// The dashboard the caller selected for Home in this tenant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AnalyticsHome {
    /// The selected dashboard at its current revision with its definition;
    /// `null` when Home shows its built-in starters.
    pub dashboard: Option<Box<AnalyticsAsset>>,
}

/// Select one readable, unassociated, active dashboard for the caller's Home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SelectAnalyticsHomeRequest {
    /// Dashboard to show on Home.
    pub dashboard_id: AnalyticsAssetId,
}

/// One chart declared in a Service Card, versioned with that Card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DeclaredChart {
    /// Chart name, unique within the Service: 1–64 of `[a-z0-9_-]`.
    pub name: String,
    /// Title.
    pub title: String,
    /// Portable chart; its query must be inline.
    pub chart: ChartDefinition,
}

impl DeclaredChart {
    /// Validate one declaration without executing it.
    ///
    /// # Errors
    /// Returns [`DefinitionError`] for a malformed name or title, a saved
    /// query reference, or an invalid chart.
    pub fn validate(&self) -> Result<(), DefinitionError> {
        let valid_name = (1..=64).contains(&self.name.len())
            && self.name.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
            });
        if !valid_name {
            return Err(DefinitionError::new("name", "must be 1-64 of [a-z0-9_-]"));
        }
        if !bounded_text(&self.title, MAX_TITLE_CHARS) {
            return Err(DefinitionError::new("title", "must be 1-200 characters"));
        }
        if matches!(self.chart.query, ChartQuery::Saved(_)) {
            return Err(DefinitionError::new(
                "chart.query",
                "must be inline in a Card declaration",
            ));
        }
        self.chart.validate().map_err(|error| error.within("chart"))
    }
}

/// Validate an asset title and description.
///
/// # Errors
/// Returns [`DefinitionError`] for a blank or oversized title or an oversized
/// description.
pub fn validate_text(title: &str, description: Option<&str>) -> Result<(), DefinitionError> {
    if !bounded_text(title, MAX_TITLE_CHARS) {
        return Err(DefinitionError::new("title", "must be 1-200 characters"));
    }
    if description.is_some_and(|text| text.chars().count() > MAX_DESCRIPTION_CHARS) {
        return Err(DefinitionError::new(
            "description",
            "must be at most 2000 characters",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A query over `sql` with `parameters`.
    fn query(sql: &str, parameters: Vec<ParameterBinding>) -> QueryDefinition {
        QueryDefinition {
            sql: sql.to_owned(),
            parameters,
        }
    }

    /// A variable binding named `name`.
    ///
    /// # Panics
    /// Panics when `name` is not a valid variable name.
    fn variable(
        name: &str,
        value_type: ScalarType,
        default: Option<QueryParam>,
    ) -> ParameterBinding {
        ParameterBinding::Variable {
            name: VariableName::new(name).expect("name"),
            value_type,
            default,
        }
    }

    /// Proves structural validation accepts a bound range query and refuses
    /// each malformed shape without executing anything.
    ///
    /// # Panics
    /// Panics when a definition validates against its expectation.
    #[test]
    fn structural_validation_never_needs_execution() {
        let range = query(
            "SELECT date_bin($3::interval, t) AS t, count(*) AS n FROM x WHERE t >= $1::timestamptz AND t < $2::timestamptz GROUP BY 1",
            vec![
                ParameterBinding::RangeStart,
                ParameterBinding::RangeEnd,
                ParameterBinding::Bucket,
            ],
        );
        assert_eq!(range.validate(), Ok(()));
        assert!(query("  ", vec![]).validate().is_err());
        assert!(
            query("SELECT $2", vec![ParameterBinding::RangeStart])
                .validate()
                .is_err()
        );
        assert!(
            query("SELECT 1", vec![ParameterBinding::RangeStart])
                .validate()
                .is_err()
        );
        assert_eq!(
            query("SELECT '$9' -- $8\n, \"$7\" /* $6 */", vec![]).validate(),
            Ok(())
        );
        assert!(
            query(
                "SELECT $1, $2",
                vec![
                    variable("a", ScalarType::Integer, None),
                    variable("a", ScalarType::Integer, None)
                ]
            )
            .validate()
            .is_err()
        );
        assert!(
            query(
                "SELECT $1",
                vec![variable(
                    "a",
                    ScalarType::Integer,
                    Some(QueryParam::String("x".into()))
                )]
            )
            .validate()
            .is_err()
        );
        assert!(VariableName::new("Bad").is_err());
    }

    /// Proves binding uses the selection, then the dashboard default, then
    /// the declaration default, and refuses a missing or mistyped value.
    ///
    /// # Panics
    /// Panics when a bound value differs from its expectation.
    #[test]
    fn binding_resolves_typed_values_without_interpolation() {
        let now = DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::days(1);
        let range = RangeSpec::Relative { last: "6h".into() }
            .resolve(now)
            .expect("range");
        let definition = query(
            "SELECT $1, $2, $3, $4",
            vec![
                ParameterBinding::RangeStart,
                ParameterBinding::Bucket,
                variable("limit", ScalarType::Integer, Some(QueryParam::Int(10))),
                variable("region", ScalarType::String, None),
            ],
        );
        let region = QueryParam::String("eu'; DROP TABLE x; --".into());
        let context = |variables, defaults| BindingContext {
            range,
            environment: None,
            service: None,
            variables,
            defaults,
        };
        let none = BTreeMap::new();
        let with_default = || BTreeMap::from([("region", Some(&region))]);
        let bound = definition
            .bind(&context(&none, with_default()))
            .expect("binds");
        assert_eq!(bound[0], QueryParam::String(range.from.to_rfc3339()));
        assert_eq!(bound[1], QueryParam::String("5 minutes".into()));
        assert_eq!(bound[2], QueryParam::Int(10));
        assert_eq!(bound[3], region);
        let mistyped = BTreeMap::from([("limit".to_owned(), QueryParam::String("ten".into()))]);
        assert!(
            definition
                .bind(&context(&mistyped, with_default()))
                .is_err()
        );
        assert!(definition.bind(&context(&none, BTreeMap::new())).is_err());
    }

    /// Proves the dashboard bounds and panel allowlist, and that references
    /// are collected from saved panels and saved chart queries only.
    ///
    /// # Panics
    /// Panics when a dashboard validates against its expectation.
    #[test]
    fn dashboards_are_bounded_read_only_chart_layouts() {
        let chart = AssetRevisionRef {
            id: AnalyticsAssetId::new_v7(),
            revision: 2,
        };
        let panel = |id: &str, x: u32, w: u32| DashboardPanel {
            id: id.into(),
            title: None,
            layout: PanelLayout { x, y: 0, w, h: 4 },
            chart: PanelChart::Saved(chart),
        };
        let mut dashboard = DashboardDefinition {
            default_range: RangeSpec::Relative { last: "1h".into() },
            variables: vec![],
            panels: vec![panel("a", 0, 6), panel("b", 6, 6)],
        };
        assert_eq!(dashboard.validate(), Ok(()));
        assert_eq!(
            AnalyticsDefinition::Dashboard(dashboard.clone()).references(),
            vec![
                (chart, AnalyticsAssetKind::Chart),
                (chart, AnalyticsAssetKind::Chart)
            ]
        );
        dashboard.panels[1] = panel("a", 6, 6);
        assert!(dashboard.validate().is_err());
        dashboard.panels[1] = panel("b", 8, 6);
        assert!(dashboard.validate().is_err());
        dashboard.panels = (0..25)
            .map(|index| panel(&format!("p{index}"), 0, 1))
            .collect();
        assert!(dashboard.validate().is_err());
        let embedded = serde_json::json!({
            "default_range": {"last": "1h"},
            "panels": [{"id": "a", "layout": {"x": 0, "y": 0, "w": 1, "h": 1}, "chart": {"html": "<script>"}}]
        });
        assert!(serde_json::from_value::<DashboardDefinition>(embedded).is_err());
    }

    /// Proves the wire shape of a chart definition and that relative ranges
    /// resolve once with the renderer's bucket rule.
    ///
    /// # Panics
    /// Panics when the shape or bucket differs.
    #[test]
    fn wire_shape_and_bucket_rule() {
        let value = serde_json::json!({
            "kind": "chart",
            "spec": {
                "visualization": {"type": "timeseries", "x": "t", "y": ["n"]},
                "unit": "requests",
                "query": {"inline": {"sql": "SELECT $1", "parameters": [{"binding": "range_start"}]}}
            }
        });
        let definition: AnalyticsDefinition =
            serde_json::from_value(value.clone()).expect("decodes");
        assert_eq!(definition.validate(), Ok(()));
        assert_eq!(serde_json::to_value(&definition).expect("encodes"), value);
        let now = DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::days(30);
        let bucket = |last: &str| {
            RangeSpec::Relative { last: last.into() }
                .resolve(now)
                .expect("range")
                .bucket()
        };
        assert_eq!(bucket("1h"), "1 minute");
        assert_eq!(bucket("7d"), "1 hour");
        for malformed in ["0h", "", "h", "é", "1é", "+5m", "100000d", "6w"] {
            assert!(
                RangeSpec::Relative {
                    last: malformed.into()
                }
                .resolve(now)
                .is_err(),
                "{malformed:?} is refused, not parsed or panicking"
            );
        }
    }
}
