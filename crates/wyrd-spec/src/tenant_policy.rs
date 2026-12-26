//! Tenant resource policy, resource pricing, and serving-snapshot contracts.
//!
//! A tenant policy document holds optional resource budgets, retention, the
//! member limit, and the tenant's Gateway governance. A separate pricing
//! document holds monthly resource pricing used only for usage estimates.
//! Each document carries a `schema_version`; every accepted change becomes an
//! immutable server-minted revision, which is a different identity from the
//! document format, the usage meter version, and Gateway model-price versions.
//!
//! Budgets are optional and report by default; only an explicit `reject`
//! refuses new covered work. Core carries no plan names, prices, or included
//! commercial allowances: operators supply values through these contracts.
//! Persistence, authorization, activation, and enforcement stay in
//! `wyrd-server`.

use std::collections::HashSet;
use std::num::{NonZeroU32, NonZeroU64};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::accounting::{AccountingPeriod, BudgetExhaustionAction, Decimal};
use crate::gateway::{CurrencyCode, GatewayContractError, GatewayGovernancePolicy};
use crate::ids::{DataTenantId, TenantPolicyRevisionId, UsagePricingRevisionId};
use crate::subscription::{SubscriptionDelinquency, SubscriptionTerm};
use crate::usage::UsageStorage;
use crate::vala::expiration::ExpirationHorizon;

/// Why one tenant policy value is not acceptable.
///
/// `field` is a JSON-pointer-like path (`resources.retention[1].table`)
/// naming the offending value so every surface reports the same location;
/// `reason` is a closed, human-readable explanation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("tenant policy field {field} is invalid: {reason}")]
pub struct TenantPolicyError {
    /// Path of the rejected value inside the submitted document.
    pub field: String,
    /// Stable explanation of the violated rule.
    pub reason: &'static str,
}

impl TenantPolicyError {
    /// Builds one tenant policy error for `field`.
    #[must_use]
    pub fn new(field: impl Into<String>, reason: &'static str) -> Self {
        Self {
            field: field.into(),
            reason,
        }
    }
}

/// Versioned tenant policy document.
///
/// Encoded as `{"schema_version": "1", "spec": {...}}`. An incompatible
/// definition needs a new schema version, never a reinterpretation of `1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "schema_version", content = "spec", deny_unknown_fields)]
pub enum TenantPolicyDocument {
    /// Schema version 1.
    #[serde(rename = "1")]
    V1(TenantPolicyV1),
}

impl Default for TenantPolicyDocument {
    /// The default policy every new tenant starts with: no budgets, no
    /// retention horizon, no member limit, and the empty Gateway policy.
    fn default() -> Self {
        Self::V1(TenantPolicyV1::default())
    }
}

impl TenantPolicyDocument {
    /// Validates the document's version-specific rules.
    ///
    /// # Errors
    ///
    /// Returns [`TenantPolicyError`] naming the first offending value.
    pub fn validate(&self) -> Result<(), TenantPolicyError> {
        match self {
            Self::V1(policy) => policy.validate(),
        }
    }
}

/// Version 1 of the tenant policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TenantPolicyV1 {
    /// Resource budgets, retention, and member limit.
    pub resources: TenantResourcePolicyV1,
    /// Gateway limits, spending budgets, pricing, and unknown-cost handling.
    pub gateway: GatewayGovernancePolicy,
}

impl TenantPolicyV1 {
    /// Validates the resource section and the Gateway section.
    ///
    /// # Errors
    ///
    /// Returns [`TenantPolicyError`] naming the first offending value; a
    /// Gateway violation is reported under `gateway.`.
    pub fn validate(&self) -> Result<(), TenantPolicyError> {
        self.resources.validate()?;
        self.gateway
            .validate()
            .map_err(|GatewayContractError { field, reason }| {
                TenantPolicyError::new(format!("gateway.{field}"), reason)
            })
    }
}

