//! Real-time per-server Scribe ingress counter and periodic Postgres sync for
//! `bifrost_ingress` budgets, plus Scribe ingress watermark heartbeat updates.
//!
//! Mirrors [`crate::components::gateway::usage::GatewayUsage`]: each server
//! increments its own in-memory `(tenant, period)` counter on Scribe's first
//! durable commit (zero IO on the write path), and every [`SYNC_INTERVAL`]
//! upserts its absolute `server_id` totals into
//! `wyrd.tenant_ingress_budget_usage` while deleting expired periods.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use bifrost_oracle::scribe::ScribeImpl;
use bifrost_oracle::usage::IngressBudgetObserver;
use chrono::{DateTime, Utc};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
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

/// Immutable snapshot of active period counters shared lock-free with appends.
type BucketTable = HashMap<IngressBucketKey, Arc<AtomicU64>>;

/// Saturating-adds `bytes` to `counter` without wrapping past `u64::MAX`.
fn saturating_add(counter: &AtomicU64, bytes: u64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
        Some(total.saturating_add(bytes))
    });
}

/// Applies signed `delta` (`canonical - estimated`) to `counter` using
/// saturating arithmetic so the counter never underflows or wraps.
fn saturating_adjust(counter: &AtomicU64, delta: i64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
        Some(if delta >= 0 {
            total.saturating_add(delta.unsigned_abs())
        } else {
            total.saturating_sub(delta.unsigned_abs())
        })
    });
}

/// One tenant-partitioned shard of lock-free atomic period byte counters.
struct TrackerShard {
    /// Immutable active-period counter map swapped via lock-free RCU so
    /// appends read wait-free and update shared `Arc<AtomicU64>` counters.
    totals: ArcSwap<BucketTable>,
}

impl TrackerShard {
    /// Initializes an empty counter shard with an empty lock-free table.
    fn new() -> Self {
        Self {
            totals: ArcSwap::from_pointee(HashMap::new()),
        }
    }

    /// Saturating-adds `bytes` to `key` without acquiring any blocking lock.
    ///
    /// Existing keys take a wait-free [`ArcSwap::load`] plus atomic update.
    /// First-seen `(tenant, period)` keys insert a shared `Arc<AtomicU64>`
    /// through lock-free copy-on-write [`ArcSwap::rcu`], then apply the
    /// saturating addition exactly once outside the retry closure.
    fn add(&self, key: IngressBucketKey, bytes: u64) {
        let table = self.totals.load();
        if let Some(counter) = table.get(&key) {
            saturating_add(counter, bytes);
            return;
        }
        let mut target: Option<Arc<AtomicU64>> = None;
        self.totals.rcu(|current| {
            if let Some(existing) = current.get(&key) {
                target = Some(Arc::clone(existing));
                return Arc::clone(current);
            }
            let mut next = (**current).clone();
            let created = Arc::new(AtomicU64::new(0));
            next.insert(key, Arc::clone(&created));
            target = Some(created);
            Arc::new(next)
        });
        if let Some(counter) = target {
            saturating_add(&counter, bytes);
        }
    }

    /// Reconciles `key` by signed `delta` without acquiring any blocking lock.
    fn adjust(&self, key: IngressBucketKey, delta: i64) {
        if delta == 0 {
            return;
        }
        if delta > 0 {
            self.add(key, delta.unsigned_abs());
            return;
        }
        let table = self.totals.load();
        if let Some(counter) = table.get(&key) {
            saturating_adjust(counter, delta);
        }
    }

