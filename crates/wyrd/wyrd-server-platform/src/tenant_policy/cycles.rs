//! What a subscription cycle offers, shows and bills.
//!
//! Every function here is a decision over cycles already read; none of them
//! reads or calls anything. Amounts come from [`CycleCharges`] and [`prorate`],
//! so a quote, a running total, an invoice and the operator's view agree.

use std::num::NonZeroU32;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;
use uuid::Uuid;
use wyrd_gateway::{CycleCharges, GatewayCost, prorate};
use wyrd_spec::accounting::Decimal;
use wyrd_spec::error::WyrdError;
use wyrd_spec::subscription::{
    BillingReceipt, CheckoutPayment, CycleCredit, CycleInvoice, CycleSegment, CycleUndercharge,
    InvoiceLine, InvoiceLineKind, SubscriptionCatalog, SubscriptionChange, SubscriptionLimits,
    SubscriptionOffer, SubscriptionPlan, SubscriptionQuote, SubscriptionTerm, SubscriptionUsage,
};
use wyrd_spec::tenant_policy::TenantResourcePolicyV1;
use wyrd_spec::vala::expiration::ExpirationHorizon;
use wyrd_sql::queries::subscriptions::{SubscriptionCycleRow, SubscriptionStatusRow, start_quote};

/// How long after renewal late usage still reaches the closed cycle's invoice.
const RECONCILIATION_WINDOW: TimeDelta = TimeDelta::hours(24);

/// How long a quote can be accepted.
const QUOTE_LIFETIME: TimeDelta = TimeDelta::minutes(15);

/// Measuring interval of a running cycle whose plan caps ingress, well inside
/// the five minutes after which admission calls a measurement stale.
const CAPPED_INTERVAL: Duration = Duration::from_mins(2);

/// Measuring interval of any other running cycle.
const RUNNING_INTERVAL: Duration = Duration::from_mins(15);

/// Interval between looks at an ended cycle still waiting for its invoice.
const CLOSING_INTERVAL: Duration = Duration::from_mins(5);

/// Interval before documents the authority has not accepted are sent again.
const RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// Interval between questions whether an accepted invoice was paid, or what tax
/// a document came to.
const PAYMENT_INTERVAL: Duration = Duration::from_hours(1);

/// Interval between looks for corrections of an issued invoice.
const CORRECTION_INTERVAL: Duration = Duration::from_hours(24);

/// How long after the next cycle ends a measurement can still correct an
/// invoice. Hourly usage is kept at least 13 months; past that, expired usage
/// would read as an overcharge while an unpaid invoice is still followed.
const CORRECTION_LIMIT: TimeDelta = TimeDelta::days(300);

/// A stored cycle that breaks an invariant of its table.
fn corrupt() -> WyrdError {
    WyrdError::Internal {
        message: "stored subscription cycle has no terms".to_owned(),
        details: json!({}),
    }
}

/// The terms in effect at the end of `cycle`.
///
/// # Errors
/// Returns `Internal` when it stores none.
fn latest(cycle: &SubscriptionCycleRow) -> Result<&CycleSegment, WyrdError> {
    cycle.latest().map_err(|_| corrupt())
}

/// The exact sum of `amounts`.
fn sum<'a>(amounts: impl IntoIterator<Item = &'a Decimal>) -> GatewayCost {
    amounts.into_iter().map(GatewayCost::from_decimal).sum()
}

