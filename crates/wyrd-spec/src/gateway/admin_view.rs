//! Bounded Gateway administration views and section mutations.
//!
//! Each view answers one administration screen in one request: the stored
//! configuration it needs, read in one bounded statement, plus the facts the
//! answering replica holds in memory (catalog freshness, quota consumption,
//! cooldown, recording counts). No view prepares an inference credential or
//! transmits retained price history it was not asked for. Lists are keyset
//! pages; a value the replica does not hold stays null, never zero.
//!
//! The section mutations change one part of governance or one model's
//! pricing without resubmitting the whole policy.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{
    CurrencyCode, GatewayBudget, GatewayCapturePolicy, GatewayFallbackPolicy, GatewayLimit,
    GatewayModelPricing, GatewayPriceCatalogStatus, GatewayPriceInForce, GatewayPriceRate,
    GatewayQuotaView, GatewayRecordingHealth, ModelRef, ProviderAdapter, ProviderCredentialState,
    ProviderCredentialView, ProviderDeployment, UnknownCostPolicy,
};
use crate::ids::{ModelId, ProviderCredentialName, ProviderDeploymentName};

/// Largest page any administration view returns.
pub const GATEWAY_VIEW_MAX_PAGE: u32 = 200;

/// Most retained pricing versions one history page returns.
pub const GATEWAY_PRICE_HISTORY_PAGE: u32 = 50;

/// Paging of an administration view.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct GatewayViewQuery {
    /// Cursor of the previous page: a deployment or credential name, or a
    /// `<deployment>/<model>` address on the Pricing view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Page size between 1 and 200; default 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 200))]
    #[cfg_attr(feature = "server", param(minimum = 1, maximum = 200))]
    pub limit: Option<u32>,
    /// Pricing view only: `<deployment>/<model>` whose retained versions to
    /// include.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Pricing view only: return history versions effective before this
    /// instant, the previous history page's `next_before`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<DateTime<Utc>>,
    /// Credentials view only: list just the credential of this name, so a
    /// selected credential beyond the first page is still shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<ProviderCredentialName>,
}

/// `GET /admin/gateway/views/overview`: what the Overview needs besides its
/// Bifrost reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayOverviewView {
    /// One page of deployment names, ordered by name.
    pub deployments: Vec<ProviderDeploymentName>,
    /// Cursor of the next page, present only when one may exist.
    pub next: Option<String>,
    /// This replica's call metadata recording counts.
    pub recording: GatewayRecordingHealth,
}

/// One deployment with the state of the credential it names and this
/// replica's cooldown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayDeploymentState {
    /// The stored deployment.
    pub deployment: ProviderDeployment,
    /// State of the credential it names; null when it names none or the
    /// credential does not exist.
    pub credential_state: Option<ProviderCredentialState>,
    /// Whether this replica is cooling the deployment down.
    pub cooling_down: bool,
}

/// `GET /admin/gateway/views/deployments`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayDeploymentsView {
    /// One page of deployments, ordered by name.
    pub deployments: Vec<GatewayDeploymentState>,
    /// Cursor of the next page, present only when one may exist.
    pub next: Option<String>,
    /// The tenant fallback policy, whose rules name deployments.
    pub fallback: GatewayFallbackPolicy,
}

/// A deployment's name and the models it lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayDeploymentModels {
    /// Deployment name.
    pub name: ProviderDeploymentName,
    /// Models it lists; null when it serves any model.
    pub models: Option<Vec<ModelId>>,
}

/// `GET /admin/gateway/views/controls`: governance without pricing history,
/// fallback, capture, and quota state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayControlsView {
    /// Rate and concurrency limits.
    pub limits: Vec<GatewayLimit>,
    /// Spending budgets.
    pub budgets: Vec<GatewayBudget>,
    /// Unknown-cost admission.
    pub unknown_cost: UnknownCostPolicy,
    /// The one currency active prices and budgets share, else `USD`.
    pub currency: CurrencyCode,
    /// Fallback policy.
    pub fallback: GatewayFallbackPolicy,
    /// Capture policy.
    pub capture: GatewayCapturePolicy,
    /// One quota entry per limit measure and budget, as this replica holds
    /// them.
    pub quotas: Vec<GatewayQuotaView>,
    /// One page of deployments a limit can target, ordered by name.
    pub deployments: Vec<GatewayDeploymentModels>,
    /// Cursor of the next deployment page, present only when one may exist.
    pub next: Option<String>,
}

