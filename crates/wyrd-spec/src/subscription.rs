//! Hosted subscription contracts: the plan catalog a deployment configures,
//! the workspace's subscription status and start request, and the adapter
//! contract between Wyrd and the billing authority.
//!
//! Core carries no plan names, prices or allowances; a deployment supplies
//! them in its [`SubscriptionCatalog`]. A client names a plan and the revisions
//! it was quoted, never an amount, an account or a redirect. The authority
//! collects payment and answers with an [`AuthorityOperation`]; Wyrd owns what
//! the workspace is entitled to, and applies only the terms it pinned when it
//! reserved the operation.

use std::collections::HashSet;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::accounting::Decimal;
use crate::gateway::CurrencyCode;
use crate::ids::{DataTenantId, SubscriptionOperationId, TenantPolicyRevisionId};
use crate::tenant_policy::{ByteRate, TenantPolicyError, TenantResourcePolicyV1, UsagePricing};
use crate::vala::expiration::ExpirationHorizon;

/// Longest accepted plan name, label or catalog revision, in bytes.
const MAX_NAME_BYTES: usize = 64;

/// One plan: what it costs and what it grants.
///
/// `pricing.bifrost_ingress.included_bytes` is the full allowance of one
/// monthly cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionPlan {
    /// Stable plan name, unique in its catalog.
    pub name: String,
    /// Name shown to people.
    pub label: String,
    /// Monthly price, included ingress and excess rate.
    pub pricing: UsagePricing,
    /// Plan default limits; operator overrides and the workspace's own limits
    /// still apply beside them.
    pub resources: TenantResourcePolicyV1,
}

impl SubscriptionPlan {
    /// Rejects a plan that could not be sold or applied as written; a `paid`
    /// plan has a price, and the free one costs nothing however much is used.
    ///
    /// # Errors
    /// Returns [`TenantPolicyError`] naming the first offending field: a name
    /// that is not 1 to 64 lowercase letters, digits and hyphens, an empty or
    /// overlong label, a base fee or excess rate on the wrong side of zero, a
    /// base fee finer than the currency's smallest unit, no included ingress, invalid limits, or per-table retention, which a plan
    /// does not enforce.
    pub fn validate(&self, paid: bool) -> Result<(), TenantPolicyError> {
        if self.name.is_empty()
            || self.name.len() > MAX_NAME_BYTES
            || !self
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(TenantPolicyError::new(
                "name",
                "must be 1 to 64 lowercase letters, digits and hyphens",
            ));
        }
        if self.label.trim().is_empty() || self.label.len() > MAX_NAME_BYTES {
            return Err(TenantPolicyError::new("label", "must be 1 to 64 bytes"));
        }
        if self.pricing.base_fee.is_zero() == paid {
            return Err(TenantPolicyError::new(
                "pricing.base_fee",
                "a paid plan has a positive monthly price and the free plan has none",
            ));
        }
        // Charged as it is stated, so it must be an amount that can be paid.
        if self.pricing.base_fee.fraction_digits()
            > usize::from(self.pricing.currency.minor_digits())
        {
            return Err(TenantPolicyError::new(
                "pricing.base_fee",
                "must be a whole number of the currency's smallest unit",
            ));
        }
        let Some(ingress) = &self.pricing.bifrost_ingress else {
            return Err(TenantPolicyError::new(
                "pricing.bifrost_ingress",
                "a plan states its included ingress and excess rate",
            ));
        };
        if !paid && !ingress.overage.amount.is_zero() {
            return Err(TenantPolicyError::new(
                "pricing.bifrost_ingress.overage.amount",
                "the free plan never charges for excess",
            ));
        }
        self.resources.validate()?;
        if !self.resources.retention.is_empty() {
            return Err(TenantPolicyError::new(
                "resources.retention",
                "a plan sets only a default retention",
            ));
        }
        Ok(())
    }

    /// Whether the plan costs anything; only the free plan does not.
    #[must_use]
    pub fn is_paid(&self) -> bool {
        !self.pricing.base_fee.is_zero()
    }

    /// Accepted bytes one full monthly cycle includes.
    #[must_use]
    pub fn included_bytes(&self) -> u64 {
        self.pricing
            .bifrost_ingress
            .as_ref()
            .map_or(0, |ingress| ingress.included_bytes)
    }
}

/// The plans a deployment offers, at one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionCatalog {
    /// Names this exact set of plans and prices; a quote is refused once the
    /// deployment's revision differs from the one it was read at.
    pub revision: String,
    /// What a canceled workspace moves to: no price, and its own limits.
    pub free: SubscriptionPlan,
    /// The paid plans, in the order they are offered.
    pub plans: Vec<SubscriptionPlan>,
}

