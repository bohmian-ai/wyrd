//! Table expiration: the per-table eligibility declaration, the tenant
//! policy wire contract, and the one rule that turns them into an enforced
//! horizon.
//!
//! Wyrd makes no retention decision for a tenant. Each table declares whether
//! it may expire and who owns its horizon ([`ExpirationDeclaration`]); a tenant
//! administrator stores a horizon for a tenant-owned table through the server,
//! and Forge removes whole UTC time partitions older than the resolved cutoff
//! in the background. A tenant table with no policy and no declared default is
//! retained. The server validates every write with
//! [`ExpirationDeclaration::check_tenant_write`] and Forge enforces
//! [`ExpirationDeclaration::effective`], so the two can never disagree about a
//! bound.

use chrono::{DateTime, Months, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::vala::error::BifrostError;

/// Calendar unit of one expiration horizon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ExpirationUnit {
    /// Whole 24-hour UTC days.
    Days,
    /// Calendar months, counted back from the evaluation instant.
    Months,
}

/// How long one table keeps its data before whole partitions may expire.
///
/// A horizon names a duration, not a cutoff: Forge evaluates it against its
/// own clock on every pass, so the cutoff moves forward with time. Removal is
/// partition-granular, so rows may be retained longer than the horizon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExpirationHorizon {
    /// Number of `unit`s, at least one; at most 36500 days or 1200 months.
    pub amount: u32,
    /// Unit `amount` counts.
    pub unit: ExpirationUnit,
}

impl ExpirationHorizon {
    /// Largest accepted horizon in days, one hundred years.
    pub const MAX_DAYS: u32 = 36_500;
    /// Largest accepted horizon in months, one hundred years.
    pub const MAX_MONTHS: u32 = 1_200;

    /// A horizon of `amount` whole days.
    #[must_use]
    pub const fn days(amount: u32) -> Self {
        Self {
            amount,
            unit: ExpirationUnit::Days,
        }
    }

    /// A horizon of `amount` calendar months.
    #[must_use]
    pub const fn months(amount: u32) -> Self {
        Self {
            amount,
            unit: ExpirationUnit::Months,
        }
    }

    /// Reports whether `amount` is within its unit's accepted range.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        let max = match self.unit {
            ExpirationUnit::Days => Self::MAX_DAYS,
            ExpirationUnit::Months => Self::MAX_MONTHS,
        };
        self.amount >= 1 && self.amount <= max
    }

    /// The instant this horizon reaches back to from `now`.
    ///
    /// Data whose complete partition ends before the cutoff is older than the
    /// horizon. Returns `None` when the subtraction leaves the representable
    /// range, which no valid horizon reaches from a real clock.
    #[must_use]
    pub fn cutoff(self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self.unit {
            ExpirationUnit::Days => {
                now.checked_sub_signed(TimeDelta::try_days(i64::from(self.amount))?)
            }
            ExpirationUnit::Months => now.checked_sub_months(Months::new(self.amount)),
        }
    }
}

/// Who owns one expirable table's horizon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ExpirationOwner {
    /// The tenant's administrators set the horizon through the server.
    Tenant,
    /// Deployment configuration sets the horizon; tenants cannot write it.
    Deployment,
}

/// One table's declared expiration eligibility.
///
/// Declared once per table by the table's definition owner, never by a
/// caller. The default for every table is [`Self::Retained`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpirationDeclaration {
    /// The table never expires and accepts no policy.
    Retained,
    /// Tenant administrators own the horizon.
    Tenant {
        /// Shortest horizon a tenant may store; a shorter one is refused and
        /// the enforced horizon is never shorter.
        minimum: Option<ExpirationHorizon>,
        /// Horizon enforced while the tenant stores no policy; `None` retains.
        default: Option<ExpirationHorizon>,
    },
    /// Deployment configuration owns the horizon.
    Deployment {
        /// Horizon Forge enforces for every tenant's instance of the table.
        horizon: ExpirationHorizon,
    },
}

