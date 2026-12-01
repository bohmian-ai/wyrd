//! The background budget measurement refresh.
//!
//! Every [`SWEEP`] the worker claims only as many oldest due budget tenants
//! as it has free execution slots, at most [`CONCURRENCY`] measuring at
//! once, each for [`LEASE`], in one short transaction that commits before
//! measuring, so a lease starts when its measurement does. Each measurement has [`ATTEMPT`] to finish; no
//! database lock is held while it runs. Every [`SWEEP`] the successful
//! results publish in bulk, at most [`BATCH`] per statement: each only under
//! its still-live claim and still-effective revision, scheduling its next
//! refresh [`REFRESH`] later; a stale result is discarded without holding
//! back the others. A failed or late attempt releases its own claim, keeps
//! the last published snapshot and retries [`REFRESH`] later through the
//! same scheduling. Tenants are discovered from their scheduling rows, never from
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
    TenantPolicyClaim, claim_due_tenant_policies, publish_tenant_policy_snapshots,
    release_tenant_policy_claim,
};

use crate::components::usage::service::UsageReports;
use crate::state::AppState;

/// Interval between claim sweeps.
const SWEEP: Duration = Duration::from_secs(1);

/// Most measurements running at once.
const CONCURRENCY: usize = 8;

/// Most results one publish statement writes.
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

    /// Claims, measures and publishes until `shutdown`; in-flight claims and
    /// unpublished results are dropped and lapse.
    pub(crate) async fn run(&self, operator: &OperatorPool, shutdown: CancellationToken) {
        let mut running = FuturesUnordered::new();
        let mut measured = Vec::new();
        let mut sweep = tokio::time::interval(SWEEP);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                Some(result) = running.next(), if !running.is_empty() => {
                    measured.extend(result);
                }
                _ = sweep.tick() => {
                    publish(operator, &mut measured).await;
                    let free = CONCURRENCY.saturating_sub(running.len());
                    if free == 0 {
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
        }
    }

    /// Measures one claim within [`ATTEMPT`], returning its stamped result,
    /// or releases the claim of a failed or late attempt.
    async fn attempt(
        &self,
        operator: &OperatorPool,
        claim: TenantPolicyClaim,
    ) -> Option<(TenantPolicyClaim, TenantPolicySnapshot)> {
        let tenant = claim.data_tenant_id;
        let measured = match tokio::time::timeout(ATTEMPT, (self.measure)(claim.clone())).await {
            Ok(measured) => measured,
            Err(_) => Err(WyrdError::ServiceUnavailable {
                message: "tenant usage measurement exceeded its attempt deadline".to_owned(),
                details: json!({}),
            }),
        }
        .and_then(|snapshot| stamped(&claim, snapshot));
        match measured {
            Ok(snapshot) => Some((claim, snapshot)),
            Err(error) => {
                tracing::warn!(tenant = %tenant, error = %error, "tenant usage measurement failed");
                if let Err(error) =
                    release_tenant_policy_claim(operator, &claim, REFRESH.as_secs_f64()).await
                {
                    tracing::warn!(tenant = %tenant, error = %error, "tenant policy claim release failed; it lapses");
                }
                None
            }
        }
    }
}