impl SubscriptionCatalog {
    /// Rejects a catalog no quote could be read from.
    ///
    /// # Errors
    /// Returns [`TenantPolicyError`] naming the first offending field: an
    /// empty or overlong revision, no paid plans, a repeated plan name, an
    /// invalid plan, or plans priced in different currencies.
    pub fn validate(&self) -> Result<(), TenantPolicyError> {
        if self.revision.trim().is_empty() || self.revision.len() > MAX_NAME_BYTES {
            return Err(TenantPolicyError::new("revision", "must be 1 to 64 bytes"));
        }
        if self.plans.is_empty() {
            return Err(TenantPolicyError::new(
                "plans",
                "must name at least one plan",
            ));
        }
        self.free.validate(false).map_err(|error| {
            TenantPolicyError::new(format!("free.{}", error.field), error.reason)
        })?;
        let mut names = HashSet::from([self.free.name.as_str()]);
        for (index, plan) in self.plans.iter().enumerate() {
            plan.validate(true).map_err(|error| {
                TenantPolicyError::new(format!("plans[{index}].{}", error.field), error.reason)
            })?;
            if !names.insert(plan.name.as_str()) {
                return Err(TenantPolicyError::new(
                    format!("plans[{index}].name"),
                    "duplicate plan",
                ));
            }
            if plan.pricing.currency != self.free.pricing.currency {
                return Err(TenantPolicyError::new(
                    format!("plans[{index}].pricing.currency"),
                    "every plan uses one currency",
                ));
            }
        }
        Ok(())
    }

    /// The plan called `name`, the free one included.
    #[must_use]
    pub fn plan(&self, name: &str) -> Option<&SubscriptionPlan> {
        std::iter::once(&self.free)
            .chain(&self.plans)
            .find(|plan| plan.name == name)
    }
}

/// Move a workspace to another plan.
///
/// A dearer plan is paid for now and applies once payment is confirmed. A
/// cheaper one, or the free one, is scheduled for the end of the cycle and
/// charges nothing now. Every value but `request_id` and the acknowledgment is
/// what the administrator was quoted; the change is refused when any of them
/// no longer holds. Sending the same request again continues the same change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ChangeSubscriptionRequest {
    /// Client-minted identity of this request.
    pub request_id: Uuid,
    /// Name of the chosen plan.
    pub plan: String,
    /// Catalog revision the plan was read at.
    pub catalog_revision: String,
    /// Policy revision the quote was read at.
    pub expected_revision: TenantPolicyRevisionId,
    /// [`SubscriptionStatus::quoted_at`] of the quote, which fixes how much of
    /// the cycle an upgrade pays for.
    pub quoted_at: DateTime<Utc>,
    /// Whether the administrator accepted that older data may be permanently
    /// removed; required for a change that shortens retention.
    #[serde(default)]
    pub acknowledge_shorter_retention: bool,
}

/// What a plan change needs next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ChangeSubscriptionResponse {
    /// The payment to confirm; absent for a change scheduled for the end of
    /// the cycle, which charges nothing.
    pub checkout: Option<SubscriptionCheckout>,
}

/// One payment to confirm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionCheckout {
    /// The reserved operation.
    pub operation_id: SubscriptionOperationId,
    /// The billing authority's checkout page for it. The link is short-lived;
    /// send the same request again for a new one to the same operation.
    pub url: String,
}

/// The workspace's subscription, from locally confirmed terms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionStatus {
    /// Effective policy revision, which a change request names.
    pub policy_revision: TenantPolicyRevisionId,
    /// Current catalog revision, which a change request names.
    pub catalog_revision: String,
    /// When the offers were priced, by the server's clock; a change request
    /// names it and is refused once the quote is too old.
    pub quoted_at: DateTime<Utc>,
    /// Plans this workspace can move to now; empty while a change is pending
    /// or scheduled.
    pub offers: Vec<SubscriptionOffer>,
    /// The current cycle; absent for a workspace that never had a paid plan.
    pub term: Option<SubscriptionTerm>,
    /// The change waiting for the billing authority.
    pub pending: Option<PendingSubscription>,
    /// The latest invoice: for the previous cycle's excess and this cycle's
    /// price, or a closed subscription's last excess. While an unpaid renewal
    /// holds the workspace back, the oldest one still owed instead. Absent until
    /// one is issued, a day after its cycle ended.
    pub invoice: Option<CycleInvoice>,
    /// Credits and refunds of that invoice.
    pub credits: Vec<CycleCredit>,
    /// The previous cycle's confirmed shortfall, added to the next invoice.
    pub undercharge: Option<CycleUndercharge>,
    /// The failed renewal payment the workspace must resolve, or the latest one
    /// it did; absent without one.
    pub delinquency: Option<SubscriptionDelinquency>,
    /// The limits in force now, with the operator's overrides and the
    /// workspace's own tighter limits.
    pub limits: SubscriptionLimits,
    /// Members with access now; one whose access was revoked holds no seat.
    pub members: u32,
    /// Latest measured standalone storage; absent until measured.
    pub standalone_bytes: Option<u64>,
}