impl ExpirationDeclaration {
    /// A tenant-owned table with no bound and no default: retained until a
    /// tenant administrator stores a horizon.
    pub const TENANT: Self = Self::Tenant {
        minimum: None,
        default: None,
    };

    /// Who owns the horizon, or `None` for a retained table.
    #[must_use]
    pub const fn owner(self) -> Option<ExpirationOwner> {
        match self {
            Self::Retained => None,
            Self::Tenant { .. } => Some(ExpirationOwner::Tenant),
            Self::Deployment { .. } => Some(ExpirationOwner::Deployment),
        }
    }

    /// Validates one tenant write of `horizon` for the table `fqn` at `now`.
    ///
    /// The minimum is compared by cutoff at `now`, so a horizon in days and a
    /// minimum in months compare by the instants they actually reach.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::ExpirationNotSupported`] for a retained table,
    /// [`BifrostError::ExpirationDeploymentOwned`] for a deployment-owned
    /// table, [`BifrostError::ExpirationHorizonInvalid`] for an amount outside
    /// its unit's range, and [`BifrostError::ExpirationBelowMinimum`] for a
    /// horizon shorter than the declared minimum.
    pub fn check_tenant_write(
        self,
        fqn: &str,
        horizon: ExpirationHorizon,
        now: DateTime<Utc>,
    ) -> Result<(), BifrostError> {
        let minimum = match self {
            Self::Retained => {
                return Err(BifrostError::ExpirationNotSupported {
                    table: fqn.to_owned(),
                });
            }
            Self::Deployment { .. } => {
                return Err(BifrostError::ExpirationDeploymentOwned {
                    table: fqn.to_owned(),
                });
            }
            Self::Tenant { minimum, .. } => minimum,
        };
        if !horizon.is_valid() {
            return Err(BifrostError::ExpirationHorizonInvalid {
                table: fqn.to_owned(),
            });
        }
        if let Some(minimum) = minimum
            && reaches_later(horizon, minimum, now)
        {
            return Err(BifrostError::ExpirationBelowMinimum {
                table: fqn.to_owned(),
                minimum,
            });
        }
        Ok(())
    }

    /// Validates clearing the tenant policy of the table `fqn`.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::ExpirationNotSupported`] for a retained table
    /// and [`BifrostError::ExpirationDeploymentOwned`] for a deployment-owned
    /// table.
    pub fn check_tenant_clear(self, fqn: &str) -> Result<(), BifrostError> {
        match self {
            Self::Retained => Err(BifrostError::ExpirationNotSupported {
                table: fqn.to_owned(),
            }),
            Self::Deployment { .. } => Err(BifrostError::ExpirationDeploymentOwned {
                table: fqn.to_owned(),
            }),
            Self::Tenant { .. } => Ok(()),
        }
    }

    /// The horizon Forge enforces, given the tenant's stored `policy`.
    ///
    /// A retained table enforces nothing; a deployment table enforces its
    /// declared horizon and ignores tenant state; a tenant table enforces its
    /// policy or else its default, never shorter than its minimum at `now`.
    /// `None` retains every partition.
    #[must_use]
    pub fn effective(
        self,
        policy: Option<ExpirationHorizon>,
        now: DateTime<Utc>,
    ) -> Option<ExpirationHorizon> {
        match self {
            Self::Retained => None,
            Self::Deployment { horizon } => Some(horizon),
            Self::Tenant { minimum, default } => {
                let chosen = policy.or(default)?;
                Some(match minimum {
                    Some(minimum) if reaches_later(chosen, minimum, now) => minimum,
                    _ => chosen,
                })
            }
        }
    }

