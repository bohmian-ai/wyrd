//! Gateway admission and accounting ledger.
//!
//! [`GatewayLedger::admit`] decides a call's limits and budgets from the
//! cached tenant snapshot and charges a covered call against this process's
//! [`GatewayUsage`], in memory: concurrent admissions on one server never
//! spend the same headroom, and servers see each other's usage once it has
//! been persisted and refreshed in the background, so quotas are approximate
//! across servers. No admission or settlement waits for Postgres.
//!
//! Limits use fixed one-minute request and token windows plus concurrency
//! leases. Admission charges one request and holds the call's bounded token
//! exposure in its admission window; settlement replaces each hold by the
//! actual tokens of the attempts its limit target covers, and an abandoned
//! hold lapses with the window. Each budget its target covers a candidate of
//! reserves the bounded cost of every covered attempt the call may bill and
//! is settled with the actual cost of the attempts its target covers, each
//! charged to the model and deployment it actually ran on: zero when none
//! was billed. A rejecting budget is charged the whole reservation when a
//! covered billed cost is unknown; a report-only budget is charged only the
//! known cost of its covered attempts, so an unpriced attempt's cost stays
//! unknown rather than spent as zero or as another candidate's bound. An
//! unsettled reservation counts against its budget at its
//! reserved cost, so a call that never settles is charged in full. An
//! exhausted budget refuses only when it is configured to reject; otherwise
//! it reports spend past its amount and admits.
//!
//! [`Accounted::new`] prices the call's attempts in memory; its attempt and
//! call entries travel only with the call's capture.
//! [`GatewayLedger::settle`] applies what admission charged to local usage
//! once execution ends: before a buffered answer is sent, so the caller's
//! next call on this server never meets this call's concurrency, and once a
//! stream ends. Dropping an unsettled [`Admission`] ends its concurrency and
//! leaves its holds and reservations charged in full.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;
use wyrd_gateway::{
    AttemptRecord, CallExecution, CallPlan, GatewayCost, GatewayTenantSnapshot, PriceBook,
    PriceCatalog, PricingContext,
};
use wyrd_runtime::Principal;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::{BudgetExhaustionAction, Decimal};
use wyrd_spec::auth::Attribution;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{
    CurrencyCode, GATEWAY_USAGE_SUBSETS, GatewayAccountingEntryId, GatewayAccountingEntryV1,
    GatewayBudget, GatewayBudgetReservationId, GatewayCallId, GatewayGovernancePolicy,
    GatewayLimit, GatewayLimitSubject, GatewayPolicySubject, GatewayPolicyTarget,
    GatewayQuotaMeasure, GatewayQuotaScope, GatewayQuotaView, GatewayUsageAmount, ModelRef,
    UnknownCostPolicy,
};

use super::service::{encode, internal};
use super::usage::{
    BudgetCharge, BudgetPeriod, GatewayUsage, LimitCharge, Outcome, Settled, budget_key,
};

/// Identity, policy, and bounds of one call as the ledger sees it.
#[derive(Debug, Clone, Copy)]
pub struct LedgerCall<'s> {
    /// Logical call.
    pub call_id: GatewayCallId,
    /// Verified tenant.
    pub tenant: DataTenantId,
    /// Verified subject, whose limits and budgets the call is charged to.
    pub principal: &'s Principal,
    /// Subject and actor pair the accounting entry records.
    pub attribution: Attribution,
    /// The admitted snapshot: governance, deployments, and the price
    /// revision its monetary policy pinned for enforcement.
    pub snapshot: &'s GatewayTenantSnapshot,
    /// Catalog revision active for analytics when the call was admitted.
    pub catalog: Option<&'s PriceCatalog>,
    /// Largest usage the call can incur, or `None` when it is unbounded.
    pub usage_bound: Option<&'s [GatewayUsageAmount]>,
    /// Billing-relevant request properties (hosted search tools, service tier)
    /// gating catalog entries with optional surcharges or price variants.
    pub pricing_context: PricingContext,
    /// Admission time fixing pricing, limit windows, and budget periods.
    pub admitted_at: DateTime<Utc>,
}

impl<'s> LedgerCall<'s> {
    /// Prices analytics records the call at: the tenant's versions, then the
    /// catalog revision active at admission.
    fn analytics(&self) -> PriceBook<'s> {
        PriceBook::new(
            &self.snapshot.governance,
            &self.snapshot.deployments,
            self.catalog,
        )
    }

    /// Prices budgets and unknown-cost refusal value the call at: the
    /// tenant's versions, then the catalog revision the policy pinned, so a
    /// catalog refresh never changes enforcement until the policy changes.
    fn enforcement(&self) -> PriceBook<'s> {
        PriceBook::new(
            &self.snapshot.governance,
            &self.snapshot.deployments,
            self.snapshot.enforcement_prices.as_deref(),
        )
    }

    /// Currency every budget of the policy is kept in, if it has a budget.
    fn budget_currency(&self) -> Option<&'s CurrencyCode> {
        self.snapshot
            .governance
            .budgets
            .first()
            .map(|budget| &budget.currency)
    }
}