/// What moving to a plan does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionChange {
    /// The first paid cycle: full price and full allowance from payment.
    Start,
    /// A dearer plan for the rest of the cycle, from payment, at the price and
    /// grant its quote locked.
    Upgrade,
    /// A cheaper paid plan from the end of the cycle.
    Downgrade,
    /// The free plan from the end of the cycle.
    Cancel,
}

/// One plan the workspace can move to, at its quoted price.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionOffer {
    /// The plan.
    pub plan: SubscriptionPlan,
    /// What moving to it does.
    pub change: SubscriptionChange,
    /// Charged now, before tax; zero for a change at the end of the cycle.
    pub amount_due: Decimal,
    /// Ingress bytes the cycle gains once the payment is confirmed.
    pub added_bytes: u64,
    /// When the change applies; absent when it applies once paid.
    pub effective_at: Option<DateTime<Utc>>,
    /// Limits then in force, with the operator's overrides and the
    /// workspace's own tighter limits.
    pub limits: SubscriptionLimits,
    /// The plan's retention, when it is shorter than the current plan's: older
    /// data may then be permanently removed, which the request acknowledges.
    pub shorter_retention: Option<ExpirationHorizon>,
}

/// The limits a workspace is held to under one plan; an absent one is
/// unlimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionLimits {
    /// Most members with access before normal writes stop.
    pub member_limit: Option<u32>,
    /// Standalone storage before new objects are refused.
    pub object_storage_bytes: Option<u64>,
}

/// One monthly cycle at the prices and allowances it was sold at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionTerm {
    /// The operation that granted the plan; absent on the free plan.
    pub operation_id: Option<SubscriptionOperationId>,
    /// The pinned terms, whatever the catalog offers now.
    pub plan: SubscriptionPlan,
    /// When the cycle began.
    pub starts_at: DateTime<Utc>,
    /// Exclusive end of the cycle: the subscription's own UTC day and time,
    /// clamped to the last day of a short month.
    pub ends_at: DateTime<Utc>,
    /// Bytes included in this cycle, with every upgrade's addition.
    pub included_bytes: u64,
    /// This cycle's price before tax, with every upgrade's addition, whether or
    /// not it was invoiced or paid yet.
    pub base_amount: Decimal,
    /// The part of `base_amount` whose payment the billing authority confirmed,
    /// before tax.
    pub paid_amount: Decimal,
    /// What this cycle's checkouts were charged; absent without one. A renewal
    /// is charged by an invoice instead.
    pub checkout: Option<CheckoutPayment>,
    /// Use measured so far; absent until measured.
    pub usage: Option<SubscriptionUsage>,
    /// The change that replaces the plan when the cycle ends.
    pub scheduled: Option<ScheduledChange>,
}

/// What the confirmed checkouts of one cycle were charged together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CheckoutPayment {
    /// Amount before tax.
    pub amount: Decimal,
    /// Tax the billing authority calculated; absent while any of it is unknown,
    /// which is never a confirmed zero.
    pub tax: Option<Decimal>,
    /// Total the billing authority charged; absent while any of it is unknown.
    pub total: Option<Decimal>,
}

/// One cycle's measured ingress and what it costs before tax.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionUsage {
    /// Accepted bytes in the cycle.
    pub accepted_bytes: u64,
    /// Included bytes not yet used.
    pub remaining_bytes: u64,
    /// Price of the bytes beyond the allowance, each at the rate in effect
    /// when it was accepted.
    pub excess_amount: Decimal,
    /// `base_amount` and `excess_amount` together.
    pub total_amount: Decimal,
    /// When the bytes were measured.
    pub measured_at: DateTime<Utc>,
}

/// A plan change waiting for the end of the cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ScheduledChange {
    /// This schedule's own identity, minted by the server and never used again;
    /// undoing the change names it.
    pub schedule_id: Uuid,
    /// Request that scheduled it.
    pub request_id: Uuid,
    /// Administrator who scheduled it.
    pub created_by: Uuid,
    /// The terms the next cycle starts with.
    pub plan: SubscriptionPlan,
    /// When it was scheduled.
    pub created_at: DateTime<Utc>,
}

/// Terms in effect from one instant of a cycle until the next segment.
///
/// A cycle starts with one; every confirmed upgrade adds another. Included
/// bytes left unused carry into the next segment, and bytes beyond them are
/// priced at the rate of the segment they were accepted in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CycleSegment {
    /// The operation that granted the plan; absent on the free plan.
    pub operation_id: Option<SubscriptionOperationId>,
    /// When the terms took effect.
    pub effective_at: DateTime<Utc>,
    /// The terms.
    pub plan: SubscriptionPlan,
    /// Price this segment added to the cycle, before tax.
    pub base_amount: Decimal,
    /// Bytes this segment added to the cycle's allowance.
    pub added_bytes: u64,
    /// The billing authority's confirmation of the checkout that paid for the
    /// segment; absent on a renewal, which the previous cycle's invoice charges.
    pub receipt: Option<BillingReceipt>,
}

