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
    BillingReceipt, CheckoutPayment, CycleCorrection, CycleCredit, CycleDelinquency, CycleSegment,
    CycleShortfall, CycleUndercharge, DelinquencyEnd, DelinquencyNotice, DelinquencyStage,
    IssuedCharge, IssuedInvoice, IssuedLine, NoticeDelivery, ShortCharge, SubscriptionCatalog,
    SubscriptionChange, SubscriptionDelinquency, SubscriptionLimits, SubscriptionOffer,
    SubscriptionPlan, SubscriptionQuote, SubscriptionTerm, SubscriptionUsage,
};
use wyrd_spec::tenant_policy::TenantResourcePolicyV1;
use wyrd_spec::vala::expiration::ExpirationHorizon;
use wyrd_sql::queries::subscriptions::{SubscriptionCycleRow, SubscriptionStatusRow, start_quote};

/// How long after renewal late usage still reaches the closed cycle's invoice.
const RECONCILIATION_WINDOW: TimeDelta = TimeDelta::hours(24);

/// How long a quote can be accepted, and an upgrade paid at it.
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

/// How long one pass has to mail a notice before another may take it over.
const NOTICE_LEASE: TimeDelta = TimeDelta::minutes(5);

/// How long a closed subscription's last cycle can still be credited, as a
/// renewed one is until its next cycle ends.
const CLOSED_CORRECTIONS: TimeDelta = TimeDelta::days(30);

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
/// Nothing is sold to a workspace restricted for nonpayment, which pays its
/// invoice instead, or to one waiting for operator review. Once its
/// subscription closed only a new one is, payable until that review. A plan
/// priced in another currency than the running one is not offered either: no
/// proration, renewal or invoice can combine the two.
///
/// An upgrade starts [`QUOTE_LIFETIME`] after `at`, which is also when it can no
/// longer be paid. That one instant sets its price, its allowance and its start,
/// so no payment is late for it and none reaches back over usage the workspace
/// already owes for. None is offered that would start past the cycle or before
/// the terms it is priced against.
///
/// # Errors
/// Returns `Internal` when the stored cycle has no terms.
fn quote(
    row: &SubscriptionStatusRow,
    target: &SubscriptionPlan,
    at: DateTime<Utc>,
) -> Result<Option<SubscriptionQuote>, WyrdError> {
    if let Some(unpaid) = &row.delinquency {
        match unpaid.stage {
            DelinquencyStage::Grace => {}
            DelinquencyStage::Closed if target.is_paid() => {
                return Ok(Some(SubscriptionQuote {
                    expires_at: Some(unpaid.starts(DelinquencyStage::Review)),
                    ..start_quote(target, at)
                }));
            }
            _ => return Ok(None),
        }
    }
    let running = match row.cycle() {
        Some(cycle) => Some((cycle, &latest(cycle)?.plan)).filter(|(_, plan)| plan.is_paid()),
        None => None,
    };
    let Some((cycle, current)) = running else {
        return Ok(target.is_paid().then(|| start_quote(target, at)));
    };
    let began = latest(cycle)?.effective_at;
    if at >= cycle.ends_at || row.read_at >= cycle.ends_at || target.name == current.name {
        return Ok(None);
    }
    if target.is_paid() && target.pricing.currency != current.pricing.currency {
        return Ok(None);
    }
    let fee = |plan: &SubscriptionPlan| GatewayCost::from_decimal(&plan.pricing.base_fee);
    let (change, (amount_due, added_bytes), expires_at) = if fee(target) > fee(current) {
        let starts = at + QUOTE_LIFETIME;
        if starts < began || starts >= cycle.ends_at {
            return Ok(None);
        }
        (
            SubscriptionChange::Upgrade,
            prorate(current, target, (cycle.starts_at, cycle.ends_at), starts),
            starts,
        )
    } else {
        let change = if target.is_paid() {
            SubscriptionChange::Downgrade
        } else {
            SubscriptionChange::Cancel
        };
        (change, (GatewayCost::zero().to_decimal(), 0), cycle.ends_at)
    };
    Ok(Some(SubscriptionQuote {
        change,
        quoted_at: at,
        amount_due,
        added_bytes,
        expires_at: Some(expires_at),
    }))
}

/// The quote for `target` an administrator read at `quoted_at`, if it still
/// holds: priced at most [`QUOTE_LIFETIME`] ago and never ahead of the database
/// clock, which would shrink the price. However the instant was chosen, an
/// upgrade accepted here therefore starts no earlier than now.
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
        .filter(|line| line.charge == IssuedCharge::Renewal)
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

/// What `cycle` owes now that it ended, and whether its excess is left out
/// because its usage is not verified. `next` is charged for when it renewed
/// `cycle`; one a checkout paid for, or none after closure, is not.
///
/// Only a complete measurement taken once late usage had its
/// [`RECONCILIATION_WINDOW`] verifies anything; an older one is still shown but
/// never billed.
///
/// # Errors
/// Returns `Internal` when a stored cycle has no terms.
fn owed(
    cycle: &SubscriptionCycleRow,
    next: Option<&SubscriptionCycleRow>,
) -> Result<(Vec<IssuedLine>, bool), WyrdError> {
    let mut lines = Vec::new();
    if let Some(next) = next {
        let renewal = next.segments.first().ok_or_else(corrupt)?;
        if renewal.plan.is_paid() && renewal.receipt.is_none() {
            lines.push(IssuedLine {
                charge: IssuedCharge::Renewal,
                from: next.starts_at,
                to: next.ends_at,
                plans: vec![renewal.plan.name.clone()],
                bytes: None,
                amount: renewal.base_amount.clone(),
            });
        }
    }
    let excess = cycle
        .usage
        .as_ref()
        .filter(|usage| {
            usage.complete && usage.measured_at >= cycle.ends_at + RECONCILIATION_WINDOW
        })
        .and_then(|usage| CycleCharges::new(&cycle.segments, &usage.accepted_bytes))
        .map(|charges| charges.invoice_lines(cycle.starts_at, cycle.ends_at));
    let withheld = excess.is_none();
    lines.extend(excess.into_iter().flatten());
    Ok((lines, withheld))
}

/// Each line of `cycle`'s invoice by position, with what it is for and
/// charges less what was credited of it since.
fn billed(
    cycle: &SubscriptionCycleRow,
) -> impl Iterator<Item = (usize, &IssuedCharge, GatewayCost)> {
    let lines = cycle.invoice.iter().flat_map(|invoice| &invoice.lines);
    lines.enumerate().map(|(index, line)| {
        let credits = cycle.credits.iter().filter(move |c| c.line == index);
        let credited = sum(credits.map(|c| &c.credit.amount));
        let net = GatewayCost::from_decimal(&line.amount).saturating_sub(&credited);
        (index, &line.charge, net)
    })
}

