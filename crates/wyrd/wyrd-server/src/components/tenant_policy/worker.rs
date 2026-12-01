//! The background budget measurement refresh.
//!
//! Every [`SWEEP`] the worker claims the oldest due budget tenants, at most
//! [`CONCURRENCY`] running and [`BATCH`] per claim, each for [`LEASE`], in
//! one short transaction that commits before measuring. Each measurement
//! has [`ATTEMPT`] to finish; no database lock is held while it runs. A
//! result publishes only under its still-live claim and still-effective
//! revision and schedules the next refresh [`REFRESH`] later; a stale result
//! is discarded. A failed or late attempt releases its claim, keeps the last
//! published snapshot and retries [`REFRESH`] later through the same
//! scheduling. Tenants are discovered from their scheduling rows, never from
//! requests or replica caches.

use std::future::Future;
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::TenantPolicyRevisionId;
use wyrd_spec::tenant_policy::{TenantPolicySnapshot, TenantPolicySnapshotV1};
use wyrd_sql::OperatorPool;
use wyrd_sql::queries::tenant_policies::{
    TenantPolicyClaim, claim_due_tenant_policies, publish_tenant_policy_snapshot,
    release_tenant_policy_claim,
};

use crate::components::usage::service::UsageReports;
use crate::state::AppState;

/// Interval between claim sweeps.
const SWEEP: Duration = Duration::from_secs(1);

/// Most measurements running at once.
const CONCURRENCY: usize = 8;

/// Most tenants one sweep claims.
const BATCH: usize = 256;

/// How long one measurement may run.
const ATTEMPT: Duration = Duration::from_secs(30);

/// How long a claim is held before another worker may take it.
const LEASE: Duration = Duration::from_secs(120);

/// Target interval between one tenant's refreshes, and the retry delay of a
/// failed attempt.
const REFRESH: Duration = Duration::from_secs(60);

/// The shared background refresh, measuring through `measure`.
///
/// `measure` reads one claimed tenant's usage for its rules and returns the
/// fixed-slot snapshot; the worker stamps it with the claimed revision.
pub(crate) struct PolicyRefresh<M> {
    /// The usage measurement of one claimed tenant.
    measure: M,
}

impl<M, F> PolicyRefresh<M>
where
    M: Fn(TenantPolicyClaim) -> F,
    F: Future<Output = Result<TenantPolicySnapshotV1, WyrdError>>,
{
    /// A refresh measuring with `measure`.
    pub(crate) const fn new(measure: M) -> Self {
        Self { measure }
    }

    /// Claims, measures and publishes until `shutdown`; in-flight attempts
    /// are dropped and their claims lapse.
    pub(crate) async fn run(&self, operator: &OperatorPool, shutdown: CancellationToken) {
        let mut running = FuturesUnordered::new();
        let mut sweep = tokio::time::interval(SWEEP);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let swept = tokio::select! {
                () = shutdown.cancelled() => return,
                Some(()) = running.next(), if !running.is_empty() => false,
                _ = sweep.tick() => true,
            };
            let free = CONCURRENCY.saturating_sub(running.len()).min(BATCH);
            if !swept || free == 0 {
                continue;
            }
            match claim_due_tenant_policies(
                operator,
                i64::try_from(free).unwrap_or(i64::MAX),
                LEASE.as_secs_f64(),
            )
            .await
            {
                Ok(claims) => {
                    for claim in claims {
                        running.push(self.attempt(operator, claim));
                    }
                }
                Err(error) => tracing::warn!(error = %error, "tenant policy claim failed"),
            }
        }
    }

    /// Measures one claim within [`ATTEMPT`], then publishes or releases it.
    async fn attempt(&self, operator: &OperatorPool, claim: TenantPolicyClaim) {
        let tenant = claim.data_tenant_id;
        let measured = match tokio::time::timeout(ATTEMPT, (self.measure)(claim.clone())).await {
            Ok(measured) => measured,
            Err(_) => Err(WyrdError::ServiceUnavailable {
                message: "tenant usage measurement exceeded its attempt deadline".to_owned(),
                details: json!({}),
            }),
        }
        .and_then(|snapshot| stamped(&claim, snapshot));
        let outcome = match measured {
            Ok(snapshot) => publish_tenant_policy_snapshot(
                operator,
                &claim,
                &snapshot,
                REFRESH.as_secs_f64(),
            )
            .await
            .map(|published| {
                if !published {
                    tracing::debug!(tenant = %tenant, "stale tenant policy measurement discarded");
                }
            }),
            Err(error) => {
                tracing::warn!(tenant = %tenant, error = %error, "tenant usage measurement failed");
                release_tenant_policy_claim(operator, &claim, REFRESH.as_secs_f64()).await
            }
        };
        if let Err(error) = outcome {
            tracing::warn!(tenant = %tenant, error = %error, "tenant policy refresh could not settle; its claim lapses");
        }
    }
}

/// The revision `claim` measures.
///
/// # Errors
/// Returns the internal error when the claimed revision is not a UUIDv7.
fn claimed_revision(claim: &TenantPolicyClaim) -> Result<TenantPolicyRevisionId, WyrdError> {
    TenantPolicyRevisionId::new(claim.policy_revision).map_err(|error| WyrdError::Internal {
        message: format!("claimed tenant policy revision is invalid: {error}"),
        details: json!({}),
    })
}