/// Accepted ingress measured over one cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CycleUsage {
    /// Accepted bytes in each segment, in order.
    pub accepted_bytes: Vec<u64>,
    /// Whether everything accepted in the measured range is included.
    pub complete: bool,
    /// When they were measured.
    pub measured_at: DateTime<Utc>,
}

/// What one invoice line charges for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum InvoiceLineKind {
    /// The new cycle's monthly price.
    Renewal,
    /// The closed cycle's ingress beyond its allowance, at one rate.
    Excess,
    /// A shortfall noticed after the previous invoice was issued.
    PriorPeriod,
}

/// One invoice line, rounded to the currency's smallest unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct InvoiceLine {
    /// What it charges for.
    pub kind: InvoiceLineKind,
    /// Start of the period it charges for.
    pub from: DateTime<Utc>,
    /// Exclusive end of that period.
    pub to: DateTime<Utc>,
    /// Names of the plans it charges for, in the order they applied: several on
    /// an excess line when they share its rate, and none on a prior-period line,
    /// which is a difference in the whole period's total.
    pub plans: Vec<String>,
    /// Excess bytes charged, of all its plans together; absent on other lines.
    pub bytes: Option<u64>,
    /// Amount before tax.
    pub amount: Decimal,
}

/// One issued invoice. Its lines never change; later corrections are
/// credits or the next invoice's prior-period line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CycleInvoice {
    /// Identity shared with the billing authority.
    pub invoice_id: Uuid,
    /// When it was issued.
    pub issued_at: DateTime<Utc>,
    /// Currency of every amount.
    pub currency: CurrencyCode,
    /// What it charges for.
    pub lines: Vec<InvoiceLine>,
    /// Sum of the lines, before tax.
    pub subtotal: Decimal,
    /// Whether the closed cycle's excess was left out because its usage could
    /// not be verified in time.
    pub excess_withheld: bool,
    /// The billing authority's receipt; absent until it accepted the invoice.
    pub receipt: Option<BillingReceipt>,
}

/// One reduction of an issued invoice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CycleCredit {
    /// Identity shared with the billing authority.
    pub credit_id: Uuid,
    /// When the overcharge was found.
    pub created_at: DateTime<Utc>,
    /// Whether it returns the invoice's prior-period line, not what the invoice
    /// charged for the cycle it closed.
    pub prior_period: bool,
    /// Amount returned, before tax.
    pub amount: Decimal,
    /// The billing authority's receipt; absent until it accepted the credit.
    pub receipt: Option<BillingReceipt>,
}

/// A shortfall found after an invoice was issued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CycleUndercharge {
    /// Amount the next invoice adds, before tax.
    pub amount: Decimal,
    /// When administrators could first see it: always before the running cycle
    /// ends, so at least a day before the invoice that adds it.
    pub noticed_at: DateTime<Utc>,
}

/// An invoice as its cycle stores it; [`Self::view`] is what administrators see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuedInvoice {
    /// [`CycleInvoice::invoice_id`].
    pub invoice_id: Uuid,
    /// [`CycleInvoice::issued_at`].
    pub issued_at: DateTime<Utc>,
    /// [`CycleInvoice::currency`].
    pub currency: CurrencyCode,
    /// [`CycleInvoice::lines`].
    pub lines: Vec<IssuedLine>,
    /// [`CycleInvoice::subtotal`].
    pub subtotal: Decimal,
    /// [`CycleInvoice::excess_withheld`].
    pub excess_withheld: bool,
    /// [`CycleInvoice::receipt`].
    pub receipt: Option<BillingReceipt>,
}

impl IssuedInvoice {
    /// The invoice as administrators see it.
    #[must_use]
    pub fn view(&self) -> CycleInvoice {
        CycleInvoice {
            invoice_id: self.invoice_id,
            issued_at: self.issued_at,
            currency: self.currency.clone(),
            lines: self.lines.iter().map(IssuedLine::view).collect(),
            subtotal: self.subtotal.clone(),
            excess_withheld: self.excess_withheld,
            receipt: self.receipt.clone(),
        }
    }
}

/// What identifies one charge, however often it is measured again and whatever
/// plans are called or cost later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssuedCharge {
    /// The new cycle's monthly price.
    Renewal,
    /// The closed cycle's excess at this rate.
    Excess(ByteRate),
    /// A shortfall of the invoice before.
    PriorPeriod,
}

impl IssuedCharge {
    /// The kind administrators see.
    #[must_use]
    pub const fn kind(&self) -> InvoiceLineKind {
        match self {
            Self::Renewal => InvoiceLineKind::Renewal,
            Self::Excess(_) => InvoiceLineKind::Excess,
            Self::PriorPeriod => InvoiceLineKind::PriorPeriod,
        }
    }
}

