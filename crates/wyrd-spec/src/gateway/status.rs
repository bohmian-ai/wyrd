//! Read-only Gateway status: price catalog freshness, prices in force,
//! enforcement quota state, replica-local deployment cooldown, and metadata
//! recording health.
//!
//! Every value is read from its enforcing owner on the replica that answers.
//! Quota consumption is that replica's charges plus its last refreshed view
//! of other replicas, so it is approximate across replicas and labelled with
//! the refresh time; a value the replica does not hold is null (unknown),
//! never zero. Provider-side rate limits are not tenant quotas and are not
//! reported here.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{
    CurrencyCode, GatewayLimitSubject, GatewayPolicySubject, GatewayPolicyTarget, GatewayPriceRate,
    ModelRef,
};
use crate::accounting::{AccountingPeriod, Decimal};
use crate::ids::ProviderDeploymentName;

/// Tenant Gateway status as one replica's enforcement owners hold it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayStatusView {
    /// Background price catalog state.
    pub catalog: GatewayPriceCatalogStatus,
    /// Catalog revision the tenant's monetary policy pinned for enforcement,
    /// or null when enforcement uses only tenant prices.
    pub enforcement_catalog_revision: Option<String>,
    /// Prices in force for each model the tenant prices or explicitly
    /// serves, for analytics and for enforcement.
    pub prices: Vec<GatewayModelPriceView>,
    /// One entry per configured limit measure and budget.
    pub quotas: Vec<GatewayQuotaView>,
    /// Replica-local cooldown of each deployment.
    pub deployments: Vec<GatewayDeploymentHealthView>,
    /// This replica's call metadata recording counts for the tenant.
    pub recording: GatewayRecordingHealth,
}

/// Freshness of the background price catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GatewayCatalogState {
    /// The last refresh succeeded within two refresh intervals.
    Current,
    /// A last-good revision is in force but older than two refresh intervals.
    Stale,
    /// No validated revision has been loaded.
    Unavailable,
}

/// Source, revision, and age of the active price catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayPriceCatalogStatus {
    /// Catalog source name, `genai-prices`.
    pub source: String,
    /// Freshness of the revision in force.
    pub state: GatewayCatalogState,
    /// Content revision in force for analytics, or null when none loaded.
    pub revision: Option<String>,
    /// When the revision in force was fetched.
    pub fetched_at: Option<DateTime<Utc>>,
    /// When this replica last attempted a refresh.
    pub last_attempt_at: Option<DateTime<Utc>>,
    /// Closed reason the last attempt failed, or null after success.
    pub last_error: Option<String>,
    /// Background refresh interval in seconds.
    pub refresh_interval_seconds: u64,
}

/// Where a price in force comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GatewayPriceSource {
    /// A tenant pricing version, which overrides the catalog.
    Tenant,
    /// The price catalog.
    Catalog,
}

/// The price one valuation uses for a model now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayPriceInForce {
    /// Tenant override or catalog.
    pub source: GatewayPriceSource,
    /// Pricing version calls record: the tenant version, or
    /// `catalog:<revision>`.
    pub version: String,
    /// Price currency.
    pub currency: CurrencyCode,
    /// Rates.
    pub rates: Vec<GatewayPriceRate>,
}

/// Analytics and enforcement prices of one model; null is unpriced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayModelPriceView {
    /// Model.
    pub model: ModelRef,
    /// Price analytics records new calls at.
    pub analytics: Option<GatewayPriceInForce>,
    /// Price budgets and unknown-cost refusal value new calls at.
    pub enforcement: Option<GatewayPriceInForce>,
}

/// Which configured policy a quota entry reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum GatewayQuotaScope {
    /// A rate or concurrency limit.
    Limit {
        /// Limited principals.
        subject: GatewayLimitSubject,
        /// Limited calls.
        target: GatewayPolicyTarget,
    },
    /// A spending budget.
    Budget {
        /// Budgeted principals.
        subject: GatewayPolicySubject,
        /// Budgeted calls.
        target: GatewayPolicyTarget,
        /// Accounting period.
        period: AccountingPeriod,
    },
}

/// The quantity a quota entry measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GatewayQuotaMeasure {
    /// Admitted requests in the current one-minute window.
    RequestsPerMinute,
    /// Tokens charged or held in the current one-minute window.
    TokensPerMinute,
    /// Calls running now.
    ConcurrentCalls,
    /// Spend in the current budget period.
    Spend,
}

/// Configured limit, consumption, remaining allowance, and reset of one
/// quota, with the refusal a covered call meets once it is exhausted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayQuotaView {
    /// Configured policy.
    pub scope: GatewayQuotaScope,
    /// Measured quantity.
    pub measure: GatewayQuotaMeasure,
    /// Configured limit.
    pub limit: Decimal,
    /// Current consumption, or null when this replica holds no usable view.
    pub consumed: Option<Decimal>,
    /// Limit minus consumption floored at zero, or null when unknown.
    pub remaining: Option<Decimal>,
    /// Budget currency; null for limits.
    pub currency: Option<CurrencyCode>,
    /// When the window or period resets; null for concurrency.
    pub resets_at: Option<DateTime<Utc>>,
    /// Stable error code a covered call is refused with when exhausted, or
    /// null for a budget that reports spend past its amount without
    /// refusing.
    pub refusal_code: Option<String>,
    /// When the shared view of other replicas was last refreshed, or null
    /// when it is not loaded; consumption older than 30 seconds is refused
    /// by enforcement as unhealthy.
    pub refreshed_at: Option<DateTime<Utc>>,
    /// Always true: replicas see each other's usage only after refresh.
    pub approximate: bool,
}

/// One deployment's cooldown on the answering replica.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayDeploymentHealthView {
    /// Deployment.
    pub deployment: ProviderDeploymentName,
    /// Whether this replica's breaker is cooling the deployment down, so it
    /// is tried after healthy candidates.
    pub cooling_down: bool,
}

/// One replica's call metadata recording counts for the tenant since start.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayRecordingHealth {
    /// Call rows staged for Bifrost.
    pub staged: u64,
    /// Call rows lost before staging, or shed by a full outbox.
    pub dropped: u64,
    /// When a row was last staged.
    pub last_staged_at: Option<DateTime<Utc>>,
    /// When a row was last lost.
    pub last_dropped_at: Option<DateTime<Utc>>,
    /// Closed reason of the last loss.
    pub last_drop_reason: Option<String>,
}