/// `snapshot` stamped with the revision `claim` measured.
///
/// # Errors
/// Returns the internal error when the claimed revision is not a UUIDv7.
fn stamped(
    claim: &TenantPolicyClaim,
    snapshot: TenantPolicySnapshotV1,
) -> Result<TenantPolicySnapshot, WyrdError> {
    Ok(TenantPolicySnapshot::V1(TenantPolicySnapshotV1 {
        policy_revision: claimed_revision(claim)?,
        ..snapshot
    }))
}

/// The production measurement of one claim, by the Usage owner: the
/// current day's and month's accepted ingress when either source budgets
/// ingress, and current stored bytes when either budgets object storage.
///
/// # Errors
/// Returns the internal error for an invalid claimed tenant or revision, and
/// the Usage owner's error when its reads fail; the claim is then released
/// and the last published snapshot kept.
pub(crate) async fn usage_measurement(
    state: AppState,
    claim: TenantPolicyClaim,
) -> Result<TenantPolicySnapshotV1, WyrdError> {
    let tenant = DataTenantId::new(claim.data_tenant_id).map_err(|error| WyrdError::Internal {
        message: format!("claimed tenant is invalid: {error}"),
        details: json!({}),
    })?;
    let sources = [&claim.resources.0, &claim.operator_resources.0];
    UsageReports::new(&state)
        .measure(
            tenant,
            claimed_revision(&claim)?,
            sources.iter().any(|rules| rules.bifrost_ingress.is_some()),
            sources.iter().any(|rules| rules.object_storage.is_some()),
        )
        .await
}

#[cfg(test)]
mod pg_tests {
    use std::num::NonZeroU64;

    use chrono::Utc;
    use serde_json::json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::accounting::BudgetExhaustionAction;
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::ids::TenantPolicyRevisionId;
    use wyrd_spec::tenant_policy::{
        StorageCapacityBudget, TenantPolicySnapshot, TenantPolicySnapshotV1, TenantResourcePolicyV1,
    };
    use wyrd_spec::usage::UsageStorage;
    use wyrd_sql::queries::tenant_policies::{
        ResourceWrite, claim_due_tenant_policies, tenant_policy_entries, write_resources,
    };

    use super::{LEASE, PolicyRefresh};

    /// A measurement of `stored_bytes`, stamped with a placeholder revision
    /// the worker must replace.
    fn measured(stored_bytes: u64) -> TenantPolicySnapshotV1 {
        TenantPolicySnapshotV1 {
            policy_revision: TenantPolicyRevisionId::new(Uuid::now_v7()).expect("v7 revision"),
            meter_version: 1,
            ingress_day: None,
            ingress_month: None,
            storage: Some(UsageStorage {
                stored_bytes,
                standalone_bytes: stored_bytes,
                measured_at: Utc::now(),
                provisional: true,
            }),
        }
    }

    /// A successful attempt publishes the measurement stamped with the
    /// claimed revision; a failed one releases its claim and keeps the last
    /// published snapshot.
    ///
    /// # Panics
    /// Panics when the fixture fails or an attempt settles differently.
    #[tokio::test]
    async fn attempts_publish_stamped_measurements_and_release_failures() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let operator = fixture.operator_pool();
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenant = fixture.data_tenant_id();
        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        let current: Uuid = sqlx::query_scalar(
            "SELECT revision FROM wyrd.tenant_policies WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("revision reads");
        let rules = TenantResourcePolicyV1 {
            object_storage: Some(StorageCapacityBudget {
                bytes: NonZeroU64::new(10).expect("non-zero"),
                on_exhaustion: BudgetExhaustionAction::Reject,
            }),
            ..TenantResourcePolicyV1::default()
        };
        let written = write_resources(&mut conn, tenant, current, ResourceWrite::Tenant(&rules))
            .await
            .expect("writes")
            .expect("current revision");
        conn.commit().await.expect("commits");
        let claim = || async {
            let mut claims = claim_due_tenant_policies(operator, 8, LEASE.as_secs_f64())
                .await
                .expect("claims");
            assert_eq!(claims.len(), 1, "only the budget tenant is due");
            claims.remove(0)
        };
        let published = || async {
            let entry = tenant_policy_entries(operator, &[tenant.as_uuid()])
                .await
                .expect("entry reads")
                .remove(0);
            entry.snapshot.map(|snapshot| match snapshot.0 {
                TenantPolicySnapshot::V1(snapshot) => snapshot,
            })
        };

        PolicyRefresh::new(|_| async { Ok(measured(7)) })
            .attempt(operator, claim().await)
            .await;
        let snapshot = published().await.expect("published");
        assert_eq!(snapshot.policy_revision.as_uuid(), written.revision);
        assert_eq!(
            snapshot.storage.map(|storage| storage.stored_bytes),
            Some(7)
        );

        sqlx::query("UPDATE wyrd.tenant_policy_snapshots SET next_refresh_at = now()")
            .execute(&superuser)
            .await
            .expect("refresh is due again");
        PolicyRefresh::new(|_| async {
            Err::<TenantPolicySnapshotV1, _>(WyrdError::ServiceUnavailable {
                message: "measurement failed".to_owned(),
                details: json!({}),
            })
        })
        .attempt(operator, claim().await)
        .await;
        let kept = published().await.expect("still published");
        assert_eq!(kept.storage.map(|storage| storage.stored_bytes), Some(7));
        let (leased, due): (bool, bool) = sqlx::query_as(
            "SELECT lease_token IS NOT NULL, next_refresh_at <= now()
               FROM wyrd.tenant_policy_snapshots WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(&superuser)
        .await
        .expect("schedule reads");
        assert!(
            !leased && !due,
            "the failed claim is released and retried later"
        );
    }
}