/// One invoice line as its cycle stores it; [`Self::view`] is what
/// administrators see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuedLine {
    /// What it charges for, from which [`InvoiceLine::kind`] follows.
    pub charge: IssuedCharge,
    /// [`InvoiceLine::from`].
    pub from: DateTime<Utc>,
    /// [`InvoiceLine::to`].
    pub to: DateTime<Utc>,
    /// [`InvoiceLine::plans`].
    pub plans: Vec<String>,
    /// [`InvoiceLine::bytes`].
    pub bytes: Option<u64>,
    /// [`InvoiceLine::amount`].
    pub amount: Decimal,
}

impl IssuedLine {
    /// The line as administrators see it.
    #[must_use]
    pub fn view(&self) -> InvoiceLine {
        InvoiceLine {
            kind: self.charge.kind(),
            from: self.from,
            to: self.to,
            plans: self.plans.clone(),
            bytes: self.bytes,
            amount: self.amount.clone(),
        }
    }
}

/// A credit as its cycle stores it: with the one invoice line it reduces, so
/// that no later credit returns the same charge again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CycleCorrection {
    /// Position of that line in the cycle's invoice, whose lines never change.
    pub line: usize,
    /// The credit as administrators see it.
    pub credit: CycleCredit,
}

/// A shortfall as its cycle stores it: each undercharged charge on its own, so
/// that an overcharge of another one never hides or replaces it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CycleShortfall {
    /// When administrators could first see it.
    pub noticed_at: DateTime<Utc>,
    /// What the invoice left out, never empty.
    pub charges: Vec<ShortCharge>,
}

/// One charge an invoice left out, in whole or in part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShortCharge {
    /// What it is for.
    pub charge: IssuedCharge,
    /// Amount left out, before tax.
    pub amount: Decimal,
}

/// How far an unpaid renewal has gone.
///
/// Stages only advance, and each starts at a deadline counted from
/// [`CycleDelinquency::due_at`], never from a retry or a later event. None of
/// them removes data.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum DelinquencyStage {
    /// The first 14 days: normal service and metered charges continue.
    Grace,
    /// From day 14: renewals stop, and new ingest, uploads, executions and
    /// Gateway calls are refused.
    Restricted,
    /// From day 30: the subscription is closed, and only administrators can
    /// use the workspace, to export, clean up, pay or subscribe again.
    Closed,
    /// From day 90: self-service recovery ended and an operator reviews the
    /// workspace.
    Review,
}

impl DelinquencyStage {
    /// Every stage, in order.
    pub const ALL: [Self; 4] = [Self::Grace, Self::Restricted, Self::Closed, Self::Review];

    /// How long after the original due time the stage starts.
    #[must_use]
    pub const fn after(self) -> TimeDelta {
        TimeDelta::days(match self {
            Self::Grace => 0,
            Self::Restricted => 14,
            Self::Closed => 30,
            Self::Review => 90,
        })
    }
}

/// One dated message to the workspace's administrators about an unpaid renewal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelinquencyNotice {
    /// The payment failed; sent as soon as the authority confirms it.
    Failed,
    /// Day 7 reminder.
    Week,
    /// Day 13: one day of normal service is left.
    LastDay,
    /// Day 14: the workspace is restricted.
    Restricted,
    /// Day 30: the subscription is closed.
    Closed,
    /// Day 83: administrator access ends in seven days.
    LastWeek,
}

impl DelinquencyNotice {
    /// Every notice, in order.
    pub const ALL: [Self; 6] = [
        Self::Failed,
        Self::Week,
        Self::LastDay,
        Self::Restricted,
        Self::Closed,
        Self::LastWeek,
    ];

    /// How long after the original due time the notice is due.
    #[must_use]
    pub const fn after(self) -> TimeDelta {
        TimeDelta::days(match self {
            Self::Failed => 0,
            Self::Week => 7,
            Self::LastDay => 13,
            Self::Restricted => 14,
            Self::Closed => 30,
            Self::LastWeek => 83,
        })
    }

    /// The stage the notice speaks of, which must have begun.
    #[must_use]
    pub const fn stage(self) -> DelinquencyStage {
        match self {
            Self::Failed | Self::Week | Self::LastDay => DelinquencyStage::Grace,
            Self::Restricted => DelinquencyStage::Restricted,
            Self::Closed | Self::LastWeek => DelinquencyStage::Closed,
        }
    }
}

/// One notice's delivery, kept so that retries and other replicas never repeat
/// it to an administrator the mail relay already accepted it for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoticeDelivery {
    /// Which notice.
    pub notice: DelinquencyNotice,
    /// When a pass last took it to send; another may take it over once that
    /// pass can no longer be running.
    pub claimed_at: DateTime<Utc>,
    /// Administrators whose message the relay accepted.
    pub accepted_by: Vec<Uuid>,
    /// When every administrator with a verified address had it.
    pub sent_at: Option<DateTime<Utc>>,
}

/// Why and when an unpaid renewal stopped holding the workspace back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum DelinquencyEnd {
    /// The invoice was paid before the subscription closed.
    Settled {
        /// When Wyrd learned of it.
        at: DateTime<Utc>,
    },
    /// A new subscription was paid for after it closed.
    Resubscribed {
        /// When Wyrd learned of it.
        at: DateTime<Utc>,
    },
}