/// Charges admission made for one call, settled when it is accounted.
#[derive(Default)]
pub struct Admission {
    /// Token holds charged to limit admission windows.
    holds: Vec<Hold>,
    /// Budget reservations created.
    reservations: Vec<Reservation>,
    /// Keys of the concurrency limits the call counts against.
    leases: Vec<String>,
    /// The usage that was charged, its tenant, and the admission window,
    /// until settlement or drop ends the charge's ownership.
    charged: Option<(Arc<GatewayUsage>, DataTenantId, DateTime<Utc>)>,
}

impl Drop for Admission {
    /// Ends the concurrency of a call that was never settled; its holds and
    /// reservations keep counting at their admitted amounts.
    fn drop(&mut self) {
        if let Some((usage, tenant, window)) = self.charged.take() {
            usage.settle(tenant, window, &[], &self.leases, Vec::new());
        }
    }
}

/// The most one call can use and cost, as admission checks it.
struct Bounds<'s> {
    /// The call being admitted.
    call: LedgerCall<'s>,
    /// Prices its budgets are enforced at.
    enforcement: PriceBook<'s>,
    /// Most tokens one attempt can use, or `None` when unbounded.
    attempt_tokens: Option<i64>,
}

impl<'s> Bounds<'s> {
    /// The bounds of `call`.
    fn new(call: &LedgerCall<'s>) -> Self {
        let attempt_tokens = call.usage_bound.map(|bound| {
            whole_units(
                &bound
                    .iter()
                    .filter(|amount| amount.unit == "tokens")
                    .map(|amount| GatewayCost::from_decimal(&amount.quantity))
                    .sum(),
            )
        });
        Self {
            call: *call,
            enforcement: call.enforcement(),
            attempt_tokens,
        }
    }

    /// Most tokens the attempts of `plan` that `target` covers can use, or
    /// `None` when unbounded.
    fn tokens(&self, plan: &CallPlan, target: &GatewayPolicyTarget) -> Option<i64> {
        self.attempt_tokens
            .map(|tokens| tokens.saturating_mul(covered_attempts(plan, target)))
    }

    /// Most one attempt on `model` can cost, or `None` when its usage or its
    /// price in the budget currency is unknown.
    fn cost(&self, model: &ModelRef) -> Option<GatewayCost> {
        let call = &self.call;
        let priced = self
            .enforcement
            .select_for(model, call.admitted_at, call.pricing_context)?;
        if call
            .budget_currency()
            .is_some_and(|currency| currency != priced.currency())
        {
            return None;
        }
        priced.cost(call.usage_bound?)
    }

    /// What each of the `covering` limits is charged for the attempts of `plan`
    /// it covers.
    fn charges(&self, plan: &CallPlan, covering: &[&(&GatewayLimit, String)]) -> Vec<LimitCharge> {
        covering
            .iter()
            .map(|(limit, key)| LimitCharge {
                key: key.clone(),
                requests: limit.requests_per_minute.map(NonZeroU64::get),
                tokens: limit.tokens_per_minute.map(NonZeroU64::get),
                concurrent: limit.concurrent_calls.map(NonZeroU64::get),
                hold: self.tokens(plan, &limit.target).unwrap_or(0),
                lease: limit.concurrent_calls.is_some(),
            })
            .collect()
    }

    /// Sum of the bounded costs of the candidates of `plan` that `target`
    /// covers, or `None` when it covers none.
    fn reserve(&self, plan: &CallPlan, target: &GatewayPolicyTarget) -> Option<GatewayCost> {
        let mut covered = plan
            .candidates
            .iter()
            .map(|candidate| &candidate.model)
            .filter(|model| covers(target, model))
            .peekable();
        covered.peek()?;
        Some(covered.filter_map(|model| self.cost(model)).sum())
    }

    /// Drops the candidates of `plan` that a token limit of `limits` covers
    /// while the call's tokens are unbounded, then those whose cost must be
    /// bounded, by policy or a rejecting budget of `budgets`, and is not.
    /// Returns whether unbounded tokens dropped any.
    ///
    /// # Errors
    ///
    /// Returns `GatewayCostUnbounded` when no candidate remains.
    fn narrow(
        &self,
        plan: &mut CallPlan,
        limits: &[(&GatewayLimit, String)],
        budgets: &[&GatewayBudget],
    ) -> Result<bool, WyrdError> {
        let mut unbounded = false;
        let unbounded_targets: Vec<&GatewayPolicyTarget> = limits
            .iter()
            .filter(|(limit, _)| {
                limit.tokens_per_minute.is_some() && self.tokens(plan, &limit.target).is_none()
            })
            .map(|(limit, _)| &limit.target)
            .collect();
        for target in &unbounded_targets {
            unbounded |= covered_attempts(plan, target) > 0;
        }
        plan.retain(|model| !unbounded_targets.iter().any(|target| covers(target, model)));
        if plan.candidates.is_empty() {
            return Err(cost_unbounded());
        }
        let unknown_cost = self.call.snapshot.governance.unknown_cost;
        let bounded_only = |model: &ModelRef| {
            unknown_cost == UnknownCostPolicy::Reject
                || budgets.iter().any(|budget| {
                    budget.on_exhaustion == BudgetExhaustionAction::Reject
                        && covers(&budget.target, model)
                })
        };
        plan.retain(|model| !bounded_only(model) || self.cost(model).is_some());
        if plan.candidates.is_empty() {
            return Err(cost_unbounded());
        }
        Ok(unbounded)
    }
}

