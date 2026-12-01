//! Tenant resource policy: administration, the per-replica budget cache, and
//! the background measurement refresh.
//!
//! Each tenant has one effective policy revision in PostgreSQL combining its
//! own resource rules and the operator's protected rules
//! ([`wyrd_sql::queries::tenant_policies`]). [`TenantPolicies`] caches, per
//! replica and lazily, at most [`TENANTS`] tenants' rules with the snapshot
//! published for that revision, so a hit answers a budget question with no
//! SQL. A miss reads the policy and snapshot in one statement shared by every
//! concurrent miss; no request starts a measurement. Committed changes hint
//! the tenant on [`POLICY_CHANNEL`]; hints mark cached tenants dirty, and
//! [`TenantPolicies::run`] pulls at most [`PULL_BATCH`] dirty tenants each
//! [`PULL_EVERY`] and marks every cached tenant dirty each
//! [`RECONCILE_EVERY`], so a dropped hint heals. Entries are replaced, never
//! revived: a pull touches only tenants still cached, and an older fill never
//! overwrites a newer one.
//!
//! [`worker::PolicyRefresh`] measures due budget tenants in the background;
//! see that module.

pub mod routes;
pub(crate) mod worker;

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use lru::LruCache;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_runtime::Flights;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::{AccountingPeriod, BudgetExhaustionAction};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::TenantPolicyRevisionId;
use wyrd_spec::tenant_policy::{
    TenantPolicySnapshot, TenantPolicySnapshotV1, TenantResourcePolicyV1,
};
use wyrd_sql::queries::tenant_policies::{TenantPolicyEntryRow, advance, tenant_policy_entries};
use wyrd_sql::{OperatorPool, TenantConn};

use crate::state::{AppState, EngineWorker};

/// Postgres channel a committed policy or snapshot change notifies, with the
/// tenant id as payload.
pub(crate) const POLICY_CHANNEL: &str = "wyrd_tenant_policy";

/// Most tenants one replica caches.
const TENANTS: NonZeroUsize = NonZeroUsize::new(4_096).expect("4096 is non-zero");

/// Interval of the dirty-tenant pull.
const PULL_EVERY: Duration = Duration::from_secs(1);

/// Most dirty tenants one pull reads.
const PULL_BATCH: usize = 256;

/// Interval after which every cached tenant is read again.
const RECONCILE_EVERY: Duration = Duration::from_secs(60);

/// A resource a tenant budget can cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetedResource {
    /// Accepted logical Bifrost ingress in the budget's UTC period.
    BifrostIngress,
    /// Currently retained standalone object bytes; Bifrost files do not
    /// count.
    ObjectStorage,
}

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
    /// Measurement published for `revision`; absent until measured.
    pub snapshot: Option<TenantPolicySnapshotV1>,
    /// When this replica read the row.
    pub loaded_at: Instant,
}

impl TenantBudgets {
    /// Decodes one stored row.
    ///
    /// # Errors
    /// Returns the internal error when the stored revision is not a UUIDv7.
    fn from_row(row: TenantPolicyEntryRow) -> Result<Self, WyrdError> {
        let revision =
            TenantPolicyRevisionId::new(row.revision).map_err(|error| WyrdError::Internal {
                message: format!("stored tenant policy revision is invalid: {error}"),
                details: json!({}),
            })?;
        Ok(Self {
            revision,
            tenant: row.resources.0,
            operator: row.operator_resources.0,
            snapshot: row
                .snapshot
                .map(|snapshot| match snapshot.0 {
                    TenantPolicySnapshot::V1(snapshot) => snapshot,
                })
                .filter(|snapshot| snapshot.policy_revision == revision),
            loaded_at: Instant::now(),
        })
    }

    /// Whether either source configures any budget; `false` is a Disabled
    /// entry, which never refuses.
    pub fn has_budget(&self) -> bool {
        [&self.tenant, &self.operator]
            .iter()
            .any(|rules| rules.bifrost_ingress.is_some() || rules.object_storage.is_some())
    }

    /// Decides new `resource` work at `now` against both sources' budgets.
    ///
    /// A measurement counts only inside its own period, so an exhausted
    /// prior period never refuses the next one; that budget is
    /// [`BudgetDecision::NotMeasured`] until the background refresh
    /// publishes the new period.
    pub fn decide(&self, resource: BudgetedResource, now: DateTime<Utc>) -> BudgetDecision {
        let mut decision = BudgetDecision::Unbudgeted;
        for rules in [&self.tenant, &self.operator] {
            let budget = match resource {
                BudgetedResource::BifrostIngress => rules.bifrost_ingress.as_ref().map(|budget| {
                    (
                        self.ingress(budget.period, now),
                        budget.bytes.get(),
                        budget.on_exhaustion,
                    )
                }),
                BudgetedResource::ObjectStorage => rules.object_storage.as_ref().map(|budget| {
                    (
                        self.snapshot
                            .as_ref()
                            .and_then(|snapshot| snapshot.storage.as_ref())
                            .map(|storage| storage.standalone_bytes),
                        budget.bytes.get(),
                        budget.on_exhaustion,
                    )
                }),
            };
            let Some((used, limit, action)) = budget else {
                continue;
            };
            let this = match used {
                None => BudgetDecision::NotMeasured,
                Some(used) if used < limit => BudgetDecision::Within,
                Some(_) if action == BudgetExhaustionAction::Reject => BudgetDecision::Rejected,
                Some(_) => BudgetDecision::ExhaustedReported,
            };
            decision = decision.max(this);
        }
        decision
    }