/// The stored state of one cycle's failed renewal payment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CycleDelinquency {
    /// When the renewal was originally due; every deadline counts from it.
    pub due_at: DateTime<Utc>,
    /// How far it has gone.
    pub stage: DelinquencyStage,
    /// Notices taken to send.
    pub notices: Vec<NoticeDelivery>,
    /// How it ended; it holds the workspace back until then.
    pub ended: Option<DelinquencyEnd>,
}

impl CycleDelinquency {
    /// When `stage` starts.
    #[must_use]
    pub fn starts(&self, stage: DelinquencyStage) -> DateTime<Utc> {
        self.due_at + stage.after()
    }

    /// What administrators and operators are shown.
    #[must_use]
    pub fn view(&self) -> SubscriptionDelinquency {
        SubscriptionDelinquency {
            stage: self.stage,
            due_at: self.due_at,
            restricts_at: self.starts(DelinquencyStage::Restricted),
            closes_at: self.starts(DelinquencyStage::Closed),
            review_at: self.starts(DelinquencyStage::Review),
            settled_at: match self.ended {
                Some(DelinquencyEnd::Settled { at }) => Some(at),
                _ => None,
            },
        }
    }
}

/// A failed renewal payment and what happens while it stays unpaid.
///
/// Every date counts from the original due time; a payment retry, a repeated
/// event or a provider outage never moves one. Nothing here erases data, and
/// the workspace's ordinary retention continues unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionDelinquency {
    /// How far it has gone, or had when it was paid.
    pub stage: DelinquencyStage,
    /// When the renewal was originally due.
    pub due_at: DateTime<Utc>,
    /// End of normal service: new ingest, uploads, executions and Gateway calls
    /// stop, and so do renewals.
    pub restricts_at: DateTime<Utc>,
    /// When the subscription closes and access narrows to administrators.
    pub closes_at: DateTime<Utc>,
    /// When self-service recovery ends and an operator reviews the workspace.
    pub review_at: DateTime<Utc>,
    /// When the payment was confirmed, which restored normal access; absent
    /// while the workspace must still act.
    pub settled_at: Option<DateTime<Utc>>,
}

/// The billing authority's record of a checkout, an invoice or a credit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct BillingReceipt {
    /// The authority's own name for the document.
    pub provider_reference: String,
    /// Tax the authority calculated; absent while it is unknown, which is
    /// never a confirmed zero.
    pub tax: Option<Decimal>,
    /// Total the authority charges or returns with tax; absent while it is
    /// unknown.
    pub total: Option<Decimal>,
    /// When the authority confirmed that the money moved: the checkout or the
    /// invoice was paid, or the credit was refunded. Absent while an invoice is
    /// unpaid, and on a credit that reduced an unpaid invoice.
    pub paid_at: Option<DateTime<Utc>>,
    /// When the authority confirmed that collecting an invoice failed; absent
    /// while it only waits. The authority may still collect it later.
    #[serde(default)]
    pub failed_at: Option<DateTime<Utc>>,
}

/// What a pending change was quoted, pinned when it was reserved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionQuote {
    /// What the change does.
    pub change: SubscriptionChange,
    /// When it was priced.
    pub quoted_at: DateTime<Utc>,
    /// Charged once, before tax.
    pub amount_due: Decimal,
    /// Ingress bytes the cycle gains.
    pub added_bytes: u64,
    /// When the quote can no longer be paid, which ends a checkout nobody
    /// finished; absent only on a first plan reserved before those expired too.
    pub expires_at: Option<DateTime<Utc>>,
}

/// One subscription change reserved but not yet confirmed.
///
/// Only the administrator who started it continues it, by sending these values
/// back as a [`ChangeSubscriptionRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PendingSubscription {
    /// The reserved operation.
    pub operation_id: SubscriptionOperationId,
    /// Request that reserved it.
    pub request_id: Uuid,
    /// The pinned terms.
    pub plan: SubscriptionPlan,
    /// Catalog revision they were quoted at.
    pub catalog_revision: String,
    /// Policy revision they were quoted at.
    pub expected_revision: TenantPolicyRevisionId,
    /// The pinned price and grant.
    pub quote: SubscriptionQuote,
    /// When the operation was reserved.
    pub created_at: DateTime<Utc>,
    /// Whether the caller started it and so can continue to its payment.
    pub can_continue: bool,
}