/// Tokens one admitted call holds in one limit's admission window.
#[derive(Debug, Clone)]
struct Hold {
    /// Limit window key.
    key: String,
    /// Limit target, so settlement counts only the attempts it covers.
    target: GatewayPolicyTarget,
    /// Tokens held.
    tokens: i64,
}

/// One budget reservation held by an admitted call.
#[derive(Debug, Clone)]
struct Reservation {
    /// Reservation identity.
    id: GatewayBudgetReservationId,
    /// Budget target, so settlement charges only the attempts it covers.
    target: GatewayPolicyTarget,
    /// Reserved cost.
    reserved: GatewayCost,
    /// Whether the budget rejects when exhausted, so an unknown covered
    /// cost settles at the reservation rather than at its known part.
    reject: bool,
}

/// One call's priced accounting, computed in memory from its execution.
#[derive(Debug)]
pub struct Accounted {
    /// Attempt entries then the call entry, which capture projects instead
    /// of pricing the call a second time.
    pub entries: Vec<GatewayAccountingEntryV1>,
    /// The call's budget-enforcement valuation when it differs from the
    /// analytics cost of the call entry.
    pub budget: Option<BudgetValuation>,
    /// The settlement of what admission charged, or `None` when the call
    /// charged no hold or reservation.
    settlement: Option<Settlement>,
}

/// A call's cost under one price book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetValuation {
    /// Exact cost of every billed attempt.
    pub cost: Decimal,
    /// Currency of `cost`.
    pub currency: CurrencyCode,
    /// Pricing versions applied.
    pub versions: BTreeSet<String>,
}

/// The exact total of the billable `attempts` under `book` at `at`, or
/// `None` when any billable attempt's usage or price is unknown, prices
/// mix currencies, or the currency is not `required`. Zero attempts billed
/// totals `None` too: there is nothing to value.
fn valuation<'a>(
    book: &PriceBook<'_>,
    attempts: impl IntoIterator<Item = &'a AttemptRecord>,
    at: DateTime<Utc>,
    required: Option<&CurrencyCode>,
    context: PricingContext,
) -> Option<(GatewayCost, CurrencyCode, BTreeSet<String>)> {
    let mut total: Option<(GatewayCost, CurrencyCode)> = None;
    let mut versions = BTreeSet::new();
    for attempt in attempts.into_iter().filter(|attempt| attempt.billable) {
        let priced = book.select_for(&attempt.model, at, context)?;
        let cost = priced.cost(attempt.usage.normalized.as_ref()?)?;
        if required.is_some_and(|currency| currency != priced.currency())
            || total
                .as_ref()
                .is_some_and(|(_, currency)| currency != priced.currency())
        {
            return None;
        }
        versions.insert(priced.version().to_owned());
        let sum = total.take().map_or_else(GatewayCost::zero, |(sum, _)| sum);
        total = Some((sum + cost, priced.currency().clone()));
    }
    total.map(|(cost, currency)| (cost, currency, versions))
}

impl BudgetValuation {
    /// The `enforcement` valuation of the whole `call`, or `None` when it is
    /// unknown or equals the valuation under `analytics`.
    fn differing(
        call: &LedgerCall<'_>,
        analytics: &PriceBook<'_>,
        enforcement: &PriceBook<'_>,
        execution: &CallExecution,
    ) -> Option<Self> {
        let enforced = valuation(
            enforcement,
            &execution.attempts,
            call.admitted_at,
            call.budget_currency(),
            call.pricing_context,
        );
        enforced
            .as_ref()
            .filter(|enforced| {
                valuation(
                    analytics,
                    &execution.attempts,
                    call.admitted_at,
                    None,
                    call.pricing_context,
                )
                .as_ref()
                    != Some(*enforced)
            })
            .map(|(total, currency, applied)| Self {
                cost: total.to_decimal(),
                currency: currency.clone(),
                versions: applied.clone(),
            })
    }
}

/// What settlement applies to one call's charges.
#[derive(Debug)]
struct Settlement {
    /// Signed token corrections by limit key.
    holds: Vec<(String, i64)>,
    /// Reservation settlements.
    settlements: Vec<Settled>,
}