/// Resource budgets, Bifrost retention, and the tenant member limit.
///
/// Every field is optional: an absent budget is not configured, an absent
/// `default_retention` retains, and an absent `member_limit` is unlimited.
/// Retention applies only to eligible Bifrost tables and never expires Cards
/// or standalone Files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TenantResourcePolicyV1 {
    /// Budget on accepted logical Bifrost ingress per UTC calendar period.
    pub bifrost_ingress: Option<IngressBudget>,
    /// Budget on current retained standalone-object bytes.
    pub object_storage: Option<StorageCapacityBudget>,
    /// Horizon for eligible tables without a rule; absent retains.
    pub default_retention: Option<ExpirationHorizon>,
    /// Exact per-table overrides; at most one rule per table.
    #[serde(default)]
    pub retention: Vec<TableRetentionRule>,
    /// Most tenant members the provisioning owner admits; absent is
    /// unlimited. Not a byte counter.
    #[cfg_attr(feature = "server", schema(value_type = Option<u32>, minimum = 1))]
    pub member_limit: Option<NonZeroU32>,
}

impl TenantResourcePolicyV1 {
    /// Rejects an out-of-range horizon and a duplicated retention-rule table.
    ///
    /// The table name itself, its namespace, existence, ownership, and
    /// declared minimum are checked on the server write path by the existing
    /// Bifrost table-name and expiration owners.
    ///
    /// # Errors
    ///
    /// Returns [`TenantPolicyError`] naming the first offending value under
    /// `resources.`.
    pub fn validate(&self) -> Result<(), TenantPolicyError> {
        let horizon = |field: String, horizon: ExpirationHorizon| {
            if horizon.is_valid() {
                Ok(())
            } else {
                Err(TenantPolicyError::new(
                    field,
                    "must be 1..=36500 days or 1..=1200 months",
                ))
            }
        };
        if let Some(default) = self.default_retention {
            horizon("resources.default_retention".to_owned(), default)?;
        }
        let mut tables = HashSet::new();
        for (index, rule) in self.retention.iter().enumerate() {
            let field = format!("resources.retention[{index}]");
            if !tables.insert(rule.table.as_str()) {
                return Err(TenantPolicyError::new(
                    format!("{field}.table"),
                    "duplicate table",
                ));
            }
            if let Some(value) = rule.horizon {
                horizon(format!("{field}.horizon"), value)?;
            }
        }
        Ok(())
    }
}

/// Budget on accepted logical Bifrost ingress in one UTC calendar period.
///
/// Counts accepted Bifrost data once; standalone uploads, physical
/// persistence, and compaction are excluded. Policy edits never reset the
/// period's measured use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct IngressBudget {
    /// Calendar period the bytes accrue over.
    pub period: AccountingPeriod,
    /// Accepted bytes allowed per period.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    #[cfg_attr(feature = "server", schema(value_type = u64, minimum = 1))]
    pub bytes: NonZeroU64,
    /// What admission does once the budget is exhausted.
    #[serde(default)]
    pub on_exhaustion: BudgetExhaustionAction,
}

/// Budget on current retained standalone-object bytes.
///
/// Has no period: confirmed deletion frees capacity once measurement
/// refreshes. Bifrost-owned data and metadata files do not count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct StorageCapacityBudget {
    /// Retained standalone-object bytes allowed.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    #[cfg_attr(feature = "server", schema(value_type = u64, minimum = 1))]
    pub bytes: NonZeroU64,
    /// What admission does once the budget is exhausted.
    #[serde(default)]
    pub on_exhaustion: BudgetExhaustionAction,
}

/// A resource a tenant budget covers, named by the operation admitting new
/// work: Bifrost data ingestion checks `bifrost_ingress`, standalone object
/// creation checks `object_storage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum BudgetedResource {
    /// Accepted logical Bifrost ingress in the budget's UTC period
    /// ([`IngressBudget`]).
    BifrostIngress,
    /// Currently retained standalone-object bytes ([`StorageCapacityBudget`]).
    ObjectStorage,
}

/// Which rule source a budget comes from: the tenant's own rules, the
/// operator's protected rules, or the plan's default allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum BudgetOrigin {
    /// The tenant administrator's rules.
    Tenant,
    /// The platform operator's protected rules.
    Operator,
    /// The default allowance of the tenant's plan. An operator budget on the
    /// same resource and period replaces it until that budget is removed.
    Plan,
}