/// What Wyrd asks the billing authority to charge for.
///
/// Sent as `PUT /v1/subscription-operations/{operation_id}`; the authority
/// keeps the first terms it receives for an operation, so a repeat never
/// charges again. While the operation is pending a repeat opens a new checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityRequest {
    /// Workspace to bill.
    pub tenant_id: DataTenantId,
    /// Catalog revision of `plan`.
    pub catalog_revision: String,
    /// The pinned terms.
    pub plan: SubscriptionPlan,
    /// What to charge once, before tax.
    pub amount_due: Decimal,
    /// When the authority must stop accepting payment and answer
    /// [`AuthorityOutcome::Declined`], also for terms it first receives later.
    pub expires_at: Option<DateTime<Utc>>,
    /// Where the checkout page sends the browser afterwards.
    pub return_url: String,
}

/// The billing authority's canonical record of one operation, returned by the
/// `PUT` above and by `GET /v1/subscription-operations/{operation_id}`, which
/// answers `404` for an operation the authority never received. Wyrd then sends
/// the reserved terms.
///
/// Unknown fields are ignored, so an authority can add its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityOperation {
    /// The operation.
    pub operation_id: SubscriptionOperationId,
    /// Workspace it bills.
    pub tenant_id: DataTenantId,
    /// Catalog revision of `plan`.
    pub catalog_revision: String,
    /// The terms it charges for.
    pub plan: SubscriptionPlan,
    /// What it charges, before tax.
    pub amount_due: Decimal,
    /// Tax it calculated on `amount_due`; absent while it is unknown.
    #[serde(default)]
    pub tax: Option<Decimal>,
    /// Total it charges with tax; absent while it is unknown.
    #[serde(default)]
    pub total: Option<Decimal>,
    /// The authority's own name for it.
    pub provider_reference: String,
    /// The authority's latest checkout page, which soon expires.
    pub checkout_url: String,
    /// Increases with every change of `outcome`.
    pub version: u32,
    /// What came of it.
    pub outcome: AuthorityOutcome,
}

/// Outcome of one operation at the billing authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AuthorityOutcome {
    /// Not paid yet.
    Pending,
    /// Paid; the change starts at `confirmed_at`, which for an upgrade must be
    /// before its `expires_at`.
    Confirmed {
        /// When payment succeeded.
        confirmed_at: DateTime<Utc>,
    },
    /// Refused, canceled or expired; it can no longer be paid.
    Declined,
}

/// One issued invoice for the billing authority to collect.
///
/// Sent as `PUT /v1/invoices/{invoice_id}` and answered with an
/// [`AuthorityReceipt`]. The authority keeps the first document it receives
/// under an identity, so a repeat never charges again; it answers with the
/// current receipt, which is how Wyrd learns that the invoice was paid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityInvoice {
    /// Workspace to bill.
    pub tenant_id: DataTenantId,
    /// Currency of every amount.
    pub currency: CurrencyCode,
    /// What it charges for.
    pub lines: Vec<InvoiceLine>,
    /// Sum of the lines, before tax.
    pub subtotal: Decimal,
}

/// One credit for the billing authority to apply: against the invoice while it
/// is unpaid, and refunded once it is paid.
///
/// Sent as `PUT /v1/credits/{credit_id}` and answered with an
/// [`AuthorityReceipt`]; a repeat never credits again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityCredit {
    /// Workspace to credit.
    pub tenant_id: DataTenantId,
    /// The invoice it reduces.
    pub invoice_id: Uuid,
    /// Currency of `amount`.
    pub currency: CurrencyCode,
    /// Amount returned, before tax.
    pub amount: Decimal,
}

/// The billing authority's canonical record of one invoice or credit.
///
/// Unknown fields are ignored, so an authority can add its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityReceipt {
    /// Identity of the invoice or credit.
    pub document_id: Uuid,
    /// Workspace it bills.
    pub tenant_id: DataTenantId,
    /// Amount before tax.
    pub amount: Decimal,
    /// The authority's own name for it.
    pub provider_reference: String,
    /// Tax it calculated; absent while it is unknown.
    #[serde(default)]
    pub tax: Option<Decimal>,
    /// Total with tax; absent while it is unknown.
    #[serde(default)]
    pub total: Option<Decimal>,
    /// When the invoice was paid or the credit refunded; absent while the
    /// invoice is unpaid, and on a credit that reduced an unpaid one.
    #[serde(default)]
    pub paid_at: Option<DateTime<Utc>>,
    /// When collecting the invoice failed, while it is still unpaid. Only this
    /// makes a renewal delinquent: an unpaid invoice without it is waiting.
    #[serde(default)]
    pub failed_at: Option<DateTime<Utc>>,
}

/// What Wyrd asks the billing authority to open its customer portal for.
///
/// Sent as `PUT /v1/portal-sessions/{session_id}` with a fresh id and answered
/// with an [`AuthorityPortal`]. The portal takes payment of outstanding
/// invoices and keeps payment methods, billing details and receipts; it offers
/// no plan change or cancellation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityPortalRequest {
    /// Workspace whose billing it opens.
    pub tenant_id: DataTenantId,
    /// Where the portal sends the browser afterwards.
    pub return_url: String,
}

