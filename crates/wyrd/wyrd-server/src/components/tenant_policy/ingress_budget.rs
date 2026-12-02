//! Real-time per-server Scribe ingress counter and periodic Postgres sync for
//! `bifrost_ingress` budgets, plus Scribe ingress watermark heartbeat updates.
//!
//! Mirrors [`crate::components::gateway::usage::GatewayUsage`]: each server
//! increments its own in-memory `(tenant, period)` counter on Scribe's first
//! durable commit (zero IO on the write path), and every [`SYNC_INTERVAL`]
//! upserts its absolute `server_id` totals into
//! `wyrd.tenant_ingress_budget_usage` while deleting expired periods.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_bifrost_redux::scribe::ScribeImpl;
use vala_bifrost_redux::usage::IngressBudgetObserver;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::AccountingPeriod;
use wyrd_sql::OperatorPool;
use wyrd_sql::queries::tenant_policies::{IngressBudgetWrite, sync_tenant_ingress_budget_usage};

/// Background sync cadence from in-memory counters to
/// `wyrd.tenant_ingress_budget_usage`.
const SYNC_INTERVAL: Duration = Duration::from_secs(5);

/// Number of tenant-partitioned counter shards so unrelated tenants never
/// contend on a process-wide lock during append or sync.
const SHARD_COUNT: usize = 64;