/// How one budget stands against the latest measured use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum BudgetState {
    /// Measured use is below the limit.
    Within,
    /// No current measurement, so remaining capacity is unknown, never zero.
    NotMeasured,
    /// Use reached the limit of a budget that reports and still admits work.
    ExhaustedReported,
    /// Use reached the limit of a rejecting budget: new work is refused.
    Rejected,
}

/// One source's budget on one resource, as the policy owner evaluates it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ResourceBudgetStatus {
    /// Resource the budget covers.
    pub resource: BudgetedResource,
    /// Rule source of the budget.
    pub origin: BudgetOrigin,
    /// The ingress budget's period; `null` for object capacity.
    pub period: Option<AccountingPeriod>,
    /// The budget's limit, in bytes.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    pub limit_bytes: u64,
    /// What admission does once the budget is exhausted.
    pub on_exhaustion: BudgetExhaustionAction,
    /// Whether admission applies this budget. `false` only for a plan
    /// default an operator budget replaces.
    pub in_effect: bool,
    /// Whether this is the budget that limits the resource: of those in
    /// effect, the rejecting one with the least remaining capacity, or the
    /// reporting one when none rejects. At most one per resource.
    pub limiting: bool,
    /// How the budget stands now.
    pub state: BudgetState,
}

/// One exhausted explicit `reject` budget that refused new work.
///
/// A refusal lists every blocking budget in the error's
/// `details.violations`. Ingress recovers in a new period or under a raised
/// limit; object capacity recovers after confirmed deletion is measured or
/// under a raised limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ResourceBudgetViolation {
    /// Resource the budget covers.
    pub resource: BudgetedResource,
    /// Rule source of the budget.
    pub origin: BudgetOrigin,
    /// Measured use, in bytes.
    pub used_bytes: u64,
    /// The budget's limit, in bytes.
    pub limit_bytes: u64,
    /// When the measured use was taken.
    pub measured_at: DateTime<Utc>,
    /// The ingress budget's calendar period; absent for object capacity,
    /// which has none, and for a plan allowance measured over the
    /// subscription's own cycle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<AccountingPeriod>,
    /// Inclusive start of the measured period; absent for object capacity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_from: Option<DateTime<Utc>>,
    /// Exclusive end of the measured period, when ingress budgets reset;
    /// absent for object capacity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_to: Option<DateTime<Utc>>,
}

/// Retention override for one exact fully qualified Bifrost table.
///
/// `Some(horizon)` selects that horizon; a present rule with `null` explicitly
/// retains; a table without a rule inherits `default_retention`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TableRetentionRule {
    /// Exact fully qualified Bifrost table name; no wildcards.
    ///
    /// The server write path validates the name with the existing Bifrost
    /// table-name owner; this contract checks only that it is not repeated.
    pub table: String,
    /// Horizon for the table, or `null` to retain it explicitly.
    pub horizon: Option<ExpirationHorizon>,
}

/// One immutable, activated tenant policy revision.
///
/// The server derives the tenant from authorization and the activation time
/// from PostgreSQL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TenantPolicyRevision {
    /// Owning tenant.
    pub tenant_id: DataTenantId,
    /// Revision identity.
    pub revision: TenantPolicyRevisionId,
    /// Instant the revision became effective.
    pub effective_from: DateTime<Utc>,
    /// Tenant-editable policy document.
    pub document: TenantPolicyDocument,
}

/// Versioned monthly resource-pricing document.
///
/// Encoded as `{"schema_version": "1", "spec": {...}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "schema_version", content = "spec", deny_unknown_fields)]
pub enum UsagePricingDocument {
    /// Schema version 1.
    #[serde(rename = "1")]
    V1(UsagePricing),
}