/// What moving from the cycle `row` is in to `target` at `at` costs and grants;
/// `None` when the workspace cannot move there.
///
/// # Errors
/// Returns `Internal` when the stored cycle has no terms.
fn quote(
    row: &SubscriptionStatusRow,
    target: &SubscriptionPlan,
    at: DateTime<Utc>,
) -> Result<Option<SubscriptionQuote>, WyrdError> {
    let running = match row.cycle() {
        Some(cycle) => Some((cycle, &latest(cycle)?.plan)).filter(|(_, plan)| plan.is_paid()),
        None => None,
    };
    let Some((cycle, current)) = running else {
        return Ok(target.is_paid().then(|| start_quote(target, at)));
    };
    if at >= cycle.ends_at || row.read_at >= cycle.ends_at || target.name == current.name {
        return Ok(None);
    }
    let fee = |plan: &SubscriptionPlan| GatewayCost::from_decimal(&plan.pricing.base_fee);
    let (change, (amount_due, added_bytes)) = if fee(target) > fee(current) {
        let cycle = (cycle.starts_at, cycle.ends_at);
        (
            SubscriptionChange::Upgrade,
            prorate(current, target, cycle, at),
        )
    } else {
        let change = if target.is_paid() {
            SubscriptionChange::Downgrade
        } else {
            SubscriptionChange::Cancel
        };
        (change, (GatewayCost::zero().to_decimal(), 0))
    };
    Ok(Some(SubscriptionQuote {
        change,
        quoted_at: at,
        amount_due,
        added_bytes,
        expires_at: Some(cycle.ends_at),
    }))
}

/// The quote for `target` an administrator read at `quoted_at`, if it still
/// holds: priced at most [`QUOTE_LIFETIME`] ago, never ahead of the database
/// clock, which would shrink the price.
///
/// # Errors
/// Returns `Internal` when the stored cycle has no terms.
pub(super) fn accepted_quote(
    row: &SubscriptionStatusRow,
    target: &SubscriptionPlan,
    quoted_at: DateTime<Utc>,
) -> Result<Option<SubscriptionQuote>, WyrdError> {
    let age = row.read_at - quoted_at;
    if age < TimeDelta::zero() || age > QUOTE_LIFETIME {
        return Ok(None);
    }
    quote(row, target, quoted_at)
}

/// `target`'s default retention when it keeps less than the current plan's, or
/// than no limit at all.
///
/// An operator default replaces both and may make the difference moot; asking
/// for an acknowledgment then costs a click, never data.
pub(super) fn shorter_retention(
    row: &SubscriptionStatusRow,
    target: &SubscriptionPlan,
) -> Option<ExpirationHorizon> {
    let horizon = target.resources.default_retention?;
    let current = row
        .cycle()
        .and_then(|cycle| cycle.latest().ok())
        .and_then(|segment| segment.plan.resources.default_retention);
    current
        .is_none_or(|current| horizon.cutoff(row.read_at) > current.cutoff(row.read_at))
        .then_some(horizon)
}

/// The limits the workspace is held to on `plan`, or on its current one without
/// it: an operator override replaces the plan's limit, and the workspace's own
/// applies when tighter.
pub(super) fn limits(
    row: &SubscriptionStatusRow,
    plan: Option<&SubscriptionPlan>,
) -> SubscriptionLimits {
    let current = || Some(&row.cycle()?.latest().ok()?.plan);
    let plan = plan.or_else(current).map(|plan| &plan.resources);
    let (own, operator) = (&row.resources, &row.operator_resources);
    let members = |rules: &TenantResourcePolicyV1| rules.member_limit.map(NonZeroU32::get);
    let bytes = |rules: &TenantResourcePolicyV1| {
        let budget = rules.object_storage.as_ref()?;
        Some(budget.bytes.get())
    };
    SubscriptionLimits {
        member_limit: members(own)
            .into_iter()
            .chain(members(operator).or_else(|| members(plan?)))
            .min(),
        object_storage_bytes: bytes(own)
            .into_iter()
            .chain(bytes(operator).or_else(|| bytes(plan?)))
            .min(),
    }
}