    /// Removes expired periods from this shard via lock-free copy-on-write,
    /// preserving the exact `Arc<AtomicU64>` counters of active periods.
    fn retain_active(&self, day_start: DateTime<Utc>, month_start: DateTime<Utc>) {
        self.totals.rcu(|current| {
            let mut next = (**current).clone();
            next.retain(|(_, kind, start), _| match *kind {
                "calendar_day_utc" => *start >= day_start,
                "calendar_month_utc" => *start >= month_start,
                _ => false,
            });
            Arc::new(next)
        });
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
        for shard in &self.shards {
            let mut has_expired = false;
            {
                let table = shard.totals.load();
                for (&(tenant, kind, start), counter) in table.iter() {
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
                shard.retain_active(day_start, month_start);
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

    fn reconcile(&self, tenant: DataTenantId, receipt_micros: i64, delta: i64) {
        if delta == 0 {
            return;
        }
        let Some(at) = DateTime::from_timestamp_micros(receipt_micros) else {
            return;
        };
        let shard = &self.shards[shard_index(tenant)];
        if let Some((day_start, _)) = AccountingPeriod::CalendarDayUtc.bounds(at) {
            shard.adjust((tenant, "calendar_day_utc", day_start), delta);
        }
        if let Some((month_start, _)) = AccountingPeriod::CalendarMonthUtc.bounds(at) {
            shard.adjust((tenant, "calendar_month_utc", month_start), delta);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Accepted ingress saturates rather than wrapping and bypassing budgets.
    ///
    /// # Panics
    /// Panics if the counter decreases after reaching its maximum.
    #[test]
    fn accepted_ingress_saturates_at_the_counter_limit() {
        let shard = TrackerShard::new();
        let key = (
            DataTenantId::SYSTEM_OWNER,
            "calendar_day_utc",
            DateTime::<Utc>::UNIX_EPOCH,
        );

        shard.add(key, u64::MAX - 1);
        shard.add(key, 2);
        shard.add(key, 1);

        let table = shard.totals.load();
        assert_eq!(table[&key].load(Ordering::Relaxed), u64::MAX);
    }

    /// Concurrent first-key insertions and active-period rollover pruning
    /// preserve exact byte totals without blocking locks.
    ///
    /// # Panics
    /// Panics if any concurrent increment is lost or expired keys remain.
    #[test]
    fn concurrent_inserts_and_rollover_pruning_preserve_exact_bytes() {
        let shard = Arc::new(TrackerShard::new());
        let expired_day = DateTime::<Utc>::UNIX_EPOCH;
        let active_day = expired_day + chrono::TimeDelta::days(1);
        let expired_key = (DataTenantId::SYSTEM_OWNER, "calendar_day_utc", expired_day);
        let active_key = (DataTenantId::SYSTEM_OWNER, "calendar_day_utc", active_day);
        shard.add(expired_key, 99);

        let threads = 8usize;
        let increments_per_thread = 500u64;
        let bytes_per_increment = 7u64;
        std::thread::scope(|scope| {
            for _ in 0..threads {
                let shard = Arc::clone(&shard);
                scope.spawn(move || {
                    for _ in 0..increments_per_thread {
                        shard.add(active_key, bytes_per_increment);
                    }
                });
            }
            let pruner = Arc::clone(&shard);
            scope.spawn(move || {
                for _ in 0..50 {
                    pruner.retain_active(active_day, active_day);
                }
            });
        });

        let table = shard.totals.load();
        assert!(
            !table.contains_key(&expired_key),
            "expired period must be pruned"
        );
        assert_eq!(
            table[&active_key].load(Ordering::Relaxed),
            (threads as u64) * increments_per_thread * bytes_per_increment
        );
    }

    /// Reconciling signed persistence-lane deltas converges an append-time
    /// estimate to exact canonical bytes and saturates at zero without
    /// underflowing.
    ///
    /// # Panics
    /// Panics if positive or negative reconciliation diverges from expected totals.
    #[test]
    fn reconcile_converges_estimated_ingress_to_canonical_and_saturates_at_zero() {
        let tracker = IngressBudgetTracker::new();
        let tenant = DataTenantId::new_v7();
        let at = DateTime::from_timestamp(1_780_000_000, 0).expect("timestamp");
        let micros = at.timestamp_micros();
        let (day_start, _) = AccountingPeriod::CalendarDayUtc.bounds(at).expect("day");
        let (month_start, _) = AccountingPeriod::CalendarMonthUtc
            .bounds(at)
            .expect("month");

        tracker.record(tenant, micros, 868);
        tracker.reconcile(tenant, micros, -173);
        let shard = &tracker.shards[shard_index(tenant)];
        let table = shard.totals.load();
        assert_eq!(
            table[&(tenant, "calendar_day_utc", day_start)].load(Ordering::Relaxed),
            695
        );
        assert_eq!(
            table[&(tenant, "calendar_month_utc", month_start)].load(Ordering::Relaxed),
            695
        );

        tracker.reconcile(tenant, micros, 25);
        assert_eq!(
            table[&(tenant, "calendar_day_utc", day_start)].load(Ordering::Relaxed),
            720
        );
        tracker.reconcile(tenant, micros, -10_000);
        assert_eq!(
            table[&(tenant, "calendar_day_utc", day_start)].load(Ordering::Relaxed),
            0
        );
    }
}
