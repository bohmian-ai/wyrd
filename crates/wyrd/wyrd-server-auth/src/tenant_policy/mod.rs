//! Tenant resource policy: administration and the per-replica budget cache.
//!
//! Each tenant has one effective policy revision in PostgreSQL combining its
//! own resource rules, the operator's protected rules and its plan's defaults
//! ([`wyrd_sql::queries::tenant_policies`]). Live budget measurements live
//! directly in `wyrd.tenant_ingress_budget_usage` (synced every 5s per pod by
//! [`ingress_budget::IngressBudgetTracker`]) and `wyrd.tenant_storage_summary`
//! (written hourly by the storage reconciler). [`TenantPolicies`] caches, per
//! replica and lazily, at most [`TENANTS`] tenants' rules together with those
//! live totals, so a hit answers a budget question with no SQL. A miss reads
//! all three tables in one statement shared by every concurrent miss.
//! Committed policy, ingress, or storage changes hint the tenant on
//! [`POLICY_CHANNEL`]; hints mark cached tenants dirty, and
//! [`TenantPolicies::run`] pulls at most [`PULL_BATCH`] dirty tenants each
//! [`PULL_EVERY`] and marks every cached tenant dirty each
//! [`RECONCILE_EVERY`], so a dropped hint heals. Entries are replaced, never
//! revived: a pull touches only tenants still cached, and an older fill never
//! overwrites a newer one.

pub mod ingress_budget;

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use lru::LruCache;
use serde_json::json;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_runtime::{Flights, Permission, Principal};
use wyrd_server_foundation::{EngineWorker, ServerPostgres};
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::{AccountingPeriod, BudgetExhaustionAction};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{TenantPolicyRevisionId, UsagePricingRevisionId};
use wyrd_spec::subscription::DelinquencyStage;
use wyrd_spec::tenant_policy::{
    BudgetOrigin, BudgetState, BudgetedResource, IngressUsage, ResourceBudgetStatus,
    ResourceBudgetViolation, TenantPolicySnapshotV1, TenantResourcePolicyV1, UsagePricingRevision,
};
use wyrd_spec::usage::{USAGE_METER_VERSION, UsageStorage};
use wyrd_sql::queries::tenant_policies::{
    TenantPolicyEntryRow, UsagePricingRow, advance, tenant_policy_entries,
};
use wyrd_sql::{OperatorPool, TenantConn};

/// Postgres channel a committed policy or snapshot change notifies, with the
/// tenant id as payload.
pub const POLICY_CHANNEL: &str = "wyrd_tenant_policy";

/// Most tenants one replica caches.
const TENANTS: NonZeroUsize = NonZeroUsize::new(4_096).expect("4096 is non-zero");

/// Interval of the dirty-tenant pull.
const PULL_EVERY: Duration = Duration::from_secs(1);

/// Most dirty tenants one pull reads.
const PULL_BATCH: usize = 256;

/// Interval after which every cached tenant is read again.
const RECONCILE_EVERY: Duration = Duration::from_secs(60);

/// The answer to whether new covered work is within a tenant's budgets.
///
/// Ordered by severity; combining sources takes the most severe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BudgetDecision {
    /// No source budgets the resource.
    Unbudgeted,
    /// Every budget has measured headroom.
    Within,
    /// A budget has no measurement for its current period yet; admit and
    /// report it as not yet measured, never as zero.
    NotMeasured,
    /// A tracking budget is exhausted; admit and report.
    ExhaustedReported,
    /// A budget with an explicit `reject` is exhausted; refuse new work.
    Rejected,
}

impl From<BudgetDecision> for BudgetState {
    /// One configured budget's decision, which is never `Unbudgeted`.
    fn from(decision: BudgetDecision) -> Self {
        match decision {
            BudgetDecision::Within => Self::Within,
            BudgetDecision::Unbudgeted | BudgetDecision::NotMeasured => Self::NotMeasured,
            BudgetDecision::ExhaustedReported => Self::ExhaustedReported,
            BudgetDecision::Rejected => Self::Rejected,
        }
    }
}

/// What a request reads or does that a workspace waiting for an operator's
/// review of its unpaid subscription may still allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewAccess {
    /// Nothing; the request is refused.
    None,
    /// Reading the subscription, which says what happened.
    ReadSubscription,
    /// Reading or undoing the workspace's deletion, allowed only while one is in
    /// force. Its recovery has its own deadline, which nonpayment never shortens.
    RecoverDeletion,
}

/// One tenant's effective resource rules and the snapshot published for
/// exactly that revision, as of `loaded_at`.
#[derive(Debug)]
pub struct TenantBudgets {
    /// Effective policy revision.
    pub revision: TenantPolicyRevisionId,
    /// The tenant's own rules.
    pub tenant: TenantResourcePolicyV1,
    /// The operator's protected rules.
    pub operator: TenantResourcePolicyV1,
    /// The plan's default allowances, each in effect until an operator
    /// budget on the same resource and period replaces it.
    pub plan: TenantResourcePolicyV1,
    /// Measurement published for `revision`; absent until measured.
    pub snapshot: Option<TenantPolicySnapshotV1>,
    /// The subscription's current cycle, which the plan's monthly ingress
    /// allowance covers instead of the calendar month; absent without one.
    pub cycle: Option<(DateTime<Utc>, DateTime<Utc>)>,
    /// Whether the tenant has more members with access than its plan allows, which stops
    /// new covered work until a member is removed or the plan changes.
    pub over_seat_limit: bool,
    /// Whether the workspace is being deleted, which stops all new work.
    pub deleting: bool,
    /// How far the subscription's unpaid renewal has gone; absent without one.
    pub delinquency: Option<DelinquencyStage>,
    /// When this replica read the row.
    pub loaded_at: Instant,
}

impl TenantBudgets {
    /// Decodes one stored policy-and-usage entry row as a replica caches it:
    /// a tenant without a budget carries no measurement.
    ///
    /// # Errors
    /// Returns the internal error when the stored revision is not a UUIDv7.
    fn from_row(row: TenantPolicyEntryRow) -> Result<Self, WyrdError> {
        let has_budget = row.has_budget;
        let mut budgets = Self::measured(row)?;
        if !has_budget {
            budgets.snapshot = None;
        }
        Ok(budgets)
    }

    /// Decodes one stored policy-and-usage entry row with every measurement
    /// it holds, budgeted or not, for a reader that reports use.
    ///
    /// # Errors
    /// Returns the internal error when the stored revision is not a UUIDv7.
    pub fn measured(row: TenantPolicyEntryRow) -> Result<Self, WyrdError> {
        let revision =
            TenantPolicyRevisionId::new(row.revision).map_err(|error| WyrdError::Internal {
                message: format!("stored tenant policy revision is invalid: {error}"),
                details: json!({}),
            })?;
        let ingress_day = row.ingress_day_measured_at.and_then(|measured_at| {
            AccountingPeriod::CalendarDayUtc
                .bounds(row.day_start)
                .map(|(from, to)| IngressUsage {
                    from,
                    to,
                    bytes: u64::try_from(row.ingress_day_bytes.unwrap_or(0)).unwrap_or(0),
                    measured_at,
                    provisional: true,
                })
        });
        let ingress_month = row.ingress_month_measured_at.and_then(|measured_at| {
            AccountingPeriod::CalendarMonthUtc
                .bounds(row.month_start)
                .map(|(from, to)| IngressUsage {
                    from,
                    to,
                    bytes: u64::try_from(row.ingress_month_bytes.unwrap_or(0)).unwrap_or(0),
                    measured_at,
                    provisional: true,
                })
        });
        let storage = row.storage_measured_at.map(|measured_at| UsageStorage {
            stored_bytes: u64::try_from(row.storage_stored_bytes.unwrap_or(0)).unwrap_or(0),
            standalone_bytes: u64::try_from(row.storage_standalone_bytes.unwrap_or(0)).unwrap_or(0),
            measured_at,
            provisional: false,
        });
        let cycle = row.cycle_starts_at.zip(row.cycle_ends_at);
        let ingress_cycle = cycle
            .zip(row.cycle_usage)
            .map(|((from, to), usage)| IngressUsage {
                from,
                to,
                bytes: usage.accepted_bytes.iter().sum(),
                measured_at: usage.measured_at,
                provisional: true,
            });
        let measured = ingress_day.is_some()
            || ingress_month.is_some()
            || ingress_cycle.is_some()
            || storage.is_some();
        let snapshot = measured.then_some(TenantPolicySnapshotV1 {
            policy_revision: revision,
            meter_version: USAGE_METER_VERSION,
            ingress_day,
            ingress_month,
            ingress_cycle,
            storage,
        });
        Ok(Self {
            revision,
            tenant: row.resources.0,
            operator: row.operator_resources.0,
            plan: row.plan_resources.0,
            snapshot,
            cycle,
            over_seat_limit: row.over_seat_limit,
            deleting: row.deleting,
            delinquency: row.delinquency.map(|stage| stage.0),
            loaded_at: Instant::now(),
        })
    }

    /// Whether any source configures any budget; `false` is a Disabled
    /// entry, which never refuses.
    pub fn has_budget(&self) -> bool {
        [&self.tenant, &self.operator, &self.plan]
            .iter()
            .any(|rules| rules.bifrost_ingress.is_some() || rules.object_storage.is_some())
    }