/// Monthly resource pricing used for usage estimates.
///
/// Separate from budgets: included amounts never refuse work. An absent
/// category has no configured charge; zero amounts are valid. One revision
/// applies to a whole UTC calendar month and a change takes effect the next
/// month, without proration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct UsagePricing {
    /// Currency of every amount.
    pub currency: CurrencyCode,
    /// Recurring monthly amount.
    pub base_fee: Decimal,
    /// Bifrost ingress pricing, which includes its storage.
    pub bifrost_ingress: Option<IngressPricing>,
    /// Standalone-object storage-time pricing.
    pub object_storage: Option<StoragePricing>,
}

/// Monthly Bifrost ingress pricing.
///
/// Overage bytes are the month's accepted bytes above `included_bytes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct IngressPricing {
    /// Accepted bytes included each month; zero is valid.
    pub included_bytes: u64,
    /// Rate charged for overage bytes.
    pub overage: ByteRate,
}

/// Exact amount per explicit byte quantity.
///
/// Cost is `bytes * amount / per_bytes`, in the parent pricing currency;
/// `per_bytes` of 1073741824 prices per GiB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ByteRate {
    /// Amount per `per_bytes`; zero is valid.
    pub amount: Decimal,
    /// Byte denominator of `amount`.
    #[cfg_attr(feature = "server", schema(value_type = u64, minimum = 1))]
    pub per_bytes: NonZeroU64,
}

/// Monthly standalone-object storage-time pricing in GiB-months.
///
/// Overage is measured GiB-months above `included_gib_month`, priced at
/// `overage_per_gib_month` in the parent pricing currency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct StoragePricing {
    /// GiB-months included each month; zero is valid.
    pub included_gib_month: Decimal,
    /// Amount per overage GiB-month; zero is valid.
    pub overage_per_gib_month: Decimal,
}

/// One immutable, activated resource-pricing revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct UsagePricingRevision {
    /// Owning tenant.
    pub tenant_id: DataTenantId,
    /// Revision identity.
    pub revision: UsagePricingRevisionId,
    /// Instant the revision became effective.
    pub effective_from: DateTime<Utc>,
    /// Pricing document.
    pub document: UsagePricingDocument,
}

/// Replace one source of a tenant's resource rules, guarded by the
/// effective revision.
///
/// A tenant administrator replaces the tenant's own rules; a platform
/// operator replaces the separately protected operator rules. Either write
/// preserves the other source, and a stale `expected_revision` changes
/// nothing. A tenant administers its retention through the Bifrost table
/// expiration routes, so its request carries none ([`Self::validate`]); an
/// operator's request carries its retention ceilings, which cap the
/// tenant's horizons, and is checked by
/// [`TenantResourcePolicyV1::validate`] alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PutTenantResourcesRequest {
    /// Revision the caller read; the write is refused once it is replaced.
    pub expected_revision: TenantPolicyRevisionId,
    /// Budgets and member limit replacing this source's rules, and for the
    /// operator its retention ceilings.
    pub resources: TenantResourcePolicyV1,
}

impl PutTenantResourcesRequest {
    /// Rejects invalid resource rules and any retention value: the tenant's
    /// write.
    ///
    /// # Errors
    ///
    /// Returns [`TenantPolicyError`] naming the first offending value under
    /// `resources.`.
    pub fn validate(&self) -> Result<(), TenantPolicyError> {
        self.resources.validate()?;
        if self.resources.default_retention.is_some() {
            return Err(TenantPolicyError::new(
                "resources.default_retention",
                "set through the Bifrost table expiration routes",
            ));
        }
        if !self.resources.retention.is_empty() {
            return Err(TenantPolicyError::new(
                "resources.retention",
                "set through the Bifrost table expiration routes",
            ));
        }
        Ok(())
    }
}

/// One source of a tenant's resource rules at the effective revision.
///
/// Answers a write of either source. The operator reads its rules as
/// [`OperatorResourcesView`]; the tenant's view is [`TenantPolicyRevision`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TenantResourcesRevision {
    /// Owning tenant.
    pub tenant_id: DataTenantId,
    /// Effective revision of the whole tenant policy.
    pub revision: TenantPolicyRevisionId,
    /// Instant the revision became effective.
    pub effective_from: DateTime<Utc>,
    /// This source's rules.
    pub resources: TenantResourcePolicyV1,
}

