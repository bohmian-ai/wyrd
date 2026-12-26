//! What a subscription cycle costs.
//!
//! The one calculation behind a plan's quote, a cycle's running total, its
//! invoice and the operator's view, and behind the ingress line of a calendar
//! usage estimate. Amounts stay exact until a line is invoiced, so the split of
//! the bytes into deliveries, reports or statements never changes a charge.

use std::num::NonZeroU128;

use chrono::{DateTime, Utc};
use wyrd_spec::accounting::Decimal;
use wyrd_spec::subscription::{CycleSegment, IssuedCharge, IssuedLine, SubscriptionPlan};
use wyrd_spec::tenant_policy::ByteRate;

use crate::pricing::GatewayCost;

/// The exact price of `bytes` beyond an allowance at `rate`.
#[must_use]
pub fn ingress_overage(bytes: u64, rate: &ByteRate) -> GatewayCost {
    GatewayCost::from(u128::from(bytes)).mul_div(
        &GatewayCost::from_decimal(&rate.amount),
        NonZeroU128::from(rate.per_bytes),
    )
}

/// What moving from `current` to `target` at `at` costs now and adds to the
/// allowance of the cycle `[from, to)`: the difference in price, rounded as an
/// invoice line, and in included bytes, each for the part of the cycle that
/// remains. A target that costs or includes less adds nothing.
#[must_use]
pub fn prorate(
    current: &SubscriptionPlan,
    target: &SubscriptionPlan,
    (from, to): (DateTime<Utc>, DateTime<Utc>),
    at: DateTime<Utc>,
) -> (Decimal, u64) {
    let micros = |span: chrono::TimeDelta| {
        span.num_microseconds()
            .and_then(|micros| u128::try_from(micros).ok())
            .unwrap_or(0)
    };
    let cycle = NonZeroU128::new(micros(to - from)).unwrap_or(NonZeroU128::MIN);
    let remaining = micros(to - at).min(cycle.get());
    let price = GatewayCost::from_decimal(&target.pricing.base_fee)
        .saturating_sub(&GatewayCost::from_decimal(&current.pricing.base_fee))
        .mul_div(&GatewayCost::from(remaining), cycle)
        .to_invoice_decimal(&target.pricing.currency);
    let gained = target
        .included_bytes()
        .saturating_sub(current.included_bytes());
    // At most `gained`, so it always fits.
    let bytes = u64::try_from(u128::from(gained) * remaining / cycle).unwrap_or(gained);
    (price, bytes)
}

/// Excess bytes accepted at one rate.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RatedExcess<'a> {
    /// First plan at the rate, which prices the excess.
    plan: &'a SubscriptionPlan,
    /// Names of every plan whose excess is included, in the order they applied.
    plans: Vec<&'a str>,
    /// Bytes beyond the allowance.
    bytes: u64,
}

impl RatedExcess<'_> {
    /// The exact price of the excess.
    fn cost(&self) -> GatewayCost {
        self.plan
            .pricing
            .bifrost_ingress
            .as_ref()
            .map_or_else(GatewayCost::zero, |ingress| {
                ingress_overage(self.bytes, &ingress.overage)
            })
    }
}

/// One cycle's allowance and charges, from its segments and the bytes accepted
/// in each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleCharges<'a> {
    /// Included bytes left at the end of the last segment.
    remaining: u64,
    /// Excess at each distinct rate, in the order the rates applied.
    excess: Vec<RatedExcess<'a>>,
}

impl<'a> CycleCharges<'a> {
    /// Applies `accepted`, the bytes accepted in each of `segments`, in order.
    ///
    /// A segment's allowance is what it added and what earlier ones left
    /// unused. Bytes beyond it are excess at that segment's rate, and a later
    /// addition never pays for them. `None` when the bytes were measured for
    /// other segments.
    #[must_use]
    pub fn new(segments: &'a [CycleSegment], accepted: &[u64]) -> Option<Self> {
        if segments.len() != accepted.len() {
            return None;
        }
        let mut charges = Self {
            remaining: 0,
            excess: Vec::new(),
        };
        for (segment, used) in segments.iter().zip(accepted) {
            let allowance = charges.remaining.saturating_add(segment.added_bytes);
            charges.remaining = allowance.saturating_sub(*used);
            let bytes = used.saturating_sub(allowance);
            if bytes == 0 {
                continue;
            }
            let rate = |plan: &SubscriptionPlan| {
                plan.pricing
                    .bifrost_ingress
                    .as_ref()
                    .map(|ingress| ingress.overage.clone())
            };
            match charges
                .excess
                .iter_mut()
                .find(|line| rate(line.plan) == rate(&segment.plan))
            {
                Some(line) => {
                    line.bytes += bytes;
                    if !line.plans.contains(&segment.plan.name.as_str()) {
                        line.plans.push(&segment.plan.name);
                    }
                }
                None => charges.excess.push(RatedExcess {
                    plan: &segment.plan,
                    plans: vec![&segment.plan.name],
                    bytes,
                }),
            }
        }
        Some(charges)
    }