    /// Decides new `resource` work at `now` against every budget in effect.
    ///
    /// A measurement counts only inside its own period, so an exhausted
    /// prior period never refuses the next one; that budget is
    /// [`BudgetDecision::NotMeasured`] until the background refresh
    /// publishes the new period.
    pub fn decide(&self, resource: BudgetedResource, now: DateTime<Utc>) -> BudgetDecision {
        self.budgets(resource, now)
            .filter(|budget| budget.in_effect)
            .map(|budget| budget.decision)
            .max()
            .unwrap_or(BudgetDecision::Unbudgeted)
    }

    /// Every exhausted explicit `reject` budget on `resource` at `now`, from
    /// any source; empty when new work is admitted.
    pub fn violations(
        &self,
        resource: BudgetedResource,
        now: DateTime<Utc>,
    ) -> Vec<ResourceBudgetViolation> {
        self.budgets(resource, now)
            .filter(|budget| budget.in_effect && budget.decision == BudgetDecision::Rejected)
            .filter_map(|budget| budget.violation())
            .collect()
    }

    /// Every budget of every source at `now`, with the one limiting each
    /// resource marked, for the operator's view.
    ///
    /// The limiting budget is the rejecting one with the least remaining
    /// capacity, or the reporting one when none rejects. A tie names the
    /// tenant's own, because raising the platform limit would not lift it.
    pub fn statuses(&self, now: DateTime<Utc>) -> Vec<ResourceBudgetStatus> {
        [
            BudgetedResource::BifrostIngress,
            BudgetedResource::ObjectStorage,
        ]
        .into_iter()
        .flat_map(|resource| {
            let budgets: Vec<Budget> = self.budgets(resource, now).collect();
            let limiting = budgets
                .iter()
                .filter(|budget| budget.in_effect)
                .min_by_key(|budget| {
                    let used = budget.measured.as_ref().map_or(0, |measured| measured.used);
                    (
                        budget.action != BudgetExhaustionAction::Reject,
                        budget.limit.saturating_sub(used),
                    )
                })
                .map(|budget| budget.origin);
            budgets.into_iter().map(move |budget| ResourceBudgetStatus {
                resource,
                origin: budget.origin,
                period: budget.period,
                limit_bytes: budget.limit,
                on_exhaustion: budget.action,
                in_effect: budget.in_effect,
                limiting: limiting == Some(budget.origin),
                state: budget.decision.into(),
            })
        })
        .collect()
    }

    /// Whether an operator budget replaces the plan's on `resource`: both
    /// set one and, for ingress, over the same period.
    fn plan_overridden(&self, resource: BudgetedResource) -> bool {
        match resource {
            BudgetedResource::BifrostIngress => self
                .operator
                .bifrost_ingress
                .as_ref()
                .zip(self.plan.bifrost_ingress.as_ref())
                .is_some_and(|(operator, plan)| operator.period == plan.period),
            BudgetedResource::ObjectStorage => self.operator.object_storage.is_some(),
        }
    }

    /// Every budget on `resource` from every source, each decided at `now`;
    /// a plan default an operator budget replaces is not in effect.
    fn budgets(
        &self,
        resource: BudgetedResource,
        now: DateTime<Utc>,
    ) -> impl Iterator<Item = Budget> + '_ {
        [
            (BudgetOrigin::Tenant, &self.tenant),
            (BudgetOrigin::Operator, &self.operator),
            (BudgetOrigin::Plan, &self.plan),
        ]
        .into_iter()
        .filter_map(move |(origin, rules)| {
            let (measured, limit, action, period) = match resource {
                BudgetedResource::BifrostIngress => {
                    let budget = rules.bifrost_ingress.as_ref()?;
                    let in_cycle = origin == BudgetOrigin::Plan
                        && budget.period == AccountingPeriod::CalendarMonthUtc
                        && self.cycle.is_some();
                    (
                        if in_cycle {
                            self.cycle_ingress(now)
                        } else {
                            self.ingress(budget.period, now)
                        },
                        budget.bytes.get(),
                        budget.on_exhaustion,
                        Some(budget.period),
                    )
                }
                BudgetedResource::ObjectStorage => {
                    let budget = rules.object_storage.as_ref()?;
                    let measured = self
                        .snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.storage.as_ref())
                        .map(|storage| Measured {
                            used: storage.standalone_bytes,
                            at: storage.measured_at,
                            period: None,
                        });
                    (measured, budget.bytes.get(), budget.on_exhaustion, None)
                }
            };
            let ttl = match resource {
                BudgetedResource::BifrostIngress => chrono::TimeDelta::minutes(5),
                BudgetedResource::ObjectStorage => chrono::TimeDelta::hours(2),
            };
            let decision = match &measured {
                None => BudgetDecision::NotMeasured,
                Some(measured) if now.signed_duration_since(measured.at) > ttl => {
                    let label = match resource {
                        BudgetedResource::BifrostIngress => "bifrost_ingress",
                        BudgetedResource::ObjectStorage => "object_storage",
                    };
                    metrics::counter!(
                        "wyrd_tenant_budget_snapshot_stale_total",
                        "resource" => label
                    )
                    .increment(1);
                    BudgetDecision::NotMeasured
                }
                Some(measured) if measured.used < limit => BudgetDecision::Within,
                Some(_) if action == BudgetExhaustionAction::Reject => BudgetDecision::Rejected,
                Some(_) => BudgetDecision::ExhaustedReported,
            };
            Some(Budget {
                resource,
                origin,
                period,
                limit,
                action,
                in_effect: origin != BudgetOrigin::Plan || !self.plan_overridden(resource),
                measured,
                decision,
            })
        })
    }

    /// Bytes measured in the `period` containing `now`, if measured.
    fn ingress(&self, period: AccountingPeriod, now: DateTime<Utc>) -> Option<Measured> {
        let snapshot = self.snapshot.as_ref()?;
        let slot = match period {
            AccountingPeriod::CalendarDayUtc => snapshot.ingress_day.as_ref(),
            AccountingPeriod::CalendarMonthUtc => snapshot.ingress_month.as_ref(),
        }?;
        (slot.from <= now && now < slot.to).then_some(Measured {
            used: slot.bytes,
            at: slot.measured_at,
            period: Some((Some(period), slot.from, slot.to)),
        })
    }

    /// Bytes measured in the subscription cycle containing `now`, if measured.
    fn cycle_ingress(&self, now: DateTime<Utc>) -> Option<Measured> {
        let slot = self.snapshot.as_ref()?.ingress_cycle.as_ref()?;
        (slot.from <= now && now < slot.to).then_some(Measured {
            used: slot.bytes,
            at: slot.measured_at,
            period: Some((None, slot.from, slot.to)),
        })
    }
}

/// A measured use one budget is decided against.
struct Measured {
    /// Measured bytes.
    used: u64,
    /// When they were measured.
    at: DateTime<Utc>,
    /// The measured bounds, with the calendar period they are unless they are
    /// a subscription cycle; `None` for object capacity.
    period: Option<(Option<AccountingPeriod>, DateTime<Utc>, DateTime<Utc>)>,
}

/// One source's budget on one resource, decided.
struct Budget {
    /// Resource the budget covers.
    resource: BudgetedResource,
    /// Source of the budget.
    origin: BudgetOrigin,
    /// The ingress budget's period; `None` for object capacity.
    period: Option<AccountingPeriod>,
    /// The budget's limit in bytes.
    limit: u64,
    /// What admission does once it is exhausted.
    action: BudgetExhaustionAction,
    /// Whether admission applies it; an overridden plan default does not.
    in_effect: bool,
    /// The use it was decided against; `None` until measured.
    measured: Option<Measured>,
    /// The decision.
    decision: BudgetDecision,
}

impl Budget {
    /// The public violation of a [`BudgetDecision::Rejected`] budget.
    fn violation(&self) -> Option<ResourceBudgetViolation> {
        let measured = self.measured.as_ref()?;
        let (period, period_from, period_to) = measured
            .period
            .map_or((None, None, None), |(period, from, to)| {
                (period, Some(from), Some(to))
            });
        Some(ResourceBudgetViolation {
            resource: self.resource,
            origin: self.origin,
            used_bytes: measured.used,
            limit_bytes: self.limit,
            measured_at: measured.at,
            period,
            period_from,
            period_to,
        })
    }
}

/// The refusal of a workspace whose unpaid renewal reached `stage`.
fn unpaid(stage: DelinquencyStage) -> WyrdError {
    let message = match stage {
        DelinquencyStage::Grace | DelinquencyStage::Restricted => {
            "the workspace's payment is overdue, so new work is refused; reading, export and \
             cleanup still work, and an administrator can resolve the payment"
        }
        DelinquencyStage::Closed => {
            "the workspace's subscription closed unpaid; only administrators can still export \
             data, clean up, pay, or start a new subscription"
        }
        DelinquencyStage::Review => {
            "the workspace's recovery period ended and it awaits operator review; nothing was \
             erased because of the unpaid balance"
        }
    };
    WyrdError::SubscriptionUnpaid {
        message: message.to_owned(),
        details: json!({ "stage": stage }),
    }
}

