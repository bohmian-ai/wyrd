//! Per-server Gateway quota usage held in memory.
//!
//! [`GatewayUsage`] keeps, per tenant, the usage this process charged and the
//! last shared view of every other server's usage, and admits quota-covered
//! calls against their sum under one short lock, with no IO. Background work
//! ([`GatewayUsage::run`]) persists this process's contribution and reads the
//! shared view back on one tenant transaction
//! ([`wyrd_sql::queries::gateway_admission::sync_gateway_usage`]).
//!
//! Quotas are approximate across servers: servers may together exceed a
//! configured total before their usage becomes mutually visible. Locally an
//! admission can never spend headroom another local admission already took.
//!
//! Window and concurrency usage is persisted as this process's absolute
//! totals under its random `server` identity, and the shared view excludes
//! that identity, so neither a retried write nor a refresh counts a local
//! charge twice. Budget spend is persisted the same way: one absolute total
//! per budget subject, target and period, holding the reserved cost of unsettled calls and the
//! actual cost of settled ones. Reservations live only in memory and no row
//! names a call.
//!
//! A covered call for a tenant with no shared view, or one older than
//! [`STALE_AFTER`], waits for one read-through synchronization that every
//! concurrent miss and the background refresh of that tenant share
//! ([`GatewayUsage::ready`]), then decides in memory; a miss never refuses a
//! valid call. A committed change of another server's usage notifies
//! [`USAGE_CHANNEL`], which marks the tenant's view due for a read that
//! writes nothing. A tenant with [`PENDING_ENTRIES`] unsettled reservations
//! refuses covered calls with the retryable 503 and wakes background
//! persistence. Usage not
//! yet persisted is lost if the process dies; it is never written to local
//! storage.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use futures_util::StreamExt as _;
use lru::LruCache;
use serde_json::json;
use sqlx::types::Json;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_gateway::GatewayCost;
use wyrd_runtime::Flights;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{GatewayPolicySubject, GatewayPolicyTarget};
use wyrd_sql::WyrdPostgres;
use wyrd_sql::queries::gateway_admission::{
    GatewayBudgetSpend, GatewayUsageConcurrency, GatewayUsageView, GatewayUsageWindow,
    GatewayUsageWrite, sync_gateway_usage,
};

/// Postgres channel committed usage changes notify on, with payload
/// `<tenant>|<server>`.
pub(crate) const USAGE_CHANNEL: &str = "wyrd_gateway_usage";

/// A shared view older than this is reloaded before a covered call decides.
pub(crate) const STALE_AFTER: Duration = Duration::from_secs(30);

/// Unsettled reservations one tenant may hold before refusing calls.
pub(crate) const PENDING_ENTRIES: usize = 4_096;

/// Refresh interval of a tenant used within [`RECENT`] or holding unpersisted
/// usage or running calls.
const ACTIVE_REFRESH: Duration = Duration::from_secs(1);

/// Refresh interval of any other retained tenant, well inside
/// [`STALE_AFTER`].
const IDLE_REFRESH: Duration = Duration::from_secs(10);

/// How recently a tenant must have admitted a call to refresh actively.
const RECENT: Duration = Duration::from_secs(60);

/// Wait between [`GatewayUsage::drain`] attempts to persist usage a failed
/// synchronization left behind.
const DRAIN_RETRY: Duration = Duration::from_millis(250);

/// How long a persisted concurrency count lasts unless renewed.
const CONCURRENCY_LEASE: Duration = Duration::from_secs(30);

/// How often a tenant running calls renews its persisted concurrency, well
/// inside [`CONCURRENCY_LEASE`], when nothing else changed.
const LEASE_RENEWAL: Duration = Duration::from_secs(10);

/// Most tenants whose usage one process retains.
const TENANTS: NonZeroUsize = NonZeroUsize::new(4_096).expect("4096 is non-zero");

/// Most tenants synchronized at once.
const SYNC_CONCURRENCY: usize = 8;

/// One limit an admission checks and charges.
#[derive(Debug)]
pub(crate) struct LimitCharge {
    /// Canonical JSON of the limit's `(subject, target)` key.
    pub key: String,
    /// Requests per window, or `None` when unset.
    pub requests: Option<u64>,
    /// Tokens per window, or `None` when unset.
    pub tokens: Option<u64>,
    /// Concurrent calls, or `None` when unset.
    pub concurrent: Option<u64>,
    /// Token exposure the call holds in the window.
    pub hold: i64,
    /// Whether the call counts against the limit's concurrency.
    pub lease: bool,
}

/// One budget an admission checks and reserves against.
#[derive(Debug)]
pub(crate) struct BudgetCharge {
    /// The budget's subject, target and period; its key is their
    /// [`budget_key`].
    pub period: BudgetPeriod,
    /// Budget amount.
    pub amount: GatewayCost,
    /// Cost the call reserves.
    pub reserve: GatewayCost,
    /// The reservation's identity, or `None` when the call charges nothing
    /// to the budget.
    pub reservation: Option<Uuid>,
    /// Whether an exhausted budget refuses the call; otherwise it reports
    /// spend past its amount and admits.
    pub reject: bool,
}

/// One budget subject and target's period.
#[derive(Debug, Clone)]
pub(crate) struct BudgetPeriod {
    /// Budget subject.
    pub subject: GatewayPolicySubject,
    /// Budget target.
    pub target: GatewayPolicyTarget,
    /// Period start.
    pub start: DateTime<Utc>,
    /// Period end.
    pub end: DateTime<Utc>,
}

impl BudgetPeriod {
    /// The period's [`budget_key`].
    pub(crate) fn key(&self) -> String {
        budget_key(&self.subject, &self.target, self.start, self.end)
    }
}

/// One reservation's settlement.
#[derive(Debug)]
pub(crate) struct Settled {
    /// Reservation identity.
    pub reservation: Uuid,
    /// Actual cost the reservation now counts.
    pub actual: GatewayCost,
}

/// One limit's consumption in the current window.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LimitUse {
    /// Requests admitted.
    pub requests: i64,
    /// Tokens charged or held.
    pub tokens: i64,
    /// Calls running now.
    pub running: i64,
}

/// A read of one tenant's quota consumption.
#[derive(Debug)]
pub(crate) struct UsageReading {
    /// Consumption by limit key.
    pub limits: HashMap<String, LimitUse>,
    /// Spend by budget key, reserved or settled, local included.
    pub spend: HashMap<String, GatewayCost>,
    /// When the shared view of other servers committed.
    pub refreshed_at: DateTime<Utc>,
}

/// The decision of one local admission.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Every limit and budget had room; all were charged.
    Admitted,
    /// The tenant has no usable shared view; nothing was charged. Await
    /// [`GatewayUsage::ready`] and decide again.
    Unready,
    /// These limit keys are exhausted; nothing was charged.
    Exhausted(Vec<String>),
    /// No limit is exhausted but these keys' refusing budgets cannot cover
    /// their reserves; nothing was charged.
    BudgetExceeded(Vec<String>),
}