    /// The horizons whose earliest cutoff Forge enforces, given the tenant's
    /// stored `policy`; empty when every partition is retained.
    ///
    /// The earliest cutoff of these horizons is the cutoff of
    /// [`Self::effective`] at any instant, so an owner that derives cutoffs
    /// from its own clock (`PostgreSQL` for Forge) needs no `now` here. A
    /// tenant table yields its policy or else its default, plus its minimum.
    #[must_use]
    pub fn bounding_horizons(self, policy: Option<ExpirationHorizon>) -> Vec<ExpirationHorizon> {
        match self {
            Self::Retained => Vec::new(),
            Self::Deployment { horizon } => vec![horizon],
            Self::Tenant { minimum, default } => policy
                .or(default)
                .into_iter()
                .chain(policy.or(default).and(minimum))
                .collect(),
        }
    }
}

/// Whether `horizon` reaches a later cutoff than `bound` from `now`, that is,
/// keeps less data. An unrepresentable cutoff never counts as shorter.
fn reaches_later(horizon: ExpirationHorizon, bound: ExpirationHorizon, now: DateTime<Utc>) -> bool {
    matches!(
        (horizon.cutoff(now), bound.cutoff(now)),
        (Some(horizon), Some(bound)) if horizon > bound
    )
}

/// `PUT /v1/bifrost/tables/{namespace}/{name}/expiration` body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PutTableExpirationRequest {
    /// Horizon the tenant's table keeps; older complete partitions expire.
    pub horizon: ExpirationHorizon,
}

/// One tenant's stored expiration policy for one table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TableExpirationPolicy {
    /// Stored horizon.
    pub horizon: ExpirationHorizon,
    /// When the policy was last written.
    pub updated_at: DateTime<Utc>,
}

/// One expirable table's declaration, stored tenant policy, and the horizon
/// Forge currently enforces for the calling tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TableExpirationView {
    /// Logical namespace, such as `bifrost.datasets`.
    pub namespace: String,
    /// Table name.
    pub name: String,
    /// Who owns the horizon; only `tenant` tables accept a policy.
    pub owner: ExpirationOwner,
    /// Shortest horizon a tenant may store, when declared.
    pub minimum: Option<ExpirationHorizon>,
    /// Horizon enforced without a tenant policy, when declared.
    pub default: Option<ExpirationHorizon>,
    /// The tenant's stored policy; always `null` for a deployment table.
    pub policy: Option<TableExpirationPolicy>,
    /// Horizon Forge enforces now; `null` retains every partition.
    pub effective: Option<ExpirationHorizon>,
}

impl TableExpirationView {
    /// Projects one expirable table for the calling tenant at `now`.
    ///
    /// Returns `None` for a retained table, which has no expiration view.
    #[must_use]
    pub fn project(
        namespace: &str,
        name: &str,
        declaration: ExpirationDeclaration,
        policy: Option<TableExpirationPolicy>,
        now: DateTime<Utc>,
    ) -> Option<Self> {
        let (owner, minimum, default) = match declaration {
            ExpirationDeclaration::Retained => return None,
            ExpirationDeclaration::Tenant { minimum, default } => {
                (ExpirationOwner::Tenant, minimum, default)
            }
            ExpirationDeclaration::Deployment { horizon } => {
                (ExpirationOwner::Deployment, None, Some(horizon))
            }
        };
        let policy = policy.filter(|_| owner == ExpirationOwner::Tenant);
        Some(Self {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
            owner,
            minimum,
            default,
            effective: declaration.effective(policy.as_ref().map(|policy| policy.horizon), now),
            policy,
        })
    }
}

/// Largest page of `GET /v1/bifrost/expiration`.
pub const TABLE_EXPIRATION_PAGE_MAX: u32 = 200;

/// Page size of `GET /v1/bifrost/expiration` when the query names none.
pub const TABLE_EXPIRATION_PAGE_DEFAULT: u32 = 100;

/// Longest `GET /v1/bifrost/expiration` continuation cursor accepted, in bytes.
pub const TABLE_EXPIRATION_CURSOR_MAX_BYTES: usize = 512;