/// The billing authority's customer portal for one workspace.
///
/// Unknown fields are ignored, so an authority can add its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityPortal {
    /// Workspace whose billing it opens.
    pub tenant_id: DataTenantId,
    /// The short-lived page.
    pub url: String,
}

/// The billing authority's customer portal, opened for one administrator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct BillingPortalResponse {
    /// The page to pay an outstanding invoice on and manage payment methods.
    /// The link is short-lived; ask again for a new one.
    pub url: String,
}

/// The authority's signed notice that an operation or an invoice changed.
///
/// It carries no outcome: Wyrd reads the canonical [`AuthorityOperation`] or
/// [`AuthorityReceipt`] back, so repeated, late and reordered notices all
/// settle the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum SubscriptionNotice {
    /// A plan change was paid or refused.
    Operation(OperationNotice),
    /// Collecting an invoice succeeded or failed.
    Invoice(InvoiceNotice),
}

/// A notice about one subscription operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct OperationNotice {
    /// Workspace the operation bills.
    pub tenant_id: DataTenantId,
    /// The operation that changed.
    pub operation_id: SubscriptionOperationId,
}

/// A notice about one invoice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct InvoiceNotice {
    /// Workspace the invoice bills.
    pub tenant_id: DataTenantId,
    /// The invoice that changed.
    pub invoice_id: Uuid,
}

/// Header carrying the lowercase hex HMAC-SHA256 of a notice's raw body under
/// the deployment's shared notice secret.
pub const NOTICE_SIGNATURE_HEADER: &str = "x-wyrd-billing-signature";

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// One edit of a catalog's JSON.
    type Change = fn(&mut serde_json::Value);

    /// A catalog of one paid plan with `change` applied to its JSON.
    fn catalog(change: impl FnOnce(&mut serde_json::Value)) -> SubscriptionCatalog {
        let mut value = json!({
            "revision": "2026-12",
            "free": {
                "name": "free",
                "label": "Free",
                "pricing": {
                    "currency": "USD",
                    "base_fee": "0",
                    "bifrost_ingress": {
                        "included_bytes": 5_368_709_120_u64,
                        "overage": { "amount": "0", "per_bytes": 1_073_741_824_u64 }
                    }
                },
                "resources": { "member_limit": 1 }
            },
            "plans": [{
                "name": "individual",
                "label": "Individual",
                "pricing": {
                    "currency": "USD",
                    "base_fee": "15",
                    "bifrost_ingress": {
                        "included_bytes": 26_843_545_600_u64,
                        "overage": { "amount": "1", "per_bytes": 1_073_741_824_u64 }
                    }
                },
                "resources": { "member_limit": 1 }
            }]
        });
        change(&mut value);
        serde_json::from_value(value).expect("catalog decodes")
    }

    /// A deployment cannot start selling a plan it could not charge for or
    /// apply: each defect is refused by the field the operator must fix.
    ///
    /// # Panics
    /// Panics when a valid catalog is refused or a defect is accepted.
    #[test]
    fn a_catalog_that_could_not_be_sold_is_refused_by_field() {
        catalog(|_| {})
            .validate()
            .expect("the base catalog is valid");
        let defects: [(&str, Change); 12] = [
            ("revision", |c| c["revision"] = json!(" ")),
            ("plans", |c| c["plans"] = json!([])),
            ("plans[0].name", |c| c["plans"][0]["name"] = json!("Team!")),
            ("plans[1].name", |c| {
                let plan = c["plans"][0].clone();
                c["plans"].as_array_mut().expect("plans").push(plan);
            }),
            ("plans[0].pricing.base_fee", |c| {
                c["plans"][0]["pricing"]["base_fee"] = json!("0");
            }),
            ("plans[0].pricing.base_fee", |c| {
                c["plans"][0]["pricing"]["base_fee"] = json!("15.005");
            }),
            ("plans[0].pricing.base_fee", |c| {
                c["free"]["pricing"]["currency"] = json!("JPY");
                c["plans"][0]["pricing"]["currency"] = json!("JPY");
                c["plans"][0]["pricing"]["base_fee"] = json!("1500.5");
            }),
            ("plans[0].pricing.bifrost_ingress", |c| {
                c["plans"][0]["pricing"]["bifrost_ingress"] = json!(null);
            }),
            ("plans[0].resources.retention", |c| {
                c["plans"][0]["resources"]["retention"] =
                    json!([{ "table": "bifrost.datasets.events", "horizon": null }]);
            }),
            ("plans[0].pricing.currency", |c| {
                c["plans"][0]["pricing"]["currency"] = json!("EUR");
            }),
            ("free.pricing.base_fee", |c| {
                c["free"]["pricing"]["base_fee"] = json!("1");
            }),
            ("free.pricing.bifrost_ingress.overage.amount", |c| {
                c["free"]["pricing"]["bifrost_ingress"]["overage"]["amount"] = json!("1");
            }),
        ];
        for (field, change) in defects {
            let error = catalog(change).validate().expect_err(field);
            assert_eq!(error.field, field);
        }
    }
}
