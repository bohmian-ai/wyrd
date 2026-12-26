//! Tenant ingress accounting wire contracts.
//!
//! Wyrd counts the logical bytes a tenant sends it once, when they are
//! accepted, and records the counts as hourly deltas in the managed
//! `bifrost.system.usage_hourly` table. These types are the meter's closed
//! vocabulary and the tenant read contract every surface (HTTP, MCP, SDKs,
//! the UI) projects. They carry no commercial plan, cap, or price: a report
//! estimates charges only from the operator-supplied pricing revision of its
//! month, and billing consumers own their own terms.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::accounting::Decimal;
use crate::gateway::CurrencyCode;
use crate::ids::UsagePricingRevisionId;

/// The meter version every summary this server produces is computed under.
///
/// Version 1 counts non-null logical typed values: fixed declared widths
/// (Boolean one byte), UTF-8 and binary content lengths, visible container
/// values and keys recursively, expanded dictionary and run-length values, and
/// compact canonical Variant JSON. Null values, server-managed bookkeeping
/// columns, and transport or storage framing count zero. Standalone object
/// content and the object inventory that records it are not ingress; they are
/// measured as retained storage. A summary keeps the version it was computed
/// under forever.
pub const USAGE_METER_VERSION: u16 = 1;

/// Fully qualified name of the managed hourly usage table.
pub const USAGE_HOURLY_TABLE: &str = "bifrost.system.usage_hourly";

/// Fully qualified name of the managed hourly reconciled storage table.
pub const STORAGE_HOURLY_TABLE: &str = "bifrost.system.storage_hourly";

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
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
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
    /// Any other managed data Wyrd retains for the tenant, such as browser
    /// events. Wyrd's own audit and diagnostic records count nowhere.
    OtherManaged,
}

impl UsageSource {
    /// Every source, in display order.
    pub const ALL: [Self; 7] = [
        Self::Traces,
        Self::Logs,
        Self::Metrics,
        Self::Verification,
        Self::Gateway,
        Self::CustomData,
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
            Self::OtherManaged => "other_managed",
        }
    }

    /// Parse a stored spelling; `None` for any other text.
    #[must_use]
    pub fn parse(stored: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|source| source.as_str() == stored)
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
/// `from` and `to` bound a half-open UTC range; `from` rounds down and `to`
/// up to the granularity's boundary, so a partial bucket is included whole.
/// An hourly range covers at most [`MAX_HOURLY_RANGE_DAYS`] days and a daily
/// one [`MAX_DAILY_RANGE_DAYS`].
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

impl UsageQuery {
    /// This query with its range widened to whole buckets.
    ///
    /// # Errors
    /// Returns the reason when `from` is not before `to`, or the widened
    /// range is longer than the granularity allows.
    pub fn normalized(self) -> Result<Self, String> {
        if self.from >= self.to {
            return Err("usage range `from` must be before `to`".to_owned());
        }
        let (bucket, max_days) = match self.granularity {
            UsageGranularity::Hour => (3_600_i64, MAX_HOURLY_RANGE_DAYS),
            UsageGranularity::Day => (86_400_i64, MAX_DAILY_RANGE_DAYS),
        };
        let down = |at: DateTime<Utc>| {
            DateTime::from_timestamp(at.timestamp().div_euclid(bucket) * bucket, 0)
        };
        let from = down(self.from);
        let to = down(self.to - chrono::TimeDelta::microseconds(1))
            .and_then(|at| at.checked_add_signed(chrono::TimeDelta::seconds(bucket)));
        let (Some(from), Some(to)) = (from, to) else {
            return Err("usage range is outside the supported time range".to_owned());
        };
        if to - from > chrono::TimeDelta::days(max_days) {
            return Err(format!(
                "usage range covers more than {max_days} days at this granularity"
            ));
        }
        Ok(Self {
            from,
            to,
            granularity: self.granularity,
        })
    }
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
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    pub bytes: u64,
    /// Rows accepted.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    pub rows: u64,
    /// Opaque objects accepted; meter version 1 counts none, since object
    /// content is retained storage, not ingress.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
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
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    pub bytes: u64,
    /// Rows accepted in the range.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    pub rows: u64,
    /// Opaque objects accepted in the range; meter version 1 counts none.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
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

/// What one tenant's objects occupy in storage now, across every period.
///
/// Measured by listing object storage each hour. Reported apart from ingress:
/// compression and compaction change it while accepted ingress never
/// changes, and neither is inferred from the other. It says nothing about
/// what was stored earlier; [`UsageStoragePeriod`] measures that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct UsageStorage {
    /// Bytes of every stored object: Bifrost data and metadata files and
    /// standalone objects alike.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    pub stored_bytes: u64,
    /// Bytes of stored standalone objects only: Card, File, source-map, and
    /// Gateway capture content, the measure object capacity limits. Bifrost
    /// files are excluded; their storage is included in ingress.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    pub standalone_bytes: u64,
    /// The instant storage was listed at.
    pub measured_at: DateTime<Utc>,
    /// Whether the measure may still change: objects written or deleted since
    /// `measured_at` appear in the next measurement.
    pub provisional: bool,
}