impl Settlement {
    /// The settlement of what `admission` charged for `call`, by the rules
    /// [`Accounted::new`] states, or `None` when it holds no tokens and
    /// reserves no budget.
    fn of(
        call: &LedgerCall<'_>,
        enforcement: &PriceBook<'_>,
        admission: &Admission,
        execution: &CallExecution,
    ) -> Option<Self> {
        let charged = !admission.holds.is_empty() || !admission.reservations.is_empty();
        charged.then(|| {
            let settlements = admission
                .reservations
                .iter()
                .map(|reservation| {
                    let covered = || {
                        execution
                            .attempts
                            .iter()
                            .filter(|attempt| covers(&reservation.target, &attempt.model))
                    };
                    let valued = valuation(
                        enforcement,
                        covered(),
                        call.admitted_at,
                        call.budget_currency(),
                        call.pricing_context,
                    );
                    Settled {
                        reservation: reservation.id.as_uuid(),
                        actual: match valued {
                            Some((total, ..)) => total,
                            None if reservation.reject
                                && covered().any(|attempt| attempt.billable) =>
                            {
                                reservation.reserved.clone()
                            }
                            None => covered()
                                .filter_map(|attempt| {
                                    valuation(
                                        enforcement,
                                        [attempt],
                                        call.admitted_at,
                                        call.budget_currency(),
                                        call.pricing_context,
                                    )
                                })
                                .map(|(cost, ..)| cost)
                                .sum(),
                        },
                    }
                })
                .collect();
            let holds = admission
                .holds
                .iter()
                .map(|hold| {
                    let delta = covered_tokens(&hold.target, &execution.attempts)
                        .map_or(0, |tokens| tokens - hold.tokens);
                    (hold.key.clone(), delta)
                })
                .collect();
            Self { holds, settlements }
        })
    }
}

impl Accounted {
    /// Prices every attempt and the logical call, and prepares the settlement
    /// of `admission`.
    ///
    /// Billable attempts are priced for analytics with the price in force at
    /// admission, tenant versions before the active catalog; a non-billable
    /// attempt carries unknown usage and cost. The call's usage is the
    /// per-dimension sum and its cost the sum of attempt costs, each known
    /// only when every billable attempt's value is known in one currency.
    ///
    /// Each reservation settles at the enforcement valuation of the attempts
    /// its budget's target covers, priced against the policy's pinned
    /// revision in the budget currency: zero when no covered attempt was
    /// billed. When that valuation is unknown, a rejecting budget's
    /// reservation settles in full, and a report-only budget's settles at the
    /// sum of the covered billed attempts whose cost is known, leaving the
    /// unpriced cost unknown on its attempt records. The call's whole
    /// valuation is kept beside the analytics cost only when they differ.
    /// Each token hold is
    /// replaced by the tokens of the billed attempts its limit target covers,
    /// released when none was billed, and kept when a covered billed
    /// attempt's usage is unknown. Pure: no IO.
    ///
    /// # Errors
    /// Returns `Internal` when an entry violates the ledger contract.
    pub fn new(
        call: &LedgerCall<'_>,
        admission: &Admission,
        execution: &CallExecution,
    ) -> Result<Self, WyrdError> {
        let now = Utc::now();
        let mut entries = Vec::with_capacity(execution.attempts.len() + 1);
        let mut usage: Option<BTreeMap<(String, String), GatewayCost>> = Some(BTreeMap::new());
        let mut cost: Option<(GatewayCost, CurrencyCode)> = None;
        let mut cost_known = true;
        let mut versions = BTreeSet::new();
        let mut billed = false;
        let analytics = call.analytics();
        for attempt in &execution.attempts {
            let priced =
                analytics.select_for(&attempt.model, call.admitted_at, call.pricing_context);
            let normalized = attempt
                .billable
                .then_some(())
                .and(attempt.usage.normalized.as_ref());
            let attempt_cost = priced.and_then(|p| Some((p, p.cost(normalized?)?)));
            if attempt.billable {
                billed = true;
                match (normalized, usage.as_mut()) {
                    (Some(amounts), Some(totals)) => {
                        for amount in amounts {
                            let slot = totals
                                .entry((amount.dimension.clone(), amount.unit.clone()))
                                .or_insert_with(GatewayCost::zero);
                            *slot = slot.clone() + GatewayCost::from_decimal(&amount.quantity);
                        }
                    }
                    _ => usage = None,
                }
                match &attempt_cost {
                    Some((pricing, _))
                        if cost
                            .as_ref()
                            .is_some_and(|(_, currency)| currency != pricing.currency()) =>
                    {
                        cost_known = false;
                    }
                    Some((pricing, value)) => {
                        versions.insert(pricing.version().to_owned());
                        let total = cost
                            .take()
                            .map_or_else(GatewayCost::zero, |(total, _)| total);
                        cost = Some((total + value.clone(), pricing.currency().clone()));
                    }
                    None => cost_known = false,
                }
            }
            let entry = GatewayAccountingEntryV1::AttemptAccounted {
                entry_id: GatewayAccountingEntryId::new_v7(),
                call_id: call.call_id,
                data_tenant_id: call.tenant,
                attempt_ordinal: attempt.ordinal,
                deployment: attempt.deployment.clone(),
                model: attempt.model.clone(),
                outcome: attempt.outcome,
                provider_usage_json: attempt.usage.provider_usage_json.clone(),
                normalized_usage: normalized.cloned(),
                cost: attempt_cost.as_ref().map(|(_, value)| value.to_decimal()),
                currency: attempt_cost.as_ref().map(|(p, _)| p.currency().clone()),
                pricing_version: attempt_cost.as_ref().map(|(p, _)| p.version().to_owned()),
                accounted_at: now,
            };
            entry.validate().map_err(internal)?;
            entries.push(entry);
        }

        let usage = usage.filter(|_| billed);
        let cost = cost.filter(|_| billed && cost_known);
        let entry = GatewayAccountingEntryV1::CallAccounted {
            entry_id: GatewayAccountingEntryId::new_v7(),
            call_id: call.call_id,
            data_tenant_id: call.tenant,
            sub_principal_id: call.attribution.sub_principal_id,
            act_principal_id: call.attribution.act_principal_id,
            outcome: execution.outcome,
            normalized_usage: usage.map(amounts),
            cost: cost.as_ref().map(|(total, _)| total.to_decimal()),
            currency: cost.as_ref().map(|(_, currency)| currency.clone()),
            pricing_versions: if cost.is_some() {
                versions
            } else {
                BTreeSet::new()
            },
            accounted_at: now,
        };
        entry.validate().map_err(internal)?;
        entries.push(entry);

        let enforcement = call.enforcement();
        Ok(Self {
            entries,
            budget: BudgetValuation::differing(call, &analytics, &enforcement, execution),
            settlement: Settlement::of(call, &enforcement, admission, execution),
        })
    }
}