    /// Included bytes not used.
    #[must_use]
    pub const fn remaining_bytes(&self) -> u64 {
        self.remaining
    }

    /// The exact price of every excess byte.
    #[must_use]
    pub fn excess(&self) -> GatewayCost {
        self.excess.iter().map(RatedExcess::cost).sum()
    }

    /// The excess of the cycle `[from, to)` as invoice lines, one per rate,
    /// each rounded once; a line that rounds to nothing is left out.
    #[must_use]
    pub fn invoice_lines(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<IssuedLine> {
        self.excess
            .iter()
            .filter_map(|excess| {
                let rate = excess
                    .plan
                    .pricing
                    .bifrost_ingress
                    .as_ref()?
                    .overage
                    .clone();
                let line = IssuedLine {
                    charge: IssuedCharge::Excess(rate),
                    from,
                    to,
                    plans: excess.plans.iter().map(ToString::to_string).collect(),
                    bytes: Some(excess.bytes),
                    amount: excess
                        .cost()
                        .to_invoice_decimal(&excess.plan.pricing.currency),
                };
                (!line.amount.is_zero()).then_some(line)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use serde_json::json;

    use super::*;

    /// One GiB.
    const GIB: u64 = 1 << 30;

    /// The approved example amounts, written independently of this code.
    const CASES: &str = include_str!("../fixtures/pricing-cases.csv");

    /// A USD plan charging `fee` a month with `included` GiB, then `rate` per GiB.
    fn plan(name: &str, fee: &str, included: u64, rate: &str) -> SubscriptionPlan {
        serde_json::from_value(json!({
            "name": name, "label": name,
            "pricing": { "currency": "USD", "base_fee": fee, "bifrost_ingress": {
                "included_bytes": included * GIB,
                "overage": { "amount": rate, "per_bytes": GIB } } },
            "resources": {}
        }))
        .expect("plan decodes")
    }

    /// The plan the examples call `fixture`.
    fn fixture(name: &str) -> Option<SubscriptionPlan> {
        Some(match name {
            "Free" => plan(name, "0", 5, "0"),
            "Individual" => plan(name, "15", 25, "1"),
            "Team" => plan(name, "49", 100, "1"),
            "Growth" => plan(name, "249", 500, "0.75"),
            _ => return None,
        })
    }

    /// The instant `days` into the thirty-day test cycle.
    fn day(days: i64) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH + TimeDelta::days(days)
    }

    /// `plan` from `at`, adding `base` and `bytes` to its cycle.
    fn segment(plan: &SubscriptionPlan, at: i64, base: &str, bytes: u64) -> CycleSegment {
        CycleSegment {
            operation_id: None,
            effective_at: day(at),
            plan: plan.clone(),
            base_amount: base.parse().expect("a decimal"),
            added_bytes: bytes,
            receipt: None,
        }
    }

    /// `plan` for a whole cycle.
    fn whole(plan: &SubscriptionPlan) -> CycleSegment {
        segment(
            plan,
            0,
            plan.pricing.base_fee.as_str(),
            plan.included_bytes(),
        )
    }

    /// The exact price of the cycle so far, before tax.
    fn total(segments: &[CycleSegment], accepted: &[u64]) -> String {
        let charges = CycleCharges::new(segments, accepted).expect("matching segments");
        segments
            .iter()
            .map(|segment| GatewayCost::from_decimal(&segment.base_amount))
            .chain([charges.excess()])
            .sum::<GatewayCost>()
            .to_decimal()
            .as_str()
            .to_owned()
    }

    /// Every ingress example of the approved list costs what it says, down to
    /// one byte. The storage rows belong to the calendar estimate and the
    /// midpoint row to the upgrade test.
    ///
    /// # Panics
    /// Panics when an amount differs or the list no longer holds the examples.
    #[test]
    fn approved_examples_cost_what_they_say() {
        let mut checked = 0;
        for line in CASES.lines().skip(1) {
            let cells: Vec<&str> = line.split(',').collect();
            let (Some(plan), Ok(bytes)) = (fixture(cells[1]), cells[2].parse::<u64>()) else {
                continue;
            };
            if cells[0] == "upgrade-midpoint" {
                continue;
            }
            assert_eq!(total(&[whole(&plan)], &[bytes]), cells[6], "{line}");
            checked += 1;
        }
        assert_eq!(checked, 15);
    }

    /// Halfway through, Individual to Team costs $17 and adds 37.5 GiB; the
    /// $5 already accrued stays and the addition never pays for it. Two more
    /// GiB leave 35.5 GiB and the listed $37. With a quarter left, Team to
    /// Growth costs $50 and adds 100 GiB, and only later excess is cheaper.
    /// Individual's and Team's excess share a rate, so one line names both.
    ///
    /// # Panics
    /// Panics when a price, allowance or total differs.
    #[test]
    fn upgrades_add_prospectively_and_keep_what_accrued() {
        let [individual, team, growth] =
            ["Individual", "Team", "Growth"].map(|name| fixture(name).expect("a fixture"));
        let cycle = (day(0), day(30));
        let (price, bytes) = prorate(&individual, &team, cycle, day(15));
        assert_eq!((price.as_str(), bytes), ("17", 75 * GIB / 2));
        let mut segments = vec![whole(&individual), segment(&team, 15, "17", bytes)];
        let listed = CASES
            .lines()
            .find(|line| line.starts_with("upgrade-midpoint"))
            .and_then(|line| line.split(',').nth(6))
            .expect("the midpoint example");
        for (later, remaining) in [(0, 75 * GIB / 2), (2 * GIB, 71 * GIB / 2)] {
            let accepted = [30 * GIB, later];
            let charges = CycleCharges::new(&segments, &accepted).expect("segments");
            assert_eq!(charges.excess().to_decimal().as_str(), "5");
            assert_eq!(charges.remaining_bytes(), remaining);
            assert_eq!(total(&segments, &accepted), listed);
        }
        // Unused bytes carry forward: 10 GiB used leaves 15 of 25.
        let charges = CycleCharges::new(&segments, &[10 * GIB, 0]).expect("segments");
        assert_eq!(charges.remaining_bytes(), 105 * GIB / 2);

        let (price, bytes) = prorate(&team, &growth, cycle, day(22) + TimeDelta::hours(12));
        assert_eq!((price.as_str(), bytes), ("50", 100 * GIB));
        segments.push(segment(&growth, 22, "50", bytes));
        let accepted = [30 * GIB, 75 * GIB / 2 + GIB, 100 * GIB + 2 * GIB];
        let lines = CycleCharges::new(&segments, &accepted)
            .expect("segments")
            .invoice_lines(day(0), day(30));
        let amounts: Vec<_> = lines
            .iter()
            .map(|line| (line.plans.join("+"), line.bytes, line.amount.as_str()))
            .collect();
        assert_eq!(
            amounts,
            [
                ("Individual+Team".to_owned(), Some(6 * GIB), "6"),
                ("Growth".to_owned(), Some(2 * GIB), "1.5")
            ],
            "one line per rate"
        );
    }

    /// A hundred 6 MiB deliveries beyond the allowance are one $0.59 line, not
    /// a hundred rounded pennies. Half a cent rounds up, less rounds down, and
    /// an unused cycle has no line.
    ///
    /// # Panics
    /// Panics when a line's amount differs.
    #[test]
    fn invoice_lines_round_the_aggregate_once_half_up() {
        let individual = fixture("Individual").expect("a fixture");
        let delivery = 6 * (1 << 20);
        for (excess, billed) in [
            (delivery * 100, Some("0.59")),
            (GIB / 200, None),
            (GIB / 200 + 1, Some("0.01")),
            (GIB / 8, Some("0.13")),
            (0, None),
        ] {
            let accepted = [individual.included_bytes() + excess];
            let segments = [whole(&individual)];
            let lines = CycleCharges::new(&segments, &accepted)
                .expect("segments")
                .invoice_lines(day(0), day(30));
            let amount = lines.first().map(|line| line.amount.as_str());
            assert_eq!(amount, billed, "{excess} bytes");
        }
    }
}