/// Standalone object storage accrued over a range, the measure storage-time
/// pricing rates.
///
/// Accrual comes only from confirmed object lifetimes in hours proven
/// complete, never from a size sampled later. When `complete` is false an hour
/// is missing, so the measure is a partial sum and the storage charge is
/// withheld.
///
/// Each completed object counts its size for the part of its stored
/// lifetime inside the range, so an object deleted inside the range counts
/// until its deletion and one stored before the range counts from its
/// start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct UsageStoragePeriod {
    /// Inclusive start of the range.
    pub from: DateTime<Utc>,
    /// Exclusive end of the range.
    pub to: DateTime<Utc>,
    /// Exclusive end of the last hour measured: `to`, or the last hour proven
    /// so far; `from` when none is.
    pub measured_through: DateTime<Utc>,
    /// Exact byte-microseconds standalone objects occupied from `from`
    /// through `measured_through`, as an integer decimal.
    pub standalone_byte_microseconds: Decimal,
    /// Whether every due hour of the range is proven. Zero with `complete` is
    /// a measured zero; without it the range's storage time is unknown.
    pub complete: bool,
    /// Whether accrual may still change, because hours of the range are not
    /// measured yet.
    pub provisional: bool,
}

/// Estimated charges of one UTC calendar month under the pricing revision
/// pinned to it.
///
/// The revision in effect at the month's start prices the whole month; a
/// later pricing change applies from the next month, so a month is never
/// repriced or prorated. Amounts are exact sums of exact per-category
/// charges, rendered with at most 12 fractional digits (longer fractions
/// truncate), in `currency`; formatting them for display is the reader's.
/// An unpriced category contributes a known zero. A category whose usage is
/// unknown, such as ingress of a month that began before accounting or
/// retained history, is `None`, and so is `total_amount`: an incomplete sum
/// is never a claimed total.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct UsageEstimate {
    /// The pricing revision the month is priced under.
    pub pricing_revision: UsagePricingRevisionId,
    /// Currency of every amount.
    pub currency: CurrencyCode,
    /// The monthly base fee.
    pub base_amount: Decimal,
    /// Charge for accepted Bifrost ingress above the included bytes; `None`
    /// when the month's ingress is not completely measured.
    pub ingress_amount: Option<Decimal>,
    /// Charge for standalone object storage-time above the included
    /// GiB-months; `None` when it is not completely measured.
    pub storage_amount: Option<Decimal>,
    /// The base fee plus both charges; `None` while either is unknown.
    pub total_amount: Option<Decimal>,
    /// Whether an amount may still grow, as the report's totals may.
    pub provisional: bool,
}

/// One tenant's accepted ingress over a range, with its storage now.
///
/// Totals are sums of recorded hourly deltas. Hours before
/// `accounting_start` or `retained_from` are unavailable, never zero. A
/// `provisional` report may still grow as late deltas land in their original
/// hours. Retained physical storage is reported apart in `storage`; ingress
/// is counted from accepted logical values, never inferred from stored file
/// sizes, and accrued standalone storage over the range in
/// `storage_period`. Core imposes no commercial cap.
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
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    pub total_bytes: u64,
    /// Whether the totals may still grow.
    pub provisional: bool,
    /// Recording freshness.
    pub freshness: UsageFreshness,
    /// Storage the tenant's objects occupy now, independent of the range;
    /// `None` until it is first measured, which is unknown rather than zero.
    pub storage: Option<UsageStorage>,
    /// Standalone object storage accrued over the range.
    pub storage_period: UsageStoragePeriod,
    /// Estimated charges when the range is exactly one UTC calendar month
    /// with a pricing revision in effect at its start; `None` otherwise.
    pub estimate: Option<UsageEstimate>,
}

