//! Table expiration: the per-table eligibility declaration, the tenant
//! policy wire contract, and the one rule that turns them into an enforced
//! horizon.
//!
//! Wyrd makes no retention decision for a tenant. Each table declares whether
//! it may expire and who owns its horizon ([`ExpirationDeclaration`]); a tenant
//! administrator stores a horizon for a tenant-owned table through the server,
//! and Forge removes whole UTC time partitions older than the resolved cutoff
//! in the background. A tenant table resolves its horizon from the tenant's
//! exact rule for it, else the tenant default retention, else its declared
//! default, capped by the operator's retention ceiling ([`TenantRetention`]);
//! with none of them it is retained. The server validates every write with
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

    /// Validates one tenant rule for the table `fqn` at `now`: `Some` keeps
    /// that horizon and `None` explicitly retains every partition.
    ///
    /// The minimum is compared by cutoff at `now`, so a horizon in days and a
    /// minimum in months compare by the instants they actually reach; an
    /// explicit retain keeps more than any minimum.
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
        horizon: Option<ExpirationHorizon>,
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
        let Some(horizon) = horizon else {
            return Ok(());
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

    /// The horizon Forge enforces at `now`, given the tenant's `stored`
    /// retention: the horizon whose cutoff [`Self::bounds`] yields.
    ///
    /// A retained table enforces nothing; a deployment table enforces its
    /// declared horizon and ignores tenant state; a tenant table enforces the
    /// shorter of [`TenantRetention::chosen`] and the operator's
    /// [`TenantRetention::ceiling`], never shorter than its minimum. `None`
    /// retains every partition.
    #[must_use]
    pub fn effective(
        self,
        stored: TenantRetention,
        now: DateTime<Utc>,
    ) -> Option<ExpirationHorizon> {
        let bounds = self.bounds(stored);
        let shortest = bounds.ceilings.into_iter().reduce(|kept, next| {
            if reaches_later(next, kept, now) {
                next
            } else {
                kept
            }
        })?;
        Some(match bounds.minimum {
            Some(minimum) if reaches_later(shortest, minimum, now) => minimum,
            _ => shortest,
        })
    }

    /// The bounds whose cutoff Forge enforces, given the tenant's `stored`
    /// retention; [`ExpirationBounds::retains`] when every partition is
    /// retained.
    ///
    /// The cutoff of these bounds is the cutoff of [`Self::effective`] at any
    /// instant, so an owner that derives cutoffs from its own clock
    /// (`PostgreSQL` for Forge) needs no `now` here. A tenant table is
    /// bounded by [`TenantRetention::chosen`] and the operator's
    /// [`TenantRetention::ceiling`], and by its minimum whenever either
    /// applies.
    #[must_use]
    pub fn bounds(self, stored: TenantRetention) -> ExpirationBounds {
        match self {
            Self::Retained => ExpirationBounds::default(),
            Self::Deployment { horizon } => ExpirationBounds {
                ceilings: vec![horizon],
                minimum: None,
            },
            Self::Tenant { minimum, default } => {
                let ceilings: Vec<ExpirationHorizon> = stored
                    .chosen(default)
                    .into_iter()
                    .chain(stored.ceiling())
                    .collect();
                ExpirationBounds {
                    minimum: minimum.filter(|_| !ceilings.is_empty()),
                    ceilings,
                }
            }
        }
    }
}

/// The horizons that bound one table's expiration cutoff.
///
/// The cutoff is the latest cutoff of `ceilings` (the shortest of them wins),
/// moved back to the cutoff of `minimum` when that is earlier, so a minimum
/// always keeps its data. No ceiling retains every partition.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpirationBounds {
    /// Horizons each of which caps what the table keeps.
    pub ceilings: Vec<ExpirationHorizon>,
    /// The shortest horizon the table may keep, when declared.
    pub minimum: Option<ExpirationHorizon>,
}

impl ExpirationBounds {
    /// Whether no ceiling applies, so every partition is retained.
    #[must_use]
    pub fn retains(&self) -> bool {
        self.ceilings.is_empty()
    }

    /// The cutoff these bounds reach back to from `now`; `None` retains.
    #[must_use]
    pub fn cutoff(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let ceiling = self
            .ceilings
            .iter()
            .filter_map(|horizon| horizon.cutoff(now))
            .max()?;
        Some(
            self.minimum
                .and_then(|minimum| minimum.cutoff(now))
                .map_or(ceiling, |minimum| ceiling.min(minimum)),
        )
    }
}