/// One cached tenant and the fill that wrote it.
struct Cached {
    /// Order of the fill; a later fill replaces an earlier one only.
    fill: u64,
    /// The tenant's budgets.
    budgets: Arc<TenantBudgets>,
}

/// One cache read's place in fill order, and the listener session and hint
/// count it began under.
struct Fill {
    /// Listener session at the start of the read.
    session: u64,
    /// Hints heard before the read.
    heard: u64,
    /// Fill order of the read.
    order: u64,
}

/// Process-wide tenant budget cache; see the module docs.
pub struct TenantPolicies {
    /// Cached tenants, least recently used evicted first.
    entries: Mutex<LruCache<DataTenantId, Cached>>,
    /// Cached tenants a hint or reconciliation marked for a pull.
    dirty: Mutex<HashSet<DataTenantId>>,
    /// The cold read in flight per tenant, shared by concurrent misses.
    loads: Flights<DataTenantId, Result<Option<Arc<TenantBudgets>>, WyrdError>>,
    /// Fill order source.
    fills: AtomicU64,
    /// Hints heard; a miss whose read overlapped one is pulled again.
    heard: AtomicU64,
    /// Listener sessions started; a fill read in an earlier session is not
    /// kept, since hints during the gap went unheard.
    sessions: AtomicU64,
    /// Whether the listener is live; fills are kept only while it is.
    live: watch::Sender<bool>,
    /// Per-pod in-memory Scribe ingress counter synced to
    /// `wyrd.tenant_ingress_budget_usage`.
    ingress_budget: Arc<ingress_budget::IngressBudgetTracker>,
    /// Whether the deployment sells subscriptions; without one no workspace is
    /// ever closed, so reads are admitted without looking.
    sells_plans: bool,
}

impl Default for TenantPolicies {
    /// An empty cache that keeps nothing until its listener is live.
    fn default() -> Self {
        Self {
            entries: Mutex::new(LruCache::new(TENANTS)),
            dirty: Mutex::new(HashSet::new()),
            loads: Flights::default(),
            fills: AtomicU64::new(0),
            heard: AtomicU64::new(0),
            sessions: AtomicU64::new(0),
            live: watch::Sender::new(false),
            ingress_budget: Arc::new(ingress_budget::IngressBudgetTracker::new()),
            sells_plans: false,
        }
    }
}

impl TenantPolicies {
    /// An empty cache for a deployment that `sells_plans`, or does not.
    #[must_use]
    pub fn new(sells_plans: bool) -> Self {
        Self {
            sells_plans,
            ..Self::default()
        }
    }

    /// Returns this pod's real-time Scribe ingress budget tracker.
    #[must_use]
    pub fn ingress_budget(&self) -> &Arc<ingress_budget::IngressBudgetTracker> {
        &self.ingress_budget
    }
}

impl TenantPolicies {
    /// Locks the entries; a poisoned lock is recovered, because every holder
    /// leaves them consistent before anything under it could panic.
    fn entries(&self) -> MutexGuard<'_, LruCache<DataTenantId, Cached>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Locks the dirty set, recovering a poisoned lock like [`Self::entries`].
    fn dirty(&self) -> MutexGuard<'_, HashSet<DataTenantId>> {
        self.dirty.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `tenant`'s budgets: from the cache with no SQL, or else from one
    /// policy-and-snapshot read shared by every concurrent miss.
    ///
    /// `None` means the tenant has no policy row (it does not exist); the
    /// caller's tenancy rules decide what that means, and nothing is cached.
    ///
    /// # Errors
    /// Returns the retryable `ServiceUnavailable` when the cold read fails;
    /// unknown configuration is never taken as budget-free.
    pub async fn budgets(
        &self,
        operator: &OperatorPool,
        tenant: DataTenantId,
    ) -> Result<Option<Arc<TenantBudgets>>, WyrdError> {
        if let Some(cached) = self.entries().get(&tenant) {
            return Ok(Some(Arc::clone(&cached.budgets)));
        }
        self.loads
            .share(tenant, async {
                if let Some(cached) = self.entries().get(&tenant) {
                    return Ok(Some(Arc::clone(&cached.budgets)));
                }
                self.load(operator, tenant).await
            })
            .await
    }

    /// Admits new work using `resources` for `tenant`, the one budget check
    /// every capability owner makes before accepting new covered work.
    ///
    /// The caller names the resources from its trusted operation; accepted
    /// work, its results, accounting, maintenance and cleanup never call
    /// this. Answers from [`Self::budgets`], so a cached tenant costs no SQL.
    /// An unbudgeted, within-budget, not yet measured or tracking-only
    /// exhausted budget admits; tracking is reported by the usage and policy
    /// reads, not here. A tenant with no policy row is unbudgeted.
    ///
    /// A tenant over its plan's seats is refused whatever it uses, so an
    /// ordinary write asks with no `resources`. Reads, cleanup, access
    /// administration and plan changes never call this, so an administrator can
    /// always recover. So is a tenant restricted for nonpayment, until it pays;
    /// paying lifts only that, and every other limit still applies.
    ///
    /// # Errors
    /// Returns `WYRD_AUTH_403_WORKSPACE_DELETING` for a workspace being
    /// deleted, `WYRD_AUTH_402_SUBSCRIPTION_UNPAID` once an unpaid renewal's
    /// grace period ended, `WYRD_AUTH_409_MEMBER_LIMIT_REACHED` over the plan's seats,
    /// `WYRD_USAGE_429_BUDGET_EXCEEDED` listing every exhausted explicit `reject` budget on any of `resources`, and the retryable
    /// `ServiceUnavailable` when there is no operator pool or the cold read
    /// fails.
    pub async fn admit(
        &self,
        operator: Option<&OperatorPool>,
        tenant: DataTenantId,
        resources: &[BudgetedResource],
    ) -> Result<(), WyrdError> {
        self.decide(operator, tenant, resources).await?
    }

    /// Decides [`Self::admit`], keeping the policy's answer apart from having
    /// none, for background work that settles a refusal but retries an outage.
    ///
    /// The inner error is any refusal [`Self::admit`] documents: the policy was
    /// read and rejects this work.
    ///
    /// # Errors
    /// Returns the retryable `ServiceUnavailable` when there is no operator
    /// pool or the cold read fails, so nothing was decided.
    pub async fn decide(
        &self,
        operator: Option<&OperatorPool>,
        tenant: DataTenantId,
        resources: &[BudgetedResource],
    ) -> Result<Result<(), WyrdError>, WyrdError> {
        let operator =
            operator.ok_or_else(|| unavailable("no operator pool reads tenant policy"))?;
        let Some(budgets) = self.budgets(operator, tenant).await? else {
            return Ok(Ok(()));
        };
        if budgets.deleting {
            return Ok(Err(WyrdError::WorkspaceDeleting {
                message: "the workspace is being deleted and accepts no new work".to_owned(),
                details: json!({}),
            }));
        }
        if let Some(stage) = budgets
            .delinquency
            .filter(|stage| *stage >= DelinquencyStage::Restricted)
        {
            return Ok(Err(unpaid(stage)));
        }
        if budgets.over_seat_limit {
            return Ok(Err(WyrdError::MemberLimitReached {
                message: "the workspace has more members than its plan allows, so changes and new \
                          work are refused; an administrator can revoke members' access or \
                          change the plan"
                    .to_owned(),
                details: json!({ "limit": "member_limit" }),
            }));
        }
        let now = Utc::now();
        let violations: Vec<_> = resources
            .iter()
            .flat_map(|resource| budgets.violations(*resource, now))
            .collect();
        if violations.is_empty() {
            return Ok(Ok(()));
        }
        Ok(Err(WyrdError::ResourceBudgetExceeded {
            message: "an exhausted tenant resource budget rejects new work".to_owned(),
            details: json!({ "violations": violations }),
        }))
    }

    /// Admits any request of `principal`, reads and cleanup included, against its
    /// workspace's unpaid subscription.
    ///
    /// Once that closed only administrators, who hold `policy:write`, get in;
    /// once self-service recovery ended nobody does, except for what `needed`
    /// says a workspace under review keeps. Answers from [`Self::budgets`], so a
    /// cached tenant costs no SQL, and without looking on a deployment that sells
    /// no plans.
    ///
    /// # Errors
    /// Returns `WYRD_AUTH_402_SUBSCRIPTION_UNPAID` for a refused request, and the
    /// retryable `ServiceUnavailable` when there is no operator pool or the cold
    /// read fails.
    pub async fn admit_caller(
        &self,
        operator: Option<&OperatorPool>,
        principal: &Principal,
        needed: ReviewAccess,
    ) -> Result<(), WyrdError> {
        if !self.sells_plans {
            return Ok(());
        }
        let operator =
            operator.ok_or_else(|| unavailable("no operator pool reads tenant policy"))?;
        let budgets = self.budgets(operator, principal.tenant_id).await?;
        let stage = budgets.as_ref().and_then(|budgets| budgets.delinquency);
        let admitted = match stage {
            None | Some(DelinquencyStage::Grace | DelinquencyStage::Restricted) => return Ok(()),
            Some(DelinquencyStage::Closed) => principal
                .effective_permissions
                .contains(&Permission::policy_write()),
            Some(DelinquencyStage::Review) => match needed {
                ReviewAccess::None => false,
                ReviewAccess::ReadSubscription => true,
                ReviewAccess::RecoverDeletion => budgets.is_some_and(|budgets| budgets.deleting),
            },
        };
        match stage {
            Some(stage) if !admitted => Err(unpaid(stage)),
            _ => Ok(()),
        }
    }