/// Admits and settles gateway calls against this process's usage.
pub struct GatewayLedger<'u> {
    /// The process usage admissions charge.
    usage: &'u Arc<GatewayUsage>,
}

impl<'u> GatewayLedger<'u> {
    /// Borrows the process usage.
    pub fn new(usage: &'u Arc<GatewayUsage>) -> Self {
        Self { usage }
    }

    /// Admits `call`, narrowing `plan` to candidates its limits and budgets
    /// allow, and charges the result.
    ///
    /// In memory, from the admitted snapshot, it:
    ///
    /// 1. drops candidates covered by a token limit whose exposure (the usage
    ///    bound's tokens per covered attempt) is unbounded;
    /// 2. when unknown cost is rejected, or a rejecting budget covers a
    ///    candidate, drops that candidate if its cost cannot be bounded from
    ///    active pricing and the usage bound; a report-only budget never
    ///    drops an unpriced candidate; and
    /// 3. sums the bounded cost of every remaining candidate a budget's
    ///    target covers as that budget's reserve.
    ///
    /// When no limit or budget covers a remaining candidate, the call is
    /// admitted without touching usage. Otherwise [`GatewayUsage::admit`]
    /// checks every covering limit's request, token, and concurrency use and
    /// every covering budget's period spend against local and last refreshed
    /// shared usage, and charges all of them only when every limit and
    /// rejecting budget has room. A limit or rejecting budget it reports
    /// exhausted removes the candidates it covers, so each fallback candidate
    /// is checked before dispatch, and the check runs again for what remains;
    /// each repetition removes at least one candidate. Nothing is charged by
    /// a rejection.
    ///
    /// # Errors
    /// Returns `GatewayLimitExceeded` with `retry_after_seconds`,
    /// `GatewayCostUnbounded` (also for unbounded token exposure), or
    /// `GatewayBudgetExceeded`, by what removed the last candidate,
    /// `ServiceUnavailable` when the tenant's usage capacity or unsettled
    /// reservations are full, and `Internal` for a budget period out of
    /// range. Returns `None`, charging nothing, when a covering limit or
    /// budget needs the tenant's shared usage view and it is not loaded or
    /// stale: await [`GatewayUsage::ready`] and admit again.
    pub fn admit(
        &self,
        call: &LedgerCall<'_>,
        plan: &mut CallPlan,
    ) -> Result<Option<Admission>, WyrdError> {
        let now = call.admitted_at;
        let mut limits = Vec::new();
        let governance = &call.snapshot.governance;
        for limit in &governance.limits {
            if limit_applies(limit, call.principal) {
                limits.push((limit, encode(&(&limit.subject, &limit.target))?.to_string()));
            }
        }
        let budgets: Vec<&GatewayBudget> = governance
            .budgets
            .iter()
            .filter(|budget| budget_applies(budget, call.principal))
            .collect();
        let bounds = Bounds::new(call);
        let unbounded = bounds.narrow(plan, &limits, &budgets)?;

        loop {
            let covering: Vec<&(&GatewayLimit, String)> = limits
                .iter()
                .filter(|(limit, _)| {
                    plan.candidates
                        .iter()
                        .any(|candidate| covers(&limit.target, &candidate.model))
                })
                .collect();
            let charges = bounds.charges(plan, &covering);
            let mut reservations = Vec::new();
            let mut budget_charges = Vec::with_capacity(budgets.len());
            let mut budget_targets = Vec::with_capacity(budgets.len());
            for budget in &budgets {
                let Some(reserve) = bounds.reserve(plan, &budget.target) else {
                    continue;
                };
                let (charge, reservation) = reservation(call, budget, reserve)?;
                budget_targets.push((charge.period.key(), &budget.target));
                budget_charges.push(charge);
                reservations.push(reservation);
            }
            if charges.is_empty() && budget_charges.is_empty() {
                return Ok(Some(Admission::default()));
            }

            let window = minute_start(now);
            match self
                .usage
                .admit(call.tenant, window, &charges, budget_charges)?
            {
                Outcome::Unready => return Ok(None),
                Outcome::Admitted => {
                    return Ok(Some(Admission {
                        leases: charges
                            .iter()
                            .filter(|charge| charge.lease)
                            .map(|charge| charge.key.clone())
                            .collect(),
                        charged: Some((Arc::clone(self.usage), call.tenant, window)),
                        holds: covering
                            .iter()
                            .zip(charges)
                            .map(|((limit, _), charge)| Hold {
                                key: charge.key,
                                target: limit.target.clone(),
                                tokens: charge.hold,
                            })
                            .collect(),
                        reservations,
                    }));
                }
                Outcome::BudgetExceeded(keys) => {
                    let exhausted: Vec<&GatewayPolicyTarget> = budget_targets
                        .iter()
                        .filter(|(key, _)| keys.contains(key))
                        .map(|(_, target)| *target)
                        .collect();
                    plan.retain(|model| !exhausted.iter().any(|target| covers(target, model)));
                    if plan.candidates.is_empty() {
                        return Err(budget_exceeded());
                    }
                }
                Outcome::Exhausted(keys) => {
                    let exhausted: Vec<&GatewayPolicyTarget> = covering
                        .iter()
                        .filter(|(_, key)| keys.contains(key))
                        .map(|(limit, _)| &limit.target)
                        .collect();
                    plan.retain(|model| !exhausted.iter().any(|target| covers(target, model)));
                    if plan.candidates.is_empty() {
                        return Err(if unbounded {
                            cost_unbounded()
                        } else {
                            limit_exceeded(now)
                        });
                    }
                }
            }
        }
    }

