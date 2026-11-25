//! Tenant ingress accounting wire contracts.
//!
//! Wyrd counts the logical bytes a tenant sends it once, when they are
//! accepted, and records the counts as hourly deltas in the managed
//! `bifrost.system.usage_hourly` table. These types are the meter's closed
//! vocabulary and the tenant read contract every surface (HTTP, MCP, SDKs,
//! the UI) projects. They carry no commercial plan, cap, or price: billing
//! consumers read the same totals and own their own terms.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The meter version every summary this server produces is computed under.
///
/// Version 1 counts non-null logical typed values: fixed declared widths
/// (Boolean one byte), UTF-8 and binary content lengths, visible container
/// values and keys recursively, expanded dictionary and run-length values, and
/// compact canonical Variant JSON. Null values, server-managed bookkeeping
/// columns, and transport or storage framing count zero. An opaque object
/// counts its accepted length. A summary keeps the version it was computed
/// under forever.
pub const USAGE_METER_VERSION: u16 = 1;

/// Fully qualified name of the managed hourly usage table.
pub const USAGE_HOURLY_TABLE: &str = "bifrost.system.usage_hourly";

/// Default calendar months of hourly usage history a read can reach.
pub const DEFAULT_USAGE_RETENTION_MONTHS: u32 = 13;

/// Longest range one hourly read or export may cover, in days.
pub const MAX_HOURLY_RANGE_DAYS: i64 = 31;

/// Longest range one daily read or export may cover, in days.
pub const MAX_DAILY_RANGE_DAYS: i64 = 400;

/// Closed, low-cardinality category one usage count is attributed to.
///
/// The category derives from the trusted identity of the table the data was
/// accepted into, never from caller-supplied attributes.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
    schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    /// Spans accepted into `bifrost.traces`.
    Traces,
    /// Log records accepted into `bifrost.logs`.
    Logs,
    /// Metric series and points accepted into `bifrost.metrics`.
    Metrics,
    /// Verification records, evidence, and drift observations.
    Verification,
    /// Gateway call records.
    Gateway,
    /// Rows of tenant-defined Bifrost tables.
    CustomData,
    /// Accepted length of opaque uploaded objects, counted once per intake.
    ObjectContent,
    /// Any other managed data Wyrd retains for the tenant, such as audit
    /// history and object inventory metadata.
    OtherManaged,
}

impl UsageSource {
    /// Every source, in display order.
    pub const ALL: [Self; 8] = [
        Self::Traces,
        Self::Logs,
        Self::Metrics,
        Self::Verification,
        Self::Gateway,
        Self::CustomData,
        Self::ObjectContent,
        Self::OtherManaged,
    ];

    /// The stored and wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Traces => "traces",
            Self::Logs => "logs",
            Self::Metrics => "metrics",
            Self::Verification => "verification",
            Self::Gateway => "gateway",
            Self::CustomData => "custom_data",
            Self::ObjectContent => "object_content",
            Self::OtherManaged => "other_managed",
        }
    }

    /// Parse a stored spelling; `None` for any other text.
    #[must_use]
    pub fn parse(stored: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|source| source.as_str() == stored)
    }
}

/// Period a usage read groups its buckets by, in UTC.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum UsageGranularity {
    /// One bucket per UTC hour.
    Hour,
    /// One bucket per UTC day, the sum of its hours.
    #[default]
    Day,
}

/// Query of one tenant usage read or export.
///
/// `from` and `to` bound a half-open UTC range and are truncated to the
/// granularity's boundary. An hourly range covers at most
/// [`MAX_HOURLY_RANGE_DAYS`] days and a daily one [`MAX_DAILY_RANGE_DAYS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct UsageQuery {
    /// Inclusive start of the range.
    pub from: DateTime<Utc>,
    /// Exclusive end of the range.
    pub to: DateTime<Utc>,
    /// Bucket period; daily when omitted.
    #[serde(default)]
    pub granularity: UsageGranularity,
}

/// Accepted ingress of one source in one bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct UsageBucket {
    /// UTC start of the hour or day the data was accepted in.
    pub start: DateTime<Utc>,
    /// Category the data was accepted under.
    pub source: UsageSource,
    /// Exact logical bytes accepted.
    pub bytes: u64,
    /// Rows accepted.
    pub rows: u64,
    /// Opaque objects accepted.
    pub objects: u64,
}

/// Accepted ingress of one source across the whole range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct UsageSourceTotal {
    /// The category.
    pub source: UsageSource,
    /// Exact logical bytes accepted in the range.
    pub bytes: u64,
    /// Rows accepted in the range.
    pub rows: u64,
    /// Opaque objects accepted in the range.
    pub objects: u64,
}

/// How current the recorded totals are.
///
/// Accounting is eventual: accepted data is counted after it is staged and
/// published, and the background projector records it within about a minute
/// after that. `last_projected_at` is not proof that all earlier intake is
/// counted; a backlog means some hours may still grow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct UsageFreshness {
    /// When the latest delivery of this tenant's usage was recorded; `None`
    /// when none has been.
    pub last_projected_at: Option<DateTime<Utc>>,
    /// Published summaries not yet recorded in the usage table.
    pub pending_summaries: u64,
    /// When the oldest pending summary was published; `None` without backlog.
    pub oldest_pending_at: Option<DateTime<Utc>>,
}

/// One tenant's accepted ingress over a range.
///
/// Totals are sums of recorded hourly deltas. Hours before
/// `accounting_start` or `retained_from` are unavailable, never zero. A
/// `provisional` report may still grow as late deltas land in their original
/// hours. Retained physical storage and compression are not part of this
/// report; ingress is counted from accepted logical values, never inferred
/// from stored file sizes. Core imposes no commercial cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct UsageReport {
    /// Meter version every reported count was computed under.
    pub meter_version: u16,
    /// Instant this deployment began counting; earlier intake is unavailable.
    pub accounting_start: DateTime<Utc>,
    /// Earliest hour the configured history retention still serves.
    pub retained_from: DateTime<Utc>,
    /// Bucket period of `buckets`.
    pub granularity: UsageGranularity,
    /// Inclusive start of the reported range.
    pub from: DateTime<Utc>,
    /// Exclusive end of the reported range.
    pub to: DateTime<Utc>,
    /// Nonzero buckets in start, then source order.
    pub buckets: Vec<UsageBucket>,
    /// Every source's range total, in [`UsageSource::ALL`] order.
    pub totals: Vec<UsageSourceTotal>,
    /// Exact logical bytes accepted in the range across every source.
    pub total_bytes: u64,
    /// Whether the totals may still grow.
    pub provisional: bool,
    /// Recording freshness.
    pub freshness: UsageFreshness,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every source round-trips through its stored and wire spelling.
    ///
    /// # Panics
    /// Panics when a spelling does not parse back to its source.
    #[test]
    fn usage_sources_round_trip() {
        for source in UsageSource::ALL {
            assert_eq!(UsageSource::parse(source.as_str()), Some(source));
            assert_eq!(
                serde_json::to_value(source).expect("source serializes"),
                serde_json::Value::String(source.as_str().to_owned())
            );
        }
        assert_eq!(UsageSource::parse("request"), None);
    }
}