/// The key matching a budget's local reservations to its committed spend.
pub(crate) fn budget_key(
    subject: &GatewayPolicySubject,
    target: &GatewayPolicyTarget,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> String {
    json!([subject, target, period_start, period_end]).to_string()
}

/// The [`budget_key`] of one spend row.
fn spend_key(row: &GatewayBudgetSpend) -> String {
    budget_key(&row.subject, &row.target, row.period_start, row.period_end)
}

/// Requests and tokens in one window.
#[derive(Debug, Clone, Copy, Default)]
struct Counts {
    /// Requests charged.
    requests: i64,
    /// Tokens charged or held.
    tokens: i64,
}

/// Every other server's usage as of one committed refresh.
struct Shared {
    /// Window totals by `(limit key, window start)`.
    windows: HashMap<(String, DateTime<Utc>), Counts>,
    /// Running calls by limit key.
    active: HashMap<String, i64>,
    /// Other servers' spend by [`budget_key`].
    spend: HashMap<String, GatewayCost>,
    /// When the refresh committed.
    at: Instant,
}

/// One unsettled budget reservation this process made.
struct Local {
    /// The budget's [`budget_key`].
    budget: String,
    /// Cost it reserved, which its budget's total counts until settlement.
    reserved: GatewayCost,
}

/// This process's absolute spend of one budget period.
struct Spend {
    /// The budget's subject and period.
    period: BudgetPeriod,
    /// Reserved cost of unsettled calls plus actual cost of settled ones.
    total: GatewayCost,
}

/// One tenant's usage.
#[derive(Default)]
struct TenantUsage {
    /// Last committed shared view; `None` until the first refresh.
    shared: Option<Shared>,
    /// This process's absolute window totals.
    windows: HashMap<(String, DateTime<Utc>), Counts>,
    /// This process's running calls by limit key.
    active: HashMap<String, i64>,
    /// This process's spend by [`budget_key`].
    spend: HashMap<String, Spend>,
    /// This process's unsettled reservations.
    reservations: HashMap<Uuid, Local>,
    /// Advanced by every change of windows, concurrency or spend.
    changes: u64,
    /// The [`changes`](Self::changes) count the last committed write
    /// captured; usage is unpersisted while the two differ, so a write
    /// that fails or is cancelled after taking its batch acknowledges
    /// nothing, and one committed later acknowledges only what it captured.
    persisted: u64,
    /// When the batch of this process's last committed write was taken.
    published: Option<Instant>,
    /// Committed changes of other servers' usage heard for the tenant.
    heard: u64,
    /// The [`heard`](Self::heard) count the shared view was read after.
    seen: u64,
    /// Serializes the tenant's synchronizations, so a later one never
    /// commits or installs before an earlier one.
    ///
    /// Each [`GatewayUsage::sync`] holds a clone from before it waits until
    /// it returns or is dropped, and a tenant with an outstanding clone is
    /// never [`clean`](Self::clean), so eviction cannot replace this
    /// serialization while a synchronization may still install.
    sync: Arc<tokio::sync::Mutex<()>>,
    /// When the tenant last admitted a covered call.
    used: Option<Instant>,
}

impl TenantUsage {
    /// Whether nothing would be lost by forgetting the tenant: no usage is
    /// held unpersisted or live, and no synchronization is in flight.
    /// Persisted spend totals are read back as this process's own when the
    /// tenant is retained again, so they never pin it.
    fn clean(&self) -> bool {
        Arc::strong_count(&self.sync) == 1
            && !self.unpersisted()
            && self.windows.is_empty()
            && self.active.is_empty()
            && self.reservations.is_empty()
    }

    /// Whether the tenant holds usage no committed synchronization has
    /// persisted yet; committed totals are not.
    fn unpersisted(&self) -> bool {
        self.changes != self.persisted
    }

    /// Whether a synchronization at `now` must write: usage changed, or
    /// running calls are due their lease renewal.
    fn publishes(&self, now: Instant) -> bool {
        self.unpersisted()
            || (!self.active.is_empty()
                && self
                    .published
                    .is_none_or(|at| now.duration_since(at) >= LEASE_RENEWAL))
    }

    /// Budget `key`'s spend: other servers' as of `shared` plus this
    /// process's whole current total, each counted once.
    fn spent(&self, shared: &Shared, key: &str) -> GatewayCost {
        let other = shared
            .spend
            .get(key)
            .cloned()
            .unwrap_or_else(GatewayCost::zero);
        let local = self
            .spend
            .get(key)
            .map_or_else(GatewayCost::zero, |spend| spend.total.clone());
        other + local
    }

    /// Whether the tenant is due a synchronization at `now`.
    fn due(&self, now: Instant) -> bool {
        let Some(shared) = &self.shared else {
            return true;
        };
        if self.heard != self.seen {
            return true;
        }
        let busy = self.unpersisted()
            || !self.reservations.is_empty()
            || !self.active.is_empty()
            || self
                .used
                .is_some_and(|used| now.duration_since(used) < RECENT);
        let interval = if busy { ACTIVE_REFRESH } else { IDLE_REFRESH };
        now.duration_since(shared.at) >= interval
    }
}

/// What one synchronization persists, taken under the lock.
struct Batch {
    /// Absolute window totals.
    windows: Vec<GatewayUsageWindow>,
    /// Running calls per limit.
    concurrency: Vec<GatewayUsageConcurrency>,
    /// Absolute spend per budget period.
    spend: Vec<GatewayBudgetSpend>,
    /// Whether to write the batch, or only read the shared view.
    publish: bool,
    /// The tenant's [`changes`](TenantUsage::changes) the batch captured.
    changes: u64,
    /// When the batch was taken.
    taken: Instant,
    /// The tenant's heard changes when the batch was taken.
    heard: u64,
    /// Windows starting before this are pruned.
    floor: DateTime<Utc>,
}

/// Process-wide Gateway quota usage; see the module docs.
// ponytail: one process-wide lock held for a few map operations per call;
// shard by tenant if admission contention shows up in profiles.
pub struct GatewayUsage {
    /// This process's contribution identity.
    server: Uuid,
    /// Tenants' usage, least recently used evicted first while clean.
    tenants: Mutex<LruCache<DataTenantId, TenantUsage>>,
    /// Wakes [`Self::run`] for a tenant whose view is due.
    wake: Notify,
    /// The synchronization in flight for each tenant, shared by its
    /// covered calls and its background refresh.
    loads: Flights<DataTenantId, Result<(), WyrdError>>,
}

impl Default for GatewayUsage {
    /// No tenants under a fresh random server identity.
    fn default() -> Self {
        Self {
            server: Uuid::new_v4(),
            tenants: Mutex::new(LruCache::new(TENANTS)),
            wake: Notify::new(),
            loads: Flights::default(),
        }
    }
}

impl GatewayUsage {
    /// Locks the tenants; a poisoned lock is recovered, because every holder
    /// leaves them consistent before anything under it could panic.
    fn tenants(&self) -> MutexGuard<'_, LruCache<DataTenantId, TenantUsage>> {
        self.tenants.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Retains `tenant`, evicting the least recently used clean tenant when
    /// full, and returns whether it is retained.
    fn retain(tenants: &mut LruCache<DataTenantId, TenantUsage>, tenant: DataTenantId) -> bool {
        if tenants.contains(&tenant) {
            return true;
        }
        if tenants.len() >= tenants.cap().get() {
            match tenants.peek_lru() {
                Some((_, lru)) if lru.clean() => {
                    tenants.pop_lru();
                }
                _ => return false,
            }
        }
        tenants.put(tenant, TenantUsage::default());
        true
    }

    /// Checks `limits` and `budgets` against local plus shared usage in
    /// `window_start` and charges all of them only when every limit and
    /// every refusing budget has room. A budget that only reports is
    /// charged past its amount rather than refusing.
    ///
    /// Charges stay in memory until [`Self::run`] persists them.
    ///
    /// Returns [`Outcome::Unready`], charging nothing, when the tenant has no
    /// shared view younger than [`STALE_AFTER`].
    ///
    /// # Errors
    /// Returns `ServiceUnavailable`, and wakes background persistence, when
    /// usage capacity is full or the tenant's unsettled reservations are.
    pub(crate) fn admit(
        &self,
        tenant: DataTenantId,
        window_start: DateTime<Utc>,
        limits: &[LimitCharge],
        budgets: Vec<BudgetCharge>,
    ) -> Result<Outcome, WyrdError> {
        let now = Instant::now();
        let mut tenants = self.tenants();
        if !Self::retain(&mut tenants, tenant) {
            return Err(refused("gateway usage capacity is full"));
        }
        let usage = tenants
            .get_mut(&tenant)
            .expect("a retained tenant is present");
        let Some(shared) = usage
            .shared
            .as_ref()
            .filter(|shared| now.duration_since(shared.at) < STALE_AFTER)
        else {
            return Ok(Outcome::Unready);
        };
        let reserving = budgets.iter().filter(|b| b.reservation.is_some()).count();
        if usage.reservations.len() + reserving > PENDING_ENTRIES {
            drop(tenants);
            self.wake.notify_one();
            return Err(refused("gateway usage awaiting persistence is full"));
        }

        let cap = |value: Option<u64>| value.map(|cap| i64::try_from(cap).unwrap_or(i64::MAX));
        let mut exhausted = Vec::new();
        for limit in limits {
            let window = (limit.key.clone(), window_start);
            let local = usage.windows.get(&window).copied().unwrap_or_default();
            let other = shared.windows.get(&window).copied().unwrap_or_default();
            let requests = local.requests.saturating_add(other.requests);
            let tokens = local.tokens.saturating_add(other.tokens);
            let running = usage.active.get(&limit.key).copied().unwrap_or(0)
                + shared.active.get(&limit.key).copied().unwrap_or(0);
            if cap(limit.requests).is_some_and(|cap| cap <= requests)
                || cap(limit.tokens).is_some_and(|cap| cap < tokens.saturating_add(limit.hold))
                || cap(limit.concurrent).is_some_and(|cap| cap <= running)
            {
                exhausted.push(limit.key.clone());
            }
        }
        if !exhausted.is_empty() {
            return Ok(Outcome::Exhausted(exhausted));
        }
        let exceeded: Vec<String> = budgets
            .iter()
            .filter(|budget| {
                budget.reject
                    && usage.spent(shared, &budget.period.key()) + budget.reserve.clone()
                        > budget.amount
            })
            .map(|budget| budget.period.key())
            .collect();
        if !exceeded.is_empty() {
            return Ok(Outcome::BudgetExceeded(exceeded));
        }

        for limit in limits {
            let counts = usage
                .windows
                .entry((limit.key.clone(), window_start))
                .or_default();
            counts.requests = counts.requests.saturating_add(1);
            counts.tokens = counts.tokens.saturating_add(limit.hold);
            if limit.lease {
                *usage.active.entry(limit.key.clone()).or_default() += 1;
            }
        }
        for budget in budgets {
            let Some(id) = budget.reservation else {
                continue;
            };
            let key = budget.period.key();
            let spend = usage.spend.entry(key.clone()).or_insert_with(|| Spend {
                period: budget.period,
                total: GatewayCost::zero(),
            });
            spend.total = spend.total.clone() + budget.reserve.clone();
            usage.reservations.insert(
                id,
                Local {
                    budget: key,
                    reserved: budget.reserve,
                },
            );
        }
        usage.changes += 1;
        usage.used = Some(now);
        Ok(Outcome::Admitted)
    }

    /// What `tenant` has consumed of each limit key in `limits` during
    /// `window_start`'s window and of each budget key in `budgets`, local
    /// usage plus the last shared view of other servers, with when that view
    /// committed; `None` when no shared view is loaded, so consumption is
    /// unknown rather than zero. Reads only; nothing is charged.
    pub(crate) fn reading(
        &self,
        tenant: DataTenantId,
        window_start: DateTime<Utc>,
        limits: &[String],
        budgets: &[String],
    ) -> Option<UsageReading> {
        let tenants = self.tenants();
        let usage = tenants.peek(&tenant)?;
        let shared = usage.shared.as_ref()?;
        let limits = limits
            .iter()
            .map(|key| {
                let window = (key.clone(), window_start);
                let local = usage.windows.get(&window).copied().unwrap_or_default();
                let other = shared.windows.get(&window).copied().unwrap_or_default();
                let running = usage.active.get(key).copied().unwrap_or(0)
                    + shared.active.get(key).copied().unwrap_or(0);
                (
                    key.clone(),
                    LimitUse {
                        requests: local.requests.saturating_add(other.requests),
                        tokens: local.tokens.saturating_add(other.tokens),
                        running,
                    },
                )
            })
            .collect();
        let spend = budgets
            .iter()
            .map(|key| (key.clone(), usage.spent(shared, key)))
            .collect();
        let age = TimeDelta::from_std(shared.at.elapsed()).unwrap_or(TimeDelta::MAX);
        Some(UsageReading {
            limits,
            spend,
            refreshed_at: Utc::now() - age,
        })
    }

    /// Applies one call's settlement in memory: corrects each token hold in
    /// `window_start` by its delta (never below zero), ends the call's
    /// concurrency under `leases`, and settles its reservations.
    ///
    /// A settlement whose tenant or window is no longer retained changes
    /// nothing there; such a window has already closed.
    pub(crate) fn settle(
        &self,
        tenant: DataTenantId,
        window_start: DateTime<Utc>,
        holds: &[(String, i64)],
        leases: &[String],
        settled: Vec<Settled>,
    ) {
        let mut tenants = self.tenants();
        let Some(usage) = tenants.get_mut(&tenant) else {
            return;
        };
        for (key, delta) in holds {
            if let Some(counts) = usage.windows.get_mut(&(key.clone(), window_start)) {
                counts.tokens = counts.tokens.saturating_add(*delta).max(0);
            }
        }
        for key in leases {
            if let Some(running) = usage.active.get_mut(key) {
                *running -= 1;
                if *running <= 0 {
                    usage.active.remove(key);
                }
            }
        }
        for settlement in settled {
            let Some(local) = usage.reservations.remove(&settlement.reservation) else {
                continue;
            };
            if let Some(spend) = usage.spend.get_mut(&local.budget) {
                spend.total = spend.total.saturating_sub(&local.reserved) + settlement.actual;
            }
        }
        usage.changes += 1;
    }

    /// Waits until `tenant` has a shared view younger than [`STALE_AFTER`]:
    /// at once from memory when it has one, otherwise after one
    /// synchronization through `postgres` that concurrent misses of the
    /// tenant and its background refresh share. Cancelling the wait leaves
    /// the synchronization to its peers; the caller's deadline bounds it.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when storage fails or usage capacity is
    /// full, shared with the calls waiting on that synchronization and never
    /// kept.
    pub(crate) async fn ready(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
    ) -> Result<(), WyrdError> {
        if self.fresh(tenant) {
            return Ok(());
        }
        self.loads
            .share(tenant, async {
                if self.fresh(tenant) {
                    return Ok(());
                }
                self.sync(postgres, tenant).await
            })
            .await
    }

    /// Whether `tenant` has a shared view younger than [`STALE_AFTER`].
    fn fresh(&self, tenant: DataTenantId) -> bool {
        self.tenants()
            .peek(&tenant)
            .and_then(|usage| usage.shared.as_ref())
            .is_some_and(|shared| shared.at.elapsed() < STALE_AFTER)
    }

    /// Applies a committed usage change `<tenant>|<server>`: another
    /// server's change makes that tenant's view due for a read, and a payload
    /// naming no tenant makes every retained tenant's due. A change this
    /// process made itself is already in its memory. The payload is a hint;
    /// no usage value is taken from it.
    pub(crate) fn changed(&self, payload: &str) {
        let mut parts = payload.split('|');
        let tenant = parts
            .next()
            .and_then(|tenant| Uuid::parse_str(tenant).ok())
            .and_then(|tenant| DataTenantId::new(tenant).ok());
        let server = parts.next().and_then(|server| Uuid::parse_str(server).ok());
        if tenant.is_some() && server == Some(self.server) {
            return;
        }
        let mut tenants = self.tenants();
        match tenant {
            Some(tenant) => {
                if let Some(usage) = tenants.peek_mut(&tenant) {
                    usage.heard += 1;
                }
            }
            None => {
                for (_, usage) in tenants.iter_mut() {
                    usage.heard += 1;
                }
            }
        }
        drop(tenants);
        self.wake.notify_one();
    }

    /// Records the usage listener's state: once it listens again, every
    /// retained tenant's view is due for a read, since changes made while
    /// it was not listening went unheard.
    pub(crate) fn listening(&self, live: bool) {
        if live {
            self.changed("");
        }
    }

    /// Takes `tenant`'s next batch, or `None` when it is not retained; the
    /// batch writes only when the tenant [`publishes`](TenantUsage::publishes).
    /// Taking a batch acknowledges nothing; only [`Self::apply`] after its
    /// commit does.
    fn batch(&self, tenant: DataTenantId) -> Option<Batch> {
        let now = Instant::now();
        let tenants = self.tenants();
        let usage = tenants.peek(&tenant)?;
        let publish = usage.publishes(now);
        Some(Batch {
            windows: usage
                .windows
                .iter()
                .map(|((key, start), counts)| GatewayUsageWindow {
                    limit_key: key.clone(),
                    window_start: *start,
                    requests: counts.requests,
                    tokens: counts.tokens,
                })
                .collect(),
            concurrency: usage
                .active
                .iter()
                .map(|(key, active)| GatewayUsageConcurrency {
                    limit_key: key.clone(),
                    active: *active,
                })
                .collect(),
            spend: usage
                .spend
                .values()
                .map(|spend| GatewayBudgetSpend {
                    subject: Json(spend.period.subject.clone()),
                    target: Json(spend.period.target.clone()),
                    period_start: spend.period.start,
                    period_end: spend.period.end,
                    spend: spend.total.to_decimal().as_str().to_owned(),
                })
                .collect(),
            publish,
            changes: usage.changes,
            taken: now,
            heard: usage.heard,
            floor: window_floor(Utc::now()),
        })
    }

    /// Installs a committed `view` of `batch`: acknowledges the changes a
    /// written batch captured, replaces the shared view, adopts this process's persisted totals for periods it no longer
    /// holds, and prunes closed windows and ended periods no live
    /// reservation can still change.
    fn apply(&self, tenant: DataTenantId, batch: &Batch, view: GatewayUsageView) {
        let shared = Shared {
            windows: view
                .windows
                .into_iter()
                .map(|w| {
                    let counts = Counts {
                        requests: w.requests,
                        tokens: w.tokens,
                    };
                    ((w.limit_key, w.window_start), counts)
                })
                .collect(),
            active: view
                .concurrency
                .into_iter()
                .map(|c| (c.limit_key, c.active))
                .collect(),
            spend: view
                .spend
                .iter()
                .filter_map(|row| Some((spend_key(row), GatewayCost::parse(&row.spend).ok()?)))
                .collect(),
            at: Instant::now(),
        };
        let mut tenants = self.tenants();
        let Some(usage) = tenants.peek_mut(&tenant) else {
            return;
        };
        if batch.publish {
            usage.persisted = usage.persisted.max(batch.changes);
            usage.published = Some(batch.taken);
        }
        usage.shared = Some(shared);
        usage.seen = batch.heard;
        for row in view.own {
            let total = GatewayCost::parse(&row.spend).ok();
            if let Some(total) = total {
                usage.spend.entry(spend_key(&row)).or_insert_with(|| Spend {
                    period: BudgetPeriod {
                        subject: row.subject.0,
                        target: row.target.0,
                        start: row.period_start,
                        end: row.period_end,
                    },
                    total,
                });
            }
        }
        let now = Utc::now();
        let live: std::collections::HashSet<&String> = usage
            .reservations
            .values()
            .map(|local| &local.budget)
            .collect();
        let dirty = usage.unpersisted();
        usage
            .spend
            .retain(|key, spend| spend.period.end > now || dirty || live.contains(key));
        usage.windows.retain(|(_, start), _| *start >= batch.floor);
    }

    /// Persists `tenant`'s usage and refreshes its shared view on one tenant
    /// transaction; a tenant not yet retained is retained first, so this
    /// also establishes a first view.
    ///
    /// Waits for an in-flight synchronization of the tenant first. Writes
    /// only when usage changed or running calls are due lease renewal, so a
    /// read prompted by another server's change writes nothing. A failed or
    /// uncertain commit, or one whose future is dropped, installs and
    /// acknowledges nothing and keeps every charge for the next attempt,
    /// which replaces absolute totals rather than adding to them.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when storage fails.
    pub(crate) async fn sync(
        &self,
        postgres: &WyrdPostgres,
        tenant: DataTenantId,
    ) -> Result<(), WyrdError> {
        let sync = {
            let mut tenants = self.tenants();
            if !Self::retain(&mut tenants, tenant) {
                return Err(refused("gateway usage capacity is full"));
            }
            tenants
                .peek(&tenant)
                .map(|usage| Arc::clone(&usage.sync))
                .expect("a retained tenant is present")
        };
        let _serial = sync.lock().await;
        let Some(batch) = self.batch(tenant) else {
            return Ok(());
        };
        let result: Result<_, WyrdError> = async {
            let mut conn = postgres.tenant_conn(tenant).await.map_err(unavailable)?;
            let view = sync_gateway_usage(
                &mut conn,
                &GatewayUsageWrite {
                    server_id: self.server,
                    windows: &batch.windows,
                    window_floor: batch.floor,
                    concurrency: &batch.concurrency,
                    concurrency_lease_seconds: CONCURRENCY_LEASE.as_secs_f64(),
                    spend: &batch.spend,
                    publish: batch.publish,
                },
            )
            .await
            .map_err(unavailable)?;
            conn.commit().await.map_err(unavailable)?;
            Ok(view)
        }
        .await;
        self.apply(tenant, &batch, result?);
        Ok(())
    }

    /// Synchronizes every tenant `due` selects, at most
    /// [`SYNC_CONCURRENCY`] at once, logging failures.
    async fn sync_where(&self, postgres: &WyrdPostgres, due: impl Fn(&TenantUsage) -> bool) {
        let tenants: Vec<DataTenantId> = self
            .tenants()
            .iter()
            .filter(|(_, usage)| due(usage))
            .map(|(tenant, _)| *tenant)
            .collect();
        futures_util::stream::iter(tenants)
            .for_each_concurrent(SYNC_CONCURRENCY, |tenant| async move {
                let synced = self.loads.share(tenant, self.sync(postgres, tenant)).await;
                if let Err(error) = synced {
                    tracing::warn!(tenant = %tenant.as_uuid(), error = %error, "gateway usage synchronization failed");
                }
            })
            .await;
    }

    /// Persists and refreshes due tenants every [`ACTIVE_REFRESH`], and at
    /// once for a tenant that needs its first view, until `shutdown`.
    pub(crate) async fn run(&self, postgres: &WyrdPostgres, shutdown: CancellationToken) {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = self.wake.notified() => {}
                () = tokio::time::sleep(ACTIVE_REFRESH) => {}
            }
            let now = Instant::now();
            self.sync_where(postgres, |usage| usage.due(now)).await;
        }
    }

    /// Persists every tenant holding usage or running calls once and
    /// refreshes its shared view, logging failures.
    pub(crate) async fn flush(&self, postgres: &WyrdPostgres) {
        self.sync_where(postgres, |usage| !usage.clean()).await;
    }

    /// Flushes, then retries every [`DRAIN_RETRY`] each tenant whose usage
    /// is still unpersisted until all of it commits, as the final step of
    /// shutdown drain.
    ///
    /// Each retry replaces absolute totals, so a write that failed
    /// or committed uncertainly is counted once. Never returns while storage
    /// keeps failing; shutdown drain bounds it by its deadline.
    pub(crate) async fn drain(&self, postgres: &WyrdPostgres) {
        self.flush(postgres).await;
        while self.tenants().iter().any(|(_, usage)| usage.unpersisted()) {
            tokio::time::sleep(DRAIN_RETRY).await;
            self.sync_where(postgres, TenantUsage::unpersisted).await;
        }
    }
}