/// What a platform operator needs to change one tenant's limits: the
/// operator's own rules at the effective revision, and every source's
/// budgets beside the use they are measured against.
///
/// Carries limits and byte totals only, never the tenant's files or evidence.
/// `resources` is the exact body to edit and send back, so rules the operator
/// does not touch are preserved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct OperatorResourcesView {
    /// Tenant the rules apply to.
    pub tenant_id: DataTenantId,
    /// The tenant's display name.
    pub display_name: String,
    /// Effective revision of the whole tenant policy; the expected revision
    /// of the next write.
    pub revision: TenantPolicyRevisionId,
    /// Instant the revision became effective.
    pub effective_from: DateTime<Utc>,
    /// The operator's rules, retention ceilings included.
    pub resources: TenantResourcePolicyV1,
    /// Every source's budgets, those not in effect included.
    pub budgets: Vec<ResourceBudgetStatus>,
    /// Latest measured use, whether or not a budget covers it.
    pub usage: ResourceUsage,
    /// The hosted subscription's current cycle, as the workspace's
    /// administrators see it; absent without one.
    pub subscription: Option<SubscriptionTerm>,
    /// The unpaid renewal holding the workspace back, or the latest one it
    /// paid. At stage `review` the workspace waits for an operator; nothing is
    /// removed meanwhile.
    pub delinquency: Option<SubscriptionDelinquency>,
}

/// The latest measured use of each budgeted resource.
///
/// An absent slot is unknown, never zero. Each carries its real measurement
/// time; a change of policy never resets one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ResourceUsage {
    /// Accepted ingress in the current UTC day.
    pub ingress_day: Option<IngressUsage>,
    /// Accepted ingress in the current UTC month.
    pub ingress_month: Option<IngressUsage>,
    /// Accepted ingress in the subscription's current cycle, which a plan's
    /// monthly allowance is measured against; absent without a subscription.
    pub ingress_cycle: Option<IngressUsage>,
    /// Current retained storage.
    pub storage: Option<UsageStorage>,
}

/// A tenant's pricing in effect now and the revision scheduled after it.
///
/// A write applies from the next UTC calendar month, so `current` is absent
/// until the first scheduled month begins; absent pricing yields no
/// monetary estimate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct UsagePricingSchedule {
    /// Revision in effect now.
    pub current: Option<UsagePricingRevision>,
    /// Revision taking effect at the next UTC month start.
    pub next: Option<UsagePricingRevision>,
}

/// Versioned fixed-slot serving snapshot of one tenant's measurements.
///
/// Encoded as `{"schema_version": "1", "spec": {...}}`. Derived, rebuildable
/// state: it carries the latest measurement per slot and no history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "schema_version", content = "spec", deny_unknown_fields)]
pub enum TenantPolicySnapshot {
    /// Schema version 1.
    #[serde(rename = "1")]
    V1(TenantPolicySnapshotV1),
}

/// Version 1 of the serving snapshot.
///
/// A missing slot is unknown, never zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TenantPolicySnapshotV1 {
    /// Effective policy revision the measurements were calculated for.
    pub policy_revision: TenantPolicyRevisionId,
    /// Ingress meter version of the ingress measurements.
    pub meter_version: u16,
    /// Accepted ingress in the current UTC day.
    pub ingress_day: Option<IngressUsage>,
    /// Accepted ingress in the current UTC month.
    pub ingress_month: Option<IngressUsage>,
    /// Accepted ingress in the subscription's current cycle, which a plan's
    /// monthly allowance is measured against; absent without a subscription.
    pub ingress_cycle: Option<IngressUsage>,
    /// Current retained storage.
    pub storage: Option<UsageStorage>,
}