    /// Applies `accounted`'s settlement to the usage `admission` charged
    /// and ends the call's concurrency, exactly once: a second call, or the
    /// admission's drop afterwards, changes nothing.
    ///
    /// Each hold is corrected to its actual tokens and each reservation
    /// settled, in memory; background work persists them.
    #[tracing::instrument(name = "gateway.account", level = "debug", skip_all)]
    pub fn settle(admission: &mut Admission, accounted: &mut Accounted) {
        let Some((usage, tenant, window)) = admission.charged.take() else {
            return;
        };
        let (holds, settlements) = accounted
            .settlement
            .take()
            .map(|settlement| (settlement.holds, settlement.settlements))
            .unwrap_or_default();
        usage.settle(tenant, window, &holds, &admission.leases, settlements);
    }
}

impl GatewayLedger<'_> {
    /// Every limit measure and budget `governance` configures, with
    /// `tenant`'s consumption as this replica's usage holds it at `now`.
    ///
    /// Consumption is local usage plus the last refreshed view of other
    /// servers, so it is approximate and labelled with that view's refresh
    /// time; with no view loaded it is unknown (null), never zero. The
    /// refusal code is the stable error a covered call meets once the quota
    /// is exhausted.
    ///
    /// # Errors
    /// Returns `Internal` when a limit key cannot be encoded or a budget
    /// period is out of range.
    pub fn quotas(
        &self,
        tenant: DataTenantId,
        governance: &GatewayGovernancePolicy,
        now: DateTime<Utc>,
    ) -> Result<Vec<GatewayQuotaView>, WyrdError> {
        let window = minute_start(now);
        let limit_keys = governance
            .limits
            .iter()
            .map(|limit| Ok(encode(&(&limit.subject, &limit.target))?.to_string()))
            .collect::<Result<Vec<_>, WyrdError>>()?;
        let periods = governance
            .budgets
            .iter()
            .map(|budget| {
                let (start, end) = budget
                    .period
                    .bounds(now)
                    .ok_or_else(|| internal("budget period is out of range"))?;
                Ok((budget_key(&budget.subject, &budget.target, start, end), end))
            })
            .collect::<Result<Vec<_>, WyrdError>>()?;
        let budget_keys: Vec<String> = periods.iter().map(|(key, _)| key.clone()).collect();
        let reading = self
            .usage
            .reading(tenant, window, &limit_keys, &budget_keys);
        let refreshed_at = reading.as_ref().map(|reading| reading.refreshed_at);
        let decimal = |value: i64| Decimal::new(&value.max(0).to_string()).map_err(internal);
        let mut quotas = Vec::new();
        for (limit, key) in governance.limits.iter().zip(&limit_keys) {
            let used = reading.as_ref().and_then(|reading| reading.limits.get(key));
            let scope = GatewayQuotaScope::Limit {
                subject: limit.subject.clone(),
                target: limit.target.clone(),
            };
            for (measure, configured, consumed, resets_at) in [
                (
                    GatewayQuotaMeasure::RequestsPerMinute,
                    limit.requests_per_minute,
                    used.map(|used| used.requests),
                    Some(window + TimeDelta::minutes(1)),
                ),
                (
                    GatewayQuotaMeasure::TokensPerMinute,
                    limit.tokens_per_minute,
                    used.map(|used| used.tokens),
                    Some(window + TimeDelta::minutes(1)),
                ),
                (
                    GatewayQuotaMeasure::ConcurrentCalls,
                    limit.concurrent_calls,
                    used.map(|used| used.running),
                    None,
                ),
            ] {
                let Some(configured) = configured else {
                    continue;
                };
                let configured = i64::try_from(configured.get()).unwrap_or(i64::MAX);
                quotas.push(GatewayQuotaView {
                    scope: scope.clone(),
                    measure,
                    limit: decimal(configured)?,
                    consumed: consumed.map(decimal).transpose()?,
                    remaining: consumed
                        .map(|consumed| decimal(configured.saturating_sub(consumed)))
                        .transpose()?,
                    currency: None,
                    resets_at,
                    refusal_code: Some(limit_exceeded(now).code().to_owned()),
                    refreshed_at,
                    approximate: true,
                });
            }
        }
        for (budget, (key, end)) in governance.budgets.iter().zip(periods) {
            let spent = reading.as_ref().and_then(|reading| reading.spend.get(&key));
            let amount = GatewayCost::from_decimal(&budget.amount);
            quotas.push(GatewayQuotaView {
                scope: GatewayQuotaScope::Budget {
                    subject: budget.subject.clone(),
                    target: budget.target.clone(),
                    period: budget.period,
                },
                measure: GatewayQuotaMeasure::Spend,
                limit: budget.amount.clone(),
                consumed: spent.map(GatewayCost::to_decimal),
                remaining: spent.map(|spent| amount.saturating_sub(spent).to_decimal()),
                currency: Some(budget.currency.clone()),
                resets_at: Some(end),
                refusal_code: (budget.on_exhaustion == BudgetExhaustionAction::Reject)
                    .then(|| budget_exceeded().code().to_owned()),
                refreshed_at,
                approximate: true,
            });
        }
        Ok(quotas)
    }
}