/// Every plan of `catalog` the workspace can move to now, priced at the time
/// `row` was read; none while another change is pending or scheduled.
///
/// # Errors
/// Returns `Internal` when the stored cycle has no terms.
pub(super) fn offers(
    catalog: &SubscriptionCatalog,
    row: &SubscriptionStatusRow,
) -> Result<Vec<SubscriptionOffer>, WyrdError> {
    if row.pending.is_some() || row.cycle().is_some_and(|cycle| cycle.scheduled.is_some()) {
        return Ok(Vec::new());
    }
    let mut offers = Vec::new();
    for plan in std::iter::once(&catalog.free).chain(&catalog.plans) {
        let Some(quote) = quote(row, plan, row.read_at)? else {
            continue;
        };
        let at_renewal = matches!(
            quote.change,
            SubscriptionChange::Downgrade | SubscriptionChange::Cancel
        );
        offers.push(SubscriptionOffer {
            plan: plan.clone(),
            change: quote.change,
            amount_due: quote.amount_due,
            added_bytes: quote.added_bytes,
            effective_at: quote.expires_at.filter(|_| at_renewal),
            limits: limits(row, Some(plan)),
            shorter_retention: shorter_retention(row, plan),
        });
    }
    Ok(offers)
}

/// The current cycle of `row` as its workspace and the platform operator see it;
/// `None` for a workspace that never had a paid plan.
///
/// A checkout's segment is paid by its own confirmation. A renewal is paid only
/// once the authority says the previous cycle's invoice was.
///
/// # Errors
/// Returns `Internal` when the stored cycle has no terms.
pub(super) fn term(row: &SubscriptionStatusRow) -> Result<Option<SubscriptionTerm>, WyrdError> {
    let Some(cycle) = row.cycle() else {
        return Ok(None);
    };
    let segment = latest(cycle)?;
    let base = sum(cycle.segments.iter().map(|segment| &segment.base_amount));
    let settled = |receipt: &BillingReceipt| receipt.paid_at.is_some();
    let renewal = row
        .cycles
        .get(1)
        .and_then(|previous| previous.invoice.as_ref())
        .filter(|invoice| invoice.receipt.as_ref().is_some_and(settled))
        .into_iter()
        .flat_map(|invoice| &invoice.lines)
        .filter(|line| line.kind == InvoiceLineKind::Renewal)
        .map(|line| &line.amount);
    let checkouts: Vec<_> = cycle
        .segments
        .iter()
        .filter_map(|segment| Some((&segment.base_amount, segment.receipt.as_ref()?)))
        .collect();
    let every = |part: fn(&BillingReceipt) -> Option<&Decimal>| {
        let known: Option<Vec<_>> = checkouts.iter().map(|(_, receipt)| part(receipt)).collect();
        known.map(|known| sum(known).to_decimal())
    };
    let checkout = (!checkouts.is_empty()).then(|| CheckoutPayment {
        amount: sum(checkouts.iter().map(|(amount, _)| *amount)).to_decimal(),
        tax: every(|receipt| receipt.tax.as_ref()),
        total: every(|receipt| receipt.total.as_ref()),
    });
    let usage = cycle.usage.as_ref().and_then(|usage| {
        let charges = CycleCharges::new(&cycle.segments, &usage.accepted_bytes)?;
        let excess = charges.excess();
        Some(SubscriptionUsage {
            accepted_bytes: usage.accepted_bytes.iter().sum(),
            remaining_bytes: charges.remaining_bytes(),
            excess_amount: excess.to_decimal(),
            total_amount: (base.clone() + excess).to_decimal(),
            measured_at: usage.measured_at,
        })
    });
    Ok(Some(SubscriptionTerm {
        operation_id: segment.operation_id,
        plan: segment.plan.clone(),
        starts_at: cycle.starts_at,
        ends_at: cycle.ends_at,
        included_bytes: cycle
            .segments
            .iter()
            .map(|segment| segment.added_bytes)
            .sum(),
        base_amount: base.to_decimal(),
        paid_amount: sum(checkouts
            .iter()
            .filter(|(_, receipt)| settled(receipt))
            .map(|(amount, _)| *amount)
            .chain(renewal))
        .to_decimal(),
        checkout,
        usage,
        scheduled: cycle.scheduled.as_ref().map(|change| change.0.clone()),
    }))
}