/// One tenant's accepted ingress this UTC month by source, with its current
/// storage: the bounded summary an overview shows.
///
/// It carries no buckets, storage time, or estimate; [`UsageReport`] does.
/// Hours before `accounting_start` are unavailable, never zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct UsageSummary {
    /// Meter version every reported count was computed under.
    pub meter_version: u16,
    /// Instant this deployment began counting; earlier intake is unavailable.
    pub accounting_start: DateTime<Utc>,
    /// Start of the current UTC calendar month.
    pub from: DateTime<Utc>,
    /// Exclusive end of the current UTC calendar month.
    pub to: DateTime<Utc>,
    /// Every source's total this month, in [`UsageSource::ALL`] order.
    pub totals: Vec<UsageSourceTotal>,
    /// Exact logical bytes accepted this month across every source.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    pub total_bytes: u64,
    /// Whether the totals may still grow; true until the month ends.
    pub provisional: bool,
    /// Storage the tenant's objects occupy now; `None` until it is first
    /// measured, which is unknown rather than zero.
    pub storage: Option<UsageStorage>,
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

    /// The instant RFC 3339 `text` names.
    ///
    /// # Panics
    /// Panics when `text` does not parse.
    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("test instant parses")
            .with_timezone(&Utc)
    }

    /// The query from `from` to `to` by `granularity`, both RFC 3339.
    ///
    /// # Panics
    /// Panics when either instant does not parse.
    fn query(from: &str, to: &str, granularity: UsageGranularity) -> UsageQuery {
        UsageQuery {
            from: at(from),
            to: at(to),
            granularity,
        }
    }

    /// A range widens outward to whole buckets, so the current partial hour
    /// or day is included rather than dropped.
    ///
    /// # Panics
    /// Panics when a valid range is refused or rounds wrongly.
    #[test]
    fn a_range_widens_to_whole_buckets() {
        let hourly = query(
            "2026-11-25T10:15:00Z",
            "2026-11-25T12:00:01Z",
            UsageGranularity::Hour,
        )
        .normalized()
        .expect("an hourly range is valid");
        assert_eq!(
            (hourly.from, hourly.to),
            (at("2026-11-25T10:00:00Z"), at("2026-11-25T13:00:00Z"))
        );
        let daily = query(
            "2026-11-01T00:00:00Z",
            "2026-11-25T09:30:00Z",
            UsageGranularity::Day,
        )
        .normalized()
        .expect("a daily range is valid");
        assert_eq!(
            (daily.from, daily.to),
            (at("2026-11-01T00:00:00Z"), at("2026-11-26T00:00:00Z"))
        );
    }

    /// An empty, reversed, or over-long range is refused with its reason.
    ///
    /// # Panics
    /// Panics when an invalid range is accepted.
    #[test]
    fn an_invalid_range_is_refused() {
        let same = "2026-11-25T10:00:00Z";
        assert!(
            query(same, same, UsageGranularity::Hour)
                .normalized()
                .is_err()
        );
        assert!(
            query(
                "2026-11-25T10:00:00Z",
                "2026-11-24T10:00:00Z",
                UsageGranularity::Day
            )
            .normalized()
            .is_err()
        );
        assert!(
            query(
                "2026-10-01T00:00:00Z",
                "2026-11-02T00:00:00Z",
                UsageGranularity::Hour
            )
            .normalized()
            .is_err()
        );
        assert!(
            query(
                "2025-01-01T00:00:00Z",
                "2026-11-25T00:00:00Z",
                UsageGranularity::Day
            )
            .normalized()
            .is_err()
        );
        assert!(
            query(
                "2026-10-25T00:00:00Z",
                "2026-11-25T00:00:00Z",
                UsageGranularity::Hour
            )
            .normalized()
            .is_ok()
        );
    }
}
