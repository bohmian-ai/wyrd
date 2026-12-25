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

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ids::{DataTenantId, SubscriptionOperationId, TenantPolicyRevisionId};
use crate::tenant_policy::{TenantPolicyError, TenantResourcePolicyV1, UsagePricing};

/// Longest accepted plan name, label or catalog revision, in bytes.
const MAX_NAME_BYTES: usize = 64;

/// One paid plan: what it costs and what it grants.
///
/// `pricing.bifrost_ingress.included_bytes` is the full monthly allowance a
/// first paid term grants.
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
    /// Rejects a plan that could not be sold or applied as written.
    ///
    /// # Errors
    /// Returns [`TenantPolicyError`] naming the first offending field: a name
    /// that is not 1 to 64 lowercase letters, digits and hyphens, an empty or
    /// overlong label, a zero base fee, no included ingress, invalid limits,
    /// or retention, which a plan does not enforce.
    pub fn validate(&self) -> Result<(), TenantPolicyError> {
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
        if self.pricing.base_fee.is_zero() {
            return Err(TenantPolicyError::new(
                "pricing.base_fee",
                "a paid plan has a positive monthly price",
            ));
        }
        if self.pricing.bifrost_ingress.is_none() {
            return Err(TenantPolicyError::new(
                "pricing.bifrost_ingress",
                "a paid plan states its included ingress and excess rate",
            ));
        }
        self.resources.validate()?;
        if self.resources.default_retention.is_some() || !self.resources.retention.is_empty() {
            return Err(TenantPolicyError::new(
                "resources.default_retention",
                "plan retention is not enforced, so a plan cannot promise it",
            ));
        }
        Ok(())
    }
}

/// The paid plans a deployment sells, at one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionCatalog {
    /// Names this exact set of plans and prices; a quote is refused once the
    /// deployment's revision differs from the one it was read at.
    pub revision: String,
    /// The plans, in the order they are offered.
    pub plans: Vec<SubscriptionPlan>,
}

impl SubscriptionCatalog {
    /// Rejects a catalog no quote could be read from.
    ///
    /// # Errors
    /// Returns [`TenantPolicyError`] naming the first offending field: an
    /// empty or overlong revision, no plans, a repeated plan name, or an
    /// invalid plan.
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
        let mut names = HashSet::new();
        for (index, plan) in self.plans.iter().enumerate() {
            plan.validate().map_err(|error| {
                TenantPolicyError::new(format!("plans[{index}].{}", error.field), error.reason)
            })?;
            if !names.insert(plan.name.as_str()) {
                return Err(TenantPolicyError::new(
                    format!("plans[{index}].name"),
                    "duplicate plan",
                ));
            }
        }
        Ok(())
    }

    /// The offered plan called `name`.
    #[must_use]
    pub fn plan(&self, name: &str) -> Option<&SubscriptionPlan> {
        self.plans.iter().find(|plan| plan.name == name)
    }
}

/// Start a workspace's first paid term.
///
/// Every value but `request_id` is what the administrator was quoted; the
/// start is refused when any of them has changed. Sending the same request
/// again continues the same operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct StartSubscriptionRequest {
    /// Client-minted identity of this request.
    pub request_id: Uuid,
    /// Name of the chosen plan.
    pub plan: String,
    /// Catalog revision the plan was read at.
    pub catalog_revision: String,
    /// Policy revision the quote was read at.
    pub expected_revision: TenantPolicyRevisionId,
}

/// Where to confirm a started subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct StartSubscriptionResponse {
    /// The reserved operation.
    pub operation_id: SubscriptionOperationId,
    /// The billing authority's checkout page for it. The link is short-lived;
    /// send the same request again for a new one to the same operation.
    pub checkout_url: String,
}

/// The workspace's subscription, from locally confirmed terms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionStatus {
    /// Effective policy revision, which a start request names.
    pub policy_revision: TenantPolicyRevisionId,
    /// Current catalog revision, which a start request names.
    pub catalog_revision: String,
    /// Plans this workspace can start now; empty while a change is pending
    /// or a paid term exists.
    pub plans: Vec<SubscriptionPlan>,
    /// The latest confirmed paid term; absent on the free plan.
    pub term: Option<SubscriptionTerm>,
    /// The change waiting for the billing authority.
    pub pending: Option<PendingSubscription>,
}

/// One confirmed paid term at the price and allowance it was sold at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionTerm {
    /// The operation that granted it.
    pub operation_id: SubscriptionOperationId,
    /// The pinned terms, whatever the catalog offers now.
    pub plan: SubscriptionPlan,
    /// When the term began; monthly renewals keep this UTC day and time.
    pub starts_at: DateTime<Utc>,
    /// Exclusive end of the term, clamped to the last day of a short month.
    pub ends_at: DateTime<Utc>,
}

/// One subscription change reserved but not yet confirmed.
///
/// Any workspace administrator continues it by sending these values back as a
/// [`StartSubscriptionRequest`].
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
    /// When the operation was reserved.
    pub created_at: DateTime<Utc>,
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
    /// The pinned terms to charge.
    pub plan: SubscriptionPlan,
    /// Where the checkout page sends the browser afterwards.
    pub return_url: String,
}

/// The billing authority's canonical record of one operation, returned by the
/// `PUT` above and by `GET /v1/subscription-operations/{operation_id}`.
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
    /// The terms it charges.
    pub plan: SubscriptionPlan,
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
    /// Paid; the term starts at `confirmed_at`.
    Confirmed {
        /// When payment succeeded.
        confirmed_at: DateTime<Utc>,
    },
    /// Refused, canceled or expired; it can no longer be paid.
    Declined,
}

/// The authority's signed notice that an operation changed.
///
/// It carries no outcome: Wyrd reads the canonical [`AuthorityOperation`]
/// back, so repeated, late and reordered notices all settle the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionNotice {
    /// Workspace the operation bills.
    pub tenant_id: DataTenantId,
    /// The operation that changed.
    pub operation_id: SubscriptionOperationId,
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

    /// A one-plan catalog with `change` applied to its JSON.
    fn catalog(change: impl FnOnce(&mut serde_json::Value)) -> SubscriptionCatalog {
        let mut value = json!({
            "revision": "2026-12",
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
        let defects: [(&str, Change); 7] = [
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
            ("plans[0].pricing.bifrost_ingress", |c| {
                c["plans"][0]["pricing"]["bifrost_ingress"] = json!(null);
            }),
            ("plans[0].resources.default_retention", |c| {
                c["plans"][0]["resources"]["default_retention"] =
                    json!({ "amount": 30, "unit": "days" });
            }),
        ];
        for (field, change) in defects {
            let error = catalog(change).validate().expect_err(field);
            assert_eq!(error.field, field);
        }
    }
}