/// What `cycle`'s own invoice charged too much, by line, and what it left out,
/// against what it `owed`. Each charge is compared with itself alone, so
/// neither ever pays for the other.
fn corrections(
    cycle: &SubscriptionCycleRow,
    owed: &[IssuedLine],
) -> (Vec<(usize, GatewayCost)>, Vec<ShortCharge>) {
    let own = || billed(cycle).filter(|(_, charge, _)| **charge != IssuedCharge::PriorPeriod);
    let over = own()
        .map(|(index, billed, net)| {
            let same = owed.iter().filter(|line| &line.charge == billed);
            let owed = sum(same.map(|line| &line.amount));
            (index, net.saturating_sub(&owed))
        })
        .filter(|(_, over)| !over.is_zero())
        .collect();
    let short = owed
        .iter()
        .map(|line| {
            let same = own().filter(|(_, billed, _)| **billed == line.charge);
            let billed = same.map(|(_, _, net)| net).sum();
            ShortCharge {
                charge: line.charge.clone(),
                amount: GatewayCost::from_decimal(&line.amount)
                    .saturating_sub(&billed)
                    .to_decimal(),
            }
        })
        .filter(|charge| !charge.amount.is_zero())
        .collect();
    (over, short)
}

/// The part of the `noticed` charges that is still `short`: of each no more
/// than was noticed, and nothing that was not.
fn still_short(noticed: &[ShortCharge], short: &[ShortCharge]) -> Vec<ShortCharge> {
    noticed
        .iter()
        .filter_map(|noticed| {
            let proven = short.iter().find(|short| short.charge == noticed.charge)?;
            let least = GatewayCost::from_decimal(&noticed.amount)
                .min(GatewayCost::from_decimal(&proven.amount));
            Some(ShortCharge {
                amount: least.to_decimal(),
                ..noticed.clone()
            })
        })
        .collect()
}

/// The shortfall of `cycle` as its administrators see it.
pub(super) fn undercharge(cycle: &SubscriptionCycleRow) -> Option<CycleUndercharge> {
    let short = cycle.undercharge.as_ref()?;
    Some(CycleUndercharge {
        amount: sum(short.charges.iter().map(|charge| &charge.amount)).to_decimal(),
        noticed_at: short.noticed_at,
    })
}