/// Key identifying one tenant's active ingress budget period on this pod.
type IngressBucketKey = (DataTenantId, &'static str, DateTime<Utc>);

/// One tenant-partitioned shard of atomic period byte counters.
struct TrackerShard {
    totals: RwLock<HashMap<IngressBucketKey, AtomicU64>>,
}

impl TrackerShard {
    fn new() -> Self {
        Self {
            totals: RwLock::new(HashMap::new()),
        }
    }

    /// Adds `bytes` to `key` using a shared read lock + atomic increment on
    /// the common path, acquiring a shard write lock only on the first write
    /// for `(tenant, period)` on this pod.
    fn add(&self, key: IngressBucketKey, bytes: u64) {
        {
            let guard = self
                .totals
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(counter) = guard.get(&key) {
                counter.fetch_add(bytes, Ordering::Relaxed);
                return;
            }
        }
        let mut guard = self
            .totals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let counter = guard.entry(key).or_insert_with(|| AtomicU64::new(0));
        counter.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Maps `tenant` to one fixed shard index.
fn shard_index(tenant: DataTenantId) -> usize {
    (tenant.as_uuid().as_u128() as usize) % SHARD_COUNT
}

/// Per-pod in-memory ingress byte totals keyed by `(tenant, period_kind, period_start)`.
pub struct IngressBudgetTracker {
    /// Random identity of this server process; survives no restart so prior
    /// pods' rows stay until their period ends.
    server_id: Uuid,
    /// Sharded atomic counters so appends never take a process-wide mutex.
    shards: Box<[TrackerShard; SHARD_COUNT]>,
}

impl Default for IngressBudgetTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl IngressBudgetTracker {
    /// Creates a new tracker with a fresh random `server_id`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            server_id: Uuid::now_v7(),
            shards: Box::new(std::array::from_fn(|_| TrackerShard::new())),
        }
    }

    /// Flushes this pod's active-period ingress totals into
    /// `wyrd.tenant_ingress_budget_usage`, prunes expired periods, and updates
    /// this pod's `oldest_unemitted_usage_at` watermark on `vala.cluster_nodes`
    /// when a local Scribe is running.
    ///
    /// # Errors
    /// Returns a diagnostic string when Postgres rejects the sync.
    pub async fn sync_once(
        &self,
        wyrd_operator: &OperatorPool,
        vala_operator: Option<&vala_sql::OperatorPool>,
        scribe: Option<(Uuid, &Arc<ScribeImpl>)>,
    ) -> Result<(), String> {
        let now = Utc::now();
        let Some((day_start, _)) = AccountingPeriod::CalendarDayUtc.bounds(now) else {
            return Ok(());
        };
        let Some((month_start, _)) = AccountingPeriod::CalendarMonthUtc.bounds(now) else {
            return Ok(());
        };
        let mut writes = Vec::new();
        for shard in self.shards.iter() {
            let mut has_expired = false;
            {
                let guard = shard
                    .totals
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for (&(tenant, kind, start), counter) in guard.iter() {
                    let active = match kind {
                        "calendar_day_utc" => start >= day_start,
                        "calendar_month_utc" => start >= month_start,
                        _ => false,
                    };
                    if active {
                        let bytes = counter.load(Ordering::Relaxed);
                        writes.push(IngressBudgetWrite {
                            data_tenant_id: tenant.as_uuid(),
                            period_kind: kind,
                            period_start: start,
                            bytes: i64::try_from(bytes).unwrap_or(i64::MAX),
                        });
                    } else {
                        has_expired = true;
                    }
                }
            }
            if has_expired {
                let mut guard = shard
                    .totals
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.retain(|(_, kind, start), _| match *kind {
                    "calendar_day_utc" => *start >= day_start,
                    "calendar_month_utc" => *start >= month_start,
                    _ => false,
                });
            }
        }
        sync_tenant_ingress_budget_usage(
            wyrd_operator,
            self.server_id,
            &writes,
            day_start,
            month_start,
        )
        .await
        .map_err(|error| format!("sync tenant ingress budget usage: {error}"))?;

        if let (Some(vala_op), Some((node_id, scribe_impl))) = (vala_operator, scribe) {
            let watermark = scribe_impl.oldest_unemitted_usage_at();
            let _ = sqlx::query(
                "UPDATE vala.cluster_nodes \
                    SET oldest_unemitted_usage_at = $3 \
                  WHERE data_tenant_id = $1 AND node_id = $2 AND role = 'scribe'",
            )
            .bind(DataTenantId::SYSTEM_OWNER.as_uuid())
            .bind(node_id)
            .bind(watermark)
            .execute(vala_op.pool())
            .await
            .inspect_err(|error| {
                tracing::warn!(%error, "failed to update Scribe ingress usage watermark");
            });
        }
        Ok(())
    }

    /// Runs [`Self::sync_once`] every [`SYNC_INTERVAL`] until `shutdown`.
    pub(crate) async fn run(
        self: Arc<Self>,
        wyrd_operator: OperatorPool,
        vala_operator: Option<vala_sql::OperatorPool>,
        scribe: Option<(Uuid, Arc<ScribeImpl>)>,
        shutdown: CancellationToken,
    ) {
        let mut ticks = tokio::time::interval(SYNC_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    let scribe_ref = scribe.as_ref().map(|(id, s)| (*id, s));
                    let _ = self.sync_once(&wyrd_operator, vala_operator.as_ref(), scribe_ref).await;
                    return;
                }
                _ = ticks.tick() => {}
            }
            let scribe_ref = scribe.as_ref().map(|(id, s)| (*id, s));
            if let Err(error) = self
                .sync_once(&wyrd_operator, vala_operator.as_ref(), scribe_ref)
                .await
            {
                tracing::warn!(%error, "tenant ingress budget sync failed");
            }
        }
    }
}

impl IngressBudgetObserver for IngressBudgetTracker {
    fn record(&self, tenant: DataTenantId, receipt_micros: i64, bytes: u64) {
        let Some(at) = DateTime::from_timestamp_micros(receipt_micros) else {
            return;
        };
        let shard = &self.shards[shard_index(tenant)];
        if let Some((day_start, _)) = AccountingPeriod::CalendarDayUtc.bounds(at) {
            shard.add((tenant, "calendar_day_utc", day_start), bytes);
        }
        if let Some((month_start, _)) = AccountingPeriod::CalendarMonthUtc.bounds(at) {
            shard.add((tenant, "calendar_month_utc", month_start), bytes);
        }
    }
}