/// The prices one model is valued at now and whether the tenant overrides it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayModelPricingSummary {
    /// Model.
    pub model: ModelRef,
    /// Adapter of its deployment; null when the deployment no longer exists.
    pub adapter: Option<ProviderAdapter>,
    /// Price analytics records new calls at.
    pub analytics: Option<GatewayPriceInForce>,
    /// Price budgets and unknown-cost refusal value new calls at.
    pub enforcement: Option<GatewayPriceInForce>,
    /// When the tenant version `analytics` uses took effect; null for a
    /// catalog price or none.
    pub since: Option<DateTime<Utc>>,
    /// Whether any tenant pricing version of the model is active.
    pub overridden: bool,
}

/// One page of a model's retained pricing versions, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayPriceHistory {
    /// The model's prices now.
    pub summary: GatewayModelPricingSummary,
    /// Versions ordered by `effective_at`, newest first.
    pub versions: Vec<GatewayModelPricing>,
    /// `before` of the next page, present only when one may exist.
    pub next_before: Option<DateTime<Utc>>,
}

/// `GET /admin/gateway/views/pricing`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayPricingView {
    /// Background price catalog state.
    pub catalog: GatewayPriceCatalogStatus,
    /// Catalog revision the monetary policy pinned for enforcement.
    pub enforcement_catalog_revision: Option<String>,
    /// The one currency active prices and budgets share, else `USD`.
    pub currency: CurrencyCode,
    /// One page of the models the tenant prices or lists on a deployment,
    /// ordered by deployment then model.
    pub models: Vec<GatewayModelPricingSummary>,
    /// Cursor of the next page, `<deployment>/<model>`, present only when one
    /// may exist.
    pub next: Option<String>,
    /// The requested model's history page; null when none was requested.
    pub history: Option<GatewayPriceHistory>,
}

/// A credential with the deployments that name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ProviderCredentialUse {
    /// The redacted credential.
    pub credential: ProviderCredentialView,
    /// Deployments naming it, ordered by name.
    pub deployments: Vec<ProviderDeploymentName>,
}

/// `GET /admin/gateway/views/credentials`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ProviderCredentialInventory {
    /// One page of credentials, ordered by name.
    pub credentials: Vec<ProviderCredentialUse>,
    /// Cursor of the next page, present only when one may exist.
    pub next: Option<String>,
}

/// `PATCH /admin/gateway/governance-policy`: replaces only the named
/// sections; pricing and omitted sections stay as stored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayGovernancePatch {
    /// Replacement limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Vec<GatewayLimit>>,
    /// Replacement budgets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budgets: Option<Vec<GatewayBudget>>,
    /// Replacement unknown-cost admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_cost: Option<UnknownCostPolicy>,
}

/// `POST /admin/gateway/model-prices`: a new active tenant pricing version
/// for one model. The server names it `tenant-<YYYY-MM-DD>`, adding `-2`,
/// `-3`, ... when the label is taken; earlier versions are kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayPriceVersionWrite {
    /// Priced model.
    pub model: ModelRef,
    /// Pricing currency; must match active prices and budgets.
    pub currency: CurrencyCode,
    /// Admission time from which it applies.
    pub effective_at: DateTime<Utc>,
    /// Non-empty rates.
    pub rates: Vec<GatewayPriceRate>,
}

/// `POST /admin/gateway/model-prices/retire`: stops every tenant pricing
/// version of one model; versions are retained.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayPriceRetirement {
    /// Model whose versions stop.
    pub model: ModelRef,
}

/// Outcome of a retirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayPriceRetired {
    /// Versions that were active and are now retired.
    pub retired: u64,
}