/// Query of `GET /v1/bifrost/expiration`: one bounded page of the calling
/// tenant's expirable tables, ordered by fully-qualified name.
///
/// A cursor resumes strictly after the last table of the page that issued
/// it. It confers no authority: every page is tenant-scoped and re-checked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams, utoipa::ToSchema))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct TableExpirationListQuery {
    /// Page size, 1–200; 100 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 200))]
    pub limit: Option<u32>,
    /// Opaque continuation from the previous page's `next_cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 512))]
    pub cursor: Option<String>,
}

/// `GET /v1/bifrost/expiration` response: one page of the expirable tables
/// the calling tenant has registered, ordered by namespace and name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TableExpirationList {
    /// Expirable tables on this page; retained tables are omitted.
    pub tables: Vec<TableExpirationView>,
    /// Present when more tables may follow; pass it as `cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<String>")]
    pub next_cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone as _;

    use super::*;

    /// A fixed evaluation instant.
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 31, 12, 0, 0)
            .single()
            .expect("fixed instant")
    }

    /// The usage-style declaration: thirteen calendar months, minimum and default.
    const USAGE: ExpirationDeclaration = ExpirationDeclaration::Tenant {
        minimum: Some(ExpirationHorizon::months(13)),
        default: Some(ExpirationHorizon::months(13)),
    };

    /// Retained and deployment tables refuse tenant writes with distinct codes;
    /// a tenant table accepts any valid horizon at or above its minimum.
    ///
    /// # Panics
    ///
    /// Panics when a decision differs from its declared bound.
    #[test]
    fn tenant_writes_follow_the_declaration() {
        let fqn = "bifrost.datasets.events";
        let deployment = ExpirationDeclaration::Deployment {
            horizon: ExpirationHorizon::days(7),
        };
        assert!(matches!(
            ExpirationDeclaration::Retained.check_tenant_write(
                fqn,
                ExpirationHorizon::days(1),
                now()
            ),
            Err(BifrostError::ExpirationNotSupported { .. })
        ));
        assert!(matches!(
            deployment.check_tenant_write(fqn, ExpirationHorizon::days(30), now()),
            Err(BifrostError::ExpirationDeploymentOwned { .. })
        ));
        assert!(matches!(
            deployment.check_tenant_clear(fqn),
            Err(BifrostError::ExpirationDeploymentOwned { .. })
        ));
        for invalid in [
            ExpirationHorizon::days(0),
            ExpirationHorizon::days(ExpirationHorizon::MAX_DAYS + 1),
            ExpirationHorizon::months(ExpirationHorizon::MAX_MONTHS + 1),
        ] {
            assert!(matches!(
                ExpirationDeclaration::TENANT.check_tenant_write(fqn, invalid, now()),
                Err(BifrostError::ExpirationHorizonInvalid { .. })
            ));
        }
        assert!(
            ExpirationDeclaration::TENANT
                .check_tenant_write(fqn, ExpirationHorizon::days(1), now())
                .is_ok()
        );
        for short in [ExpirationHorizon::months(12), ExpirationHorizon::days(390)] {
            assert!(matches!(
                USAGE.check_tenant_write(fqn, short, now()),
                Err(BifrostError::ExpirationBelowMinimum { .. })
            ));
        }
        for long in [
            ExpirationHorizon::months(13),
            ExpirationHorizon::months(24),
            ExpirationHorizon::days(400),
        ] {
            assert!(
                USAGE.check_tenant_write(fqn, long, now()).is_ok(),
                "{long:?}"
            );
        }
    }

    /// No tenant policy retains a tenant table; a default applies without a
    /// policy; a deployment table ignores tenant state; the minimum clamps.
    ///
    /// # Panics
    ///
    /// Panics when an enforced horizon differs from the declared rule.
    #[test]
    fn effective_horizon_resolves_policy_default_and_minimum() {
        assert_eq!(ExpirationDeclaration::TENANT.effective(None, now()), None);
        assert_eq!(
            ExpirationDeclaration::Retained.effective(Some(ExpirationHorizon::days(1)), now()),
            None
        );
        assert_eq!(
            ExpirationDeclaration::TENANT.effective(Some(ExpirationHorizon::days(3)), now()),
            Some(ExpirationHorizon::days(3))
        );
        assert_eq!(
            USAGE.effective(None, now()),
            Some(ExpirationHorizon::months(13))
        );
        assert_eq!(
            USAGE.effective(Some(ExpirationHorizon::months(36)), now()),
            Some(ExpirationHorizon::months(36))
        );
        assert_eq!(
            USAGE.effective(Some(ExpirationHorizon::days(30)), now()),
            Some(ExpirationHorizon::months(13)),
            "a stored policy below the minimum is never enforced"
        );
        assert_eq!(
            ExpirationDeclaration::Deployment {
                horizon: ExpirationHorizon::days(7)
            }
            .effective(Some(ExpirationHorizon::days(365)), now()),
            Some(ExpirationHorizon::days(7))
        );
    }

    /// The earliest cutoff of the bounding horizons is the effective cutoff.
    ///
    /// # Panics
    ///
    /// Panics when a declaration's bounding horizons enforce another cutoff.
    #[test]
    fn bounding_horizons_enforce_the_effective_cutoff() {
        let earliest = |horizons: Vec<ExpirationHorizon>| {
            horizons
                .into_iter()
                .filter_map(|horizon| horizon.cutoff(now()))
                .min()
        };
        let deployment = ExpirationDeclaration::Deployment {
            horizon: ExpirationHorizon::days(7),
        };
        for (declaration, policy) in [
            (
                ExpirationDeclaration::Retained,
                Some(ExpirationHorizon::days(1)),
            ),
            (ExpirationDeclaration::TENANT, None),
            (
                ExpirationDeclaration::TENANT,
                Some(ExpirationHorizon::days(3)),
            ),
            (USAGE, None),
            (USAGE, Some(ExpirationHorizon::months(36))),
            (USAGE, Some(ExpirationHorizon::days(30))),
            (deployment, Some(ExpirationHorizon::days(365))),
        ] {
            assert_eq!(
                earliest(declaration.bounding_horizons(policy)),
                declaration
                    .effective(policy, now())
                    .and_then(|horizon| horizon.cutoff(now())),
                "{declaration:?} with {policy:?}"
            );
        }
        assert!(
            ExpirationDeclaration::TENANT
                .bounding_horizons(None)
                .is_empty()
        );
    }

    /// Calendar months count back calendar months, clamping to month ends.
    ///
    /// # Panics
    ///
    /// Panics when a cutoff is not the calendar instant expected.
    #[test]
    fn cutoff_counts_calendar_months_and_days() {
        assert_eq!(
            ExpirationHorizon::months(13).cutoff(now()),
            Utc.with_ymd_and_hms(2025, 2, 28, 12, 0, 0).single()
        );
        assert_eq!(
            ExpirationHorizon::days(7).cutoff(now()),
            Utc.with_ymd_and_hms(2026, 3, 24, 12, 0, 0).single()
        );
    }

    /// The wire spelling is `{ "amount": n, "unit": "days" | "months" }` and
    /// unknown fields are refused.
    ///
    /// # Panics
    ///
    /// Panics when the spelling or refusal changes.
    #[test]
    fn horizon_wire_spelling_is_closed() {
        assert_eq!(
            serde_json::to_value(PutTableExpirationRequest {
                horizon: ExpirationHorizon::months(13)
            })
            .expect("serializes"),
            serde_json::json!({ "horizon": { "amount": 13, "unit": "months" } })
        );
        assert!(
            serde_json::from_value::<PutTableExpirationRequest>(
                serde_json::json!({ "horizon": { "amount": 1, "unit": "hours" } })
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<PutTableExpirationRequest>(
                serde_json::json!({ "horizon": { "amount": 1, "unit": "days" }, "tenant": "x" })
            )
            .is_err()
        );
    }
}