/// Accepted ingress measured over one period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct IngressUsage {
    /// Inclusive period start.
    pub from: DateTime<Utc>,
    /// Exclusive period end.
    pub to: DateTime<Utc>,
    /// Accepted logical bytes measured in the period.
    #[schemars(extend("x-wyrd-exact-integer" = true))]
    pub bytes: u64,
    /// When the measurement was taken.
    pub measured_at: DateTime<Utc>,
    /// Whether the measurement may still grow.
    pub provisional: bool,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        PutTenantResourcesRequest, TenantPolicyDocument, TenantPolicyRevision,
        TenantPolicySnapshot, UsagePricingDocument, UsagePricingRevision,
    };
    use crate::accounting::BudgetExhaustionAction;

    /// Decodes and validates a tenant policy document, or reports why not.
    fn policy(value: Value) -> Result<TenantPolicyDocument, String> {
        let document: TenantPolicyDocument =
            serde_json::from_value(value).map_err(|error| error.to_string())?;
        document.validate().map_err(|error| error.field)?;
        Ok(document)
    }

    /// The empty Gateway section.
    fn gateway() -> Value {
        json!({"limits": [], "budgets": [], "pricing": [], "unknown_cost": "allow_unpriced"})
    }

    /// Proves a complete policy round-trips through its exact versioned
    /// encoding, omitted actions default to allow-and-report, an explicit
    /// `null` retention rule stays distinct from an absent rule, and the
    /// default document has no budgets.
    ///
    /// # Panics
    /// Panics when the encoding, defaults, or validation change.
    #[test]
    fn tenant_policy_round_trips_with_report_defaults() {
        let submitted = json!({"schema_version": "1", "spec": {
            "resources": {
                "bifrost_ingress": {"period": "calendar_month_utc", "bytes": 1_073_741_824_u64},
                "object_storage": {"bytes": 10, "on_exhaustion": "reject"},
                "default_retention": {"amount": 13, "unit": "months"},
                "retention": [
                    {"table": "bifrost.custom.events", "horizon": {"amount": 30, "unit": "days"}},
                    {"table": "bifrost.custom.audit", "horizon": null},
                ],
                "member_limit": 25,
            },
            "gateway": gateway(),
        }});
        let TenantPolicyDocument::V1(decoded) = policy(submitted).expect("valid");
        let resources = &decoded.resources;
        assert_eq!(
            resources
                .bifrost_ingress
                .as_ref()
                .expect("ingress")
                .on_exhaustion,
            BudgetExhaustionAction::AllowAndReport
        );
        assert_eq!(
            resources
                .object_storage
                .as_ref()
                .expect("storage")
                .on_exhaustion,
            BudgetExhaustionAction::Reject
        );
        assert_eq!(resources.retention[1].horizon, None);
        let encoded =
            serde_json::to_value(TenantPolicyDocument::V1(decoded.clone())).expect("encodes");
        assert_eq!(encoded["schema_version"], json!("1"));
        assert_eq!(
            encoded["spec"]["resources"]["bifrost_ingress"]["on_exhaustion"],
            json!("allow_and_report")
        );
        assert_eq!(
            encoded["spec"]["resources"]["retention"][1],
            json!({"table": "bifrost.custom.audit", "horizon": null})
        );
        assert_eq!(
            serde_json::from_value::<TenantPolicyDocument>(encoded).expect("decodes"),
            TenantPolicyDocument::V1(decoded)
        );

        let default = serde_json::to_value(TenantPolicyDocument::default()).expect("encodes");
        assert_eq!(
            default,
            json!({"schema_version": "1", "spec": {
                "resources": {"bifrost_ingress": null, "object_storage": null,
                    "default_retention": null, "retention": [], "member_limit": null},
                "gateway": gateway(),
            }})
        );
        assert_eq!(policy(default), Ok(TenantPolicyDocument::default()));
        assert_eq!(
            policy(json!({"schema_version": "1", "spec": {"resources": {}, "gateway": gateway()}})),
            Ok(TenantPolicyDocument::default())
        );
    }

    /// Proves malformed amounts, unknown versions and fields, duplicate
    /// rules, invalid horizons, and invalid Gateway sections are refused,
    /// each at its own field.
    ///
    /// # Panics
    /// Panics when an invalid document is accepted or refused elsewhere.
    #[test]
    fn tenant_policy_refuses_invalid_documents() {
        let with = |resources: Value, gateway: Value| {
            policy(
                json!({"schema_version": "1", "spec": {"resources": resources, "gateway": gateway}}),
            )
        };
        for resources in [
            json!({"bifrost_ingress": {"period": "calendar_month_utc", "bytes": 0}}),
            json!({"bifrost_ingress": {"period": "calendar_week_utc", "bytes": 1}}),
            json!({"bifrost_ingress": {"period": "calendar_month_utc", "bytes": -1}}),
            json!({"object_storage": {"bytes": 1, "on_exhaustion": "block"}}),
            json!({"object_storage": {"bytes": "10"}}),
            json!({"member_limit": 0}),
            json!({"default_retention": {"amount": 1, "unit": "years"}}),
            json!({"plan": "pro"}),
        ] {
            assert!(with(resources.clone(), gateway()).is_err(), "{resources}");
        }
        for (resources, field) in [
            (
                json!({"retention": [
                    {"table": "bifrost.custom.events", "horizon": null},
                    {"table": "bifrost.custom.events", "horizon": {"amount": 1, "unit": "days"}},
                ]}),
                "resources.retention[1].table",
            ),
            (
                json!({"retention": [{"table": "t", "horizon": {"amount": 0, "unit": "days"}}]}),
                "resources.retention[0].horizon",
            ),
            (
                json!({"default_retention": {"amount": 1201, "unit": "months"}}),
                "resources.default_retention",
            ),
        ] {
            assert_eq!(with(resources, gateway()), Err(field.to_owned()));
        }
        let budget = json!({"subject": "tenant", "target": "all", "period": "calendar_day_utc",
            "amount": "1", "currency": "USD"});
        assert_eq!(
            with(
                json!({}),
                json!({"limits": [], "budgets": [budget.clone(), budget],
                "pricing": [], "unknown_cost": "reject"})
            ),
            Err("gateway.budgets[1]".to_owned())
        );
        assert!(
            policy(json!({"schema_version": "2", "spec": {"resources": {}, "gateway": gateway()}}))
                .is_err()
        );
        assert!(policy(json!({"resources": {}, "gateway": gateway()})).is_err());
    }

    /// Proves pricing accepts zero amounts and absent categories, round-trips
    /// exactly, and refuses malformed amounts, currencies, and denominators.
    ///
    /// # Panics
    /// Panics when a valid pricing document is refused or an invalid one
    /// decodes.
    #[test]
    fn usage_pricing_round_trips_and_refuses_malformed_amounts() {
        let pricing = |spec: Value| {
            serde_json::from_value::<UsagePricingDocument>(
                json!({"schema_version": "1", "spec": spec}),
            )
        };
        let full = json!({
            "currency": "USD", "base_fee": "0",
            "bifrost_ingress": {"included_bytes": 0,
                "overage": {"amount": "0.25", "per_bytes": 1_073_741_824_u64}},
            "object_storage": {"included_gib_month": "0", "overage_per_gib_month": "0.023"},
        });
        let decoded = pricing(full.clone()).expect("zero amounts are valid");
        assert_eq!(
            serde_json::to_value(&decoded).expect("encodes"),
            json!({"schema_version": "1", "spec": full})
        );
        pricing(json!({"currency": "EUR", "base_fee": "12.50",
            "bifrost_ingress": null, "object_storage": null}))
        .expect("absent categories have no charge");
        for spec in [
            json!({"currency": "USD", "base_fee": "-1"}),
            json!({"currency": "USD", "base_fee": 1}),
            json!({"currency": "usd", "base_fee": "1"}),
            json!({"currency": "USD", "base_fee": "1", "bifrost_ingress":
                {"included_bytes": 0, "overage": {"amount": "1", "per_bytes": 0}}}),
            json!({"currency": "USD", "base_fee": "1", "object_storage":
                {"included_gib_month": "1e3", "overage_per_gib_month": "1"}}),
            json!({"currency": "USD", "base_fee": "1", "plan": "pro"}),
        ] {
            assert!(pricing(spec.clone()).is_err(), "{spec}");
        }
    }

    /// Proves revisions and the snapshot keep independent UUIDv7 identities
    /// and their exact encodings, with missing measurements left unknown.
    ///
    /// # Panics
    /// Panics when a revision or snapshot stops round-tripping or a non-v7
    /// identity decodes.
    #[test]
    fn revisions_and_snapshot_round_trip() {
        let tenant = "0190f1b2-0000-7000-8000-000000000001";
        let policy_revision = "0190f1b2-0000-7000-8000-000000000002";
        let pricing_revision = "0190f1b2-0000-7000-8000-000000000003";
        let revision = json!({
            "tenant_id": tenant, "revision": policy_revision,
            "effective_from": "2026-11-30T00:00:00Z",
            "document": serde_json::to_value(TenantPolicyDocument::default()).expect("encodes"),
        });
        let decoded: TenantPolicyRevision =
            serde_json::from_value(revision.clone()).expect("decodes");
        assert_eq!(serde_json::to_value(decoded).expect("encodes"), revision);

        let pricing = json!({
            "tenant_id": tenant, "revision": pricing_revision,
            "effective_from": "2026-12-01T00:00:00Z",
            "document": {"schema_version": "1", "spec": {"currency": "USD", "base_fee": "0",
                "bifrost_ingress": null, "object_storage": null}},
        });
        let decoded: UsagePricingRevision =
            serde_json::from_value(pricing.clone()).expect("decodes");
        assert_eq!(serde_json::to_value(decoded).expect("encodes"), pricing);
        let mut v4 = pricing;
        v4["revision"] = json!("6a2f41a3-c54c-4b18-9c4d-3f4f6b0f9e11");
        assert!(serde_json::from_value::<UsagePricingRevision>(v4).is_err());

        let snapshot = json!({"schema_version": "1", "spec": {
            "policy_revision": policy_revision, "meter_version": 1,
            "ingress_day": null,
            "ingress_month": {"from": "2026-11-01T00:00:00Z", "to": "2026-12-01T00:00:00Z",
                "bytes": 42, "measured_at": "2026-11-30T12:00:00Z", "provisional": true},
            "ingress_cycle": null,
            "storage": null,
        }});
        let decoded: TenantPolicySnapshot =
            serde_json::from_value(snapshot.clone()).expect("decodes");
        let TenantPolicySnapshot::V1(slots) = &decoded;
        assert!(slots.ingress_day.is_none() && slots.storage.is_none());
        assert_eq!(serde_json::to_value(decoded).expect("encodes"), snapshot);
    }

    /// Proves a resource write carries budgets and the member limit, while
    /// retention is refused because the table expiration routes own it.
    ///
    /// # Panics
    /// Panics when the accepted fields or refusals change.
    #[test]
    fn resource_writes_refuse_retention() {
        let request = |resources: Value| {
            serde_json::from_value::<PutTenantResourcesRequest>(json!({
                "expected_revision": "01936b2e-7a3c-7d4e-8f00-000000000001",
                "resources": resources,
            }))
            .map_err(|error| error.to_string())?
            .validate()
            .map_err(|error| error.field)
        };
        assert_eq!(
            request(json!({
                "bifrost_ingress": {"period": "calendar_month_utc", "bytes": 10},
                "object_storage": {"bytes": 20, "on_exhaustion": "reject"},
                "default_retention": null,
                "member_limit": 3,
            })),
            Ok(())
        );
        assert_eq!(
            request(json!({"bifrost_ingress": null, "object_storage": null,
                "default_retention": {"amount": 30, "unit": "days"}, "member_limit": null})),
            Err("resources.default_retention".to_owned())
        );
        assert_eq!(
            request(json!({"bifrost_ingress": null, "object_storage": null,
                "default_retention": null, "member_limit": null,
                "retention": [{"table": "app.events", "horizon": null}]})),
            Err("resources.retention".to_owned())
        );
        assert!(
            request(json!({"bifrost_ingress": null, "object_storage": null,
                "default_retention": null, "member_limit": 0}))
            .is_err(),
            "a zero member limit is malformed"
        );
    }
}