    /// The Gate's admission for new public Bifrost writes: [`Self::admit`]
    /// on [`BudgetedResource::BifrostIngress`] through `operator`.
    #[must_use]
    pub fn ingress_admission(
        self: &Arc<Self>,
        operator: OperatorPool,
    ) -> bifrost_oracle::gate::IngressAdmission {
        let policies = Arc::clone(self);
        Arc::new(move |tenant| {
            let policies = Arc::clone(&policies);
            let operator = operator.clone();
            Box::pin(async move {
                policies
                    .admit(Some(&operator), tenant, &[BudgetedResource::BifrostIngress])
                    .await
            })
        })
    }

    /// Seeds `used_bytes` into `wyrd.tenant_ingress_budget_usage` (current UTC
    /// day and month) and `wyrd.tenant_storage_summary`, then replaces
    /// `tenant`'s own resource rules with `resources`, and waits until this
    /// replica answers from the new revision.
    ///
    /// The rules commit last, and a replica reads rules and totals in one
    /// statement, so serving the new revision proves it serves the seeded
    /// totals. Ingress may already read above `used_bytes`: a running server's
    /// sync adds its own accepted bytes, audit rows included.
    ///
    /// # Panics
    /// Panics when the tenant has no policy, a write fails, or the replica
    /// does not serve the new revision within ten seconds.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn set_usage_for_test(
        &self,
        postgres: &ServerPostgres,
        tenant: DataTenantId,
        resources: &TenantResourcePolicyV1,
        used_bytes: u64,
    ) {
        use wyrd_sql::queries::tenant_policies::{
            IngressBudgetWrite, ResourceWrite, TenantStorageSummaryRow,
            sync_tenant_ingress_budget_usage, tenant_policy, upsert_tenant_storage_summary,
            write_resources,
        };

        let operator = postgres.operator_pool().expect("an operator pool");
        let now = Utc::now();
        let (day_start, _) = AccountingPeriod::CalendarDayUtc
            .bounds(now)
            .expect("day bounds");
        let (month_start, _) = AccountingPeriod::CalendarMonthUtc
            .bounds(now)
            .expect("month bounds");
        let signed = i64::try_from(used_bytes).unwrap_or(i64::MAX);
        sqlx::query("DELETE FROM wyrd.tenant_ingress_budget_usage WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(operator.pool())
            .await
            .expect("clears prior test ingress rows");
        sync_tenant_ingress_budget_usage(
            &operator,
            Uuid::now_v7(),
            &[
                IngressBudgetWrite {
                    data_tenant_id: tenant.as_uuid(),
                    period_kind: "calendar_day_utc",
                    period_start: day_start,
                    bytes: signed,
                },
                IngressBudgetWrite {
                    data_tenant_id: tenant.as_uuid(),
                    period_kind: "calendar_month_utc",
                    period_start: month_start,
                    bytes: signed,
                },
            ],
            day_start,
            month_start,
        )
        .await
        .expect("seeds ingress budget usage");
        let summary = TenantStorageSummaryRow {
            data_tenant_id: tenant.as_uuid(),
            standalone_bytes: signed,
            bifrost_bytes: 0,
            stored_bytes: signed,
            measured_at: now,
        };
        upsert_tenant_storage_summary(&operator, &summary)
            .await
            .expect("seeds storage summary");
        let mut conn = postgres.tenant_conn(tenant).await.expect("tenant connects");
        let current = tenant_policy(&mut conn, tenant)
            .await
            .expect("policy reads")
            .expect("the tenant has a policy");
        let revision = write_resources(
            &mut conn,
            tenant,
            current.revision,
            ResourceWrite::Tenant(resources),
        )
        .await
        .expect("policy writes")
        .expect("the revision is current")
        .revision;
        conn.commit().await.expect("policy commits");
        let expected_rev = TenantPolicyRevisionId::new(revision).expect("a v7 revision");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let served = self.budgets(&operator, tenant).await.expect("budgets read");
            if served
                .as_ref()
                .is_some_and(|budgets| budgets.revision == expected_rev)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the replica serves the new revision: {served:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Drops every cached tenant, as an eviction does, so each tenant's next
    /// budget question is a cold read.
    #[cfg(any(test, feature = "test-support"))]
    pub fn forget_for_test(&self) {
        self.entries().clear();
        self.dirty().clear();
    }

    /// The listener and bounded pulls of [`Self::refresh_worker`] without its
    /// refresh calculations, which hold a clone of `state`: a fixture that
    /// later takes `state`'s owners back keeps fills cached through this.
    ///
    /// # Panics
    /// Panics when `state` has no operator pool.
    #[cfg(any(test, feature = "test-support"))]
    pub fn follow_for_test(
        self: &Arc<Self>,
        postgres: &ServerPostgres,
        shutdown: CancellationToken,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let postgres = postgres.wyrd();
        let operator = postgres
            .operator_pool()
            .expect("the fixture has an operator pool");
        let listener = postgres.listener(POLICY_CHANNEL);
        let cache = Arc::clone(self);
        async move {
            tokio::select! {
                () = listener.watch(
                    shutdown.clone(),
                    |live| cache.listening(live),
                    |payload| cache.changed(payload),
                ) => {}
                () = cache.run(&operator, shutdown.clone()) => {}
            }
        }
    }

    /// Waits until the listener is live.
    ///
    /// # Panics
    /// Panics if the cache's own watch sender is gone, which cannot happen
    /// while `self` is borrowed.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn listening_for_test(&self) {
        self.live
            .subscribe()
            .wait_for(|live| *live)
            .await
            .expect("the cache owns its sender");
    }

    /// Caches `tenant` the way a replica's first admitted call does, so a
    /// caller measuring the warm path sees no policy SQL: waits for the
    /// listener of [`Self::refresh_worker`], since a fill is kept only while
    /// it is live, then reads the tenant once.
    ///
    /// # Panics
    /// Panics when the read fails, the tenant has no policy, or the listener
    /// restarted during the read, so the fill was not kept.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn warm_for_test(&self, operator: &OperatorPool, tenant: DataTenantId) {
        self.listening_for_test().await;
        self.budgets(operator, tenant)
            .await
            .expect("budgets read")
            .expect("the tenant has a policy");
        assert!(
            self.entries().contains(&tenant),
            "the replica caches the tenant"
        );
    }

    /// Reads `tenant` cold and caches it while the listener is live.
    async fn load(
        &self,
        operator: &OperatorPool,
        tenant: DataTenantId,
    ) -> Result<Option<Arc<TenantBudgets>>, WyrdError> {
        let fill = self.begin_fill();
        let row = tenant_policy_entries(operator, &[tenant.as_uuid()])
            .await
            .map_err(unavailable)?
            .into_iter()
            .next();
        let Some(row) = row else {
            return Ok(None);
        };
        let budgets = Arc::new(TenantBudgets::from_row(row)?);
        self.keep(tenant, &fill, Arc::clone(&budgets), true);
        Ok(Some(budgets))
    }

    /// Orders a read about to start against every other fill and records
    /// the listener session and hints it starts under.
    fn begin_fill(&self) -> Fill {
        Fill {
            session: self.sessions.load(Ordering::Acquire),
            heard: self.heard.load(Ordering::Acquire),
            order: self.fills.fetch_add(1, Ordering::AcqRel),
        }
    }

    /// Stores `budgets`, read by `fill`, as `tenant`'s entry.
    ///
    /// Nothing is kept unless the listener has stayed live since the read
    /// began, since a change in a listener gap went unheard; and a fill
    /// never replaces a later one, so a late read cannot restore an obsolete
    /// result. Only a cold read (`insert`) adds an absent tenant: a
    /// background pull never revives an evicted one. A cold read that
    /// overlapped a hint, which an uncached tenant does not record, is
    /// marked for the next pull.
    fn keep(&self, tenant: DataTenantId, fill: &Fill, budgets: Arc<TenantBudgets>, insert: bool) {
        if !*self.live.borrow() || self.sessions.load(Ordering::Acquire) != fill.session {
            return;
        }
        let mut entries = self.entries();
        let cached = Cached {
            fill: fill.order,
            budgets,
        };
        match entries.peek_mut(&tenant) {
            Some(current) if current.fill > fill.order => return,
            Some(current) => *current = cached,
            None if insert => {
                entries.put(tenant, cached);
            }
            None => return,
        }
        drop(entries);
        if insert && self.heard.load(Ordering::Acquire) != fill.heard {
            self.dirty().insert(tenant);
        }
    }

    /// Applies a committed change hint: a cached tenant is marked for the
    /// next pull. The payload is a hint; no policy value is taken from it.
    pub fn changed(&self, payload: &str) {
        self.heard.fetch_add(1, Ordering::AcqRel);
        let Some(tenant) = Uuid::parse_str(payload)
            .ok()
            .and_then(|tenant| DataTenantId::new(tenant).ok())
        else {
            return;
        };
        if self.entries().contains(&tenant) {
            self.dirty().insert(tenant);
        }
    }

    /// Records the listener's state. Losing it drops every entry, since
    /// changes until it listens again go unheard; reads meanwhile are served
    /// uncached.
    pub fn listening(&self, live: bool) {
        self.sessions.fetch_add(1, Ordering::AcqRel);
        self.live.send_replace(live);
        if !live {
            self.entries().clear();
            self.dirty().clear();
        }
    }

    /// Reads up to [`PULL_BATCH`] dirty tenants in one statement and replaces
    /// the ones still cached; a tenant whose row is gone is dropped. On
    /// failure the entries stay and the tenants stay dirty.
    async fn pull(&self, operator: &OperatorPool) {
        let tenants: Vec<DataTenantId> = {
            let mut dirty = self.dirty();
            let taken: Vec<DataTenantId> = dirty.iter().take(PULL_BATCH).copied().collect();
            for tenant in &taken {
                dirty.remove(tenant);
            }
            taken
        };
        if tenants.is_empty() {
            return;
        }
        let fill = self.begin_fill();
        let keys: Vec<Uuid> = tenants.iter().map(DataTenantId::as_uuid).collect();
        let rows = match tenant_policy_entries(operator, &keys).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(error = %error, tenants = tenants.len(), "tenant policy pull failed");
                self.dirty().extend(tenants);
                return;
            }
        };
        let mut read = std::collections::HashMap::with_capacity(rows.len());
        for row in rows {
            let tenant = row.data_tenant_id;
            match TenantBudgets::from_row(row) {
                Ok(budgets) => {
                    read.insert(tenant, Arc::new(budgets));
                }
                Err(error) => {
                    tracing::warn!(tenant = %tenant, error = %error, "tenant policy row is invalid");
                }
            }
        }
        for tenant in tenants {
            match read.remove(&tenant.as_uuid()) {
                Some(budgets) => self.keep(tenant, &fill, budgets, false),
                None => {
                    self.entries().pop(&tenant);
                }
            }
        }
    }

    /// The engine worker that keeps this cache current: one listener on
    /// [`POLICY_CHANNEL`] plus the bounded dirty-tenant pull loop, all until
    /// `shutdown`. `None` without an operator pool, since every read here is
    /// cross-tenant; budget questions then fail closed as unavailable.
    pub fn refresh_worker(
        self: &Arc<Self>,
        postgres: &ServerPostgres,
        shutdown: CancellationToken,
    ) -> Option<EngineWorker> {
        let postgres = postgres.wyrd();
        let operator = postgres.operator_pool()?;
        let listener = postgres.listener(POLICY_CHANNEL);
        let cache = Arc::clone(self);
        Some((
            "tenant_policy_cache",
            Box::pin(async move {
                tokio::select! {
                    () = listener.watch(
                        shutdown.clone(),
                        |live| cache.listening(live),
                        |payload| cache.changed(payload),
                    ) => {}
                    () = cache.run(&operator, shutdown.clone()) => {}
                }
            }),
        ))
    }

    /// Marks every cached tenant, Disabled entries included, for a pull, so
    /// a dropped hint heals.
    fn reconcile(&self) {
        let cached: Vec<DataTenantId> = self.entries().iter().map(|(tenant, _)| *tenant).collect();
        self.dirty().extend(cached);
    }

    /// Pulls dirty tenants every [`PULL_EVERY`] and marks every cached
    /// tenant dirty every [`RECONCILE_EVERY`], until `shutdown`. Hints only
    /// mark tenants; they never start a read themselves.
    pub async fn run(&self, operator: &OperatorPool, shutdown: CancellationToken) {
        let mut reconciled = Instant::now();
        let mut tick = tokio::time::interval(PULL_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = tick.tick() => {}
            }
            if reconciled.elapsed() >= RECONCILE_EVERY {
                reconciled = Instant::now();
                self.reconcile();
            }
            self.pull(operator).await;
        }
    }
}