/// The admission check of `budget` against `reserve`, and the reservation
/// that settles the actual cost of the attempts its target covers. A zero
/// reserve still reserves, so a covered attempt whose cost was unbounded
/// before dispatch but known once billed is charged.
///
/// # Errors
/// Returns `Internal` when the budget period is out of range.
fn reservation(
    call: &LedgerCall<'_>,
    budget: &GatewayBudget,
    reserve: GatewayCost,
) -> Result<(BudgetCharge, Reservation), WyrdError> {
    let (period_start, period_end) = budget
        .period
        .bounds(call.admitted_at)
        .ok_or_else(|| internal("budget period is out of range"))?;
    let reject = budget.on_exhaustion == BudgetExhaustionAction::Reject;
    let reservation = Reservation {
        id: GatewayBudgetReservationId::new_v7(),
        target: budget.target.clone(),
        reserved: reserve.clone(),
        reject,
    };
    let charge = BudgetCharge {
        period: BudgetPeriod {
            subject: budget.subject.clone(),
            target: budget.target.clone(),
            start: period_start,
            end: period_end,
        },
        amount: GatewayCost::from_decimal(&budget.amount),
        reserve,
        reservation: Some(reservation.id.as_uuid()),
        reject,
    };
    Ok((charge, reservation))
}

/// True when a limit applies to `principal`.
fn limit_applies(limit: &GatewayLimit, principal: &Principal) -> bool {
    match &limit.subject {
        GatewayLimitSubject::Tenant => true,
        GatewayLimitSubject::Principal { principal_id } => *principal_id == principal.id,
    }
}

/// True when a budget applies to `principal` directly or through a role.
fn budget_applies(budget: &GatewayBudget, principal: &Principal) -> bool {
    match &budget.subject {
        GatewayPolicySubject::Tenant => true,
        GatewayPolicySubject::Principal { principal_id } => *principal_id == principal.id,
        GatewayPolicySubject::Role { role_name } => principal
            .roles
            .iter()
            .any(|role| role.as_str() == role_name.as_str()),
    }
}

/// True when `target` covers calls to `model`.
fn covers(target: &GatewayPolicyTarget, model: &ModelRef) -> bool {
    match target {
        GatewayPolicyTarget::All => true,
        GatewayPolicyTarget::Deployment { deployment } => *deployment == model.deployment,
        GatewayPolicyTarget::Model { model: covered } => covered == model,
    }
}