/// What `cycle` owes now that `next` renewed it, and whether its excess is left
/// out because its usage is not verified.
///
/// # Errors
/// Returns `Internal` when a stored cycle has no terms.
fn owed(
    cycle: &SubscriptionCycleRow,
    next: &SubscriptionCycleRow,
) -> Result<(Vec<InvoiceLine>, bool), WyrdError> {
    let renewal = next.segments.first().ok_or_else(corrupt)?;
    let mut lines = Vec::new();
    if renewal.plan.is_paid() {
        lines.push(InvoiceLine {
            kind: InvoiceLineKind::Renewal,
            from: next.starts_at,
            to: next.ends_at,
            plan: renewal.plan.name.clone(),
            bytes: None,
            amount: renewal.base_amount.clone(),
        });
    }
    let excess = cycle
        .usage
        .as_ref()
        .filter(|usage| usage.complete)
        .and_then(|usage| CycleCharges::new(&cycle.segments, &usage.accepted_bytes))
        .map(|charges| charges.invoice_lines(cycle.starts_at, cycle.ends_at));
    let withheld = excess.is_none();
    lines.extend(excess.into_iter().flatten());
    Ok((lines, withheld))
}

/// What `cycle`'s invoice charges less what was credited since: its
/// prior-period line, or everything else on it.
fn billed(cycle: &SubscriptionCycleRow, prior_period: bool) -> GatewayCost {
    let lines = cycle.invoice.iter().flat_map(|invoice| &invoice.lines);
    let credits = cycle.credits.iter();
    sum(lines
        .filter(|line| (line.kind == InvoiceLineKind::PriorPeriod) == prior_period)
        .map(|line| &line.amount))
    .saturating_sub(&sum(credits
        .filter(|credit| credit.prior_period == prior_period)
        .map(|credit| &credit.amount)))
}

/// Bills an ended `cycle` as far as `now` allows, and says when to look again;
/// `None` once nothing about it can change.
///
/// The invoice is issued once, [`RECONCILIATION_WINDOW`] after renewal: the
/// next cycle's price, the closed cycle's excess, and a shortfall `previous`
/// was noticed to have. Excess that could not be verified by then is left out.
/// Later measurements never change it. An overcharge becomes a credit for
/// exactly the difference, so a full reversal nets to zero. It credits the
/// invoice that charged it: a shortfall of `previous` that this invoice added
/// and that is owed no more is returned here, before anything on the invoice of
/// `previous` is. A shortfall is
/// noticed for the next invoice only while that invoice's cycle still runs, and
/// waived otherwise. An unpaid invoice is followed until it is paid, however
/// long ago corrections ended.
///
/// # Errors
/// Returns `Internal` when a stored cycle has no terms.
pub(super) fn settle(
    cycle: &mut SubscriptionCycleRow,
    previous: Option<&SubscriptionCycleRow>,
    next: Option<&SubscriptionCycleRow>,
    now: DateTime<Utc>,
) -> Result<Option<Duration>, WyrdError> {
    let plan = &latest(cycle)?.plan;
    if now < cycle.ends_at {
        return Ok(Some(if plan.resources.bifrost_ingress.is_some() {
            CAPPED_INTERVAL
        } else {
            RUNNING_INTERVAL
        }));
    }
    if !plan.is_paid() {
        return Ok(None);
    }
    let Some(next) = next else {
        return Ok(Some(RETRY_INTERVAL));
    };
    let renewal = &next.segments.first().ok_or_else(corrupt)?.plan;
    let currency = plan.pricing.currency.clone();
    let (mut lines, excess_withheld) = owed(cycle, next)?;

    if cycle.invoice.is_none() {
        if now < cycle.ends_at + RECONCILIATION_WINDOW {
            return Ok(Some(CLOSING_INTERVAL));
        }
        if let Some((previous, undercharge)) =
            previous.and_then(|previous| Some((previous, previous.undercharge.as_ref()?)))
        {
            lines.push(InvoiceLine {
                kind: InvoiceLineKind::PriorPeriod,
                from: previous.starts_at,
                to: previous.ends_at,
                plan: latest(previous)?.plan.name.clone(),
                bytes: None,
                amount: undercharge.amount.clone(),
            });
        }
        cycle.invoice = Some(sqlx::types::Json(CycleInvoice {
            invoice_id: Uuid::now_v7(),
            issued_at: now,
            currency,
            subtotal: sum(lines.iter().map(|line| &line.amount)).to_decimal(),
            lines,
            excess_withheld,
            receipt: None,
        }));
        return Ok(Some(RETRY_INTERVAL));
    }

    let mut credits = Vec::new();
    if !excess_withheld && now < next.ends_at + CORRECTION_LIMIT {
        let owed = sum(lines.iter().map(|line| &line.amount));
        let billed = billed(cycle, false);
        credits.push((false, billed.saturating_sub(&owed)));
        if next.invoice.is_none() && now < next.ends_at && renewal.is_paid() {
            let short = owed.saturating_sub(&billed).to_decimal();
            let noticed = cycle.undercharge.take();
            cycle.undercharge = noticed
                .filter(|noticed| noticed.amount == short)
                .or_else(|| {
                    (!short.is_zero()).then_some(sqlx::types::Json(CycleUndercharge {
                        amount: short,
                        noticed_at: now,
                    }))
                });
        }
    }
    if let Some(previous) = previous.filter(|_| now < cycle.ends_at + CORRECTION_LIMIT) {
        let (lines, withheld) = owed(previous, cycle)?;
        if !withheld {
            // What the previous cycle's own invoice does not already cover.
            let still =
                sum(lines.iter().map(|line| &line.amount)).saturating_sub(&billed(previous, false));
            credits.push((true, billed(cycle, true).saturating_sub(&still)));
        }
    }
    for (prior_period, over) in credits {
        if !over.is_zero() {
            cycle.credits.push(CycleCredit {
                credit_id: Uuid::now_v7(),
                created_at: now,
                prior_period,
                amount: over.to_decimal(),
                receipt: None,
            });
        }
    }
    let correctable =
        now < next.ends_at + RECONCILIATION_WINDOW || (renewal.is_paid() && next.invoice.is_none());
    Ok(if unsent(cycle).next().is_some() {
        Some(RETRY_INTERVAL)
    } else if !correctable && !unpaid(cycle) {
        None
    } else if open(cycle).next().is_some() {
        Some(PAYMENT_INTERVAL)
    } else {
        Some(CORRECTION_INTERVAL)
    })
}

