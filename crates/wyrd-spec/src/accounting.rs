//! Shared accounting primitives: exact decimal amounts, UTC accounting
//! periods, and what an exhausted budget does.
//!
//! Gateway spending budgets and tenant resource budgets and pricing use these
//! one implementations, so an amount, a period, or an exhaustion action means
//! the same thing on every surface.

use std::str::FromStr;

use chrono::{DateTime, Datelike as _, Months, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};

/// Why a text value is not a [`Decimal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("must be a non-negative decimal")]
pub struct InvalidDecimal;

/// Non-negative decimal amount carried as canonical text.
///
/// The contract layer performs no arithmetic, so the value stays an exact
/// decimal string rather than a lossy float. Decoding normalizes redundant
/// leading integer zeros and trailing fractional zeros, so `01.50` and `1.5`
/// are the same amount and compare equal. Zero is a valid amount; a contract
/// that needs a positive amount refuses zero itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(transparent)]
pub struct Decimal(String);

impl Decimal {
    /// Builds a normalized non-negative decimal.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidDecimal`] when `value` is not `digits[.digits]` or
    /// exceeds 64 bytes.
    pub fn new(value: &str) -> Result<Self, InvalidDecimal> {
        if value.is_empty() || value.len() > 64 {
            return Err(InvalidDecimal);
        }
        let (integer, fraction) = value.split_once('.').unwrap_or((value, ""));
        let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
        if integer.is_empty() || !digits(integer) || !digits(fraction) {
            return Err(InvalidDecimal);
        }
        if value.contains('.') && fraction.is_empty() {
            return Err(InvalidDecimal);
        }
        let integer = integer.trim_start_matches('0');
        let fraction = fraction.trim_end_matches('0');
        let integer = if integer.is_empty() { "0" } else { integer };
        Ok(Self(if fraction.is_empty() {
            integer.to_owned()
        } else {
            format!("{integer}.{fraction}")
        }))
    }

    /// True when the amount is exactly zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.0 == "0"
    }

    /// Digits after the decimal point; none for a whole amount.
    #[must_use]
    pub fn fraction_digits(&self) -> usize {
        self.0
            .split_once('.')
            .map_or(0, |(_, fraction)| fraction.len())
    }

    /// Borrows the normalized decimal text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Decimal {
    type Err = InvalidDecimal;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

impl<'de> Deserialize<'de> for Decimal {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(&value).map_err(serde::de::Error::custom)
    }
}

/// UTC calendar accounting period of a budget or measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AccountingPeriod {
    /// One UTC calendar day.
    CalendarDayUtc,
    /// One UTC calendar month.
    CalendarMonthUtc,
}

impl AccountingPeriod {
    /// The period containing `at`, as `[start, end)` UTC boundaries.
    ///
    /// Gateway budgets and the background tenant budget measurement both
    /// window their usage by it. `None` only past chrono's calendar range.
    #[must_use]
    pub fn bounds(self, at: DateTime<Utc>) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let day = at.date_naive();
        let (start, end) = match self {
            Self::CalendarDayUtc => (day, day.succ_opt()?),
            Self::CalendarMonthUtc => {
                let first = NaiveDate::from_ymd_opt(day.year(), day.month(), 1)?;
                (first, first.checked_add_months(Months::new(1))?)
            }
        };
        Some((
            start.and_hms_opt(0, 0, 0)?.and_utc(),
            end.and_hms_opt(0, 0, 0)?.and_utc(),
        ))
    }
}

/// What admission does once a budget's measured use reaches its limit.
///
/// Budgets are optional; an omitted action tracks and reports without
/// refusing. Only an explicit `reject` refuses new covered work, and
/// work already accepted always finishes.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum BudgetExhaustionAction {
    /// Admit the work and report the exhausted budget.
    #[default]
    AllowAndReport,
    /// Refuse new covered work while the budget is exhausted.
    Reject,
}

#[cfg(test)]
mod tests {
    use super::{AccountingPeriod, BudgetExhaustionAction, Decimal};
    use serde_json::json;

    /// Proves decimals normalize, accept zero, and reject non-decimal text.
    ///
    /// # Panics
    /// Panics when a valid decimal fails to normalize or an invalid one decodes.
    #[test]
    fn decimals_normalize_and_reject_invalid_text() {
        assert_eq!(Decimal::new("001.500").expect("valid").as_str(), "1.5");
        assert_eq!(Decimal::new("0.000").expect("valid").as_str(), "0");
        assert!(Decimal::new("0").expect("valid").is_zero());
        for invalid in ["", "-1", "1.", ".5", "1e3", "1,5", "NaN", &"9".repeat(65)] {
            assert!(Decimal::new(invalid).is_err(), "{invalid}");
            assert!(serde_json::from_value::<Decimal>(json!(invalid)).is_err());
        }
        assert!(serde_json::from_value::<Decimal>(json!(1.5)).is_err());
    }

    /// Periods are the UTC calendar boundaries containing the instant, a
    /// day ending a month and year closing both.
    ///
    /// # Panics
    /// Panics when a boundary differs.
    #[test]
    fn periods_use_utc_calendar_boundaries() {
        let at: chrono::DateTime<chrono::Utc> = "2026-12-31T23:59:59.5Z".parse().expect("time");
        let text =
            |(start, end): (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)| {
                (start.to_rfc3339(), end.to_rfc3339())
            };
        assert_eq!(
            AccountingPeriod::CalendarMonthUtc.bounds(at).map(text),
            Some((
                "2026-12-01T00:00:00+00:00".to_owned(),
                "2027-01-01T00:00:00+00:00".to_owned()
            ))
        );
        assert_eq!(
            AccountingPeriod::CalendarDayUtc.bounds(at).map(text),
            Some((
                "2026-12-31T00:00:00+00:00".to_owned(),
                "2027-01-01T00:00:00+00:00".to_owned()
            ))
        );
    }

    /// Proves the period and action spellings, and that the action defaults
    /// to allow-and-report.
    ///
    /// # Panics
    /// Panics when a spelling or the default changes.
    #[test]
    fn periods_and_actions_keep_their_spellings() {
        assert_eq!(
            serde_json::to_value(AccountingPeriod::CalendarMonthUtc).expect("encodes"),
            json!("calendar_month_utc")
        );
        assert_eq!(
            serde_json::to_value(AccountingPeriod::CalendarDayUtc).expect("encodes"),
            json!("calendar_day_utc")
        );
        assert_eq!(
            BudgetExhaustionAction::default(),
            BudgetExhaustionAction::AllowAndReport
        );
        assert_eq!(
            serde_json::to_value(BudgetExhaustionAction::Reject).expect("encodes"),
            json!("reject")
        );
        assert!(serde_json::from_value::<BudgetExhaustionAction>(json!("block")).is_err());
    }
}