/// Advances `tenant`'s policy revision in `conn`, the tenant transaction
/// that also writes a policy section stored outside the policy row
/// (retention), so the section and its revision commit together or not at
/// all. The policy row stays locked until `conn` ends, serializing every
/// policy writer of the tenant.
///
/// # Errors
/// Returns the retryable `ServiceUnavailable` when the write fails or the
/// tenant has no policy row.
pub async fn advance_revision(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<(), WyrdError> {
    advance(conn, tenant)
        .await
        .map_err(unavailable)?
        .map(|_| ())
        .ok_or_else(|| unavailable("tenant has no policy row"))
}

/// The retryable refusal when the policy store cannot be read.
pub fn unavailable(error: impl std::fmt::Display) -> WyrdError {
    tracing::warn!(error = %error, "tenant policy store unavailable");
    WyrdError::ServiceUnavailable {
        message: "tenant policy is unavailable; retry shortly".to_owned(),
        details: json!({}),
    }
}

/// Convert one stored pricing row into its wire revision.
///
/// # Errors
/// Returns `Internal` for an invalid stored tenant or revision id.
pub fn pricing(row: UsagePricingRow) -> Result<UsagePricingRevision, WyrdError> {
    let internal = |error: &dyn std::fmt::Display| WyrdError::Internal {
        message: format!("stored usage pricing revision is invalid: {error}"),
        details: json!({}),
    };
    Ok(UsagePricingRevision {
        tenant_id: DataTenantId::new(row.data_tenant_id).map_err(|error| internal(&error))?,
        revision: UsagePricingRevisionId::new(row.revision).map_err(|error| internal(&error))?,
        effective_from: row.effective_from,
        document: row.document.0,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::num::NonZeroU64;
    use std::sync::Arc;
    use std::time::Instant;

    use chrono::{DateTime, TimeZone as _, Utc};
    use uuid::Uuid;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::accounting::{AccountingPeriod, BudgetExhaustionAction};
    use wyrd_spec::ids::TenantPolicyRevisionId;
    use wyrd_spec::subscription::DelinquencyStage;
    use wyrd_spec::tenant_policy::{
        IngressBudget, IngressUsage, StorageCapacityBudget, TenantPolicySnapshotV1,
        TenantResourcePolicyV1,
    };
    use wyrd_spec::usage::UsageStorage;

    use wyrd_spec::tenant_policy::{BudgetOrigin, BudgetState, BudgetedResource};

    use super::{BudgetDecision, TenantBudgets, TenantPolicies};

    /// `at` hours into 2026-11-30 UTC.
    fn hour(at: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0)
            .single()
            .expect("valid instant")
            + chrono::Duration::hours(i64::from(at))
    }

    /// A daily ingress budget of `bytes`.
    fn daily(bytes: u64, on_exhaustion: BudgetExhaustionAction) -> TenantResourcePolicyV1 {
        TenantResourcePolicyV1 {
            bifrost_ingress: Some(IngressBudget {
                period: AccountingPeriod::CalendarDayUtc,
                bytes: NonZeroU64::new(bytes).expect("non-zero"),
                on_exhaustion,
            }),
            ..TenantResourcePolicyV1::default()
        }
    }

    /// Stored Bifrost bytes every measurement carries beside its standalone
    /// bytes, which object capacity must not count.
    const BIFROST_BYTES: u64 = 1_000_000;

    /// Budgets of both sources with 2026-11-30's measured ingress and
    /// standalone bytes, when measured.
    fn budgets(
        tenant: TenantResourcePolicyV1,
        operator: TenantResourcePolicyV1,
        measured: Option<(u64, u64)>,
    ) -> TenantBudgets {
        let revision = TenantPolicyRevisionId::new(Uuid::now_v7()).expect("v7 revision");
        TenantBudgets {
            revision,
            tenant,
            operator,
            plan: TenantResourcePolicyV1::default(),
            snapshot: measured.map(|(ingress, standalone)| TenantPolicySnapshotV1 {
                policy_revision: revision,
                meter_version: 1,
                ingress_day: Some(IngressUsage {
                    from: hour(0),
                    to: hour(24),
                    bytes: ingress,
                    measured_at: hour(12),
                    provisional: true,
                }),
                ingress_month: None,
                ingress_cycle: None,
                storage: Some(UsageStorage {
                    stored_bytes: standalone + BIFROST_BYTES,
                    standalone_bytes: standalone,
                    measured_at: hour(12),
                    provisional: true,
                }),
            }),
            cycle: None,
            over_seat_limit: false,
            deleting: false,
            delinquency: None,
            loaded_at: Instant::now(),
        }
    }

    /// A plan's monthly allowance is measured over the subscription's own cycle,
    /// which spans two calendar months, and never over the month; the
    /// workspace's own monthly budget still is.
    ///
    /// # Panics
    /// Panics when a budget is decided from the other's measurement.
    #[test]
    fn a_plan_allowance_is_measured_over_its_cycle() {
        let monthly = |bytes| {
            let mut rules = daily(bytes, BudgetExhaustionAction::Reject);
            if let Some(budget) = &mut rules.bifrost_ingress {
                budget.period = AccountingPeriod::CalendarMonthUtc;
            }
            rules
        };
        let usage = |from, to, bytes| IngressUsage {
            from: hour(from),
            to: hour(to),
            bytes,
            measured_at: hour(12),
            provisional: true,
        };
        let mut budgets = budgets(
            TenantResourcePolicyV1::default(),
            TenantResourcePolicyV1::default(),
            Some((0, 0)),
        );
        budgets.plan = monthly(100);
        budgets.cycle = Some((hour(10), hour(700)));
        let snapshot = budgets.snapshot.as_mut().expect("measured");
        snapshot.ingress_month = Some(usage(0, 24, 100));
        snapshot.ingress_cycle = Some(usage(10, 700, 99));
        let decide =
            |budgets: &TenantBudgets| budgets.decide(BudgetedResource::BifrostIngress, hour(12));
        assert_eq!(decide(&budgets), BudgetDecision::Within);
        budgets.tenant = monthly(100);
        assert_eq!(decide(&budgets), BudgetDecision::Rejected);
    }

    /// A measurement answers only inside its own period: an exhausted day
    /// refuses that day and is not measured the next, never refused.
    #[test]
    fn ingress_counts_only_inside_its_measured_period() {
        let reject = || daily(100, BudgetExhaustionAction::Reject);
        let none = TenantResourcePolicyV1::default;
        let decide =
            |budgets: &TenantBudgets, at| budgets.decide(BudgetedResource::BifrostIngress, at);

        let exhausted = budgets(reject(), none(), Some((100, 0)));
        assert_eq!(decide(&exhausted, hour(12)), BudgetDecision::Rejected);
        assert_eq!(decide(&exhausted, hour(24)), BudgetDecision::NotMeasured);
        assert_eq!(
            decide(&budgets(reject(), none(), Some((99, 0))), hour(12)),
            BudgetDecision::Within
        );
        assert_eq!(
            decide(&budgets(reject(), none(), None), hour(12)),
            BudgetDecision::NotMeasured
        );
    }

    /// Both sources apply and the most severe answer wins; a tracking budget
    /// reports instead of refusing; no budget is unbudgeted and disabled.
    #[test]
    fn sources_combine_to_the_most_severe_decision() {
        let tracking = daily(100, BudgetExhaustionAction::AllowAndReport);
        let decide =
            |budgets: TenantBudgets| budgets.decide(BudgetedResource::BifrostIngress, hour(12));

        assert_eq!(
            decide(budgets(
                tracking.clone(),
                daily(1_000, BudgetExhaustionAction::Reject),
                Some((150, 0))
            )),
            BudgetDecision::ExhaustedReported
        );
        assert_eq!(
            decide(budgets(
                tracking.clone(),
                daily(150, BudgetExhaustionAction::Reject),
                Some((150, 0))
            )),
            BudgetDecision::Rejected
        );

        let storage = TenantResourcePolicyV1 {
            object_storage: Some(StorageCapacityBudget {
                bytes: NonZeroU64::new(10).expect("non-zero"),
                on_exhaustion: BudgetExhaustionAction::Reject,
            }),
            ..TenantResourcePolicyV1::default()
        };
        let stored = budgets(
            TenantResourcePolicyV1::default(),
            storage.clone(),
            Some((0, 10)),
        );
        assert_eq!(
            stored.decide(BudgetedResource::ObjectStorage, hour(12)),
            BudgetDecision::Rejected
        );
        assert_eq!(
            stored.decide(BudgetedResource::BifrostIngress, hour(12)),
            BudgetDecision::Unbudgeted
        );

        assert_eq!(
            budgets(
                TenantResourcePolicyV1::default(),
                storage.clone(),
                Some((0, 9))
            )
            .decide(BudgetedResource::ObjectStorage, hour(12)),
            BudgetDecision::Within,
            "stored Bifrost files do not consume object capacity"
        );

        let disabled = budgets(
            TenantResourcePolicyV1::default(),
            TenantResourcePolicyV1::default(),
            None,
        );
        assert!(!disabled.has_budget());
        assert_eq!(
            disabled.decide(BudgetedResource::ObjectStorage, hour(12)),
            BudgetDecision::Unbudgeted
        );

        let members = || TenantResourcePolicyV1 {
            member_limit: Some(std::num::NonZeroU32::MIN),
            ..TenantResourcePolicyV1::default()
        };
        let limited = budgets(members(), members(), Some((1_000, 1_000)));
        assert!(!limited.has_budget(), "a member limit is not a byte budget");
        for resource in [
            BudgetedResource::BifrostIngress,
            BudgetedResource::ObjectStorage,
        ] {
            assert_eq!(
                limited.decide(resource, hour(12)),
                BudgetDecision::Unbudgeted,
                "a member limit never decides byte usage"
            );
        }
    }

    /// An operator budget replaces the plan default for the same resource and
    /// period only, a tighter tenant rule limits either way, and the named
    /// limiting budget is the one that refuses.
    ///
    /// # Panics
    /// Panics when another budget refuses or is named as limiting.
    #[test]
    fn an_operator_override_replaces_only_the_plan_default_it_names() {
        let reject = |bytes| daily(bytes, BudgetExhaustionAction::Reject);
        let none = TenantResourcePolicyV1::default;
        let evaluate = |tenant, operator, plan| {
            let mut budgets = budgets(tenant, operator, Some((50, 0)));
            budgets.plan = plan;
            let refused: Vec<_> = budgets
                .violations(BudgetedResource::BifrostIngress, hour(12))
                .into_iter()
                .map(|violation| violation.origin)
                .collect();
            let limiting: Vec<_> = budgets
                .statuses(hour(12))
                .into_iter()
                .filter(|status| status.limiting)
                .map(|status| (status.origin, status.limit_bytes, status.state))
                .collect();
            (refused, limiting)
        };

        assert_eq!(
            evaluate(none(), none(), reject(50)),
            (
                vec![BudgetOrigin::Plan],
                vec![(BudgetOrigin::Plan, 50, BudgetState::Rejected)]
            )
        );
        assert_eq!(
            evaluate(none(), reject(80), reject(50)),
            (
                vec![],
                vec![(BudgetOrigin::Operator, 80, BudgetState::Within)]
            )
        );
        assert_eq!(
            evaluate(reject(50), reject(80), reject(50)),
            (
                vec![BudgetOrigin::Tenant],
                vec![(BudgetOrigin::Tenant, 50, BudgetState::Rejected)]
            )
        );
        let mut monthly = reject(80);
        monthly.bifrost_ingress.as_mut().expect("budget").period =
            AccountingPeriod::CalendarMonthUtc;
        assert_eq!(
            evaluate(none(), monthly, reject(50)),
            (
                vec![BudgetOrigin::Plan],
                vec![(BudgetOrigin::Plan, 50, BudgetState::Rejected)]
            ),
            "a monthly override leaves the plan's daily allowance in effect"
        );
        assert_eq!(
            evaluate(
                daily(10, BudgetExhaustionAction::AllowAndReport),
                reject(80),
                none()
            ),
            (
                vec![],
                vec![(BudgetOrigin::Operator, 80, BudgetState::Within)]
            ),
            "a budget that only reports never limits past one that rejects"
        );
    }

    /// A replica caches at most 4,096 tenants, evicting the least recently
    /// used one to admit another.
    ///
    /// # Panics
    /// Panics when the cache holds more entries or evicts another tenant.
    #[test]
    fn cache_holds_at_most_4096_tenants() {
        let cache = TenantPolicies::default();
        cache.listening(true);
        let entry = Arc::new(budgets(
            TenantResourcePolicyV1::default(),
            TenantResourcePolicyV1::default(),
            None,
        ));
        let tenants: Vec<DataTenantId> = (0..4_097).map(|_| DataTenantId::new_v7()).collect();
        for tenant in &tenants[..4_096] {
            cache.keep(*tenant, &cache.begin_fill(), Arc::clone(&entry), true);
        }
        assert_eq!(cache.entries().len(), 4_096);
        assert!(
            cache.entries().get(&tenants[0]).is_some(),
            "touch the oldest"
        );
        cache.keep(tenants[4_096], &cache.begin_fill(), entry, true);
        let entries = cache.entries();
        assert_eq!(entries.len(), 4_096, "the ceiling holds");
        assert!(entries.contains(&tenants[4_096]));
        assert!(
            entries.contains(&tenants[0]),
            "a recently used tenant stays"
        );
        assert!(
            !entries.contains(&tenants[1]),
            "the least recently used tenant is evicted"
        );
    }

    /// Every refusal the policy makes is a decision, never the error that says
    /// nothing was decided, so background work settles it instead of retrying.
    ///
    /// # Panics
    /// Panics when a refusal is reported as an unavailable policy or admitted.
    #[tokio::test]
    async fn every_policy_refusal_is_a_decision() {
        let unreachable = wyrd_sql::OperatorPool::from(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://wyrd@127.0.0.1:1/wyrd")
                .expect("a lazy pool builds"),
        );
        let cache = TenantPolicies::default();
        cache.listening(true);
        let within = || {
            budgets(
                TenantResourcePolicyV1::default(),
                TenantResourcePolicyV1::default(),
                None,
            )
        };
        let exhausted = StorageCapacityBudget {
            bytes: NonZeroU64::new(1).expect("non-zero"),
            on_exhaustion: BudgetExhaustionAction::Reject,
        };
        let mut over_capacity = budgets(
            TenantResourcePolicyV1 {
                object_storage: Some(exhausted),
                ..TenantResourcePolicyV1::default()
            },
            TenantResourcePolicyV1::default(),
            Some((0, 1)),
        );
        // `decide` reads the real clock, and an old measurement refuses nothing.
        if let Some(storage) = over_capacity
            .snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.storage.as_mut())
        {
            storage.measured_at = Utc::now();
        }
        for (entry, code) in [
            (within(), None),
            (
                TenantBudgets {
                    deleting: true,
                    ..within()
                },
                Some("WYRD_AUTH_403_WORKSPACE_DELETING"),
            ),
            (
                TenantBudgets {
                    delinquency: Some(DelinquencyStage::Restricted),
                    ..within()
                },
                Some("WYRD_AUTH_402_SUBSCRIPTION_UNPAID"),
            ),
            (
                TenantBudgets {
                    over_seat_limit: true,
                    ..within()
                },
                Some("WYRD_AUTH_409_MEMBER_LIMIT_REACHED"),
            ),
            (over_capacity, Some("WYRD_USAGE_429_BUDGET_EXCEEDED")),
        ] {
            let tenant = DataTenantId::new_v7();
            cache.keep(tenant, &cache.begin_fill(), Arc::new(entry), true);
            let decision = cache
                .decide(
                    Some(&unreachable),
                    tenant,
                    &[BudgetedResource::ObjectStorage],
                )
                .await
                .expect("a cached policy decides");
            assert_eq!(decision.err().map(|refusal| refusal.code()), code);
        }
    }

    /// A cold lookup that cannot read the policy store is the retryable
    /// unavailable error, never an unbudgeted admission, and caches nothing;
    /// a replica without an operator pool refuses the same way.
    ///
    /// # Panics
    /// Panics when a failed lookup admits, answers another error or caches.
    #[tokio::test]
    async fn failed_cold_lookup_is_retryable_unavailable() {
        use wyrd_spec::error::WyrdError;

        let unreachable = wyrd_sql::OperatorPool::from(
            sqlx::postgres::PgPoolOptions::new()
                .acquire_timeout(std::time::Duration::from_millis(200))
                .connect_lazy("postgres://wyrd@127.0.0.1:1/wyrd")
                .expect("a lazy pool builds"),
        );
        let cache = TenantPolicies::default();
        cache.listening(true);
        let tenant = DataTenantId::new_v7();
        let resources = [BudgetedResource::ObjectStorage];

        let refused = cache
            .decide(Some(&unreachable), tenant, &resources)
            .await
            .expect_err("an unknown configuration is not a decision");
        assert!(
            matches!(refused, WyrdError::ServiceUnavailable { .. }),
            "{refused:?}"
        );
        assert_eq!(refused.code(), "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
        assert!(cache.entries().is_empty(), "a failed lookup caches nothing");
        assert!(matches!(
            cache.admit(None, tenant, &resources).await,
            Err(WyrdError::ServiceUnavailable { .. })
        ));
    }

    /// A refusal names every blocking budget with its source, use, limit,
    /// measurement time and period; tracking and within-limit budgets are
    /// not violations.
    #[test]
    fn violations_name_every_blocking_budget() {
        use wyrd_spec::tenant_policy::{BudgetOrigin, ResourceBudgetViolation};

        let both = budgets(
            daily(100, BudgetExhaustionAction::Reject),
            daily(150, BudgetExhaustionAction::Reject),
            Some((150, 0)),
        );
        let ingress = |origin, limit_bytes| ResourceBudgetViolation {
            resource: BudgetedResource::BifrostIngress,
            origin,
            used_bytes: 150,
            limit_bytes,
            measured_at: hour(12),
            period: Some(AccountingPeriod::CalendarDayUtc),
            period_from: Some(hour(0)),
            period_to: Some(hour(24)),
        };
        assert_eq!(
            both.violations(BudgetedResource::BifrostIngress, hour(12)),
            vec![
                ingress(BudgetOrigin::Tenant, 100),
                ingress(BudgetOrigin::Operator, 150)
            ]
        );
        assert!(
            both.violations(BudgetedResource::BifrostIngress, hour(24))
                .is_empty(),
            "the next period is not measured, never refused"
        );
        assert!(
            both.violations(
                BudgetedResource::BifrostIngress,
                hour(12) + chrono::TimeDelta::minutes(6),
            )
            .is_empty(),
            "an ingress measurement older than 5 minutes expires to NotMeasured"
        );
        assert_eq!(
            both.decide(
                BudgetedResource::BifrostIngress,
                hour(12) + chrono::TimeDelta::minutes(6),
            ),
            BudgetDecision::NotMeasured
        );

        let tracked = budgets(
            daily(100, BudgetExhaustionAction::AllowAndReport),
            daily(1_000, BudgetExhaustionAction::Reject),
            Some((150, 0)),
        );
        assert!(
            tracked
                .violations(BudgetedResource::BifrostIngress, hour(12))
                .is_empty()
        );

        let capacity = budgets(
            TenantResourcePolicyV1::default(),
            TenantResourcePolicyV1 {
                object_storage: Some(StorageCapacityBudget {
                    bytes: NonZeroU64::new(10).expect("non-zero"),
                    on_exhaustion: BudgetExhaustionAction::Reject,
                }),
                ..TenantResourcePolicyV1::default()
            },
            Some((0, 12)),
        );
        assert_eq!(
            capacity.violations(BudgetedResource::ObjectStorage, hour(12)),
            vec![ResourceBudgetViolation {
                resource: BudgetedResource::ObjectStorage,
                origin: BudgetOrigin::Operator,
                used_bytes: 12,
                limit_bytes: 10,
                measured_at: hour(12),
                period: None,
                period_from: None,
                period_to: None,
            }]
        );
        assert_eq!(
            capacity.decide(
                BudgetedResource::ObjectStorage,
                hour(12) + chrono::TimeDelta::hours(1),
            ),
            BudgetDecision::Rejected,
            "a storage summary within its 2-hour TTL remains enforced"
        );
        assert_eq!(
            capacity.decide(
                BudgetedResource::ObjectStorage,
                hour(12) + chrono::TimeDelta::hours(2) + chrono::TimeDelta::seconds(1),
            ),
            BudgetDecision::NotMeasured,
            "a storage summary older than 2 hours expires to NotMeasured"
        );
    }

    /// Fills are fenced without any database: a late cold fill never
    /// replaces a newer entry (a disabled-then-enabled tenant keeps its
    /// enabled view), a pull never revives an evicted tenant, a read begun
    /// before the listener was lost and regained is not kept, a cold fill
    /// that overlapped a hint is kept and pulled again, and reconciliation
    /// marks every cached tenant, Disabled included.
    ///
    /// # Panics
    /// Panics when a fill is kept, dropped or marked differently.
    #[test]
    fn late_fills_never_restore_obsolete_or_evicted_entries() {
        let cache = TenantPolicies::default();
        cache.listening(true);
        let tenant = DataTenantId::new_v7();
        let none = TenantResourcePolicyV1::default;
        let disabled = Arc::new(budgets(none(), none(), None));
        let enabled = Arc::new(budgets(
            daily(10, BudgetExhaustionAction::Reject),
            none(),
            None,
        ));
        let cached = |cache: &TenantPolicies| {
            cache
                .entries()
                .peek(&tenant)
                .map(|entry| Arc::clone(&entry.budgets))
        };

        let older = cache.begin_fill();
        let newer = cache.begin_fill();
        cache.keep(tenant, &newer, Arc::clone(&enabled), true);
        cache.keep(tenant, &older, Arc::clone(&disabled), true);
        assert!(
            Arc::ptr_eq(&cached(&cache).expect("cached"), &enabled),
            "a late fill keeps the newer entry"
        );

        let pull = cache.begin_fill();
        cache.entries().pop(&tenant);
        cache.keep(tenant, &pull, Arc::clone(&enabled), false);
        assert!(cached(&cache).is_none(), "a pull never revives an eviction");

        let unheard = cache.begin_fill();
        cache.listening(false);
        cache.listening(true);
        cache.keep(tenant, &unheard, Arc::clone(&enabled), true);
        assert!(
            cached(&cache).is_none(),
            "a read across a listener gap is not kept"
        );

        let overlapped = cache.begin_fill();
        cache.changed(&tenant.as_uuid().to_string());
        assert!(cache.dirty().is_empty(), "an uncached hint marks nothing");
        cache.keep(tenant, &overlapped, Arc::clone(&disabled), true);
        assert!(Arc::ptr_eq(&cached(&cache).expect("cached"), &disabled));
        assert!(
            cache.dirty().contains(&tenant),
            "a fill that overlapped a hint is pulled again"
        );

        let other = DataTenantId::new_v7();
        let fill = cache.begin_fill();
        cache.keep(other, &fill, enabled, true);
        cache.dirty().clear();
        cache.reconcile();
        assert_eq!(
            *cache.dirty(),
            HashSet::from([tenant, other]),
            "reconciliation marks Disabled and Enabled entries"
        );
    }
}

#[cfg(test)]
mod pg_tests {
    use std::num::NonZeroU64;
    use std::sync::Arc;

    use tracing::Instrument as _;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_dev_fixtures::statements::StatementCapture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::accounting::BudgetExhaustionAction;
    use wyrd_spec::tenant_policy::{StorageCapacityBudget, TenantResourcePolicyV1};
    use wyrd_sql::queries::tenant_policies::{ResourceWrite, write_resources};

    use super::TenantPolicies;

    /// The policy reads one cache operation issued.
    fn reads(capture: &StatementCapture) -> usize {
        capture.take_touching(&["tenant_policies"]).len()
    }

    /// Concurrent misses share one read, a hit issues none, nothing is kept
    /// while the listener is down, an unknown tenant is never cached, and
    /// losing the listener empties the cache.
    ///
    /// # Panics
    /// Panics when the fixture fails or a cache operation reads differently.
    #[tokio::test]
    async fn misses_share_one_read_and_hits_issue_none() {
        let capture = StatementCapture::installed(&["tenant_policy_cache"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let operator = fixture.operator_pool();
        let tenant = fixture.data_tenant_id();
        let cache = TenantPolicies::default();
        let span = || tracing::info_span!("tenant_policy_cache");

        let unheard = cache
            .budgets(operator, tenant)
            .instrument(span())
            .await
            .expect("reads")
            .expect("tenant exists");
        assert_eq!(reads(capture), 1);
        assert!(cache.entries().is_empty(), "kept only while listening");

        cache.listening(true);
        let (first, second) = async {
            tokio::join!(
                cache.budgets(operator, tenant),
                cache.budgets(operator, tenant)
            )
        }
        .instrument(span())
        .await;
        assert_eq!(reads(capture), 1, "concurrent misses share one read");
        let first = first.expect("reads").expect("tenant exists");
        assert!(Arc::ptr_eq(
            &first,
            &second.expect("reads").expect("tenant exists")
        ));
        assert_eq!(first.revision, unheard.revision);

        let hit = cache
            .budgets(operator, tenant)
            .instrument(span())
            .await
            .expect("hit")
            .expect("tenant exists");
        assert_eq!(reads(capture), 0, "a hit issues no SQL");
        assert!(Arc::ptr_eq(&first, &hit));
        assert!(!hit.has_budget(), "the fixture tenant is a disabled entry");

        let unknown = DataTenantId::new_v7();
        assert!(
            cache
                .budgets(operator, unknown)
                .await
                .expect("reads")
                .is_none()
        );
        assert!(
            !cache.entries().contains(&unknown),
            "an unknown tenant is not cached"
        );

        cache.listening(false);
        assert!(
            cache.entries().is_empty(),
            "a lost listener drops every entry"
        );
    }

    /// A pull replaces dirty cached tenants in one statement at 1 and 50
    /// tenants, drops a deleted tenant, and never inserts an uncached one.
    ///
    /// # Panics
    /// Panics when the fixture fails or a pull reads or replaces differently.
    #[tokio::test]
    async fn pulls_replace_cached_tenants_in_one_read() {
        let capture = StatementCapture::installed(&["tenant_policy_cache"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let operator = fixture.operator_pool();
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenant = fixture.data_tenant_id();
        let others: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT wyrd.uuid_v7(), 'pull-' || g, 'Pull', 'active' FROM generate_series(1, 50) g
             RETURNING data_tenant_id",
        )
        .fetch_all(&superuser)
        .await
        .expect("tenants seed");
        let others: Vec<DataTenantId> = others
            .into_iter()
            .map(|id| DataTenantId::new(id).expect("v7 tenant"))
            .collect();
        let (uncached, cached) = others.split_first().expect("seeded tenants");
        let cache = TenantPolicies::default();
        cache.listening(true);
        for id in std::iter::once(&tenant).chain(cached) {
            cache
                .budgets(operator, *id)
                .await
                .expect("reads")
                .expect("exists");
        }
        let before = cache
            .entries()
            .peek(&tenant)
            .expect("cached")
            .budgets
            .revision;

        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        let rules = TenantResourcePolicyV1 {
            object_storage: Some(StorageCapacityBudget {
                bytes: NonZeroU64::new(10).expect("non-zero"),
                on_exhaustion: BudgetExhaustionAction::Reject,
            }),
            ..TenantResourcePolicyV1::default()
        };
        let written = write_resources(
            &mut conn,
            tenant,
            before.as_uuid(),
            ResourceWrite::Tenant(&rules),
        )
        .await
        .expect("writes")
        .expect("current revision");
        conn.commit().await.expect("commits");
        capture.take();

        cache.changed(&tenant.as_uuid().to_string());
        cache
            .pull(operator)
            .instrument(tracing::info_span!("tenant_policy_cache"))
            .await;
        assert_eq!(reads(capture), 1, "one dirty tenant, one read");
        let replaced = Arc::clone(&cache.entries().peek(&tenant).expect("still cached").budgets);
        assert_eq!(replaced.revision.as_uuid(), written.revision);
        assert!(replaced.has_budget());

        let deleted = cached[0];
        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = $1")
            .bind(deleted.as_uuid())
            .execute(&superuser)
            .await
            .expect("tenant deletes");
        for id in std::iter::once(&tenant).chain(cached).chain([uncached]) {
            cache.changed(&id.as_uuid().to_string());
        }
        cache
            .pull(operator)
            .instrument(tracing::info_span!("tenant_policy_cache"))
            .await;
        assert_eq!(reads(capture), 1, "fifty dirty tenants, one read");
        assert!(
            cache.entries().peek(&deleted).is_none(),
            "a deleted tenant is dropped"
        );
        assert!(
            cache.entries().peek(uncached).is_none(),
            "a pull never inserts"
        );
        assert_eq!(cache.entries().len(), 49);

        let overflow: Vec<DataTenantId> = (0..300).map(|_| DataTenantId::new_v7()).collect();
        cache.dirty().extend(overflow);
        cache
            .pull(operator)
            .instrument(tracing::info_span!("tenant_policy_cache"))
            .await;
        assert_eq!(reads(capture), 1, "one pull is one read");
        assert_eq!(
            cache.dirty().len(),
            300 - 256,
            "a pull reads at most 256 tenants and leaves the rest queued"
        );
    }

    /// A budget tenant not yet measured is Pending: new work is admitted
    /// under approximate enforcement and decided as not measured, never as
    /// zero use. The miss is one read and the next admission none, and
    /// neither starts, claims nor schedules a calculation.
    ///
    /// # Panics
    /// Panics when the fixture fails, a Pending tenant is refused, or an
    /// admission writes or reads differently.
    #[tokio::test]
    async fn pending_budgets_admit_without_starting_a_calculation() {
        use chrono::Utc;
        use wyrd_spec::accounting::AccountingPeriod;
        use wyrd_spec::tenant_policy::{BudgetedResource, IngressBudget};

        use super::BudgetDecision;

        let capture = StatementCapture::installed(&["tenant_policy_cache"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let operator = fixture.operator_pool();
        let tenant = fixture.data_tenant_id();
        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        let current: Uuid = sqlx::query_scalar(
            "SELECT revision FROM wyrd.tenant_policies WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("revision reads");
        let one = NonZeroU64::new(1).expect("non-zero");
        let rules = TenantResourcePolicyV1 {
            bifrost_ingress: Some(IngressBudget {
                period: AccountingPeriod::CalendarDayUtc,
                bytes: one,
                on_exhaustion: BudgetExhaustionAction::Reject,
            }),
            object_storage: Some(StorageCapacityBudget {
                bytes: one,
                on_exhaustion: BudgetExhaustionAction::Reject,
            }),
            ..TenantResourcePolicyV1::default()
        };
        write_resources(&mut conn, tenant, current, ResourceWrite::Tenant(&rules))
            .await
            .expect("writes")
            .expect("current revision");
        conn.commit().await.expect("commits");
        let cache = TenantPolicies::default();
        cache.listening(true);
        let resources = [
            BudgetedResource::BifrostIngress,
            BudgetedResource::ObjectStorage,
        ];
        capture.take();

        cache
            .admit(Some(operator), tenant, &resources)
            .instrument(tracing::info_span!("tenant_policy_cache"))
            .await
            .expect("a Pending tenant is admitted");
        let statements = capture.take();
        assert_eq!(statements.len(), 1, "the miss is one statement");
        assert!(
            statements[0].1.trim_start().starts_with("SELECT"),
            "the miss only reads: {}",
            statements[0].1
        );
        cache
            .admit(Some(operator), tenant, &resources)
            .instrument(tracing::info_span!("tenant_policy_cache"))
            .await
            .expect("a Pending hit is admitted");
        assert!(capture.take().is_empty(), "a Pending hit issues no SQL");

        let pending = cache
            .budgets(operator, tenant)
            .await
            .expect("reads")
            .expect("tenant exists");
        assert!(pending.has_budget() && pending.snapshot.is_none());
        for resource in resources {
            assert_eq!(
                pending.decide(resource, Utc::now()),
                BudgetDecision::NotMeasured
            );
        }
    }
}