/// `cycle`'s documents and their receipts, the invoice before its credits. An
/// invoice for nothing is never sent.
fn documents(
    cycle: &SubscriptionCycleRow,
) -> impl Iterator<Item = (Uuid, Option<&BillingReceipt>)> {
    let invoice = cycle
        .invoice
        .iter()
        .filter(|invoice| !invoice.subtotal.is_zero())
        .map(|invoice| (invoice.invoice_id, invoice.receipt.as_ref()));
    let credits = cycle
        .credits
        .iter()
        .map(|credit| (credit.credit_id, credit.receipt.as_ref()));
    invoice.chain(credits)
}

/// The identities of `cycle`'s documents the authority has not accepted yet.
fn unsent(cycle: &SubscriptionCycleRow) -> impl Iterator<Item = Uuid> {
    documents(cycle).filter_map(|(id, receipt)| receipt.is_none().then_some(id))
}

/// Whether `cycle`'s invoice asks for money the authority has not collected.
fn unpaid(cycle: &SubscriptionCycleRow) -> bool {
    cycle.invoice.as_ref().is_some_and(|invoice| {
        let paid = invoice.receipt.as_ref().and_then(|receipt| receipt.paid_at);
        !invoice.subtotal.is_zero() && paid.is_none()
    })
}

/// The identities of `cycle`'s documents the authority still has something to
/// say about: not accepted yet, an unpaid invoice, or a total it has not
/// calculated. Sending one again only reads its current receipt.
pub(super) fn open(cycle: &SubscriptionCycleRow) -> impl Iterator<Item = Uuid> {
    let invoice = cycle.invoice.as_ref().map(|invoice| invoice.invoice_id);
    documents(cycle).filter_map(move |(id, receipt)| {
        let settled = receipt.is_some_and(|receipt| {
            receipt.total.is_some() && (receipt.paid_at.is_some() || Some(id) != invoice)
        });
        (!settled).then_some(id)
    })
}