/// Publishes and drains `measured`, at most [`BATCH`] results per
/// statement; stale results are discarded, and a failed statement leaves
/// its claims to lapse.
async fn publish(
    operator: &OperatorPool,
    measured: &mut Vec<(TenantPolicyClaim, TenantPolicySnapshot)>,
) {
    for results in measured.chunks(BATCH) {
        match publish_tenant_policy_snapshots(operator, results, REFRESH.as_secs_f64()).await {
            Ok(published) if published.len() < results.len() => tracing::debug!(
                discarded = results.len() - published.len(),
                "stale tenant policy measurements discarded"
            ),
            Ok(_) => {}
            Err(error) => tracing::warn!(
                tenants = results.len(),
                error = %error,
                "tenant policy publish failed; its claims lapse"
            ),
        }
    }
    measured.clear();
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

    use tracing::Instrument as _;
    use wyrd_testing::StatementCapture;

    use tokio_util::sync::CancellationToken;

    use super::{CONCURRENCY, LEASE, PolicyRefresh, SWEEP, publish};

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

        let mut results: Vec<_> = PolicyRefresh::new(|_| async { Ok(measured(7)) })
            .attempt(operator, claim().await)
            .await
            .into_iter()
            .collect();
        publish(operator, &mut results).await;
        let snapshot = published().await.expect("published");
        assert_eq!(snapshot.policy_revision.as_uuid(), written.revision);
        assert_eq!(
            snapshot.storage.map(|storage| storage.stored_bytes),
            Some(7)
        );
        let target: bool = sqlx::query_scalar(
            "SELECT next_refresh_at - refreshed_at = interval '60 seconds'
               FROM wyrd.tenant_policy_snapshots WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(&superuser)
        .await
        .expect("schedule reads");
        assert!(target, "a published tenant is next due 60 seconds later");

        sqlx::query("UPDATE wyrd.tenant_policy_snapshots SET next_refresh_at = now()")
            .execute(&superuser)
            .await
            .expect("refresh is due again");
        let failed = PolicyRefresh::new(|_| async {
            Err::<TenantPolicySnapshotV1, _>(WyrdError::ServiceUnavailable {
                message: "measurement failed".to_owned(),
                details: json!({}),
            })
        })
        .attempt(operator, claim().await)
        .await;
        assert!(failed.is_none(), "a failed attempt has nothing to publish");
        let kept = published().await.expect("still published");
        assert_eq!(kept.storage.map(|storage| storage.stored_bytes), Some(7));
        let (leased, retry): (bool, bool) = sqlx::query_as(
            "SELECT lease_token IS NOT NULL,
                    next_refresh_at - now() BETWEEN interval '50 seconds' AND interval '60 seconds'
               FROM wyrd.tenant_policy_snapshots WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(&superuser)
        .await
        .expect("schedule reads");
        assert!(
            !leased && retry,
            "the failed claim is released and retried 60 seconds later"
        );
    }

    /// A measurement still running at its 30-second attempt deadline is
    /// abandoned: its claim is released for a retry and the last published
    /// snapshot, here none, is kept rather than replaced by zero.
    ///
    /// # Panics
    /// Panics when the fixture fails or the attempt ends at another time or
    /// settles differently.
    #[tokio::test]
    async fn a_measurement_past_its_attempt_deadline_releases_its_claim() {
        /// Resumes the paused clock when the abandoned measurement is
        /// dropped, recording when, so the release runs in real time.
        struct Abandoned(std::sync::mpsc::Sender<tokio::time::Instant>);
        impl Drop for Abandoned {
            fn drop(&mut self) {
                let _ = self.0.send(tokio::time::Instant::now());
                tokio::time::resume();
            }
        }
        let fixture = PgFixture::start().await.expect("fixture starts");
        let operator = fixture.operator_pool();
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenant = fixture.data_tenant_id();
        sqlx::query(
            "UPDATE wyrd.tenant_policy_snapshots SET has_budget = true WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .execute(&superuser)
        .await
        .expect("budget seeds");
        let claim = claim_due_tenant_policies(operator, 8, LEASE.as_secs_f64())
            .await
            .expect("claims")
            .remove(0);

        let (dropped, abandoned_at) = std::sync::mpsc::channel();
        let refresh = PolicyRefresh::new(move |_| {
            let guard = Abandoned(dropped.clone());
            async move {
                let _guard = guard;
                std::future::pending::<Result<TenantPolicySnapshotV1, WyrdError>>().await
            }
        });
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let result = refresh.attempt(operator, claim).await;
        let elapsed = abandoned_at.recv().expect("the measurement is dropped") - started;

        let deadline = std::time::Duration::from_secs(30);
        assert!(result.is_none(), "a late attempt has nothing to publish");
        assert!(
            elapsed >= deadline && elapsed < deadline + SWEEP,
            "abandoned at its 30-second deadline: {elapsed:?}"
        );
        let (snapshot, leased, retry): (bool, bool, bool) = sqlx::query_as(
            "SELECT snapshot IS NULL, lease_token IS NOT NULL,
                    next_refresh_at - now() BETWEEN interval '50 seconds' AND interval '60 seconds'
               FROM wyrd.tenant_policy_snapshots WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(&superuser)
        .await
        .expect("schedule reads");
        assert!(snapshot, "no zero measurement is invented");
        assert!(!leased && retry, "the claim is released for a retry");
    }

    /// Publishing measured tenants writes them all in one statement at 1 and
    /// 50 tenants, and at most 256 per statement: 257 take two.
    ///
    /// # Panics
    /// Panics when the fixture fails or a publish writes differently.
    #[tokio::test]
    async fn publishing_measured_tenants_is_one_write_at_any_size() {
        let capture = StatementCapture::installed(&["tenant_policy_refresh"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let operator = fixture.operator_pool();
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let refresh = PolicyRefresh::new(|_| async { Ok(measured(7)) });
        let mut total = 0;
        for (size, statements) in [(1_i64, 1), (50, 1), (257, 2)] {
            total += size;
            let seeded: Vec<Uuid> = sqlx::query_scalar(
                "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
                 SELECT wyrd.uuid_v7(), 'publish-' || $1 || '-' || g, 'Publish', 'active'
                   FROM generate_series(1, $1) g
                 RETURNING data_tenant_id",
            )
            .bind(size)
            .fetch_all(&superuser)
            .await
            .expect("tenants seed");
            sqlx::query(
                "UPDATE wyrd.tenant_policy_snapshots SET has_budget = true
                  WHERE data_tenant_id = ANY($1)",
            )
            .bind(&seeded)
            .execute(&superuser)
            .await
            .expect("budgets seed");
            let claims = claim_due_tenant_policies(operator, size, LEASE.as_secs_f64())
                .await
                .expect("claims");
            assert_eq!(
                i64::try_from(claims.len()).expect("small batch"),
                size,
                "every seeded tenant is due"
            );
            let mut results = Vec::new();
            for claim in claims {
                results.extend(refresh.attempt(operator, claim).await);
            }
            capture.take();
            publish(operator, &mut results)
                .instrument(tracing::info_span!("tenant_policy_refresh"))
                .await;
            assert_eq!(
                capture.take_touching(&["tenant_policy_snapshots"]).len(),
                statements,
                "{size} measured tenants publish in {statements} statements"
            );
            let published: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM wyrd.tenant_policy_snapshots
                  WHERE has_budget AND snapshot IS NOT NULL AND lease_token IS NULL",
            )
            .fetch_one(&superuser)
            .await
            .expect("published count reads");
            assert_eq!(published, total);
        }
    }

    /// The worker claims only as many tenants as it has free execution
    /// slots: with every measurement stuck, 20 due tenants leave exactly
    /// [`CONCURRENCY`] leased across sweeps, each for a 120-second lease
    /// that is also when it is next due, and no database lock is held while
    /// those measurements run.
    ///
    /// # Panics
    /// Panics when the fixture fails, the worker claims past its slots or
    /// for another lease, or a claimed row stays locked.
    #[tokio::test]
    async fn claims_never_exceed_free_execution_slots() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let operator = fixture.operator_pool();
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let seeded: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT wyrd.uuid_v7(), 'slots-' || g, 'Slots', 'active'
               FROM generate_series(1, 20) g
             RETURNING data_tenant_id",
        )
        .fetch_all(&superuser)
        .await
        .expect("tenants seed");
        sqlx::query(
            "UPDATE wyrd.tenant_policy_snapshots SET has_budget = true
              WHERE data_tenant_id = ANY($1)",
        )
        .bind(&seeded)
        .execute(&superuser)
        .await
        .expect("budgets seed");
        let shutdown = CancellationToken::new();
        let refresh = PolicyRefresh::new(|_| std::future::pending());
        let leased = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM wyrd.tenant_policy_snapshots WHERE lease_token IS NOT NULL",
            )
            .fetch_one(&superuser)
            .await
            .expect("leases read")
        };

        let measuring = async {
            tokio::time::sleep(SWEEP * 3).await;
            sqlx::query(
                "SELECT 1 FROM wyrd.tenant_policy_snapshots
                  WHERE lease_token IS NOT NULL FOR UPDATE NOWAIT",
            )
            .fetch_all(&superuser)
            .await
            .map(|rows| rows.len())
        };
        let locked = tokio::select! {
            () = refresh.run(operator, shutdown.clone()) => unreachable!("runs until shutdown"),
            locked = measuring => locked,
        };
        shutdown.cancel();
        assert_eq!(
            locked.expect("no claimed row is locked during its measurement"),
            CONCURRENCY
        );
        let leases: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM wyrd.tenant_policy_snapshots
              WHERE lease_expires_at - refresh_started_at = interval '120 seconds'
                AND next_refresh_at = lease_expires_at",
        )
        .fetch_one(&superuser)
        .await
        .expect("leases read");
        assert_eq!(leases, 8, "each claim holds a 120-second lease");

        assert_eq!(
            leased().await,
            i64::try_from(CONCURRENCY).expect("small"),
            "three sweeps claim only the free slots"
        );
    }

    /// Overdue tenants are worked off sweep after sweep, never held for the
    /// 60-second refresh target: with eight slots, 20 due tenants take three
    /// one-second sweeps to claim and one more to publish the last, and every
    /// one publishes well before 60 seconds.
    ///
    /// # Panics
    /// Panics when the fixture fails, a tenant is not published within 60
    /// seconds, or the sweeps run faster than once a second.
    #[tokio::test]
    async fn overdue_tenants_publish_every_sweep_until_none_remain() {
        use std::collections::HashSet;
        use std::time::{Duration, Instant};

        use crate::components::tenant_policy::POLICY_CHANNEL;

        let fixture = PgFixture::start().await.expect("fixture starts");
        let operator = fixture.operator_pool();
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let seeded: HashSet<Uuid> = sqlx::query_scalar(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT wyrd.uuid_v7(), 'overdue-' || g, 'Overdue', 'active'
               FROM generate_series(1, 20) g
             RETURNING data_tenant_id",
        )
        .fetch_all(&superuser)
        .await
        .expect("tenants seed")
        .into_iter()
        .collect();
        let ids: Vec<Uuid> = seeded.iter().copied().collect();
        sqlx::query(
            "UPDATE wyrd.tenant_policy_snapshots SET has_budget = true
              WHERE data_tenant_id = ANY($1)",
        )
        .bind(&ids)
        .execute(&superuser)
        .await
        .expect("budgets seed");
        let mut hints = sqlx::postgres::PgListener::connect_with(&superuser)
            .await
            .expect("listener connects");
        hints.listen(POLICY_CHANNEL).await.expect("listens");
        let shutdown = CancellationToken::new();
        let refresh = PolicyRefresh::new(|_| async { Ok(measured(7)) });
        let started = Instant::now();
        let published = async {
            let mut heard = HashSet::new();
            while heard.len() < seeded.len() {
                let hint = hints.recv().await.expect("a hint arrives");
                if let Ok(tenant) = Uuid::parse_str(hint.payload())
                    && seeded.contains(&tenant)
                {
                    heard.insert(tenant);
                }
            }
        };

        tokio::select! {
            () = refresh.run(operator, shutdown.clone()) => unreachable!("runs until shutdown"),
            published = tokio::time::timeout(Duration::from_secs(60), published) => {
                published.expect("every overdue tenant publishes before the 60-second target");
            }
        }
        shutdown.cancel();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(3),
            "one claim per one-second sweep: {elapsed:?}"
        );
    }
}