    /// Bytes measured in the `period` containing `now`, if measured.
    fn ingress(&self, period: AccountingPeriod, now: DateTime<Utc>) -> Option<u64> {
        let snapshot = self.snapshot.as_ref()?;
        let slot = match period {
            AccountingPeriod::CalendarDayUtc => snapshot.ingress_day.as_ref(),
            AccountingPeriod::CalendarMonthUtc => snapshot.ingress_month.as_ref(),
        }?;
        (slot.from <= now && now < slot.to).then_some(slot.bytes)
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
    listening: AtomicBool,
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
            listening: AtomicBool::new(false),
        }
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
        if !self.listening.load(Ordering::Acquire)
            || self.sessions.load(Ordering::Acquire) != fill.session
        {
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
    pub(crate) fn changed(&self, payload: &str) {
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
    pub(crate) fn listening(&self, live: bool) {
        self.sessions.fetch_add(1, Ordering::AcqRel);
        self.listening.store(live, Ordering::Release);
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

    /// The engine worker that keeps this cache current and refreshes budget
    /// measurements: one listener on [`POLICY_CHANNEL`], the dirty-tenant
    /// pull, and the background [`worker::PolicyRefresh`] measuring through
    /// the Usage owner, all until `shutdown`. `None` without an operator
    /// pool, since every read here is cross-tenant; budget questions then
    /// fail closed as unavailable.
    pub(crate) fn refresh_worker(
        self: &Arc<Self>,
        state: &AppState,
        shutdown: CancellationToken,
    ) -> Option<EngineWorker> {
        let postgres = state.postgres.wyrd();
        let operator = postgres.operator_pool()?;
        let listener = postgres.listener(POLICY_CHANNEL);
        let cache = Arc::clone(self);
        let state = state.clone();
        Some((
            "tenant_policy_cache",
            Box::pin(async move {
                let refresh = worker::PolicyRefresh::new(move |claim| {
                    worker::usage_measurement(state.clone(), claim)
                });
                tokio::select! {
                    () = listener.watch(
                        shutdown.clone(),
                        |live| cache.listening(live),
                        |payload| cache.changed(payload),
                    ) => {}
                    () = cache.run(&operator, shutdown.clone()) => {}
                    () = refresh.run(&operator, shutdown.clone()) => {}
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
    pub(crate) async fn run(&self, operator: &OperatorPool, shutdown: CancellationToken) {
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
pub(crate) async fn advance_revision(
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
pub(crate) fn unavailable(error: impl std::fmt::Display) -> WyrdError {
    tracing::warn!(error = %error, "tenant policy store unavailable");
    WyrdError::ServiceUnavailable {
        message: "tenant policy is unavailable; retry shortly".to_owned(),
        details: json!({}),
    }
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
    use wyrd_spec::tenant_policy::{
        IngressBudget, IngressUsage, StorageCapacityBudget, TenantPolicySnapshotV1,
        TenantResourcePolicyV1,
    };
    use wyrd_spec::usage::UsageStorage;

    use super::{BudgetDecision, BudgetedResource, TenantBudgets, TenantPolicies};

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

    /// Budgets of both sources with 2026-11-30's measured ingress and
    /// stored bytes, when measured.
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
            snapshot: measured.map(|(ingress, stored)| TenantPolicySnapshotV1 {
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
                storage: Some(UsageStorage {
                    stored_bytes: stored + 1_000,
                    standalone_bytes: stored,
                    measured_at: hour(12),
                    provisional: true,
                }),
            }),
            loaded_at: Instant::now(),
        }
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
            budgets(TenantResourcePolicyV1::default(), storage, Some((0, 9)))
                .decide(BudgetedResource::ObjectStorage, hour(12)),
            BudgetDecision::Within,
            "Bifrost files, stored beyond the standalone bytes, do not count"
        );
        assert_eq!(
            stored.decide(BudgetedResource::BifrostIngress, hour(12)),
            BudgetDecision::Unbudgeted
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
    use wyrd_spec::DataTenantId;
    use wyrd_spec::accounting::BudgetExhaustionAction;
    use wyrd_spec::tenant_policy::{StorageCapacityBudget, TenantResourcePolicyV1};
    use wyrd_sql::queries::tenant_policies::{ResourceWrite, write_resources};
    use wyrd_testing::StatementCapture;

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
    }
}