#[cfg(test)]
mod tests {
    use sqlx::types::Json;
    use wyrd_spec::subscription::CycleUsage;

    use super::*;

    /// One GiB.
    const GIB: u64 = 1 << 30;

    /// Individual: $15 a month with 25 GiB, then $1 per GiB.
    fn individual() -> SubscriptionPlan {
        serde_json::from_value(json!({
            "name": "individual", "label": "Individual",
            "pricing": { "currency": "USD", "base_fee": "15", "bifrost_ingress": {
                "included_bytes": 25 * GIB,
                "overage": { "amount": "1", "per_bytes": GIB } } },
            "resources": {}
        }))
        .expect("plan decodes")
    }

    /// The instant `hours` after the first cycle began.
    fn hour(hours: i64) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH + TimeDelta::hours(hours)
    }

    /// The `n`th thirty-day Individual cycle.
    fn cycle(n: i64) -> SubscriptionCycleRow {
        SubscriptionCycleRow {
            data_tenant_id: Uuid::nil(),
            starts_at: hour(n * 720),
            ends_at: hour((n + 1) * 720),
            anchor_at: hour(0),
            segments: Json(vec![CycleSegment {
                operation_id: None,
                effective_at: hour(n * 720),
                plan: individual(),
                base_amount: "15".parse().expect("a decimal"),
                added_bytes: 25 * GIB,
                receipt: None,
            }]),
            usage: None,
            scheduled: None,
            invoice: None,
            credits: Json(Vec::new()),
            undercharge: None,
        }
    }

    /// Records `excess` bytes beyond the allowance as measured.
    fn measure(cycle: &mut SubscriptionCycleRow, excess: u64, complete: bool) {
        cycle.usage = Some(Json(CycleUsage {
            accepted_bytes: vec![25 * GIB + excess],
            complete,
            measured_at: cycle.ends_at,
        }));
    }

    /// The issued invoice's line amounts.
    fn amounts(cycle: &SubscriptionCycleRow) -> Vec<(InvoiceLineKind, &str)> {
        cycle
            .invoice
            .iter()
            .flat_map(|invoice| &invoice.lines)
            .map(|line| (line.kind, line.amount.as_str()))
            .collect()
    }

    /// The invoice waits exactly a day, is issued once and never changes. An
    /// overcharge found later is credited once, to the cent, so that a full
    /// reversal nets to zero.
    ///
    /// # Panics
    /// Panics when an amount, the timing or the number of credits differs.
    #[test]
    fn an_invoice_is_issued_once_and_an_overcharge_credited_once() {
        let (mut closed, next) = (cycle(0), cycle(1));
        measure(&mut closed, 600 << 20, true);
        settle(&mut closed, None, Some(&next), hour(743)).expect("settles");
        assert_eq!(closed.invoice, None, "late usage can still arrive");
        settle(&mut closed, None, Some(&next), hour(744)).expect("settles");
        let billed = [
            (InvoiceLineKind::Renewal, "15"),
            (InvoiceLineKind::Excess, "0.59"),
        ];
        assert_eq!(amounts(&closed), billed);
        let issued = closed.invoice.clone();
        assert_eq!(issued.as_ref().map(|i| i.subtotal.as_str()), Some("15.59"));

        measure(&mut closed, 0, true);
        for _ in 0..2 {
            settle(&mut closed, None, Some(&next), hour(800)).expect("settles");
        }
        let credits: Vec<_> = closed.credits.iter().map(|c| c.amount.as_str()).collect();
        assert_eq!(credits, ["0.59"], "credited once and in full");
        assert_eq!(closed.invoice, issued, "the issued invoice is preserved");
        assert_eq!(unsent(&closed).count(), 2);
    }

    /// Excess that cannot be verified in time is left out and named. Verified
    /// later, it is noticed once with its first date, added to the next invoice
    /// and no other, and anything found after that invoice is waived.
    ///
    /// # Panics
    /// Panics when a shortfall is billed twice, unnoticed or after its invoice.
    #[test]
    fn a_shortfall_is_noticed_and_billed_on_the_next_invoice_only() {
        let (mut closed, mut next, last) = (cycle(0), cycle(1), cycle(2));
        measure(&mut closed, 2 * GIB, false);
        settle(&mut closed, None, Some(&next), hour(744)).expect("settles");
        assert_eq!(amounts(&closed), [(InvoiceLineKind::Renewal, "15")]);
        assert!(closed.invoice.as_ref().is_some_and(|i| i.excess_withheld));

        measure(&mut closed, 2 * GIB, true);
        for at in [800, 900] {
            settle(&mut closed, None, Some(&next), hour(at)).expect("settles");
            let noticed = closed.undercharge.as_ref().expect("a shortfall");
            assert_eq!(
                (noticed.amount.as_str(), noticed.noticed_at),
                ("2", hour(800))
            );
        }
        // Found once the next invoice's own cycle ended: too late to notice.
        measure(&mut closed, 9 * GIB, true);
        settle(&mut closed, None, Some(&next), hour(1441)).expect("settles");

        measure(&mut next, 0, true);
        settle(&mut next, Some(&closed), Some(&last), hour(1464)).expect("settles");
        let billed = [
            (InvoiceLineKind::Renewal, "15"),
            (InvoiceLineKind::PriorPeriod, "2"),
        ];
        assert_eq!(amounts(&next), billed);

        settle(&mut closed, None, Some(&next), hour(1500)).expect("settles");
        assert!(closed.credits.is_empty(), "nothing was overcharged");
        settle(&mut next, Some(&closed), Some(&last), hour(1500)).expect("settles");
        assert_eq!(amounts(&next), billed, "later shortfalls are waived");
        assert_eq!(next.undercharge, None);
        // A reversal now returns what the next invoice added, and no more.
        measure(&mut closed, 0, true);
        settle(&mut closed, None, Some(&next), hour(1600)).expect("settles");
        assert!(closed.credits.is_empty(), "its own invoice never had it");
        for _ in 0..2 {
            settle(&mut next, Some(&closed), Some(&last), hour(1600)).expect("settles");
        }
        let credits: Vec<_> = next
            .credits
            .iter()
            .map(|credit| (credit.amount.as_str(), credit.prior_period))
            .collect();
        assert_eq!(credits, [("2", true)], "credited where it was charged");
    }

    /// An accepted invoice is asked about until it is paid, long after
    /// corrections ended, and usage that has expired by then credits nothing.
    ///
    /// # Panics
    /// Panics when an unpaid invoice is dropped, a paid one is still followed,
    /// or expired usage is credited.
    #[test]
    fn an_unpaid_invoice_is_followed_after_corrections_end() {
        let (mut closed, mut next, last) = (cycle(0), cycle(1), cycle(2));
        measure(&mut closed, 2 * GIB, true);
        settle(&mut closed, None, Some(&next), hour(744)).expect("settles");
        settle(&mut next, Some(&closed), Some(&last), hour(1464)).expect("settles");
        let accepted = |paid_at| {
            Some(BillingReceipt {
                provider_reference: "in_1".to_owned(),
                tax: None,
                total: None,
                paid_at,
            })
        };
        let years = hour(2 * 365 * 24);
        for (at, excess) in [(hour(1500), 2 * GIB), (years, 0)] {
            measure(&mut closed, excess, true);
            closed.invoice.as_mut().expect("issued").receipt = accepted(None);
            let again = settle(&mut closed, None, Some(&next), at).expect("settles");
            assert_eq!(again, Some(PAYMENT_INTERVAL), "still unpaid");
        }
        closed.invoice.as_mut().expect("issued").receipt = accepted(Some(years));
        let done = settle(&mut closed, None, Some(&next), years).expect("settles");
        assert_eq!(done, None, "paid, and nothing left to correct");
        assert!(closed.credits.is_empty(), "expired usage is no overcharge");
    }
}