/// Bills an ended `cycle` as far as `now` allows, and says when to look again;
/// `None` once nothing about it can change.
///
/// The invoice is issued once, [`RECONCILIATION_WINDOW`] after renewal: the
/// next cycle's price, the closed cycle's excess, and a shortfall `previous`
/// was noticed to have. Both cycles must have been measured since that time; a
/// measurement that failed is awaited for [`CLOSING_INTERVAL`], and what is not
/// verified by then is left out.
/// Later measurements never change it. An overcharge of a line becomes a credit
/// for exactly the difference, so a full reversal nets to zero, whatever another
/// line is short of. It credits the
/// invoice that charged it: a shortfall of `previous` that this invoice added
/// and that is owed no more is returned here. A shortfall is
/// noticed for the next invoice only while that invoice's cycle still runs, and
/// waived otherwise; until that invoice is issued it only shrinks to what is
/// still proven. An unpaid invoice is followed until it is paid, however
/// long ago corrections ended.
///
/// A `closed` subscription's last cycle has no `next`; its excess is still
/// billed. Without either, the cycle waits: the workspace is restricted and not
/// renewed until it pays or closes.
///
/// # Errors
/// Returns `Internal` when a stored cycle has no terms.
pub(super) fn settle(
    cycle: &mut SubscriptionCycleRow,
    previous: Option<&SubscriptionCycleRow>,
    next: Option<&SubscriptionCycleRow>,
    closed: bool,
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
    if next.is_none() && !closed {
        return Ok(Some(CLOSING_INTERVAL));
    }
    let next_ends = next.map_or(cycle.ends_at + CLOSED_CORRECTIONS, |next| next.ends_at);
    let next_invoice_open = match next {
        Some(next) => {
            let renewed = &next.segments.first().ok_or_else(corrupt)?.plan;
            next.invoice.is_none()
                && renewed.is_paid()
                && renewed.pricing.currency == plan.pricing.currency
        }
        None => false,
    };
    let currency = plan.pricing.currency.clone();
    let (mut lines, excess_withheld) = owed(cycle, next)?;

    if cycle.invoice.is_none() {
        let due = cycle.ends_at + RECONCILIATION_WINDOW;
        if now < due {
            return Ok(Some(CLOSING_INTERVAL));
        }
        let measured = |cycle: &SubscriptionCycleRow| {
            let usage = cycle.usage.as_ref();
            usage.is_some_and(|usage| usage.measured_at >= due)
        };
        let short = previous.and_then(|previous| Some((previous, undercharge(previous)?)));
        let awaited = !measured(cycle) || short.as_ref().is_some_and(|(p, _)| !measured(p));
        if awaited && now < due + CLOSING_INTERVAL {
            return Ok(Some(RETRY_INTERVAL));
        }
        // `previous` was settled at that measurement, which left of its
        // shortfall only what is still proven.
        let proven = |previous: &SubscriptionCycleRow| {
            measured(previous) && previous.usage.as_ref().is_some_and(|usage| usage.complete)
        };
        if let Some((previous, undercharge)) = short.filter(|(previous, _)| proven(previous)) {
            lines.push(IssuedLine {
                charge: IssuedCharge::PriorPeriod,
                from: previous.starts_at,
                to: previous.ends_at,
                plans: Vec::new(),
                bytes: None,
                amount: undercharge.amount,
            });
        }
        cycle.invoice = Some(sqlx::types::Json(IssuedInvoice {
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
    if !excess_withheld {
        let (over, short) = corrections(cycle, &lines);
        if now < next_ends + CORRECTION_LIMIT {
            credits = over;
        }
        // However late the next invoice is, it adds only what is proven now.
        if next_invoice_open {
            let noticed = cycle.undercharge.take().map(|noticed| noticed.0);
            let shortfall = if now < next_ends {
                noticed
                    .filter(|noticed| noticed.charges == short)
                    .unwrap_or(CycleShortfall {
                        noticed_at: now,
                        charges: short,
                    })
                    .into()
            } else {
                noticed.map(|noticed| CycleShortfall {
                    charges: still_short(&noticed.charges, &short),
                    ..noticed
                })
            };
            cycle.undercharge = shortfall
                .filter(|short| !short.charges.is_empty())
                .map(sqlx::types::Json);
        }
    }
    let added = billed(cycle).find(|(_, charge, _)| **charge == IssuedCharge::PriorPeriod);
    if let Some((previous, (index, _, net))) = previous
        .filter(|_| now < cycle.ends_at + CORRECTION_LIMIT)
        .zip(added)
    {
        let (lines, withheld) = owed(previous, Some(cycle))?;
        if !withheld && let Some(noticed) = &previous.undercharge {
            let (_, short) = corrections(previous, &lines);
            let still = still_short(&noticed.charges, &short);
            let over = net.saturating_sub(&sum(still.iter().map(|charge| &charge.amount)));
            if !over.is_zero() {
                credits.push((index, over));
            }
        }
    }
    for (line, over) in credits {
        let prior_period = cycle
            .invoice
            .as_ref()
            .is_some_and(|invoice| invoice.lines[line].charge == IssuedCharge::PriorPeriod);
        cycle.credits.push(CycleCorrection {
            line,
            credit: CycleCredit {
                credit_id: Uuid::now_v7(),
                created_at: now,
                prior_period,
                amount: over.to_decimal(),
                receipt: None,
            },
        });
    }
    let correctable = now < next_ends + RECONCILIATION_WINDOW || next_invoice_open;
    let again = if unsent(cycle).next().is_some() {
        Some(RETRY_INTERVAL)
    } else if !correctable && !unpaid(cycle) {
        None
    } else if open(cycle).next().is_some() {
        Some(PAYMENT_INTERVAL)
    } else {
        Some(CORRECTION_INTERVAL)
    };
    // The next invoice adds a shortfall only if it is measured again then.
    let recheck = (next_invoice_open && cycle.undercharge.is_some()).then(|| {
        let due = next_ends + RECONCILIATION_WINDOW - now;
        due.to_std().unwrap_or_default().max(RETRY_INTERVAL)
    });
    Ok(again.into_iter().chain(recheck).min())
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
        .map(|c| (c.credit.credit_id, c.credit.receipt.as_ref()));
    invoice.chain(credits)
}

/// The identities of `cycle`'s documents the authority has not accepted yet.
fn unsent(cycle: &SubscriptionCycleRow) -> impl Iterator<Item = Uuid> {
    documents(cycle).filter_map(|(id, receipt)| receipt.is_none().then_some(id))
}

/// Whether `cycle`'s invoice asks for money the authority has not collected.
pub(super) fn unpaid(cycle: &SubscriptionCycleRow) -> bool {
    cycle.invoice.as_ref().is_some_and(|invoice| {
        let paid = invoice.receipt.as_ref().and_then(|receipt| receipt.paid_at);
        !invoice.subtotal.is_zero() && paid.is_none()
    })
}

/// The identities of `cycle`'s documents the authority still has something to
/// say about: not accepted yet, an unpaid invoice, or a total it has not
/// calculated. Sending one again only reads its current receipt.
pub(super) fn open(cycle: &SubscriptionCycleRow) -> impl Iterator<Item = Uuid> {
    let invoice = cycle.invoice.as_ref().map(|i| i.invoice_id);
    documents(cycle).filter_map(move |(id, receipt)| {
        let settled = receipt.is_some_and(|receipt| {
            receipt.total.is_some() && (receipt.paid_at.is_some() || Some(id) != invoice)
        });
        (!settled).then_some(id)
    })
}

/// Moves what `cycle`'s failed renewal payment does to the workspace as far as
/// is certain at `now`, and says whether its stage changed.
///
/// `asked` is when the authority was asked for the receipt `cycle` now holds;
/// absent when it was not, or did not answer. The clock starts only on a
/// receipt that says collecting a renewal failed, counts from when that renewal
/// was due however late the receipt is, and never starts twice for one invoice
/// or while another holds the workspace (`held`). Payment before closure ends
/// it. Restriction and closure need an answer asked for at or after their
/// deadline that is still unpaid, so an outage only delays them; the operator's
/// review follows closure by time alone.
pub(super) fn follow(
    cycle: &mut SubscriptionCycleRow,
    asked: Option<DateTime<Utc>>,
    held: bool,
    now: DateTime<Utc>,
) -> bool {
    let due_at = cycle.ends_at + RECONCILIATION_WINDOW;
    let Some(invoice) = &cycle.invoice else {
        return false;
    };
    let receipt = invoice.receipt.as_ref();
    let paid = receipt.is_some_and(|receipt| receipt.paid_at.is_some());
    let mut started = false;
    if cycle.delinquency.is_none() {
        let renewal = |line: &IssuedLine| line.charge == IssuedCharge::Renewal;
        let failed = receipt.is_some_and(|receipt| receipt.failed_at.is_some());
        if asked.is_none() || held || paid || !failed || !invoice.lines.iter().any(renewal) {
            return false;
        }
        cycle.delinquency = Some(sqlx::types::Json(CycleDelinquency {
            due_at,
            stage: DelinquencyStage::Grace,
            notices: Vec::new(),
            ended: None,
        }));
        started = true;
    }
    let Some(unpaid) = cycle
        .delinquency
        .as_mut()
        .filter(|unpaid| unpaid.ended.is_none())
    else {
        return false;
    };
    let before = unpaid.stage;
    let certain = if before >= DelinquencyStage::Closed {
        now
    } else if paid {
        unpaid.ended = Some(DelinquencyEnd::Settled { at: now });
        return true;
    } else if let Some(asked) = asked {
        asked
    } else {
        return started;
    };
    let reached = DelinquencyStage::ALL
        .into_iter()
        .filter(|stage| unpaid.starts(*stage) <= certain)
        .max();
    unpaid.stage = reached.unwrap_or(before).max(before);
    started || unpaid.stage != before
}

/// When to look at `cycle` again: `next`, or sooner for the next deadline of
/// its unpaid renewal or a notice not delivered yet.
pub(super) fn next_look(
    cycle: &SubscriptionCycleRow,
    next: Option<Duration>,
    now: DateTime<Utc>,
) -> Option<Duration> {
    let Some(unpaid) = active(cycle) else {
        return next;
    };
    let deadline = DelinquencyStage::ALL
        .into_iter()
        .map(DelinquencyStage::after)
        .chain(
            DelinquencyNotice::ALL
                .into_iter()
                .map(DelinquencyNotice::after),
        )
        .filter_map(|after| (unpaid.due_at + after - now).to_std().ok())
        .filter(|wait| !wait.is_zero())
        .min();
    let undelivered = (!due_notices(unpaid, now).is_empty()).then_some(RETRY_INTERVAL);
    [next, deadline, undelivered].into_iter().flatten().min()
}

/// The unpaid renewal of `cycle` while it holds the workspace back.
pub(super) fn active(cycle: &SubscriptionCycleRow) -> Option<&CycleDelinquency> {
    let unpaid = cycle.delinquency.as_ref()?;
    unpaid.ended.is_none().then_some(&unpaid.0)
}

/// Notices administrators should have by `now` and do not: the first, and the
/// latest whose day and stage came. One that a later notice overtook, as when
/// the failure was confirmed late, is skipped.
fn due_notices(unpaid: &CycleDelinquency, now: DateTime<Utc>) -> Vec<DelinquencyNotice> {
    let latest = DelinquencyNotice::ALL
        .into_iter()
        .filter(|notice| {
            unpaid.stage < DelinquencyStage::Review
                && notice.stage() <= unpaid.stage
                && unpaid.due_at + notice.after() <= now
        })
        .max();
    let sent = |notice: &DelinquencyNotice| {
        let mut deliveries = unpaid.notices.iter();
        deliveries.any(|delivery| delivery.notice == *notice && delivery.sent_at.is_some())
    };
    let mut due = vec![DelinquencyNotice::Failed];
    due.extend(latest.filter(|latest| *latest != DelinquencyNotice::Failed));
    due.retain(|notice| !sent(notice));
    due
}

/// Takes the notices of `cycle` that are due and that no other pass is sending,
/// each with the administrators who already have it.
pub(super) fn claim_notices(
    cycle: &mut SubscriptionCycleRow,
    now: DateTime<Utc>,
) -> Vec<NoticeDelivery> {
    let Some(due) = active(cycle).map(|unpaid| due_notices(unpaid, now)) else {
        return Vec::new();
    };
    let Some(unpaid) = &mut cycle.delinquency else {
        return Vec::new();
    };
    let mut claimed = Vec::new();
    for notice in due {
        let known = unpaid.notices.iter().position(|d| d.notice == notice);
        let index = known.unwrap_or(unpaid.notices.len());
        if known.is_none() {
            unpaid.notices.push(NoticeDelivery {
                notice,
                claimed_at: now - NOTICE_LEASE,
                accepted_by: Vec::new(),
                sent_at: None,
            });
        }
        let delivery = &mut unpaid.notices[index];
        if delivery.claimed_at + NOTICE_LEASE <= now {
            delivery.claimed_at = now;
            claimed.push(delivery.clone());
        }
    }
    claimed
}

/// The cycle of `row` whose invoice the workspace is shown: the latest, or the
/// oldest it still owes while an unpaid renewal holds it back. A running cycle
/// has no invoice, so the latest is normally the previous one's; a closed
/// subscription's last cycle also bills its excess.
pub(super) fn invoiced(row: &SubscriptionStatusRow) -> Option<&SubscriptionCycleRow> {
    let charged = |cycle: &&SubscriptionCycleRow| {
        let invoice = cycle.invoice.as_ref();
        invoice.is_some_and(|invoice| !invoice.subtotal.is_zero())
    };
    row.owed
        .as_deref()
        .filter(|_| row.delinquency.is_some())
        .or_else(|| row.cycle().filter(charged))
        .or_else(|| row.cycles.get(1))
}

/// The failed renewal the workspace of `row` must resolve, or the latest one it
/// paid; `None` without either.
pub(super) fn delinquency(row: &SubscriptionStatusRow) -> Option<SubscriptionDelinquency> {
    if let Some(unpaid) = &row.delinquency {
        return Some(unpaid.view());
    }
    row.cycles
        .iter()
        .filter_map(|cycle| Some(cycle.delinquency.as_ref()?.view()))
        .find(|view| view.settled_at.is_some())
}

#[cfg(test)]
mod tests {
    use sqlx::types::Json;
    use wyrd_spec::subscription::{CycleUsage, InvoiceLineKind};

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
            delinquency: None,
        }
    }

    /// Records `excess` bytes beyond the allowance as measured when the cycle's
    /// invoice is due.
    fn measure(cycle: &mut SubscriptionCycleRow, excess: u64, complete: bool) {
        let at = cycle.ends_at + RECONCILIATION_WINDOW;
        measure_at(cycle, excess, complete, at);
    }

    /// Records `excess` bytes beyond the allowance as measured `at`.
    fn measure_at(
        cycle: &mut SubscriptionCycleRow,
        excess: u64,
        complete: bool,
        at: DateTime<Utc>,
    ) {
        cycle.usage = Some(Json(CycleUsage {
            accepted_bytes: vec![25 * GIB + excess],
            complete,
            measured_at: at,
        }));
    }

    /// Each credit's amount and whether it returns a prior-period line.
    fn credited(cycle: &SubscriptionCycleRow) -> Vec<(&str, bool)> {
        let credits = cycle.credits.iter().map(|c| &c.credit);
        credits
            .map(|credit| (credit.amount.as_str(), credit.prior_period))
            .collect()
    }

    /// The noticed shortfall's amount and first date.
    fn noticed(cycle: &SubscriptionCycleRow) -> Option<(String, DateTime<Utc>)> {
        undercharge(cycle).map(|short| (short.amount.as_str().to_owned(), short.noticed_at))
    }

    /// A workspace in `cycle`, read `at`.
    fn row(cycle: SubscriptionCycleRow, at: DateTime<Utc>) -> SubscriptionStatusRow {
        SubscriptionStatusRow {
            policy_revision: Uuid::nil(),
            read_at: at,
            resources: Json::default(),
            operator_resources: Json::default(),
            pending: None,
            cycles: Json(vec![cycle]),
            owed: None,
            delinquency: None,
            members: 1,
            standalone_bytes: None,
        }
    }

    /// `plan` costing `fee` in `currency`.
    fn priced(name: &str, fee: &str, currency: &str) -> SubscriptionPlan {
        let mut plan = json!(individual());
        plan["name"] = json!(name);
        plan["pricing"]["base_fee"] = json!(fee);
        plan["pricing"]["currency"] = json!(currency);
        serde_json::from_value(plan).expect("plan decodes")
    }

    /// An upgrade is priced from the instant its quote stops being payable, and
    /// none is offered that would start past its cycle; a change that waits for
    /// renewal keeps the renewal's date.
    ///
    /// # Panics
    /// Panics when the price and the deadline use different instants, an upgrade
    /// is sold for no remaining time, or a downgrade moves.
    #[test]
    fn an_upgrade_is_priced_from_the_deadline_of_its_quote() {
        let quoted =
            |target: &SubscriptionPlan, at| quote(&row(cycle(0), at), target, at).expect("prices");
        let (team, lower) = (priced("team", "49", "USD"), priced("small", "5", "USD"));
        let half = quoted(&team, hour(360) - QUOTE_LIFETIME).expect("offered");
        assert_eq!(half.expires_at, Some(hour(360)));
        assert_eq!(half.amount_due.as_str(), "17");
        assert_eq!(quoted(&team, hour(720) - QUOTE_LIFETIME), None);
        let waits = quoted(&lower, hour(360)).expect("offered");
        assert_eq!(waits.expires_at, Some(hour(720)));
    }

    /// A catalog that moved to another currency sells a running subscription no
    /// other paid plan, because no invoice could hold both; the workspace can
    /// still cancel, and once free start in the new one.
    ///
    /// # Panics
    /// Panics when amounts of two currencies could be combined.
    #[test]
    fn a_plan_in_another_currency_waits_for_a_new_subscription() {
        let at = hour(360);
        let change = |cycle: &SubscriptionCycleRow, target: &SubscriptionPlan| {
            let quote = quote(&row(cycle.clone(), at), target, at).expect("prices");
            quote.map(|quote| quote.change)
        };
        let free = priced("free", "0", "EUR");
        let mut running = cycle(0);
        for fee in ["49", "5"] {
            assert_eq!(change(&running, &priced("other", fee, "EUR")), None);
        }
        assert_eq!(change(&running, &free), Some(SubscriptionChange::Cancel));
        running.segments[0].plan = priced("free", "0", "USD");
        let start = change(&running, &priced("team", "49", "EUR"));
        assert_eq!(start, Some(SubscriptionChange::Start));

        // A closed subscription's shortfall never reaches an invoice in the
        // currency of the one that followed it.
        let (mut closed, mut next) = (cycle(0), cycle(1));
        next.segments[0].plan = priced("team", "49", "EUR");
        next.segments[0].receipt = refused(744).0.invoice.and_then(|i| i.receipt.clone());
        measure(&mut closed, 0, true);
        settle(&mut closed, None, Some(&next), true, hour(744)).expect("settles");
        measure(&mut closed, GIB, true);
        settle(&mut closed, None, Some(&next), true, hour(800)).expect("settles");
        assert_eq!(noticed(&closed), None);
    }

    /// Usage measured before late rows had their day is never billed. The
    /// invoice briefly waits for a new measurement, then leaves the excess out
    /// and says so; what was measured is still shown.
    ///
    /// # Panics
    /// Panics when an old measurement is invoiced, or lost.
    #[test]
    fn an_invoice_never_bills_an_older_measurement() {
        let (mut closed, next) = (cycle(0), cycle(1));
        measure_at(
            &mut closed,
            36 * GIB,
            true,
            hour(744) - TimeDelta::minutes(1),
        );
        let again = settle(&mut closed, None, Some(&next), false, hour(744)).expect("settles");
        assert_eq!((again, &closed.invoice), (Some(RETRY_INTERVAL), &None));

        let mut measured = closed.clone();
        measure_at(&mut measured, 2 * GIB, true, hour(744));
        settle(&mut measured, None, Some(&next), false, hour(744)).expect("settles");
        let full = [
            (InvoiceLineKind::Renewal, "15"),
            (InvoiceLineKind::Excess, "2"),
        ];
        assert_eq!(amounts(&measured), full);

        let late = hour(744) + CLOSING_INTERVAL;
        settle(&mut closed, None, Some(&next), false, late).expect("settles");
        assert_eq!(amounts(&closed), [(InvoiceLineKind::Renewal, "15")]);
        assert!(closed.invoice.as_ref().is_some_and(|i| i.excess_withheld));
        settle(&mut closed, None, Some(&next), false, hour(800)).expect("settles");
        assert_eq!(noticed(&closed), None, "nor noticed");
        let kept = closed.usage.as_ref().map(|usage| usage.accepted_bytes[0]);
        assert_eq!(kept, Some(61 * GIB), "still shown");
    }

    /// A noticed shortfall is proven again when the next invoice is issued: it
    /// adds what is still short and never more than was noticed. Nothing is
    /// added for one that was reversed, or that could not be measured then.
    ///
    /// # Panics
    /// Panics when an amount the workspace no longer provably owes is billed.
    #[test]
    fn a_noticed_shortfall_is_proven_again_before_it_is_billed() {
        let renewal = (InvoiceLineKind::Renewal, "15");
        let prior = |amount| (InvoiceLineKind::PriorPeriod, amount);
        for (finally, expected) in [
            (Some((0, true)), vec![renewal]),
            (Some((GIB, true)), vec![renewal, prior("1")]),
            (Some((9 * GIB, true)), vec![renewal, prior("2")]),
            (Some((2 * GIB, false)), vec![renewal]),
            (None, vec![renewal]),
        ] {
            let (mut closed, mut next, last) = (cycle(0), cycle(1), cycle(2));
            measure(&mut closed, 0, true);
            settle(&mut closed, None, Some(&next), false, hour(744)).expect("settles");
            measure(&mut closed, 2 * GIB, true);
            settle(&mut closed, None, Some(&next), false, hour(800)).expect("settles");
            assert_eq!(noticed(&closed), Some(("2".to_owned(), hour(800))));
            let again = settle(&mut closed, None, Some(&next), false, hour(1463));
            assert_eq!(
                again.expect("settles"),
                Some(RETRY_INTERVAL),
                "asked again with the next invoice"
            );

            measure(&mut next, 0, true);
            let mut due = hour(1464);
            settle(&mut next, Some(&closed), Some(&last), false, due).expect("settles");
            assert_eq!(next.invoice, None, "not proven yet");
            if let Some((excess, complete)) = finally {
                measure_at(&mut closed, excess, complete, due);
                settle(&mut closed, None, Some(&next), false, due).expect("settles");
            } else {
                due += CLOSING_INTERVAL;
            }
            settle(&mut next, Some(&closed), Some(&last), false, due).expect("settles");
            assert_eq!(amounts(&next), expected, "{finally:?}");
        }
    }

    /// However late the next invoice is issued, it adds only what a measurement
    /// taken then still proves, even once corrections of issued invoices ended.
    ///
    /// # Panics
    /// Panics when a reversed shortfall is billed, or a proven one lost.
    #[test]
    fn a_shortfall_is_proven_however_late_the_next_invoice_is() {
        let late = hour(1440) + CORRECTION_LIMIT + TimeDelta::days(1);
        for (excess, added) in [(0, None), (GIB, Some("1"))] {
            let (mut closed, mut next, last) = (cycle(0), cycle(1), cycle(2));
            measure(&mut closed, 0, true);
            settle(&mut closed, None, Some(&next), false, hour(744)).expect("settles");
            measure(&mut closed, 2 * GIB, true);
            settle(&mut closed, None, Some(&next), false, hour(800)).expect("settles");
            assert_eq!(noticed(&closed), Some(("2".to_owned(), hour(800))));

            measure_at(&mut closed, excess, true, late);
            settle(&mut closed, None, Some(&next), false, late).expect("settles");
            measure_at(&mut next, 0, true, late);
            settle(&mut next, Some(&closed), Some(&last), false, late).expect("settles");
            let expected: Vec<_> = std::iter::once((InvoiceLineKind::Renewal, "15"))
                .chain(added.map(|amount| (InvoiceLineKind::PriorPeriod, amount)))
                .collect();
            assert_eq!(amounts(&next), expected);
        }
    }

    /// A plan sold again under its old name at another rate, after an upgrade in
    /// between, makes a charge of its own: too much at the first rate is credited
    /// while too little at the second is noticed, each in full.
    ///
    /// # Panics
    /// Panics when the shared name makes the two rates correct each other.
    #[test]
    fn charges_of_one_plan_name_at_two_rates_are_corrected_apart() {
        let (mut closed, next) = (cycle(0), cycle(1));
        for (at, name, fee, rate) in [(240, "team", "49", "3"), (480, "individual", "99", "2")] {
            let mut plan = priced(name, fee, "USD");
            let ingress = plan.pricing.bifrost_ingress.as_mut().expect("priced");
            ingress.overage.amount = rate.parse().expect("a decimal");
            closed.segments.push(CycleSegment {
                operation_id: None,
                effective_at: hour(at),
                plan,
                base_amount: "1".parse().expect("a decimal"),
                added_bytes: 10 * GIB,
                receipt: None,
            });
        }
        let consume = |cycle: &mut SubscriptionCycleRow, first: u64, last: u64| {
            measure(cycle, 0, true);
            let usage = cycle.usage.as_mut().expect("measured");
            usage.accepted_bytes = vec![(25 + first) * GIB, 10 * GIB, (10 + last) * GIB];
        };
        consume(&mut closed, 5, 4);
        settle(&mut closed, None, Some(&next), false, hour(744)).expect("settles");
        let billed = [
            (InvoiceLineKind::Renewal, "15"),
            (InvoiceLineKind::Excess, "5"),
            (InvoiceLineKind::Excess, "8"),
        ];
        assert_eq!(amounts(&closed), billed);
        // As the next pass reads it back.
        let stored = json!(closed.invoice);
        closed.invoice = serde_json::from_value(stored).expect("the invoice decodes");

        consume(&mut closed, 3, 6);
        settle(&mut closed, None, Some(&next), false, hour(800)).expect("settles");
        assert_eq!(credited(&closed), [("2", false)]);
        assert_eq!(noticed(&closed), Some(("4".to_owned(), hour(800))));
    }

    /// Whatever instant a request claims it was quoted at, the upgrade it buys
    /// starts no earlier than the request and never before the terms it is
    /// priced against, so it covers no usage already accepted.
    ///
    /// # Panics
    /// Panics when a claimed instant is accepted that starts one in the past or
    /// before the running terms.
    #[test]
    fn a_claimed_quote_instant_never_starts_an_upgrade_in_the_past() {
        let now = hour(360);
        let team = priced("team", "49", "USD");
        let starts = |running: SubscriptionCycleRow, minutes| {
            let quoted_at = now + TimeDelta::minutes(minutes);
            accepted_quote(&row(running, now), &team, quoted_at)
                .expect("prices")
                .map(|quote| quote.expires_at.expect("an upgrade expires"))
        };
        assert_eq!(starts(cycle(0), -16), None);
        assert_eq!(starts(cycle(0), -15), Some(now));
        assert_eq!(starts(cycle(0), 1), None);
        let mut upgraded = cycle(0);
        upgraded.segments[0].effective_at = now + TimeDelta::minutes(10);
        assert_eq!(starts(upgraded.clone(), -6), None);
        assert_eq!(starts(upgraded, -5), Some(now + TimeDelta::minutes(10)));
    }

    /// An upgrade learned of late covers the excess already billed and makes the
    /// renewal cost more. The excess is credited in full and the renewal's
    /// shortfall noticed in full: neither is netted against the other, now or on
    /// the next invoice.
    ///
    /// # Panics
    /// Panics when one charge hides, shrinks or repeats the correction of
    /// another.
    #[test]
    fn a_credit_and_a_shortfall_of_different_lines_never_net() {
        let (mut closed, mut next, last) = (cycle(0), cycle(1), cycle(2));
        measure(&mut closed, 36 * GIB, true);
        settle(&mut closed, None, Some(&next), false, hour(744)).expect("settles");
        next.segments[0].plan = priced("team", "49", "USD");
        next.segments[0].base_amount = "49".parse().expect("a decimal");
        measure_at(&mut closed, 0, true, hour(1464));
        for at in [800, 900, 1464] {
            settle(&mut closed, None, Some(&next), false, hour(at)).expect("settles");
            assert_eq!(credited(&closed), [("36", false)]);
            assert_eq!(noticed(&closed), Some(("34".to_owned(), hour(800))));
        }
        measure(&mut next, 0, true);
        settle(&mut next, Some(&closed), Some(&last), false, hour(1464)).expect("settles");
        let added = [
            (InvoiceLineKind::Renewal, "15"),
            (InvoiceLineKind::PriorPeriod, "34"),
        ];
        assert_eq!(amounts(&next), added);
        // Excess found after that invoice is waived, not set against the $34.
        measure_at(&mut closed, 5 * GIB, true, hour(1500));
        settle(&mut closed, None, Some(&next), false, hour(1500)).expect("settles");
        settle(&mut next, Some(&closed), Some(&last), false, hour(1500)).expect("settles");
        assert_eq!(credited(&closed), [("36", false)]);
        assert_eq!(credited(&next), []);
        // Nor does it keep the $34 once the renewal costs $15 after all.
        next.segments[0].plan = individual();
        next.segments[0].base_amount = "15".parse().expect("a decimal");
        for _ in 0..2 {
            settle(&mut next, Some(&closed), Some(&last), false, hour(1600)).expect("settles");
        }
        assert_eq!(credited(&next), [("34", true)]);
    }

    /// The issued invoice's line amounts.
    fn amounts(cycle: &SubscriptionCycleRow) -> Vec<(InvoiceLineKind, &str)> {
        cycle
            .invoice
            .iter()
            .flat_map(|invoice| &invoice.lines)
            .map(|line| (line.charge.kind(), line.amount.as_str()))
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
        settle(&mut closed, None, Some(&next), false, hour(743)).expect("settles");
        assert_eq!(closed.invoice, None, "late usage can still arrive");
        settle(&mut closed, None, Some(&next), false, hour(744)).expect("settles");
        let billed = [
            (InvoiceLineKind::Renewal, "15"),
            (InvoiceLineKind::Excess, "0.59"),
        ];
        assert_eq!(amounts(&closed), billed);
        let issued = closed.invoice.clone();
        assert_eq!(issued.as_ref().map(|i| i.subtotal.as_str()), Some("15.59"));

        measure(&mut closed, 0, true);
        for _ in 0..2 {
            settle(&mut closed, None, Some(&next), false, hour(800)).expect("settles");
        }
        assert_eq!(credited(&closed), [("0.59", false)], "once and in full");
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
        settle(&mut closed, None, Some(&next), false, hour(744)).expect("settles");
        assert_eq!(amounts(&closed), [(InvoiceLineKind::Renewal, "15")]);
        assert!(closed.invoice.as_ref().is_some_and(|i| i.excess_withheld));

        measure(&mut closed, 2 * GIB, true);
        for at in [800, 900] {
            settle(&mut closed, None, Some(&next), false, hour(at)).expect("settles");
            assert_eq!(noticed(&closed), Some(("2".to_owned(), hour(800))));
        }
        // Found once the next invoice's own cycle ended: too late to notice.
        measure_at(&mut closed, 9 * GIB, true, hour(1464));
        settle(&mut closed, None, Some(&next), false, hour(1464)).expect("settles");

        measure(&mut next, 0, true);
        settle(&mut next, Some(&closed), Some(&last), false, hour(1464)).expect("settles");
        let billed = [
            (InvoiceLineKind::Renewal, "15"),
            (InvoiceLineKind::PriorPeriod, "2"),
        ];
        assert_eq!(amounts(&next), billed);

        settle(&mut closed, None, Some(&next), false, hour(1500)).expect("settles");
        assert!(closed.credits.is_empty(), "nothing was overcharged");
        settle(&mut next, Some(&closed), Some(&last), false, hour(1500)).expect("settles");
        assert_eq!(amounts(&next), billed, "later shortfalls are waived");
        assert_eq!(next.undercharge, None);
        // A reversal now returns what the next invoice added, and no more.
        measure(&mut closed, 0, true);
        settle(&mut closed, None, Some(&next), false, hour(1600)).expect("settles");
        assert!(closed.credits.is_empty(), "its own invoice never had it");
        for _ in 0..2 {
            settle(&mut next, Some(&closed), Some(&last), false, hour(1600)).expect("settles");
        }
        assert_eq!(credited(&next), [("2", true)], "where it was charged");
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
        settle(&mut closed, None, Some(&next), false, hour(744)).expect("settles");
        measure(&mut next, 0, true);
        settle(&mut next, Some(&closed), Some(&last), false, hour(1464)).expect("settles");
        let accepted = |paid_at| {
            Some(BillingReceipt {
                provider_reference: "in_1".to_owned(),
                tax: None,
                total: None,
                paid_at,
                failed_at: None,
            })
        };
        let years = hour(2 * 365 * 24);
        for (at, excess) in [(hour(1500), 2 * GIB), (years, 0)] {
            measure(&mut closed, excess, true);
            closed.invoice.as_mut().expect("issued").receipt = accepted(None);
            let again = settle(&mut closed, None, Some(&next), false, at).expect("settles");
            assert_eq!(again, Some(PAYMENT_INTERVAL), "still unpaid");
        }
        closed.invoice.as_mut().expect("issued").receipt = accepted(Some(years));
        let done = settle(&mut closed, None, Some(&next), false, years).expect("settles");
        assert_eq!(done, None, "paid, and nothing left to correct");
        assert!(closed.credits.is_empty(), "expired usage is no overcharge");
    }

    /// `closed` with its renewal invoice issued and refused at the authority
    /// `failed` hours after the first cycle began, and the cycle it renewed into.
    fn refused(failed: i64) -> (SubscriptionCycleRow, SubscriptionCycleRow) {
        let (mut closed, next) = (cycle(0), cycle(1));
        measure(&mut closed, 0, true);
        settle(&mut closed, None, Some(&next), false, hour(744)).expect("settles");
        closed.invoice.as_mut().expect("issued").receipt = Some(BillingReceipt {
            provider_reference: "in_1".to_owned(),
            tax: None,
            total: None,
            paid_at: None,
            failed_at: Some(hour(failed)),
        });
        (closed, next)
    }

    /// How far the unpaid renewal of `cycle` has gone.
    fn stage(cycle: &SubscriptionCycleRow) -> Option<DelinquencyStage> {
        active(cycle).map(|unpaid| unpaid.stage)
    }

    /// The unpaid clock starts only on a confirmed failure and counts from the
    /// original due time however late that is learned. Restriction and closure
    /// each need an answer asked for after their deadline, so an outage delays
    /// them; a repeat changes nothing, and only the operator's review follows by
    /// time alone.
    ///
    /// # Panics
    /// Panics when a stage comes early, without an answer, or twice.
    #[test]
    fn a_failed_renewal_moves_only_on_a_fresh_answer() {
        use DelinquencyStage::{Closed, Grace, Restricted, Review};
        let day = |days: i64| hour(744 + days * 24);
        let (mut closed, _) = refused(744 + 9 * 24);
        let failed = closed.invoice.as_mut().expect("issued").receipt.as_mut();
        let refused_at = failed.expect("answered").failed_at.take();
        assert!(!follow(&mut closed, Some(day(9)), false, day(9)));
        assert_eq!(stage(&closed), None, "unpaid is not failed");
        let answer = closed.invoice.as_mut().expect("issued").receipt.as_mut();
        answer.expect("answered").failed_at = refused_at;
        assert!(!follow(&mut closed, None, false, day(9)), "nobody answered");
        assert!(
            !follow(&mut closed, Some(day(9)), true, day(9)),
            "another runs"
        );
        assert!(follow(&mut closed, Some(day(9)), false, day(9)));
        assert_eq!(active(&closed).expect("unpaid").due_at, day(0));

        let hours = TimeDelta::hours(1);
        for (asked, now, expected) in [
            (Some(day(9)), day(9), Grace),
            (None, day(20), Grace),
            (Some(day(14) - hours), day(14) + hours, Grace),
            (Some(day(14)), day(14), Restricted),
            (Some(day(14)), day(14), Restricted),
            (None, day(31), Restricted),
            (Some(day(30)), day(31), Closed),
            (None, day(90) - hours, Closed),
            (None, day(90), Review),
        ] {
            let before = stage(&closed);
            let moved = follow(&mut closed, asked, false, now);
            assert_eq!(stage(&closed), Some(expected), "{asked:?} at {now}");
            assert_eq!(moved, before != Some(expected), "{asked:?} at {now}");
        }
        assert_eq!(active(&closed).expect("unpaid").due_at, day(0));
    }

    /// Payment before closure ends the clock for good; after closure it settles
    /// the invoice and nothing else, because only a new subscription reopens the
    /// workspace. Excess left unpaid by a workspace that did not renew starts no
    /// clock at all.
    ///
    /// # Panics
    /// Panics when a payment reopens a closed subscription or fails to end an
    /// open one, or a clock starts without a renewal.
    #[test]
    fn payment_ends_an_unpaid_renewal_only_before_closure() {
        let day = |days: i64| hour(744 + days * 24);
        for (reached, ends) in [(20, true), (40, false)] {
            let (mut closed, _) = refused(744);
            follow(&mut closed, Some(day(reached)), false, day(reached));
            let answer = closed.invoice.as_mut().expect("issued").receipt.as_mut();
            answer.expect("answered").paid_at = Some(day(reached));
            let later = day(reached + 1);
            assert_eq!(follow(&mut closed, Some(later), false, later), ends);
            assert_eq!(stage(&closed).is_none(), ends, "paid on day {reached}");
            assert!(!follow(&mut closed, Some(later), false, later), "once");
        }
        let (mut closed, _) = refused(744);
        closed.invoice.as_mut().expect("issued").lines.remove(0);
        assert!(!follow(&mut closed, Some(day(1)), false, day(1)));
    }

    /// Each notice is taken by one pass and never again once delivered. A
    /// failure learned on day 8 sends the first notice and the day 7 reminder;
    /// what a later notice overtook is skipped, and closure's own notices need
    /// closure.
    ///
    /// # Panics
    /// Panics when a notice is repeated, missing or early.
    #[test]
    fn a_notice_is_taken_once_until_it_is_delivered() {
        use DelinquencyNotice::{Closed, Failed, LastDay, LastWeek, Restricted, Week};
        let day = |days: i64| hour(744 + days * 24);
        let taken = |cycle: &mut SubscriptionCycleRow, now| -> Vec<_> {
            let claimed = claim_notices(cycle, now).into_iter();
            claimed.map(|delivery| delivery.notice).collect()
        };
        let deliver = |cycle: &mut SubscriptionCycleRow, now| {
            let unpaid = cycle.delinquency.as_mut().expect("unpaid");
            for delivery in &mut unpaid.notices {
                delivery.sent_at.get_or_insert(now);
            }
        };
        let (mut closed, _) = refused(744);
        follow(&mut closed, Some(day(8)), false, day(8));
        assert_eq!(taken(&mut closed, day(8)), [Failed, Week]);
        assert_eq!(taken(&mut closed, day(8)), [], "another pass is sending");
        let retry = day(8) + NOTICE_LEASE;
        assert_eq!(taken(&mut closed, retry), [Failed, Week], "not delivered");
        deliver(&mut closed, retry);
        for (at, expected) in [
            (9, vec![]),
            (13, vec![LastDay]),
            (14, vec![Restricted]),
            (29, vec![]),
            (30, vec![Closed]),
            (83, vec![LastWeek]),
            (90, vec![]),
        ] {
            follow(&mut closed, Some(day(at)), false, day(at));
            assert_eq!(taken(&mut closed, day(at)), expected, "day {at}");
            deliver(&mut closed, day(at));
            assert_eq!(taken(&mut closed, day(at)), [], "day {at} again");
        }
    }

    /// A restricted workspace's ended cycle waits for payment or closure. Once
    /// closed it still bills its own excess, never a renewal, not even when a
    /// new subscription, paid at its own checkout, follows it.
    ///
    /// # Panics
    /// Panics when a cycle that was not renewed is charged for the next one.
    #[test]
    fn a_closed_subscription_bills_its_last_excess_and_no_renewal() {
        let (mut last, mut started) = (cycle(0), cycle(1));
        measure(&mut last, GIB, true);
        settle(&mut last, None, None, false, hour(800)).expect("settles");
        assert_eq!(last.invoice, None, "it may still renew");
        started.segments[0].receipt = refused(744)
            .0
            .invoice
            .and_then(|invoice| invoice.receipt.clone());
        for next in [None, Some(&started)] {
            let mut last = last.clone();
            settle(&mut last, None, next, true, hour(800)).expect("settles");
            assert_eq!(amounts(&last), [(InvoiceLineKind::Excess, "1")]);
        }
    }

    /// The invoice shown is the latest that charged for anything: a closed
    /// subscription's last excess, but never its last invoice for nothing. An
    /// older one still owed comes first only while an unpaid renewal holds the
    /// workspace back.
    ///
    /// # Panics
    /// Panics when a paid or empty invoice hides the one to show.
    #[test]
    fn an_unpaid_workspace_is_shown_what_it_owes_before_its_latest_invoice() {
        let (mut renewal, running) = refused(744);
        follow(&mut renewal, Some(hour(744)), false, hour(744));
        let shown = |last: &SubscriptionCycleRow, owed: Option<&SubscriptionCycleRow>, held| {
            let mut row = row(last.clone(), hour(1600));
            row.cycles.push(renewal.clone());
            row.owed = owed.cloned().map(Json);
            row.delinquency = renewal.delinquency.clone().filter(|_| held);
            invoiced(&row).map(|cycle| cycle.starts_at)
        };
        let closed = |excess| {
            let mut last = running.clone();
            measure(&mut last, excess, true);
            settle(&mut last, None, None, true, hour(1600)).expect("settles");
            last
        };
        let (previous, latest) = (Some(renewal.starts_at), Some(running.starts_at));
        let older = cycle(-5);
        let oldest = Some(older.starts_at);
        assert_eq!(shown(&running, None, true), previous, "still running");
        assert_eq!(shown(&closed(GIB), None, true), latest, "its last excess");
        assert_eq!(shown(&closed(0), None, true), previous, "nothing charged");
        assert_eq!(shown(&closed(GIB), Some(&older), true), oldest);
        assert_eq!(shown(&running, Some(&older), false), previous, "not held");
    }
}