/// Start of the earliest window admission or settlement still reads: the
/// minute before the one containing `now`.
fn window_floor(now: DateTime<Utc>) -> DateTime<Utc> {
    let seconds = now.timestamp();
    DateTime::from_timestamp(seconds - seconds.rem_euclid(60), 0).unwrap_or(now)
        - TimeDelta::minutes(1)
}

/// The retryable refusal of a covered call without usable usage state.
fn refused(reason: &str) -> WyrdError {
    tracing::warn!(reason, "gateway call refused before dispatch");
    WyrdError::ServiceUnavailable {
        message: format!("{reason}; retry shortly"),
        details: json!({}),
    }
}

/// Maps a storage failure of background synchronization.
fn unavailable(error: impl std::fmt::Display) -> WyrdError {
    WyrdError::ServiceUnavailable {
        message: format!("gateway usage storage is unavailable: {error}"),
        details: json!({}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shared view with no other usage, committed now.
    ///
    /// # Panics
    /// Panics when `usage` is at capacity with no clean tenant to evict, so
    /// `tenant` is not retained.
    fn fresh(usage: &GatewayUsage, tenant: DataTenantId) {
        GatewayUsage::retain(&mut usage.tenants(), tenant);
        let batch = usage.batch(tenant).expect("batch");
        usage.apply(tenant, &batch, GatewayUsageView::default());
    }

    /// A one-request limit.
    fn one_request(key: &str) -> LimitCharge {
        LimitCharge {
            key: key.to_owned(),
            requests: Some(1),
            tokens: None,
            concurrent: None,
            hold: 0,
            lease: false,
        }
    }

    /// One-call concurrency.
    fn one_call(key: &str) -> LimitCharge {
        LimitCharge {
            key: key.to_owned(),
            requests: None,
            tokens: None,
            concurrent: Some(1),
            hold: 0,
            lease: true,
        }
    }

    /// A charge against a refusing 10-unit tenant budget over every call
    /// for the day starting at `start`, reserving `reserve` under
    /// `reservation`.
    fn budget(start: DateTime<Utc>, reserve: &str, reservation: Option<Uuid>) -> BudgetCharge {
        BudgetCharge {
            period: BudgetPeriod {
                subject: GatewayPolicySubject::Tenant,
                target: GatewayPolicyTarget::All,
                start,
                end: start + TimeDelta::days(1),
            },
            amount: cost("10"),
            reserve: cost(reserve),
            reservation,
            reject: true,
        }
    }

    /// An exact cost.
    fn cost(text: &str) -> GatewayCost {
        GatewayCost::parse(text).expect("cost")
    }

    /// A tenant without a view is unready and charges nothing; admission
    /// charges local headroom once, keeps tenants apart, and releases
    /// concurrency on settlement.
    ///
    /// # Panics
    /// Panics when a decision differs from the one described.
    #[test]
    fn local_admission_spends_headroom_once_per_tenant() {
        let usage = GatewayUsage::default();
        let (tenant, other) = (DataTenantId::new_v7(), DataTenantId::new_v7());
        let window = window_floor(Utc::now());
        let admit = |tenant, limits: &[LimitCharge]| {
            usage
                .admit(tenant, window, limits, Vec::new())
                .expect("decides")
        };
        assert_eq!(admit(tenant, &[one_request("k")]), Outcome::Unready);

        fresh(&usage, tenant);
        fresh(&usage, other);
        assert_eq!(admit(tenant, &[one_request("k")]), Outcome::Admitted);
        assert_eq!(
            admit(tenant, &[one_request("k")]),
            Outcome::Exhausted(vec!["k".to_owned()])
        );
        assert_eq!(admit(other, &[one_request("k")]), Outcome::Admitted);

        assert_eq!(admit(tenant, &[one_call("c")]), Outcome::Admitted);
        assert_eq!(
            admit(tenant, &[one_call("c")]),
            Outcome::Exhausted(vec!["c".to_owned()])
        );
        usage.settle(tenant, window, &[], &["c".to_owned()], Vec::new());
        assert_eq!(admit(tenant, &[one_call("c")]), Outcome::Admitted);
    }

    /// A budget's spend is this process's one absolute total plus other
    /// servers' committed totals, each counted once: a reservation adds its
    /// reserve, settlement replaces it with the actual cost, lower or
    /// higher, a duplicate settlement changes nothing, and a settlement
    /// during a flush stays to be published by the next one.
    ///
    /// # Panics
    /// Panics when a total, decision, or published batch differs from the
    /// one described.
    #[test]
    fn gateway_cache_spend_settlement() {
        let usage = GatewayUsage::default();
        let tenant = DataTenantId::new_v7();
        let window = window_floor(Utc::now());
        let key = budget(window, "0", None).period.key();
        fresh(&usage, tenant);
        let spent = |usage: &GatewayUsage| {
            usage
                .reading(tenant, window, &[], std::slice::from_ref(&key))
                .expect("a view")
                .spend[&key]
                .clone()
        };
        let settle = |reservation, actual: &str| {
            usage.settle(
                tenant,
                window,
                &[],
                &[],
                vec![Settled {
                    reservation,
                    actual: cost(actual),
                }],
            );
        };

        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let admit = |charge| {
            usage
                .admit(tenant, window, &[], vec![charge])
                .expect("decides")
        };
        assert_eq!(admit(budget(window, "6", Some(first))), Outcome::Admitted);
        assert_eq!(
            admit(budget(window, "5", None)),
            Outcome::BudgetExceeded(vec![key.clone()])
        );
        assert_eq!(spent(&usage), cost("6"));
        settle(first, "2");
        settle(first, "1");
        assert_eq!(spent(&usage), cost("2"), "settled lower once");

        assert_eq!(admit(budget(window, "3", Some(second))), Outcome::Admitted);
        let batch = usage.batch(tenant).expect("batch");
        assert_eq!(batch.spend.len(), 1);
        assert_eq!(cost(&batch.spend[0].spend), cost("5"), "an absolute total");
        settle(second, "4");
        let other = GatewayUsageView {
            spend: vec![GatewayBudgetSpend {
                spend: "3".to_owned(),
                ..batch.spend[0].clone()
            }],
            ..GatewayUsageView::default()
        };
        usage.apply(tenant, &batch, other);
        assert_eq!(
            spent(&usage),
            cost("9"),
            "settled higher, others counted once"
        );
        assert!(
            usage
                .tenants()
                .peek(&tenant)
                .is_some_and(TenantUsage::unpersisted),
            "the settlement during the flush awaits the next one"
        );
        let next = usage.batch(tenant).expect("batch");
        assert_eq!(cost(&next.spend[0].spend), cost("6"));
        assert!(next.publish);
    }

    /// A report-only budget is charged past its amount and never refuses;
    /// an exhausted refusing budget names only its own key, and a budget of
    /// another target keeps its own total.
    ///
    /// # Panics
    /// Panics when a decision or total differs from the one described.
    #[test]
    fn budget_exhaustion_actions_and_targets_are_independent() {
        let usage = GatewayUsage::default();
        let tenant = DataTenantId::new_v7();
        let window = window_floor(Utc::now());
        fresh(&usage, tenant);
        let report = |reserve: &str| BudgetCharge {
            reject: false,
            ..budget(window, reserve, Some(Uuid::new_v4()))
        };
        let deployment = |reserve: &str| {
            let mut charge = budget(window, reserve, Some(Uuid::new_v4()));
            charge.period.target = GatewayPolicyTarget::Deployment {
                deployment: wyrd_spec::ids::ProviderDeploymentName::new("dep-a")
                    .expect("deployment name"),
            };
            charge
        };
        let (all_key, deployment_key) = (report("0").period.key(), deployment("0").period.key());
        assert_ne!(all_key, deployment_key, "targets key budgets apart");
        let admit = |charges| usage.admit(tenant, window, &[], charges).expect("decides");
        let spent = || {
            let reading = usage
                .reading(
                    tenant,
                    window,
                    &[],
                    &[all_key.clone(), deployment_key.clone()],
                )
                .expect("a view");
            (
                reading.spend.get(&all_key).cloned(),
                reading.spend.get(&deployment_key).cloned(),
            )
        };

        assert_eq!(admit(vec![report("12")]), Outcome::Admitted);
        assert_eq!(
            admit(vec![report("3"), deployment("4")]),
            Outcome::Admitted,
            "a report-only budget past its amount admits"
        );
        assert_eq!(spent(), (Some(cost("15")), Some(cost("4"))));
        assert_eq!(
            admit(vec![report("1"), deployment("7")]),
            Outcome::BudgetExceeded(vec![deployment_key.clone()]),
            "only the exhausted refusing budget is named"
        );
        assert_eq!(
            spent(),
            (Some(cost("15")), Some(cost("4"))),
            "a refusal charges neither budget"
        );
    }

    /// A full reservation buffer refuses with the retryable 503, charges
    /// nothing, and wakes background persistence; settlement frees it.
    ///
    /// # Panics
    /// Panics when the refusal differs, charges, or does not wake, or when
    /// settlement does not restore admission.
    #[test]
    fn full_reservations_refuse_until_settled() {
        use futures_util::FutureExt as _;

        let usage = GatewayUsage::default();
        let tenant = DataTenantId::new_v7();
        let window = window_floor(Utc::now());
        fresh(&usage, tenant);
        let ids: Vec<Uuid> = (0..PENDING_ENTRIES).map(|_| Uuid::new_v4()).collect();
        let fill = ids
            .iter()
            .map(|id| budget(window, "0.001", Some(*id)))
            .collect();
        assert_eq!(
            usage.admit(tenant, window, &[], fill).expect("fills"),
            Outcome::Admitted
        );
        let error = usage
            .admit(
                tenant,
                window,
                &[one_request("k")],
                vec![budget(window, "0.001", Some(Uuid::new_v4()))],
            )
            .expect_err("refused before charging");
        assert_eq!(error.code(), "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
        assert!(
            usage.wake.notified().now_or_never().is_some(),
            "the refusal wakes persistence"
        );

        let settled = ids
            .iter()
            .map(|id| Settled {
                reservation: *id,
                actual: cost("0"),
            })
            .collect();
        usage.settle(tenant, window, &[], &[], settled);
        assert_eq!(
            usage
                .admit(
                    tenant,
                    window,
                    &[one_request("k")],
                    vec![budget(window, "1", Some(Uuid::new_v4()))]
                )
                .expect("admits"),
            Outcome::Admitted,
            "the refusal charged nothing"
        );
    }
}

#[cfg(test)]
mod pg_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tracing::Instrument as _;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_testing::StatementCapture;

    use super::*;

    /// A one-request limit under `key`.
    fn one_request(key: &str) -> LimitCharge {
        LimitCharge {
            key: key.to_owned(),
            requests: Some(1),
            tokens: None,
            concurrent: None,
            hold: 0,
            lease: false,
        }
    }

    /// A cold tenant's concurrent covered calls share one shared-view read,
    /// after which the first call is admitted without another attempt and a
    /// held view issues no SQL; an exhausted quota still denies.
    ///
    /// # Panics
    /// Panics when the fixture fails, the misses read more than once, a
    /// warm readiness issues SQL, or an admission decides otherwise.
    #[tokio::test]
    async fn gateway_cache_usage_coalesces() {
        let capture = StatementCapture::installed(&["gateway_cache"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let postgres = fixture.wyrd_postgres().clone();
        let tenant = fixture.data_tenant_id();
        let usage = GatewayUsage::default();
        let window = window_floor(Utc::now()) + TimeDelta::minutes(1);
        let admit = || usage.admit(tenant, window, &[one_request("k")], Vec::new());
        assert_eq!(admit().expect("decides"), Outcome::Unready);
        capture.take();

        let misses = (0..4).map(|_| usage.ready(&postgres, tenant));
        for ready in futures_util::future::join_all(misses)
            .instrument(tracing::info_span!("gateway_cache_usage"))
            .await
        {
            ready.expect("the shared view loads");
        }
        let reads = capture.take_touching(&["gateway_usage_windows"]);
        assert_eq!(reads.len(), 1, "four misses read once: {reads:?}");

        assert_eq!(admit().expect("decides"), Outcome::Admitted, "first call");
        usage
            .ready(&postgres, tenant)
            .instrument(tracing::info_span!("gateway_cache_usage"))
            .await
            .expect("held");
        assert_eq!(capture.take(), Vec::new(), "a held view issues no SQL");
        assert_eq!(
            admit().expect("decides"),
            Outcome::Exhausted(vec!["k".to_owned()])
        );
    }

    /// Another server's committed usage reaches this server's shared view
    /// through the usage listener, well before its idle refresh, and the
    /// read that applies it writes nothing back.
    ///
    /// # Panics
    /// Panics when the fixture fails, the change is not applied in time, or
    /// the reading server wrote usage.
    #[tokio::test]
    async fn gateway_cache_usage_notifications() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let postgres = fixture.wyrd_postgres().clone();
        let tenant = fixture.data_tenant_id();
        let (writer, reader) = (GatewayUsage::default(), GatewayUsage::default());
        let window = window_floor(Utc::now()) + TimeDelta::minutes(1);
        let key = "k".to_owned();
        reader.ready(&postgres, tenant).await.expect("reader view");
        writer.ready(&postgres, tenant).await.expect("writer view");
        let counted = || {
            reader
                .reading(tenant, window, std::slice::from_ref(&key), &[])
                .map_or(0, |reading| reading.limits[&key].requests)
        };

        let shutdown = CancellationToken::new();
        let live = Notify::new();
        let listener = postgres.listener(USAGE_CHANNEL);
        let watch = listener.watch(
            shutdown.clone(),
            |up| {
                reader.listening(up);
                if up {
                    live.notify_one();
                }
            },
            |payload| reader.changed(payload),
        );
        let run = async {
            live.notified().await;
            let charge = [LimitCharge {
                requests: Some(10),
                ..one_request("k")
            }];
            assert_eq!(
                writer
                    .admit(tenant, window, &charge, Vec::new())
                    .expect("decides"),
                Outcome::Admitted
            );
            writer
                .sync(&postgres, tenant)
                .await
                .expect("writer publishes");
            while counted() != 1 {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            () = watch => panic!("the listener stopped"),
            () = reader.run(&postgres, shutdown.clone()) => panic!("the refresh stopped"),
            result = tokio::time::timeout(IDLE_REFRESH / 2, run) => {
                result.expect("the committed change is applied before the idle refresh");
            }
        }
        shutdown.cancel();

        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let written: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM wyrd.gateway_usage_windows WHERE server_id = $1) \
                  + (SELECT count(*) FROM wyrd.gateway_usage_concurrency WHERE server_id = $1) \
                  + (SELECT count(*) FROM wyrd.gateway_usage_spend WHERE server_id = $1)",
        )
        .bind(reader.server)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("rows read");
        assert_eq!(written, 0, "a notification-driven read writes nothing");
    }

    /// Waits until a synchronization's spend write is blocked behind the
    /// lock another session holds on the spend table.
    ///
    /// # Panics
    /// Panics when no write blocks within ten seconds.
    async fn spend_write_blocked(pool: &sqlx::PgPool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let blocked: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity
                      WHERE pid <> pg_backend_pid() AND wait_event_type = 'Lock'
                        AND query LIKE '%INSERT INTO wyrd.gateway_usage_spend%'",
                )
                .fetch_one(pool)
                .await
                .expect("activity reads");
                if blocked > 0 {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the spend write blocks");
    }

    /// Completed budget-only spend, with no window, reservation or running
    /// call left, survives a synchronization cancelled after it took its
    /// batch: drain still persists it. A commit acknowledges only the
    /// spend its batch captured, so a settlement made while that commit
    /// was pending stays unpersisted until drain writes it, and the stored
    /// absolute total counts each settlement exactly once.
    ///
    /// # Panics
    /// Panics when the fixture fails, cancelled or newer spend is reported
    /// persisted, or the stored total differs from the settled spend.
    #[tokio::test]
    async fn gateway_cache_spend_publication() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let postgres = fixture.wyrd_postgres().clone();
        let tenant = fixture.data_tenant_id();
        let admin = fixture.superuser_pool().expect("superuser pool");
        let usage = Arc::new(GatewayUsage::default());
        usage.ready(&postgres, tenant).await.expect("first view");
        let window = window_floor(Utc::now());
        let spend = |actual: &str| {
            let reservation = Uuid::new_v4();
            let charge = BudgetCharge {
                period: BudgetPeriod {
                    subject: GatewayPolicySubject::Tenant,
                    target: GatewayPolicyTarget::All,
                    start: window,
                    end: window + TimeDelta::days(1),
                },
                amount: GatewayCost::parse("10").expect("cost"),
                reserve: GatewayCost::parse("1").expect("cost"),
                reservation: Some(reservation),
                reject: true,
            };
            assert_eq!(
                usage
                    .admit(tenant, window, &[], vec![charge])
                    .expect("decides"),
                Outcome::Admitted
            );
            usage.settle(
                tenant,
                window,
                &[],
                &[],
                vec![Settled {
                    reservation,
                    actual: GatewayCost::parse(actual).expect("cost"),
                }],
            );
        };
        let unpersisted = || {
            usage
                .tenants()
                .peek(&tenant)
                .is_some_and(TenantUsage::unpersisted)
        };
        let stored = || async {
            let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
            let total: Option<String> = sqlx::query_scalar(
                "SELECT spend::text FROM wyrd.gateway_usage_spend WHERE server_id = $1",
            )
            .bind(usage.server)
            .fetch_optional(&mut **conn.transaction())
            .await
            .expect("spend reads");
            total.map(|total| GatewayCost::parse(&total).expect("stored cost"))
        };
        let sync = || {
            let (usage, postgres) = (Arc::clone(&usage), postgres.clone());
            tokio::spawn(async move { usage.sync(&postgres, tenant).await })
        };
        let lock = || async {
            let mut lock = admin.begin().await.expect("lock transaction");
            sqlx::query("LOCK TABLE wyrd.gateway_usage_spend IN SHARE MODE")
                .execute(&mut *lock)
                .await
                .expect("spend table locked");
            lock
        };

        spend("0.25");
        let held = lock().await;
        let cancelled = sync();
        spend_write_blocked(&admin).await;
        cancelled.abort();
        assert!(cancelled.await.is_err_and(|error| error.is_cancelled()));
        held.rollback().await.expect("lock released");
        assert!(unpersisted(), "cancelled spend stays to be persisted");

        let held = lock().await;
        let pending = sync();
        spend_write_blocked(&admin).await;
        spend("0.5");
        held.rollback().await.expect("lock released");
        pending
            .await
            .expect("synchronization joins")
            .expect("synchronization commits");
        assert_eq!(
            stored().await,
            Some(GatewayCost::parse("0.25").expect("cost"))
        );
        assert!(unpersisted(), "a commit acknowledges only what it captured");

        tokio::time::timeout(Duration::from_secs(10), usage.drain(&postgres))
            .await
            .expect("drain persists before its deadline");
        assert!(!unpersisted());
        assert_eq!(
            stored().await,
            Some(GatewayCost::parse("0.75").expect("cost")),
            "each settlement counted exactly once"
        );
    }

    /// Usage retaining at most one tenant.
    fn one_tenant() -> Arc<GatewayUsage> {
        Arc::new(GatewayUsage {
            tenants: Mutex::new(LruCache::new(NonZeroUsize::MIN)),
            ..GatewayUsage::default()
        })
    }

    /// The synchronization serialization `usage` holds for `tenant`.
    ///
    /// # Panics
    /// Panics when `tenant` is not retained.
    fn serial(usage: &GatewayUsage, tenant: DataTenantId) -> Arc<tokio::sync::Mutex<()>> {
        usage
            .tenants()
            .peek(&tenant)
            .map(|usage| Arc::clone(&usage.sync))
            .expect("tenant retained")
    }

    /// Handles to `tenant`'s serialization, counting the one this takes.
    fn handles(usage: &GatewayUsage, tenant: DataTenantId) -> usize {
        Arc::strong_count(&serial(usage, tenant))
    }

    /// Waits until a synchronization of `tenant` takes a handle to its
    /// serialization beyond the `before` already counted.
    ///
    /// # Panics
    /// Panics when none starts within ten seconds.
    async fn in_flight(usage: &GatewayUsage, tenant: DataTenantId, before: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while handles(usage, tenant) <= before {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the synchronization starts");
    }

    /// A synchronization waiting on or holding its tenant's serialization
    /// keeps that tenant from eviction even when it holds no usage, so
    /// capacity pressure refuses other tenants rather than replacing the
    /// serialization; completion and cancellation each release it.
    ///
    /// # Panics
    /// Panics when the fixture or a synchronization fails, the in-flight
    /// tenant is evicted or its serialization replaced, or a finished
    /// synchronization still pins its tenant.
    #[tokio::test]
    async fn in_flight_synchronization_pins_its_tenant() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let postgres = fixture.wyrd_postgres().clone();
        let tenant = fixture.data_tenant_id();
        let other = fixture
            .seed_additional_tenant("usage-eviction-other")
            .await
            .expect("other tenant seeds");
        let usage = one_tenant();
        usage.sync(&postgres, tenant).await.expect("first view");
        assert!(
            usage
                .tenants()
                .peek(&tenant)
                .is_some_and(TenantUsage::clean),
            "the tenant holds no usage"
        );
        let original = serial(&usage, tenant);

        let held = Arc::clone(&original).lock_owned().await;
        let before = handles(&usage, tenant);
        let waiting = tokio::spawn({
            let (usage, postgres) = (Arc::clone(&usage), postgres.clone());
            async move { usage.sync(&postgres, tenant).await }
        });
        in_flight(&usage, tenant, before).await;
        let refused = usage
            .sync(&postgres, other)
            .await
            .expect_err("an in-flight tenant is not evicted");
        assert_eq!(refused.code(), "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
        let window = window_floor(Utc::now());
        assert!(usage.admit(other, window, &[], Vec::new()).is_err());
        assert!(Arc::ptr_eq(&serial(&usage, tenant), &original));
        drop(held);
        waiting
            .await
            .expect("synchronization joins")
            .expect("synchronization commits");
        drop(original);

        usage
            .sync(&postgres, other)
            .await
            .expect("a finished synchronization releases its tenant");
        let held = serial(&usage, other).lock_owned().await;
        let before = handles(&usage, other);
        let cancelled = tokio::spawn({
            let (usage, postgres) = (Arc::clone(&usage), postgres.clone());
            async move { usage.sync(&postgres, other).await }
        });
        in_flight(&usage, other, before).await;
        cancelled.abort();
        assert!(
            cancelled.await.is_err_and(|error| error.is_cancelled()),
            "the waiting synchronization is cancelled"
        );
        drop(held);
        usage
            .sync(&postgres, tenant)
            .await
            .expect("a cancelled synchronization releases its tenant");
    }
}