/// The stored retention bearing on one tenant-owned table: the tenant's own
/// choices and the operator's ceiling.
///
/// A rule for the exact table wins within its source, and a rule that
/// explicitly retains stays distinct from one that is absent: only an absent
/// rule inherits that source's default, and only an absent tenant default
/// inherits the table's declared default. The operator's horizon caps the
/// tenant's; a tenant retain never lifts it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TenantRetention {
    /// The tenant's rule: `Some(Some(h))` keeps `h`, `Some(None)` explicitly
    /// retains, and `None` (no rule) inherits.
    pub rule: Option<Option<ExpirationHorizon>>,
    /// The tenant default retention; `None` stores no default.
    pub default: Option<ExpirationHorizon>,
    /// The operator's rule for the table, read like `rule`.
    pub operator_rule: Option<Option<ExpirationHorizon>>,
    /// The operator's default ceiling, or the tenant's plan's where the
    /// operator sets none; `None` imposes none.
    pub operator_default: Option<ExpirationHorizon>,
}

impl TenantRetention {
    /// The tenant's horizon before any ceiling or minimum, for a table whose
    /// declared default is `declared`; `None` retains.
    #[must_use]
    pub fn chosen(self, declared: Option<ExpirationHorizon>) -> Option<ExpirationHorizon> {
        match self.rule {
            Some(rule) => rule,
            None => self.default.or(declared),
        }
    }

    /// The operator's ceiling for the table; `None` imposes none.
    #[must_use]
    pub fn ceiling(self) -> Option<ExpirationHorizon> {
        match self.operator_rule {
            Some(rule) => rule,
            None => self.operator_default,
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

/// `PUT /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/expiration` body: the
/// tenant's exact rule for one table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PutTableExpirationRequest {
    /// Horizon the tenant's table keeps; older complete partitions expire.
    /// `null` explicitly retains every partition, overriding the tenant
    /// default; delete the rule to inherit that default instead.
    pub horizon: Option<ExpirationHorizon>,
}

/// One tenant's stored expiration rule for one table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TableExpirationPolicy {
    /// Stored horizon; `null` explicitly retains every partition.
    pub horizon: Option<ExpirationHorizon>,
    /// When the rule was last written.
    pub updated_at: DateTime<Utc>,
}

/// The tenant default retention: the body of
/// `PUT /v1/tenants/{tenantKey}/bifrost/expiration/default` and the reply of both its routes.
///
/// It applies to every tenant-owned table without an exact rule, ahead of the
/// table's declared default, and never below the table's minimum. It never
/// expires Cards or standalone Files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TenantDefaultRetention {
    /// Default horizon; `null` stores no default, so tables keep their
    /// declared default or are retained.
    pub horizon: Option<ExpirationHorizon>,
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
    /// Horizon the table declares for a tenant without a rule or default.
    pub default: Option<ExpirationHorizon>,
    /// The tenant default retention, which applies without a rule ahead of
    /// `default`; always `null` for a deployment table.
    pub tenant_default: Option<ExpirationHorizon>,
    /// The tenant's exact rule; always `null` for a deployment table.
    pub policy: Option<TableExpirationPolicy>,
    /// The operator's retention ceiling for this table, which the tenant's
    /// choices cannot lift; always `null` for a deployment table.
    pub ceiling: Option<ExpirationHorizon>,
    /// Horizon Forge enforces now; `null` retains every partition.
    pub effective: Option<ExpirationHorizon>,
}

impl TableExpirationView {
    /// Projects one expirable table for the calling tenant at `now`, from its
    /// exact rule `policy` and the defaults and operator ceiling in
    /// `inherited`, whose own `rule` is ignored.
    ///
    /// Returns `None` for a retained table, which has no expiration view.
    #[must_use]
    pub fn project(
        namespace: &str,
        name: &str,
        declaration: ExpirationDeclaration,
        policy: Option<TableExpirationPolicy>,
        inherited: TenantRetention,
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
        let tenant_owned = owner == ExpirationOwner::Tenant;
        let policy = policy.filter(|_| tenant_owned);
        let stored = TenantRetention {
            rule: policy.as_ref().map(|policy| policy.horizon),
            ..inherited
        };
        Some(Self {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
            owner,
            minimum,
            default,
            tenant_default: stored.default.filter(|_| tenant_owned),
            ceiling: stored.ceiling().filter(|_| tenant_owned),
            effective: declaration.effective(stored, now),
            policy,
        })
    }
}