/// Number of `plan` attempts, one per candidate, whose model `target` covers.
fn covered_attempts(plan: &CallPlan, target: &GatewayPolicyTarget) -> i64 {
    let attempts = plan
        .candidates
        .iter()
        .filter(|candidate| covers(target, &candidate.model))
        .count();
    i64::try_from(attempts).unwrap_or(i64::MAX)
}

/// Whole tokens billed by the `attempts` whose model `target` covers, zero
/// when none was billed, or `None` when a covered billed attempt's usage is
/// unknown. Cached, reasoning and other [`GATEWAY_USAGE_SUBSETS`] count once,
/// in the total they are part of.
fn covered_tokens(target: &GatewayPolicyTarget, attempts: &[AttemptRecord]) -> Option<i64> {
    let mut total = GatewayCost::zero();
    for attempt in attempts
        .iter()
        .filter(|attempt| attempt.billable && covers(target, &attempt.model))
    {
        for amount in attempt.usage.normalized.as_ref()? {
            let within_total = GATEWAY_USAGE_SUBSETS
                .iter()
                .any(|(subset, _)| *subset == amount.dimension);
            if amount.unit == "tokens" && !within_total {
                total = total + GatewayCost::from_decimal(&amount.quantity);
            }
        }
    }
    Some(whole_units(&total))
}

/// The usage amounts of `totals`, which are keyed by dimension and unit.
fn amounts(totals: BTreeMap<(String, String), GatewayCost>) -> Vec<GatewayUsageAmount> {
    totals
        .into_iter()
        .map(|((dimension, unit), quantity)| GatewayUsageAmount {
            dimension,
            unit,
            quantity: quantity.to_decimal(),
        })
        .collect()
}

/// Start of the UTC minute containing `at`.
fn minute_start(at: DateTime<Utc>) -> DateTime<Utc> {
    let seconds = at.timestamp();
    DateTime::from_timestamp(seconds - seconds.rem_euclid(60), 0).unwrap_or(at)
}

/// Integral part of a non-negative quantity, saturating at `i64::MAX`.
fn whole_units(quantity: &GatewayCost) -> i64 {
    let decimal = quantity.to_decimal();
    let integer = decimal.as_str().split('.').next().unwrap_or_default();
    integer.parse().unwrap_or(i64::MAX)
}

/// Stable limit rejection with seconds until the next minute window.
fn limit_exceeded(now: DateTime<Utc>) -> WyrdError {
    let retry_after = 60 - now.timestamp().rem_euclid(60);
    WyrdError::GatewayLimitExceeded {
        message: "a gateway request, token, or concurrency limit is exhausted".to_owned(),
        details: json!({ "retry_after_seconds": retry_after }),
    }
}

/// Stable budget rejection.
fn budget_exceeded() -> WyrdError {
    WyrdError::GatewayBudgetExceeded {
        message: "a gateway budget cannot cover this call".to_owned(),
        details: json!({}),
    }
}

/// Stable rejection of a call whose cost cannot be bounded.
fn cost_unbounded() -> WyrdError {
    WyrdError::GatewayCostUnbounded {
        message: "gateway call cost cannot be bounded".to_owned(),
        details: json!({}),
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use wyrd_gateway::AttemptUsage;
    use wyrd_spec::gateway::GatewayCallOutcome;
    use wyrd_spec::ids::ProviderDeploymentName;

    use super::*;
    use crate::pg_gateway_support::{amount, model, usage};

    /// Minute windows are the UTC boundaries containing the admission time.
    #[test]
    fn windows_use_utc_boundaries() {
        let at: DateTime<Utc> = "2026-12-31T23:59:59.5Z".parse().expect("time");
        let text = |value: DateTime<Utc>| value.to_rfc3339();
        assert_eq!(text(minute_start(at)), "2026-12-31T23:59:00+00:00");
        assert_eq!(
            whole_units(&GatewayCost::parse("1500.75").expect("cost")),
            1500
        );
    }
    /// A settled limit counts cached and reasoning tokens once, in the totals
    /// they are part of, and has no count when any billed attempt's usage is
    /// unknown, so the hold stays.
    #[test]
    fn covered_tokens_count_subsets_once_and_keep_unknown_usage_unknown() {
        let attempt = |usage: AttemptUsage| AttemptRecord {
            ordinal: NonZeroU32::MIN,
            deployment: ProviderDeploymentName::new("dep-a").expect("name"),
            model: model("dep-a/a"),
            provider: "openai",
            outcome: GatewayCallOutcome::Succeeded,
            failure: None,
            billable: true,
            usage,
            started_at: Utc::now(),
            terminal_at: Utc::now(),
        };
        let mut known = usage(100, 50);
        known.normalized.as_mut().expect("known usage").extend([
            amount("cache_read_input_tokens", 40),
            amount("reasoning_output_tokens", 30),
        ]);
        let mut attempts = vec![attempt(known)];
        assert_eq!(
            covered_tokens(&GatewayPolicyTarget::All, &attempts),
            Some(150)
        );
        attempts.push(attempt(AttemptUsage::default()));
        assert_eq!(covered_tokens(&GatewayPolicyTarget::All, &attempts), None);
    }
}
