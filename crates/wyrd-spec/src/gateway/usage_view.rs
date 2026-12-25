//! Bounded Gateway usage reads over recorded calls.
//!
//! Each summary request computes one section of one frozen window in one
//! analytical statement, so a refused or failed section never empties its
//! siblings. Costs are exact decimals kept apart per currency, and a call
//! without a usable price is counted as unpriced, never valued at zero.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::CurrencyCode;
use crate::accounting::Decimal;
use crate::error::WyrdProblem;
use crate::ids::{ModelId, ProviderDeploymentName};

/// Deployment and model pairs one usage page returns.
pub const GATEWAY_USAGE_MODEL_PAGE: u32 = 50;

/// One independently computed part of a Gateway usage window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GatewayUsageSection {
    /// Calls, failures, refusals, and unpriced calls over the window.
    Counts,
    /// Known cost per currency over the window.
    Costs,
    /// Counts and known costs together, for a one-statement overview.
    Totals,
    /// Calls per bucket by outcome.
    Outcomes,
    /// Approximate call duration percentiles per bucket.
    Latency,
    /// Unpriced calls from the start of one UTC calendar month.
    Unpriced,
}

/// Request body for `POST /admin/gateway/usage/summary`.
///
/// The window is exactly 24 hours, 7 days, or 30 days, bucketed by one hour,
/// six hours, or one day from its start. The `unpriced` section instead
/// starts at a UTC calendar month and ends within it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayUsageSummaryRequest {
    /// Inclusive UTC start of the calls' start times.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end of the calls' start times.
    pub to: DateTime<Utc>,
    /// Only calls that requested this deployment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<ProviderDeploymentName>,
    /// The section to compute.
    pub section: GatewayUsageSection,
}

/// Calls of one population by outcome.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayUsageCounts {
    /// Every recorded call.
    pub requests: u64,
    /// Admitted calls that ended without success.
    pub failed: u64,
    /// Calls refused before any provider attempt.
    pub refused: u64,
    /// Calls that succeeded or reported usage but have no usable price.
    pub unpriced: u64,
}

/// Known cost of one population in one currency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayKnownCost {
    /// Currency of `amount`.
    pub currency: CurrencyCode,
    /// Exact sum of the priced calls' costs.
    pub amount: Decimal,
}

/// Calls that started in one bucket, by outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayOutcomeBucket {
    /// Inclusive UTC bucket start.
    pub bucket_start: DateTime<Utc>,
    /// Calls that succeeded.
    pub succeeded: u64,
    /// Admitted calls that ended without success.
    pub failed: u64,
    /// Calls refused before any provider attempt.
    pub refused: u64,
}

/// Approximate duration of the calls that started in one bucket.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayLatencyBucket {
    /// Inclusive UTC bucket start.
    pub bucket_start: DateTime<Utc>,
    /// Approximate median seconds; absent when no call started in the bucket.
    pub p50_seconds: Option<f64>,
    /// Approximate 95th percentile seconds; absent when no call started in
    /// the bucket.
    pub p95_seconds: Option<f64>,
}

/// Response body for `POST /admin/gateway/usage/summary`, tagged by section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "section", rename_all = "snake_case", deny_unknown_fields)]
pub enum GatewayUsageSummaryResponse {
    /// Calls by outcome over the window.
    Counts {
        /// The window's calls.
        counts: GatewayUsageCounts,
    },
    /// Known cost per currency over the window.
    Costs {
        /// One entry per currency, in currency order.
        costs: Vec<GatewayKnownCost>,
    },
    /// Counts and known costs of the same calls.
    Totals {
        /// The window's calls.
        counts: GatewayUsageCounts,
        /// One entry per currency, in currency order.
        costs: Vec<GatewayKnownCost>,
    },
    /// Calls per bucket by outcome.
    Outcomes {
        /// Bucket width in milliseconds.
        interval_ms: i64,
        /// Every bucket of the window, zero where no call started.
        buckets: Vec<GatewayOutcomeBucket>,
    },
    /// Approximate duration percentiles per bucket.
    Latency {
        /// Bucket width in milliseconds.
        interval_ms: i64,
        /// Every bucket of the window, absent values where no call started.
        buckets: Vec<GatewayLatencyBucket>,
    },
    /// Unpriced calls of the month to date.
    Unpriced {
        /// Calls that succeeded or reported usage but have no usable price.
        calls: u64,
    },
}

/// Request body for `POST /admin/gateway/usage/models`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayUsageModelsRequest {
    /// Inclusive UTC start of the calls' start times.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end of the calls' start times; the window is exactly 24
    /// hours, 7 days, or 30 days.
    pub to: DateTime<Utc>,
    /// Only calls that requested this deployment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<ProviderDeploymentName>,
    /// The `next` or `previous` cursor of a page over the same workspace,
    /// window, and deployment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Exact token totals of one model; a dimension no call reported is absent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayModelTokens {
    /// Input tokens, including cached input.
    pub input_tokens: Option<Decimal>,
    /// Output tokens.
    pub output_tokens: Option<Decimal>,
    /// Input tokens read from the provider's cache.
    pub cache_read_input_tokens: Option<Decimal>,
}

/// One requested deployment model's usage over the window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayModelUsage {
    /// Requested deployment.
    pub deployment: ProviderDeploymentName,
    /// Requested model.
    pub model: ModelId,
    /// The model's calls by outcome.
    pub counts: GatewayUsageCounts,
    /// Approximate 95th percentile duration in seconds.
    pub p95_seconds: Option<f64>,
    /// Token totals; absent when their read failed.
    pub tokens: Option<GatewayModelTokens>,
    /// Known cost per currency, in currency order; absent when its read
    /// failed.
    pub costs: Option<Vec<GatewayKnownCost>>,
}

/// Response body for `POST /admin/gateway/usage/models`: up to
/// [`GATEWAY_USAGE_MODEL_PAGE`] models in deployment then model order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayUsageModelsResponse {
    /// The page's models.
    pub models: Vec<GatewayModelUsage>,
    /// Cursor of the following page, if more models exist.
    pub next: Option<String>,
    /// Cursor of the preceding page, if this page continued one.
    pub previous: Option<String>,
    /// Why every shown model's tokens are absent, when their read failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_problem: Option<WyrdProblem>,
    /// Why every shown model's costs are absent, when their read failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub costs_problem: Option<WyrdProblem>,
}