/// Largest page of `GET /v1/tenants/{tenantKey}/bifrost/expiration`.
pub const TABLE_EXPIRATION_PAGE_MAX: u32 = 200;

/// Page size of `GET /v1/tenants/{tenantKey}/bifrost/expiration` when the query names none.
pub const TABLE_EXPIRATION_PAGE_DEFAULT: u32 = 100;

/// Longest `GET /v1/tenants/{tenantKey}/bifrost/expiration` continuation cursor accepted, in bytes.
pub const TABLE_EXPIRATION_CURSOR_MAX_BYTES: usize = 512;

/// Query of `GET /v1/tenants/{tenantKey}/bifrost/expiration`: one bounded page of the calling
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

/// `GET /v1/tenants/{tenantKey}/bifrost/expiration` response: one page of the expirable tables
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

    /// A stored rule for one table, with no tenant default.
    fn rule(horizon: Option<ExpirationHorizon>) -> TenantRetention {
        TenantRetention {
            rule: Some(horizon),
            ..TenantRetention::default()
        }
    }

    /// Retained and deployment tables refuse tenant writes with distinct codes;
    /// a tenant table accepts an explicit retain or any valid horizon at or
    /// above its minimum.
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
        for horizon in [Some(ExpirationHorizon::days(1)), None] {
            assert!(matches!(
                ExpirationDeclaration::Retained.check_tenant_write(fqn, horizon, now()),
                Err(BifrostError::ExpirationNotSupported { .. })
            ));
            assert!(matches!(
                deployment.check_tenant_write(fqn, horizon, now()),
                Err(BifrostError::ExpirationDeploymentOwned { .. })
            ));
        }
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
                ExpirationDeclaration::TENANT.check_tenant_write(fqn, Some(invalid), now()),
                Err(BifrostError::ExpirationHorizonInvalid { .. })
            ));
        }
        assert!(
            ExpirationDeclaration::TENANT
                .check_tenant_write(fqn, Some(ExpirationHorizon::days(1)), now())
                .is_ok()
        );
        for short in [ExpirationHorizon::months(12), ExpirationHorizon::days(390)] {
            assert!(matches!(
                USAGE.check_tenant_write(fqn, Some(short), now()),
                Err(BifrostError::ExpirationBelowMinimum { .. })
            ));
        }
        for long in [
            Some(ExpirationHorizon::months(13)),
            Some(ExpirationHorizon::months(24)),
            Some(ExpirationHorizon::days(400)),
            None,
        ] {
            assert!(
                USAGE.check_tenant_write(fqn, long, now()).is_ok(),
                "{long:?}"
            );
        }
    }

    /// A rule wins, an explicit retain stays distinct from an absent rule,
    /// the tenant default precedes the declared default, a deployment table
    /// ignores tenant state, and the minimum clamps.
    ///
    /// # Panics
    ///
    /// Panics when an enforced horizon differs from the declared rule.
    #[test]
    fn effective_horizon_resolves_rule_defaults_and_minimum() {
        let tenant_default = TenantRetention {
            default: Some(ExpirationHorizon::days(90)),
            ..TenantRetention::default()
        };
        let none = TenantRetention::default();
        assert_eq!(ExpirationDeclaration::TENANT.effective(none, now()), None);
        assert_eq!(
            ExpirationDeclaration::Retained
                .effective(rule(Some(ExpirationHorizon::days(1))), now()),
            None
        );
        assert_eq!(
            ExpirationDeclaration::TENANT.effective(rule(Some(ExpirationHorizon::days(3))), now()),
            Some(ExpirationHorizon::days(3))
        );
        assert_eq!(
            ExpirationDeclaration::TENANT.effective(tenant_default, now()),
            Some(ExpirationHorizon::days(90))
        );
        assert_eq!(
            ExpirationDeclaration::TENANT.effective(
                TenantRetention {
                    rule: Some(None),
                    ..tenant_default
                },
                now()
            ),
            None,
            "an explicit retain never inherits the tenant default"
        );
        assert_eq!(
            USAGE.effective(none, now()),
            Some(ExpirationHorizon::months(13))
        );
        assert_eq!(USAGE.effective(rule(None), now()), None);
        assert_eq!(
            USAGE.effective(
                TenantRetention {
                    default: Some(ExpirationHorizon::months(36)),
                    ..none
                },
                now()
            ),
            Some(ExpirationHorizon::months(36))
        );
        assert_eq!(
            USAGE.effective(tenant_default, now()),
            Some(ExpirationHorizon::months(13)),
            "a tenant default below the minimum is never enforced"
        );
        assert_eq!(
            USAGE.effective(rule(Some(ExpirationHorizon::days(30))), now()),
            Some(ExpirationHorizon::months(13)),
            "a stored rule below the minimum is never enforced"
        );
        let capped = |stored: TenantRetention| TenantRetention {
            operator_default: Some(ExpirationHorizon::days(60)),
            ..stored
        };
        assert_eq!(
            ExpirationDeclaration::TENANT.effective(capped(rule(None)), now()),
            Some(ExpirationHorizon::days(60)),
            "a tenant retain never lifts the operator ceiling"
        );
        assert_eq!(
            ExpirationDeclaration::TENANT.effective(capped(tenant_default), now()),
            Some(ExpirationHorizon::days(60)),
            "the operator ceiling caps a longer tenant default"
        );
        assert_eq!(
            ExpirationDeclaration::TENANT
                .effective(capped(rule(Some(ExpirationHorizon::days(7)))), now()),
            Some(ExpirationHorizon::days(7)),
            "a shorter tenant rule stays within the ceiling"
        );
        assert_eq!(
            ExpirationDeclaration::TENANT.effective(
                TenantRetention {
                    operator_rule: Some(None),
                    ..capped(none)
                },
                now()
            ),
            None,
            "an operator retain rule lifts the operator default for its table"
        );
        assert_eq!(
            USAGE.effective(capped(none), now()),
            Some(ExpirationHorizon::months(13)),
            "the table minimum still binds under a ceiling"
        );
        assert_eq!(
            ExpirationDeclaration::Deployment {
                horizon: ExpirationHorizon::days(7)
            }
            .effective(capped(tenant_default), now()),
            Some(ExpirationHorizon::days(7))
        );
    }

    /// The bounds' cutoff is the effective horizon's cutoff, including
    /// under an operator ceiling in days against a tenant horizon in months.
    ///
    /// # Panics
    ///
    /// Panics when a declaration's bounds enforce another cutoff.
    #[test]
    fn bounds_enforce_the_effective_cutoff() {
        let deployment = ExpirationDeclaration::Deployment {
            horizon: ExpirationHorizon::days(7),
        };
        let tenant_default = TenantRetention {
            default: Some(ExpirationHorizon::days(30)),
            ..TenantRetention::default()
        };
        let ceiling = |horizon: ExpirationHorizon, stored: TenantRetention| TenantRetention {
            operator_default: Some(horizon),
            ..stored
        };
        for (declaration, stored) in [
            (
                ExpirationDeclaration::Retained,
                ceiling(ExpirationHorizon::days(1), rule(None)),
            ),
            (ExpirationDeclaration::TENANT, TenantRetention::default()),
            (
                ExpirationDeclaration::TENANT,
                rule(Some(ExpirationHorizon::days(3))),
            ),
            (ExpirationDeclaration::TENANT, tenant_default),
            (
                ExpirationDeclaration::TENANT,
                ceiling(
                    ExpirationHorizon::days(45),
                    rule(Some(ExpirationHorizon::months(2))),
                ),
            ),
            (
                ExpirationDeclaration::TENANT,
                ceiling(
                    ExpirationHorizon::days(90),
                    rule(Some(ExpirationHorizon::months(2))),
                ),
            ),
            (USAGE, TenantRetention::default()),
            (USAGE, rule(None)),
            (USAGE, tenant_default),
            (USAGE, ceiling(ExpirationHorizon::days(30), rule(None))),
            (USAGE, rule(Some(ExpirationHorizon::months(36)))),
            (USAGE, rule(Some(ExpirationHorizon::days(30)))),
            (deployment, rule(Some(ExpirationHorizon::days(365)))),
        ] {
            assert_eq!(
                declaration.bounds(stored).cutoff(now()),
                declaration
                    .effective(stored, now())
                    .and_then(|horizon| horizon.cutoff(now())),
                "{declaration:?} with {stored:?}"
            );
        }
        assert!(
            ExpirationDeclaration::TENANT
                .bounds(TenantRetention::default())
                .retains()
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
                horizon: Some(ExpirationHorizon::months(13))
            })
            .expect("serializes"),
            serde_json::json!({ "horizon": { "amount": 13, "unit": "months" } })
        );
        assert_eq!(
            serde_json::from_value::<PutTableExpirationRequest>(
                serde_json::json!({ "horizon": null })
            )
            .expect("an explicit retain decodes"),
            PutTableExpirationRequest { horizon: None }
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
